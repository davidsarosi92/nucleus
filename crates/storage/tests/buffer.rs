// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Buffer pool tests: caching, eviction, pinning, the copy-on-write check,
//! and concurrent use.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use nucleus_platform::real::RealPlatform;
use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Platform, Rng, SplitMix64};
use nucleus_storage::page::{read_u64_at, write_u64_at};
use nucleus_storage::{BufferPool, Error, PageId, PageType, Pager};

const USER: PageType = PageType::FIRST_USER;

fn pool(capacity: usize) -> (SimPlatform, BufferPool) {
    let p = SimPlatform::new(1);
    p.fs().create_dir_all(Path::new("/db")).unwrap();
    let pager = Arc::new(Pager::create(p.fs(), Path::new("/db/data")).unwrap());
    (p, BufferPool::new(pager, capacity))
}

/// Creates `n` pages, each holding its own id as a tag.
fn make_pages(pool: &BufferPool, n: usize) -> Vec<PageId> {
    (0..n)
        .map(|_| {
            let r = pool.create(USER).unwrap();
            let id = r.id();
            write_u64_at(r.write().unwrap().payload_mut(), 0, id.0);
            id
        })
        .collect()
}

fn tag(pool: &BufferPool, id: PageId) -> u64 {
    read_u64_at(pool.fetch(id).unwrap().read().payload(), 0)
}

#[test]
fn hits_and_misses() {
    let (_p, pool) = pool(4);
    let ids = make_pages(&pool, 2);
    assert_eq!(tag(&pool, ids[0]), ids[0].0);
    assert_eq!(tag(&pool, ids[1]), ids[1].0);
    let s = pool.stats();
    assert_eq!((s.hits, s.misses, s.evictions), (2, 0, 0));
}

#[test]
fn evicted_dirty_pages_are_written_back() {
    let (_p, pool) = pool(4);
    let ids = make_pages(&pool, 40); // ten times the capacity
    let s = pool.stats();
    assert!(s.evictions >= 36 && s.writebacks >= 36, "{s:?}");
    for id in &ids {
        assert_eq!(tag(&pool, *id), id.0);
    }
    assert!(pool.stats().misses >= 36);
}

#[test]
fn pinned_pages_stay() {
    let (_p, pool) = pool(4);
    let ids = make_pages(&pool, 10);
    let held: Vec<_> = ids[..3].iter().map(|id| pool.fetch(*id).unwrap()).collect();
    for _ in 0..5 {
        for id in &ids[3..] {
            assert_eq!(tag(&pool, *id), id.0); // churns the one unpinned frame
        }
    }
    let hits_before = pool.stats().hits;
    for r in &held {
        assert_eq!(read_u64_at(r.read().payload(), 0), r.id().0);
        drop(pool.fetch(r.id()).unwrap());
    }
    assert_eq!(pool.stats().hits, hits_before + 3); // still cached

    let fourth = pool.fetch(ids[5]).unwrap();
    assert!(matches!(pool.fetch(ids[6]), Err(Error::PoolExhausted)));
    assert!(matches!(pool.free(ids[5]), Err(Error::Pinned(_))));
    drop(fourth);
    pool.fetch(ids[6]).unwrap();
}

#[test]
fn durable_pages_must_be_copied() {
    let (_p, pool) = pool(4);
    let ids = make_pages(&pool, 2);
    pool.sync().unwrap();
    let r = pool.fetch(ids[0]).unwrap();
    assert!(matches!(r.write(), Err(Error::Immutable(_))));
    assert!(!pool.is_writable(ids[0]));
    drop(r);
    // The copy-on-write way: a new page, the old one freed.
    let copy = pool.create(USER).unwrap();
    write_u64_at(copy.write().unwrap().payload_mut(), 0, 99);
    drop(copy);
    pool.free(ids[0]).unwrap();
    pool.sync().unwrap();
    pool.pager().check().unwrap();
}

#[test]
fn flush_then_reopen() {
    let p = SimPlatform::new(1);
    p.fs().create_dir_all(Path::new("/db")).unwrap();
    let pager = Arc::new(Pager::create(p.fs(), Path::new("/db/data")).unwrap());
    let pool = BufferPool::new(pager, 8);
    let ids = make_pages(&pool, 20);
    pool.sync().unwrap();
    drop(pool);
    let pager = Arc::new(Pager::open(p.fs(), Path::new("/db/data")).unwrap());
    let pool = BufferPool::new(pager, 8);
    for id in &ids {
        assert_eq!(tag(&pool, *id), id.0);
    }
}

/// Threads read and rewrite their own pages through a pool much smaller than
/// the data, so nearly every fetch evicts something.  Every read must see the
/// thread's last write.
fn stress(platform: &dyn Platform, path: &Path) {
    stress_with(platform, path, 16, 40, 4000);
}

/// [`stress`] over a pool of `frames` (split into shards when large), each
/// thread with `per_thread` pages.
fn stress_with(
    platform: &dyn Platform,
    path: &Path,
    frames: usize,
    per_thread: usize,
    evictions: u64,
) {
    let pager = Arc::new(Pager::create(platform.fs(), path).unwrap());
    let pool = Arc::new(BufferPool::new(pager, frames));
    let threads = 8;
    // More pages per thread than frames, so even a thread running alone
    // evicts on most fetches, whatever the scheduler does.
    let mut pages: Vec<Vec<PageId>> = Vec::new();
    for _ in 0..threads {
        pages.push(make_pages(&pool, per_thread));
    }
    std::thread::scope(|s| {
        for (t, mine) in pages.iter().enumerate() {
            let pool = Arc::clone(&pool);
            s.spawn(move || {
                let rng = SplitMix64::new(t as u64);
                let mut model: BTreeMap<PageId, u64> = mine.iter().map(|id| (*id, id.0)).collect();
                for step in 0..2000u64 {
                    let id = mine[rng.below(mine.len() as u64) as usize];
                    let r = loop {
                        match pool.fetch(id) {
                            Ok(r) => break r,
                            Err(Error::PoolExhausted) => std::thread::yield_now(),
                            Err(e) => panic!("{e}"),
                        }
                    };
                    if rng.below(3) == 0 {
                        let v = (t as u64) << 32 | step;
                        write_u64_at(r.write().unwrap().payload_mut(), 0, v);
                        model.insert(id, v);
                    } else {
                        assert_eq!(read_u64_at(r.read().payload(), 0), model[&id]);
                    }
                }
            });
        }
    });
    assert!(pool.stats().evictions > evictions, "{:?}", pool.stats());
}

/// Threads reading the same pages while each read evicts another: a hit
/// found without the lock in a frame being emptied, or holding another
/// page by then, is not taken — every read sees its own page.  Two of
/// the threads write each page they fetch (its own tag again), so most
/// evictions write a page back first, a while in which a hit may come.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn shared_pages_read_under_evictions_are_their_own() {
    // 1024 frames in four shards, 3000 pages.
    let (_p, pool) = pool(1024);
    let ids = make_pages(&pool, 3000);
    pool.flush().unwrap();
    let pool = Arc::new(pool);
    let before = pool.stats();
    std::thread::scope(|s| {
        for t in 0..8u64 {
            let (pool, ids) = (Arc::clone(&pool), &ids);
            s.spawn(move || {
                let rng = SplitMix64::new(t + 100);
                for _ in 0..30_000 {
                    // Half the reads on a few hot pages, half anywhere.
                    let id = if rng.below(2) == 0 {
                        ids[rng.below(8) as usize]
                    } else {
                        ids[rng.below(ids.len() as u64) as usize]
                    };
                    let r = loop {
                        match pool.fetch(id) {
                            Ok(r) => break r,
                            Err(Error::PoolExhausted) => std::thread::yield_now(),
                            Err(e) => panic!("{e}"),
                        }
                    };
                    if t < 2 {
                        write_u64_at(r.write().unwrap().payload_mut(), 0, id.0);
                    } else {
                        assert_eq!(read_u64_at(r.read().payload(), 0), id.0);
                    }
                }
            });
        }
    });
    let s = pool.stats();
    assert!(s.evictions - before.evictions > 10_000, "{s:?}");
    assert!(s.writebacks - before.writebacks > 5_000, "{s:?}");
    assert_eq!(
        s.hits + s.misses - before.hits - before.misses,
        8 * 30_000,
        "{s:?}"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn concurrent_stress_sharded() {
    // 1024 frames: four shards, each its own clock; 8 × 1500 pages.
    let p = SimPlatform::new(2);
    p.fs().create_dir_all(Path::new("/db")).unwrap();
    stress_with(&p, Path::new("/db/data"), 1024, 1500, 4000);
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn concurrent_stress_simulated() {
    let p = SimPlatform::new(1);
    p.fs().create_dir_all(Path::new("/db")).unwrap();
    stress(&p, Path::new("/db/data"));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn concurrent_stress_real() {
    let dir = nucleus_platform::temp_dir()
        .join(format!("nucleus-pool-{}", nucleus_platform::process_id()));
    std::fs::create_dir_all(&dir).unwrap();
    stress(&RealPlatform::new().unwrap(), &dir.join("data"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn read_ahead_caches_a_run_and_keeps_what_is_cached() {
    let (_p, a) = pool(64);
    let ids = make_pages(&a, 32);
    a.flush().unwrap();
    // A second pool over the same file: one page changed in it, not yet
    // written back — newer than the file.
    let b = BufferPool::new(Arc::clone(a.pager()), 64);
    write_u64_at(
        b.fetch(ids[5]).unwrap().write().unwrap().payload_mut(),
        0,
        999,
    );
    let before = b.stats();
    b.read_ahead(&ids[..20]);
    // One read of 16 pages (READ_AHEAD), the changed one left as it was.
    assert_eq!(b.stats().misses - before.misses, 15);
    for (i, id) in ids[..16].iter().enumerate() {
        assert_eq!(tag(&b, *id), if i == 5 { 999 } else { id.0 });
    }
    let s = b.stats();
    assert_eq!((s.hits - before.hits, s.misses - before.misses), (16, 15));
    // Not consecutive, or past the file's end: nothing read.
    b.read_ahead(&[ids[20], ids[22]]);
    b.read_ahead(&[ids[31], PageId(ids[31].0 + 1)]);
    assert_eq!(b.stats().misses, s.misses);
    // A pool smaller than the run: its pages still right.
    let c = BufferPool::new(Arc::clone(a.pager()), 4);
    c.read_ahead(&ids[16..]);
    for id in &ids[16..] {
        assert_eq!(tag(&c, *id), id.0);
    }
}

/// A run read ahead shares one buffer (issue #6): a page written in the
/// pool is copied out, its neighbours and the file unchanged until it is
/// written back; a page kept while the rest of its run is evicted, hit
/// again, is copied out too — its contents the same throughout.
#[test]
fn pages_read_as_a_run_are_written_and_kept_apart() {
    let (_p, a) = pool(64);
    let ids = make_pages(&a, 48);
    a.flush().unwrap();
    let b = BufferPool::new(Arc::clone(a.pager()), 16);
    b.read_ahead(&ids[..16]);
    write_u64_at(
        b.fetch(ids[3]).unwrap().write().unwrap().payload_mut(),
        0,
        777,
    );
    for (i, id) in ids[..16].iter().enumerate() {
        assert_eq!(tag(&b, *id), if i == 3 { 777 } else { id.0 });
    }
    // Page 7 kept in use while two more runs go through the pool.
    let kept = b.fetch(ids[7]).unwrap();
    b.read_ahead(&ids[16..32]);
    b.read_ahead(&ids[32..48]);
    assert_eq!(read_u64_at(kept.read().payload(), 0), ids[7].0);
    drop(kept);
    for _ in 0..3 {
        assert_eq!(tag(&b, ids[7]), ids[7].0);
    }
    write_u64_at(
        b.fetch(ids[7]).unwrap().write().unwrap().payload_mut(),
        0,
        778,
    );
    b.flush().unwrap();
    let c = BufferPool::new(Arc::clone(a.pager()), 64);
    for (i, id) in ids.iter().enumerate() {
        let want = match i {
            3 => 777,
            7 => 778,
            _ => id.0,
        };
        assert_eq!(tag(&c, *id), want, "page {i}");
    }
}

/// A large pool costs only the pages it holds — a flush too, which went
/// through every frame and made each one (found fuzzing, PLAN.md
/// §M14.29 S2: the first checkpoint allocated the whole cache).
#[test]
fn a_flush_makes_no_frames() {
    let (_p, pool) = pool(16_384);
    make_pages(&pool, 3);
    pool.flush().unwrap();
    assert_eq!(pool.frames_made(), 3);
}

/// A pool given a lower limit gives the memory back, keeps every page's
/// contents, and grows again when the limit is raised.
#[test]
fn a_limit_gives_memory_back() {
    let (_p, pool) = pool(2048);
    let ids = make_pages(&pool, 2000);
    assert_eq!(pool.frames_made(), 2000);
    pool.set_limit(300);
    pool.trim().unwrap();
    assert!(pool.frames_made() <= 304, "{}", pool.frames_made());
    for id in &ids {
        assert_eq!(tag(&pool, *id), id.0);
    }
    assert!(pool.frames_made() <= 304, "reads stay in the limit");
    pool.set_limit(2048);
    for id in &ids {
        assert_eq!(tag(&pool, *id), id.0);
    }
    assert_eq!(pool.frames_made(), 2000);
    // Pinned pages are not taken, and a page is still found a frame.
    let pinned: Vec<_> = ids[..200].iter().map(|&i| pool.fetch(i).unwrap()).collect();
    pool.set_limit(1);
    pool.trim().unwrap();
    assert!(pool.frames_made() >= 200);
    assert_eq!(tag(&pool, ids[1999]), ids[1999].0);
    drop(pinned);
}

/// The limit moved up and down while threads read and write: every read
/// sees the thread's last write.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn limits_move_under_load() {
    let (_p, pool) = pool(1024);
    let pool = Arc::new(pool);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let threads: Vec<_> = (0..4u64)
        .map(|t| {
            let (pool, stop) = (Arc::clone(&pool), Arc::clone(&stop));
            std::thread::spawn(move || {
                let ids: Vec<PageId> = (0..200).map(|_| pool.create(USER).unwrap().id()).collect();
                let mut last = vec![0u64; ids.len()];
                let mut x = t + 1;
                let mut n = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || n < 2000 {
                    x = x
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let k = (x >> 33) as usize % ids.len();
                    let r = pool.fetch(ids[k]).unwrap();
                    if x >> 63 == 0 {
                        n += 1;
                        last[k] = n;
                        write_u64_at(r.write().unwrap().payload_mut(), 8, n);
                    } else {
                        let seen = r.read().payload()[8..16].try_into().unwrap();
                        assert_eq!(u64::from_le_bytes(seen), last[k]);
                    }
                }
            })
        })
        .collect();
    for i in 0..200 {
        pool.set_limit([32, 1024, 100, 600][i % 4]);
        pool.trim().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    assert!(pool.stats().evictions > 100);
}

/// Memory shared among pools: never more than there is, by what each is
/// asked for, and no pool starved.
#[test]
fn memory_is_shared_by_use() {
    use nucleus_storage::buffer::{Use, share};
    let of = |pages, asked, missed| Use {
        pages,
        asked,
        missed,
    };
    // Alone, or with idle ones: all of it to grow in.
    let s = share(10_000, 100, &[of(5000, 1000, 10), of(100, 0, 0)]);
    assert!(s[0] > 7000 && s.iter().sum::<usize>() <= 10_000, "{s:?}");
    // Full, and another begins to read: it gets room at once, more as it
    // is asked for more.
    let s = share(10_000, 100, &[of(9900, 1000, 0), of(100, 1000, 100)]);
    assert!(s[1] >= 250 && s.iter().sum::<usize>() <= 10_000, "{s:?}");
    // Both could use it all: by how much each is asked for.
    let s = share(10_000, 100, &[of(9000, 3000, 9), of(9000, 1000, 9)]);
    assert!(s[0] > 2 * s[1] && s[1] > 2000, "{s:?}");
    assert!(s.iter().sum::<usize>() <= 10_000);
    // More pools than memory: each its least.
    assert_eq!(share(100, 100, &[of(0, 0, 0); 3]), [100; 3]);
    assert!(share(100, 100, &[]).is_empty());
}

/// gh #81: a page frozen, then freed before it was written, is written by
/// the flush tried again after the disk was full.
#[test]
fn a_flush_that_found_no_space_writes_every_page_when_tried_again() {
    let (p, pool) = pool(64);
    let ids = make_pages(&pool, 20);
    let frozen = pool.pager().freeze(&[]).unwrap();
    pool.hold_freed_frozen();
    for id in &ids {
        pool.free(*id).unwrap(); // the cache lets go of each
    }
    p.sim_fs().set_capacity(Some(p.sim_fs().used() + 8192));
    assert!(pool.flush_frozen().unwrap_err().is_no_space());
    assert!(pool.flush_frozen().unwrap_err().is_no_space());
    p.sim_fs().set_capacity(None);
    pool.flush_frozen().unwrap();
    pool.pager().commit_frozen(&frozen).unwrap();
    drop(pool);
    let pager = Pager::open(p.fs(), Path::new("/db/data")).unwrap();
    for id in ids {
        assert_eq!(read_u64_at(pager.read_page(id).unwrap().payload(), 0), id.0);
    }
}
