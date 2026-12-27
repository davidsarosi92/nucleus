// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Several databases in one server (PLAN.md §M30 A11).
//!
//! Each database is a store of its own; the server's main one is their
//! **home**: it keeps the list of the others and what is the server's, not
//! a database's — the roles, their memberships, the tokens and the access
//! rules.  A transaction of another database reads those there
//! ([`at_home`]), in a transaction of its own: no copy is kept that could
//! be out of date, and no transaction spans two stores.  What a role may
//! do is each database's own, in its own store — but for what it may do
//! with a database as a whole (`CONNECT`, `CREATE`, `TEMPORARY`), which a
//! login asks before it is in one: that is at home too.
//!
//! The list: `00 35 <name>`, a record a database.  Its files are made and
//! removed by the server's edition ([`Host`]), outside any transaction, so
//! a record says how far that is: one still [`State::Making`] or
//! [`State::Dropping`] when a server starts was cut short, and is cleared
//! away ([`open_all`]).

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use nucleus_kv::{Kv, KvTxn, TxnOptions};

use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};

const DATABASES: [u8; 2] = [0x00, 0x35];
const VERSION: u8 = 1;

/// How far a database is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Its files are being made.
    Making,
    /// There, to be entered.
    Ready,
    /// Its files are being removed.
    Dropping,
}

/// A database beside the server's main one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Database {
    /// Its number: its files' name, never another's again.
    pub id: u64,
    /// Its name.
    pub name: String,
    /// Its owner: administers it, and no other.
    pub owner: String,
    /// How far it is.
    pub state: State,
    /// The most sessions it takes at once (`None`: no limit of its own).
    pub connection_limit: Option<u32>,
    /// `COMMENT ON DATABASE`.
    pub comment: Option<String>,
    /// When it was made (µs since 2000-01-01 UTC).
    pub created: i64,
}

impl Database {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(VERSION)
            .u64(self.id)
            .str(&self.name)
            .str(&self.owner)
            .u8(match self.state {
                State::Making => 0,
                State::Ready => 1,
                State::Dropping => 2,
            })
            .u32(self.connection_limit.map_or(0, |n| n.saturating_add(1)))
            .opt_str(self.comment.as_deref())
            .u64(self.created as u64);
        w.0
    }

    fn decode(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b);
        if r.u8()? != VERSION {
            return Err(Error::internal("unknown database record version"));
        }
        Ok(Self {
            id: r.u64()?,
            name: r.str()?,
            owner: r.str()?,
            state: match r.u8()? {
                0 => State::Making,
                1 => State::Ready,
                2 => State::Dropping,
                _ => return Err(Error::internal("unknown state of a database")),
            },
            connection_limit: r.u32()?.checked_sub(1),
            comment: r.opt_str()?,
            created: r.u64()? as i64,
        })
    }
}

fn key(name: &str) -> Vec<u8> {
    let mut k = DATABASES.to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

/// The database `name`, however far it is.
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<Database>> {
    at_home(txn, |txn| {
        txn.get(&key(name))?
            .map(|b| Database::decode(&b))
            .transpose()
    })
}

/// Every database but the main one, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Database>> {
    let end = nucleus_kv::prefix_end(&DATABASES).expect("a catalog prefix");
    at_home(txn, |txn| {
        txn.scan(Bound::Included(&DATABASES), Bound::Excluded(&end))?
            .map(|e| Database::decode(&e?.1))
            .collect()
    })
}

fn put(txn: &mut dyn KvTxn, d: &Database) -> Result<()> {
    txn.put(&key(&d.name), &d.encode())?;
    Ok(())
}

/// The keys of a database that is not the server's main one: it seals by
/// its own, so what is left of one dropped opens with nothing.
#[derive(Default)]
pub struct Keys {
    /// Its secrets' ([`crate::secrets`]).
    pub secrets: Option<Arc<dyn crate::secrets::Keyring>>,
    /// Its subjects' ([`crate::subject_keys`]).
    pub subjects: Option<Arc<dyn crate::subject_keys::SubjectKeys>>,
    /// Its data keys and the root over them ([`crate::keys`]).
    pub custody: Option<Arc<dyn crate::keys::Custody>>,
}

/// A database opened by its [`Host`].
pub struct Opened {
    /// Its store.
    pub kv: Arc<dyn Kv>,
    /// Its keys.
    pub keys: Keys,
}

/// Who keeps the databases' files: the server's edition.
pub trait Host: Send + Sync {
    /// Opens database `id`, made first if it is `new`.
    fn open(&self, id: u64, new: bool) -> Result<Opened>;

    /// Database `id`, opened, is in its place: what runs on it in the
    /// background may begin.  (Not before: a store that does not know its
    /// home has no roles, and one without roles is anybody's.)
    fn begin(&self, id: u64) {
        let _ = id;
    }

    /// Ends what runs on database `id` in the background and removes its
    /// files, if it has any.
    fn remove(&self, id: u64) -> Result<()>;
}

/// A server's databases, open.
struct Open {
    host: Arc<dyn Host>,
    /// By number.
    stores: BTreeMap<u64, Arc<dyn Kv>>,
    /// The decisions of transactions in several of them that are done
    /// with ([`crate::together`]).
    decided: Vec<crate::together::Done>,
}

/// Keeps `done` for the next such transaction to take away.
pub(crate) fn decided(home: &Arc<dyn Kv>, done: Vec<crate::together::Done>) {
    if let Some(s) = servers().get_mut(&home.database_instance()) {
        s.decided.extend(done);
    }
}

/// The decisions done with, for the caller to take away.
pub(crate) fn take_decided(home: &Arc<dyn Kv>) -> Vec<crate::together::Done> {
    (servers().get_mut(&home.database_instance()))
        .map(|s| std::mem::take(&mut s.decided))
        .unwrap_or_default()
}

/// The servers of this process, by their home's instance.
fn servers() -> MutexGuard<'static, HashMap<u64, Open>> {
    static SERVERS: OnceLock<Mutex<HashMap<u64, Open>>> = OnceLock::new();
    SERVERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The databases of the server whose main one is `home`, from now on kept
/// by `host`: those in the list opened, what was cut short cleared away.
/// Returns those that did not open, and why: one that is damaged does not
/// keep the others from their work.
pub fn open_all(home: &Arc<dyn Kv>, host: Arc<dyn Host>) -> Result<Vec<(String, Error)>> {
    let listed = all(&*home.begin(TxnOptions::read_only())?)?;
    let mut stores = BTreeMap::new();
    let mut failed = Vec::new();
    let mut waiting = Vec::new();
    // What a crash left of transactions in several of them: decided here
    // ([`crate::together`]), before anyone enters.
    let decisions = crate::together::decisions(home)?;
    if !home.is_replica() {
        // (One of its own: it was another server's, made this one's main.)
        crate::together::settle(home, &BTreeMap::new())?;
    }
    for d in listed {
        if d.state != State::Ready {
            // (A replica's list is its primary's to change.)
            if !home.is_replica() {
                host.remove(d.id)?;
                change(home, |txn| Ok(txn.delete(&key(&d.name))?))?;
            }
            continue;
        }
        let opened = host.open(d.id, false).and_then(|o| {
            crate::together::settle(&o.kv, &decisions)?;
            Ok(o)
        });
        match opened {
            Ok(o) => {
                stores.insert(d.id, attach(o, home, d.id));
                host.begin(d.id);
            }
            Err(e) => {
                waiting.push(d.id);
                failed.push((d.name, e));
            }
        }
    }
    crate::together::clear(home, &decisions, |n| waiting.contains(&n))?;
    let open = Open {
        host,
        stores,
        decided: Vec::new(),
    };
    servers().insert(home.database_instance(), open);
    Ok(failed)
}

/// Lets go of the databases of `home`'s server: each closes with its last
/// session, and `home` with its own.  (A process that ends needs none of
/// it; one that opens the same files again does.)
pub fn close_all(home: &Arc<dyn Kv>) {
    let instance = home.database_instance();
    let gone = servers().remove(&instance);
    let mut places = Vec::new();
    homes()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, p| {
            let of_it = p.home.database_instance() == instance;
            if of_it {
                places.push(p.clone());
            }
            !of_it
        });
    // (With no lock held: closing one asks for them.)
    drop((gone, places));
}

/// Changes the list, in a transaction of its own.
pub(crate) fn change<T>(home: &Arc<dyn Kv>, f: impl Fn(&mut dyn KvTxn) -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        let mut txn = home.begin(TxnOptions::default())?;
        let r = f(&mut *txn).and_then(|v| Ok(txn.commit().map(|_| v)?));
        match r {
            Err(e) if e.code == "40001" && attempt < 100 => {
                attempt += 1;
                home.back_off(attempt);
            }
            r => return r,
        }
    }
}

/// The open store of database `id` of `home`'s server.
pub fn store(home: &Arc<dyn Kv>, id: u64) -> Option<Arc<dyn Kv>> {
    servers()
        .get(&home.database_instance())?
        .stores
        .get(&id)
        .cloned()
}

/// Where a database that is not a home itself belongs.
#[derive(Clone)]
struct Place {
    home: Arc<dyn Kv>,
    /// Its number in the list there.
    id: u64,
    keys: Arc<Keys>,
}

/// The place of each such database that is open, by its [`Kv::instance`]
/// and each of its branches'.
fn homes() -> &'static RwLock<HashMap<u64, Place>> {
    static HOMES: OnceLock<RwLock<HashMap<u64, Place>>> = OnceLock::new();
    HOMES.get_or_init(Default::default)
}

/// Whether there ever was one: a server of a single database pays one
/// atomic read.
static ANY: AtomicBool = AtomicBool::new(false);

/// Lets go of a closed database's home.
fn forget(instance: u64) {
    if ANY.load(Ordering::Acquire) {
        let gone = homes()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&instance);
        // (Dropped with the lock let go: it may be the home's last handle,
        // whose closing comes here again.)
        drop(gone);
    }
}

/// `kv` is `home`'s database `id`, its server-wide catalog there.
fn attach(opened: Opened, home: &Arc<dyn Kv>, id: u64) -> Arc<dyn Kv> {
    let kv = opened.kv;
    nucleus_kv::on_close(forget);
    crate::catalog_cache::watch(&**home);
    homes().write().unwrap_or_else(|e| e.into_inner()).insert(
        kv.database_instance(),
        Place {
            home: Arc::clone(home),
            keys: Arc::new(opened.keys),
            id,
        },
    );
    ANY.store(true, Ordering::Release);
    enter(&kv);
    // (What was kept of another's keys is not used for this one's.)
    crate::subject_keys::changed();
    kv
}

/// Notes `kv`, a database or a branch of one, for its transactions to be
/// told by their instance: every session does as it begins.
pub(crate) fn enter(kv: &Arc<dyn Kv>) {
    if !ANY.load(Ordering::Acquire) {
        return;
    }
    let (instance, database) = (kv.instance(), kv.database_instance());
    if instance == database {
        return;
    }
    let mut all = homes().write().unwrap_or_else(|e| e.into_inner());
    if let Some(place) = all.get(&database).cloned() {
        all.insert(instance, place);
    }
}

/// The home of the database of `instance`; `None`: it is one itself.
pub(crate) fn home_of(instance: u64) -> Option<Arc<dyn Kv>> {
    place_of(instance).map(|p| p.home)
}

fn place_of(instance: u64) -> Option<Place> {
    if !ANY.load(Ordering::Acquire) {
        return None;
    }
    homes()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&instance)
        .cloned()
}

/// Runs `read` where the server-wide catalog of `txn`'s database is: in
/// `txn`, or in a transaction of its home.
pub(crate) fn at_home<T>(txn: &dyn KvTxn, read: impl FnOnce(&dyn KvTxn) -> Result<T>) -> Result<T> {
    match home_of(txn.instance()) {
        None => read(txn),
        Some(home) => read(&*home.begin(TxnOptions::read_only())?),
    }
}

/// The server-wide setting of who enters a new database: `closed`, its
/// owner and the administrators until `GRANT CONNECT`, or `open`, every
/// role, as PostgreSQL's.
pub const NEW_ACCESS: &str = "new_database_access";

/// How long `DROP DATABASE … WITH (FORCE)` waits for the sessions it ends.
const ENDING: std::time::Duration = std::time::Duration::from_secs(10);

/// A statement about databases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// `CREATE DATABASE [IF NOT EXISTS] name [OWNER r] [CONNECTION LIMIT n]`.
    Create {
        /// Its name.
        name: String,
        /// Its owner (`None`: who makes it).
        owner: Option<String>,
        /// The most sessions it takes.
        limit: Option<u32>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `ALTER DATABASE name RENAME TO new`.
    Rename(String, String),
    /// `ALTER DATABASE name OWNER TO role`.
    Owner(String, String),
    /// `ALTER DATABASE name CONNECTION LIMIT n` (`None`: -1).
    Limit(String, Option<u32>),
    /// `COMMENT ON DATABASE name IS …`.
    Comment(String, Option<String>),
    /// `DROP DATABASE [IF EXISTS] name [WITH (FORCE)]`.
    Drop {
        /// Its name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `WITH (FORCE)`: its sessions ended.
        force: bool,
    },
}

/// `3D000`.
pub fn missing(name: &str) -> Error {
    Error::undefined_database(format!("database \"{name}\" does not exist"))
}

/// The database `name` for the current role to change: its owner's (or a
/// member's of it), an administrator's.
fn owned(txn: &dyn KvTxn, name: &str) -> Result<Database> {
    if name == crate::privileges::DATABASE {
        return Err(Error::feature(format!(
            "\"{name}\" is the server's main database: it stays as it is"
        )));
    }
    let d = get(txn, name)?
        .filter(|d| d.state == State::Ready)
        .ok_or_else(|| missing(name))?;
    let who = crate::access::current();
    if who.superuser || crate::roles::effective_for(txn, &who)?.contains(&d.owner) {
        return Ok(d);
    }
    Err(Error::insufficient_privilege(format!(
        "must be owner of database {name}"
    )))
}

/// Whether the current role administers database `name`: the main one's
/// administrators are the server's.
pub(crate) fn administers(txn: &dyn KvTxn, name: &str) -> Result<()> {
    match name == crate::privileges::DATABASE {
        true => crate::access::require_superuser("changing the main database"),
        false => owned(txn, name).map(|_| ()),
    }
}

/// The number of the database `name`, 0 the main one's.
pub(crate) fn id_of(txn: &dyn KvTxn, name: &str) -> Result<u64> {
    if name == crate::privileges::DATABASE {
        return Ok(0);
    }
    get(txn, name)?
        .filter(|d| d.state == State::Ready)
        .map(|d| d.id)
        .ok_or_else(|| missing(name))
}

/// Refuses a name no client could give, or that is given already.
fn nameable(txn: &dyn KvTxn, home: &Arc<dyn Kv>, name: &str) -> Result<()> {
    let reserved = name == crate::privileges::DATABASE || name == nucleus_kv::MAIN_BRANCH;
    if reserved
        || name.is_empty()
        || name.len() > 63
        || name.contains(|c: char| c.is_control() || matches!(c, '@' | '/' | '\\'))
    {
        return Err(Error::invalid_name(format!(
            "\"{name}\" cannot name a database: 1 to 63 bytes without '@', '/' or '\\', and not \
             \"{}\" or \"{}\"",
            crate::privileges::DATABASE,
            nucleus_kv::MAIN_BRANCH
        )));
    }
    if get(txn, name)?.is_some() {
        return Err(Error::duplicate_database(format!(
            "database \"{name}\" already exists"
        )));
    }
    // A client names a branch of the main database the same way.
    if home.branches()?.iter().any(|b| b.name == name) {
        return Err(Error::duplicate_database(format!(
            "\"{name}\" is a branch of the main database"
        )));
    }
    Ok(())
}

impl Change {
    /// Its command tag.
    pub fn tag(&self) -> &'static str {
        match self {
            Change::Create { .. } => "CREATE DATABASE",
            Change::Drop { .. } => "DROP DATABASE",
            Change::Comment(..) => "COMMENT",
            _ => "ALTER DATABASE",
        }
    }

    /// Does it, from a session over `kv` as the current role.
    pub(crate) fn run(&self, kv: &Arc<dyn Kv>) -> Result<()> {
        let home = home_of(kv.instance()).unwrap_or_else(|| Arc::clone(kv));
        if home.branch_name() != nucleus_kv::MAIN_BRANCH {
            return Err(Error::feature(
                "databases are made and changed from the main branch",
            ));
        }
        let host = servers()
            .get(&home.database_instance())
            .map(|s| Arc::clone(&s.host))
            .ok_or_else(|| {
                Error::feature("this server keeps one database")
                    .with_hint("Several are kept by a server of one machine, without replicas: not by a cluster.")
            })?;
        match self {
            Change::Create {
                name,
                owner,
                limit,
                if_not_exists,
            } => create(
                &home,
                &*host,
                name,
                owner.as_deref(),
                *limit,
                *if_not_exists,
            ),
            Change::Rename(name, to) => change(&home, |txn| {
                let mut d = owned(&*txn, name)?;
                may_create(&*txn)?;
                nameable(&*txn, &home, to)?;
                if store(&home, d.id).is_some_and(|s| crate::sessions::count(&s) > 0) {
                    return Err(in_use(name));
                }
                txn.delete(&key(name))?;
                d.name = to.clone();
                put(txn, &d)?;
                crate::privileges::rename(txn, crate::privileges::Kind::Database, name, to)
            }),
            Change::Owner(name, to) => change(&home, |txn| {
                let mut d = owned(&*txn, name)?;
                let to = &crate::schemas::may_be_owner(&*txn, to)?;
                let from = std::mem::replace(&mut d.owner, to.clone());
                put(txn, &d)?;
                let kind = crate::privileges::Kind::Database;
                crate::privileges::new_owner(txn, kind, name, &from, to)
            }),
            Change::Limit(name, limit) => change(&home, |txn| {
                let mut d = owned(&*txn, name)?;
                d.connection_limit = *limit;
                put(txn, &d)
            }),
            Change::Comment(name, text) => change(&home, |txn| {
                let mut d = owned(&*txn, name)?;
                d.comment = text.clone();
                put(txn, &d)
            }),
            Change::Drop {
                name,
                if_exists,
                force,
            } => drop_database(&home, kv, &*host, name, *if_exists, *force),
        }
    }
}

/// `42501` unless the current role may make databases.
fn may_create(txn: &dyn KvTxn) -> Result<()> {
    let who = crate::access::current();
    if who.superuser || crate::roles::get(txn, &who.user)?.is_some_and(|r| r.createdb) {
        return Ok(());
    }
    Err(crate::access::denied(
        "making a database needs CREATEDB or a superuser",
    ))
}

fn in_use(name: &str) -> Error {
    Error::object_in_use(format!(
        "database \"{name}\" is being accessed by other users"
    ))
}

fn create(
    home: &Arc<dyn Kv>,
    host: &dyn Host,
    name: &str,
    owner: Option<&str>,
    limit: Option<u32>,
    if_not_exists: bool,
) -> Result<()> {
    use crate::privileges::{CONNECT, Kind, PUBLIC};
    let who = crate::access::current();
    let mut id = [0; 8];
    home.random_bytes(&mut id);
    let id = u64::from_le_bytes(id);
    let created = crate::datetime::from_system(home.wall_clock());
    let made = change(home, |txn| {
        may_create(&*txn)?;
        if if_not_exists && get(&*txn, name)?.is_some_and(|d| d.state == State::Ready) {
            return Ok(false);
        }
        nameable(&*txn, home, name)?;
        let owner = match owner {
            Some(o) => crate::schemas::may_be_owner(&*txn, o)?,
            None => who.user.clone(),
        };
        // What one dropped of the name let in is not let into this one.
        crate::privileges::forget(txn, Kind::Database, name)?;
        put(
            txn,
            &Database {
                id,
                name: name.to_string(),
                owner,
                state: State::Making,
                connection_limit: limit,
                comment: None,
                created,
            },
        )?;
        Ok(true)
    })?;
    if !made {
        return Ok(());
    }
    let done = host.open(id, true).and_then(|o| {
        let kv = attach(o, home, id);
        host.begin(id);
        change(home, |txn| {
            let mut d = get(&*txn, name)?.ok_or_else(|| missing(name))?;
            d.state = State::Ready;
            put(txn, &d)?;
            if crate::dbsettings::get(&*txn, NEW_ACCESS)? == "open" {
                let mut acl = crate::privileges::acl(&*txn, Kind::Database, name)?;
                acl.entry(PUBLIC.into()).or_default().privileges |= CONNECT;
                crate::privileges::put_acl(txn, Kind::Database, name, &acl)?;
            }
            Ok(())
        })?;
        if let Some(s) = servers().get_mut(&home.database_instance()) {
            s.stores.insert(id, Arc::clone(&kv));
        }
        Ok(())
    });
    if let Err(e) = done {
        // As if never asked for; what cannot be cleared away now is when
        // the server starts next.
        if host.remove(id).is_ok() {
            let _ = change(home, |txn| Ok(txn.delete(&key(name))?));
        }
        return Err(e);
    }
    Ok(())
}

fn drop_database(
    home: &Arc<dyn Kv>,
    here: &Arc<dyn Kv>,
    host: &dyn Host,
    name: &str,
    if_exists: bool,
    force: bool,
) -> Result<()> {
    let set = |to: State| {
        change(home, |txn| {
            let mut d = get(&*txn, name)?.ok_or_else(|| missing(name))?;
            d.state = to;
            put(txn, &d)
        })
    };
    // Closed to logins first: one that came between the count of the
    // sessions and the removal would be in a database that is gone.
    let found = change(home, |txn| {
        if if_exists && name != crate::privileges::DATABASE && get(&*txn, name)?.is_none() {
            return Ok(None);
        }
        let mut d = owned(&*txn, name)?;
        if store(home, d.id).is_some_and(|s| s.database_instance() == here.database_instance()) {
            return Err(Error::object_in_use(
                "cannot drop the currently open database",
            ));
        }
        d.state = State::Dropping;
        put(txn, &d)?;
        Ok(Some(d.id))
    })?;
    let Some(id) = found else {
        return Ok(());
    };
    if let Some(kv) = store(home, id) {
        if force {
            crate::sessions::end_all(&kv);
        }
        let started = home.elapsed();
        while crate::sessions::count(&kv) + crate::sessions::readers(&kv) > 0 {
            if !force || home.elapsed().saturating_sub(started) > ENDING {
                set(State::Ready)?;
                return Err(in_use(name).with_hint(if force {
                    "Its sessions were ended but one has not stopped yet: try again."
                } else {
                    "WITH (FORCE) ends them."
                }));
            }
            home.sleep(std::time::Duration::from_millis(10));
        }
    }
    let gone = servers()
        .get_mut(&home.database_instance())
        .and_then(|s| s.stores.remove(&id));
    drop(gone);
    crate::per_database::dropped(home, id);
    host.remove(id)?;
    change(home, |txn| {
        crate::privileges::forget(txn, crate::privileges::Kind::Database, name)?;
        crate::role_settings::forget_database(txn, id)?;
        crate::tokens::forget_database(txn, id)?;
        Ok(txn.delete(&key(name))?)
    })
}

/// The keys of the database of `instance`, if it is not a home: the main
/// one's are the process's.
pub(crate) fn keys_of(instance: u64) -> Option<Arc<Keys>> {
    place_of(instance).map(|p| p.keys)
}

/// The number of the database of `instance`; 0: a home.
pub(crate) fn number(instance: u64) -> u64 {
    place_of(instance).map_or(0, |p| p.id)
}

/// The name of the database of `instance`.
fn name_of(instance: u64) -> Result<String> {
    let Some(place) = place_of(instance) else {
        return Ok(crate::privileges::DATABASE.into());
    };
    let txn = place.home.begin(TxnOptions::read_only())?;
    all(&*txn)?
        .into_iter()
        .find(|d| d.id == place.id)
        .map(|d| d.name)
        .ok_or_else(|| Error::undefined_database("this database was dropped"))
}

/// The name of the database `txn` reads.
pub fn here(txn: &dyn KvTxn) -> Result<String> {
    name_of(txn.instance())
}

/// The owner of the database of `instance`; `None`: it is a home, the
/// administrators'.
pub(crate) fn owner_of(instance: u64) -> Result<Option<String>> {
    let Some(place) = place_of(instance) else {
        return Ok(None);
    };
    let txn = place.home.begin(TxnOptions::read_only())?;
    let found = all(&*txn)?.into_iter().find(|d| d.id == place.id);
    Ok(found.map(|d| d.owner))
}

/// `current_database()`.
pub(crate) fn current_name() -> Result<String> {
    name_of(crate::datetime::current_kv().map_or(0, |kv| kv.instance()))
}

/// `kv` as a client names it, for a trace: the main database by its branch
/// (`main`), another `shop`, a branch of that `shop@dev`.
pub(crate) fn as_named(kv: &dyn Kv) -> String {
    let branch = kv.branch_name();
    match place_of(kv.instance()).map(|_| name_of(kv.instance())) {
        Some(Ok(d)) if branch == nucleus_kv::MAIN_BRANCH => d,
        Some(Ok(d)) => format!("{d}@{branch}"),
        _ => branch,
    }
}

/// [`unknown`] of the database `kv` is, or is a branch of, as a client named
/// it: what is refused is told no differently from what is not there.
pub(crate) fn unknown_here(kv: &dyn Kv, database: &str) -> Error {
    match kv.branch_name() {
        b if b == nucleus_kv::MAIN_BRANCH => unknown(database),
        b => unknown(&format!("{database}@{b}")),
    }
}

/// Why a login names no database it may enter: the same whether there is
/// none or it is closed to the role, so a name is not given away.
pub fn unknown(name: &str) -> Error {
    missing(name).with_hint(
        "There is none of that name, or this role may not enter it: its owner or an \
         administrator lets it in by GRANT CONNECT ON DATABASE.",
    )
}

/// The open database `name` of `home`'s server, if it is there to enter.
pub fn named(home: &Arc<dyn Kv>, name: &str) -> Result<Option<Arc<dyn Kv>>> {
    if !several(home) {
        return Ok(None);
    }
    let found = get(&*home.begin(TxnOptions::read_only())?, name)?;
    Ok(found
        .filter(|d| d.state == State::Ready)
        .and_then(|d| store(home, d.id)))
}

/// Refused as [`unknown`] where the database of `kv` is dropped, or about
/// to be.
pub(crate) fn still_there(kv: &Arc<dyn Kv>) -> Result<()> {
    let Some(place) = place_of(kv.instance()) else {
        return Ok(());
    };
    let found = all(&*place.home.begin(TxnOptions::read_only())?)?
        .into_iter()
        .find(|d| d.id == place.id);
    match found {
        Some(d) if d.state == State::Ready => Ok(()),
        Some(d) => Err(unknown_here(&**kv, &d.name)),
        None => Err(Error::undefined_database("this database was dropped")),
    }
}

/// The databases beside `home`, a server's main one, that are there to
/// enter: number, name, and the store unless it did not open.  None beside
/// one that is not a server's main database, or a branch of it.
#[allow(clippy::type_complexity)]
pub fn beside(home: &Arc<dyn Kv>) -> Result<Vec<(u64, String, Option<Arc<dyn Kv>>)>> {
    if home.instance() != home.database_instance() || place_of(home.instance()).is_some() {
        return Ok(Vec::new());
    }
    Ok(all(&*home.begin(TxnOptions::read_only())?)?
        .into_iter()
        .filter(|d| d.state == State::Ready)
        .map(|d| (d.id, d.name, store(home, d.id)))
        .collect())
}

/// Takes database `id` off `home`'s list: a restored one no backup of
/// which is there.
pub fn strike(home: &Arc<dyn Kv>, id: u64) -> Result<()> {
    let mut txn = home.begin(TxnOptions::default())?;
    for d in all(&*txn)?.into_iter().filter(|d| d.id == id) {
        txn.delete(&key(&d.name))?;
    }
    txn.commit()?;
    Ok(())
}

/// The store of a restore test of `of`'s backups, `scratch`, opens what is
/// sealed in them with `of`'s keys, until the value returned is dropped.
pub(crate) fn lend_keys(scratch: &Arc<dyn Kv>, of: &Arc<dyn Kv>) -> Option<Lent> {
    let place = place_of(of.instance())?;
    let instance = scratch.database_instance();
    homes()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(instance, place);
    crate::subject_keys::changed();
    Some(Lent(instance))
}

/// See [`lend_keys`].
pub(crate) struct Lent(u64);

impl Drop for Lent {
    fn drop(&mut self) {
        homes()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// `53300` if the database of `kv` has the sessions its own limit allows.
pub(crate) fn room(kv: &Arc<dyn Kv>) -> Result<()> {
    let Some(place) = place_of(kv.instance()) else {
        return Ok(());
    };
    let txn = place.home.begin(TxnOptions::read_only())?;
    let Some(d) = all(&*txn)?.into_iter().find(|d| d.id == place.id) else {
        return Ok(());
    };
    match d.connection_limit {
        Some(n) if crate::sessions::count(kv) >= n as usize => Err(Error::too_many_connections(
            format!("too many connections for database \"{}\"", d.name),
        )),
        _ => Ok(()),
    }
}

/// The instances of every open database of the server `kv` is of, its
/// main one's first.
pub(crate) fn of_server(kv: &Arc<dyn Kv>) -> Vec<u64> {
    let home =
        home_of(kv.instance()).map_or_else(|| kv.database_instance(), |h| h.database_instance());
    let mut out = vec![home];
    if let Some(s) = servers().get(&home) {
        out.extend(s.stores.values().map(|k| k.database_instance()));
    }
    out
}

/// The databases beside the main one, which `txn` reads, that role `role`
/// owns, and what it owns or holds privileges on in them.
pub(crate) fn owned_by(txn: &dyn KvTxn, role: &str) -> Result<Vec<String>> {
    let Some(home) = crate::datetime::current_kv() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for d in all(txn)? {
        if d.owner == role {
            out.push(format!("database {}", d.name));
        }
        if d.state != State::Ready {
            continue;
        }
        let kv = store(&home, d.id).ok_or_else(|| {
            Error::prerequisite(format!(
                "database \"{}\" is not open: what the role owns there cannot be told",
                d.name
            ))
        })?;
        let there = kv.begin(TxnOptions::read_only())?;
        for what in crate::roles::owned_by(&*there, role)? {
            out.push(format!("{what} of database {}", d.name));
        }
    }
    Ok(out)
}

/// Where statement `ALTER DATABASE name SET …` of a session over `kv`
/// changes something, if that is another database.
pub(crate) fn other(kv: &Arc<dyn Kv>, name: &str) -> Result<Option<Arc<dyn Kv>>> {
    if name_of(kv.instance())? == name {
        return Ok(None);
    }
    match home_of(kv.instance()) {
        Some(home) if name == crate::privileges::DATABASE => Ok(Some(home)),
        Some(home) => named(&home, name),
        None => named(kv, name),
    }
}

/// The databases the current role may enter, by name: the main one, the
/// administrators', as `None`.
pub fn visible(txn: &dyn KvTxn) -> Result<Vec<(String, Option<Database>)>> {
    use crate::privileges::{CONNECT, Checker, DATABASE, Kind};
    let checker = Checker::new();
    let who = crate::access::current();
    let enters = |name: &str, id: u64| -> Result<bool> {
        Ok(who.ceiling.admits_database(id)
            && checker.has(txn, Kind::Database, name, CONNECT, None)?)
    };
    let mut out = Vec::new();
    if enters(DATABASE, 0)? {
        out.push((DATABASE.to_string(), None));
    }
    for d in all(txn)? {
        if d.state == State::Ready && enters(&d.name, d.id)? {
            out.push((d.name.clone(), Some(d)));
        }
    }
    Ok(out)
}

/// Whether `name` is another database of the server, which the current role
/// may enter.
pub(crate) fn entered(txn: &dyn KvTxn, name: &str) -> bool {
    let Some(kv) = crate::datetime::current_kv() else {
        return false;
    };
    let there = match home_of(kv.instance()) {
        Some(_) if name == crate::privileges::DATABASE => Ok(true),
        Some(home) => named(&home, name).map(|d| d.is_some()),
        None => named(&kv, name).map(|d| d.is_some()),
    };
    there.is_ok_and(|t| t) && crate::beside::may_enter(txn, name).is_ok_and(|e| e)
}

/// Whether `home` is the main database of a server that can have others:
/// not a cluster's, nor a program's own.
pub(crate) fn serves(home: &Arc<dyn Kv>) -> bool {
    servers().contains_key(&home.database_instance())
}

/// A database of a server, open now.
pub(crate) struct Known {
    /// Its server's main one's instance.
    pub(crate) home: u64,
    /// Its number, 0 the main one's.
    pub(crate) id: u64,
    pub(crate) instance: u64,
    pub(crate) name: String,
}

/// The open databases of every server of this process.
pub(crate) fn open_now() -> Result<Vec<Known>> {
    // (No store is held on to: one that is dropped meanwhile closes.)
    let open: Vec<(u64, Vec<(u64, u64)>)> = servers()
        .iter()
        .map(|(&home, s)| {
            let stores = s.stores.iter();
            (
                home,
                stores.map(|(&id, k)| (id, k.database_instance())).collect(),
            )
        })
        .collect();
    let mut out = Vec::new();
    for (home, stores) in open {
        out.push(Known {
            home,
            id: 0,
            instance: home,
            name: crate::privileges::DATABASE.into(),
        });
        let Some(kv) = stores.iter().find_map(|&(_, i)| home_of(i)) else {
            continue;
        };
        let mut names: BTreeMap<u64, String> = all(&*kv.begin(TxnOptions::read_only())?)?
            .into_iter()
            .map(|d| (d.id, d.name))
            .collect();
        for (id, instance) in stores {
            if let Some(name) = names.remove(&id) {
                out.push(Known {
                    home,
                    id,
                    instance,
                    name,
                });
            }
        }
    }
    Ok(out)
}

/// Whether `home`'s server has a database beside its main one.
pub fn several(home: &Arc<dyn Kv>) -> bool {
    servers()
        .get(&home.database_instance())
        .is_some_and(|s| !s.stores.is_empty())
}

/// `nc_catalog.databases`: those the current role may enter.
pub(crate) fn rows(txn: &dyn KvTxn) -> Result<Vec<crate::types::Row>> {
    use crate::types::Value;
    let current = here(txn)?;
    let text = |t: Option<String>| t.map_or(Value::Null, Value::Text);
    Ok(visible(txn)?
        .into_iter()
        .map(|(name, d)| {
            let current = Value::Bool(name == current);
            // (A backup of it is under the same name in the main one's.)
            let directory = d.as_ref().map(|d| format!("databases/{:016x}", d.id));
            let (owner, limit, created, comment) = match d {
                Some(d) => (
                    Some(d.owner),
                    d.connection_limit,
                    Value::TimestampTz(d.created),
                    d.comment,
                ),
                None => (None, None, Value::Null, None),
            };
            vec![
                Value::Text(name),
                text(owner),
                current,
                limit.map_or(Value::Null, |n| Value::Int(i64::from(n))),
                created,
                text(comment),
                text(directory),
            ]
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::{self, Role};

    fn memory() -> Arc<dyn Kv> {
        Arc::new(nucleus_kv::Database::open_in_memory(nucleus_kv::Options::in_memory()).unwrap())
    }

    fn write(kv: &Arc<dyn Kv>, f: impl FnOnce(&mut dyn KvTxn)) {
        let mut txn = kv.begin(TxnOptions::default()).unwrap();
        f(&mut *txn);
        txn.commit().unwrap();
    }

    fn reads(kv: &Arc<dyn Kv>, role: &str) -> bool {
        let txn = kv.begin(TxnOptions::read_only()).unwrap();
        roles::get(&*txn, role).unwrap().is_some()
    }

    #[test]
    fn roles_are_read_at_home() {
        let (home, other, apart) = (memory(), memory(), memory());
        let other = attach(
            Opened {
                kv: other,
                keys: Keys::default(),
            },
            &home,
            7,
        );
        write(&home, |t| {
            roles::put(t, &Role::new("ann")).unwrap();
            roles::put(t, &Role::new("team")).unwrap();
            roles::add_member(t, "team", "ann", false).unwrap();
        });
        assert!(reads(&home, "ann") && reads(&other, "ann"));
        assert!(!reads(&apart, "ann"));
        let txn = other.begin(TxnOptions::read_only()).unwrap();
        assert!(roles::is_member(&*txn, "ann", "team").unwrap());
        assert_eq!(roles::all(&*txn).unwrap().len(), 2);
        // A change there is seen by the next read, in the same transaction.
        write(&home, |t| roles::drop(t, "ann").unwrap());
        assert!(roles::get(&*txn, "ann").unwrap().is_none());
    }

    #[test]
    fn a_branch_has_its_databases_home() {
        let (home, other) = (memory(), memory());
        let other = attach(
            Opened {
                kv: other,
                keys: Keys::default(),
            },
            &home,
            7,
        );
        write(&home, |t| roles::put(t, &Role::new("ann")).unwrap());
        let branch = other.create_branch("trial").unwrap();
        enter(&branch);
        assert_eq!(as_named(&*home), nucleus_kv::MAIN_BRANCH);
        assert!(reads(&branch, "ann"));
    }

    #[test]
    fn a_closed_database_is_forgotten() {
        let (home, other) = (memory(), memory());
        let other = attach(
            Opened {
                kv: other,
                keys: Keys::default(),
            },
            &home,
            7,
        );
        let instance = other.instance();
        assert!(home_of(instance).is_some());
        drop(other);
        assert!(home_of(instance).is_none());
        // Its home is not kept open by it.
        assert_eq!(Arc::strong_count(&home), 1);
    }
}
