// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Transactions prepared (PLAN.md §M30 A14): one commit in several
//! databases, whole or not at all, wherever a crash cuts it.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use nucleus_platform::Platform;
use nucleus_platform::sim::{CrashMode, Faults, SimPlatform};
use nucleus_storage::StoreOptions;
use nucleus_txn::{
    Engine, EngineOptions, Error, Fill, Isolation, Transaction, TxnOptions, stream_key,
};

fn opts(txn_memory: usize) -> EngineOptions {
    EngineOptions {
        store: StoreOptions {
            cache_pages: 32,
            wal_segment_size: 4096,
            ..Default::default()
        },
        checkpoint_wal_bytes: 16 << 10,
        history: 0,
        history_time: 0,
        txn_memory,
        wal_minimal: true,
        replication: false,
    }
}

fn open(p: &Arc<SimPlatform>, dir: &str, memory: usize) -> Result<Engine, Error> {
    Engine::open(
        Arc::clone(p) as Arc<dyn Platform>,
        Path::new(dir),
        opts(memory),
    )
}

fn engine() -> Engine {
    open(&Arc::new(SimPlatform::new(1)), "/a", 64 << 20).unwrap()
}

const FILL: Fill = |v, n, _| v[..8].copy_from_slice(&n.to_be_bytes());

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn all(e: &Engine) -> Model {
    (e.begin().scan(Bound::Unbounded, Bound::Unbounded).unwrap())
        .map(Result::unwrap)
        .collect()
}

fn get(e: &Engine, k: &str) -> Option<String> {
    (e.begin().get(k.as_bytes()).unwrap()).map(|v| String::from_utf8(v).unwrap())
}

fn writing(e: &Engine, k: &str, v: &str) -> Transaction {
    let mut t = e.begin();
    t.put(k.as_bytes(), v.as_bytes()).unwrap();
    t
}

/// Nobody sees one prepared; committed, all do; rolled back, nothing is
/// left of it, and its keys are anyone's again.
#[test]
fn seen_once_committed() {
    let e = engine();
    writing(&e, "k", "old").commit().unwrap();
    let mut t = writing(&e, "k", "new");
    t.delete(b"none").unwrap();
    let t = t.prepare([1; 16]).unwrap();
    assert_eq!(get(&e, "k").as_deref(), Some("old"));
    e.vacuum().unwrap();
    let before = e.begin();
    let at = t.commit(false).unwrap();
    assert_eq!(e.visible(), at);
    assert_eq!(get(&e, "k").as_deref(), Some("new"));
    assert_eq!(before.get(b"k").unwrap().as_deref(), Some(&b"old"[..]));
    drop(before);

    let t = writing(&e, "k", "never").prepare([2; 16]).unwrap();
    t.rollback();
    drop(writing(&e, "k", "neither").prepare([3; 16]).unwrap());
    e.vacuum().unwrap();
    assert_eq!(get(&e, "k").as_deref(), Some("new"));
    writing(&e, "k", "after").commit().unwrap();
    assert_eq!(get(&e, "k").as_deref(), Some("after"));
    assert!(e.in_doubt().is_empty());
}

/// Whoever writes the same key conflicts from the moment it is prepared;
/// it, checked then, does not when it commits.
#[test]
fn its_keys_are_its_own() {
    let e = engine();
    let late = writing(&e, "k", "late");
    let second = writing(&e, "k", "second");
    let t = writing(&e, "k", "mine").prepare([1; 16]).unwrap();
    let conflict = |r| matches!(r, Err(Error::Conflict { .. }));
    assert!(conflict(late.commit()));
    let mut now = e.begin();
    assert!(conflict(now.put(b"k", b"now").and_then(|()| now.commit())));
    writing(&e, "other", "1").commit().unwrap();
    assert!(matches!(
        second.prepare([2; 16]),
        Err(Error::Conflict { .. })
    ));
    t.commit(false).unwrap();
    assert_eq!(get(&e, "k").as_deref(), Some("mine"));

    // And it conflicts, prepared too late, as a commit would.
    let t = writing(&e, "k", "x");
    writing(&e, "k", "first").commit().unwrap();
    assert!(matches!(t.prepare([3; 16]), Err(Error::Conflict { .. })));
    assert_eq!(get(&e, "k").as_deref(), Some("first"));
    writing(&e, "k", "last").commit().unwrap();
}

/// What a serializable one read stays as it read it until it commits.
#[test]
fn what_it_read_holds() {
    let e = engine();
    let conflict = |r| matches!(r, Err(Error::Conflict { .. }));
    let serializable = || {
        e.begin_with(TxnOptions {
            isolation: Isolation::Serializable,
            ..TxnOptions::default()
        })
        .unwrap()
    };
    let mut t = serializable();
    t.get(b"point").unwrap();
    t.scan(Bound::Included(b"r1"), Bound::Excluded(b"r5"))
        .unwrap()
        .for_each(drop);
    t.put(b"w", b"1").unwrap();
    let t = t.prepare([1; 16]).unwrap();
    assert!(conflict(writing(&e, "point", "x").commit()));
    assert!(conflict(writing(&e, "r3", "x").commit()));
    assert!(matches!(
        writing(&e, "r3", "x").prepare([2; 16]),
        Err(Error::Conflict { .. })
    ));
    writing(&e, "r5", "x").commit().unwrap();
    t.commit(false).unwrap();
    writing(&e, "point", "x").commit().unwrap();
    writing(&e, "r3", "x").commit().unwrap();

    // Rolled back, it holds nothing either.
    let mut t = serializable();
    t.get(b"point").unwrap();
    t.put(b"w", b"2").unwrap();
    t.prepare([3; 16]).unwrap().rollback();
    writing(&e, "point", "y").commit().unwrap();
}

/// One left undecided is found when the database is opened again, hidden
/// and in the way until decided — also after the vacuum, and once more.
#[test]
fn in_doubt_until_decided() {
    for (committed, memory) in [
        (true, 64 << 20),
        (false, 64 << 20),
        (true, 200),
        (false, 200),
    ] {
        let p = Arc::new(SimPlatform::new(3));
        let id = [7; 16];
        {
            let e = open(&p, "/a", memory).unwrap();
            writing(&e, "k0", "old").commit().unwrap();
            let mut t = e.begin();
            for i in 0..40 {
                t.put(format!("k{i}").as_bytes(), b"new").unwrap();
            }
            let mut row = vec![0; 8];
            row.extend_from_slice(b"row");
            t.append(b"head", b"stream", &row, FILL).unwrap();
            t.prepare(id).unwrap().leave();
        }
        for _ in 0..2 {
            let e = open(&p, "/a", memory).unwrap();
            assert_eq!(e.in_doubt(), [id]);
            e.vacuum().unwrap();
            assert_eq!(all(&e).len(), 1);
            let mut other = e.begin();
            let r = other.put(b"k3", b"x").and_then(|()| other.commit());
            assert!(matches!(r, Err(Error::Conflict { .. })));
        }
        let e = open(&p, "/a", memory).unwrap();
        assert!(e.decide(id, committed, FILL).unwrap());
        assert!(!e.decide(id, committed, FILL).unwrap());
        let check = |e: &Engine| {
            assert!(e.in_doubt().is_empty());
            let got = all(e);
            if committed {
                assert_eq!(got.len(), 42);
                assert_eq!(got[&b"k0"[..]], b"new");
                let entry = &got[&stream_key(b"stream", 1)];
                assert_eq!(entry[..], [&1u64.to_be_bytes()[..], b"row"].concat());
            } else {
                assert_eq!(got.len(), 1);
                assert_eq!(got[&b"k0"[..]], b"old");
            }
        };
        check(&e);
        e.vacuum().unwrap();
        check(&e);
        writing(&e, "k3", "after").commit().unwrap();
        drop(e);
        let e = open(&p, "/a", memory).unwrap();
        assert!(e.in_doubt().is_empty());
        assert_eq!(get(&e, "k3").as_deref(), Some("after"));
    }
}

/// Decided, it is not undone by a commit that fails: it stays prepared, for
/// the next opening to commit.
#[test]
fn a_commit_that_fails_leaves_it() {
    let p = Arc::new(SimPlatform::new(5));
    let e = open(&p, "/a", 64 << 20).unwrap();
    let t = writing(&e, "k", "v").prepare([1; 16]).unwrap();
    e.set_replica(true);
    assert!(matches!(t.commit(false), Err(Error::ReadOnly)));
    e.set_replica(false);
    e.vacuum().unwrap();
    assert_eq!(get(&e, "k"), None);
    drop(e);
    let e = open(&p, "/a", 64 << 20).unwrap();
    assert_eq!(e.in_doubt(), [[1; 16]]);
    e.decide([1; 16], true, FILL).unwrap();
    assert_eq!(get(&e, "k").as_deref(), Some("v"));
}

/// A branch made while one is prepared has nothing of it, and is not asked
/// about it: it is the other's.
#[test]
fn a_branch_has_none_of_it() {
    let p = Arc::new(SimPlatform::new(4));
    let e = open(&p, "/a", 64 << 20).unwrap();
    writing(&e, "k", "old").commit().unwrap();
    let t = writing(&e, "k", "new").prepare([1; 16]).unwrap();
    e.create_branch("dev").unwrap();
    let b = e.branch("dev").unwrap();
    assert!(b.in_doubt().is_empty());
    assert_eq!(get(&b, "k").as_deref(), Some("old"));
    writing(&b, "k", "there").commit().unwrap();
    t.commit(false).unwrap();
    assert_eq!(get(&e, "k").as_deref(), Some("new"));
    assert_eq!(get(&b, "k").as_deref(), Some("there"));
}

/// Transactions that write in two databases and are decided in a third, a
/// crash at every I/O operation: opened again, and what is in doubt
/// decided by whether the decision is there, each is in all three or in
/// none — those acknowledged in all.  (Small ones, ones that spill, ones
/// that fill a fresh range without the log, appends, deletes.)
#[test]
fn a_crash_leaves_all_or_nothing() {
    const TXNS: u32 = 9;
    let memory = 600;
    let run = |p: &Arc<SimPlatform>| -> (Vec<Model>, usize) {
        let mut states = vec![Model::new()];
        let mut acked = 0;
        let r = (|| -> Result<(), Error> {
            let home = open(p, "/home", memory)?;
            let stores = [open(p, "/a", memory)?, open(p, "/b", memory)?];
            let mut model = Model::new();
            for i in 1..=TXNS {
                let id = [i as u8; 16];
                let mut parts = Vec::new();
                for (n, e) in stores.iter().enumerate() {
                    let mut t = e.begin();
                    if i % 3 == 0 {
                        let (lo, hi) = (format!("f{i}/"), format!("f{i}0"));
                        t.fresh(lo.as_bytes(), hi.as_bytes());
                        for j in 0..12 {
                            let k = format!("f{i}/{j:03}");
                            t.put_new(k.as_bytes(), &[i as u8; 90])?;
                            model.insert(k.into_bytes(), vec![i as u8; 90]);
                        }
                    }
                    for j in 0..if i % 4 == 1 { 14 } else { 2 } {
                        let k = format!("k{}", (i * 5 + j) % 17);
                        t.put(k.as_bytes(), &[i as u8; 70])?;
                        model.insert(k.into_bytes(), vec![i as u8; 70]);
                    }
                    let gone = format!("k{}", (i * 7) % 17);
                    t.delete(gone.as_bytes())?;
                    model.remove(gone.as_bytes());
                    t.append(b"head", b"stream", &[0; 8], FILL)?;
                    model.insert(
                        stream_key(b"stream", u64::from(i)),
                        u64::from(i).to_be_bytes().to_vec(),
                    );
                    let _ = n;
                    parts.push(t.prepare(id)?);
                }
                let mut t = home.begin();
                t.put(&id, b"decided")?;
                states.push(model.clone());
                t.commit()?;
                for t in parts {
                    t.commit(true)?;
                }
                acked = i as usize;
                // Another's commit, now and then: what is after them in
                // the log makes them durable too.
                if i % 2 == 0 {
                    writing(&stores[0], "z", "z").commit()?;
                    writing(&stores[0], "z", "z").rollback();
                    let mut t = stores[0].begin();
                    t.delete(b"z")?;
                    t.commit()?;
                }
                if i % 4 == 0 {
                    stores[1].vacuum()?;
                }
            }
            Ok(())
        })();
        if let Err(Error::Conflict { key }) = &r {
            panic!("a conflict on {key:?}");
        }
        (states, acked)
    };
    // (The head's time differs from run to run: left out; `z` comes and
    // goes by itself.)
    let state = |e: &Engine| {
        let mut m = all(e);
        m.remove(&b"head"[..]);
        m.remove(&b"z"[..]);
        m
    };
    let dry = Arc::new(SimPlatform::new(11));
    let (states, done) = run(&dry);
    assert_eq!(done, TXNS as usize);
    let total = dry.sim_fs().op_count();
    let mut met = 0;
    for mode in [CrashMode::DropUnsynced, CrashMode::Torn] {
        for n in 1..=total {
            let p = Arc::new(SimPlatform::new(11));
            p.sim_fs().set_faults(Faults {
                crash_mode: mode,
                ..Faults::default()
            });
            p.sim_fs().crash_after_ops(n);
            let (_, acked) = run(&p);
            let at = format!("{mode:?} op {n}");
            let home = open(&p, "/home", memory).unwrap_or_else(|e| panic!("{at}: {e}"));
            let decided = all(&home).len();
            assert!(
                decided >= acked,
                "{at}: {decided} decided, {acked} acknowledged"
            );
            for dir in ["/a", "/b"] {
                // Cut again while it is decided, now and then.
                for again in [n % 7 == 0, false] {
                    if again {
                        p.sim_fs().crash_after_ops(1 + n % 23);
                    }
                    let r = (|| -> Result<(), Error> {
                        let e = open(&p, dir, memory)?;
                        let doubts = e.in_doubt();
                        assert!(doubts.len() <= 1, "{at}: {doubts:?}");
                        for id in doubts {
                            met += 1;
                            let committed = usize::from(id[0]) <= decided;
                            assert!(e.decide(id, committed, FILL)?);
                        }
                        assert_eq!(state(&e), states[decided], "{at}, {dir}");
                        e.vacuum()?;
                        assert_eq!(state(&e), states[decided], "{at}, {dir}, vacuumed");
                        Ok(())
                    })();
                    if again {
                        if p.sim_fs().crash_count() < 2 {
                            p.sim_fs().crash();
                        }
                    } else {
                        r.unwrap_or_else(|e| panic!("{at}, {dir}: {e}"));
                    }
                }
            }
        }
    }
    assert!(met > 100, "in doubt {met} times only");
}
