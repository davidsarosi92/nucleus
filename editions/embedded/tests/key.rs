// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! An embedded database under a key the application gives (gh #87): what
//! is written holds none of it in the clear, and it opens with its key
//! alone.  (A program of its own: the backups' key is the process's.)

// The C API is called as C would: through raw pointers.
#![allow(unsafe_code)]
#![cfg(not(target_os = "wasi"))]

use std::ffi::{CStr, CString, c_int};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Error, Value};
use nucleus_embedded::{
    BackupKey, Database, OpenError, Options, PageCipher, ffi, options, set_backup_key,
};

/// A fresh directory under the OS temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("nucleus-key-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn at(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Held by a test that sets the process's key for backups.
static BACKUPS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn under(key: u8) -> Options {
    let mut o = options("cache=16MB", false).unwrap();
    o.encryption_key = Some(PageCipher::new([key; 32]));
    o
}

fn clear() -> Options {
    options("", false).unwrap()
}

fn client(db: &Database) -> Client {
    Client::over(Box::new(db.connect().unwrap()), Config::default()).unwrap()
}

/// How often `word` is in the files under `dir`.
fn found(dir: &Path, word: &str) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            n += found(&e.path(), word);
        } else if let Ok(bytes) = std::fs::read(e.path()) {
            n += bytes
                .windows(word.len())
                .filter(|w| *w == word.as_bytes())
                .count();
        }
    }
    n
}

const WORD: &str = "SECRETWORD";

fn write(db: &Database) {
    let mut c = client(db);
    c.execute("CREATE TABLE t (id int PRIMARY KEY, v text)", &[])
        .unwrap();
    c.execute("INSERT INTO t VALUES (1, $1)", &[Value::Text(WORD.into())])
        .unwrap();
}

fn read(db: &Database) -> Value {
    let mut c = client(db);
    c.rows("SELECT v FROM t WHERE id = 1", &[])
        .unwrap()
        .remove(0)
        .remove(0)
}

#[test]
fn a_database_is_opened_with_its_key_alone() {
    let tmp = TempDir::new("alone");
    let word = Value::Text(WORD.into());
    let (sealed, plain) = (tmp.at("sealed"), tmp.at("plain"));
    let db = Database::open_with(&sealed, under(7)).unwrap();
    write(&db);
    // Open (its log not yet checkpointed), and closed.
    assert_eq!(found(Path::new(&sealed), WORD), 0);
    assert!(!format!("{} {db:?}", db.name()).contains("7, 7"));

    // Open in this process: shared with who gives the key.
    let same = Database::open_with(&sealed, under(7)).unwrap();
    assert_eq!(read(&same), word);
    same.close().unwrap();
    let refused = |r: Result<Database, OpenError>| r.map(|_| ()).unwrap_err();
    let open = refused(Database::open_with(&sealed, clear()));
    assert!(matches!(open, OpenError::KeyNeeded(_)), "{open:?}");
    let open = refused(Database::open_with(&sealed, under(8)));
    assert!(matches!(open, OpenError::WrongKey(_)), "{open:?}");
    let e = Database::open(&sealed, "").map(|_| ()).unwrap_err();
    assert!(e.contains("its key is needed"), "{e}");
    // (Those refused left the open one be.)
    assert_eq!(read(&db), word);
    db.close().unwrap();
    assert_eq!(found(Path::new(&sealed), WORD), 0);

    // Closed.
    let e = refused(Database::open_with(&sealed, clear()));
    assert!(matches!(e, OpenError::KeyNeeded(_)), "{e:?}");
    let e = refused(Database::open_with(&sealed, under(8)));
    assert!(matches!(e, OpenError::WrongKey(_)), "{e:?}");
    let e = Database::open(&sealed, "").map(|_| ()).unwrap_err();
    assert!(e.contains("its key is needed"), "{e}");
    let db = Database::open_with(&sealed, under(7)).unwrap();
    assert_eq!(read(&db), word);
    db.close().unwrap();

    // One in the clear: the search finds what it looks for, and a key is
    // refused, open and closed.
    let db = Database::open(&plain, "").unwrap();
    write(&db);
    let e = refused(Database::open_with(&plain, under(7)));
    assert!(matches!(e, OpenError::NotEncrypted(_)), "{e:?}");
    db.close().unwrap();
    assert!(found(Path::new(&plain), WORD) > 0);
    let e = refused(Database::open_with(&plain, under(7)));
    assert!(matches!(e, OpenError::NotEncrypted(_)), "{e:?}");
    // Not a key's trouble.
    std::fs::write(tmp.at("file"), "x").unwrap();
    let e = refused(Database::open_with(&tmp.at("file"), under(7)));
    assert!(matches!(e, OpenError::Other(_)), "{e:?}");
    // In the clear until now, encrypted.
    let key = PageCipher::new([7; 32]);
    nucleus_kv::encrypt(&plain, &clear(), &key).unwrap();
    let db = Database::open_with(&plain, under(7)).unwrap();
    assert_eq!(read(&db), word);
    db.close().unwrap();
    assert_eq!(found(Path::new(&plain), WORD), 0);
}

/// A new key given to the open database: shared, and opened later, with
/// that one.
#[test]
fn a_new_key_takes_the_place_of_the_first() {
    let tmp = TempDir::new("new");
    let dir = tmp.at("db");
    let db = Database::open_with(&dir, under(1)).unwrap();
    write(&db);
    let kv = db.kv().unwrap();
    kv.rekey(PageCipher::new([2; 32])).unwrap();
    let e = Database::open_with(&dir, under(1)).unwrap_err();
    assert!(matches!(e, OpenError::WrongKey(_)), "{e:?}");
    Database::open_with(&dir, under(2))
        .unwrap()
        .close()
        .unwrap();
    // (The maintenance seals the pages again.)
    let started = Instant::now();
    while kv.rekey_state() != nucleus_kv::Rekey::Idle {
        assert!(started.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(kv);
    db.close().unwrap();
    let e = Database::open_with(&dir, under(1)).unwrap_err();
    assert!(matches!(e, OpenError::WrongKey(_)), "{e:?}");
    let db = Database::open_with(&dir, under(2)).unwrap();
    assert_eq!(read(&db), Value::Text(WORD.into()));
    db.close().unwrap();
}

#[test]
fn a_backup_is_not_made_in_the_clear_unknowingly() {
    let _one = BACKUPS.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new("backup");
    let to = |name: &str| format!("BACKUP TO '{}'", tmp.at(name));
    let db = Database::open_with(&tmp.at("db"), under(3)).unwrap();
    write(&db);
    let mut c = client(&db);
    match c.execute(&to("refused"), &[]) {
        Err(Error::Server(e)) => assert_eq!(e.code, "55000", "{e:?}"),
        other => panic!("{other:?}"),
    }
    assert!(!Path::new(&tmp.at("refused")).exists());
    // One in the clear is backed up as before.
    let plain = Database::open(&tmp.at("plain"), "").unwrap();
    client(&plain).execute(&to("of-plain"), &[]).unwrap();
    set_backup_key(Some(BackupKey::new([4; 32])));
    c.execute(&to("sealed"), &[]).unwrap();
    set_backup_key(None);
    assert_eq!(found(Path::new(&tmp.at("sealed")), WORD), 0);
    drop(c);
    db.close().unwrap();
    plain.close().unwrap();
}

/// The copy made before an upgrade is of the files as they are: sealed,
/// and opened with the same key.
#[test]
fn the_copy_before_an_upgrade_is_sealed() {
    let tmp = TempDir::new("upgrade");
    let dir = tmp.at("db");
    // A release of the next level.
    let newer = |mut o: Options| {
        o.upgrade.target_level = Some(nucleus_storage::compat::LEVEL + 1);
        o
    };
    let db = Database::open_with(&dir, under(5)).unwrap();
    write(&db);
    db.close().unwrap();
    // Without its key nothing is copied or raised.
    assert!(Database::open_with(&dir, newer(clear())).is_err());
    assert_eq!(std::fs::read_dir(&tmp.0).unwrap().count(), 1);
    let db = Database::open_with(&dir, newer(under(5))).unwrap();
    db.close().unwrap();
    let copy = std::fs::read_dir(&tmp.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| *p != Path::new(&dir))
        .expect("a copy beside it");
    assert_eq!(found(&tmp.0, WORD), 0);
    let copy = copy.to_str().unwrap();
    let e = Database::open_with(copy, clear()).unwrap_err();
    assert!(matches!(e, OpenError::KeyNeeded(_)), "{e:?}");
    let db = Database::open_with(copy, under(5)).unwrap();
    assert_eq!(read(&db), Value::Text(WORD.into()));
    db.close().unwrap();
}

#[test]
fn from_c() {
    let _one = BACKUPS.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new("c");
    let path = CString::new(tmp.at("db")).unwrap();
    let options = CString::new("cache=16MB").unwrap();
    // What it says: `None` once opened (and closed again).
    let open = |key: Option<&[u8]>| -> Option<(c_int, String)> {
        let (mut problem, mut error) = (-1, ptr::null_mut());
        let (at, len) = key.map_or((ptr::null(), 0), |k| (k.as_ptr(), k.len()));
        // SAFETY: strings, a key and places to write to that live on.
        unsafe {
            let (p, o) = (path.as_ptr(), options.as_ptr());
            let db = ffi::nce_open_key(p, o, at, len, &mut problem, &mut error);
            if !db.is_null() {
                assert!(error.is_null());
                assert_eq!(ffi::nce_close(db, ptr::null_mut()), 0);
                return None;
            }
            // (Neither asked for.)
            let none = ffi::nce_open_key(p, o, at, len, ptr::null_mut(), ptr::null_mut());
            assert!(none.is_null());
            let says = CStr::from_ptr(error).to_str().unwrap().to_string();
            ffi::nce_free_error(error);
            Some((problem, says))
        }
    };
    let (key, other) = ([0xabu8; 32], [0xcdu8; 32]);
    let (problem, says) = open(Some(&key[..31])).unwrap();
    assert_eq!(problem, ffi::NCE_OTHER);
    assert!(says.contains("31 bytes"), "{says}");
    assert_eq!(open(Some(&key)), None);
    assert_eq!(open(None).unwrap().0, ffi::NCE_KEY_NEEDED);
    assert_eq!(open(Some(&other)).unwrap().0, ffi::NCE_WRONG_KEY);
    assert_eq!(open(Some(&key)), None);
    // SAFETY: a key's bytes, or none; a place for the error.
    unsafe {
        let mut error = ptr::null_mut();
        assert_eq!(ffi::nce_set_backup_key(key.as_ptr(), 5, &mut error), -1);
        assert!(CStr::from_ptr(error).to_str().unwrap().contains("5 bytes"));
        ffi::nce_free_error(error);
        assert_eq!(
            ffi::nce_set_backup_key(key.as_ptr(), 32, ptr::null_mut()),
            0
        );
        assert!(nucleus_sql::backup::backup_key().is_some());
        assert_eq!(ffi::nce_set_backup_key(ptr::null(), 0, ptr::null_mut()), 0);
        assert!(nucleus_sql::backup::backup_key().is_none());
    }
    std::fs::remove_dir_all(tmp.at("db")).unwrap();
    assert_eq!(open(None), None);
    assert_eq!(open(Some(&key)).unwrap().0, ffi::NCE_NOT_ENCRYPTED);
}
