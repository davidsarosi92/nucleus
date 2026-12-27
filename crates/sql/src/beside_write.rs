// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A statement that writes a table of another database of this server
//! (PLAN.md §M30 A14): `INSERT INTO shop.public.t …`, `UPDATE`, `DELETE`,
//! `MERGE`, `COPY … FROM`.
//!
//! Its tables are this database's, but the one it writes and those it
//! names with theirs.  So it is run in two halves: what it reads is read
//! here first — an `INSERT`'s rows, the items of a `FROM`, the queries
//! within its expressions — and handed over as rows; then the statement,
//! nothing but its table left in it, runs there as one said there, by the
//! role's privileges there: its defaults, constraints, triggers, policies.
//! A query within an expression that refers to the row being written is
//! asked there again and again, over its tables' rows from here.
//!
//! What is written there waits for the transaction ([`beside::There::write`])
//! and commits in that database alone: a transaction writes in one
//! ([`beside::one_store`]), unless [`SETTING`] says several: then in all
//! it wrote in, or in none ([`crate::together`]).
//!
//! [`beside::There::write`]: crate::beside::There::write
//! [`beside::one_store`]: crate::beside::one_store

use nucleus_kv::KvTxn;

use crate::ast::{self, Expr, MergeAction, Query, SelectItem, SetExpr, Statement, TableRef};
use crate::beside::There;
use crate::binder::{Binder, Bound, GivenCte};
use crate::dml::Written;
use crate::error::{Error, Result};
use crate::expr::Ctx;
use crate::ext::Registry;
use crate::types::{DataType, Value};

/// The setting: how far a transaction may write (`none`, `one`, `several`).
pub const SETTING: &str = "write_databases";

/// The setting's value checked, as it is kept.
pub(crate) fn check(v: &str) -> Result<String> {
    match v.to_ascii_lowercase().as_str() {
        v @ ("none" | "one" | "several") => Ok(v.to_string()),
        _ => Err(Error::invalid_parameter("none, one or several")),
    }
}

/// Whether the server's setting, and this database's where it has one,
/// let a statement write elsewhere.
fn allowed(txn: &dyn KvTxn) -> Result<()> {
    let none = |v: Option<String>| v.as_deref() == Some("none");
    let server = crate::databases::at_home(txn, |t| crate::dbsettings::set_to(t, SETTING))?;
    let whose = if none(server) {
        "the server's"
    } else if none(crate::dbsettings::set_to(txn, SETTING)?) {
        "this database's"
    } else {
        return Ok(());
    };
    Err(Error::insufficient_privilege(format!(
        "a statement may not write to another database: {whose} setting {SETTING} is none"
    ))
    .with_hint(format!(
        "Connect to the other database and write there, or: ALTER DATABASE … SET {SETTING} = 'one'."
    )))
}

/// Whether the server's setting, and this database's where it has one,
/// let a transaction write in several databases.  (`one` by default.)
pub(crate) fn several_allowed(txn: &dyn KvTxn) -> Result<bool> {
    let several = |v: &Option<String>| v.as_deref() == Some("several");
    let server = crate::databases::at_home(txn, |t| crate::dbsettings::set_to(t, SETTING))?;
    if !several(&server) {
        return Ok(false);
    }
    let own = crate::dbsettings::set_to(txn, SETTING)?;
    Ok(own.is_none() || several(&own))
}

/// The other database a statement written with one writes; `None`: this
/// one, by its name.
fn open(txn: &dyn KvTxn, database: &str) -> Result<Option<There>> {
    let Some(there) = There::find_to_write(txn, database)? else {
        return Ok(None);
    };
    crate::foreign_write::from_a_session(|| format!("database \"{database}\""))?;
    allowed(txn)?;
    Ok(Some(there))
}

fn told<T>(database: &str, r: Result<T>) -> Result<T> {
    r.map_err(|mut e| {
        e.message = format!("{} (in database \"{database}\")", e.message);
        e
    })
}

/// Runs `stmt`, whose table is of database `database`.
pub(crate) fn modify(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    database: &str,
    stmt: &Statement,
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let Some(there) = open(&*txn, database)? else {
        return crate::session::modify(txn, reg, stmt, params, given);
    };
    crate::beside::may_write(&*txn, &there)?;
    let mut here = Here {
        txn: &*txn,
        reg,
        given,
        params: Some(params),
        types: Vec::new(),
        rows: Vec::new(),
        names: Vec::new(),
    };
    let types = here.source_types(&there, stmt)?;
    let stmt = here.taken(stmt, types)?;
    let rows = here.rows;
    let out = there.write(reg, |txn| {
        refuse_foreign(txn, &stmt)?;
        let mut w = crate::session::modify(txn, reg, &stmt, params, &rows)?;
        if let Some((cols, rows)) = &mut w.returning {
            for (i, (_, ty)) in cols.iter_mut().enumerate() {
                // Its own types are not this database's: their text.
                if ty.is_some_and(DataType::in_catalog) {
                    *ty = Some(DataType::Text);
                    for r in rows.iter_mut() {
                        r[i] = std::mem::replace(&mut r[i], Value::Null).cast(DataType::Text)?;
                    }
                }
            }
        }
        Ok(w)
    });
    told(database, out)
}

/// `COPY database.schema.t FROM STDIN`: how many rows.
pub(crate) fn copy(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    database: &str,
    stmt: &Statement,
    sink: &mut dyn crate::session::Sink,
) -> Result<u64> {
    let Statement::Copy {
        table,
        columns,
        options,
    } = stmt
    else {
        return Err(Error::internal("not a COPY FROM"));
    };
    let Some(there) = open(&*txn, database)? else {
        return crate::copy::copy_from(txn, reg, table, columns, options, sink);
    };
    crate::beside::may_write(&*txn, &there)?;
    let out = there.write(reg, |txn| {
        refuse_foreign(txn, stmt)?;
        crate::copy::copy_from(txn, reg, table, columns, options, sink)
    });
    told(database, out)
}

/// A statement's parameters (noted in `binder`) and its rows' columns,
/// nothing run.
pub(crate) fn describe(
    binder: &mut Binder,
    database: &str,
    stmt: &Statement,
    given: &[GivenCte],
) -> Result<Option<Vec<crate::session::OutColumn>>> {
    let (txn, reg) = (binder.txn(), binder.registry());
    let Some(there) = open(txn, database)? else {
        return crate::session::columns_bound(binder, stmt);
    };
    let mut here = Here {
        txn,
        reg,
        given,
        params: None,
        types: std::mem::take(&mut binder.params),
        rows: Vec::new(),
        names: Vec::new(),
    };
    let types = here.source_types(&there, stmt)?;
    let stmt = here.taken(stmt, types)?;
    let (rows, params) = (here.rows, here.types);
    let out = there.read(|txn| {
        refuse_foreign(txn, &stmt)?;
        let mut then = Binder::new(txn, reg).checked();
        then.params = params;
        then.give_ctes(&rows)?;
        let mut cols = crate::session::columns_bound(&mut then, &stmt)?;
        for c in cols.iter_mut().flatten() {
            if c.ty.in_catalog() {
                c.ty = DataType::Text;
            }
        }
        for t in then.params.iter_mut().flatten() {
            if t.in_catalog() {
                *t = DataType::Text;
            }
        }
        Ok((cols, then.params))
    });
    let (cols, params) = told(database, out)?;
    binder.params = params;
    Ok(cols)
}

/// A foreign table there: another system, reached through two hops.
fn refuse_foreign(txn: &dyn KvTxn, stmt: &Statement) -> Result<()> {
    if crate::foreign_write::target(txn, stmt)?.is_some() {
        return Err(
            Error::feature("a foreign table of another database written")
                .with_hint("Connect to that database and write it there."),
        );
    }
    Ok(())
}

/// What a statement reads, taken from this database.
struct Here<'a> {
    txn: &'a dyn KvTxn,
    reg: &'a Registry,
    /// The statement's `WITH`.
    given: &'a [GivenCte],
    /// `None`: bound alone, for a description.
    params: Option<&'a [Value]>,
    /// The parameters' types met.
    types: Vec<Option<DataType>>,
    /// What was read, to be given there.
    rows: Vec<GivenCte>,
    /// The `WITH` names around what is looked at: not this database's.
    names: Vec<String>,
}

impl Here<'_> {
    /// The types of the columns an `INSERT` fills, for its source's
    /// constants; one of that database's own is written as text.
    fn source_types(&self, there: &There, stmt: &Statement) -> Result<Vec<DataType>> {
        let Statement::Insert { table, columns, .. } = stmt else {
            return Ok(Vec::new());
        };
        there.read(|txn| {
            // (A view, or none: its text is as good; said there, if wrong.)
            let Ok(t) = crate::catalog::table(txn, table) else {
                return Ok(Vec::new());
            };
            let all = 0..t.columns.len();
            let at: Vec<Option<usize>> = match columns {
                None => all.map(Some).collect(),
                Some(names) => names.iter().map(|n| t.column(n)).collect(),
            };
            Ok(at
                .into_iter()
                .map(|c| match c.map(|c| t.columns[c].ty) {
                    Some(ty) if !ty.in_catalog() => ty,
                    _ => DataType::Text,
                })
                .collect())
        })
    }

    /// `q`'s rows, read here and given under a name: a query of them.
    fn read(&mut self, q: &Query, types: Vec<DataType>) -> Result<String> {
        let mut binder = Binder::new(self.txn, self.reg).checked();
        binder.params = std::mem::take(&mut self.types);
        let bound = (binder.give_ctes(self.given)).and_then(|()| binder.insert_source(q, types));
        self.types = std::mem::take(&mut binder.params);
        let mut bound = bound?;
        crate::binder::as_text(&mut bound);
        let Bound { plan, scope } = bound;
        let mut rows = Vec::new();
        if let Some(params) = self.params {
            let plan = crate::optimizer::optimize(plan, self.txn);
            let mut ctx = Ctx::new(self.txn, self.reg, params);
            ctx.needed = crate::prune::needed(&plan);
            for r in crate::exec::build(&plan, &ctx, None)? {
                rows.push(r?);
                crate::budget::charge_rows(rows.len())?;
            }
        }
        // (No name of anyone's: a control character is in none.)
        let name = format!("{}{}", crate::schemas::SEPARATOR, self.rows.len());
        let visible = scope.cols.iter().filter(|c| !c.hidden);
        self.rows.push(GivenCte::Rows {
            name: name.clone(),
            aliases: Vec::new(),
            columns: visible.map(|c| (c.name.clone(), c.ty)).collect(),
            rows,
        });
        Ok(name)
    }

    /// The statement with what it reads read.
    fn taken(&mut self, stmt: &Statement, types: Vec<DataType>) -> Result<Statement> {
        let mut stmt = stmt.clone();
        match &mut stmt {
            Statement::Insert {
                source,
                on_conflict,
                returning,
                ..
            } => {
                self.source(source, types)?;
                if let Some(c) = on_conflict
                    && let ast::ConflictAction::Update {
                        assignments,
                        filter,
                    } = &mut c.action
                {
                    self.sets(assignments)?;
                    self.exprs(filter)?;
                }
                self.items(returning)?;
            }
            Statement::Update {
                assignments,
                from,
                filter,
                returning,
                ..
            } => {
                self.from(from)?;
                self.sets(assignments)?;
                self.exprs(filter)?;
                self.items(returning)?;
            }
            Statement::Delete {
                using,
                filter,
                returning,
                ..
            } => {
                self.from(using)?;
                self.exprs(filter)?;
                self.items(returning)?;
            }
            Statement::Merge {
                source,
                on,
                clauses,
                returning,
                ..
            } => {
                self.item(source)?;
                self.expr(on)?;
                for c in clauses {
                    self.exprs(&mut c.condition)?;
                    match &mut c.action {
                        MergeAction::Update(sets) => self.sets(sets)?,
                        MergeAction::Insert { values, .. } => {
                            self.exprs(values.iter_mut().flatten())?;
                        }
                        MergeAction::Nothing | MergeAction::Delete => {}
                    }
                }
                self.items(returning)?;
            }
            _ => return Err(Error::internal("not an INSERT, UPDATE, DELETE or MERGE")),
        }
        Ok(stmt)
    }

    /// An `INSERT`'s rows.
    fn source(&mut self, q: &mut Query, types: Vec<DataType>) -> Result<()> {
        let plain =
            q.with.is_none() && q.order_by.is_empty() && q.limit.is_none() && q.offset.is_none();
        let SetExpr::Values(rows) = &mut q.body else {
            let name = self.read(q, Vec::new())?;
            *q = all_of(name);
            return Ok(());
        };
        if !plain {
            let name = self.read(q, Vec::new())?;
            *q = all_of(name);
            return Ok(());
        }
        if self.params.is_none() {
            // (A description: a parameter takes its column's type there.)
            return self.exprs(rows.iter_mut().flatten());
        }
        // A `DEFAULT` is the table's: it stays, the values beside it read
        // here.
        let defaults = |r: &Vec<Expr>| r.iter().any(|e| matches!(e, Expr::Default));
        let wide = |r: &Vec<Expr>| !types.is_empty() && r.len() > types.len();
        if rows.iter().any(|r| r.is_empty() || defaults(r) || wide(r)) {
            for r in rows.iter_mut() {
                for (i, e) in r.iter_mut().enumerate() {
                    if matches!(e, Expr::Default | Expr::Literal(_)) {
                        continue;
                    }
                    let one = Query {
                        body: SetExpr::Values(vec![vec![e.clone()]]),
                        ..all_of(String::new())
                    };
                    let types = types.get(i).map(|t| vec![*t]).unwrap_or_default();
                    self.read(&one, types)?;
                    let Some(GivenCte::Rows { rows, .. }) = self.rows.pop() else {
                        return Err(Error::internal("a value read"));
                    };
                    let v = rows.into_iter().next().and_then(|r| r.into_iter().next());
                    *e = Expr::Literal(v.unwrap_or(Value::Null));
                }
            }
            return Ok(());
        }
        let name = self.read(q, types)?;
        *q = all_of(name);
        Ok(())
    }

    fn sets(&mut self, sets: &mut [(String, Expr)]) -> Result<()> {
        self.exprs(sets.iter_mut().map(|(_, e)| e))
    }

    fn items(&mut self, items: &mut [SelectItem]) -> Result<()> {
        self.exprs(items.iter_mut().filter_map(|i| match i {
            SelectItem::Fields(e) | SelectItem::Expr { expr: e, .. } => Some(e),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
        }))
    }

    fn exprs<'e>(&mut self, all: impl IntoIterator<Item = &'e mut Expr>) -> Result<()> {
        all.into_iter().try_for_each(|e| self.expr(e))
    }

    /// The queries within `e`.
    fn expr(&mut self, e: &mut Expr) -> Result<()> {
        match e {
            Expr::Literal(_)
            | Expr::Column { .. }
            | Expr::Param(_)
            | Expr::Variable { .. }
            | Expr::Default => Ok(()),
            Expr::Row(all) | Expr::Array(all) => self.exprs(all),
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::Field { expr, .. } => self.expr(expr),
            Expr::Binary { left, right, .. }
            | Expr::Operator { left, right, .. }
            | Expr::AnyAll { left, right, .. } => {
                self.expr(left)?;
                self.expr(right)
            }
            Expr::Between {
                expr, low, high, ..
            } => self.exprs([&mut **expr, &mut **low, &mut **high]),
            Expr::InList { expr, list, .. } => {
                self.expr(expr)?;
                self.exprs(list)
            }
            Expr::InSubquery { expr, query, .. } => {
                self.expr(expr)?;
                self.query(query)
            }
            Expr::Exists { query, .. } | Expr::Subquery(query) | Expr::ArraySubquery(query) => {
                self.query(query)
            }
            Expr::Like { expr, pattern, .. } => {
                self.expr(expr)?;
                self.expr(pattern)
            }
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => {
                self.exprs(operand.as_deref_mut())?;
                self.exprs(whens.iter_mut().flat_map(|(a, b)| [a, b]))?;
                self.exprs(otherwise.as_deref_mut())
            }
            Expr::Subscript { expr, index } => {
                self.expr(expr)?;
                self.expr(index)
            }
            Expr::Slice { expr, lower, upper } => {
                self.expr(expr)?;
                self.exprs(lower.as_deref_mut())?;
                self.exprs(upper.as_deref_mut())
            }
            Expr::WithElement { expr, index, value } => {
                self.exprs([&mut **expr, &mut **index, &mut **value])
            }
            Expr::WithField { expr, value, .. } => {
                self.expr(expr)?;
                self.expr(value)
            }
            Expr::Window { func, over, .. } => {
                self.expr(func)?;
                match over {
                    ast::Over::Named(_) => Ok(()),
                    ast::Over::Spec(w) => self.window(w),
                }
            }
            Expr::Function {
                args,
                order_by,
                filter,
                ..
            } => {
                self.exprs(args)?;
                self.exprs(order_by.iter_mut().map(|o| &mut o.expr))?;
                self.exprs(filter.as_deref_mut())
            }
        }
    }

    fn window(&mut self, w: &mut ast::WindowSpec) -> Result<()> {
        self.exprs(&mut w.partition)?;
        self.exprs(w.order.iter_mut().map(|o| &mut o.expr))?;
        for b in w.frame.iter_mut().flat_map(|f| [&mut f.start, &mut f.end]) {
            if let ast::FrameBound::Preceding(e) | ast::FrameBound::Following(e) = b {
                self.expr(e)?;
            }
        }
        Ok(())
    }

    /// Whether `e` may be of a name of the row written, or of a query
    /// around this one: then it is not to be read by itself.
    fn from_outside(e: &Error) -> bool {
        matches!(e.code, "42703" | "42P01")
    }

    /// A query within an expression: read here whole, or, where it asks
    /// for what is around it, its tables.
    fn query(&mut self, q: &mut Query) -> Result<()> {
        if self.names.is_empty() {
            match self.read(q, Vec::new()) {
                Ok(name) => {
                    *q = all_of(name);
                    return Ok(());
                }
                Err(e) if Self::from_outside(&e) => {}
                Err(e) => return Err(e),
            }
        }
        if !q.locking.is_empty() {
            return Err(Error::feature(
                "a locking clause in a query that reads the row of another database",
            ));
        }
        let outer = self.names.len();
        let r = self.within(q);
        self.names.truncate(outer);
        r
    }

    fn within(&mut self, q: &mut Query) -> Result<()> {
        if let Some(w) = &mut q.with {
            if w.recursive {
                self.names.extend(w.ctes.iter().map(|c| c.name.clone()));
            }
            for c in &mut w.ctes {
                self.query(&mut c.query)?;
                self.names.push(c.name.clone());
            }
        }
        self.body(&mut q.body)?;
        self.exprs(q.order_by.iter_mut().map(|o| &mut o.expr))?;
        self.exprs(&mut q.limit)?;
        self.exprs(&mut q.offset)
    }

    fn body(&mut self, b: &mut SetExpr) -> Result<()> {
        match b {
            SetExpr::Values(rows) => self.exprs(rows.iter_mut().flatten()),
            SetExpr::SetOp { left, right, .. } => {
                self.body(left)?;
                self.body(right)
            }
            SetExpr::Select(s) => {
                self.from(&mut s.from)?;
                self.exprs(&mut s.distinct_on)?;
                self.items(&mut s.items)?;
                self.exprs(&mut s.filter)?;
                self.exprs(&mut s.group_by)?;
                self.exprs(&mut s.having)?;
                s.windows.iter_mut().try_for_each(|(_, w)| self.window(w))
            }
        }
    }

    fn from(&mut self, all: &mut [TableRef]) -> Result<()> {
        all.iter_mut().try_for_each(|t| self.item(t))
    }

    /// An item of a `FROM`: its rows read here.
    fn item(&mut self, t: &mut TableRef) -> Result<()> {
        if let TableRef::Join {
            left, right, on, ..
        } = t
        {
            self.item(left)?;
            self.item(right)?;
            return self.exprs(on);
        }
        // A query around it calls this its own (`WITH`): its rows are
        // there already.
        if let TableRef::Table {
            schema: None, name, ..
        } = t
            && self.names.contains(name)
        {
            return Ok(());
        }
        let alias = match &*t {
            TableRef::Table { name, alias, .. } | TableRef::Function { name, alias, .. } => {
                Some(alias.as_ref().unwrap_or(name).clone())
            }
            TableRef::Beside { table, .. } => match &**table {
                TableRef::Table { name, alias, .. } => Some(alias.as_ref().unwrap_or(name).clone()),
                _ => None,
            },
            TableRef::Subquery { alias, .. } => Some(alias.clone()),
            _ => None,
        };
        // (Only a table is surely none of a `WITH` around: it was looked
        // for above.)
        let table = matches!(t, TableRef::Table { .. } | TableRef::Beside { .. });
        if let Some(alias) = alias
            && (table || self.names.is_empty())
        {
            let mut q = all_of(String::new());
            if let SetExpr::Select(s) = &mut q.body {
                s.from = vec![t.clone()];
            }
            match self.read(&q, Vec::new()) {
                Ok(name) => {
                    *t = TableRef::Table {
                        schema: None,
                        name,
                        alias: Some(alias),
                        columns: Vec::new(),
                        sample: None,
                        as_of: None,
                    };
                    return Ok(());
                }
                Err(e) if !table && Self::from_outside(&e) => {}
                Err(e) => return Err(e),
            }
        }
        match t {
            TableRef::Lateral(inner) => match &mut **inner {
                TableRef::Subquery { query, .. } => self.query(query),
                TableRef::Function { args, named, .. } => {
                    self.exprs(args)?;
                    self.exprs(named.iter_mut().map(|(_, e)| e))
                }
                _ => Err(unread()),
            },
            TableRef::Subquery { query, .. } => self.query(query),
            TableRef::Function { args, named, .. } => {
                self.exprs(args)?;
                self.exprs(named.iter_mut().map(|(_, e)| e))
            }
            _ => Err(unread()),
        }
    }
}

fn unread() -> Error {
    Error::feature("this item of FROM in a statement that writes to another database")
        .with_hint("Name it in a WITH query before the statement.")
}

/// `SELECT * FROM name` (with an empty name, no `FROM`).
fn all_of(name: String) -> Query {
    let from = match name.is_empty() {
        true => Vec::new(),
        false => vec![TableRef::Table {
            schema: None,
            name,
            alias: None,
            columns: Vec::new(),
            sample: None,
            as_of: None,
        }],
    };
    Query {
        with: None,
        body: SetExpr::Select(Box::new(ast::Select {
            distinct: false,
            distinct_on: Vec::new(),
            items: vec![SelectItem::Wildcard],
            from,
            filter: None,
            group_by: Vec::new(),
            grouping_sets: None,
            having: None,
            windows: Vec::new(),
        })),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        locking: Vec::new(),
    }
}
