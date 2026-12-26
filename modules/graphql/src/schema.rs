// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The GraphQL schema of a database, made from its catalog (PLAN.md
//! §M16.6b G1): an object type per table, its columns as fields, its
//! foreign keys as relations both ways; a root field per table, and one
//! by primary key; filters, orderings and comparison inputs.  Names
//! follow Hasura's, which front-end developers know: `posts`,
//! `posts_by_pk`, `posts_bool_exp`, `Int_comparison_exp`, `order_by`.

use std::collections::{BTreeMap, BTreeSet};

/// A table as the catalog describes it.
#[derive(Clone, Debug, Default)]
pub struct TableInfo {
    /// Its name.
    pub name: String,
    /// Its comment.
    pub comment: Option<String>,
    /// Its columns, in order.
    pub columns: Vec<ColumnInfo>,
    /// Its primary key's columns.
    pub primary_key: Vec<String>,
    /// Its foreign keys.
    pub foreign_keys: Vec<ForeignKeyInfo>,
    /// The names of its primary key and unique constraints (an insert's
    /// `on_conflict`).
    pub constraints: Vec<String>,
}

/// A column as the catalog describes it.
#[derive(Clone, Debug, Default)]
pub struct ColumnInfo {
    /// Its name.
    pub name: String,
    /// Its type, as SQL names it (`integer`, `text[]`, `numeric(10,2)`).
    pub sql_type: String,
    /// Whether it may be null.
    pub nullable: bool,
    /// Its comment.
    pub comment: Option<String>,
}

/// A foreign key as the catalog describes it.
#[derive(Clone, Debug, Default)]
pub struct ForeignKeyInfo {
    /// The referencing columns.
    pub columns: Vec<String>,
    /// The referenced table.
    pub table: String,
    /// The referenced columns.
    pub referenced: Vec<String>,
    /// `NOT VALID`: an older row's referenced row may be missing.
    pub unvalidated: bool,
}

/// A scalar type of the schema.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scalar {
    /// GraphQL's `Int` (32 bits): `smallint`, `integer`.
    Int,
    /// `Float`: `real`, `double precision`.
    Float,
    /// `String`: `text`, `varchar`, `char`.
    String,
    /// `Boolean`.
    Boolean,
    /// A scalar of the database's own, by its GraphQL name (`bigint`,
    /// `numeric`, `uuid`, `timestamptz`, `json`, …), written as SQL's
    /// JSON renders it.
    Named(std::string::String),
}

impl Scalar {
    /// Its GraphQL name.
    pub fn name(&self) -> &str {
        match self {
            Scalar::Int => "Int",
            Scalar::Float => "Float",
            Scalar::String => "String",
            Scalar::Boolean => "Boolean",
            Scalar::Named(n) => n,
        }
    }

    /// Whether `LIKE` applies.
    pub fn textual(&self) -> bool {
        matches!(self, Scalar::String)
    }

    fn of(sql_type: &str) -> (Scalar, bool) {
        let t = sql_type.trim();
        if let Some(inner) = t.strip_suffix("[]") {
            return (Scalar::of(inner).0, true);
        }
        let base = t.split('(').next().unwrap_or(t).trim().to_ascii_lowercase();
        let s = match base.as_str() {
            "smallint" | "integer" | "int" | "int2" | "int4" => Scalar::Int,
            "real" | "double precision" | "float4" | "float8" | "float" => Scalar::Float,
            "text" | "varchar" | "character varying" | "char" | "character" | "name" => {
                Scalar::String
            }
            "boolean" | "bool" => Scalar::Boolean,
            other => Scalar::Named(graphql_name(other).unwrap_or_else(|| "String".into())),
        };
        (s, false)
    }
}

/// A name GraphQL takes (`/[_A-Za-z][_0-9A-Za-z]*/`), not starting `__`:
/// `name` with spaces as `_`, or `None`.
pub fn graphql_name(name: &str) -> Option<String> {
    let n = name.replace(' ', "_");
    let mut chars = n.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
        && !n.starts_with("__");
    ok.then_some(n)
}

/// The schema.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    /// The tables GraphQL can name, by their order in the catalog.
    pub tables: Vec<Table>,
    /// Tables left out, and why (a name GraphQL cannot take).
    pub left_out: Vec<String>,
}

/// A table's object type.
#[derive(Clone, Debug)]
pub struct Table {
    /// Its name in SQL.
    pub sql: String,
    /// Its name in GraphQL: the type's, and its root field's.
    pub name: String,
    /// Its description.
    pub description: Option<String>,
    /// Its columns.
    pub columns: Vec<Column>,
    /// Its relations.
    pub relations: Vec<Relation>,
    /// Its primary key's columns (indexes into `columns`).
    pub primary_key: Vec<usize>,
    /// Its primary key and unique constraints, by name.
    pub constraints: Vec<String>,
}

/// A column's field.
#[derive(Clone, Debug)]
pub struct Column {
    /// Its name in SQL.
    pub sql: String,
    /// Its name in GraphQL.
    pub name: String,
    /// Its type in SQL.
    pub sql_type: String,
    /// Its scalar.
    pub scalar: Scalar,
    /// Whether it is a list of the scalar (an array).
    pub list: bool,
    /// Whether it may be null.
    pub nullable: bool,
    /// Its description.
    pub description: Option<String>,
}

/// A relation: a foreign key followed one way or the other.
#[derive(Clone, Debug)]
pub struct Relation {
    /// Its field's name.
    pub name: String,
    /// The table it leads to (an index into [`Schema::tables`]).
    pub table: usize,
    /// Many rows (the referencing side seen from the referenced), or one.
    pub many: bool,
    /// The columns joined: this table's, the other's (SQL names).
    pub pairs: Vec<(String, String)>,
    /// Whether the one row may be missing (a nullable foreign key).
    pub nullable: bool,
}

impl Schema {
    /// The schema of `tables`.
    pub fn new(tables: &[TableInfo]) -> Schema {
        let mut schema = Schema::default();
        let mut names = BTreeSet::new();
        let all: BTreeSet<String> = tables
            .iter()
            .filter_map(|t| graphql_name(&t.name))
            .collect();
        for t in tables {
            let Some(name) =
                graphql_name(&t.name).filter(|n| reserved(n).is_none() && !generated(n, &all))
            else {
                schema.left_out.push(t.name.clone());
                continue;
            };
            if !names.insert(name.clone()) {
                schema.left_out.push(t.name.clone());
                continue;
            }
            let columns: Vec<Column> = t
                .columns
                .iter()
                .filter_map(|c| {
                    let name = graphql_name(&c.name)?;
                    let (scalar, list) = Scalar::of(&c.sql_type);
                    Some(Column {
                        sql: c.name.clone(),
                        name,
                        sql_type: c.sql_type.clone(),
                        scalar,
                        list,
                        nullable: c.nullable,
                        description: c.comment.clone(),
                    })
                })
                .collect();
            let primary_key = t
                .primary_key
                .iter()
                .filter_map(|k| columns.iter().position(|c| &c.sql == k))
                .collect::<Vec<_>>();
            let primary_key = if primary_key.len() == t.primary_key.len() {
                primary_key
            } else {
                Vec::new()
            };
            schema.tables.push(Table {
                sql: t.name.clone(),
                name,
                description: t.comment.clone(),
                columns,
                relations: Vec::new(),
                primary_key,
                constraints: t
                    .constraints
                    .iter()
                    .filter(|c| graphql_name(c).as_deref() == Some(c.as_str()))
                    .cloned()
                    .collect(),
            });
        }
        // Relations, both ways, named apart from the columns and each
        // other.
        let index: BTreeMap<String, usize> = schema
            .tables
            .iter()
            .enumerate()
            .map(|(i, t)| (t.sql.clone(), i))
            .collect();
        let mut wanted: Vec<(usize, Vec<String>, Relation)> = Vec::new();
        for t in tables {
            let Some(&from) = index.get(&t.name) else {
                continue;
            };
            for fk in &t.foreign_keys {
                let Some(&to) = index.get(&fk.table) else {
                    continue;
                };
                let pairs: Vec<(String, String)> = fk
                    .columns
                    .iter()
                    .cloned()
                    .zip(fk.referenced.iter().cloned())
                    .collect();
                let nullable = fk.unvalidated
                    || fk.columns.iter().any(|c| {
                        t.columns
                            .iter()
                            .find(|x| &x.name == c)
                            .is_none_or(|x| x.nullable)
                    });
                let by = fk.columns.join("_");
                // One row: `author` for `author_id`, else the table's name.
                let one = match fk.columns.as_slice() {
                    [c] if c.len() > 3 && c.ends_with("_id") => {
                        vec![
                            c[..c.len() - 3].to_string(),
                            format!("{}_by_{by}", fk.table),
                        ]
                    }
                    _ => vec![fk.table.clone(), format!("{}_by_{by}", fk.table)],
                };
                wanted.push((
                    from,
                    one,
                    Relation {
                        name: String::new(),
                        table: to,
                        many: false,
                        pairs: pairs.clone(),
                        nullable,
                    },
                ));
                // Many rows: the referencing table's name.
                wanted.push((
                    to,
                    vec![t.name.clone(), format!("{}_by_{by}", t.name)],
                    Relation {
                        name: String::new(),
                        table: from,
                        many: true,
                        pairs: pairs.into_iter().map(|(a, b)| (b, a)).collect(),
                        nullable: false,
                    },
                ));
            }
        }
        for (on, candidates, mut r) in wanted {
            let table = &schema.tables[on];
            let taken = |n: &str| {
                table.columns.iter().any(|c| c.name == n)
                    || table.relations.iter().any(|x| x.name == n)
                    || n == "__typename"
            };
            let Some(name) = candidates
                .into_iter()
                .filter_map(|n| graphql_name(&n))
                .find(|n| !taken(n))
            else {
                continue;
            };
            r.name = name;
            schema.tables[on].relations.push(r);
        }
        schema
    }

    /// The table whose root field is `name`.
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.iter().find(|t| t.name == name)
    }

    /// The scalars the columns use, each once.
    pub fn scalars(&self) -> BTreeSet<Scalar> {
        let mut out: BTreeSet<Scalar> =
            [Scalar::Int, Scalar::Float, Scalar::String, Scalar::Boolean]
                .into_iter()
                .collect();
        for t in &self.tables {
            for c in &t.columns {
                out.insert(c.scalar.clone());
            }
        }
        out
    }
}

/// Why a table's name cannot be a root field: it is one of the schema's
/// own type names.
/// The names of the types made for each table: `<table>_bool_exp`, ….
pub const SUFFIXES: [&str; 10] = [
    "_bool_exp",
    "_order_by",
    "_mutation_response",
    "_insert_input",
    "_set_input",
    "_inc_input",
    "_pk_columns_input",
    "_on_conflict",
    "_constraint",
    "_update_column",
];

/// Whether `name` is a type made for another table of `all`, or for a
/// scalar (`…_comparison_exp`): such a table is left out.
fn generated(name: &str, all: &BTreeSet<String>) -> bool {
    name.ends_with("_comparison_exp")
        || SUFFIXES
            .iter()
            .any(|s| name.strip_suffix(s).is_some_and(|t| all.contains(t)))
}

fn reserved(name: &str) -> Option<&'static str> {
    const OWN: [&str; 8] = [
        "Query",
        "Mutation",
        "Subscription",
        "Int",
        "Float",
        "String",
        "Boolean",
        "order_by",
    ];
    OWN.iter().find(|n| **n == name).copied()
}

impl Column {
    /// Whether `_inc` adds to it: a number.
    pub fn numeric(&self) -> bool {
        let base = self.sql_type.split('(').next().unwrap_or("").trim();
        !self.list
            && matches!(
                base,
                "smallint"
                    | "integer"
                    | "bigint"
                    | "real"
                    | "double precision"
                    | "numeric"
                    | "decimal"
            )
    }
}

impl Table {
    /// A column by its GraphQL name.
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// A relation by its GraphQL name.
    pub fn relation(&self, name: &str) -> Option<&Relation> {
        self.relations.iter().find(|r| r.name == name)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn col(name: &str, ty: &str, nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            sql_type: ty.into(),
            nullable,
            comment: None,
        }
    }

    pub(crate) fn blog() -> Vec<TableInfo> {
        vec![
            TableInfo {
                name: "authors".into(),
                comment: Some("who writes".into()),
                columns: vec![col("id", "integer", false), col("name", "text", false)],
                primary_key: vec!["id".into()],
                foreign_keys: vec![],
                constraints: vec!["authors_pkey".into(), "authors_name_key".into()],
            },
            TableInfo {
                name: "posts".into(),
                comment: None,
                columns: vec![
                    col("id", "bigint", false),
                    col("author_id", "integer", true),
                    col("editor_id", "integer", true),
                    col("title", "text", false),
                    col("tags", "text[]", true),
                    col("score", "numeric(10,2)", true),
                    col("at", "timestamp with time zone", true),
                ],
                primary_key: vec!["id".into()],
                foreign_keys: vec![
                    ForeignKeyInfo {
                        columns: vec!["author_id".into()],
                        table: "authors".into(),
                        referenced: vec!["id".into()],
                        unvalidated: false,
                    },
                    ForeignKeyInfo {
                        columns: vec!["editor_id".into()],
                        table: "authors".into(),
                        referenced: vec!["id".into()],
                        unvalidated: false,
                    },
                ],
                constraints: vec!["posts_pkey".into(), "a bad name".into()],
            },
            TableInfo {
                name: "posts_bool_exp".into(),
                columns: vec![col("x", "integer", true)],
                ..TableInfo::default()
            },
            TableInfo {
                name: "my table".into(),
                columns: vec![col("x", "integer", true)],
                ..TableInfo::default()
            },
            TableInfo {
                name: "Query".into(),
                columns: vec![col("x", "integer", true)],
                ..TableInfo::default()
            },
            TableInfo {
                name: "9lives".into(),
                columns: vec![col("x", "integer", true)],
                ..TableInfo::default()
            },
        ]
    }

    #[test]
    fn tables_columns_and_relations() {
        let s = Schema::new(&blog());
        let names: Vec<&str> = s.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["authors", "posts", "my_table"]);
        assert_eq!(s.left_out, ["posts_bool_exp", "Query", "9lives"]);
        // Constraints an enum can name.
        assert_eq!(s.table("posts").unwrap().constraints, ["posts_pkey"]);
        let posts = s.table("posts").unwrap();
        assert!(posts.column("score").unwrap().numeric() && posts.column("id").unwrap().numeric());
        assert!(
            !posts.column("title").unwrap().numeric() && !posts.column("tags").unwrap().numeric()
        );
        let posts = s.table("posts").unwrap();
        assert_eq!(
            posts.column("id").unwrap().scalar,
            Scalar::Named("bigint".into())
        );
        assert_eq!(posts.column("title").unwrap().scalar, Scalar::String);
        let tags = posts.column("tags").unwrap();
        assert!(tags.list && tags.scalar == Scalar::String);
        assert_eq!(posts.column("score").unwrap().scalar.name(), "numeric");
        assert_eq!(
            posts.column("at").unwrap().scalar.name(),
            "timestamp_with_time_zone"
        );
        let author = posts.relation("author").unwrap();
        assert!(!author.many && author.nullable);
        assert_eq!(author.pairs, [("author_id".into(), "id".into())]);
        assert!(posts.relation("editor").is_some());
        let authors = s.table("authors").unwrap();
        assert_eq!(authors.description.as_deref(), Some("who writes"));
        // Two foreign keys from posts: the second named by its column.
        let many: Vec<&str> = authors.relations.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(many, ["posts", "posts_by_editor_id"]);
        assert!(authors.relations.iter().all(|r| r.many));
        assert_eq!(
            authors.relations[0].pairs,
            [("id".into(), "author_id".into())]
        );
        assert!(s.scalars().contains(&Scalar::Named("bigint".into())));
    }
}
