// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The connector of any [`Dialect`].

use std::sync::Arc;

use nucleus_client::{Progress, Step};
use nucleus_sql::ext::foreign::{
    Aggregation, Attempt, Change, Conjunct, Connector, Context, Join, Location, More, Options,
    Order, RemoteTable, Request, Rows, SourceColumn, Support,
};
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};

use crate::dialect::{self, Dialect};
use crate::held::{Kept, Shared};
use crate::link::{self, Encryption, Link};

/// The tables of another system's servers as foreign tables.
pub struct Sql<D: Dialect> {
    dialect: D,
    encryption: Encryption,
}

/// What makes two connections one: where, as whom, how.
const IDENTITY: [&str; 8] = [
    "host", "port", "dbname", "user", "secret", "tls", "tls_ca", "tls_pin",
];

impl<D: Dialect> Sql<D> {
    /// Of `dialect`, its links encrypted by `encryption`.
    pub fn new(dialect: D, encryption: Encryption) -> Sql<D> {
        Sql {
            dialect,
            encryption,
        }
    }

    fn connect_noting(
        &self,
        cx: &Context,
        o: &Options,
        progress: Arc<Progress>,
    ) -> Result<D::Link> {
        let d = &self.dialect;
        let to = link::target(cx, o, d.name(), self.port(o), &self.encryption, progress)?;
        d.connect(to)
    }

    fn port(&self, o: &Options) -> u16 {
        self.dialect.port(link::encrypted(o))
    }

    fn connect(&self, cx: &Context, o: &Options) -> Result<D::Link> {
        self.connect_noting(cx, o, Arc::default())
    }

    /// The local transaction's remote one with this server and user, begun
    /// the first time; `None` where there is none to hold.
    fn held(&self, cx: &Context, o: &Options) -> Result<Option<Arc<Shared<D::Link>>>> {
        if !self.dialect.transactions() {
            return Ok(None);
        }
        let id: Vec<&str> = IDENTITY.iter().map(|k| o.get(k).unwrap_or("")).collect();
        let key = format!("{}\0{}", self.dialect.name(), id.join("\0"));
        let handle = cx.transaction(&key, &mut || {
            let mut l = self.connect(cx, o)?;
            l.begin(false)?;
            Ok(Box::new(Kept(Arc::new(Shared::new(l)))))
        })?;
        Ok(handle.and_then(|h| h.downcast::<Shared<D::Link>>().ok()))
    }

    /// The columns of `table`, or of every table of `schema`, by table.
    fn described(
        &self,
        cx: &Context,
        o: &Options,
        schema: Option<&str>,
        table: Option<&str>,
    ) -> Result<Vec<RemoteTable>> {
        let mut l = self.connect(cx, o)?;
        l.query(&self.dialect.columns_query(schema, table))?;
        let mut out: Vec<RemoteTable> = Vec::new();
        while let Some(row) = l.row(&[DataType::Text; 4])? {
            let mut row = row.into_iter().map(|v| match v {
                Value::Text(s) => s,
                _ => String::new(),
            });
            let mut next = || row.next().unwrap_or_default();
            let (t, name, ty, nullable) = (next(), next(), next(), next());
            if out.last().is_none_or(|l| l.name != t) {
                let schema = schema.map(|s| ("schema_name".to_string(), s.to_string()));
                out.push(RemoteTable {
                    options: schema
                        .into_iter()
                        .chain([("table_name".to_string(), t.clone())])
                        .collect(),
                    name: t,
                    columns: Vec::new(),
                });
            }
            if let Some(t) = out.last_mut() {
                t.columns.push(SourceColumn {
                    name,
                    ty: self.dialect.data_type(&ty),
                    nullable: nullable != "NO",
                });
            }
        }
        Ok(out)
    }
}

impl<D: Dialect> Connector for Sql<D> {
    fn name(&self) -> &str {
        self.dialect.name()
    }

    fn check(&self, o: &Options) -> Result<()> {
        link::check(o, &self.encryption)
    }

    fn secured(&self, o: &Options) -> Option<&'static str> {
        Some(match link::secured(o) {
            // (How it goes on from there is not known here.)
            "verified" | "pinned" | "local" if self.dialect.beyond() => "bridged",
            how => how,
        })
    }

    fn server_options(&self) -> &[&str] {
        &["host", "port", "tls", "tls_ca", "tls_pin"]
    }

    fn check_server(&self, o: &Options, admin: bool) -> Result<()> {
        link::check_server(o, admin)
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        link::url(o, self.dialect.name(), self.port(o))
            .map(Location::Url)
            .into_iter()
            .collect()
    }

    fn attempt(&self, cx: &Context, o: &Options) -> Result<Option<Attempt>> {
        let progress = Arc::new(Progress::default());
        let started = std::time::Instant::now();
        let mut out = Attempt::default();
        let r = self.connect_noting(cx, o, Arc::clone(&progress));
        out.took = started.elapsed();
        match r {
            Ok(l) => {
                out.release = Some(l.release());
                out.tls = Some(l.encrypted());
            }
            Err(e) => {
                let at = match progress.step() {
                    // (What this server refuses, it refuses before it connects.)
                    Step::Name if matches!(e.code, "42501" | "22023" | "0A000") => "refused",
                    Step::Name => "name",
                    Step::Network => "network",
                    Step::Tls => "tls",
                    Step::Protocol => "protocol",
                    Step::Login => "login",
                };
                out.failed = Some((at, e));
            }
        }
        Ok(Some(out))
    }

    fn bid(&self, _: &Options, cols: &[SourceColumn], c: &Conjunct) -> Support {
        let name = |i: usize| self.dialect.ident(&cols[i].name);
        match dialect::condition(&self.dialect, c, cols, &name) {
            Some(_) => Support::Exact,
            None => match dialect::narrowed(&self.dialect, c, cols, &name) {
                Some(_) => Support::Inexact,
                None => Support::No,
            },
        }
    }

    fn sorts(&self, _: &Options, cols: &[SourceColumn], by: &[Order]) -> bool {
        let name = |i: usize| self.dialect.ident(&cols[i].name);
        by.iter()
            .all(|o| dialect::order(&self.dialect, o, cols, &name).is_some())
    }

    fn aggregates(&self, _: &Options, cols: &[SourceColumn], a: &Aggregation) -> bool {
        dialect::aggregates(&self.dialect, cols, a)
    }

    fn joins(&self, _: &Options, cols: &[SourceColumn], j: &Join) -> bool {
        dialect::joins(&self.dialect, cols, j)
    }

    fn sampling(&self, cx: &Context, o: &Options, size: usize) -> Result<Option<f64>> {
        let (schema, table) = self.dialect.table(o)?;
        let Some(sql) = self.dialect.count_query(schema.as_deref(), &table) else {
            return Ok(None);
        };
        let mut l = self.connect(cx, o)?;
        l.query(&sql)?;
        let rows = match l.row(&[DataType::Float])?.as_deref() {
            Some([Value::Float(n)]) => *n,
            _ => 0.0,
        };
        Ok((rows > 2.0 * size as f64).then(|| size as f64 / rows))
    }

    fn writes(&self) -> bool {
        true
    }

    fn modify(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
    ) -> Result<u64> {
        let (n, _) = self.modify_more(cx, o, cols, change, &More::default())?;
        Ok(n)
    }

    fn modify_more(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
        more: &More,
    ) -> Result<(u64, Vec<Row>)> {
        let d = &self.dialect;
        if more.returning.is_some() {
            return Err(Error::feature(format!(
                "RETURNING is not supported on a foreign table of {}",
                d.title()
            )));
        }
        if !d.writes(!matches!(change, Change::Insert { .. })) {
            return Err(Error::feature(format!(
                "{} is not written so by a foreign table",
                d.title()
            )));
        }
        let run = |l: &mut D::Link| {
            let other = d.prepared(l, o, cols, change)?;
            let change = other.as_ref().unwrap_or(change);
            let statements = dialect::change(d, o, cols, change, &more.computed)?;
            let mut n = 0;
            for (i, s) in statements.iter().enumerate() {
                n += match (l.execute(s), &statements[..]) {
                    (Ok(n), _) => n,
                    // (One alone: nothing was done yet.)
                    (Err(e), [_]) => {
                        let d = d.instead(&e).ok_or(e)?;
                        l.execute(&dialect::change(&d, o, cols, change, &more.computed)?[i])?
                    }
                    (Err(e), _) => return Err(e),
                };
            }
            Ok(match change {
                Change::Insert { rows, .. } => rows.len() as u64,
                _ => n,
            })
        };
        if let Some(held) = self.held(cx, o)? {
            held.writes();
            return Ok((held.with(run)?, Vec::new()));
        }
        if !d.transactions() {
            cx.beyond_recall(d.title())?;
        }
        let mut l = self.connect(cx, o)?;
        l.begin(false)?;
        // (An error drops the connection, and the transaction with it.)
        let n = run(&mut l)?;
        l.commit()?;
        Ok((n, Vec::new()))
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let (schema, table) = self.dialect.table(o)?;
        let found = self.described(cx, o, schema.as_deref(), Some(&table))?;
        match found.into_iter().next() {
            Some(t) => Ok(t.columns),
            None => Err(Error::undefined_table(format!(
                "{} has no table \"{table}\"{}",
                self.dialect.title(),
                match &schema {
                    Some(s) => format!(" in \"{s}\""),
                    None => " in the database connected to".to_string(),
                }
            ))),
        }
    }

    fn tables(&self, cx: &Context, o: &Options, schema: &str) -> Result<Vec<RemoteTable>> {
        let found = self.described(cx, o, Some(schema), None)?;
        if found.is_empty()
            && let Some(q) = self.dialect.schema_query(schema)
        {
            let mut l = self.connect(cx, o)?;
            l.query(&q)?;
            if l.row(&[DataType::Text])?.is_none() {
                return Err(Error::invalid_schema(format!(
                    "schema \"{schema}\" does not exist on the remote server"
                )));
            }
        }
        Ok(found)
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let q = dialect::select(&self.dialect, o, cols, req)?;
        let (from, own) = match self.held(cx, o)? {
            Some(held) => (held, false),
            None => {
                let mut l = self.connect(cx, o)?;
                l.begin(true)?;
                (Arc::new(Shared::new(l)), true)
            }
        };
        let rows = match from.read(&q.sql, &q.types, own) {
            Ok(r) => r,
            Err(e) => {
                let d = self.dialect.instead(&e).ok_or(e)?;
                from.read(&dialect::select(&d, o, cols, req)?.sql, &q.types, own)?
            }
        };
        let (into, width): (Arc<[usize]>, usize) = (q.into.into(), q.width);
        Ok(Box::new(
            rows.map(move |r| r.map(|r| dialect::placed(&into, width, r))),
        ))
    }
}
