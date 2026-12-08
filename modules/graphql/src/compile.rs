// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A GraphQL query compiled to **one** SQL statement (PLAN.md §M16.6b G1;
//! the way of pg_graphql and PostGraphile, so no N+1): each root field a
//! column of one row, its JSON built in the statement — a relation a
//! subquery correlated to its row, a list `string_agg` over its rows in
//! order.  The JSON is written as text, so an object's keys keep the
//! order of the fields asked (the specification's §7.2.2; the
//! database's `json` keeps its keys sorted).  Values are parameters, names quoted: nothing of the request
//! reaches the SQL as text.  The fields GraphQL answers itself
//! (`__typename`, `__schema`, `__type`) are left to the caller, in their
//! places.

use std::collections::BTreeMap;

use serde_json::Value as Json;

use crate::parse::{Directive, Document, Field, OpKind, Operation, Selection, Type, Value};
use crate::schema::{Relation, Scalar, Schema, Table};

/// How large a request may be.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Relations nested at most this deep.
    pub depth: usize,
    /// Fields selected at most, fragments spread.
    pub fields: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            depth: 12,
            fields: 2000,
        }
    }
}

/// A parameter's value.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    /// NULL.
    Null,
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// Text.
    Text(String),
}

/// A request's error: its message, where in the document, and the path
/// of the answer it concerns.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphqlError {
    /// What is wrong.
    pub message: String,
    /// Where (line, column).
    pub at: Option<(usize, usize)>,
}

impl GraphqlError {
    pub(crate) fn at(field: &Field, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            at: Some(field.at),
        }
    }

    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            at: None,
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, GraphqlError>;

/// A root field's answer, in its place.
#[derive(Clone, Debug)]
pub enum Part {
    /// A column of the statements' first rows, taken in turn (its index).
    Column(usize),
    /// Answered here (`__typename`, `__schema`, `__type`): its JSON.
    Json(String),
}

/// A statement and its parameters (`$1`, …).
#[derive(Clone, Debug)]
pub struct Statement {
    /// The SQL.
    pub sql: String,
    /// Its parameters.
    pub params: Vec<Param>,
}

/// A request compiled: its statements, and each root field's key and
/// answer.  A query is one statement, a column per root field; a
/// mutation a statement per root field, run in order in one transaction.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The kind of operation.
    pub kind: OpKind,
    /// The statements (none: nothing to ask the database).
    pub statements: Vec<Statement>,
    /// Each root field: its key, and where its answer comes from.
    pub parts: Vec<(String, Part)>,
}

/// The operation `name` picks (or the only one).
pub fn operation<'d>(doc: &'d Document, name: Option<&str>) -> Result<&'d Operation> {
    match name {
        Some(n) => doc
            .operations
            .iter()
            .find(|o| o.name.as_deref() == Some(n))
            .ok_or_else(|| GraphqlError::new(format!("Unknown operation named \"{n}\"."))),
        None if doc.operations.len() == 1 => Ok(&doc.operations[0]),
        None if doc.operations.is_empty() => {
            Err(GraphqlError::new("The document has no operation."))
        }
        None => Err(GraphqlError::new(
            "Must provide operation name if query contains multiple operations.",
        )),
    }
}

/// Compiles operation `op` of `doc` with `variables`.
pub fn compile(
    schema: &Schema,
    doc: &Document,
    op: &Operation,
    variables: &serde_json::Map<String, Json>,
    limits: Limits,
) -> Result<Plan> {
    compile_as(schema, doc, op, variables, limits, false)
}

/// Compiles a query of one root field, a table's rows, to a statement
/// answering a row of JSON text per row — not one array — in its order:
/// what a live query keeps row by row (REST's changes, §M16.6b R2).
pub fn compile_rows(
    schema: &Schema,
    doc: &Document,
    op: &Operation,
    variables: &serde_json::Map<String, Json>,
    limits: Limits,
) -> Result<Statement> {
    let plan = compile_as(schema, doc, op, variables, limits, true)?;
    match (plan.kind, plan.statements.len(), plan.parts.as_slice()) {
        (OpKind::Query, 1, [(_, Part::Column(0))]) => {
            Ok(plan.statements.into_iter().next().expect("one"))
        }
        _ => Err(GraphqlError::new(
            "Rows are answered one by one for a query of one root field, a table's rows.",
        )),
    }
}

fn compile_as(
    schema: &Schema,
    doc: &Document,
    op: &Operation,
    variables: &serde_json::Map<String, Json>,
    limits: Limits,
    rows: bool,
) -> Result<Plan> {
    let mut c = Compiler {
        schema,
        doc,
        variables: BTreeMap::new(),
        params: Vec::new(),
        aliases: 0,
        fields: 0,
        limits,
        rows,
        rows_made: false,
    };
    for v in &op.variables {
        let value = match variables.get(&v.name) {
            Some(j) => j.clone(),
            None => match &v.default {
                Some(d) => c.constant(d)?,
                None if matches!(v.ty, Type::NonNull(_)) => {
                    return Err(GraphqlError::new(format!(
                        "Variable \"${}\" of required type \"{}\" was not provided.",
                        v.name, v.ty
                    )));
                }
                None => Json::Null,
            },
        };
        if value.is_null() && matches!(v.ty, Type::NonNull(_)) {
            return Err(GraphqlError::new(format!(
                "Variable \"${}\" of non-null type \"{}\" must not be null.",
                v.name, v.ty
            )));
        }
        c.variables.insert(v.name.clone(), value);
    }
    let root = match op.kind {
        OpKind::Query => "Query",
        OpKind::Mutation => "Mutation",
        OpKind::Subscription => "Subscription",
    };
    let mut columns = Vec::new();
    let mut parts = Vec::new();
    let mut statements = Vec::new();
    for (key, fields) in c.collect(&op.selection, root)? {
        let f = fields[0];
        match f.name.as_str() {
            "__typename" => parts.push((key, Part::Json(format!("\"{root}\"")))),
            "__schema" | "__type" if op.kind == OpKind::Query => {
                let sub = Compiler::merged(&fields);
                let out = crate::introspect::answer(&mut c, f, &sub)?;
                parts.push((key, Part::Json(out.text())));
            }
            _ if op.kind == OpKind::Mutation => {
                let sql = c.mutation_field(&fields)?;
                parts.push((key, Part::Column(statements.len())));
                statements.push(Statement {
                    sql,
                    params: std::mem::take(&mut c.params),
                });
            }
            // One root field is checked by `compile_rows`.
            _ if rows => {
                let sql = c.root_field(&fields)?;
                if !std::mem::take(&mut c.rows_made) {
                    return Err(GraphqlError::new(
                        "Rows are answered one by one for a table's rows, not one row.",
                    ));
                }
                parts.push((key, Part::Column(0)));
                statements.push(Statement {
                    sql,
                    params: std::mem::take(&mut c.params),
                });
            }
            _ => {
                let sql = c.root_field(&fields)?;
                parts.push((key, Part::Column(columns.len())));
                columns.push(sql);
            }
        }
    }
    if op.kind == OpKind::Subscription && parts.len() != 1 {
        return Err(GraphqlError::new(
            "A subscription selects exactly one root field.",
        ));
    }
    if !columns.is_empty() {
        statements.push(Statement {
            sql: format!("SELECT {}", columns.join(", ")),
            params: c.params,
        });
    }
    Ok(Plan {
        kind: op.kind,
        statements,
        parts,
    })
}

/// A name quoted for SQL.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A string quoted for SQL (a key of a JSON object: from the document's
/// names, which GraphQL keeps to `[_A-Za-z0-9]`, quoted all the same).
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

mod mutate;

pub(crate) struct Compiler<'a> {
    pub(crate) schema: &'a Schema,
    doc: &'a Document,
    variables: BTreeMap<String, Json>,
    params: Vec<Param>,
    aliases: usize,
    fields: usize,
    limits: Limits,
    /// The root list's rows one by one ([`compile_rows`]).
    rows: bool,
    /// They were.
    rows_made: bool,
}

impl<'a> Compiler<'a> {
    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("t{}", self.aliases)
    }

    fn param(&mut self, p: Param) -> String {
        self.params.push(p);
        format!("${}", self.params.len())
    }

    /// A value with its variables replaced: JSON.
    pub(crate) fn resolve(&self, v: &Value) -> Result<Json> {
        Ok(match v {
            Value::Variable(n) => {
                self.variables.get(n).cloned().ok_or_else(|| {
                    GraphqlError::new(format!("Variable \"${n}\" is not defined."))
                })?
            }
            Value::Int(i) => Json::from(*i),
            Value::Float(x) => serde_json::Number::from_f64(*x).map_or(Json::Null, Json::Number),
            Value::String(s) | Value::Enum(s) => Json::String(s.clone()),
            Value::Boolean(b) => Json::Bool(*b),
            Value::Null => Json::Null,
            Value::List(items) => Json::Array(
                items
                    .iter()
                    .map(|i| self.resolve(i))
                    .collect::<Result<_>>()?,
            ),
            Value::Object(fields) => {
                let mut m = serde_json::Map::new();
                for (k, v) in fields {
                    m.insert(k.clone(), self.resolve(v)?);
                }
                Json::Object(m)
            }
        })
    }

    fn constant(&self, v: &Value) -> Result<Json> {
        self.resolve(v)
    }

    /// Whether `@skip` / `@include` leave a selection in.
    fn included(&self, directives: &[Directive]) -> Result<bool> {
        for d in directives {
            let cond = |d: &Directive| -> Result<bool> {
                let Some((_, v)) = d.arguments.iter().find(|(n, _)| n == "if") else {
                    return Err(GraphqlError::new(format!(
                        "Directive \"@{}\" argument \"if\" of type \"Boolean!\" is required.",
                        d.name
                    )));
                };
                match self.resolve(v)? {
                    Json::Bool(b) => Ok(b),
                    _ => Err(GraphqlError::new(format!(
                        "Directive \"@{}\" argument \"if\" is a Boolean.",
                        d.name
                    ))),
                }
            };
            match d.name.as_str() {
                "skip" if cond(d)? => return Ok(false),
                "include" if !cond(d)? => return Ok(false),
                "skip" | "include" => {}
                other => {
                    return Err(GraphqlError::new(format!(
                        "Unknown directive \"@{other}\"."
                    )));
                }
            }
        }
        Ok(true)
    }

    /// The fields of a selection set on `type_name`, fragments spread,
    /// grouped by their keys in order (the specification's
    /// CollectFields).
    pub(crate) fn collect<'s>(
        &mut self,
        selection: &'s [Selection],
        type_name: &str,
    ) -> Result<Vec<(String, Vec<&'s Field>)>>
    where
        'a: 's,
    {
        let mut out: Vec<(String, Vec<&'s Field>)> = Vec::new();
        let mut visiting = Vec::new();
        self.collect_into(selection, type_name, &mut out, &mut visiting)?;
        Ok(out)
    }

    fn collect_into<'s>(
        &mut self,
        selection: &'s [Selection],
        type_name: &str,
        out: &mut Vec<(String, Vec<&'s Field>)>,
        visiting: &mut Vec<&'s str>,
    ) -> Result<()>
    where
        'a: 's,
    {
        for s in selection {
            match s {
                Selection::Field(f) => {
                    if !self.included(&f.directives)? {
                        continue;
                    }
                    self.fields += 1;
                    if self.fields > self.limits.fields {
                        return Err(GraphqlError::at(
                            f,
                            format!(
                                "The request selects more than {} fields.",
                                self.limits.fields
                            ),
                        ));
                    }
                    match out.iter_mut().find(|(k, _)| k == f.key()) {
                        Some((_, same)) => {
                            if same[0].name != f.name || same[0].arguments != f.arguments {
                                return Err(GraphqlError::at(
                                    f,
                                    format!(
                                        "Fields \"{}\" conflict because they differ in name or arguments.",
                                        f.key()
                                    ),
                                ));
                            }
                            same.push(f);
                        }
                        None => out.push((f.key().to_string(), vec![f])),
                    }
                }
                Selection::Spread { name, directives } => {
                    if !self.included(directives)? {
                        continue;
                    }
                    let doc: &'s Document = self.doc;
                    let Some(frag) = doc.fragments.iter().find(|fr| &fr.name == name) else {
                        return Err(GraphqlError::new(format!("Unknown fragment \"{name}\".")));
                    };
                    if visiting.contains(&frag.name.as_str()) {
                        return Err(GraphqlError::new(format!(
                            "Cannot spread fragment \"{name}\" within itself."
                        )));
                    }
                    if frag.on != type_name || !self.included(&frag.directives)? {
                        continue;
                    }
                    visiting.push(&frag.name);
                    self.collect_into(&frag.selection, type_name, out, visiting)?;
                    visiting.pop();
                }
                Selection::Inline {
                    on,
                    directives,
                    selection,
                } => {
                    if on.as_deref().is_some_and(|t| t != type_name)
                        || !self.included(directives)?
                    {
                        continue;
                    }
                    self.collect_into(selection, type_name, out, visiting)?;
                }
            }
        }
        Ok(())
    }

    /// The selection of fields grouped under one key, merged.
    pub(crate) fn merged(fields: &[&Field]) -> Vec<Selection> {
        fields
            .iter()
            .flat_map(|f| f.selection.iter().cloned())
            .collect()
    }

    fn root_field(&mut self, fields: &[&Field]) -> Result<String> {
        let f = fields[0];
        let selection: Vec<Selection> = fields
            .iter()
            .flat_map(|f| f.selection.iter().cloned())
            .collect();
        if let Some(table) = self.schema.table(&f.name) {
            self.check_arguments(f, &["where", "order_by", "limit", "offset"])?;
            return self.many(table, f, &selection, None, 1);
        }
        if let Some(name) = f.name.strip_suffix("_by_pk")
            && let Some(table) = self
                .schema
                .table(name)
                .filter(|t| !t.primary_key.is_empty())
        {
            let keys: Vec<&str> = table
                .primary_key
                .iter()
                .map(|&i| table.columns[i].name.as_str())
                .collect();
            self.check_arguments(f, &keys)?;
            let t = self.alias();
            let mut conditions = Vec::new();
            for &i in &table.primary_key {
                let c = &table.columns[i];
                let Some(v) = f.argument(&c.name) else {
                    return Err(GraphqlError::at(
                        f,
                        format!(
                            "Field \"{}\" argument \"{}\" of type \"{}!\" is required, but it was not provided.",
                            f.name,
                            c.name,
                            c.scalar.name()
                        ),
                    ));
                };
                let v = self.resolve(v)?;
                let p = self.typed(f, c.sql_type.as_str(), &v)?;
                conditions.push(format!("{t}.{} = {p}", ident(&c.sql)));
            }
            let object = self.object(table, &t, f, &selection, 1)?;
            return Ok(format!(
                "coalesce((SELECT {object} FROM {} {t} WHERE {}), 'null')",
                ident(&table.sql),
                conditions.join(" AND ")
            ));
        }
        Err(GraphqlError::at(
            f,
            format!("Cannot query field \"{}\" on type \"Query\".", f.name),
        ))
    }

    fn check_arguments(&self, f: &Field, allowed: &[&str]) -> Result<()> {
        for (name, _) in &f.arguments {
            if !allowed.contains(&name.as_str()) {
                return Err(GraphqlError::at(
                    f,
                    format!("Unknown argument \"{name}\" on field \"{}\".", f.name),
                ));
            }
        }
        Ok(())
    }

    /// The rows of `table` as a JSON array: filtered, ordered, limited —
    /// those joined to the row `outer` when a relation leads here.
    fn many(
        &mut self,
        table: &Table,
        f: &Field,
        selection: &[Selection],
        join: Option<(&Relation, &str)>,
        depth: usize,
    ) -> Result<String> {
        let t = self.alias();
        let mut conditions = Vec::new();
        if let Some((r, outer)) = join {
            for (mine, theirs) in &r.pairs {
                conditions.push(format!("{t}.{} = {outer}.{}", ident(theirs), ident(mine)));
            }
        }
        if let Some(w) = f.argument("where") {
            let w = self.resolve(w)?;
            if !w.is_null() {
                conditions.push(self.condition(table, &t, f, &w, depth)?);
            }
        }
        let order = match f.argument("order_by") {
            Some(o) => {
                let o = self.resolve(o)?;
                self.order(table, &t, f, &o)?
            }
            None => Vec::new(),
        };
        let mut inner = format!("SELECT * FROM {} {t}", ident(&table.sql));
        if !conditions.is_empty() {
            inner.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
        }
        if !order.is_empty() {
            inner.push_str(&format!(" ORDER BY {}", order.join(", ")));
        }
        for (arg, word) in [("limit", "LIMIT"), ("offset", "OFFSET")] {
            if let Some(v) = f.argument(arg) {
                match self.resolve(v)? {
                    Json::Null => {}
                    Json::Number(n) if n.as_i64().is_some_and(|n| n >= 0) => {
                        let p = self.param(Param::Int(n.as_i64().unwrap_or(0)));
                        inner.push_str(&format!(" {word} {p}"));
                    }
                    _ => {
                        return Err(GraphqlError::at(
                            f,
                            format!("Argument \"{arg}\" is an Int, not negative."),
                        ));
                    }
                }
            }
        }
        let object = self.object(table, &t, f, selection, depth)?;
        // The order again in the aggregate: rows keep it into the array.
        let agg_order = if order.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {}", order.join(", "))
        };
        if self.rows && join.is_none() && !self.rows_made {
            // The rows themselves, flat — no derived table: a live query
            // of one table's rows keeps them by key (§M16.6 S4).
            self.rows_made = true;
            let rest = inner.strip_prefix("SELECT *").unwrap_or(&inner);
            return Ok(format!("SELECT {object}{rest}"));
        }
        Ok(format!(
            "(SELECT '[' || coalesce(string_agg({object}, ','{agg_order}), '') || ']' FROM ({inner}) {t})"
        ))
    }

    /// The JSON object of a row `t` of `table`: the fields selected.
    fn object(
        &mut self,
        table: &Table,
        t: &str,
        at: &Field,
        selection: &[Selection],
        depth: usize,
    ) -> Result<String> {
        if selection.is_empty() {
            return Err(GraphqlError::at(
                at,
                format!(
                    "Field \"{}\" of type \"{}\" must have a selection of subfields.",
                    at.name, table.name
                ),
            ));
        }
        if depth > self.limits.depth {
            return Err(GraphqlError::at(
                at,
                format!("The request nests deeper than {}.", self.limits.depth),
            ));
        }
        let mut pairs = Vec::new();
        for (key, fields) in self.collect(selection, &table.name)? {
            let f = fields[0];
            let sub = Self::merged(&fields);
            let value = if f.name == "__typename" {
                literal(&format!("\"{}\"", table.name))
            } else if let Some(c) = table.column(&f.name) {
                self.check_arguments(f, &[])?;
                if !sub.is_empty() {
                    return Err(GraphqlError::at(
                        f,
                        format!(
                            "Field \"{}\" must not have a selection since type \"{}\" has no subfields.",
                            f.name,
                            c.scalar.name()
                        ),
                    ));
                }
                let column = format!("{t}.{}", ident(&c.sql));
                // An integer's or a boolean's text is its JSON; a value
                // that cannot be NULL needs no `null` (each step a row
                // saves is a tenth of a microsecond).
                let json = match &c.scalar {
                    Scalar::Int | Scalar::Boolean if !c.list => format!("{column}::text"),
                    Scalar::Named(n) if n == "bigint" && !c.list => format!("{column}::text"),
                    _ => format!("to_json({column})::text"),
                };
                if c.nullable {
                    format!("coalesce({json}, 'null')")
                } else {
                    json
                }
            } else if let Some(r) = table.relation(&f.name) {
                let target = &self.schema.tables[r.table];
                if r.many {
                    self.check_arguments(f, &["where", "order_by", "limit", "offset"])?;
                    self.many(target, f, &sub, Some((r, t)), depth + 1)?
                } else {
                    self.check_arguments(f, &[])?;
                    let u = self.alias();
                    let join: Vec<String> = r
                        .pairs
                        .iter()
                        .map(|(mine, theirs)| {
                            format!("{u}.{} = {t}.{}", ident(theirs), ident(mine))
                        })
                        .collect();
                    let object = self.object(target, &u, f, &sub, depth + 1)?;
                    format!(
                        "coalesce((SELECT {object} FROM {} {u} WHERE {}), 'null')",
                        ident(&target.sql),
                        join.join(" AND ")
                    )
                }
            } else {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Cannot query field \"{}\" on type \"{}\".",
                        f.name, table.name
                    ),
                ));
            };
            let sep = if pairs.is_empty() { "{" } else { "," };
            pairs.push(format!(
                "{} || {value}",
                literal(&format!("{sep}\"{key}\":"))
            ));
        }
        Ok(format!("({} || '}}')", pairs.join(" || ")))
    }

    /// A parameter of a column's SQL type.
    fn typed(&mut self, f: &Field, sql_type: &str, v: &Json) -> Result<String> {
        let p = match v {
            Json::Null => Param::Null,
            Json::Bool(b) => Param::Bool(*b),
            Json::Number(n) => match n.as_i64() {
                Some(i) => Param::Int(i),
                None => Param::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            Json::String(s) => Param::Text(s.clone()),
            Json::Array(items) if sql_type.ends_with("[]") => Param::Text(array_literal(f, items)?),
            Json::Array(_) | Json::Object(_) => Param::Text(v.to_string()),
        };
        if matches!(v, Json::Array(_) | Json::Object(_))
            && !sql_type.starts_with("json")
            && !sql_type.ends_with("[]")
        {
            return Err(GraphqlError::at(
                f,
                format!("A list or an object cannot be a value of type {sql_type}."),
            ));
        }
        let p = self.param(p);
        Ok(format!("CAST({p} AS {sql_type})"))
    }

    /// A `<table>_bool_exp` as a condition on row `t`.
    fn condition(
        &mut self,
        table: &Table,
        t: &str,
        f: &Field,
        w: &Json,
        depth: usize,
    ) -> Result<String> {
        let Json::Object(m) = w else {
            return Err(GraphqlError::at(
                f,
                format!("Expected type \"{}_bool_exp\" to be an object.", table.name),
            ));
        };
        let mut all = Vec::new();
        for (k, v) in m {
            let list = |v: &Json| -> Vec<Json> {
                match v {
                    Json::Array(a) => a.clone(),
                    Json::Null => Vec::new(),
                    other => vec![other.clone()],
                }
            };
            match k.as_str() {
                "_and" | "_or" => {
                    let parts = list(v)
                        .iter()
                        .map(|x| self.condition(table, t, f, x, depth))
                        .collect::<Result<Vec<_>>>()?;
                    all.push(match (k.as_str(), parts.is_empty()) {
                        ("_and", true) => "TRUE".to_string(),
                        ("_or", true) => "FALSE".to_string(),
                        ("_and", false) => format!("({})", parts.join(" AND ")),
                        _ => format!("({})", parts.join(" OR ")),
                    });
                }
                "_not" => {
                    let inner = self.condition(table, t, f, v, depth)?;
                    all.push(format!("NOT ({inner})"));
                }
                name => {
                    if let Some(c) = table.column(name) {
                        let col = format!("{t}.{}", ident(&c.sql));
                        all.push(self.comparison(
                            f,
                            &col,
                            c.sql_type.as_str(),
                            &c.scalar,
                            c.list,
                            v,
                        )?);
                    } else if let Some(r) = table.relation(name) {
                        if depth >= self.limits.depth {
                            return Err(GraphqlError::at(
                                f,
                                format!("The request nests deeper than {}.", self.limits.depth),
                            ));
                        }
                        let target = &self.schema.tables[r.table];
                        let u = self.alias();
                        let mut join: Vec<String> = r
                            .pairs
                            .iter()
                            .map(|(mine, theirs)| {
                                format!("{u}.{} = {t}.{}", ident(theirs), ident(mine))
                            })
                            .collect();
                        join.push(self.condition(target, &u, f, v, depth + 1)?);
                        all.push(format!(
                            "EXISTS (SELECT 1 FROM {} {u} WHERE {})",
                            ident(&target.sql),
                            join.join(" AND ")
                        ));
                    } else {
                        return Err(GraphqlError::at(
                            f,
                            format!(
                                "Field \"{name}\" is not defined by type \"{}_bool_exp\".",
                                table.name
                            ),
                        ));
                    }
                }
            }
        }
        Ok(if all.is_empty() {
            "TRUE".into()
        } else {
            all.join(" AND ")
        })
    }

    /// A `<Scalar>_comparison_exp` on column expression `col`.
    fn comparison(
        &mut self,
        f: &Field,
        col: &str,
        sql_type: &str,
        scalar: &Scalar,
        list: bool,
        v: &Json,
    ) -> Result<String> {
        let Json::Object(m) = v else {
            return Err(GraphqlError::at(
                f,
                format!(
                    "Expected type \"{}_comparison_exp\" to be an object.",
                    scalar.name()
                ),
            ));
        };
        let mut all = Vec::new();
        for (op, x) in m {
            let sql_op = match op.as_str() {
                "_eq" => "=",
                "_neq" => "<>",
                "_gt" => ">",
                "_gte" => ">=",
                "_lt" => "<",
                "_lte" => "<=",
                "_like" if scalar.textual() => "LIKE",
                "_nlike" if scalar.textual() => "NOT LIKE",
                "_ilike" if scalar.textual() => "ILIKE",
                "_nilike" if scalar.textual() => "NOT ILIKE",
                "_is_null" => {
                    match x {
                        Json::Bool(true) => all.push(format!("{col} IS NULL")),
                        Json::Bool(false) => all.push(format!("{col} IS NOT NULL")),
                        _ => {
                            return Err(GraphqlError::at(f, "\"_is_null\" takes a Boolean."));
                        }
                    }
                    continue;
                }
                "_in" | "_nin" if !list => {
                    let Json::Array(items) = x else {
                        return Err(GraphqlError::at(f, format!("\"{op}\" takes a list.")));
                    };
                    if items.is_empty() {
                        all.push(if op == "_in" { "FALSE" } else { "TRUE" }.into());
                        continue;
                    }
                    let mut ps = Vec::new();
                    for i in items {
                        if i.is_null() {
                            return Err(GraphqlError::at(f, format!("\"{op}\" takes no null.")));
                        }
                        ps.push(self.typed(f, sql_type, i)?);
                    }
                    let word = if op == "_in" { "IN" } else { "NOT IN" };
                    all.push(format!("{col} {word} ({})", ps.join(", ")));
                    continue;
                }
                other => {
                    return Err(GraphqlError::at(
                        f,
                        format!(
                            "Field \"{other}\" is not defined by type \"{}_comparison_exp\".",
                            scalar.name()
                        ),
                    ));
                }
            };
            if list {
                return Err(GraphqlError::at(
                    f,
                    "A list column is compared with \"_is_null\" only.",
                ));
            }
            if x.is_null() {
                return Err(GraphqlError::at(
                    f,
                    format!("\"{op}\" takes no null: \"_is_null\" asks for one."),
                ));
            }
            let p = self.typed(
                f,
                if sql_op.contains("LIKE") {
                    "text"
                } else {
                    sql_type
                },
                x,
            )?;
            all.push(format!("{col} {sql_op} {p}"));
        }
        Ok(if all.is_empty() {
            "TRUE".into()
        } else {
            format!("({})", all.join(" AND "))
        })
    }

    /// `order_by`: a `<table>_order_by` or a list of them, in order.
    fn order(&mut self, table: &Table, t: &str, f: &Field, o: &Json) -> Result<Vec<String>> {
        let items = match o {
            Json::Array(a) => a.clone(),
            Json::Null => Vec::new(),
            other => vec![other.clone()],
        };
        let mut out = Vec::new();
        for item in items {
            let Json::Object(m) = item else {
                return Err(GraphqlError::at(
                    f,
                    format!("Expected type \"{}_order_by\" to be an object.", table.name),
                ));
            };
            for (k, v) in &m {
                if let Some(c) = table.column(k) {
                    let dir = direction(f, v)?;
                    out.push(format!("{t}.{} {dir}", ident(&c.sql)));
                } else if let Some(r) = table.relation(k).filter(|r| !r.many) {
                    let target = &self.schema.tables[r.table];
                    let Json::Object(inner) = v else {
                        return Err(GraphqlError::at(
                            f,
                            format!(
                                "Expected type \"{}_order_by\" to be an object.",
                                target.name
                            ),
                        ));
                    };
                    for (k2, v2) in inner {
                        let Some(c) = target.column(k2) else {
                            return Err(GraphqlError::at(
                                f,
                                format!(
                                    "Field \"{k2}\" is not defined by type \"{}_order_by\".",
                                    target.name
                                ),
                            ));
                        };
                        let dir = direction(f, v2)?;
                        let u = self.alias();
                        let join: Vec<String> = r
                            .pairs
                            .iter()
                            .map(|(mine, theirs)| {
                                format!("{u}.{} = {t}.{}", ident(theirs), ident(mine))
                            })
                            .collect();
                        out.push(format!(
                            "(SELECT {u}.{} FROM {} {u} WHERE {}) {dir}",
                            ident(&c.sql),
                            ident(&target.sql),
                            join.join(" AND ")
                        ));
                    }
                } else {
                    return Err(GraphqlError::at(
                        f,
                        format!(
                            "Field \"{k}\" is not defined by type \"{}_order_by\".",
                            table.name
                        ),
                    ));
                }
            }
        }
        Ok(out)
    }
}

/// A list as an array's text (`{"a b",2,NULL}`), for a list column.
fn array_literal(f: &Field, items: &[Json]) -> Result<String> {
    let mut out = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            Json::Null => out.push_str("NULL"),
            Json::Bool(b) => out.push_str(if *b { "t" } else { "f" }),
            Json::Number(n) => out.push_str(&n.to_string()),
            Json::String(s) => {
                out.push('"');
                for ch in s.chars() {
                    if ch == '"' || ch == '\\' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
            Json::Array(_) | Json::Object(_) => {
                return Err(GraphqlError::at(
                    f,
                    "A list column's items are values, not lists or objects.",
                ));
            }
        }
    }
    out.push('}');
    Ok(out)
}

/// An `order_by` value as SQL.
fn direction(f: &Field, v: &Json) -> Result<&'static str> {
    Ok(match v.as_str() {
        Some("asc") => "ASC NULLS LAST",
        Some("asc_nulls_first") => "ASC NULLS FIRST",
        Some("asc_nulls_last") => "ASC NULLS LAST",
        Some("desc") => "DESC NULLS FIRST",
        Some("desc_nulls_first") => "DESC NULLS FIRST",
        Some("desc_nulls_last") => "DESC NULLS LAST",
        _ => {
            return Err(GraphqlError::at(
                f,
                format!("Value {v} is not an \"order_by\": asc, desc, asc_nulls_first, …"),
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;
    use crate::schema::tests::blog;

    fn plan(q: &str, vars: Json) -> Result<Plan> {
        let schema = Schema::new(&blog());
        let doc = parse(q).unwrap();
        let op = operation(&doc, None)?;
        let Json::Object(vars) = vars else { panic!() };
        compile(&schema, &doc, op, &vars, Limits::default())
    }

    #[test]
    fn a_query_is_one_statement() {
        let p = plan(
            r#"query ($who: String) {
                __typename
                posts(where: {author: {name: {_eq: $who}}, title: {_like: "a%"}}, order_by: [{at: desc}, {author: {name: asc}}], limit: 5) {
                  id
                  headline: title
                  author { name __typename }
                  ...More
                }
                one: authors_by_pk(id: 7) { name posts(limit: 2) { title } }
              }
              fragment More on posts { tags }"#,
            serde_json::json!({"who": "Ann"}),
        )
        .unwrap();
        let sql = p.statements[0].sql.clone();
        assert_eq!(
            p.parts.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["__typename", "posts", "one"]
        );
        assert!(sql.starts_with("SELECT (SELECT '[' || coalesce(string_agg(('{\"id\":' || t1.\"id\"::text || ',\"headline\":' || to_json(t1.\"title\")::text || ',\"author\":' || coalesce((SELECT ('{\"name\":' || to_json(t4.\"name\")::text || ',\"__typename\":' || '\"authors\"' || '}') FROM \"authors\" t4 WHERE t4.\"id\" = t1.\"author_id\"), 'null') || ',\"tags\":' || coalesce(to_json(t1.\"tags\")::text, 'null') || '}'), ',' ORDER BY t1.\"at\" DESC NULLS FIRST, (SELECT t3.\"name\""), "{sql}");
        assert!(sql.contains("EXISTS (SELECT 1 FROM \"authors\" t2 WHERE t2.\"id\" = t1.\"author_id\" AND (t2.\"name\" = CAST($1 AS text)))"), "{sql}");
        assert!(sql.contains("t1.\"title\" LIKE CAST($2 AS text)"), "{sql}");
        assert!(sql.contains("LIMIT $3"), "{sql}");
        assert!(
            sql.contains("FROM \"authors\" t5 WHERE t5.\"id\" = CAST($4 AS integer)"),
            "{sql}"
        );
        assert_eq!(
            p.statements[0].params,
            [
                Param::Text("Ann".into()),
                Param::Text("a%".into()),
                Param::Int(5),
                Param::Int(7),
                Param::Int(2)
            ]
        );
    }

    #[test]
    fn rows_one_by_one() {
        let rows = |q: &str| {
            let schema = Schema::new(&blog());
            let doc = parse(q).unwrap();
            let op = operation(&doc, None)?;
            compile_rows(&schema, &doc, op, &Default::default(), Limits::default())
        };
        let st = rows("{ posts(order_by: {id: desc}, limit: 2) { id author { name } } }").unwrap();
        assert!(
            st.sql.starts_with("SELECT ('{\"id\":' || t1.\"id\"::text"),
            "{}",
            st.sql
        );
        assert!(!st.sql.contains("string_agg(('{\"id\""), "{}", st.sql);
        assert!(
            st.sql
                .ends_with(" FROM \"posts\" t1 ORDER BY t1.\"id\" DESC NULLS FIRST LIMIT $1"),
            "{}",
            st.sql
        );
        assert_eq!(st.params, [Param::Int(2)]);
        // An embedding's rows stay one array within its row.
        let st = rows("{ authors { posts { id } } }").unwrap();
        assert!(st.sql.contains("string_agg("), "{}", st.sql);
        for q in [
            "{ posts { id } authors { id } }",
            "{ posts_by_pk(id: 1) { id } }",
            "{ __typename }",
            "mutation { delete_posts(where: {}) { affected_rows } }",
        ] {
            assert!(rows(q).is_err(), "{q}");
        }
    }

    #[test]
    fn filters() {
        let p = plan(
            r#"{ posts(where: {_or: [{id: {_in: [1, 2]}}, {_not: {score: {_is_null: true}}}], tags: {_is_null: false}, _and: []}) { id } }"#,
            serde_json::json!({}),
        )
        .unwrap();
        let sql = p.statements[0].sql.clone();
        // An input object's fields are a map (the specification's
        // coercion): in their names' order.
        assert!(sql.contains("WHERE TRUE AND ((t1.\"id\" IN (CAST($1 AS bigint), CAST($2 AS bigint))) OR NOT ((t1.\"score\" IS NULL))) AND (t1.\"tags\" IS NOT NULL)"), "{sql}");
    }

    #[test]
    fn errors_say_where() {
        let e = |q: &str| plan(q, serde_json::json!({})).unwrap_err();
        let x = e("{ posts { nope } }");
        assert_eq!(x.message, "Cannot query field \"nope\" on type \"posts\".");
        assert_eq!(x.at, Some((1, 11)));
        assert!(e("{ nosuch { id } }").message.contains("on type \"Query\""));
        assert!(e("{ posts }").message.contains("must have a selection"));
        assert!(
            e("{ posts { id { x } } }")
                .message
                .contains("must not have a selection")
        );
        assert!(
            e("{ posts(first: 1) { id } }")
                .message
                .contains("Unknown argument")
        );
        assert!(
            e("{ posts(limit: -1) { id } }")
                .message
                .contains("not negative")
        );
        assert!(
            e("{ posts(where: {id: {_eq: null}}) { id } }")
                .message
                .contains("_is_null")
        );
        assert!(
            e("{ posts(where: {id: {_like: \"x\"}}) { id } }")
                .message
                .contains("not defined")
        );
        assert!(
            e("{ posts(where: {tags: {_eq: 1}}) { id } }")
                .message
                .contains("list column")
        );
        assert!(e("{ authors_by_pk { name } }").message.contains("required"));
        assert!(
            e("{ a: posts { id } a: authors { id } }")
                .message
                .contains("conflict")
        );
        assert!(
            e("{ posts { ...F } } fragment F on posts { ...F }")
                .message
                .contains("within itself")
        );
        assert!(
            e("query ($x: Int!) { posts(limit: $x) { id } }")
                .message
                .contains("not provided")
        );
        assert!(e("mutation { x }").message.contains("type \"Mutation\""));
        assert!(
            e("subscription { a: posts { id } b: posts { id } }")
                .message
                .contains("exactly one")
        );
        let deep = format!(
            "{{ authors {} id {} }}",
            "{ posts { author ".repeat(7),
            "} } ".repeat(7)
        );
        assert!(e(&deep).message.contains("deeper"), "{deep}");
    }

    #[test]
    fn directives_and_introspection_in_their_places() {
        let p = plan(
            r#"query ($no: Boolean = false) { a: __typename __schema { types { name } } posts @include(if: $no) { id } authors { id @skip(if: true) name } }"#,
            serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(p.parts.len(), 3);
        assert!(matches!(&p.parts[0].1, Part::Json(j) if j == "\"Query\""));
        assert!(
            matches!(&p.parts[1].1, Part::Json(j) if j.contains("\"name\":\"posts_bool_exp\""))
        );
        let sql = p.statements[0].sql.clone();
        assert!(
            sql.contains("('{\"name\":' || to_json(t1.\"name\")::text || '}')"),
            "{sql}"
        );
    }
}
