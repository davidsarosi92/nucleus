// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Mutations (PLAN.md §M16.6b G2), in Hasura's forms: `insert_<t>`,
//! `insert_<t>_one`, `update_<t>`, `update_<t>_by_pk`, `delete_<t>`,
//! `delete_<t>_by_pk`.  Each root field is **one** statement — `WITH m AS
//! (INSERT … | UPDATE … | DELETE … RETURNING *) SELECT <its JSON>` — and
//! a request's run in order in one transaction, so each sees the ones
//! before it (the specification's serial execution).  What `returning`
//! reaches through a relation is read as the statement began (a
//! data-modifying `WITH`'s rule): the rows changed are the CTE's.

use serde_json::Value as Json;

use super::{Compiler, Result, ident, literal};
use crate::compile::GraphqlError;
use crate::parse::{Field, Selection};
use crate::schema::Table;

/// What a mutation's root field does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Insert,
    InsertOne,
    Update,
    UpdateByPk,
    Delete,
    DeleteByPk,
}

impl Compiler<'_> {
    /// A mutation's root field: its statement, whose one column is its
    /// answer's JSON.
    pub(super) fn mutation_field(&mut self, fields: &[&Field]) -> Result<String> {
        let f = fields[0];
        let selection = Self::merged(fields);
        let forms = [
            ("insert_", "_one", Verb::InsertOne),
            ("insert_", "", Verb::Insert),
            ("update_", "_by_pk", Verb::UpdateByPk),
            ("update_", "", Verb::Update),
            ("delete_", "_by_pk", Verb::DeleteByPk),
            ("delete_", "", Verb::Delete),
        ];
        let found = forms.iter().find_map(|(prefix, suffix, verb)| {
            let rest = f.name.strip_prefix(prefix)?;
            let name = if suffix.is_empty() {
                rest
            } else {
                rest.strip_suffix(suffix)?
            };
            let table = self.schema.table(name)?;
            let by_pk = matches!(verb, Verb::UpdateByPk | Verb::DeleteByPk);
            (!by_pk || !table.primary_key.is_empty()).then_some((table, *verb))
        });
        let Some((table, verb)) = found else {
            return Err(GraphqlError::at(
                f,
                format!("Cannot query field \"{}\" on type \"Mutation\".", f.name),
            ));
        };
        let source = match verb {
            Verb::Insert | Verb::InsertOne => {
                let t = self.alias();
                self.insert(table, &t, f, verb == Verb::InsertOne)?
            }
            Verb::Update | Verb::UpdateByPk => self.update(table, f, verb == Verb::UpdateByPk)?,
            Verb::Delete | Verb::DeleteByPk => self.delete(table, f, verb == Verb::DeleteByPk)?,
        };
        let one = matches!(verb, Verb::InsertOne | Verb::UpdateByPk | Verb::DeleteByPk);
        self.respond(table, f, &selection, &source, one)
    }

    /// `objects` (or `object`) and `on_conflict`: an `INSERT`.
    fn insert(&mut self, table: &Table, t: &str, f: &Field, one: bool) -> Result<String> {
        let (arg, required) = if one {
            ("object", format!("{}_insert_input!", table.name))
        } else {
            ("objects", format!("[{}_insert_input!]!", table.name))
        };
        self.check_arguments(f, &[arg, "on_conflict"])?;
        let given = match f.argument(arg) {
            Some(v) => self.resolve(v)?,
            None => Json::Null,
        };
        // An input list takes one item as itself (input coercion, §3.11).
        let objects = match given {
            Json::Null => {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Field \"{}\" argument \"{arg}\" of type \"{required}\" is required, but it was not provided.",
                        f.name
                    ),
                ));
            }
            Json::Array(items) if !one => items,
            other => vec![other],
        };
        let mut present = vec![false; table.columns.len()];
        for o in &objects {
            let Json::Object(m) = o else {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Expected type \"{}_insert_input\" to be an object.",
                        table.name
                    ),
                ));
            };
            for k in m.keys() {
                let Some(i) = table.columns.iter().position(|c| &c.name == k) else {
                    return Err(GraphqlError::at(
                        f,
                        format!(
                            "Field \"{k}\" is not defined by type \"{}_insert_input\".",
                            table.name
                        ),
                    ));
                };
                present[i] = true;
            }
        }
        let conflict = match f
            .argument("on_conflict")
            .map(|v| self.resolve(v))
            .transpose()?
        {
            Some(v) if !v.is_null() => self.on_conflict(table, t, f, &v)?,
            _ => String::new(),
        };
        if objects.is_empty() {
            // Nothing to insert: no rows, nothing written.
            return Ok(format!(
                "SELECT * FROM {} {t} WHERE FALSE",
                ident(&table.sql)
            ));
        }
        // The columns any object names, in the table's order; a row that
        // names none of one takes its default.  None at all: the first
        // column, by default.
        let mut columns: Vec<usize> = (0..table.columns.len()).filter(|&i| present[i]).collect();
        if columns.is_empty() {
            columns.push(0);
        }
        let mut rows = Vec::new();
        for o in &objects {
            let Json::Object(m) = o else { continue };
            let mut values = Vec::new();
            for &i in &columns {
                let c = &table.columns[i];
                values.push(match m.get(&c.name) {
                    Some(v) => self.typed(f, &c.sql_type, v)?,
                    None => "DEFAULT".into(),
                });
            }
            rows.push(format!("({})", values.join(", ")));
        }
        let names: Vec<String> = columns
            .iter()
            .map(|&i| ident(&table.columns[i].sql))
            .collect();
        let mut sql = format!(
            "INSERT INTO {} AS {t} ({}) VALUES {}",
            ident(&table.sql),
            names.join(", "),
            rows.join(", ")
        );
        sql.push_str(&conflict);
        sql.push_str(" RETURNING *");
        Ok(sql)
    }

    /// `on_conflict: {constraint, update_columns, where}`.
    fn on_conflict(&mut self, table: &Table, t: &str, f: &Field, v: &Json) -> Result<String> {
        let ty = format!("{}_on_conflict", table.name);
        let Json::Object(m) = v else {
            return Err(GraphqlError::at(
                f,
                format!("Expected type \"{ty}\" to be an object."),
            ));
        };
        for k in m.keys() {
            if !["constraint", "update_columns", "where"].contains(&k.as_str()) {
                return Err(GraphqlError::at(
                    f,
                    format!("Field \"{k}\" is not defined by type \"{ty}\"."),
                ));
            }
        }
        let constraint = match m.get("constraint") {
            Some(Json::String(c)) if table.constraints.contains(c) => c.clone(),
            Some(other) => {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Value {other} does not exist in \"{}_constraint\" enum.",
                        table.name
                    ),
                ));
            }
            None => {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Field \"{ty}.constraint\" of required type \"{}_constraint!\" was not provided.",
                        table.name
                    ),
                ));
            }
        };
        let updates = match m.get("update_columns") {
            None | Some(Json::Null) => Vec::new(),
            Some(Json::Array(items)) => items.clone(),
            Some(one) => vec![one.clone()],
        };
        let mut set = Vec::new();
        for u in &updates {
            let Some(c) = u.as_str().and_then(|n| table.column(n)) else {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Value {u} does not exist in \"{}_update_column\" enum.",
                        table.name
                    ),
                ));
            };
            set.push(format!("{} = EXCLUDED.{}", ident(&c.sql), ident(&c.sql)));
        }
        let target = format!(" ON CONFLICT ON CONSTRAINT {}", ident(&constraint));
        if set.is_empty() {
            return Ok(format!("{target} DO NOTHING"));
        }
        let mut sql = format!("{target} DO UPDATE SET {}", set.join(", "));
        if let Some(w) = m.get("where").filter(|w| !w.is_null()) {
            let cond = self.condition(table, t, f, w, 1)?;
            sql.push_str(&format!(" WHERE {cond}"));
        }
        Ok(sql)
    }

    /// The rows a mutation's `where` (or primary key) picks, as a
    /// condition on the table named as itself (`UPDATE` and `DELETE` take
    /// no alias).
    fn picked(&mut self, table: &Table, f: &Field, by_pk: bool) -> Result<String> {
        let me = ident(&table.sql);
        if by_pk {
            let keys = if f.name.starts_with("update_") {
                match f
                    .argument("pk_columns")
                    .map(|v| self.resolve(v))
                    .transpose()?
                {
                    Some(Json::Object(m)) => m,
                    _ => {
                        return Err(GraphqlError::at(
                            f,
                            format!(
                                "Field \"{}\" argument \"pk_columns\" of type \"{}_pk_columns_input!\" is required, but it was not provided.",
                                f.name, table.name
                            ),
                        ));
                    }
                }
            } else {
                let mut m = serde_json::Map::new();
                for (name, v) in &f.arguments {
                    m.insert(name.clone(), self.resolve(v)?);
                }
                m
            };
            let mut conditions = Vec::new();
            for &i in &table.primary_key {
                let c = &table.columns[i];
                match keys.get(&c.name) {
                    Some(v) if !v.is_null() => {
                        let p = self.typed(f, &c.sql_type, v)?;
                        conditions.push(format!("{me}.{} = {p}", ident(&c.sql)));
                    }
                    _ => {
                        return Err(GraphqlError::at(
                            f,
                            format!(
                                "The primary key's \"{}\" of type \"{}!\" is required, but it was not provided.",
                                c.name,
                                c.scalar.name()
                            ),
                        ));
                    }
                }
            }
            if let Some(k) = keys.keys().find(|k| {
                !table
                    .primary_key
                    .iter()
                    .any(|&i| &&table.columns[i].name == k)
            }) {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "\"{k}\" is not a column of the primary key of \"{}\".",
                        table.name
                    ),
                ));
            }
            return Ok(conditions.join(" AND "));
        }
        match f.argument("where").map(|v| self.resolve(v)).transpose()? {
            Some(w) if !w.is_null() => self.condition(table, &me, f, &w, 1),
            _ => Err(GraphqlError::at(
                f,
                format!(
                    "Field \"{}\" argument \"where\" of type \"{}_bool_exp!\" is required, but it was not provided.",
                    f.name, table.name
                ),
            )),
        }
    }

    /// `_set` and `_inc` on the rows picked: an `UPDATE`.
    fn update(&mut self, table: &Table, f: &Field, by_pk: bool) -> Result<String> {
        let pick = if by_pk { "pk_columns" } else { "where" };
        self.check_arguments(f, &[pick, "_set", "_inc"])?;
        let cond = self.picked(table, f, by_pk)?;
        let me = ident(&table.sql);
        let mut set: Vec<(String, String)> = Vec::new();
        for (arg, add) in [("_set", false), ("_inc", true)] {
            let ty = format!("{}{}_input", table.name, &arg[..4]);
            let m = match f.argument(arg).map(|v| self.resolve(v)).transpose()? {
                None | Some(Json::Null) => continue,
                Some(Json::Object(m)) => m,
                Some(_) => {
                    return Err(GraphqlError::at(
                        f,
                        format!("Expected type \"{ty}\" to be an object."),
                    ));
                }
            };
            for (k, v) in &m {
                let Some(c) = table.column(k).filter(|c| !add || c.numeric()) else {
                    return Err(GraphqlError::at(
                        f,
                        format!("Field \"{k}\" is not defined by type \"{ty}\"."),
                    ));
                };
                if set.iter().any(|(n, _)| n == &c.name) {
                    return Err(GraphqlError::at(
                        f,
                        format!("Column \"{k}\" is both set and incremented."),
                    ));
                }
                if add && v.is_null() {
                    return Err(GraphqlError::at(
                        f,
                        format!("\"_inc\" adds no null to \"{k}\"."),
                    ));
                }
                let p = self.typed(f, &c.sql_type, v)?;
                let value = if add {
                    format!("{me}.{} + {p}", ident(&c.sql))
                } else {
                    p
                };
                set.push((c.name.clone(), format!("{} = {value}", ident(&c.sql))));
            }
        }
        if set.is_empty() {
            // Nothing to change: the rows picked, as they are.
            return Ok(format!("SELECT * FROM {me} WHERE {cond}"));
        }
        let assignments: Vec<String> = set.into_iter().map(|(_, a)| a).collect();
        Ok(format!(
            "UPDATE {me} SET {} WHERE {cond} RETURNING *",
            assignments.join(", ")
        ))
    }

    /// The rows picked deleted: a `DELETE`.
    fn delete(&mut self, table: &Table, f: &Field, by_pk: bool) -> Result<String> {
        if !by_pk {
            self.check_arguments(f, &["where"])?;
        }
        let cond = self.picked(table, f, by_pk)?;
        Ok(format!(
            "DELETE FROM {} WHERE {cond} RETURNING *",
            ident(&table.sql)
        ))
    }

    /// The statement whose column is the answer: one row's object (or
    /// `null`), or a `<t>_mutation_response` — `affected_rows`,
    /// `returning`.
    fn respond(
        &mut self,
        table: &Table,
        f: &Field,
        selection: &[Selection],
        source: &str,
        one: bool,
    ) -> Result<String> {
        let m = self.alias();
        let r = self.alias();
        let json = if one {
            let object = self.object(table, &r, f, selection, 1)?;
            format!("coalesce((SELECT {object} FROM {m} {r} LIMIT 1), 'null')")
        } else {
            let ty = format!("{}_mutation_response", table.name);
            if selection.is_empty() {
                return Err(GraphqlError::at(
                    f,
                    format!(
                        "Field \"{}\" of type \"{ty}\" must have a selection of subfields.",
                        f.name
                    ),
                ));
            }
            let mut pairs = Vec::new();
            for (key, fields) in self.collect(selection, &ty)? {
                let g = fields[0];
                let sub = Self::merged(&fields);
                let value = match g.name.as_str() {
                    "__typename" => literal(&format!("\"{ty}\"")),
                    "affected_rows" => {
                        self.check_arguments(g, &[])?;
                        format!("(SELECT count(*) FROM {m})::text")
                    }
                    "returning" => {
                        self.check_arguments(g, &[])?;
                        let u = self.alias();
                        let object = self.object(table, &u, g, &sub, 1)?;
                        format!(
                            "(SELECT '[' || coalesce(string_agg({object}, ','), '') || ']' FROM {m} {u})"
                        )
                    }
                    other => {
                        return Err(GraphqlError::at(
                            g,
                            format!("Cannot query field \"{other}\" on type \"{ty}\"."),
                        ));
                    }
                };
                let sep = if pairs.is_empty() { "{" } else { "," };
                pairs.push(format!(
                    "{} || {value}",
                    literal(&format!("{sep}\"{key}\":"))
                ));
            }
            format!("({} || '}}')", pairs.join(" || "))
        };
        Ok(format!("WITH {m} AS ({source}) SELECT {json}"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::compile::{Limits, Param, Part, Plan, compile, operation};
    use crate::parse::parse;
    use crate::schema::Schema;
    use crate::schema::tests::blog;

    fn plan(q: &str) -> super::Result<Plan> {
        let schema = Schema::new(&blog());
        let doc = parse(q).unwrap();
        let op = operation(&doc, None)?;
        let serde_json::Value::Object(vars) = json!({ "t": ["x", "y \"z\""] }) else {
            panic!()
        };
        compile(&schema, &doc, op, &vars, Limits::default())
    }

    #[test]
    fn each_mutation_is_a_statement_in_order() {
        let p = plan(
            r#"mutation ($t: [String]) {
                __typename
                a: insert_posts(objects: [{id: 1, title: "one", tags: $t}, {id: 2, title: "two"}],
                                on_conflict: {constraint: posts_pkey, update_columns: [title], where: {score: {_lt: 5}}}) {
                  affected_rows returning { id author { name } }
                }
                b: update_posts(where: {author: {name: {_eq: "Ann"}}}, _set: {title: "t"}, _inc: {score: 1}) { affected_rows }
                c: delete_posts_by_pk(id: 2) { title }
                d: insert_authors_one(object: {}) { id }
              }"#,
        )
        .unwrap();
        let keys: Vec<&str> = p.parts.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["__typename", "a", "b", "c", "d"]);
        assert!(matches!(p.parts[3].1, Part::Column(2)));
        assert_eq!(p.statements.len(), 4);
        let a = &p.statements[0];
        assert!(
            a.sql.starts_with(
                "WITH t2 AS (INSERT INTO \"posts\" AS t1 (\"id\", \"title\", \"tags\") VALUES \
                 (CAST($2 AS bigint), CAST($3 AS text), CAST($4 AS text[])), \
                 (CAST($5 AS bigint), CAST($6 AS text), DEFAULT) \
                 ON CONFLICT ON CONSTRAINT \"posts_pkey\" DO UPDATE SET \"title\" = EXCLUDED.\"title\" \
                 WHERE (t1.\"score\" < CAST($1 AS numeric(10,2))) RETURNING *) \
                 SELECT ('{\"affected_rows\":' || (SELECT count(*) FROM t2)::text"
            ),
            "{}",
            a.sql
        );
        assert_eq!(a.params[3], Param::Text(r#"{"x","y \"z\""}"#.into()));
        // Each statement numbers its own parameters.
        let b = &p.statements[1];
        assert!(b.sql.contains("UPDATE \"posts\" SET \"title\" = CAST($2 AS text), \"score\" = \"posts\".\"score\" + CAST($3 AS numeric(10,2)) WHERE EXISTS (SELECT 1 FROM \"authors\""), "{}", b.sql);
        assert!(b.sql.contains("= \"posts\".\"author_id\""), "{}", b.sql);
        let c = &p.statements[2];
        assert!(c.sql.starts_with("WITH t"), "{}", c.sql);
        assert!(
            c.sql.contains(
                "(DELETE FROM \"posts\" WHERE \"posts\".\"id\" = CAST($1 AS bigint) RETURNING *)"
            ),
            "{}",
            c.sql
        );
        assert!(c.sql.contains("LIMIT 1), 'null')"), "{}", c.sql);
        assert_eq!(c.params, [Param::Int(2)]);
        // No column named: the first, by default.
        assert!(
            p.statements[3].sql.contains("(\"id\") VALUES (DEFAULT)"),
            "{}",
            p.statements[3].sql
        );
    }

    #[test]
    fn mutations_are_checked() {
        let err = |q: &str| plan(q).unwrap_err().message;
        assert!(
            err("mutation { update_posts(_set: {title: \"x\"}) { affected_rows } }")
                .contains("\"where\"")
        );
        assert!(
            err("mutation { insert_posts(objects: [{nope: 1}]) { affected_rows } }")
                .contains("nope")
        );
        assert!(err("mutation { insert_posts(objects: [], on_conflict: {constraint: other}) { affected_rows } }").contains("posts_constraint"));
        assert!(
            err("mutation { update_posts(where: {}, _inc: {title: 1}) { affected_rows } }")
                .contains("posts_inc_input")
        );
        assert!(err("mutation { update_posts(where: {}, _set: {score: 1}, _inc: {score: 1}) { affected_rows } }").contains("both"));
        assert!(
            err("mutation { update_posts_by_pk(pk_columns: {title: \"x\"}) { id } }")
                .contains("\"id\"")
        );
        assert!(err("mutation { delete_posts(where: {}) }").contains("selection"));
        assert!(err("mutation { delete_posts(where: {}) { nope } }").contains("nope"));
        assert!(err("mutation { drop_posts { id } }").contains("Mutation"));
        assert!(
            err("mutation { insert_posts(objects: [{title: [\"a\"]}]) { affected_rows } }")
                .contains("list")
        );
        // Nothing to insert or to change: no write.
        let p = plan("mutation { insert_posts(objects: []) { affected_rows } update_posts(where: {}) { affected_rows } }").unwrap();
        assert!(
            p.statements[0].sql.contains("WHERE FALSE"),
            "{}",
            p.statements[0].sql
        );
        assert!(
            p.statements[1]
                .sql
                .contains("(SELECT * FROM \"posts\" WHERE TRUE)"),
            "{}",
            p.statements[1].sql
        );
    }
}
