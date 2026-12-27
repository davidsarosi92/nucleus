// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The files of a server's databases beside its main one (PLAN.md §M30
//! A11): each a directory of its own, `<dir>/databases/<number>`, its log,
//! its data and what is done on it in the background; its keys apart from
//! the data, as the main one's, `<dir>.db-<number>.keyring` and the like.
//! They go by number, so a database renamed moves no file.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nucleus_kv::{Database, Kv, Options};
use nucleus_server::Stop;
use nucleus_server::keyring::{Keyring, Settings};
use nucleus_sql::databases::{Host, Opened};
use nucleus_sql::ext::Registry;
use nucleus_sql::{Error, Result};
use nucleus_storage::buffer::Use;

use crate::keys::KeyOptions;

/// The directory of the databases in the main one's.
const DIRECTORY: &str = "databases";

/// What is kept beside the main directory for a database, by the ends of
/// its files' names.
const KEY_FILES: [&str; 4] = ["keyring", "keyring.next", "subject-keys", "secrets-key"];

/// How a database is opened, and what runs on it.
pub struct Files {
    dir: String,
    home: Database,
    keys: KeyOptions,
    options: Options,
    registry: Arc<Registry>,
    /// Whether their schedules run (`--no-schedules`).
    schedules: bool,
    running: Arc<Mutex<BTreeMap<u64, Running>>>,
    /// The main one's keys: the others' are under one of them
    /// ([`Files::settings`]).
    ring: Arc<Keyring>,
}

/// How often the memory is shared out again, and the pages a database has
/// at least (8 MiB).
const SHARED_EVERY: Duration = Duration::from_secs(2);
const LEAST: usize = 1024;

/// How long a dropped database's files are waited for that something still
/// has open.
const LET_GO: Duration = Duration::from_secs(5);

/// One memory for all of them (`--cache`): each page cache's limit by what
/// it is asked for, every [`SHARED_EVERY`].
fn share_memory(home: Database, all: &Mutex<BTreeMap<u64, Running>>, total: usize) {
    let mut before: BTreeMap<u64, Use> = BTreeMap::new();
    let mut shared = false;
    loop {
        std::thread::sleep(SHARED_EVERY);
        let mut dbs = vec![(0, home.clone())];
        dbs.extend(lock(all).iter().map(|(&id, r)| (id, r.db.clone())));
        if dbs.len() == 1 && !shared {
            continue;
        }
        shared = dbs.len() > 1;
        let now: Vec<Use> = dbs.iter().map(|(_, db)| db.cache_use()).collect();
        let since: Vec<Use> = std::iter::zip(&dbs, &now)
            .map(|((id, _), n)| {
                let b = before.get(id).copied().unwrap_or_default();
                Use {
                    pages: n.pages,
                    asked: n.asked.saturating_sub(b.asked),
                    missed: n.missed.saturating_sub(b.missed),
                }
            })
            .collect();
        let limits = nucleus_storage::buffer::share(total, LEAST, &since);
        for ((_, db), limit) in std::iter::zip(&dbs, limits) {
            if let Err(e) = db.limit_cache(limit) {
                nucleus_platform::log!("nucleus: the page cache was not made smaller: {e}");
            }
        }
        before = dbs.iter().map(|(id, _)| *id).zip(now).collect();
    }
}

fn lock(all: &Mutex<BTreeMap<u64, Running>>) -> MutexGuard<'_, BTreeMap<u64, Running>> {
    all.lock().unwrap_or_else(|e| e.into_inner())
}

/// An open database and its background work.
struct Running {
    db: Database,
    stop: Stop,
    threads: Vec<std::thread::JoinHandle<()>>,
    /// (Stopped when dropped.)
    schedules: Option<nucleus_sql::schedules::Runner>,
}

impl Running {
    fn stop(self) {
        self.stop.stop();
        nucleus_sql::embedding::stop(&self.db);
        drop(self.schedules);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

fn io(e: impl std::fmt::Display) -> Error {
    Error::io(e.to_string())
}

/// The directory of database `id` of the server in `dir`.
pub fn path_of(dir: &str, id: u64) -> PathBuf {
    PathBuf::from(dir)
        .join(DIRECTORY)
        .join(format!("{id:016x}"))
}

/// Where its keys are: the files' names' beginning.
pub fn keys_at(dir: &str, id: u64) -> String {
    format!("{}.db-{id:016x}", nucleus_server::keyring::names_of(dir))
}

/// The key settings of the databases beside the main one in `dir`, whose
/// keyring is `ring`.  Their keyrings' root is a key of that one,
/// `databases`: so there is one root key to keep, however many they are,
/// and `nucleus keys <dir> rotate-root` reaches them all by wrapping that
/// one again.  Encrypted if the main one is, or as the main one would be if
/// it were made now.
pub fn settings(
    dir: &str,
    ring: &Keyring,
    keys: &KeyOptions,
) -> std::result::Result<Settings, String> {
    let key = ring
        .dek("databases", true)?
        .ok_or("no key for the databases' keyrings")?;
    let mut s = keys.settings(dir);
    s.root = crate::keys::held(key, &format!("the keyring of {dir}"));
    s.given = Some(ring.settings().given());
    if nucleus_kv::is_encrypted(dir).map_err(|e| e.to_string())? == Some(true) {
        s.encrypt_data = Some(true);
    }
    Ok(s)
}

impl Files {
    /// Those of the server whose main database is `home`, in `dir`, opened
    /// as it was.
    pub fn new(
        dir: &str,
        home: Database,
        keys: KeyOptions,
        options: Options,
        registry: Arc<Registry>,
        schedules: bool,
        ring: Arc<Keyring>,
    ) -> Self {
        let running: Arc<Mutex<BTreeMap<u64, Running>>> = Arc::default();
        let (main, all) = (home.clone(), Arc::clone(&running));
        let total = options.cache_bytes / nucleus_storage::PAGE_SIZE;
        std::thread::spawn(move || share_memory(main, &all, total));
        Self {
            dir: dir.to_string(),
            home,
            keys,
            options,
            registry,
            schedules,
            running,
            ring,
        }
    }

    fn running(&self) -> MutexGuard<'_, BTreeMap<u64, Running>> {
        lock(&self.running)
    }

    /// A checkpoint of each, so that the next start replays nothing.
    pub fn checkpoint(&self) -> std::result::Result<(), nucleus_kv::Error> {
        let all: Vec<Database> = self.running().values().map(|r| r.db.clone()).collect();
        for db in all {
            db.checkpoint()?;
        }
        Ok(())
    }
}

impl Host for Files {
    fn open(&self, id: u64, new: bool) -> Result<Opened> {
        let at = path_of(&self.dir, id);
        if new {
            // A release that knows one database only must not open the
            // directory and miss the others.
            self.home
                .raise_level(nucleus_storage::compat::SEVERAL_DATABASES)
                .map_err(io)?;
            std::fs::create_dir_all(PathBuf::from(&self.dir).join(DIRECTORY)).map_err(io)?;
        } else if !at.is_dir() {
            return Err(io(format!("{}: no such directory", at.display())));
        }
        let path = at
            .to_str()
            .ok_or_else(|| io(format!("{}: not UTF-8", at.display())))?;
        let keys_at = keys_at(&self.dir, id);
        let settings = settings(&self.dir, &self.ring, &self.keys).map_err(io)?;
        let db = crate::keys::open_database_with(path, &keys_at, &settings, self.options.clone())
            .map_err(io)?;
        // Until the memory is shared out again.
        db.limit_cache(LEAST).map_err(io)?;
        let kv: Arc<dyn Kv> = Arc::new(db.clone());
        let keys = crate::keys::of_database(&keys_at, &kv, settings, &self.ring).map_err(io)?;
        self.running().insert(
            id,
            Running {
                db,
                stop: Stop::new(),
                threads: Vec::new(),
                schedules: None,
            },
        );
        Ok(Opened { kv, keys })
    }

    fn begin(&self, id: u64) {
        let mut all = self.running();
        let Some(r) = all.get_mut(&id) else {
            return;
        };
        let kv: Arc<dyn Kv> = Arc::new(r.db.clone());
        let registry = || Arc::clone(&self.registry);
        r.threads.push(nucleus_server::maintain_with(
            Arc::clone(&kv),
            r.stop.clone(),
            registry(),
        ));
        r.threads
            .push(nucleus_sql::embedding::serve(Arc::clone(&kv), registry()));
        if self.schedules {
            r.schedules = Some(nucleus_sql::schedules::serve(kv, registry(), true));
        }
    }

    fn remove(&self, id: u64) -> Result<()> {
        let running = self.running().remove(&id);
        if let Some(r) = running {
            r.stop();
        }
        let gone = |r: std::io::Result<()>| match r {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(e)),
            _ => Ok(()),
        };
        // Its keys first: from then on what is left of an encrypted one, or
        // of its secrets, opens with nothing.
        let keys = keys_at(&self.dir, id);
        for end in KEY_FILES {
            gone(std::fs::remove_file(format!("{keys}.{end}")))?;
        }
        // (On Windows not while a last handle is still being let go.)
        let started = std::time::Instant::now();
        loop {
            match gone(std::fs::remove_dir_all(path_of(&self.dir, id))) {
                Err(_) if started.elapsed() < LET_GO => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                done => return done,
            }
        }
    }
}
