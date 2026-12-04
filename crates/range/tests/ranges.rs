//! The ranged KV (PLAN.md §M18 S1): reads and writes through it are the
//! store's, whatever the ranges and however they change under running
//! transactions; the ranges' records and memory agree; a reopened
//! database and a branch have their ranges.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, KvTxn, Options, TxnOptions};
use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Rng, SplitMix64};
use nucleus_range::{Descriptor, Ranged};

fn db() -> Arc<dyn Kv> {
    Arc::new(Database::open_in_memory(Options::default()).unwrap())
}

fn key(n: u64) -> Vec<u8> {
    format!("k{n:04}").into_bytes()
}

fn all(t: &dyn KvTxn, s: Bound<&[u8]>, e: Bound<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    t.scan(s, e).unwrap().map(Result::unwrap).collect()
}

fn chunks(t: &dyn KvTxn, s: Bound<&[u8]>, e: Bound<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut c = t.scan_chunks(s, e).unwrap();
    let mut out = nucleus_kv::Chunk::default();
    let mut v = Vec::new();
    while c.next_chunk(&mut out).unwrap() {
        for i in 0..out.len() {
            v.push((out.key(i).to_vec(), out.value(i).to_vec()));
        }
    }
    v
}

/// The user's keys only (the ranges' records are the ranged store's).
fn user(v: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<(Vec<u8>, Vec<u8>)> {
    v.into_iter()
        .filter(|(k, _)| k.first() == Some(&b'k'))
        .collect()
}

#[test]
fn a_new_database_has_one_range_and_keeps_its_changes() {
    let r = Ranged::new(db()).unwrap();
    let s = r.store();
    assert_eq!(s.ranges().len(), 1);
    assert_eq!(*s.ranges()[0], Descriptor::whole(1, 1));
    let (l, rr) = s.split(b"m", false).unwrap().unwrap();
    assert_eq!((l.id, rr.id), (1, 2));
    assert_eq!((l.generation, rr.generation), (2, 2));
    assert!(
        s.split(b"m", false).unwrap().is_none(),
        "a range starts there"
    );
    s.split(b"f", false).unwrap().unwrap();
    s.check().unwrap();
    assert_eq!(s.ranges().len(), 3);
    let m = s.merge(b"a", false).unwrap().unwrap();
    assert_eq!(m.id, 1);
    assert_eq!(m.end.as_deref(), Some(&b"m"[..]));
    assert_eq!(m.generation, 4);
    s.check().unwrap();
    // A split by hand is sticky: a merge leaves it unless forced.
    s.split(b"t", true).unwrap().unwrap();
    assert!(s.merge(b"m", false).unwrap().is_none());
    assert!(s.merge(b"m", true).unwrap().is_some());
    assert!(s.merge(b"zz", false).unwrap().is_none(), "the last range");
    s.check().unwrap();
}

#[test]
fn a_stale_cache_is_refused_and_corrected() {
    let r = Ranged::new(db()).unwrap();
    let mut t = r.begin(TxnOptions::default()).unwrap();
    t.put(&key(1), b"a").unwrap();
    t.put(&key(9), b"b").unwrap();
    // The router knows the one range; split under the transaction.
    r.store().split(&key(5), false).unwrap();
    assert_eq!(r.router().refused(), 0);
    assert_eq!(t.get(&key(9)).unwrap().as_deref(), Some(&b"b"[..]));
    assert_eq!(
        r.router().refused(),
        1,
        "the old range's generation refused"
    );
    assert_eq!(t.get(&key(1)).unwrap().as_deref(), Some(&b"a"[..]));
    assert_eq!(
        user(all(t.as_ref(), Bound::Unbounded, Bound::Unbounded)).len(),
        2
    );
    t.commit().unwrap();
}

#[test]
fn ranges_survive_a_reopen_and_a_branch_has_its_parents() {
    let p = Arc::new(SimPlatform::new(7));
    let open = || -> Arc<dyn Kv> {
        Arc::new(
            Database::open_on(Arc::clone(&p) as _, Path::new("/db"), Options::default()).unwrap(),
        )
    };
    let before = {
        let r = Ranged::new(open()).unwrap();
        r.store().split(b"g", false).unwrap();
        r.store().split(b"p", true).unwrap();
        let branch = r.create_branch("dev").unwrap();
        let b = Ranged::new(Arc::clone(&branch)).unwrap();
        // (A new handle on the branch: its own authority, the same records.)
        assert_eq!(b.store().ranges(), r.store().ranges());
        b.store().split(b"x", false).unwrap();
        assert_eq!(r.store().ranges().len(), 3, "the branch's split is its own");
        r.store().ranges()
    };
    let r = Ranged::new(open()).unwrap();
    assert_eq!(r.store().ranges(), before);
    assert!(r.store().ranges()[2].sticky);
}

/// Random reads and writes on the store and through a ranged handle of a
/// copy of it, ranges split and merged at random between operations —
/// inside transactions too, so their caches go stale: every read the
/// same.
#[test]
fn reads_through_changing_ranges_are_the_stores() {
    nucleus_platform::harness::run("ranged kv", 8, |seed| {
        let rng = SplitMix64::new(seed);
        let plain = db();
        let ranged = Ranged::new(db()).unwrap();
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for _round in 0..60 {
            let mut a = plain.begin(TxnOptions::default()).unwrap();
            let mut b = ranged.begin(TxnOptions::default()).unwrap();
            for _ in 0..(1 + rng.below(12)) {
                let k = key(rng.below(200));
                match rng.below(10) {
                    0..=4 => {
                        let v = rng.next_u64().to_be_bytes().to_vec();
                        a.put(&k, &v).unwrap();
                        b.put(&k, &v).unwrap();
                        model.insert(k, v);
                    }
                    5 => {
                        a.delete(&k).unwrap();
                        b.delete(&k).unwrap();
                        model.remove(&k);
                    }
                    6 => assert_eq!(a.get(&k).unwrap(), b.get(&k).unwrap()),
                    7 => {
                        let e = key(rng.below(200));
                        let (s, e) = if k <= e { (k, e) } else { (e, k) };
                        let bounds = |x: &[u8], y: &[u8], i: u64| match i {
                            0 => (Bound::Included(x.to_vec()), Bound::Excluded(y.to_vec())),
                            1 => (Bound::Excluded(x.to_vec()), Bound::Included(y.to_vec())),
                            2 => (Bound::Included(x.to_vec()), Bound::Unbounded),
                            _ => (Bound::Unbounded, Bound::Excluded(y.to_vec())),
                        };
                        let (s, e) = bounds(&s, &e, rng.below(4));
                        let (sb, eb) =
                            (s.as_ref().map(Vec::as_slice), e.as_ref().map(Vec::as_slice));
                        let want = user(all(a.as_ref(), sb, eb));
                        assert_eq!(want, user(all(b.as_ref(), sb, eb)));
                        assert_eq!(want, user(chunks(b.as_ref(), sb, eb)));
                        assert_eq!(
                            all(b.as_ref(), sb, eb).first().cloned(),
                            b.first(sb, eb).unwrap()
                        );
                    }
                    8 => {
                        let keys: Vec<Vec<u8>> = (0..4).map(|_| key(rng.below(200))).collect();
                        let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
                        let (mut x, mut y) = (Vec::new(), Vec::new());
                        a.get_many(&refs, &mut x).unwrap();
                        b.get_many(&refs, &mut y).unwrap();
                        assert_eq!(x, y);
                    }
                    _ => {
                        // The ranges change under the open transaction.
                        let at = key(rng.below(200));
                        if rng.below(2) == 0 {
                            ranged.store().split(&at, rng.below(4) == 0).unwrap();
                        } else {
                            ranged.store().merge(&at, rng.below(2) == 0).unwrap();
                        }
                    }
                }
            }
            a.commit().unwrap();
            b.commit().unwrap();
        }
        ranged.store().check().unwrap();
        let t = ranged.begin(TxnOptions::default()).unwrap();
        let got = user(all(t.as_ref(), Bound::Unbounded, Bound::Unbounded));
        let want: Vec<_> = model.into_iter().collect();
        assert_eq!(got, want);
        // A seek across ranges.
        let mut c = t
            .scan_chunks(Bound::Included(&key(0)[..]), Bound::Unbounded)
            .unwrap();
        c.seek(&key(150)).unwrap();
        let mut out = nucleus_kv::Chunk::default();
        if c.next_chunk(&mut out).unwrap() {
            assert!(out.key(0) >= &key(150)[..]);
        }
    });
}
