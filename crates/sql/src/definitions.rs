// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The schema as the SQL that makes it: `nc_catalog.definitions` (PLAN.md
//! §M14.16 M1).
//!
//! Every schema object's creating statement, written from the catalog's
//! own records — not text kept from when it was made, so a table altered
//! twenty times is one `CREATE TABLE` — in an order that replays on an
//! empty database: models, enum types and what types were taught; tables
//! (ordinary ones, then partitions, memory stores, chunk tables and
//! collections, each after what it is made from) with their columns, keys, unique
//! constraints and checks; then indexes, statistics objects, foreign keys
//! (after every table, so cycles need no order), comments, the tables'
//! settings (storage, expiry, subjects, row security) and policies.  A
//! routine comes after what it names and before what calls it; triggers
//! come last.
//!
//! The law ([`tests`] and `crates/sql/tests/definitions.rs`): a schema's
//! definitions run on an empty database give the same definitions.
//!
//! Not here: roles, grants and ownership (who may, not what is — as
//! `pg_dump`'s `--no-owner --no-acl`), secrets (their values are never
//! shown: a model that names one needs it made first), access rules,
//! tokens, database settings, and data.

use std::collections::HashMap;

use nucleus_kv::KvTxn;

use crate::ast::{FkAction, Generated};
use crate::catalog::{self, Column, Index, Table};
use crate::error::Result;
use crate::ncatalog::type_text;

/// One object's creating statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    /// What it makes: `model`, `type`, `ordering`, `operator`, `cast`,
    /// `table`, `partition`, `memory store`, `chunk table`, `collection`,
    /// `column`,
    /// `constraint`, `index`, `statistics`, `foreign key`, `comment`,
    /// `storage`, `expiry`, `subject`, `row security`, `policy`,
    /// `function`, `procedure`, `routine comment`, `trigger`, `event
    /// trigger` (with ` state` and ` comment`), and `setting` before the
    /// routines.
    pub kind: &'static str,
    /// The object's name (a column's, a constraint's, …; a comment's
    /// object).
    pub name: String,
    /// The table it belongs to, if any.
    pub table: Option<String>,
    /// The statement, without its `;`.
    pub sql: String,
}

/// A relation that is a query.
enum Reading {
    View(crate::views::View),
    Materialized(Box<Table>),
}

impl Reading {
    fn name(&self) -> &str {
        match self {
            Reading::View(v) => &v.name,
            Reading::Materialized(t) => &t.name,
        }
    }

    fn reads(&self, name: &str) -> bool {
        match self {
            Reading::View(v) => v.bases.iter().any(|b| b.now == name),
            Reading::Materialized(t) => t
                .materialized
                .as_ref()
                .is_some_and(|m| crate::alter::names_table(&m.query, name)),
        }
    }
}

/// The materialized views (in the order made) and the views, each after
/// what it reads of them.
fn in_order<'a>(
    txn: &dyn KvTxn,
    kept: impl IntoIterator<Item = &'a Table>,
) -> Result<Vec<Reading>> {
    let mut left: Vec<Reading> = kept
        .into_iter()
        .cloned()
        .map(|t| Reading::Materialized(Box::new(t)))
        .chain(crate::views::all(txn)?.into_iter().map(Reading::View))
        .collect();
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let next = (0..left.len())
            .find(|&i| (0..left.len()).all(|j| i == j || !left[i].reads(left[j].name())))
            .unwrap_or(0);
        out.push(left.remove(next));
    }
    Ok(out)
}

/// `name` as an identifier: bare when it reads back as itself (lower
/// case, not a reserved word), else in double quotes.
///
/// A relation's or a type's name as the engine has it is written with its
/// schema (`app.orders`; `public`'s bare).
pub fn ident(name: &str) -> String {
    if let Some((schema, name)) = name.split_once(crate::schemas::SEPARATOR) {
        return format!("{}.{}", ident(schema), ident(name));
    }
    let mut chars = name.chars();
    let bare = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !crate::parser::is_reserved(name);
    if bare {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// [`ident`], `public` written too.
pub fn full_ident(name: &str) -> String {
    let (schema, name) = crate::schemas::split(name);
    format!("{}.{}", ident(schema), ident(name))
}

/// `s` as a string literal.
pub fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn list(t: &Table, cols: &[usize]) -> String {
    cols.iter()
        .map(|&c| ident(&t.columns[c].name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A column as `CREATE TABLE` and `ADD COLUMN` write it.
pub fn column_sql(c: &Column) -> String {
    column_sql_with(c, &HashMap::new())
}

/// [`column_sql`], an identity column's sequence's options (`options`,
/// by the sequence's name) in its parentheses.
fn column_sql_with(c: &Column, options: &HashMap<String, String>) -> String {
    let mut s = format!("{} {}", ident(&c.name), type_text(c));
    if !c.nullable && c.identity.is_none() {
        s.push_str(" NOT NULL");
    }
    if let Some(i) = &c.identity {
        s.push_str(&format!(
            " GENERATED {} AS IDENTITY (SEQUENCE NAME {}{})",
            if i.always { "ALWAYS" } else { "BY DEFAULT" },
            ident(&i.sequence),
            options.get(&i.sequence).map_or("", String::as_str)
        ));
    } else if let Some(d) = &c.default {
        s.push_str(&format!(" DEFAULT {d}"));
    }
    match &c.generated {
        Some(Generated::Stored(e)) => s.push_str(&format!(" GENERATED ALWAYS AS ({e}) STORED")),
        Some(Generated::Embedding { source, model, .. }) => s.push_str(&format!(
            " GENERATED BY EMBEDDING ({source}) USING {}",
            ident(model)
        )),
        None => {}
    }
    s
}

/// An option's value as `WITH (…)` takes it back: a number or a word
/// bare, anything else a string (the option keeps the text either way).
fn option_value(v: &str) -> String {
    let number = !v.is_empty()
        && v.parse::<f64>().is_ok()
        && v.chars().all(|c| c.is_ascii_digit() || c == '.');
    if number || ident(v) == v {
        v.to_string()
    } else {
        literal(v)
    }
}

fn with(options: &[(String, String)]) -> String {
    if options.is_empty() {
        return String::new();
    }
    format!(
        " WITH ({})",
        options
            .iter()
            .map(|(k, v)| format!("{} = {}", ident(k), option_value(v)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// An index as `CREATE INDEX` writes it.
pub fn index_sql(t: &Table, ix: &Index) -> String {
    let parts = (0..ix.columns.len())
        .map(|k| {
            let mut p = match &ix.exprs[k] {
                Some(e) => format!("({})", e.sql),
                None => ident(&t.columns[ix.columns[k]].name),
            };
            if let Some(o) = &ix.orderings[k] {
                p.push_str(&format!(" USING {}", ident(o)));
            }
            if let Some(o) = &ix.opclasses[k] {
                p.push_str(&format!(" {}", ident(o)));
            }
            p
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {}INDEX {} ON {}{} ({parts}){}{}",
        if ix.unique { "UNIQUE " } else { "" },
        // (An index is in its table's schema: CREATE INDEX takes none.)
        ident(crate::schemas::plain(&ix.name)),
        ident(&t.name),
        ix.method
            .as_deref()
            .map_or(String::new(), |m| format!(" USING {}", ident(m))),
        with(&ix.options),
        ix.predicate
            .as_ref()
            .map_or(String::new(), |p| format!(" WHERE {}", p.sql))
    )
}

fn fk_action(what: &str, a: FkAction) -> String {
    if a == FkAction::NoAction {
        String::new()
    } else {
        format!(" ON {what} {}", a.sql())
    }
}

/// What a table is, for the statement that makes it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Plain,
    Partition,
    Memory,
    Chunks,
    Collection,
    Stream,
    Queue,
    /// A queue's dead letters: its `CREATE QUEUE` makes them.
    DeadLetters,
    /// A materialized view (§M17 TS5).
    Materialized,
}

fn shape(t: &Table) -> Shape {
    if t.partition_of.is_some() {
        Shape::Partition
    } else if t.materialized.is_some() {
        Shape::Materialized
    } else if t.memory.is_some() {
        Shape::Memory
    } else if t.chunks.is_some() {
        Shape::Chunks
    } else if t.collection {
        Shape::Collection
    } else if crate::queue::is_queue(t) {
        Shape::Queue
    } else if t.stream.as_ref().is_some_and(|s| s.queue.is_some()) {
        Shape::DeadLetters
    } else if crate::stream::is_stream(t) {
        Shape::Stream
    } else {
        Shape::Plain
    }
}

/// The memory store's own columns and indexes (`crate::memory::create`):
/// the first 14 columns and three indexes.
pub(crate) const MEMORY_COLUMNS: usize = 14;
fn memory_index(t: &Table, ix: &Index) -> bool {
    ["subject", "embedding", "content"]
        .iter()
        .any(|s| ix.name == format!("{}_{s}", t.name))
}

/// Whether column `c` is one the table's making statement makes (a
/// partition's are its parent's).
fn made_column(t: &Table, c: usize) -> bool {
    match shape(t) {
        Shape::Plain => true,
        Shape::Partition => true,
        Shape::Memory => c < MEMORY_COLUMNS,
        Shape::Chunks => crate::chunk_tables::derives(t, c),
        Shape::Collection => c < 2,
        Shape::Stream | Shape::Queue | Shape::DeadLetters | Shape::Materialized => true,
    }
}

/// Every definition of the database `txn` reads, in an order that
/// replays.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Definition>> {
    let tables = catalog::tables(txn)?;
    let mut out = Vec::new();
    let schemas = crate::schemas::all(txn)?;
    let mut def = |kind: &'static str, name: &str, table: Option<&str>, sql: String| {
        out.push(Definition {
            kind,
            name: name.to_string(),
            table: table.map(str::to_string),
            sql,
        });
    };

    // Schemas first: the rest is in them.  (Their owner is not said, as a
    // table's is not: who runs the statements is.)
    for s in &schemas {
        def(
            "schema",
            &s.name,
            None,
            format!("CREATE SCHEMA {}", ident(&s.name)),
        );
    }

    // Models: the columns and stores that use them come after.
    for m in crate::models::all(txn)? {
        let mut options = m.options.0.clone();
        for (k, v) in [
            ("secret", &m.secret),
            ("query_prefix", &m.query_prefix),
            ("document_prefix", &m.document_prefix),
        ] {
            if let Some(v) = v {
                options.push((k.to_string(), v.clone()));
            }
        }
        for k in crate::models::LIMITS {
            let n = m.limits.get(k);
            if n != 0 {
                options.push((k.to_string(), n.to_string()));
            }
        }
        def(
            "model",
            &m.name,
            None,
            format!(
                "CREATE MODEL {} USING {}{}",
                ident(&m.name),
                ident(&m.provider),
                with(&options)
            ),
        );
    }

    // Sequences (before the tables whose defaults call them; `OWNED BY`
    // after them) — an identity column's is the column's.
    let sequences = crate::sequences::all(txn)?;
    let identities: HashMap<String, String> = sequences
        .iter()
        .filter(|s| {
            tables.iter().any(|t| {
                t.columns
                    .iter()
                    .any(|c| c.identity.as_ref().is_some_and(|i| i.sequence == s.name))
            })
        })
        .map(|s| (s.name.clone(), crate::sequences::options_sql(s)))
        .collect();
    for s in &sequences {
        if !identities.contains_key(&s.name) {
            def("sequence", &s.name, None, crate::sequences::definition(s));
        }
    }

    // Types: enums, then what types were taught.
    for e in crate::enums::all(txn)? {
        let labels = e
            .labels
            .iter()
            .map(|(_, l)| literal(l))
            .collect::<Vec<_>>()
            .join(", ");
        def(
            "type",
            &e.name,
            None,
            format!("CREATE TYPE {} AS ENUM ({labels})", ident(&e.name)),
        );
    }
    for t in crate::composites::in_order(txn)? {
        def("type", &t.name, None, crate::composites::definition(&t));
        if let Some(c) = &t.comment {
            def(
                "type comment",
                &t.name,
                None,
                format!("COMMENT ON TYPE {} IS {}", ident(&t.name), literal(c)),
            );
        }
    }
    for t in crate::usertypes::in_order(txn)? {
        def("domain", &t.name, None, crate::usertypes::definition(&t));
        if let Some(c) = &t.comment {
            def(
                "domain comment",
                &t.name,
                None,
                format!("COMMENT ON DOMAIN {} IS {}", ident(&t.name), literal(c)),
            );
        }
    }
    for o in catalog::orderings(txn)? {
        def(
            "ordering",
            &o.name,
            None,
            format!(
                "ALTER TYPE {} ADD ORDERING {} BY {}",
                ident(&o.type_name),
                ident(&o.name),
                o.mapping
            ),
        );
    }
    for o in catalog::operators(txn)? {
        def(
            "operator",
            &o.symbol,
            None,
            format!(
                "ALTER TYPE {} ADD OPERATOR {} ({}, {}) AS {}",
                ident(&o.left),
                o.symbol,
                o.left,
                o.right,
                ident(&o.function)
            ),
        );
    }
    for c in catalog::casts(txn)? {
        def(
            "cast",
            &format!("{} to {}", c.from, c.to),
            None,
            format!(
                "ALTER TYPE {} ADD CAST TO {} AS {} {}",
                ident(&c.from),
                c.to,
                ident(&c.function),
                c.context.sql().to_ascii_uppercase()
            ),
        );
    }

    // Tables: ordinary ones (with partitioned ones), then partitions,
    // memory stores and chunk tables (each after its source).
    let by_shape = |s: Shape| tables.iter().filter(move |t| shape(t) == s);
    for t in by_shape(Shape::Plain) {
        let mut parts: Vec<String> = t
            .columns
            .iter()
            .map(|c| column_sql_with(c, &identities))
            .collect();
        for c in catalog::constraints(std::slice::from_ref(t)) {
            // (A check not validated is made after, as it was.)
            if matches!(c.kind, catalog::ConstraintKind::ForeignKey(_)) || !c.validated {
                continue;
            }
            parts.push(format!("CONSTRAINT {} {}", ident(&c.name), c.definition));
        }
        let mut sql = format!("CREATE TABLE {} ({})", ident(&t.name), parts.join(", "));
        if let Some(spec) = &t.partition_by {
            let kind = match spec.kind {
                crate::partition::Kind::Range => "RANGE",
                crate::partition::Kind::List => "LIST",
                crate::partition::Kind::Hash => "HASH",
            };
            sql.push_str(&format!(
                " PARTITION BY {kind} ({})",
                list(t, &spec.columns)
            ));
            match &t.every {
                Some(crate::types::Value::Interval(i)) => {
                    sql.push_str(&format!(" EVERY (interval {})", literal(&i.to_string())));
                }
                Some(v) => sql.push_str(&format!(" EVERY ({})", v.render())),
                None => {}
            }
        }
        if t.storage != crate::storage::ROW && t.storage != crate::column_store::ROW_COLUMN {
            sql.push_str(&with(&[("storage".into(), t.storage.clone())]));
        }
        def("table", &t.name, Some(&t.name), sql);
    }
    for t in by_shape(Shape::Partition) {
        let (parent, bound) = t.partition_of.as_ref().expect("a partition");
        let mut sql = format!(
            "CREATE TABLE {} PARTITION OF {} {}",
            ident(&t.name),
            ident(parent),
            bound.render()
        );
        if t.storage != crate::storage::ROW && t.storage != crate::column_store::ROW_COLUMN {
            sql.push_str(&with(&[("storage".into(), t.storage.clone())]));
        }
        def("partition", &t.name, Some(&t.name), sql);
    }
    for t in by_shape(Shape::Memory) {
        let spec = t.memory.as_ref().expect("a memory store");
        let mut options = Vec::new();
        if spec.merge != crate::memory::DEFAULT_MERGE {
            options.push(("merge".to_string(), spec.merge.to_string()));
        }
        let content = format!("{}_content", t.name);
        if let Some(a) = t
            .indexes
            .iter()
            .find(|ix| ix.name == content)
            .and_then(|ix| ix.options.iter().find(|(k, _)| k == "analyzer"))
            .filter(|(_, a)| a != crate::text::DEFAULT)
        {
            options.push(a.clone());
        }
        if let Some(a) = spec
            .analyzer
            .as_ref()
            .filter(|a| *a != crate::text::DEFAULT)
        {
            options.push(("analyzer".to_string(), a.clone()));
        }
        if t.storage == crate::sealed::SEALED {
            options.push(("sealed".to_string(), "true".to_string()));
        }
        def(
            "memory store",
            &t.name,
            Some(&t.name),
            format!(
                "CREATE MEMORY STORE {} USING {}{}",
                ident(&t.name),
                ident(&spec.model),
                with(&options)
            ),
        );
    }
    for t in by_shape(Shape::Chunks) {
        let spec = t.chunks.as_ref().expect("a chunk table");
        let Some(fk) = t.foreign_keys.iter().find(|f| f.name == spec.fk) else {
            continue;
        };
        let column = tables
            .iter()
            .find(|s| s.name == fk.table)
            .and_then(|s| s.columns.get(spec.column))
            .map_or(String::new(), |c| ident(&c.name));
        let mut sql = format!(
            "CREATE TABLE {} CHUNKS OF {} ({column}) BY {} SIZE {}",
            ident(&t.name),
            ident(&fk.table),
            ident(&spec.by),
            spec.size
        );
        if spec.overlap != 0 {
            sql.push_str(&format!(" OVERLAP {}", spec.overlap));
        }
        if let Some(m) = &spec.model {
            sql.push_str(&format!(" USING {}", ident(m)));
        }
        def("chunk table", &t.name, Some(&t.name), sql);
    }
    for t in by_shape(Shape::Collection) {
        let mut options = Vec::new();
        if let Some(schema) = crate::collection::schema(t) {
            options.push(("schema".to_string(), schema));
        }
        if t.storage != crate::storage::ROW && t.storage != crate::column_store::ROW_COLUMN {
            options.push(("storage".to_string(), t.storage.clone()));
        }
        if t.engine != catalog::TableEngine::BTree {
            options.push(("engine".to_string(), t.engine.name().to_string()));
        }
        def(
            "collection",
            &t.name,
            Some(&t.name),
            format!("CREATE COLLECTION {}{}", ident(&t.name), with(&options)),
        );
    }
    for t in by_shape(Shape::Stream) {
        let spec = t.stream.clone().unwrap_or_default();
        if let Some(source) = spec.source {
            // A changefeed: its table's, its options.
            let Some(s) = tables.iter().find(|s| s.id == source) else {
                continue;
            };
            let mut options = Vec::new();
            if let Some(f) = s.changefeeds.iter().find(|f| f.id == t.id)
                && f.before
            {
                options.push(("before".to_string(), "true".to_string()));
            }
            if let Some(r) = spec.retention {
                options.push(("retention".to_string(), r.to_string()));
            }
            if let Some(n) = spec.max_entries {
                options.push(("max_entries".to_string(), n.to_string()));
            }
            if t.engine != catalog::TableEngine::BTree {
                options.push(("engine".to_string(), t.engine.name().to_string()));
            }
            def(
                "changefeed",
                &t.name,
                Some(&t.name),
                format!(
                    "CREATE CHANGEFEED {} ON {}{}",
                    ident(&t.name),
                    ident(&s.name),
                    with(&options)
                ),
            );
            continue;
        }
        // Its columns after seq and time, its constraints but the key.
        let mut parts: Vec<String> = t.columns[2..]
            .iter()
            .map(|c| column_sql_with(c, &identities))
            .collect();
        for c in catalog::constraints(std::slice::from_ref(t)) {
            if matches!(
                c.kind,
                catalog::ConstraintKind::ForeignKey(_) | catalog::ConstraintKind::PrimaryKey
            ) || !c.validated
            {
                continue;
            }
            parts.push(format!("CONSTRAINT {} {}", ident(&c.name), c.definition));
        }
        let mut options = Vec::new();
        if let Some(r) = spec.retention {
            options.push(("retention".to_string(), r.to_string()));
        }
        if let Some(n) = spec.max_entries {
            options.push(("max_entries".to_string(), n.to_string()));
        }
        if t.engine != catalog::TableEngine::BTree {
            options.push(("engine".to_string(), t.engine.name().to_string()));
        }
        def(
            "stream",
            &t.name,
            Some(&t.name),
            format!(
                "CREATE STREAM {} ({}){}",
                ident(&t.name),
                parts.join(", "),
                with(&options)
            ),
        );
    }
    for t in by_shape(Shape::Queue) {
        let Some(spec) = &t.queue else { continue };
        // Its columns after its own, its constraints but the key.
        let mut parts: Vec<String> = t.columns[crate::queue::OWN.len()..]
            .iter()
            .map(|c| column_sql_with(c, &identities))
            .collect();
        for c in catalog::constraints(std::slice::from_ref(t)) {
            if matches!(
                c.kind,
                catalog::ConstraintKind::ForeignKey(_) | catalog::ConstraintKind::PrimaryKey
            ) || !c.validated
            {
                continue;
            }
            parts.push(format!("CONSTRAINT {} {}", ident(&c.name), c.definition));
        }
        let base = crate::queue::defaults();
        let mut options = Vec::new();
        for (k, v, d) in [
            ("lease", spec.lease, base.lease),
            ("backoff", spec.backoff, base.backoff),
            ("max_backoff", spec.max_backoff, base.max_backoff),
        ] {
            if v != d {
                options.push((k.to_string(), v.to_string()));
            }
        }
        if spec.max_attempts != base.max_attempts {
            options.push(("max_attempts".to_string(), spec.max_attempts.to_string()));
        }
        if let Some(dead) = tables.iter().find(|d| d.id == spec.dead)
            && dead.name != format!("{}_dead", t.name)
        {
            options.push((
                "dead_letter".to_string(),
                match dead.name.contains(crate::schemas::SEPARATOR) {
                    // (With its schema, or as it is.)
                    true => ident(&dead.name),
                    false => dead.name.clone(),
                },
            ));
        }
        if t.engine != catalog::TableEngine::BTree {
            options.push(("engine".to_string(), t.engine.name().to_string()));
        }
        def(
            "queue",
            &t.name,
            Some(&t.name),
            format!(
                "CREATE QUEUE {} ({}){}",
                ident(&t.name),
                parts.join(", "),
                with(&options)
            ),
        );
    }
    // Views and materialized views, after the tables they read, each
    // after those of them it reads.
    for v in in_order(txn, by_shape(Shape::Materialized))? {
        let (t, m) = match &v {
            Reading::View(v) => {
                let mut options = Vec::new();
                for (on, name) in [
                    (v.invoker, "security_invoker"),
                    (v.barrier, "security_barrier"),
                ] {
                    if on {
                        options.push((name.to_string(), "true".to_string()));
                    }
                }
                let columns: Vec<String> = v.columns.iter().map(|(c, _)| ident(c)).collect();
                def(
                    "view",
                    &v.name,
                    Some(&v.name),
                    format!(
                        "CREATE VIEW {} ({}){} AS {}{}",
                        ident(&v.name),
                        columns.join(", "),
                        with(&options),
                        crate::views::definition(txn, v)?,
                        match v.check {
                            None => "",
                            Some(crate::views::Check::Local) => " WITH LOCAL CHECK OPTION",
                            Some(crate::views::Check::Cascaded) => " WITH CASCADED CHECK OPTION",
                        }
                    ),
                );
                if let Some(c) = &v.comment {
                    def(
                        "comment",
                        &v.name,
                        Some(&v.name),
                        format!("COMMENT ON VIEW {} IS {}", ident(&v.name), literal(c)),
                    );
                }
                continue;
            }
            Reading::Materialized(t) => match &t.materialized {
                Some(m) => (t, m),
                None => continue,
            },
        };
        let mut options = Vec::new();
        if let Some(c) = &m.continuous {
            options.push(("continuous".to_string(), "true".to_string()));
            if !c.realtime {
                options.push(("realtime".to_string(), "false".to_string()));
            }
        }
        if t.storage != crate::storage::ROW {
            options.push(("storage".to_string(), t.storage.clone()));
        }
        if t.engine != catalog::TableEngine::BTree {
            options.push(("engine".to_string(), t.engine.name().to_string()));
        }
        let columns: Vec<String> = t.columns.iter().map(|c| ident(&c.name)).collect();
        def(
            "materialized view",
            &t.name,
            Some(&t.name),
            format!(
                "CREATE MATERIALIZED VIEW {} ({}){} AS {}",
                ident(&t.name),
                columns.join(", "),
                with(&options),
                m.query
            ),
        );
    }
    // The checks not validated of the tables above.
    for t in tables
        .iter()
        .filter(|t| matches!(shape(t), Shape::Plain | Shape::Stream | Shape::Queue))
    {
        for c in catalog::constraints(std::slice::from_ref(t)) {
            if matches!(c.kind, catalog::ConstraintKind::Check(_)) && !c.validated {
                def(
                    "constraint",
                    &c.name,
                    Some(&t.name),
                    format!(
                        "ALTER TABLE {} ADD CONSTRAINT {} {}",
                        ident(&t.name),
                        ident(&c.name),
                        c.definition
                    ),
                );
            }
        }
    }
    // What a memory store, chunk table or collection has beyond what its
    // statement made: columns, unique constraints, checks.
    for t in tables
        .iter()
        .filter(|t| matches!(shape(t), Shape::Memory | Shape::Chunks | Shape::Collection))
    {
        for (c, col) in t.columns.iter().enumerate() {
            if !made_column(t, c) {
                def(
                    "column",
                    &col.name,
                    Some(&t.name),
                    format!(
                        "ALTER TABLE {} ADD COLUMN {}",
                        ident(&t.name),
                        column_sql_with(col, &identities)
                    ),
                );
            }
        }
        for c in catalog::constraints(std::slice::from_ref(t)) {
            // A collection's own checks are its statement's.
            let own = shape(t) == Shape::Collection
                && [
                    "doc_object",
                    "id_not_array",
                    crate::collection::SCHEMA_CHECK,
                ]
                .contains(&c.name.as_str());
            if !own
                && matches!(
                    c.kind,
                    catalog::ConstraintKind::Unique(_) | catalog::ConstraintKind::Check(_)
                )
            {
                def(
                    "constraint",
                    &c.name,
                    Some(&t.name),
                    format!(
                        "ALTER TABLE {} ADD CONSTRAINT {} {}",
                        ident(&t.name),
                        ident(&c.name),
                        c.definition
                    ),
                );
            }
        }
    }

    // Indexes (a partitioned table's reach its partitions), statistics.
    for t in tables.iter().filter(|t| shape(t) != Shape::Partition) {
        for (i, ix) in t.indexes.iter().enumerate() {
            let own = match shape(t) {
                Shape::Plain | Shape::Queue => t.is_unique_constraint(i),
                Shape::Memory => memory_index(t, ix),
                _ => false,
            };
            let own = own || (shape(t) == Shape::Queue && ix.name == format!("{}_ready", t.name));
            if !own && !t.is_unique_constraint(i) {
                def("index", &ix.name, Some(&t.name), index_sql(t, ix));
            }
        }
        for st in &t.statistics {
            def(
                "statistics",
                &st.name,
                Some(&t.name),
                format!(
                    "CREATE STATISTICS {} ON {} FROM {}",
                    ident(&st.name),
                    list(t, &st.columns),
                    ident(&t.name)
                ),
            );
        }
    }

    // Foreign keys, after every table (a partition has its parent's; a
    // chunk table's to its documents is its statement's).
    for t in tables.iter().filter(|t| shape(t) != Shape::Partition) {
        for fk in &t.foreign_keys {
            if t.chunks.as_ref().is_some_and(|s| s.fk == fk.name) {
                continue;
            }
            let Some(parent) = tables.iter().find(|p| p.name == fk.table) else {
                continue;
            };
            def(
                "foreign key",
                &fk.name,
                Some(&t.name),
                format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}){}{}{}",
                    ident(&t.name),
                    ident(&fk.name),
                    list(t, &fk.columns),
                    ident(&parent.name),
                    list(parent, &fk.ref_columns),
                    fk_action("UPDATE", fk.on_update),
                    fk_action("DELETE", fk.on_delete),
                    fk.attributes(),
                ),
            );
        }
    }

    // The sequences columns own (an identity column's is its own).
    for s in &sequences {
        if let Some((t, c)) = &s.owned_by
            && !identities.contains_key(&s.name)
        {
            def(
                "owned by",
                &s.name,
                Some(t),
                format!(
                    "ALTER SEQUENCE {} OWNED BY {}.{}",
                    ident(&s.name),
                    ident(t),
                    ident(c)
                ),
            );
        }
    }

    // Property graphs, over the tables (every default spelled out).
    for g in crate::graphs::all(txn)? {
        def(
            "property graph",
            &g.name,
            None,
            crate::graphs::definition(&g),
        );
    }

    // Comments, then each table's settings.
    for t in &tables {
        if let Some(c) = &t.comment {
            def(
                "comment",
                &t.name,
                Some(&t.name),
                format!("COMMENT ON TABLE {} IS {}", ident(&t.name), literal(c)),
            );
        }
        if shape(t) == Shape::Partition {
            continue;
        }
        for col in &t.columns {
            if let Some(c) = &col.comment {
                def(
                    "comment",
                    &format!("{}.{}", t.name, col.name),
                    Some(&t.name),
                    format!(
                        "COMMENT ON COLUMN {}.{} IS {}",
                        ident(&t.name),
                        ident(&col.name),
                        literal(c)
                    ),
                );
            }
        }
    }
    for t in tables.iter().filter(|t| shape(t) != Shape::Partition) {
        let alter = |what: String| format!("ALTER TABLE {} {what}", ident(&t.name));
        if t.storage == crate::column_store::ROW_COLUMN {
            let cols = if t.columnar.is_empty() {
                String::new()
            } else {
                format!(" ({})", list(t, &t.columnar))
            };
            def(
                "storage",
                &t.name,
                Some(&t.name),
                alter(format!("SET STORAGE row, column{cols}")),
            );
        }
        if let Some(keep) = &t.retention {
            def(
                "storage",
                &t.name,
                Some(&t.name),
                alter(format!(
                    "SET RETENTION (interval {})",
                    literal(&keep.to_string())
                )),
            );
        }
        if let Some((storage, after)) = &t.storage_policy {
            def(
                "storage",
                &t.name,
                Some(&t.name),
                alter(format!(
                    "SET STORAGE POLICY ({} AFTER interval {})",
                    storage.split(',').map(ident).collect::<Vec<_>>().join(", "),
                    literal(&after.to_string())
                )),
            );
        }
        let memory = shape(t) == Shape::Memory;
        let (expiry, subject) = if memory {
            (
                t.column("expires_at"),
                t.column("subject").into_iter().collect(),
            )
        } else {
            (None, Vec::new())
        };
        if t.expiry != expiry {
            def(
                "expiry",
                &t.name,
                Some(&t.name),
                alter(match t.expiry {
                    Some(c) => format!("SET EXPIRY ({})", ident(&t.columns[c].name)),
                    None => "DROP EXPIRY".into(),
                }),
            );
        }
        if t.subject != subject {
            def(
                "subject",
                &t.name,
                Some(&t.name),
                alter(if t.subject.is_empty() {
                    "DROP SUBJECT".into()
                } else {
                    format!("SET SUBJECT ({})", list(t, &t.subject))
                }),
            );
        }
        if t.row_security {
            def(
                "row security",
                &t.name,
                Some(&t.name),
                alter("ENABLE ROW LEVEL SECURITY".into()),
            );
        }
        if t.force_row_security {
            def(
                "row security",
                &t.name,
                Some(&t.name),
                alter("FORCE ROW LEVEL SECURITY".into()),
            );
        }
    }
    for p in crate::policies::all(txn)? {
        let mut sql = format!("CREATE POLICY {} ON {}", ident(&p.name), ident(&p.table));
        if !p.permissive {
            sql.push_str(" AS RESTRICTIVE");
        }
        if p.command != crate::policies::Command::All {
            sql.push_str(&format!(" FOR {}", p.command.word()));
        }
        if !(p.roles.len() == 1 && p.roles[0] == "public") {
            sql.push_str(&format!(
                " TO {}",
                p.roles
                    .iter()
                    .map(|r| ident(r))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(u) = &p.using {
            sql.push_str(&format!(" USING ({u})"));
        }
        if let Some(c) = &p.check {
            sql.push_str(&format!(" WITH CHECK ({c})"));
        }
        def("policy", &p.name, Some(&p.table), sql);
    }
    let mut out = with_routines(out, crate::routines::all(txn)?)?;
    // Last what runs by itself: nothing above is to run it.
    let mut def = |kind: &'static str, name: &str, table: Option<&str>, sql: String| {
        out.push(Definition {
            kind,
            name: name.to_string(),
            table: table.map(str::to_string),
            sql,
        });
    };
    // (After the function its rule may name.)
    for t in catalog::tables(txn)? {
        if let Some(rule) = &t.sync_conflict {
            let rule = literal(&crate::sync::rule_text(rule));
            let sql = format!(
                "ALTER TABLE {} SET (sync_conflict = {rule})",
                ident(&t.name)
            );
            def("sync", &t.name, Some(&t.name), sql);
        }
    }
    for g in crate::triggers::all(txn)? {
        let (name, table) = (ident(&g.name), ident(&g.table));
        let mut of = |kind, sql| def(kind, &g.name, Some(&g.table), sql);
        of("trigger", g.definition(txn, false)?);
        if !g.enabled {
            let sql = format!("ALTER TABLE {table} DISABLE TRIGGER {name}");
            of("trigger state", sql);
        }
        if let Some(c) = &g.comment {
            let c = literal(c);
            of(
                "trigger comment",
                format!("COMMENT ON TRIGGER {name} ON {table} IS {c}"),
            );
        }
    }
    for g in crate::triggers::events::all(txn)?.iter() {
        let name = ident(&g.name);
        def("event trigger", &g.name, None, g.definition(txn)?);
        if !g.enabled {
            let sql = format!("ALTER EVENT TRIGGER {name} DISABLE");
            def("event trigger state", &g.name, None, sql);
        }
        if let Some(c) = &g.comment {
            let sql = format!("COMMENT ON EVENT TRIGGER {name} IS {}", literal(c));
            def("event trigger comment", &g.name, None, sql);
        }
    }
    let who = crate::access::current();
    for s in crate::schedules::here(txn)? {
        let name = ident(&s.name);
        def("schedule", &s.name, None, s.definition());
        // (Whose rights it runs with is not to change by a dump read back:
        // said where it is not the reader's.)
        if s.owner != who.user {
            let sql = format!("ALTER SCHEDULE {name} OWNER TO {}", ident(&s.owner));
            def("schedule owner", &s.name, None, sql);
        }
        if !s.enabled {
            let sql = format!("ALTER SCHEDULE {name} DISABLE");
            def("schedule state", &s.name, None, sql);
        }
        if let Some(c) = &s.comment {
            let sql = format!("COMMENT ON SCHEDULE {name} IS {}", literal(c));
            def("schedule comment", &s.name, None, sql);
        }
    }
    Ok(out)
}

/// What comes before the routines' definitions.
pub(crate) const BODIES_UNSEEN: &str = "SET check_function_bodies = off";

/// Whether `sql` has `name`'s last part as a word of its own (`called`:
/// before a parenthesis).
fn mentions(sql: &str, name: &str, called: bool) -> bool {
    use crate::lexer::Token;
    let plain = crate::schemas::plain(name);
    let Ok(toks) = crate::lexer::tokenize_spans(sql) else {
        return true;
    };
    (0..toks.len()).any(|i| {
        matches!(&toks[i].0, Token::Word(w) | Token::Quoted(w) if w == plain)
            && (!called || matches!(toks.get(i + 1).map(|t| &t.0), Some(Token::Op("("))))
    })
}

/// `defs` with the routines among them: each after the types it takes and
/// what its body of SQL itself names, and before what calls it — last, if
/// nothing does.  A body given as a string holds nothing: it is not looked
/// at as it is made (the setting before them all; as `pg_dump` does), for
/// it may name what the path of another session finds.
fn with_routines(
    defs: Vec<Definition>,
    routines: Vec<crate::routines::Routine>,
) -> Result<Vec<Definition>> {
    if routines.is_empty() {
        return Ok(defs);
    }
    struct Sorting {
        /// The definitions, those given and then the routines'.
        defs: Vec<Option<Definition>>,
        /// What each needs before it.
        needs: Vec<Vec<usize>>,
        out: Vec<Definition>,
    }
    impl Sorting {
        /// Places `i` after what it needs, but what waits for it.
        fn place(&mut self, i: usize) {
            let Some(d) = self.defs[i].take() else {
                return;
            };
            for n in std::mem::take(&mut self.needs[i]) {
                self.place(n);
            }
            self.out.push(d);
        }
    }
    let given = defs.len();
    // What a definition makes that a routine may name.
    let made = |d: &Definition| match d.kind {
        "type" | "domain" | "schema" | "model" | "property graph" | "sequence" => {
            Some(d.name.clone())
        }
        "comment" | "type comment" | "domain comment" | "policy" | "row security" | "storage"
        | "expiry" | "subject" | "foreign key" | "statistics" => None,
        _ => d.table.clone(),
    };
    let made: Vec<Option<String>> = defs.iter().map(made).collect();
    let mut needs: Vec<Vec<usize>> = Vec::with_capacity(given + routines.len());
    for d in &defs {
        let calls = |r: &crate::routines::Routine| mentions(&d.sql, &r.name, true);
        needs.push(
            (routines.iter().enumerate())
                .filter(|(_, r)| calls(r))
                .map(|(i, _)| given + i)
                .collect(),
        );
    }
    let mut all = defs;
    for r in &routines {
        let head = format!("{} {}", r.arguments(true), r.result().unwrap_or_default());
        let body = if r.atomic { r.body.as_str() } else { "" };
        let named = |name: &str| {
            [body, &head].iter().any(|t| mentions(t, name, false))
                || crate::schemas::schema_of(&r.name) == name
        };
        let mut n: Vec<usize> = (0..given)
            .filter(|&i| made[i].as_deref().is_some_and(named))
            .collect();
        n.extend(
            (routines.iter().enumerate())
                .filter(|(_, o)| o.object() != r.object() && mentions(body, &o.name, true))
                .map(|(i, _)| given + i),
        );
        needs.push(n);
        all.push(Definition {
            kind: r.kind.word(),
            name: r.identity(),
            table: None,
            sql: r.definition(),
        });
    }
    let mut s = Sorting {
        out: Vec::with_capacity(all.len() + 1),
        defs: all.into_iter().map(Some).collect(),
        needs,
    };
    s.out.push(Definition {
        kind: "setting",
        name: crate::routines::CHECK_BODIES.into(),
        table: None,
        sql: BODIES_UNSEEN.into(),
    });
    for i in 0..s.defs.len() {
        s.place(i);
    }
    let mut out = s.out;
    for r in &routines {
        if !r.enabled {
            out.push(Definition {
                kind: "routine state",
                name: r.identity(),
                table: None,
                sql: format!(
                    "ALTER {} {} DISABLE",
                    r.kind.word().to_uppercase(),
                    r.identity()
                ),
            });
        }
        if let Some(c) = &r.comment {
            out.push(Definition {
                kind: "routine comment",
                name: r.identity(),
                table: None,
                sql: format!(
                    "COMMENT ON {} {} IS {}",
                    r.kind.word().to_uppercase(),
                    r.identity(),
                    literal(c)
                ),
            });
        }
    }
    Ok(out)
}

/// The definitions as one script: each statement and its `;`, a line
/// each — what `nucleus dump --schema` prints.
pub fn script(defs: &[Definition]) -> String {
    defs.iter().map(|d| format!("{};\n", d.sql)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_quoted_when_they_must_be() {
        assert_eq!(ident("orders"), "orders");
        assert_eq!(ident("order_2"), "order_2");
        assert_eq!(ident("Orders"), "\"Orders\"");
        assert_eq!(ident("select"), "\"select\"");
        assert_eq!(ident("a b"), "\"a b\"");
        assert_eq!(ident("x\"y"), "\"x\"\"y\"");
        assert_eq!(ident("2x"), "\"2x\"");
        assert_eq!(literal("it's"), "'it''s'");
    }
}
