// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What is said to another system, in its SQL — and only what it decides,
//! orders and computes as nucleus does.  What a system cannot be asked so
//! stays here: its rows are read, and tested here.

use std::sync::Arc;

use nucleus_sql::ext::foreign::{
    AggFunc, Aggregation, Arith, Change, Computed, Conjunct, Join, JoinKind, Op, Options, Order,
    OrderKey, Request, SourceColumn,
};
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};

use crate::link::{Link, Target};

/// Another system: its name, its connections and its SQL.
pub trait Dialect: Send + Sync + 'static {
    /// Its connections.
    type Link: Link + 'static;

    /// The connector's name (`FOREIGN DATA WRAPPER name`), and its URLs'
    /// scheme.
    fn name(&self) -> &'static str;

    /// The system's name, for people.
    fn title(&self) -> &'static str;

    /// Its port, of a link encrypted from its first byte or not (the same
    /// where one port takes both).
    fn port(&self, encrypted: bool) -> u16;

    /// The dialect to say a statement in again that failed with `e`
    /// before it did anything; `None`: there is none.
    fn instead(&self, e: &Error) -> Option<Self>
    where
        Self: Sized,
    {
        let _ = e;
        None
    }

    /// Connects and logs in.
    fn connect(&self, to: Target) -> Result<Self::Link>;

    /// Whether its transactions are: a read's rows of one snapshot, a
    /// write undone with the transaction.
    fn transactions(&self) -> bool {
        true
    }

    /// The table of the options, its name's parts the schema and the
    /// table; the schema `None`: the one the connection is in.
    fn table(&self, o: &Options) -> Result<(Option<String>, String)> {
        if let Some(t) = o.get("table_name") {
            return Ok((o.get("schema_name").map(str::to_string), t.to_string()));
        }
        let t = o.get("table").ok_or_else(|| {
            Error::invalid_parameter(format!(
                "a {} foreign table needs OPTIONS (table_name '…' [, schema_name '…'])",
                self.title()
            ))
        })?;
        Ok(match t.split_once('.') {
            Some((s, n)) => (Some(s.to_string()), n.to_string()),
            None => (None, t.to_string()),
        })
    }

    /// `name` quoted.
    fn ident(&self, name: &str) -> String;

    /// Whether values of `t` are compared there as here (`=`, `<`, `IN`,
    /// `MIN`), given [`exact`](Self::exact) and [`literal`](Self::literal).
    fn shares(&self, t: DataType) -> bool;

    /// A constant to compare with a column of type `t`; `None`: one it
    /// has no such value of.
    fn literal(&self, v: &Value, t: DataType) -> Option<String>;

    /// The expression of column `column` whose equality and order are
    /// nucleus's of `t` (a text's bytes, where a collation decides there).
    fn exact(&self, column: &str, t: DataType) -> String {
        let _ = t;
        column.to_string()
    }

    /// The column read as a value of `t`.
    fn read(&self, column: &str, t: DataType) -> String {
        let _ = t;
        column.to_string()
    }

    /// `column = literals` (one of them), of a type it
    /// [`shares`](Self::shares).
    fn equals(&self, column: &str, literals: &[String], t: DataType) -> String {
        one_of(&self.exact(column, t), literals)
    }

    /// A condition true of every row whose column is one of `values`, for a
    /// type it does not [`shares`](Self::shares): rows are skipped by it
    /// there, and tested here.
    fn narrowed(&self, column: &str, values: &[Value], t: DataType) -> Option<String> {
        let _ = (column, values, t);
        None
    }

    /// Whether what is reached passes data on, over links not seen here (a
    /// bridge).
    fn beyond(&self) -> bool {
        false
    }

    /// `column op literal`, but for `=`.
    fn compare(&self, column: &str, op: Op, literal: &str, t: DataType) -> String {
        format!("{} {} {literal}", self.exact(column, t), op.sql())
    }

    /// `column LIKE pattern`, by characters, no case ignored; `None`: not
    /// as here.
    fn like(&self, column: &str, pattern: &str) -> Option<String> {
        let _ = (column, pattern);
        None
    }

    /// Whether it sorts values of `t` as here, whatever their length.
    fn sorts(&self, t: DataType) -> bool {
        self.shares(t)
    }

    /// An `ORDER BY` key.
    fn order(&self, by: &str, desc: bool, nulls_first: bool) -> String {
        format!(
            "{by} {} NULLS {}",
            if desc { "DESC" } else { "ASC" },
            if nulls_first { "FIRST" } else { "LAST" }
        )
    }

    /// `sql`, a whole query (`ordered`: with an `ORDER BY`), its first `n`
    /// rows.
    fn limited(&self, sql: &str, n: u64, ordered: bool) -> String {
        let _ = ordered;
        format!("{sql} LIMIT {n}")
    }

    /// The condition that keeps each row with the chance `p`; `None`: it
    /// has none.
    fn chance(&self, p: f64) -> Option<String> {
        let _ = p;
        None
    }

    /// The query for the number of rows it believes a table has (one row
    /// of one number).
    fn count_query(&self, schema: Option<&str>, table: &str) -> Option<String> {
        let _ = (schema, table);
        None
    }

    /// The types of an aggregate's answer, or `None`: not computed there
    /// as here.  `Sum` of whole numbers and `numeric` must be exact.
    fn aggregate(&self, f: AggFunc, t: Option<DataType>) -> Option<DataType> {
        use DataType as T;
        match (f, t) {
            (AggFunc::Count, _) => Some(T::BigInt),
            (AggFunc::Sum, Some(T::SmallInt | T::Integer | T::BigInt)) => Some(T::BigInt),
            (AggFunc::Sum, Some(T::Numeric)) => Some(T::Numeric),
            (AggFunc::Min | AggFunc::Max, Some(t))
                if self.shares(t) && !matches!(t, T::Bool | T::Real | T::Float) =>
            {
                Some(t)
            }
            _ => None,
        }
    }

    /// The number of rows.
    fn count_all(&self) -> &'static str {
        "count(*)"
    }

    /// The call of an aggregate whose answer's type
    /// [`aggregate`](Self::aggregate) says, of `expr` of type `t`: NULL of
    /// no rows, `Count`'s 0.
    fn aggregated(&self, f: AggFunc, expr: &str, t: DataType) -> String {
        let _ = t;
        format!("{}({expr})", f.sql())
    }

    /// A group's value, or an aggregate's, of type `t`, as it is read.
    fn answered(&self, expr: String, t: DataType) -> String {
        let _ = t;
        expr
    }

    /// The most rows, and bytes, of one `INSERT`.
    fn insert_most(&self) -> (usize, usize) {
        (500, 1 << 20)
    }

    /// `change` as the table there takes it, or a refusal of what it would
    /// not take as it is; `None`: as it stands.
    fn prepared(
        &self,
        link: &mut Self::Link,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
    ) -> Result<Option<Change>> {
        let _ = (link, o, cols, change);
        Ok(None)
    }

    /// A value to write to a column of type `t`; an error for one it has
    /// no such value of.
    fn written(&self, v: &Value, t: DataType) -> Result<String>;

    /// An `INSERT` of a row of defaults.
    fn insert_defaults(&self, table: &str) -> String {
        format!("INSERT INTO {table} DEFAULT VALUES")
    }

    /// Whether it changes rows (`INSERT`; `UPDATE` and `DELETE` where
    /// `rows`).
    fn writes(&self, rows: bool) -> bool {
        let _ = rows;
        true
    }

    /// Whether a column of type `t` plus, minus or times (`op`) a value of
    /// it is there what it is here, or an error.  Default: whole numbers
    /// and `numeric`.
    fn computes(&self, t: DataType, op: Arith) -> bool {
        let _ = op;
        t.is_integer() || t == DataType::Numeric
    }

    /// Whether an `UPDATE` sets its columns one after the other, each from
    /// the row as those before it left it (MySQL's), not from the row as
    /// it was.
    fn sets_in_turn(&self) -> bool {
        false
    }

    /// A query with a row where the schema is there; `None`: it cannot be
    /// asked.
    fn schema_query(&self, schema: &str) -> Option<String> {
        let _ = schema;
        None
    }

    /// The query for the columns of a table (`table`) or of every table
    /// and view of a schema: rows of the table's name, the column's name,
    /// its type and `YES` or `NO`, whether it may be NULL; by table, in
    /// order.
    fn columns_query(&self, schema: Option<&str>, table: Option<&str>) -> String;

    /// The nucleus type of a column whose type is `named` there.
    fn data_type(&self, named: &str) -> DataType;
}

/// `expr = literal`, or one of several.
pub fn one_of(expr: &str, literals: &[String]) -> String {
    match literals {
        [one] => format!("{expr} = {one}"),
        many => format!("{expr} IN ({})", many.join(", ")),
    }
}

/// `s` in single quotes, each within doubled.
pub fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The table of `o`, quoted.
pub fn table<D: Dialect>(d: &D, o: &Options) -> Result<String> {
    let (s, t) = d.table(o)?;
    Ok(match s {
        Some(s) => format!("{}.{}", d.ident(&s), d.ident(&t)),
        None => d.ident(&t),
    })
}

/// A condition, column `i` written `name(i)`; `None`: not decided there
/// as here.
pub fn condition<D: Dialect>(
    d: &D,
    c: &Conjunct,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Option<String> {
    let t = cols.get(c.column())?.ty;
    let col = name(c.column());
    let literal = |v: &Value| match v {
        Value::Null => None,
        v => d.literal(v, t),
    };
    if let Conjunct::IsNull { negated, .. } = c {
        return Some(format!(
            "{col} IS {}NULL",
            if *negated { "NOT " } else { "" }
        ));
    }
    if !d.shares(t) {
        return None;
    }
    Some(match c {
        Conjunct::IsNull { .. } | Conjunct::Bloom { .. } => return None,
        Conjunct::Compare {
            op: Op::Eq, value, ..
        } => d.equals(&col, &[literal(value)?], t),
        Conjunct::Compare { op, value, .. } => d.compare(&col, *op, &literal(value)?, t),
        Conjunct::In { values, .. } if values.is_empty() => return None,
        Conjunct::In { values, .. } => {
            let all = values.iter().map(literal).collect::<Option<Vec<_>>>()?;
            d.equals(&col, &all, t)
        }
        Conjunct::Like {
            pattern,
            case_insensitive: false,
            ..
        } if t == DataType::Text => d.like(&col, pattern)?,
        Conjunct::Like { .. } => return None,
    })
}

/// A condition that skips rows `c` is false of, which it does not decide.
pub fn narrowed<D: Dialect>(
    d: &D,
    c: &Conjunct,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Option<String> {
    let t = cols.get(c.column())?.ty;
    let values = match c {
        Conjunct::Compare {
            op: Op::Eq, value, ..
        } => std::slice::from_ref(value),
        Conjunct::In { values, .. } if !values.is_empty() => &values[..],
        _ => return None,
    };
    d.narrowed(&name(c.column()), values, t)
}

/// An `ORDER BY` key; `None`: not ordered there as here.
pub fn order<D: Dialect>(
    d: &D,
    o: &Order,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Option<String> {
    let OrderKey::Column(c) = o.key else {
        return None;
    };
    let t = cols.get(c)?.ty;
    (d.shares(t) && d.sorts(t)).then(|| d.order(&d.exact(&name(c), t), o.desc, o.nulls_first))
}

/// Whether two values of `t` equal here are equal there and the other way
/// round, as groups and join keys: not floating point.
pub fn same_equality<D: Dialect>(d: &D, t: DataType) -> bool {
    d.shares(t) && !matches!(t, DataType::Real | DataType::Float)
}

fn unwritten(what: &impl std::fmt::Debug) -> Error {
    Error::internal(format!("sent, though it cannot be written: {what:?}"))
}

fn wheres<D: Dialect>(
    d: &D,
    cs: &[Conjunct],
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Result<Vec<String>> {
    cs.iter()
        .map(|c| {
            condition(d, c, cols, name)
                .or_else(|| narrowed(d, c, cols, name))
                .ok_or_else(|| unwritten(c))
        })
        .collect()
}

/// A read's query, the types of its columns, and which of the table's
/// each is (the answer's own, where it is of groups).
pub struct Query {
    /// Its SQL.
    pub sql: String,
    /// The types read.
    pub types: Vec<DataType>,
    /// The column of the answer each goes to.
    pub into: Vec<usize>,
    /// How many the answer has.
    pub width: usize,
}

/// The query of `req` on the table of `o`.
pub fn select<D: Dialect>(
    d: &D,
    o: &Options,
    cols: &[SourceColumn],
    req: &Request,
) -> Result<Query> {
    let left = req.join.as_ref().map(|j| j.left_width);
    let name = |i: usize| -> String {
        let n = d.ident(&cols[i].name);
        match left {
            Some(w) => format!("{}.{n}", if i < w { "nc_l" } else { "nc_r" }),
            None => n,
        }
    };
    let mut from = table(d, o)?;
    if let Some(j) = &req.join {
        from = joined(d, &from, j, cols, &name)?;
    }
    let mut groups = String::new();
    let q = match &req.aggregate {
        Some(a) => {
            let (items, types, by) = grouped(d, a, cols, &name)?;
            groups = by;
            Query {
                into: (0..types.len()).collect(),
                width: types.len(),
                types,
                sql: items,
            }
        }
        None => {
            let read: Vec<usize> = (0..cols.len()).filter(|&i| req.reads(i)).collect();
            let items: Vec<String> = read.iter().map(|&i| d.read(&name(i), cols[i].ty)).collect();
            match items.is_empty() {
                // The rows alone, counted here.
                true => Query {
                    sql: "1".into(),
                    types: vec![DataType::Integer],
                    into: Vec::new(),
                    width: cols.len(),
                },
                false => Query {
                    sql: items.join(", "),
                    types: read.iter().map(|&i| cols[i].ty).collect(),
                    into: read,
                    width: cols.len(),
                },
            }
        }
    };
    let mut sql = format!("SELECT {} FROM {from}", q.sql);
    let mut conds = wheres(d, &req.conjuncts, cols, &name)?;
    if let Some(p) = req.sample {
        conds.push(d.chance(p).ok_or_else(|| unwritten(&p))?);
    }
    if !conds.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));
    }
    sql.push_str(&groups);
    if !req.order.is_empty() {
        // (A column again orders nothing more, and SQL Server refuses it.)
        let again = |i: usize, o: &Order| req.order[..i].iter().any(|p| p.key == o.key);
        let keys = (req.order.iter().enumerate())
            .filter(|(i, o)| !again(*i, o))
            .map(|(_, o)| o)
            .map(|o| order(d, o, cols, &name).ok_or_else(|| unwritten(o)))
            .collect::<Result<Vec<_>>>()?;
        sql.push_str(" ORDER BY ");
        sql.push_str(&keys.join(", "));
    }
    if let Some(n) = req.limit {
        sql = d.limited(&sql, n, !req.order.is_empty());
    }
    Ok(Query { sql, ..q })
}

fn joined<D: Dialect>(
    d: &D,
    left: &str,
    j: &Join,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Result<String> {
    let exact = |i: usize| d.exact(&name(i), cols[i].ty);
    let mut on: Vec<String> = j
        .keys
        .iter()
        .map(|&(l, r)| format!("{} = {}", exact(l), exact(r)))
        .collect();
    on.extend(wheres(d, &j.right_conjuncts, cols, name)?);
    if on.is_empty() {
        on.push("1 = 1".into());
    }
    Ok(format!(
        "{left} nc_l {} JOIN {} nc_r ON {}",
        match j.kind {
            JoinKind::Inner => "INNER",
            JoinKind::Left => "LEFT",
        },
        table(d, &j.right)?,
        on.join(" AND ")
    ))
}

/// The select list of groups, its types, and the `GROUP BY`.
fn grouped<D: Dialect>(
    d: &D,
    a: &Aggregation,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Result<(String, Vec<DataType>, String)> {
    let by: Vec<String> = a
        .group
        .iter()
        .map(|&g| d.exact(&name(g), cols[g].ty))
        .collect();
    let mut items: Vec<String> = (by.iter().zip(&a.group))
        .map(|(e, &g)| d.answered(e.clone(), cols[g].ty))
        .collect();
    let mut types: Vec<DataType> = a.group.iter().map(|&g| cols[g].ty).collect();
    for c in &a.aggs {
        let t = c.column.map(|i| cols[i].ty);
        types.push(d.aggregate(c.func, t).ok_or_else(|| unwritten(c))?);
        items.push(match (c.column, t) {
            (Some(i), Some(t)) if matches!(c.func, AggFunc::Min | AggFunc::Max) => {
                d.answered(d.aggregated(c.func, &d.exact(&name(i), t), t), t)
            }
            (Some(i), Some(t)) => d.aggregated(c.func, &name(i), t),
            _ => d.count_all().into(),
        });
    }
    let by = match by.is_empty() {
        true => String::new(),
        false => format!(" GROUP BY {}", by.join(", ")),
    };
    Ok((items.join(", "), types, by))
}

/// Whether `a` is computed there as here.
pub fn aggregates<D: Dialect>(d: &D, cols: &[SourceColumn], a: &Aggregation) -> bool {
    let known = |i: usize| cols.get(i).map(|c| c.ty);
    a.group
        .iter()
        .all(|&g| known(g).is_some_and(|t| same_equality(d, t)))
        && a.aggs.iter().all(|c| match c.column {
            None => c.func == AggFunc::Count,
            Some(i) => known(i).is_some_and(|t| d.aggregate(c.func, Some(t)).is_some()),
        })
}

/// Whether `j` joins there as here.
pub fn joins<D: Dialect>(d: &D, cols: &[SourceColumn], j: &Join) -> bool {
    d.table(&j.right).is_ok()
        && j.keys.iter().all(|&(l, r)| {
            l < j.left_width
                && (cols.get(l).zip(cols.get(r)))
                    .is_some_and(|(a, b)| a.ty == b.ty && same_equality(d, a.ty))
        })
        && j.right_conjuncts
            .iter()
            .all(|c| condition(d, c, cols, &|i| d.ident(&cols[i].name)).is_some())
}

/// The statements of a change.
pub fn change<D: Dialect>(
    d: &D,
    o: &Options,
    cols: &[SourceColumn],
    change: &Change,
    computed: &[Computed],
) -> Result<Vec<String>> {
    let into = table(d, o)?;
    let name = |i: usize| d.ident(&cols[i].name);
    let of = |cs: &[Conjunct]| -> Result<String> {
        let cs = wheres(d, cs, cols, &name)?;
        Ok(match cs.is_empty() {
            true => String::new(),
            false => format!(" WHERE {}", cs.join(" AND ")),
        })
    };
    Ok(match change {
        Change::Insert { columns, rows } if columns.is_empty() => {
            rows.iter().map(|_| d.insert_defaults(&into)).collect()
        }
        Change::Insert { columns, rows } => {
            let names: Vec<String> = columns.iter().map(|&c| name(c)).collect();
            let head = format!("INSERT INTO {into} ({}) VALUES ", names.join(", "));
            let mut out = Vec::new();
            let (most, bytes) = d.insert_most();
            let (mut sql, mut n) = (String::new(), 0);
            for r in rows {
                let vs = r
                    .iter()
                    .zip(columns)
                    .map(|(v, &c)| written(d, v, cols[c].ty))
                    .collect::<Result<Vec<_>>>()?;
                let vs = format!("({})", vs.join(", "));
                if n == most || (n > 0 && sql.len() + vs.len() > bytes) {
                    out.push(std::mem::take(&mut sql));
                    n = 0;
                }
                sql.push_str(if n == 0 { &head } else { ", " });
                sql.push_str(&vs);
                n += 1;
            }
            if n > 0 {
                out.push(sql);
            }
            out
        }
        Change::Update { set, .. } if set.is_empty() && computed.is_empty() => Vec::new(),
        Change::Update { set, conjuncts } => {
            // (What is computed first: a value given is read by none.)
            let mut sets = Vec::with_capacity(set.len() + computed.len());
            for x in in_order(d, cols, computed)? {
                let (to, from, t) = (name(x.target), name(x.column), cols[x.target].ty);
                sets.push(match &x.then {
                    None => format!("{to} = {from}"),
                    Some((op, v)) => {
                        let v = if d.computes(t, *op) {
                            d.literal(v, t)
                        } else {
                            None
                        };
                        let v = v.ok_or_else(|| {
                            Error::feature(format!(
                                "SET {} on a foreign table of {} takes a value: it may compute \
                                 this one otherwise",
                                cols[x.target].name,
                                d.title()
                            ))
                        })?;
                        format!("{to} = {from} {} {v}", op.sql())
                    }
                });
            }
            for (c, v) in set {
                sets.push(format!("{} = {}", name(*c), written(d, v, cols[*c].ty)?));
            }
            vec![format!(
                "UPDATE {into} SET {}{}",
                sets.join(", "),
                of(conjuncts)?
            )]
        }
        Change::Delete { conjuncts } => vec![format!("DELETE FROM {into}{}", of(conjuncts)?)],
    })
}

/// `computed` in an order in which each reads its column as it was.
fn in_order<'a, D: Dialect>(
    d: &D,
    cols: &[SourceColumn],
    computed: &'a [Computed],
) -> Result<Vec<&'a Computed>> {
    let mut left: Vec<&Computed> = computed.iter().collect();
    if !d.sets_in_turn() {
        return Ok(left);
    }
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        // One whose column no other still reads.
        let free = |x: &Computed| {
            !left
                .iter()
                .any(|y| y.target != x.target && y.column == x.target)
        };
        let Some(i) = left.iter().position(|x| free(x)) else {
            return Err(Error::feature(format!(
                "{} sets columns one after the other: {} and another cannot take each other's value",
                d.title(),
                cols[left[0].target].name
            )));
        };
        out.push(left.remove(i));
    }
    Ok(out)
}

fn written<D: Dialect>(d: &D, v: &Value, t: DataType) -> Result<String> {
    match v {
        Value::Null => Ok("NULL".into()),
        v => d.written(v, t),
    }
}

/// A row of the query as the answer's.
pub fn placed(into: &Arc<[usize]>, width: usize, row: Row) -> Row {
    if into.len() == width && row.len() == width {
        // (In order, each read.)
        return row;
    }
    let mut out = vec![Value::Null; width];
    for (&i, v) in into.iter().zip(row) {
        out[i] = v;
    }
    out
}
