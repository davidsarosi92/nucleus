// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Large values stored out of line (PLAN.md §M14.26): read back whole,
//! kept when an update leaves them, removed with their row, moved with a
//! changed primary key, and checked by the consistency check.

use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use nucleus_kv::{Database, Kv, KvIter, KvTxn, Options, Result, Timestamp, TxnOptions};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, catalog, large};

/// A store that counts writes of chunks (keys under a table's
/// [`large::LARGE_INDEX`]).
struct Counting {
    inner: Arc<dyn Kv>,
    chunk_writes: Arc<AtomicUsize>,
}

struct CountingTxn {
    inner: Box<dyn KvTxn>,
    chunk_writes: Arc<AtomicUsize>,
}

fn is_chunk(key: &[u8]) -> bool {
    key.len() > 9 && key[0] == 0x01 && key[5..9] == large::LARGE_INDEX.to_be_bytes()
}

impl Kv for Counting {
    fn begin(&self, opts: TxnOptions) -> Result<Box<dyn KvTxn>> {
        Ok(Box::new(CountingTxn {
            inner: self.inner.begin(opts)?,
            chunk_writes: self.chunk_writes.clone(),
        }))
    }
    fn wall_clock(&self) -> SystemTime {
        self.inner.wall_clock()
    }
    fn elapsed(&self) -> std::time::Duration {
        self.inner.elapsed()
    }
    fn back_off(&self, attempt: u32) {
        self.inner.back_off(attempt)
    }
    fn random_bytes(&self, buf: &mut [u8]) {
        self.inner.random_bytes(buf)
    }
}

impl KvTxn for CountingTxn {
    fn read_ts(&self) -> Timestamp {
        self.inner.read_ts()
    }
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.inner.scan(start, end)
    }
    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get_validated(key)
    }
    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.inner.scan_validated(start, end)
    }
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if is_chunk(key) {
            self.chunk_writes.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.put(key, value)
    }
    fn delete(&mut self, key: &[u8]) -> Result<()> {
        if is_chunk(key) {
            self.chunk_writes.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.delete(key)
    }
    fn commit(self: Box<Self>) -> Result<Timestamp> {
        self.inner.commit()
    }
    fn rollback(self: Box<Self>) {
        self.inner.rollback()
    }
}

fn setup() -> (Arc<dyn Kv>, Arc<AtomicUsize>) {
    let inner: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(3)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let writes = Arc::new(AtomicUsize::new(0));
    let kv = Arc::new(Counting {
        inner,
        chunk_writes: writes.clone(),
    });
    (kv, writes)
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    match s.execute(sql).unwrap().pop() {
        Some(Output::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r.iter().map(|v| v.render()).collect())
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn chunk_count(kv: &dyn Kv) -> usize {
    let txn = kv.begin(TxnOptions::read_only()).unwrap();
    let t = catalog::table(&*txn, "files").unwrap();
    let p = t.index_prefix(large::LARGE_INDEX);
    let end = nucleus_kv::prefix_end(&p).unwrap();
    txn.scan(Bound::Included(&p[..]), Bound::Excluded(&end[..]))
        .unwrap()
        .count()
}

fn consistent(kv: &dyn Kv) {
    let txn = kv.begin(TxnOptions::read_only()).unwrap();
    let problems =
        nucleus_sql::check::check(&*txn, &nucleus_sql::ext::Registry::builtin()).unwrap();
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn large_values_live_out_of_line() {
    let (kv, writes) = setup();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE files (id INT PRIMARY KEY, name TEXT, body BYTEA, note TEXT)")
        .unwrap();
    // 100 000 bytes of body (several chunks) and a 3 000-character note (one).
    s.execute(
        "INSERT INTO files VALUES (1, 'a.bin', decode(repeat('ab', 100000), 'hex'), \
         repeat('n', 3000)), (2, 'small', '\\x01', 'short')",
    )
    .unwrap();
    let body_chunks = 100_005usize.div_ceil(large::CHUNK);
    assert_eq!(chunk_count(&*kv), body_chunks + 1);
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, length(body), md5(body), length(note) FROM files ORDER BY id"
        ),
        [
            ["1", "100000", "e5c1ab047ce869dab2253aa526431e59", "3000"],
            ["2", "1", "55a54008ad1ba589aa210d2629c1df41", "5"],
        ]
        .map(|r| r.map(String::from).to_vec())
    );
    consistent(&*kv);

    // An update that leaves the large values writes no chunks.
    writes.store(0, Ordering::Relaxed);
    s.execute("UPDATE files SET name = 'b.bin' WHERE id = 1")
        .unwrap();
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert_eq!(
        rows(
            &mut s,
            "SELECT length(body) FROM files WHERE name = 'b.bin'"
        ),
        [["100000"]]
    );

    // Changing one rewrites only its chunks; a small value drops them.
    s.execute("UPDATE files SET note = repeat('m', 2500) WHERE id = 1")
        .unwrap();
    assert_eq!(chunk_count(&*kv), body_chunks + 1);
    s.execute("UPDATE files SET note = 'tiny' WHERE id = 1")
        .unwrap();
    assert_eq!(chunk_count(&*kv), body_chunks);
    consistent(&*kv);

    // A changed primary key moves them; a deleted row takes them along.
    s.execute("UPDATE files SET id = 10 WHERE id = 1").unwrap();
    assert_eq!(
        rows(&mut s, "SELECT md5(body) FROM files WHERE id = 10"),
        [["e5c1ab047ce869dab2253aa526431e59"]]
    );
    assert_eq!(chunk_count(&*kv), body_chunks);
    consistent(&*kv);
    s.execute("DELETE FROM files WHERE id = 10").unwrap();
    assert_eq!(chunk_count(&*kv), 0);
    consistent(&*kv);

    // Through rewrites of the whole table: a column added with a default,
    // a column's type changed.
    s.execute("INSERT INTO files VALUES (3, 'c', decode(repeat('cd', 5000), 'hex'), NULL)")
        .unwrap();
    s.execute("ALTER TABLE files ADD COLUMN flag BOOLEAN DEFAULT true")
        .unwrap();
    s.execute("ALTER TABLE files ALTER COLUMN id TYPE BIGINT")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, length(body), flag FROM files ORDER BY id"
        ),
        [["2", "1", "t"], ["3", "5000", "t"]].map(|r| r.map(String::from).to_vec())
    );
    consistent(&*kv);

    // A rolled-back write leaves nothing behind.
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO files VALUES (4, 'd', decode(repeat('ef', 9000), 'hex'), NULL)")
        .unwrap();
    s.execute("ROLLBACK").unwrap();
    assert_eq!(chunk_count(&*kv), 1);
    consistent(&*kv);
}

/// The check finds chunks without their row, and a value missing chunks.
#[test]
fn the_check_finds_lost_and_orphaned_chunks() {
    let (kv, _) = setup();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE files (id INT PRIMARY KEY, body BYTEA)")
        .unwrap();
    s.execute("INSERT INTO files VALUES (1, decode(repeat('ab', 50000), 'hex'))")
        .unwrap();
    let mut txn = kv.begin(TxnOptions::default()).unwrap();
    let t = catalog::table(&*txn, "files").unwrap();
    let p = t.index_prefix(large::LARGE_INDEX);
    let end = nucleus_kv::prefix_end(&p).unwrap();
    let first: Vec<u8> = txn
        .scan(Bound::Included(&p[..]), Bound::Excluded(&end[..]))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .0;
    txn.delete(&first).unwrap();
    let mut orphan = p.clone();
    orphan.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09]);
    orphan.extend_from_slice(&[0, 1, 0, 0, 0, 0]);
    txn.put(&orphan, b"stray").unwrap();
    txn.commit().unwrap();
    let txn = kv.begin(TxnOptions::read_only()).unwrap();
    let problems =
        nucleus_sql::check::check(&*txn, &nucleus_sql::ext::Registry::builtin()).unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("1 values stored out of line lack chunks, 1 have no row")),
        "{problems:#?}"
    );
}

/// A scan reads the values stored out of line beside its rows, one scan
/// of their chunks (§M14.12 V2): every mix of rows — large in one column,
/// in both, in neither, `NULL`, several chunks, rows deleted and changed
/// in the open transaction — reads back as written, over the whole table
/// and over ranges, a column or both, batch by batch and row by row.
#[test]
fn scans_read_values_out_of_line_in_row_order() {
    let (kv, _) = setup();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE files (id INT PRIMARY KEY, body TEXT, n INT, note TEXT)")
        .unwrap();
    // Row i: body large when i % 3 == 0 (several chunks when i % 9 == 0),
    // note large when i % 4 == 0, NULL when i % 5 == 0.
    let body = |i: i64| -> Option<String> {
        if i % 9 == 0 {
            Some(format!("{i}").repeat(40_000))
        } else if i % 3 == 0 {
            Some(format!("b{i}").repeat(700))
        } else {
            Some(format!("small{i}"))
        }
    };
    let note = |i: i64| -> Option<String> {
        if i % 5 == 0 {
            None
        } else if i % 4 == 0 {
            Some(format!("n{i}").repeat(900))
        } else {
            Some(format!("note{i}"))
        }
    };
    let lit = |v: Option<String>| v.map_or("NULL".to_string(), |v| format!("'{v}'"));
    for i in 1..=120 {
        s.execute(&format!(
            "INSERT INTO files VALUES ({i}, {}, {i}, {})",
            lit(body(i)),
            lit(note(i))
        ))
        .unwrap();
    }
    // Deleted and changed in an open transaction, read inside it.
    s.execute("BEGIN").unwrap();
    s.execute("DELETE FROM files WHERE id % 7 = 0").unwrap();
    s.execute("UPDATE files SET note = repeat('u', 3000) WHERE id % 11 = 0")
        .unwrap();
    let alive = |i: i64| i % 7 != 0;
    let note_now = |i: i64| {
        if i % 11 == 0 {
            Some("u".repeat(3000))
        } else {
            note(i)
        }
    };
    let len = |v: Option<String>| v.map_or("NULL".to_string(), |v| v.len().to_string());
    for batch in ["1024", "0"] {
        s.execute(&format!("SET batch_size = {batch}")).unwrap();
        for (lo, hi) in [(1, 120), (17, 64), (90, 120)] {
            let range = format!("id BETWEEN {lo} AND {hi}");
            let want = |cols: &dyn Fn(i64) -> Vec<String>| -> Vec<Vec<String>> {
                (lo..=hi).filter(|&i| alive(i)).map(cols).collect()
            };
            assert_eq!(
                rows(
                    &mut s,
                    &format!(
                        "SELECT id, length(body), length(note) FROM files WHERE {range} ORDER BY id"
                    )
                ),
                want(&|i| vec![i.to_string(), len(body(i)), len(note_now(i))]),
                "both, {range}, batch {batch}"
            );
            assert_eq!(
                rows(
                    &mut s,
                    &format!("SELECT id, length(note) FROM files WHERE {range} ORDER BY id")
                ),
                want(&|i| vec![i.to_string(), len(note_now(i))]),
                "note, {range}, batch {batch}"
            );
            assert_eq!(
                rows(
                    &mut s,
                    &format!(
                        "SELECT id, md5(body) FROM files WHERE {range} AND n % 9 = 0 ORDER BY id"
                    )
                ),
                rows(
                    &mut s,
                    &format!(
                        "SELECT id, md5(repeat(id::text, 40000)) FROM files WHERE {range} AND n % 9 = 0 ORDER BY id"
                    )
                ),
                "several chunks, {range}, batch {batch}"
            );
        }
    }
    s.execute("COMMIT").unwrap();
    consistent(&*kv);
}

/// Vectors stay in their row however long (PLAN.md §M14.12 V7): a search
/// reads the rows it finds for their vectors, so one read takes both; a
/// long text beside them still goes out of line.
#[test]
fn vectors_stay_in_their_row() {
    let (kv, _) = setup();
    let mut s = Session::new(kv.clone());
    s.execute(
        "CREATE TABLE files (id INT PRIMARY KEY, v vector(1536), sv sparsevec(100000), note TEXT)",
    )
    .unwrap();
    // 6 KB of vector, 2,400 non-zero components (19 KB), 3,000 characters.
    let sparse: Vec<String> = (1..=2400).map(|i| format!("{}:{i}", i * 40)).collect();
    let sparse = format!("{{{}}}/100000", sparse.join(","));
    let dense = format!("[{}]", vec!["0.5"; 1536].join(","));
    s.execute(&format!(
        "INSERT INTO files VALUES (1, '{dense}', '{sparse}', repeat('n', 3000))"
    ))
    .unwrap();
    assert_eq!(chunk_count(&*kv), 1);
    let read = |s: &mut Session| {
        rows(
            s,
            "SELECT vector_dims(v), v[1536], l2_norm(sv) > 0, length(note) FROM files WHERE id = 1",
        )
    };
    assert_eq!(read(&mut s), [["1536", "0.5", "t", "3000"]]);
    // An update of another column, of the vector, a long text made short.
    s.execute("UPDATE files SET v[1] = 2, note = 'short' WHERE id = 1")
        .unwrap();
    assert_eq!(chunk_count(&*kv), 0);
    assert_eq!(rows(&mut s, "SELECT v[1], v[2] FROM files"), [["2", "0.5"]]);
    consistent(&*kv);
    s.execute("DELETE FROM files").unwrap();
    assert_eq!(chunk_count(&*kv), 0);
    consistent(&*kv);
}

/// A `DELETE` from a table whose snapshot holds no value stored out of
/// line deletes by its rows' keys alone (issue #7) and deletes the right
/// rows; where a value is stored so it reads the rows and takes their
/// chunks along — and a delete by keys of a row another transaction made
/// long since conflicts with that write, so no chunk is left without its
/// row.
#[test]
fn deletes_by_key_leave_no_chunk_behind() {
    let (kv, _) = setup();
    let mut a = Session::new(kv.clone());
    let mut b = Session::new(kv.clone());
    a.execute(
        "CREATE TABLE files (id INT PRIMARY KEY, note TEXT); \
         INSERT INTO files SELECT i, 'n' || i FROM generate_series(1, 20000) i",
    )
    .unwrap();
    // By keys: the rows a tenth of the table.
    a.execute("DELETE FROM files WHERE id % 10 = 0").unwrap();
    assert_eq!(
        rows(
            &mut a,
            "SELECT count(*), sum(id), min(note), max(note) FROM files"
        ),
        [["18000", "180000000", "n1", "n9999"]]
    );
    // `b`'s snapshot holds no chunk; `a` makes row 7's note long since.
    b.execute("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    assert_eq!(rows(&mut b, "SELECT count(*) FROM files"), [["18000"]]);
    a.execute("UPDATE files SET note = repeat('x', 3000) WHERE id = 7")
        .unwrap();
    assert_eq!(chunk_count(&*kv), 1);
    // (The delete finds the write, or its commit does.)
    let failed =
        b.execute("DELETE FROM files WHERE id % 7 = 0").is_err() || b.execute("COMMIT").is_err();
    assert!(failed, "row 7 was written since");
    let _ = b.execute("ROLLBACK");
    assert_eq!(chunk_count(&*kv), 1);
    consistent(&*kv);
    // With the chunk in the snapshot: the rows read, the chunk taken.
    a.execute("DELETE FROM files WHERE id % 7 = 0").unwrap();
    assert_eq!(chunk_count(&*kv), 0);
    assert_eq!(
        rows(&mut a, "SELECT count(*) FROM files"),
        [[(18000 - (1..=20000).filter(|i| i % 7 == 0 && i % 10 != 0).count()).to_string()]]
    );
    consistent(&*kv);
}
