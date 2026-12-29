// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What a session keeps of its devices' shapes between their rounds
//! (gh #76): the keys written since the device's position, so that a
//! round compares those rows alone — read at both snapshots, the query's
//! conditions and the table's policies run on them — not the shape whole.
//!
//! The keys come of a watch ([`nucleus_kv::Kv::watch_writes_keyed`], a
//! live query's), begun before the snapshot of the round that compared
//! the whole; what it cannot say key by key (the catalog changed, too
//! many keys, a bulk load) is compared whole again, and so is a shape
//! whose rows are not each its own answer (a `WHERE` or a policy that
//! reads something else), and one asked for by another identity or with
//! other settings.  A key is kept until the device says, by its next
//! position, that it took the answer.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use nucleus_kv::{KvTxn, Timestamp, TxnOptions, WRITTEN_KEYS, WriteWatch, WrittenKeys};

use super::{Compared, Shape, Write};
use crate::access::Who;
use crate::ast::Statement;
use crate::binder::{Binder, Bound};
use crate::catalog::Table;
use crate::error::{Error, Result};
use crate::live::{Context, RowwisePlans};

/// The setting that chooses: `auto`, or `whole` (always the whole shape);
/// for tests also `keys`: `55000` where a device's position is not
/// answered from the keys, and `parts`: every shape that may be is copied
/// in parts, of a few rows.
pub(crate) const SETTING: &str = "sync_changes";

/// The shapes a session follows, by their query's text.
#[derive(Default)]
pub(crate) struct Rounds {
    by_query: HashMap<String, Followed>,
    /// `keys`: nothing but them.
    only: bool,
    /// `parts`: a shape in parts, small ones, whatever its size.
    pub(crate) small: bool,
    /// On a device: the server that answered this session last takes a
    /// write's changed columns alone.
    pub(crate) takes_changed: bool,
}

struct Followed {
    who: Option<Arc<Who>>,
    watch: WriteWatch,
    /// The snapshot the keys are known since; none until a round compared
    /// the whole.
    since: Option<Timestamp>,
    /// A position whose rows are the same as `since`'s: nothing was sent.
    same: Option<Timestamp>,
    /// The keys written after `since`, up to `upto`: the last answer's
    /// snapshot.
    keys: BTreeSet<Vec<u8>>,
    upto: Timestamp,
}

impl Followed {
    /// The snapshot to compare with for a device at `position`, the keys
    /// up to `now` taken: `None` where they do not say what changed.
    fn base(&mut self, position: Timestamp, now: Timestamp) -> Option<Timestamp> {
        let since = self.since?;
        let WrittenKeys::Keys(new) = self.watch.written(self.upto, now) else {
            self.since = None;
            return None;
        };
        let took = position == self.upto;
        self.upto = now;
        if took {
            // What it was sent it has.
            self.since = Some(position);
            self.same = None;
            self.keys.clear();
        }
        self.keys.extend(new);
        if self.keys.len() > WRITTEN_KEYS {
            self.since = None;
            return None;
        }
        if took || self.same == Some(position) {
            return self.since;
        }
        (position >= since).then_some(position)
    }
}

impl Rounds {
    /// Begins to follow those of `shapes` not followed yet, and lets go
    /// of the others (a session's device asks for all of its own).
    pub(crate) fn follow(&mut self, cx: &Context<'_>, shapes: &[Shape]) -> Result<()> {
        let txn = cx.kv.begin(TxnOptions::read_only())?;
        let who = crate::access::current_who();
        let set = who.as_ref().and_then(|w| w.settings.get(SETTING).cloned());
        let how = match set {
            Some(s) => s,
            None => crate::dbsettings::get(&*txn, SETTING)?,
        };
        self.only = how.eq_ignore_ascii_case("keys");
        self.small = how.eq_ignore_ascii_case("parts");
        if !self.only && !self.small && !choice(&how)?.eq("auto") {
            self.by_query.clear();
            return Ok(());
        }
        self.by_query
            .retain(|q, f| f.who == who && shapes.iter().any(|s| s.query == *q));
        for s in shapes {
            if self.by_query.contains_key(&s.query) {
                continue;
            }
            // (What is wrong with it is said as it is answered.)
            let Ok(Some(plans)) = plans_of(cx, s, &*txn) else {
                continue;
            };
            if let Some(watch) = plans.follow(cx.kv) {
                let f = Followed {
                    who: who.clone(),
                    watch,
                    since: None,
                    same: None,
                    keys: BTreeSet::new(),
                    upto: Timestamp::default(),
                };
                self.by_query.insert(s.query.clone(), f);
            }
        }
        Ok(())
    }

    /// The rows of `s` that may differ from the device's: those written
    /// since its position (up to the key `upto`, if it holds no more), and
    /// those of its own `writes` (answered with their rows).  `None`: the
    /// whole is to be compared.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn written(
        &mut self,
        cx: &Context<'_>,
        s: &Shape,
        now: &dyn KvTxn,
        t: &Table,
        bound: &Bound,
        writes: &[Write],
        upto: Option<&[u8]>,
    ) -> Result<Option<Compared>> {
        let r = self.written_rows(cx, s, now, t, bound, writes, upto)?;
        if r.is_none() && self.only && s.position.is_some() {
            return Err(Error::prerequisite(format!(
                "SYNC: shape \"{}\"'s changes are not known by their keys",
                s.name
            )));
        }
        Ok(r)
    }

    #[allow(clippy::too_many_arguments)]
    fn written_rows(
        &mut self,
        cx: &Context<'_>,
        s: &Shape,
        now: &dyn KvTxn,
        t: &Table,
        bound: &Bound,
        writes: &[Write],
        upto: Option<&[u8]>,
    ) -> Result<Option<Compared>> {
        let (Some(position), Some(f)) = (s.position, self.by_query.get_mut(&s.query)) else {
            return Ok(None);
        };
        let Some(base) = f.base(position, now.read_ts()) else {
            return Ok(None);
        };
        let Some(plans) = rowwise(bound, now) else {
            return Ok(None);
        };
        let past = cx.kv.begin(TxnOptions {
            at: Some(base),
            ..TxnOptions::read_only()
        });
        let past = match past {
            Ok(txn) => txn,
            Err(nucleus_kv::Error::SnapshotTooOld) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut keys = f.keys.clone();
        if let Some(upto) = upto {
            keys.retain(|k| k.as_slice() <= upto);
        }
        for w in writes.iter().filter(|w| w.table == s.table) {
            // (One that is no key of the table was refused.)
            if let Ok(k) = super::key_values(now, t, w) {
                keys.insert(crate::catalog::row_key(t, &k));
            }
        }
        let keys: Vec<Vec<u8>> = keys.into_iter().collect();
        let read = |txn: &dyn KvTxn| -> Result<Vec<_>> {
            let rows = plans.read(cx, f.who.as_ref(), &[], txn, &keys)?;
            Ok(rows.into_iter().map(|(_, r)| r).collect())
        };
        crate::metrics::SYNC_KEYS.inc();
        Ok(Some(Compared {
            columns: columns_of(bound),
            rows: read(now)?,
            past: Some(read(&*past)?),
            ranges: plans.ranges(),
            by_keys: true,
            own: None,
            part: Vec::new(),
            upto: None,
        }))
    }

    /// `s` was compared whole at `at`; `same`: nothing was to be sent.
    pub(crate) fn compared(&mut self, s: &Shape, at: Timestamp, same: bool) {
        if let Some(f) = self.by_query.get_mut(&s.query) {
            f.since = Some(at);
            f.same = s.position.filter(|_| same);
            f.keys.clear();
            f.upto = at;
        }
    }

    /// Nothing written since changed what the device holds of `s`: the
    /// keys up to `at` need not be looked at again.
    pub(crate) fn quiet(&mut self, s: &Shape, at: Timestamp) {
        self.compared(s, at, true);
    }
}

/// A shape's plan over its table's rows, where each is its own answer.
pub(crate) fn rowwise(bound: &Bound, txn: &dyn KvTxn) -> Option<RowwisePlans> {
    let plan = crate::optimizer::optimize(bound.plan.clone(), txn);
    RowwisePlans::of(&plan).filter(RowwisePlans::alone)
}

pub(crate) fn plans_of(
    cx: &Context<'_>,
    s: &Shape,
    txn: &dyn KvTxn,
) -> Result<Option<RowwisePlans>> {
    let Statement::Query(q) = &s.stmt else {
        return Ok(None);
    };
    let bound = Binder::new(txn, cx.reg).checked().query(q)?;
    Ok(rowwise(&bound, txn))
}

pub(crate) fn columns_of(bound: &Bound) -> Vec<crate::session::OutColumn> {
    crate::session::columns_of(bound.scope.cols.iter().map(|c| (c.name.clone(), c.ty)))
}

/// [`SETTING`]'s value as it is kept.
pub(crate) fn choice(v: &str) -> Result<String> {
    match v.trim().to_ascii_lowercase().as_str() {
        v @ ("auto" | "whole") => Ok(v.to_string()),
        _ => Err(Error::invalid_parameter(format!(
            "{SETTING} is auto or whole"
        ))),
    }
}
