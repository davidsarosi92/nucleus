// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What a role's sessions begin with (PLAN.md §M30 A11): `ALTER ROLE r | ALL
//! [IN DATABASE d] SET name = value | RESET name | RESET ALL`, shown in
//! `nc_catalog.role_settings`.
//!
//! They are the server's, kept with the roles: `00 36 <role> 00 <where>
//! <name>`, `where` a database's number, so one renamed keeps them.  A login
//! takes them in order, a later one over an earlier: every role's
//! everywhere, every role's in this database, the role's everywhere, the
//! role's here.  They are where a session begins, not its limit: it may
//! `SET` them as any other (a limit is a token's or an access rule's).

use std::collections::BTreeMap;
use std::ops::Bound;

use nucleus_kv::KvTxn;

use crate::access;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};

const SETTINGS: [u8; 2] = [0x00, 0x36];
const VERSION: u8 = 1;

/// A setting of a role's sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleSetting {
    /// The role (`None`: every role).
    pub role: Option<String>,
    /// The number of the database it is for, 0 the main one (`None`: all).
    pub database: Option<u64>,
    /// The setting's name.
    pub name: String,
    /// Its value.
    pub value: String,
}

/// `ALTER ROLE … SET | RESET`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The role (`None`: `ALL`).
    pub role: Option<String>,
    /// `IN DATABASE d`.
    pub database: Option<String>,
    /// The setting (`None`: `RESET ALL`).
    pub name: Option<String>,
    /// Its value (`None`: `RESET`).
    pub value: Option<String>,
}

fn of_role(role: Option<&str>) -> Vec<u8> {
    let mut k = SETTINGS.to_vec();
    k.extend_from_slice(role.unwrap_or_default().as_bytes());
    k.push(0);
    k
}

fn at(role: Option<&str>, database: Option<u64>) -> Vec<u8> {
    let mut k = of_role(role);
    match database {
        None => k.push(0),
        Some(id) => {
            k.push(1);
            k.extend_from_slice(&id.to_be_bytes());
        }
    }
    k
}

fn key(s: &RoleSetting) -> Vec<u8> {
    let mut k = at(s.role.as_deref(), s.database);
    k.extend_from_slice(s.name.as_bytes());
    k
}

impl RoleSetting {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(VERSION)
            .opt_str(self.role.as_deref())
            .u8(u8::from(self.database.is_some()))
            .u64(self.database.unwrap_or(0))
            .str(&self.name)
            .str(&self.value);
        w.0
    }

    fn decode(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b);
        if r.u8()? != VERSION {
            return Err(Error::internal("unknown version of a role's setting"));
        }
        let role = r.opt_str()?;
        let held = r.u8()? == 1;
        let database = r.u64()?;
        Ok(Self {
            role,
            database: held.then_some(database),
            name: r.str()?,
            value: r.str()?,
        })
    }
}

fn under(txn: &dyn KvTxn, prefix: &[u8]) -> Result<Vec<RoleSetting>> {
    let end = nucleus_kv::prefix_end(prefix).expect("a catalog prefix");
    crate::databases::at_home(txn, |txn| {
        txn.scan(Bound::Included(prefix), Bound::Excluded(&end))?
            .map(|e| RoleSetting::decode(&e?.1))
            .collect()
    })
}

/// What a session of `role` begins with in the database `txn` reads.
pub(crate) fn of(txn: &dyn KvTxn, role: &str) -> Result<BTreeMap<String, String>> {
    let here = Some(crate::databases::number(txn.instance()));
    let mut out = BTreeMap::new();
    for role in [None, Some(role)] {
        for database in [None, here] {
            for s in under(txn, &at(role, database))? {
                out.insert(s.name, s.value);
            }
        }
    }
    Ok(out)
}

/// Whether the current role may change these: a role its own; who manages
/// it, its; every role's in a database, the database's owner; every role's
/// everywhere, an administrator.
fn may_change(txn: &dyn KvTxn, c: &Change) -> Result<()> {
    let who = access::current();
    if who.token.is_some() {
        return Err(Error::insufficient_privilege(
            "permission denied: a token session cannot change what a role's sessions begin with",
        ));
    }
    let Some(role) = &c.role else {
        return match &c.database {
            Some(d) => crate::databases::administers(txn, d),
            None => access::require_superuser("ALTER ROLE ALL SET"),
        };
    };
    let found = crate::roles::get(txn, role)?
        .ok_or_else(|| Error::undefined_object(format!("role \"{role}\" does not exist")))?;
    match who.user == *role {
        true => Ok(()),
        false => crate::roles::may_manage(txn, found.superuser),
    }
}

/// Runs `c` in `txn`, of the main database.
pub(crate) fn change(txn: &mut dyn KvTxn, c: &Change) -> Result<()> {
    may_change(&*txn, c)?;
    let database = match &c.database {
        Some(d) => Some(crate::databases::id_of(&*txn, d)?),
        None => None,
    };
    let Some(name) = &c.name else {
        for s in under(&*txn, &at(c.role.as_deref(), database))? {
            txn.delete(&key(&s))?;
        }
        return Ok(());
    };
    let s = RoleSetting {
        role: c.role.clone(),
        database,
        name: name.clone(),
        value: c.value.clone().unwrap_or_default(),
    };
    match c.value {
        Some(_) => {
            txn.sql_objects()?;
            txn.put(&key(&s), &s.encode())?;
        }
        None => {
            txn.delete(&key(&s))?;
        }
    }
    Ok(())
}

/// Those the current role may see: an administrator all, others their own
/// and every role's; of the databases they may enter.  With the databases'
/// names.
pub fn visible(txn: &dyn KvTxn) -> Result<Vec<(RoleSetting, Option<String>)>> {
    let who = access::current();
    let databases: BTreeMap<u64, String> = crate::databases::visible(txn)?
        .into_iter()
        .map(|(name, d)| (d.map_or(0, |d| d.id), name))
        .collect();
    let mut out = Vec::new();
    for s in under(txn, &SETTINGS)? {
        if !who.superuser && s.role.as_ref().is_some_and(|r| *r != who.user) {
            continue;
        }
        match s.database {
            None => out.push((s, None)),
            Some(id) => {
                if let Some(name) = databases.get(&id).cloned() {
                    out.push((s, Some(name)));
                }
            }
        }
    }
    Ok(out)
}

/// Role `role` was dropped.
pub(crate) fn forget_role(txn: &mut dyn KvTxn, role: &str) -> Result<()> {
    for s in under(&*txn, &of_role(Some(role)))? {
        txn.delete(&key(&s))?;
    }
    Ok(())
}

/// Role `from` is called `to` now.
pub(crate) fn rename_role(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut s in under(&*txn, &of_role(Some(from)))? {
        txn.delete(&key(&s))?;
        s.role = Some(to.to_string());
        txn.put(&key(&s), &s.encode())?;
    }
    Ok(())
}

/// Database `id` was dropped.
pub(crate) fn forget_database(txn: &mut dyn KvTxn, id: u64) -> Result<()> {
    for s in under(&*txn, &SETTINGS)? {
        if s.database == Some(id) {
            txn.delete(&key(&s))?;
        }
    }
    Ok(())
}
