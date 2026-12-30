// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The keyspace cut into ranges (PLAN.md §M18, D26).
//!
//! A range is a span of keys and its [`Descriptor`]; on one node ranges
//! are logical — their keys stay in the one store, a split or a merge is
//! a transaction over descriptors and moves nothing.  [`Ranged`] is a
//! [`Kv`] beside the local one (principle 12: the KV implementation is
//! registered, the layers above unchanged): its transactions cut every
//! read and write by range through a location cache, and send each part
//! to the range's server — on one node a check against the ranges as
//! they are ([`RangeStore::serve`]) — which refuses a part cut for
//! another generation, naming the range holding its key now; the router
//! corrects its cache and cuts the part again (CockroachDB's
//! `DistSender`, TiKV's region cache and `EpochNotMatch`).  A scan is cut
//! at each range's end and goes on in the next range, looked up then.
//!
//! What the parts run on is the store's transaction, one under them all:
//! commits stay atomic across ranges as the store's are, until §M21's
//! intents and transaction records replace that when ranges live apart.

pub mod desc;
mod load;
mod store;

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, SystemTime};

use nucleus_kv::{
    Branch, Chunk, Fill, KeyLayout, Kv, KvChunks, KvIter, KvRead, KvTxn, RangeInfo, Result,
    Scratch, Timestamp, TxnOptions, WriteWatch,
};
use nucleus_platform::{Rng, SplitMix64};

pub use desc::Descriptor;
pub use load::{Load, LoadRules, Verdict, bottleneck_cuts, reseed_thread};
pub use store::{Balanced, Mismatch, RangeStore, Sizes};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The ranges' authority of each open branch in this process, by its
/// database's instance and the branch's name: one per branch, whatever
/// handles are made on it.
static STORES: Mutex<BTreeMap<(u64, String), Weak<RangeStore>>> = Mutex::new(BTreeMap::new());

fn store_of(kv: &Arc<dyn Kv>) -> Result<Arc<RangeStore>> {
    let instance = kv.instance();
    if instance == 0 {
        // Not told apart: a store of its own.
        return Ok(Arc::new(RangeStore::open(Arc::clone(kv))?));
    }
    let key = (instance, kv.branch_name());
    let mut stores = lock(&STORES);
    if let Some(s) = stores.get(&key).and_then(Weak::upgrade) {
        return Ok(s);
    }
    stores.retain(|_, w| w.strong_count() > 0);
    let s = Arc::new(RangeStore::open(Arc::clone(kv))?);
    stores.insert(key, Arc::downgrade(&s));
    Ok(s)
}

/// The ranges' authorities of `instance`'s branches open in this process.
fn stores_of(instance: u64) -> Vec<Arc<RangeStore>> {
    lock(&STORES)
        .range((instance, String::new())..)
        .take_while(|((i, _), _)| *i == instance)
        .filter_map(|(_, w)| w.upgrade())
        .collect()
}

/// The periodic size check in the background (PLAN.md §M18 S3): every
/// so often a [`RangeStore::balance`] pass over each branch of its
/// database open in this process.  Stopped when dropped.
pub struct Balancer {
    stop: Arc<(Mutex<bool>, std::sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Balancer {
    fn start(
        instance: u64,
        own: Weak<RangeStore>,
        sizes: Sizes,
        load: LoadRules,
        every: Duration,
    ) -> Self {
        let stop = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let s = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("ranges".into())
            .spawn(move || {
                loop {
                    let (flag, cv) = &*s;
                    let stopped = cv
                        .wait_timeout_while(lock(flag), every, |stopped| !*stopped)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                    if *stopped {
                        return;
                    }
                    drop(stopped);
                    let stores = if instance == 0 {
                        own.upgrade().into_iter().collect()
                    } else {
                        stores_of(instance)
                    };
                    for st in stores {
                        if let Err(e) = st.balance(sizes, load) {
                            eprintln!("nucleus: the ranges' size check: {e}");
                        }
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Balancer {
    fn drop(&mut self) {
        let (flag, cv) = &*self.stop;
        *lock(flag) = true;
        cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Where requests go: a location cache in front of the ranges' servers.
pub struct Router {
    store: Arc<RangeStore>,
    /// The ranges as this router last heard of them, by end key.
    cache: RwLock<BTreeMap<Vec<u8>, Arc<Descriptor>>>,
    /// Parts refused and cut again (for tests and `nc_catalog`).
    refused: std::sync::atomic::AtomicU64,
}

impl Router {
    fn new(store: Arc<RangeStore>) -> Self {
        Self {
            store,
            cache: RwLock::new(BTreeMap::new()),
            refused: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn cached(&self, key: &[u8]) -> Option<Arc<Descriptor>> {
        let c = self.cache.read().unwrap_or_else(|e| e.into_inner());
        c.range((Bound::Excluded(desc::key_order(key)), Bound::Unbounded))
            .next()
            .map(|(_, d)| Arc::clone(d))
            .filter(|d| d.contains(key))
    }

    /// Notes `d`, dropping what it overlaps.
    fn learn(&self, d: &Arc<Descriptor>) {
        let mut c = self.cache.write().unwrap_or_else(|e| e.into_inner());
        // Kept: the ranges apart from it.
        c.retain(|_, o| {
            o.end.as_deref().is_some_and(|e| e <= d.start.as_slice())
                || d.end.as_deref().is_some_and(|e| e <= o.start.as_slice())
        });
        c.insert(d.order(), Arc::clone(d));
    }

    /// The range holding `key`, as its server agrees: looked up when not
    /// cached, cut again when refused.
    pub fn route(&self, key: &[u8]) -> Arc<Descriptor> {
        self.route_request(key, None)
    }

    /// [`route`](Self::route) for a scan from `key` to `end` (`None`: no
    /// end), so its server counts it as one.
    pub fn route_scan(&self, key: &[u8], end: Option<&[u8]>) -> Arc<Descriptor> {
        self.route_request(key, Some(end))
    }

    fn route_request(&self, key: &[u8], span: Option<Option<&[u8]>>) -> Arc<Descriptor> {
        let mut d = match self.cached(key) {
            Some(d) => d,
            None => {
                let d = self.store.holding(key);
                self.learn(&d);
                d
            }
        };
        loop {
            let served = match span {
                None => self.store.serve(d.id, d.generation, key),
                Some(end) => self.store.serve_scan(d.id, d.generation, key, end),
            };
            match served {
                Ok(()) => return d,
                Err(Mismatch(now)) => {
                    self.refused
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.learn(&now);
                    d = now;
                }
            }
        }
    }

    /// How many parts were refused and cut again.
    pub fn refused(&self) -> u64 {
        self.refused.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Splits and merges made at random after commits — what the tests run
/// every suite under (ranges a few keys each, changing under running
/// transactions).
struct Chaos {
    rng: SplitMix64,
    /// In a thousand: a commit's split.
    split: u64,
    /// In a thousand: a commit's merge.
    merge: u64,
}

/// A [`Kv`] whose keyspace is cut into ranges (PLAN.md §M18).
pub struct Ranged {
    inner: Arc<dyn Kv>,
    router: Arc<Router>,
    /// Handles on the router for its transactions, one a counter stripe:
    /// a transaction counts a reference on its thread's, not on one all
    /// threads write (PLAN.md §M18 S5).
    handles: Vec<Arc<Handle>>,
    chaos: Option<Arc<Mutex<Chaos>>>,
    layout: Option<Arc<dyn KeyLayout>>,
}

/// A reference to a router on a cache line of its own.
#[repr(align(128))]
struct Handle(Arc<Router>);

impl std::ops::Deref for Handle {
    type Target = Router;
    fn deref(&self) -> &Router {
        &self.0
    }
}

impl Ranged {
    /// `kv` cut into ranges: its branch's ranges, as its records hold them.
    pub fn new(kv: Arc<dyn Kv>) -> Result<Self> {
        let store = store_of(&kv)?;
        // A layout given to another handle on the branch holds here too.
        let layout = store.layout();
        let router = Arc::new(Router::new(store));
        let handles = (0..load::STRIPES)
            .map(|_| Arc::new(Handle(Arc::clone(&router))))
            .collect();
        Ok(Self {
            inner: kv,
            router,
            handles,
            chaos: None,
            layout,
        })
    }

    /// [`Ranged::new`], with a split after about `split` commits in a
    /// thousand (at a key the commit wrote) and a merge after `merge` in a
    /// thousand, chosen from `seed`: for tests.
    pub fn with_chaos(kv: Arc<dyn Kv>, seed: u64, split: u64, merge: u64) -> Result<Self> {
        let mut r = Self::new(kv)?;
        r.chaos = Some(Arc::new(Mutex::new(Chaos {
            rng: SplitMix64::new(seed),
            split,
            merge,
        })));
        Ok(r)
    }

    /// Where its ranges may end, as the layer above lays out its keys
    /// (the SQL layer's: `nucleus_sql::ranges::layout()`) — for its
    /// branch's ranges and the branches reached through it.
    pub fn with_layout(mut self, layout: Arc<dyn KeyLayout>) -> Self {
        self.store().set_layout(Arc::clone(&layout));
        self.layout = Some(layout);
        self
    }

    /// Splits and merges its database's ranges by size and load from now
    /// on, a pass every `every` ([`Balancer`]) until the handle is
    /// dropped.
    pub fn balance_every(&self, sizes: Sizes, load: LoadRules, every: Duration) -> Balancer {
        Balancer::start(
            self.inner.instance(),
            Arc::downgrade(self.store()),
            sizes,
            load,
            every,
        )
    }

    /// Its ranges' authority.
    pub fn store(&self) -> &Arc<RangeStore> {
        &self.router.store
    }

    /// Its router.
    pub fn router(&self) -> &Arc<Router> {
        &self.router
    }

    fn wrap(&self, kv: Arc<dyn Kv>) -> Result<Arc<dyn Kv>> {
        let mut r = Self::new(kv)?;
        r.chaos.clone_from(&self.chaos);
        if let Some(l) = &self.layout {
            r = r.with_layout(Arc::clone(l));
        }
        Ok(Arc::new(r))
    }

    fn txn(&self, inner: Box<dyn KvTxn>) -> Box<dyn KvTxn> {
        let stripe = load::stripe();
        Box::new(RangedTxn {
            inner,
            router: Arc::clone(&self.handles[stripe % self.handles.len()]),
            chaos: self.chaos.clone(),
            written: Vec::new(),
            last: std::cell::Cell::new(0),
            stripe,
        })
    }
}

impl Kv for Ranged {
    fn begin(&self, opts: TxnOptions) -> Result<Box<dyn KvTxn>> {
        Ok(self.txn(self.inner.begin(opts)?))
    }
    fn begin_local(&self) -> Result<Box<dyn KvTxn>> {
        Ok(self.txn(self.inner.begin_local()?))
    }
    fn is_replica(&self) -> bool {
        self.inner.is_replica()
    }
    fn checkpoint(&self) -> Result<()> {
        self.inner.checkpoint()
    }
    fn wall_clock(&self) -> SystemTime {
        self.inner.wall_clock()
    }
    fn elapsed(&self) -> Duration {
        self.inner.elapsed()
    }
    fn back_off(&self, attempt: u32) {
        self.inner.back_off(attempt);
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d);
    }
    fn random_bytes(&self, buf: &mut [u8]) {
        self.inner.random_bytes(buf);
    }
    fn parallelism(&self) -> usize {
        self.inner.parallelism()
    }
    fn instance(&self) -> u64 {
        self.inner.instance()
    }
    fn database_instance(&self) -> u64 {
        self.inner.database_instance()
    }
    fn scratch(&self) -> Result<Box<dyn Scratch>> {
        self.inner.scratch()
    }
    fn vacuum(&self) -> Result<u64> {
        self.inner.vacuum()
    }
    fn vacuum_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        self.inner.vacuum_range(start, end)
    }
    fn snapshot_at(&self, time: SystemTime) -> Result<Timestamp> {
        self.inner.snapshot_at(time)
    }
    fn commit_time(&self, ts: Timestamp) -> Result<Option<SystemTime>> {
        self.inner.commit_time(ts)
    }
    fn reach(&self) -> Result<Option<(Timestamp, SystemTime)>> {
        self.inner.reach()
    }
    fn history_time(&self) -> Duration {
        self.inner.history_time()
    }
    fn keeps_history(&self) -> bool {
        self.inner.keeps_history()
    }
    fn newest(&self) -> Option<Timestamp> {
        self.inner.newest()
    }
    fn vacuum_background(&self, go_on: &mut dyn FnMut() -> bool) -> Result<u64> {
        self.inner.vacuum_background(go_on)
    }
    fn activity(&self) -> u64 {
        self.inner.activity()
    }
    fn running(&self) -> usize {
        self.inner.running()
    }
    fn branch_name(&self) -> String {
        self.inner.branch_name()
    }
    fn branches(&self) -> Result<Vec<Branch>> {
        self.inner.branches()
    }
    fn branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        self.wrap(self.inner.branch(name)?)
    }
    fn create_branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        self.wrap(self.inner.create_branch(name)?)
    }
    fn create_branch_at(&self, name: &str, at: Timestamp) -> Result<Arc<dyn Kv>> {
        self.wrap(self.inner.create_branch_at(name, at)?)
    }
    fn drop_branch(&self, name: &str) -> Result<()> {
        self.inner.drop_branch(name)
    }
    fn reset_branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        self.wrap(self.inner.reset_branch(name)?)
    }
    fn changed_since(&self, base: &str) -> Result<Option<Vec<nucleus_kv::KeyRange>>> {
        self.inner.changed_since(base)
    }
    fn vacuum_wanted(&self) -> bool {
        self.inner.vacuum_wanted()
    }
    fn garbage_due(&self) -> bool {
        self.inner.garbage_due()
    }
    fn vacuum_garbage(&self, go_on: &mut dyn FnMut() -> bool) -> Result<u64> {
        self.inner.vacuum_garbage(go_on)
    }
    fn encrypted(&self) -> bool {
        self.inner.encrypted()
    }
    fn rekey(&self, key: nucleus_kv::PageCipher) -> Result<()> {
        self.inner.rekey(key)
    }
    fn rekey_state(&self) -> nucleus_kv::Rekey {
        self.inner.rekey_state()
    }
    fn reseal_background(&self, go_on: &mut dyn FnMut() -> bool) -> Result<nucleus_kv::Rekey> {
        self.inner.reseal_background(go_on)
    }
    fn mirror(&self, pairs: &[(Vec<u8>, Vec<u8>)]) -> Result<Box<dyn std::any::Any + Send + Sync>> {
        self.inner.mirror(pairs)
    }
    fn watch(&self, start: &[u8], end: &[u8]) {
        self.inner.watch(start, end);
    }
    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        self.inner.wait_appended(head, after, timeout)
    }
    fn watch_writes(&self, ranges: Vec<(Vec<u8>, Vec<u8>)>) -> Option<WriteWatch> {
        self.inner.watch_writes(ranges)
    }
    fn watch_writes_keyed(
        &self,
        ranges: Vec<(Vec<u8>, Vec<u8>)>,
        keys: (Vec<u8>, Vec<u8>),
        ignored: (Vec<u8>, Vec<u8>),
    ) -> Option<WriteWatch> {
        self.inner.watch_writes_keyed(ranges, keys, ignored)
    }
    fn write_watches(&self) -> usize {
        self.inner.write_watches()
    }
    fn scrub(
        &self,
        ranges: &[(Vec<u8>, Vec<u8>)],
        wait: Duration,
    ) -> Result<Option<nucleus_kv::Scrub>> {
        self.inner.scrub(ranges, wait)
    }
    fn files(&self) -> Option<&dyn nucleus_platform::FileSystem> {
        self.inner.files()
    }
    fn find_bytes(&self, needles: &[Vec<u8>]) -> Result<Option<u64>> {
        self.inner.find_bytes(needles)
    }
    fn ranges(&self) -> Result<Option<Vec<RangeInfo>>> {
        Ok(Some(
            self.store()
                .ranges()
                .iter()
                .map(|d| RangeInfo {
                    id: d.id,
                    start: d.start.clone(),
                    end: d.end.clone(),
                    generation: d.generation,
                    sticky: d.sticky,
                    forced: d.forced,
                    bytes: self.store().size(d).ok().flatten(),
                    load: self.store().load(d.id),
                })
                .collect(),
        ))
    }
    fn split_range(&self, at: &[u8]) -> Result<bool> {
        if at.is_empty() || at.starts_with(desc::PREFIX) {
            return Err(nucleus_kv::Error::Storage(
                "a range may not start there: the first range's start, or the ranges' own records"
                    .into(),
            ));
        }
        Ok(self.store().split(at, true)?.is_some())
    }
    fn unsplit_range(&self, at: &[u8]) -> Result<bool> {
        self.store().unsplit(at)
    }
}

/// The keys a chaotic transaction keeps to split at, at most.
const WRITTEN_KEPT: usize = 8;

/// A transaction of a [`Ranged`]: each part routed, run on the store's
/// transaction.
struct RangedTxn {
    inner: Box<dyn KvTxn>,
    router: Arc<Handle>,
    chaos: Option<Arc<Mutex<Chaos>>>,
    /// Keys it wrote, for its chaos to split at.
    written: Vec<Vec<u8>>,
    /// The range of its thread's view it routed to last, tried first (a row and
    /// its index entries, a scan's next piece, often share one).
    last: std::cell::Cell<usize>,
    /// Its thread's stripe of the ranges' counters.
    stripe: usize,
}

/// The most views a thread keeps (one a store it routed in: a branch's,
/// a test's).
const THREAD_VIEWS: usize = 8;

thread_local! {
    /// Each thread's location cache: a view of the ranges a store, by the
    /// store's id — taken once a change, not per transaction (a view held
    /// by a transaction cost each one a lock and two counts on lines all
    /// threads wrote: 6 % on statements of one read, PLAN.md §M18 S5).
    static VIEWS: std::cell::RefCell<Vec<(u64, Arc<store::View>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// This thread's view of store `id`'s ranges, of whatever epoch.
fn thread_view(id: u64) -> Option<Arc<store::View>> {
    VIEWS.with(|v| {
        v.borrow()
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, v)| Arc::clone(v))
    })
}

/// This thread's view of store `id`'s ranges, now `view` (the oldest
/// other dropped past [`THREAD_VIEWS`]).
fn set_thread_view(id: u64, view: Arc<store::View>) {
    VIEWS.with(|v| {
        let mut v = v.borrow_mut();
        v.retain(|(i, _)| *i != id);
        if v.len() >= THREAD_VIEWS {
            v.remove(0);
        }
        v.push((id, view));
    });
}

impl RangedTxn {
    /// Routes a request at `key` (`span`: a scan's, as
    /// [`RangeStore::serve_scan`]) to its range's server, counted there;
    /// the range when `want`.  Its thread's view of the ranges is its
    /// location cache: of the store's epoch now, every range in it is as
    /// it was —
    /// the servers' check of each one's generation, short-cut on one node
    /// by one load of a word only a split or a merge writes (PLAN.md §M18
    /// S5: the router's cost).  Else the range it names is checked by its
    /// server, refused and cut again when it changed, and the view taken
    /// afresh.
    fn route_in(
        &self,
        key: &[u8],
        span: Option<Option<&[u8]>>,
        want: bool,
    ) -> Option<Arc<Descriptor>> {
        let store = &self.router.store;
        loop {
            let now = store.epoch();
            // The common case in the thread's view, borrowed: nothing
            // shared is written but the range's own counter.
            let routed = VIEWS.with(|views| {
                let views = views.borrow();
                let v = views
                    .iter()
                    .find(|(id, v)| *id == store.id() && v.epoch == now)?;
                let v = &v.1;
                let mut i = self.last.get();
                if !v.holds(i, key) {
                    i = v.index(key);
                    self.last.set(i);
                }
                let (d, load) = v.range(i).expect("the ranges cover every key");
                load.note_on(self.stripe, key, span);
                Some(want.then(|| Arc::clone(d)))
            });
            if let Some(d) = routed {
                return d;
            }
            if let Some(v) = thread_view(store.id()) {
                let (d, load) = v.holding(key);
                match store.serve_as(d, key, span) {
                    Ok(()) => {
                        load.note_on(self.stripe, key, span);
                        let d = Arc::clone(d);
                        set_thread_view(store.id(), store.view());
                        return want.then_some(d);
                    }
                    Err(Mismatch(_)) => {
                        self.router
                            .refused
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            set_thread_view(store.id(), store.view());
        }
    }

    fn route_key(&self, key: &[u8]) {
        self.route_in(key, None, false);
    }

    fn note(&mut self, key: &[u8]) {
        if self.chaos.is_some() && self.written.len() < WRITTEN_KEPT {
            self.written.push(key.to_vec());
        }
    }

    fn pieces<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>, validated: bool) -> Pieces<'a> {
        Pieces {
            txn: self,
            next: Some(own(start)),
            end: own(end),
            validated,
        }
    }
}

fn own(b: Bound<&[u8]>) -> Bound<Vec<u8>> {
    match b {
        Bound::Included(k) => Bound::Included(k.to_vec()),
        Bound::Excluded(k) => Bound::Excluded(k.to_vec()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn borrow(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(k) => Bound::Included(k.as_slice()),
        Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// A scan's ranges, one after another: each piece's bounds, the scan's
/// cut at the range's end, the next looked up when it is reached.
struct Pieces<'a> {
    txn: &'a RangedTxn,
    /// Where the next piece starts (`None`: done).
    next: Option<Bound<Vec<u8>>>,
    end: Bound<Vec<u8>>,
    validated: bool,
}

impl Pieces<'_> {
    /// The next piece's bounds, routed — as its range's server runs it:
    /// within the range's keys alone, all it holds once ranges live apart
    /// ([`served`]); `None` at the end.
    fn advance(&mut self) -> Option<(Bound<Vec<u8>>, Bound<Vec<u8>>)> {
        let start = self.next.take()?;
        let at: &[u8] = match &start {
            Bound::Included(k) | Bound::Excluded(k) => k,
            Bound::Unbounded => &[],
        };
        // Past the scan's end: nothing.
        match (&start, &self.end) {
            (Bound::Included(s), Bound::Excluded(e)) if s >= e => return None,
            (Bound::Excluded(s) | Bound::Included(s), Bound::Included(e)) if s > e => return None,
            (Bound::Excluded(s), Bound::Excluded(e)) if s >= e => return None,
            _ => {}
        }
        let scan_end = match &self.end {
            Bound::Included(k) | Bound::Excluded(k) => Some(k.as_slice()),
            Bound::Unbounded => None,
        };
        let d = self
            .txn
            .route_in(at, Some(scan_end), true)
            .expect("a range wanted");
        let (end, rest) = match (&d.end, &self.end) {
            (None, e) => (e.clone(), None),
            (Some(de), Bound::Unbounded) => (Bound::Excluded(de.clone()), Some(de.clone())),
            (Some(de), Bound::Excluded(e) | Bound::Included(e)) if de > e => {
                (self.end.clone(), None)
            }
            (Some(de), Bound::Excluded(e)) if de == e => (self.end.clone(), None),
            (Some(de), _) => (Bound::Excluded(de.clone()), Some(de.clone())),
        };
        self.next = rest.map(Bound::Included);
        Some(served(start, end, &d))
    }
}

/// `[start, end)` within range `d`'s keys: what its server reads.
fn served(
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
    d: &Descriptor,
) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let start = match start {
        Bound::Unbounded => Bound::Included(d.start.clone()),
        Bound::Included(k) | Bound::Excluded(k) if k < d.start => Bound::Included(d.start.clone()),
        b => b,
    };
    let end = match (end, &d.end) {
        (e, None) => e,
        (Bound::Unbounded, Some(de)) => Bound::Excluded(de.clone()),
        (Bound::Included(k) | Bound::Excluded(k), Some(de)) if k >= *de => {
            Bound::Excluded(de.clone())
        }
        (e, _) => e,
    };
    (start, end)
}

/// A scan over [`Pieces`].
struct RangedScan<'a> {
    pieces: Pieces<'a>,
    cur: Option<KvIter<'a>>,
}

impl Iterator for RangedScan<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(it) = &mut self.cur {
                if let Some(e) = it.next() {
                    return Some(e);
                }
                self.cur = None;
            }
            let (s, e) = self.pieces.advance()?;
            let inner = &self.pieces.txn.inner;
            let it = if self.pieces.validated {
                inner.scan_validated(borrow(&s), borrow(&e))
            } else {
                inner.scan(borrow(&s), borrow(&e))
            };
            match it {
                Ok(it) => self.cur = Some(it),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// A chunked scan over [`Pieces`].
struct RangedChunks<'a> {
    pieces: Pieces<'a>,
    cur: Option<Box<dyn KvChunks + 'a>>,
    count_only: bool,
    escaped: bool,
}

impl<'a> RangedChunks<'a> {
    /// The current piece, the next one opened when none is: `None` at the
    /// end.
    fn current(&mut self) -> Result<Option<&mut Box<dyn KvChunks + 'a>>> {
        if self.cur.is_none() {
            let Some((s, e)) = self.pieces.advance() else {
                return Ok(None);
            };
            let inner = &self.pieces.txn.inner;
            let mut c = if self.pieces.validated {
                inner.scan_chunks_validated(borrow(&s), borrow(&e))?
            } else {
                inner.scan_chunks(borrow(&s), borrow(&e))?
            };
            if self.count_only {
                c.count_only();
            }
            if self.escaped {
                c.escaped_keys();
            }
            self.cur = Some(c);
        }
        Ok(self.cur.as_mut())
    }
}

impl KvChunks for RangedChunks<'_> {
    fn next_chunk(&mut self, out: &mut Chunk) -> Result<bool> {
        loop {
            let Some(c) = self.current()? else {
                out.clear();
                return Ok(false);
            };
            if c.next_chunk(out)? {
                return Ok(true);
            }
            self.cur = None;
        }
    }

    fn next_chunk_where(
        &mut self,
        out: &mut Chunk,
        entries: usize,
        want: Option<&dyn Fn(&[u8]) -> bool>,
        skipped: &mut usize,
        most: usize,
    ) -> Result<bool> {
        loop {
            let Some(c) = self.current()? else {
                out.clear();
                return Ok(false);
            };
            if c.next_chunk_where(out, entries, want, skipped, most)? {
                return Ok(true);
            }
            self.cur = None;
        }
    }

    fn seek(&mut self, key: &[u8]) -> Result<bool> {
        // Within the open piece: its own seek; else the pieces start again
        // there.
        let within = self.cur.is_some()
            && match &self.pieces.next {
                Some(Bound::Included(e) | Bound::Excluded(e)) => key < e.as_slice(),
                _ => true,
            };
        if within {
            return self.cur.as_mut().expect("open").seek(key);
        }
        self.cur = None;
        self.pieces.next = Some(Bound::Included(key.to_vec()));
        Ok(true)
    }

    fn count_only(&mut self) {
        self.count_only = true;
        if let Some(c) = &mut self.cur {
            c.count_only();
        }
    }

    fn escaped_keys(&mut self) {
        self.escaped = true;
        if let Some(c) = &mut self.cur {
            c.escaped_keys();
        }
    }

    fn visit(
        &mut self,
        entries: usize,
        each: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Option<usize>> {
        match self.current()? {
            Some(c) => c.visit(entries, each),
            None => Ok(Some(0)),
        }
    }
}

impl KvTxn for RangedTxn {
    fn read_ts(&self) -> Timestamp {
        self.inner.read_ts()
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.route_key(key);
        self.inner.get(key)
    }

    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        let mut last: Option<Arc<Descriptor>> = None;
        for k in keys {
            if last.as_ref().is_none_or(|d| !d.contains(k)) {
                last = self.route_in(k, None, true);
            }
        }
        self.inner.get_many(keys, out)
    }

    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(RangedScan {
            pieces: self.pieces(start, end, false),
            cur: None,
        }))
    }

    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.route_key(key);
        self.inner.get_validated(key)
    }

    fn premise(&self, key: &[u8]) -> Result<bool> {
        self.route_key(key);
        self.inner.premise(key)
    }

    fn tells_changes(&self) -> bool {
        self.inner.tells_changes()
    }

    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(RangedScan {
            pieces: self.pieces(start, end, true),
            cur: None,
        }))
    }

    fn validate_range(&self, start: &[u8], end: &[u8]) -> Result<()> {
        let mut p = self.pieces(Bound::Included(start), Bound::Excluded(end), true);
        while let Some((s, e)) = p.advance() {
            let s = match &s {
                Bound::Included(k) | Bound::Excluded(k) => k.as_slice(),
                Bound::Unbounded => &[],
            };
            let e = match &e {
                Bound::Included(k) | Bound::Excluded(k) => k.as_slice(),
                Bound::Unbounded => end,
            };
            self.inner.validate_range(s, e)?;
        }
        Ok(())
    }

    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(RangedChunks {
            pieces: self.pieces(start, end, false),
            cur: None,
            count_only: false,
            escaped: false,
        }))
    }

    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(RangedChunks {
            pieces: self.pieces(start, end, true),
            cur: None,
            count_only: false,
            escaped: false,
        }))
    }

    fn sync(&self) -> Option<&(dyn KvTxn + Sync)> {
        self.inner.sync()
    }

    fn shared(&self) -> Option<&dyn KvRead> {
        // Parallel scans' workers read the store's snapshot directly:
        // cutting their work by range is §M22's.
        self.inner.shared()
    }

    fn instance(&self) -> u64 {
        self.inner.instance()
    }

    fn sql_objects(&self) -> Result<()> {
        self.inner.sql_objects()
    }

    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let mut p = self.pieces(start, end, false);
        while let Some((s, e)) = p.advance() {
            if let Some(f) = self.inner.first(borrow(&s), borrow(&e))? {
                return Ok(Some(f));
            }
        }
        Ok(None)
    }

    fn split_points(&self, start: &[u8], end: Option<&[u8]>, parts: usize) -> Result<Vec<Vec<u8>>> {
        self.inner.split_points(start, end, parts)
    }

    fn approx_bytes(&self, start: &[u8], end: Option<&[u8]>) -> Result<Option<u64>> {
        self.inner.approx_bytes(start, end)
    }

    fn split_points_fine(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
    ) -> Result<Vec<Vec<u8>>> {
        self.inner.split_points_fine(start, end, parts)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.route_key(key);
        self.note(key);
        self.inner.put(key, value)
    }

    fn append(&mut self, head: &[u8], entries: &[u8], value: &[u8], fill: Fill) -> Result<()> {
        self.route_key(head);
        self.inner.append(head, entries, value, fill)
    }

    fn wait_commit(&self, ts: u64, timeout: Duration) -> Result<bool> {
        self.inner.wait_commit(ts, timeout)
    }

    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        self.inner.wait_appended(head, after, timeout)
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.route_key(key);
        self.note(key);
        self.inner.delete(key)
    }

    fn put_new(&mut self, key: &[u8], value: &[u8]) -> Result<bool> {
        self.route_key(key);
        self.note(key);
        self.inner.put_new(key, value)
    }

    fn fresh(&mut self, start: &[u8], end: &[u8]) {
        self.inner.fresh(start, end);
    }

    fn emptied(&mut self, start: &[u8], end: Option<&[u8]>) {
        self.inner.emptied(start, end);
    }

    fn engine_of(&self, start: &[u8], end: &[u8]) -> Result<Option<String>> {
        self.inner.engine_of(start, end)
    }

    fn add_engine(&mut self, start: &[u8], end: &[u8], kind: &str) -> Result<bool> {
        let added = self.inner.add_engine(start, end, kind)?;
        // One engine a range (§M19's snapshot of a range reads one): the
        // route's ends are boundaries no merge takes away — made now, as
        // the route is, whatever becomes of this transaction.
        let store = &self.router.store;
        if added && !store.is_replica() {
            store.split_forced(start)?;
            store.split_forced(end)?;
        }
        Ok(added)
    }

    fn reads_snapshot(&self) -> bool {
        self.inner.reads_snapshot()
    }

    fn wrote_nothing(&self) -> bool {
        self.inner.wrote_nothing()
    }

    fn watched_as_at(&self, at: Timestamp) -> bool {
        self.inner.watched_as_at(at)
    }

    fn replace(&mut self, next: Box<dyn KvTxn>) -> Result<Box<dyn KvTxn>> {
        let next = next
            .into_any()
            .and_then(|t| t.downcast::<RangedTxn>().ok())
            .ok_or_else(|| nucleus_kv::Error::Storage("a transaction of another store".into()))?;
        Ok(Box::new(std::mem::replace(self, *next)))
    }

    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        Some(self)
    }

    fn commit(self: Box<Self>) -> Result<Timestamp> {
        let RangedTxn {
            inner,
            router,
            chaos,
            written,
            ..
        } = *self;
        let ts = inner.commit()?;
        if let Some(chaos) = chaos {
            stir(&router.store, &chaos, &written)?;
        }
        Ok(ts)
    }

    fn rollback(self: Box<Self>) {
        self.inner.rollback();
    }

    fn savepoint(&mut self) -> Result<()> {
        self.inner.savepoint()
    }

    fn release_savepoint(&mut self) {
        self.inner.release_savepoint();
    }

    fn rollback_to_savepoint(&mut self) -> Result<()> {
        self.inner.rollback_to_savepoint()
    }
}

/// A commit's chaos: perhaps a split at a key it wrote, perhaps a merge of
/// a range with the next.
fn stir(store: &RangeStore, chaos: &Mutex<Chaos>, written: &[Vec<u8>]) -> Result<()> {
    if store_read_only(store) {
        return Ok(());
    }
    let (split_at, merge_at) = {
        let c = lock(chaos);
        let split_at = (!written.is_empty() && c.rng.below(1000) < c.split)
            .then(|| written[c.rng.below(written.len() as u64) as usize].clone());
        let merge_at = (c.rng.below(1000) < c.merge).then(|| {
            let ranges = store.ranges();
            ranges[c.rng.below(ranges.len() as u64) as usize]
                .start
                .clone()
        });
        (split_at, merge_at)
    };
    if let Some(k) = split_at
        && !k.starts_with(desc::PREFIX)
    {
        store.split(&k, false)?;
    }
    if let Some(k) = merge_at {
        store.merge(&k, true)?;
    }
    Ok(())
}

fn store_read_only(store: &RangeStore) -> bool {
    store.is_replica()
}
