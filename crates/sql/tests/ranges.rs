// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL on a store cut into ranges (PLAN.md §M18 S2): `ALTER TABLE …
//! SPLIT AT` / `UNSPLIT AT` / `UNSPLIT ALL`, `nc_catalog.ranges`, the SQL
//! layer's units (a row's long values' chunks, a column segment's
//! columns) never cut, partitions' and routes' boundaries never merged
//! away.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_range::Ranged;
use nucleus_sql::{Output, Session, Value};

fn ranged() -> Arc<Ranged> {
    let db: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::default()).unwrap());
    Arc::new(
        Ranged::new(db)
            .unwrap()
            .with_layout(nucleus_sql::ranges::layout()),
    )
}

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code(s: &mut Session, sql: &str) -> String {
    s.execute(sql).unwrap_err().code.to_string()
}

#[test]
fn split_at_makes_sticky_ranges_and_unsplit_gives_them_back() {
    let r = ranged();
    let mut s = Session::new(Arc::clone(&r) as Arc<dyn Kv>);
    run(&mut s, "CREATE TABLE t (a int, b text, PRIMARY KEY (a, b))");
    run(
        &mut s,
        "INSERT INTO t SELECT i % 100, 'b' || i FROM generate_series(1, 1000) i",
    );
    let before = r.store().ranges().len();
    run(
        &mut s,
        "ALTER TABLE t SPLIT AT VALUES (25), (50), (75, 'b')",
    );
    assert_eq!(r.store().ranges().len(), before + 3);
    assert_eq!(
        texts(
            &mut s,
            "SELECT count(*), bool_and(sticky) FROM nc_catalog.ranges WHERE table_name = 't' AND sticky"
        ),
        ["3 t"]
    );
    // The same answers across the ranges.
    assert_eq!(
        texts(&mut s, "SELECT count(*), sum(a) FROM t"),
        ["1000 49500"]
    );
    assert_eq!(
        texts(&mut s, "SELECT count(*) FROM t WHERE a BETWEEN 20 AND 80"),
        ["610"]
    );
    // A split again where one starts: nothing new.
    run(&mut s, "ALTER TABLE t SPLIT AT VALUES (50)");
    assert_eq!(r.store().ranges().len(), before + 3);
    // Merges leave the sticky ones (unless forced).
    let t_ranges: Vec<_> = r
        .store()
        .ranges()
        .iter()
        .filter(|d| d.sticky)
        .map(|d| d.start.clone())
        .collect();
    for k in &t_ranges {
        assert!(r.store().merge(&k[..k.len() - 1], false).unwrap().is_none());
    }
    run(&mut s, "ALTER TABLE t UNSPLIT AT VALUES (50)");
    assert_eq!(
        texts(
            &mut s,
            "SELECT count(*) FROM nc_catalog.ranges WHERE table_name = 't' AND sticky"
        ),
        ["2"]
    );
    run(&mut s, "ALTER TABLE t UNSPLIT ALL");
    assert_eq!(
        texts(
            &mut s,
            "SELECT count(*) FROM nc_catalog.ranges WHERE sticky"
        ),
        ["0"]
    );
    r.store().check().unwrap();
    // Refused: too many values, a partitioned table, a plain database.
    assert_eq!(
        code(&mut s, "ALTER TABLE t SPLIT AT VALUES (1, 'x', 3)"),
        "22023"
    );
    run(
        &mut s,
        "CREATE TABLE p (k int PRIMARY KEY) PARTITION BY RANGE (k)",
    );
    assert_eq!(code(&mut s, "ALTER TABLE p SPLIT AT VALUES (1)"), "42809");
    let plain: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::default()).unwrap());
    let mut p = Session::new(plain);
    run(&mut p, "CREATE TABLE t (a int PRIMARY KEY)");
    assert_eq!(code(&mut p, "ALTER TABLE t SPLIT AT VALUES (1)"), "0A000");
    assert!(texts(&mut p, "SELECT * FROM nc_catalog.ranges").is_empty());
}

/// Splits at every key written — rows' chunks and column segments'
/// columns among them — land at units' starts only, and the answers stay.
#[test]
fn splits_never_cut_a_unit() {
    let r = ranged();
    let mut s = Session::new(Arc::clone(&r) as Arc<dyn Kv>);
    run(&mut s, "CREATE TABLE big (id int PRIMARY KEY, body text)");
    run(
        &mut s,
        "INSERT INTO big SELECT i, (SELECT string_agg(md5(i::text || j::text), '') \
         FROM generate_series(1, 3000) j) FROM generate_series(1, 20) i",
    );
    run(
        &mut s,
        "CREATE TABLE col (id int PRIMARY KEY, x int, y text) WITH (storage = column)",
    );
    run(
        &mut s,
        "INSERT INTO col SELECT i, i * 2, 'y' || i FROM generate_series(1, 50000) i",
    );
    let keys: Vec<Vec<u8>> = {
        let t = r.begin(TxnOptions::read_only()).unwrap();
        t.scan(
            std::ops::Bound::Included(&[1u8][..]),
            std::ops::Bound::Unbounded,
        )
        .unwrap()
        .map(|e| e.unwrap().0)
        .collect()
    };
    let (mut chunks, mut segments, mut moved) = (0, 0, 0);
    for k in &keys {
        let index = u32::from_be_bytes(k[5..9].try_into().unwrap());
        chunks += usize::from(index == u32::MAX);
        segments += usize::from(index == u32::MAX - 1);
        if let Some((_, right)) = r.store().split(k, false).unwrap() {
            moved += usize::from(right.start != *k);
        }
    }
    assert!(
        chunks >= 40 && segments > 4,
        "{chunks} chunks, {segments} segment columns"
    );
    assert!(moved > 0, "some splits rounded down to a unit's start");
    r.store().check().unwrap();
    // Seen apart from the layout: a range in the chunks starts at a row's
    // key (one int), one in the segments at a segment's id.
    let (mut at_rows, mut at_segments) = (0, 0);
    for d in r.store().ranges() {
        let Some(index) = d.start.get(5..9) else {
            continue;
        };
        let rest = &d.start[9..];
        match u32::from_be_bytes(index.try_into().unwrap()) {
            u32::MAX => {
                let (_, used) = nucleus_sql::encoding::decode_key(rest, 1).unwrap();
                assert_eq!(used, rest.len(), "a range starts inside a row's chunks");
                at_rows += 1;
            }
            i if i == u32::MAX - 1 => {
                assert_eq!(rest.len(), 8, "a range starts inside a segment");
                at_segments += 1;
            }
            _ => {}
        }
    }
    assert!(at_rows >= 19 && at_segments >= 1, "{at_rows} {at_segments}");
    assert_eq!(
        texts(&mut s, "SELECT count(*), sum(length(body)) FROM big"),
        ["20 1920000"]
    );
    assert_eq!(
        texts(&mut s, "SELECT count(*), sum(x) FROM col"),
        ["50000 2500050000"]
    );
}

/// A table on another engine (a route) has ranges of its own: its ends
/// forced, never merged away, even by a forced merge; a partition's too.
#[test]
fn routes_and_partitions_keep_their_boundaries() {
    let r = ranged();
    let mut s = Session::new(Arc::clone(&r) as Arc<dyn Kv>);
    run(&mut s, "CREATE TABLE a (k int PRIMARY KEY)");
    run(
        &mut s,
        "CREATE TABLE logs (k int PRIMARY KEY, v text) WITH (engine = lsm)",
    );
    run(&mut s, "CREATE TABLE z (k int PRIMARY KEY)");
    run(
        &mut s,
        "INSERT INTO logs SELECT i, 'v' FROM generate_series(1, 100) i",
    );
    assert_eq!(
        texts(
            &mut s,
            "SELECT table_name FROM nc_catalog.ranges WHERE forced ORDER BY start_key"
        ),
        ["logs", "z"]
    );
    // Merge everything, forcing: the route's ends stay.
    for _ in 0..10 {
        for d in r.store().ranges() {
            r.store().merge(&d.start, true).unwrap();
        }
    }
    assert_eq!(r.store().ranges().iter().filter(|d| d.forced).count(), 2);
    assert_eq!(r.store().ranges().len(), 3);
    // A partition's ends: the layout's boundaries, forced.
    run(
        &mut s,
        "CREATE TABLE m (k int PRIMARY KEY) PARTITION BY RANGE (k)",
    );
    run(
        &mut s,
        "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (100)",
    );
    let layout = nucleus_sql::ranges::layout();
    let bounds = {
        let t = r.begin(TxnOptions::read_only()).unwrap();
        layout.boundaries(t.as_ref(), &[], None).unwrap()
    };
    let forced: Vec<_> = bounds.iter().filter(|b| b.1).map(|b| b.0.clone()).collect();
    assert_eq!(forced.len(), 2, "m1's start and end");
    for (k, _) in &bounds {
        r.store().split(k, false).unwrap();
    }
    for _ in 0..10 {
        for d in r.store().ranges() {
            r.store().merge(&d.start, true).unwrap();
        }
    }
    // Left: the route's two boundaries and the partition's two.
    let starts: Vec<_> = r.store().ranges().iter().map(|d| d.start.clone()).collect();
    assert_eq!(starts.len(), 5);
    for f in &forced {
        assert!(starts.contains(f));
    }
    r.store().check().unwrap();
    assert_eq!(texts(&mut s, "SELECT count(*) FROM logs"), ["100"]);
}

/// §M18 S3: the size check splits at tables' starts first — a range
/// holding several tables is cut between them, one table's alone inside
/// it — and leaves small tables sharing a range; `nc_catalog.ranges`
/// says what each range holds.
#[test]
fn size_splits_keep_tables_apart_and_small_tables_together() {
    let r = ranged();
    let mut s = Session::new(Arc::clone(&r) as Arc<dyn Kv>);
    for i in 1..=5 {
        run(
            &mut s,
            &format!("CREATE TABLE s{i} (k int PRIMARY KEY, v text)"),
        );
        run(
            &mut s,
            &format!("INSERT INTO s{i} SELECT g, 'v' FROM generate_series(1, 20) g"),
        );
    }
    run(&mut s, "CREATE TABLE big (k int PRIMARY KEY, v text)");
    run(
        &mut s,
        "INSERT INTO big SELECT g, md5(g::text) || md5((g * 7)::text) FROM generate_series(1, 20000) g",
    );
    run(&mut s, "CREATE TABLE mid (k int PRIMARY KEY, v text)");
    run(
        &mut s,
        "INSERT INTO mid SELECT g, md5(g::text) || md5((g * 3)::text) FROM generate_series(1, 4000) g",
    );
    run(&mut s, "CREATE TABLE z (k int PRIMARY KEY)");
    run(&mut s, "INSERT INTO z VALUES (1), (2)");
    let sizes = nucleus_range::Sizes::split_past(256 << 10);
    let mut passes = 0;
    while r
        .store()
        .balance(sizes, nucleus_range::LoadRules::OFF)
        .unwrap()
        != nucleus_range::Balanced::default()
    {
        r.store().check().unwrap();
        passes += 1;
        assert!(passes < 40, "never settles");
    }
    // Where ranges start: per table, how many inside it, and whether one
    // at its start (a table's start key: `01` and its id, five bytes).
    let per_table = |s: &mut Session, name: &str| -> (i64, bool) {
        let row = texts(
            s,
            &format!(
                "SELECT count(*) FILTER (WHERE length(start_key) > 5), \
                 count(*) FILTER (WHERE length(start_key) = 5) > 0 \
                 FROM nc_catalog.ranges WHERE table_name = '{name}'"
            ),
        );
        let mut it = row[0].split(' ');
        (it.next().unwrap().parse().unwrap(), it.next() == Some("t"))
    };
    // big (about 1.6 MB) cut inside, at its start too: tables first.
    let (inside, at_start) = per_table(&mut s, "big");
    assert!(
        inside >= 5 && at_start,
        "big: {inside} inside, at its start {at_start}"
    );
    // mid (about 330 KB): apart from big, cut once or not at all.
    let (inside, at_start) = per_table(&mut s, "mid");
    assert!(
        inside <= 1 && at_start,
        "mid: {inside} inside, at its start {at_start}"
    );
    // The small tables share: none cut, few starting a range.
    let mut starts = 0;
    for name in ["s1", "s2", "s3", "s4", "s5", "z"] {
        let (inside, at_start) = per_table(&mut s, name);
        assert_eq!(inside, 0, "{name} cut");
        starts += i32::from(at_start);
    }
    assert!(starts <= 2, "{starts} small tables start a range");
    // What each holds: about the whole between them.
    let row = texts(
        &mut s,
        "SELECT count(*) FILTER (WHERE bytes IS NULL), max(bytes) <= 262144, sum(bytes) > 1500000 \
         FROM nc_catalog.ranges",
    );
    assert_eq!(row, ["0 t t"]);
    assert_eq!(
        texts(&mut s, "SELECT count(*), sum(length(v)) FROM big"),
        ["20000 1280000"]
    );
}

/// §M18 S4: reads on a few of a table's rows split its range by load,
/// the cuts among those rows (each range starting at a row's key), and
/// `nc_catalog.ranges.load` says what each serves.
#[test]
fn hot_rows_split_their_table_by_load() {
    let r = ranged();
    let mut s = Session::new(Arc::clone(&r) as Arc<dyn Kv>);
    run(&mut s, "CREATE TABLE t (k int PRIMARY KEY, v text)");
    run(
        &mut s,
        "INSERT INTO t SELECT g, repeat('x', 100) FROM generate_series(1, 10000) g",
    );
    let rules = nucleus_range::LoadRules {
        per_second: 500.0,
        parts: 8,
        hold: std::time::Duration::from_secs(300),
    };
    let no_sizes = nucleus_range::Sizes {
        split: u64::MAX,
        merge: 0,
        merged: 0,
    };
    let t0 = std::time::Instant::now();
    let mut splits = 0;
    for sec in 1..=4u64 {
        // A "second": 4000 reads of rows 4000 to 4499.
        for i in 0..4000u64 {
            let k = 4000 + (i * 37) % 500;
            assert_eq!(
                texts(&mut s, &format!("SELECT length(v) FROM t WHERE k = {k}")),
                ["100"]
            );
        }
        let b = r
            .store()
            .balance_at(no_sizes, rules, t0 + std::time::Duration::from_secs(sec))
            .unwrap();
        r.store().check().unwrap();
        splits += b.load_splits;
    }
    assert!(splits >= 2, "{splits} load splits");
    // The cuts inside t: between rows 4000 and 4499.
    let cuts = texts(
        &mut s,
        "SELECT count(*) FROM nc_catalog.ranges WHERE table_name = 't' AND length(start_key) > 5",
    );
    let n: u64 = cuts[0].parse().unwrap();
    assert!(n >= 2, "{n} ranges start inside t");
    let row = texts(
        &mut s,
        "SELECT count(*) FILTER (WHERE load IS NULL), max(load) > 0 FROM nc_catalog.ranges",
    );
    assert_eq!(row, ["0 t"]);
    assert_eq!(
        texts(&mut s, "SELECT count(*), sum(k) FROM t"),
        ["10000 50005000"]
    );
}
