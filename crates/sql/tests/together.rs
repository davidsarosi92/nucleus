// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A transaction that writes in several databases of a server (PLAN.md
//! §M30 A14): in all of them or in none, a crash anywhere included.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_platform::Platform;
use nucleus_platform::sim::{CrashMode, Faults, SimPlatform};
use nucleus_sql::databases::{Host, Keys, Opened, close_all, named, open_all};
use nucleus_sql::{Error, Output, Result, Session};

/// A server's databases on a simulated disk, or in memory.
struct Disk {
    sim: Arc<dyn Platform>,
    /// The number of one that does not open.
    broken: Mutex<Option<u64>>,
}

fn open(platform: Arc<dyn Platform>, dir: &str) -> Result<Arc<dyn Kv>> {
    let options = Options {
        cache_bytes: 1 << 20,
        ..Options::default()
    };
    let kv = Database::open_on(platform, &PathBuf::from(dir), options)?;
    Ok(Arc::new(kv))
}

impl Host for Disk {
    fn open(&self, id: u64, _new: bool) -> Result<Opened> {
        if *self.broken.lock().unwrap() == Some(id) {
            return Err(Error::internal("the disk is away"));
        }
        Ok(Opened {
            kv: open(Arc::clone(&self.sim), &format!("/d{id}"))?,
            keys: Keys::default(),
        })
    }

    fn remove(&self, _id: u64) -> Result<()> {
        Ok(())
    }
}

struct Server {
    home: Arc<dyn Kv>,
    failed: Vec<String>,
}

fn start_without(sim: &Arc<SimPlatform>, broken: Option<u64>) -> Result<Server> {
    start_on(Arc::clone(sim) as Arc<dyn Platform>, broken)
}

fn start_on(platform: Arc<dyn Platform>, broken: Option<u64>) -> Result<Server> {
    let home = open(Arc::clone(&platform), "/home")?;
    let host = Arc::new(Disk {
        sim: platform,
        broken: Mutex::new(broken),
    });
    let failed = open_all(&home, host)?;
    Ok(Server {
        home,
        failed: failed.into_iter().map(|(name, _)| name).collect(),
    })
}

fn start(sim: &Arc<SimPlatform>) -> Result<Server> {
    start_without(sim, None)
}

impl Drop for Server {
    fn drop(&mut self) {
        close_all(&self.home);
    }
}

impl Server {
    fn kv(&self, database: &str) -> Arc<dyn Kv> {
        match database {
            "nucleus" => Arc::clone(&self.home),
            d => named(&self.home, d).unwrap().unwrap(),
        }
    }

    fn enter(&self, database: &str) -> Session {
        Session::new(self.kv(database))
    }

    /// The decisions kept.
    fn decisions(&self) -> usize {
        let txn = self.home.begin(TxnOptions::read_only()).unwrap();
        let (from, to) = ([0x00, 0x37], [0x00, 0x38]);
        txn.scan(
            std::ops::Bound::Included(&from),
            std::ops::Bound::Excluded(&to),
        )
        .unwrap()
        .count()
    }
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn error(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: ran ({o:?})"),
        Err(e) => e,
    }
}

fn one(s: &mut Session, sql: &str) -> String {
    match s.execute(sql).unwrap().pop() {
        Some(Output::Rows { rows, .. }) => (rows.iter())
            .map(|r| {
                let r: Vec<String> = r.iter().map(ToString::to_string).collect();
                r.join("|")
            })
            .collect::<Vec<_>>()
            .join(" "),
        o => panic!("{sql}: {o:?}"),
    }
}

const SEVERAL: &str = "ALTER DATABASE nucleus SET write_databases = 'several'";

/// Databases `shop` and `bank`, each with an account of 100 and a journal,
/// and a table of the main one.
fn shops(sim: &Arc<SimPlatform>) -> Server {
    shops_on(Arc::clone(sim) as Arc<dyn Platform>)
}

fn shops_on(platform: Arc<dyn Platform>) -> Server {
    let s = start_on(platform, None).unwrap();
    let mut main = s.enter("nucleus");
    run(&mut main, "CREATE TABLE moves (n INT PRIMARY KEY)");
    for d in ["shop", "bank"] {
        run(&mut main, &format!("CREATE DATABASE {d}"));
        run(
            &mut s.enter(d),
            "CREATE TABLE account (id INT PRIMARY KEY, amount INT CHECK (amount >= 0)); \
             INSERT INTO account VALUES (1, 100); \
             CREATE TABLE journal (n INT PRIMARY KEY, amount INT, UNIQUE (n, amount))",
        );
    }
    run(
        &mut s.enter("shop"),
        "CREATE STREAM feed (n INT); CREATE TABLE heard (n INT); \
         CREATE FUNCTION hear() RETURNS trigger LANGUAGE plpgsql AS \
           $$ BEGIN INSERT INTO heard VALUES (NEW.n); RETURN NEW; END $$; \
         CREATE TRIGGER t AFTER INSERT ON journal FOR EACH ROW EXECUTE FUNCTION hear()",
    );
    run(&mut main, SEVERAL);
    s
}

/// What the moves left in the shop's stream, in its order, and what a
/// trigger there wrote.
const FED: &str = "SELECT (SELECT count(*) FROM shop.public.feed), \
                   (SELECT count(*) FROM shop.public.heard)";

const SUM: &str = "SELECT (SELECT amount FROM shop.public.account), \
                   (SELECT amount FROM bank.public.account), \
                   (SELECT count(*) FROM shop.public.journal), \
                   (SELECT count(*) FROM bank.public.journal), (SELECT count(*) FROM moves)";

/// Moves 1 from the shop to the bank, as move `n`.
fn transfer(s: &mut Session, n: i32) -> Result<()> {
    transfer_in(s, n, true)
}

/// …, or, not `to_bank`, the other way.
fn transfer_in(s: &mut Session, n: i32, to_bank: bool) -> Result<()> {
    let (out, back) = if to_bank { ("-", "+") } else { ("+", "-") };
    s.execute(&format!(
        "BEGIN; \
         UPDATE shop.public.account SET amount = amount {out} 1; \
         INSERT INTO shop.public.journal VALUES ({n}, -1); \
         INSERT INTO shop.public.feed VALUES ({n}); \
         UPDATE bank.public.account SET amount = amount {back} 1; \
         INSERT INTO bank.public.journal VALUES ({n}, 1); \
         INSERT INTO nucleus.public.moves VALUES ({n}); \
         COMMIT"
    ))
    .map(drop)
}

/// From any of them, in blocks and in one statement; rolled back, whole or
/// to a savepoint, everywhere.
#[test]
fn in_all_or_in_none() {
    let sim = Arc::new(SimPlatform::new(1));
    let s = shops(&sim);
    let mut main = s.enter("nucleus");
    let mut shop = s.enter("shop");
    transfer(&mut main, 1).unwrap();
    assert_eq!(one(&mut main, SUM), "99|101|1|1|1");
    transfer(&mut shop, 2).unwrap();
    assert_eq!(one(&mut main, SUM), "98|102|2|2|2");
    // Without the main one: its decision is there all the same.
    run(
        &mut shop,
        "BEGIN; UPDATE account SET amount = amount - 1; \
         UPDATE bank.public.account SET amount = amount + 1; COMMIT",
    );
    assert_eq!(one(&mut main, SUM), "97|103|2|2|2");
    // One statement.
    run(
        &mut shop,
        "WITH taken AS (UPDATE account SET amount = amount - 7 RETURNING 7 AS n) \
         UPDATE bank.public.account SET amount = amount + (SELECT n FROM taken)",
    );
    assert_eq!(one(&mut main, SUM), "90|110|2|2|2");

    run(
        &mut main,
        "BEGIN; UPDATE shop.public.account SET amount = 0; SAVEPOINT a; \
         UPDATE bank.public.account SET amount = 0; ROLLBACK TO a; \
         UPDATE bank.public.account SET amount = 190; UPDATE shop.public.account SET amount = 10; \
         COMMIT",
    );
    assert_eq!(one(&mut main, SUM), "10|190|2|2|2");
    run(
        &mut main,
        "BEGIN; UPDATE shop.public.account SET amount = 0; \
         UPDATE bank.public.account SET amount = 0; ROLLBACK",
    );
    // Refused in the second: undone in the first.
    let e = transfer(&mut main, 1).unwrap_err();
    assert_eq!(e.code, "23505");
    run(&mut main, "ROLLBACK");
    assert_eq!(one(&mut main, SUM), "10|190|2|2|2");

    // The decisions done with go with the next, and at a start.
    assert_eq!(s.decisions(), 1);
    drop((main, shop, s));
    let s = start(&sim).unwrap();
    assert_eq!(s.decisions(), 0);
    assert_eq!(one(&mut s.enter("nucleus"), SUM), "10|190|2|2|2");
}

/// A conflict in any of them is one of the transaction, in none of them
/// anything of it.
#[test]
fn a_conflict_in_one_is_everyones() {
    let sim = Arc::new(SimPlatform::new(2));
    let s = shops(&sim);
    for lost in [
        "shop.public.account",
        "bank.public.account",
        "nucleus.public.moves",
    ] {
        let mut main = s.enter("nucleus");
        run(&mut main, "DELETE FROM moves; INSERT INTO moves VALUES (0)");
        let before = one(&mut main, SUM);
        run(
            &mut main,
            "BEGIN; UPDATE shop.public.account SET amount = 1; \
             UPDATE bank.public.account SET amount = 1; UPDATE moves SET n = 5",
        );
        let set = match lost {
            "nucleus.public.moves" => "n = n",
            _ => "amount = amount",
        };
        run(&mut s.enter("nucleus"), &format!("UPDATE {lost} SET {set}"));
        assert_eq!(error(&mut main, "COMMIT").code, "40001", "{lost}");
        assert_eq!(one(&mut main, SUM), before, "{lost}");
        // And nothing of it is in anybody's way.
        run(
            &mut main,
            "BEGIN; UPDATE shop.public.account SET amount = amount; \
             UPDATE bank.public.account SET amount = amount; UPDATE moves SET n = n; COMMIT",
        );
    }
}

/// By the setting alone: the server's, and a database's own where it has
/// one that is narrower.
#[test]
fn as_the_setting_says() {
    let sim = Arc::new(SimPlatform::new(3));
    let s = shops(&sim);
    let mut main = s.enter("nucleus");
    let mut shop = s.enter("shop");
    let both = "BEGIN; UPDATE account SET amount = 5; UPDATE bank.public.account SET amount = 5";
    for (server, own, refused) in [
        ("several", None, None),
        ("several", Some("several"), None),
        ("several", Some("one"), Some("0A000")),
        ("several", Some("none"), Some("42501")),
        ("one", None, Some("0A000")),
        ("one", Some("several"), Some("0A000")),
        ("none", Some("several"), Some("42501")),
    ] {
        run(
            &mut main,
            &format!("ALTER DATABASE nucleus SET write_databases = '{server}'"),
        );
        run(
            &mut main,
            &match own {
                Some(v) => format!("ALTER DATABASE shop SET write_databases = '{v}'"),
                None => "ALTER DATABASE shop RESET write_databases".into(),
            },
        );
        let r = shop.execute(both);
        let got = r.err().map(|e| e.code.to_string());
        assert_eq!(got.as_deref(), refused, "{server}, {own:?}");
        run(&mut shop, "ROLLBACK");
        // Written elsewhere first, then here.
        let r = shop.execute(
            "BEGIN; UPDATE bank.public.account SET amount = 5; UPDATE account SET amount = 5",
        );
        let got = r.err().map(|e| e.code.to_string());
        assert_eq!(got.as_deref(), refused, "{server}, {own:?}, the other way");
        run(&mut shop, "ROLLBACK");
    }
    let e = error(
        &mut main,
        "ALTER DATABASE nucleus SET write_databases = 'all'",
    );
    assert_eq!(e.code, "22023");
}

/// One whose database does not open keeps its decision until it does; one
/// whose database is dropped does not.
#[test]
fn decided_when_it_opens() {
    let sim = Arc::new(SimPlatform::new(4));
    let mut met = false;
    for n in 1..400 {
        let sim = {
            let fresh = Arc::new(SimPlatform::new(4));
            drop(shops(&fresh));
            fresh
        };
        let s = start(&sim).unwrap();
        let mut main = s.enter("nucleus");
        sim.sim_fs().crash_after_ops(n);
        let ok = transfer(&mut main, 1).is_ok();
        if sim.sim_fs().crash_count() == 0 {
            sim.sim_fs().crash();
        }
        drop((main, s));
        // Which is prepared in the shop, and decided?
        let s = start_without(&sim, Some(number(&sim, "shop"))).unwrap();
        assert_eq!(s.failed, ["shop"]);
        let moved = one(&mut s.enter("nucleus"), "SELECT count(*) FROM moves") == "1";
        assert_eq!(s.decisions(), usize::from(moved), "op {n}");
        drop(s);
        let s = start(&sim).unwrap();
        assert_eq!(s.decisions(), 0);
        let mut main = s.enter("nucleus");
        let want = if moved {
            "99|101|1|1|1"
        } else {
            "100|100|0|0|0"
        };
        assert_eq!(one(&mut main, SUM), want, "op {n}");
        met |= moved && !ok;
        if ok {
            break;
        }
    }
    assert!(met, "no crash between the decision and its end");
    drop(sim);
}

/// A decision is kept until the commit it stands for is on disk, though
/// the next transaction in several databases is in others.
#[test]
fn a_decision_stays_until_it_is_done_with() {
    let sim = Arc::new(SimPlatform::new(5));
    let s = shops(&sim);
    let mut main = s.enter("nucleus");
    for (n, d) in [(1, "shop"), (2, "bank")] {
        run(
            &mut main,
            &format!(
                "BEGIN; INSERT INTO {d}.public.journal VALUES ({n}, 0); \
                 INSERT INTO moves VALUES ({n}); COMMIT"
            ),
        );
    }
    sim.sim_fs().crash();
    drop((main, s));
    let s = start(&sim).unwrap();
    let got = one(&mut s.enter("nucleus"), SUM);
    assert_eq!(got, "100|100|1|1|2");
}

/// The number of database `name`, as its directory is named.
fn number(sim: &Arc<SimPlatform>, name: &str) -> u64 {
    let home = open(Arc::clone(sim) as Arc<dyn Platform>, "/home").unwrap();
    let txn = home.begin(TxnOptions::read_only()).unwrap();
    nucleus_sql::databases::get(&*txn, name)
        .unwrap()
        .unwrap()
        .id
}

/// Transfers, a crash at every I/O operation of them, and at some of the
/// start after it: the money is all there, every move is in all three
/// databases or in none, those acknowledged in all.
#[test]
fn a_crash_anywhere_loses_no_money() {
    let begun = |seed| {
        let sim = Arc::new(SimPlatform::new(seed));
        drop(shops(&sim));
        sim
    };
    let run_on = |sim: &Arc<SimPlatform>| -> i32 {
        let mut acked = 0;
        let Ok(s) = start(sim) else { return 0 };
        if !s.failed.is_empty() {
            return 0;
        }
        let mut from = [s.enter("nucleus"), s.enter("bank"), s.enter("shop")];
        for n in 1..=4 {
            match transfer(&mut from[n as usize % 3], n) {
                Ok(()) => acked = n,
                Err(e) => {
                    assert_ne!(e.code, "40001", "{e:?}");
                    break;
                }
            }
        }
        acked
    };
    let sim = begun(7);
    let before = sim.sim_fs().op_count();
    assert_eq!(run_on(&sim), 4);
    let total = sim.sim_fs().op_count() - before;
    let mut unacknowledged = 0;
    for mode in [CrashMode::DropUnsynced, CrashMode::Torn] {
        for n in 1..=total {
            let sim = begun(7);
            sim.sim_fs().set_faults(Faults {
                crash_mode: mode,
                ..Faults::default()
            });
            sim.sim_fs().crash_after_ops(n);
            let acked = run_on(&sim);
            if sim.sim_fs().crash_count() == 0 {
                sim.sim_fs().crash();
            }
            if n % 5 == 0 {
                // Cut again as it starts.
                sim.sim_fs().crash_after_ops(1 + n % 41);
                let started = start(&sim).is_ok();
                if started {
                    sim.sim_fs().crash();
                }
            }
            let at = format!("{mode:?} op {n}, {acked} acknowledged");
            let s = start(&sim).unwrap_or_else(|e| panic!("{at}: {e:?}"));
            assert!(s.failed.is_empty(), "{at}: {:?}", s.failed);
            let mut main = s.enter("nucleus");
            let got = one(&mut main, SUM);
            let k: i32 = got.rsplit('|').next().unwrap().parse().unwrap();
            assert!(k == acked || k == acked + 1, "{at}: {got}");
            assert_eq!(got, format!("{}|{}|{k}|{k}|{k}", 100 - k, 100 + k), "{at}");
            assert_eq!(one(&mut main, FED), format!("{k}|{k}"), "{at}");
            unacknowledged += k - acked;
            // And it goes on.
            transfer(&mut main, 9).unwrap_or_else(|e| panic!("{at}: {e:?}"));
        }
    }
    assert!(unacknowledged > 0, "no crash after a decision");
}

/// Many at once, from every database, over the same accounts: each that
/// was acknowledged is there once, in all three.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn many_at_once() {
    const EACH: i32 = 25;
    let platform = nucleus_platform::memory::MemoryPlatform::new().unwrap();
    let s = shops_on(Arc::new(platform));
    let retried = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for t in 0..6 {
            let (s, retried) = (&s, &retried);
            scope.spawn(move || {
                let mut own = s.enter(["nucleus", "shop", "bank"][t as usize % 3]);
                for i in 0..EACH {
                    let n = 1 + t * EACH + i;
                    let mut tries = 0;
                    while let Err(e) = transfer_in(&mut own, n, t % 2 == 0) {
                        assert_eq!(e.code, "40001", "{e:?}");
                        run(&mut own, "ROLLBACK");
                        retried.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tries += 1;
                        assert!(tries < 5000, "never through");
                        std::thread::sleep(std::time::Duration::from_micros(200 * (t as u64 + 1)));
                    }
                }
            });
        }
    });
    let mut main = s.enter("nucleus");
    let all = 6 * EACH;
    assert_eq!(one(&mut main, SUM), format!("100|100|{all}|{all}|{all}"));
    assert_eq!(one(&mut main, FED), format!("{all}|{all}"));
    assert!(retried.into_inner() > 0, "nobody met anybody");
}
