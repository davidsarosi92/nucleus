// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! PostgREST's query string read (its documentation's forms): `select`,
//! filters, `or` / `and`, `order`, `limit`, `offset`, `on_conflict` —
//! each also under an embedding's name (`posts.order=id.desc`).  What is
//! read here knows no schema; [`crate::build`] checks the names.

use serde_json::{Map, Value as Json, json};

/// What a request's query string asks.
#[derive(Debug, Default)]
pub struct Query {
    /// `select`: what each row answers (`None`: `*`).
    pub select: Option<Vec<Item>>,
    /// The conditions, by the embedding they apply to (`[]`: the rows
    /// themselves), each a Hasura boolean expression.
    pub filters: Vec<(Vec<String>, Json)>,
    /// `order`, by embedding: a list of `order_by` objects.
    pub order: Vec<(Vec<String>, Vec<Order>)>,
    /// `limit`, by embedding.
    pub limit: Vec<(Vec<String>, i64)>,
    /// `offset`, by embedding.
    pub offset: Vec<(Vec<String>, i64)>,
    /// `on_conflict`: the columns an insert's conflict is on.
    pub on_conflict: Option<Vec<String>>,
}

/// An item of `select`.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// `*`: every column.
    Star,
    /// A column, maybe renamed (`alias:column`).
    Column {
        /// The key it answers under, if not its name.
        alias: Option<String>,
        /// The column.
        name: String,
    },
    /// An embedding: a relation (or the table it leads to), its own
    /// items.
    Embed {
        /// The key it answers under, if not its name.
        alias: Option<String>,
        /// The relation, or the table it leads to.
        name: String,
        /// What its rows answer.
        items: Vec<Item>,
    },
}

/// An ordering term: a column (through a to-one embedding when `via`),
/// its direction.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    /// The to-one embedding the column is of, if not the row's own.
    pub via: Option<String>,
    /// The column.
    pub column: String,
    /// `asc`, `desc`, `asc_nulls_first`, … (GraphQL's `order_by`).
    pub direction: String,
}

/// Why a query string cannot be read.
pub type Bad = String;

/// Reads a query string (its pairs decoded already, in order).
pub fn read(pairs: &[(String, String)]) -> Result<Query, Bad> {
    let mut q = Query::default();
    for (key, value) in pairs {
        let (path, last) = split_key(key);
        match last.as_str() {
            "select" if path.is_empty() => q.select = Some(select(value)?),
            "order" => q.order.push((path, order(value)?)),
            "limit" => q.limit.push((path, number(key, value)?)),
            "offset" => q.offset.push((path, number(key, value)?)),
            "on_conflict" if path.is_empty() => {
                q.on_conflict = Some(
                    split_top(value, ',')?
                        .into_iter()
                        .map(|c| c.trim().to_string())
                        .collect(),
                )
            }
            // Read by others: what is not a filter.
            "columns" if path.is_empty() => {}
            "or" | "and" | "not.or" | "not.and" => {
                q.filters.push((path, logic(&last, value)?));
            }
            column => q.filters.push((path, condition(column, value)?)),
        }
    }
    Ok(q)
}

/// `a.b.order` → (`[a, b]`, `order`); `not.or` and `not.and` are one
/// word; a column alone has no path.
fn split_key(key: &str) -> (Vec<String>, String) {
    let parts: Vec<&str> = key.split('.').collect();
    let n = parts.len();
    if n >= 2 && parts[n - 2] == "not" && matches!(parts[n - 1], "or" | "and") {
        let path = parts[..n - 2].iter().map(|s| s.to_string()).collect();
        return (path, format!("not.{}", parts[n - 1]));
    }
    let path = parts[..n - 1].iter().map(|s| s.to_string()).collect();
    (path, parts[n - 1].to_string())
}

fn number(key: &str, value: &str) -> Result<i64, Bad> {
    value
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| format!("\"{key}\" is a whole number, not below 0: {value}"))
}

/// `s` split at `sep` where no parenthesis is open and no double quote.
fn split_top(s: &str, sep: char) -> Result<Vec<String>, Bad> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if quoted => {
                cur.push(ch);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                continue;
            }
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| format!("a \")\" not opened in \"{s}\""))?;
            }
            c if c == sep && depth == 0 && !quoted => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    if depth != 0 || quoted {
        return Err(format!("a \"(\" or a quote not closed in \"{s}\""));
    }
    out.push(cur);
    Ok(out)
}

/// A name of `select`, `order`, a filter: PostgREST's, which a cast, a
/// JSON path or a hint would follow — not taken here.
fn name(s: &str) -> Result<String, Bad> {
    let s = s.trim();
    let n = s
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or(s);
    if n.is_empty() {
        return Err("an empty name".into());
    }
    if !n.starts_with('"') && (n.contains("::") || n.contains("->") || n.contains('!')) {
        return Err(format!(
            "\"{n}\": casts, JSON paths and embedding hints are not taken here"
        ));
    }
    Ok(n.to_string())
}

/// `select`'s list.
fn select(s: &str) -> Result<Vec<Item>, Bad> {
    let mut items = Vec::new();
    for part in split_top(s, ',')? {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("an empty item in select=\"{s}\""));
        }
        if part == "*" {
            items.push(Item::Star);
            continue;
        }
        // `alias:name` — not the `::` of a cast.
        let (alias, rest) = match part.find(':') {
            Some(i) if !part[i..].starts_with("::") && !part[..i].contains('(') => {
                (Some(name(&part[..i])?), &part[i + 1..])
            }
            _ => (None, part),
        };
        match rest.find('(') {
            Some(open) => {
                let inner = rest[open + 1..]
                    .strip_suffix(')')
                    .ok_or_else(|| format!("\"{rest}\": an embedding ends with \")\""))?;
                items.push(Item::Embed {
                    alias,
                    name: name(&rest[..open])?,
                    items: if inner.trim().is_empty() {
                        vec![Item::Star]
                    } else {
                        select(inner)?
                    },
                });
            }
            None => items.push(Item::Column {
                alias,
                name: name(rest)?,
            }),
        }
    }
    Ok(items)
}

/// `order`'s list: `column[.asc|.desc][.nullsfirst|.nullslast]`, a column
/// of a to-one embedding as `embedding(column)`.
fn order(s: &str) -> Result<Vec<Order>, Bad> {
    let mut out = Vec::new();
    for term in split_top(s, ',')? {
        let term = term.trim();
        let (target, modifiers) = match term.find(')') {
            Some(close) => (&term[..=close], term[close + 1..].trim_start_matches('.')),
            None => match term.split_once('.') {
                Some((t, m)) => (t, m),
                None => (term, ""),
            },
        };
        let (via, column) = match target.split_once('(') {
            Some((v, c)) => (Some(name(v)?), name(c.strip_suffix(')').unwrap_or(c))?),
            None => (None, name(target)?),
        };
        let mut dir = "asc";
        let mut nulls = "";
        for m in modifiers.split('.').filter(|m| !m.is_empty()) {
            match m {
                "asc" | "desc" => dir = if m == "asc" { "asc" } else { "desc" },
                "nullsfirst" => nulls = "_nulls_first",
                "nullslast" => nulls = "_nulls_last",
                other => {
                    return Err(format!(
                        "order: \"{other}\" is not asc, desc, nullsfirst or nullslast"
                    ));
                }
            }
        }
        out.push(Order {
            via,
            column,
            direction: format!("{dir}{nulls}"),
        });
    }
    Ok(out)
}

/// A filter's `op.value` on `column`, as a boolean expression.
fn condition(column: &str, op_value: &str) -> Result<Json, Bad> {
    let column = name(column)?;
    let (negated, rest) = match op_value.strip_prefix("not.") {
        Some(r) => (true, r),
        None => (false, op_value),
    };
    let (op, value) = rest
        .split_once('.')
        .ok_or_else(|| format!("\"{column}={op_value}\": a filter is <operator>.<value>"))?;
    let test = comparison(op, value)?;
    let c = json!({ column: test });
    Ok(if negated { json!({ "_not": c }) } else { c })
}

/// A comparison as a column's `<type>_comparison_exp`.
fn comparison(op: &str, value: &str) -> Result<Json, Bad> {
    let text = |v: &str| Json::String(unquote(v));
    Ok(match op {
        "eq" | "neq" | "gt" | "gte" | "lt" | "lte" => json!({ format!("_{op}"): text(value) }),
        "like" | "ilike" => {
            json!({ format!("_{op}"): Json::String(unquote(value).replace('*', "%")) })
        }
        "in" => {
            let inner = value
                .strip_prefix('(')
                .and_then(|v| v.strip_suffix(')'))
                .ok_or_else(|| format!("in.{value}: a list is in parentheses: in.(a,b)"))?;
            let items: Vec<Json> = if inner.is_empty() {
                Vec::new()
            } else {
                split_top(inner, ',')?
                    .iter()
                    .map(|v| text(v.trim()))
                    .collect()
            };
            json!({ "_in": items })
        }
        "is" => match value {
            "null" | "unknown" => json!({ "_is_null": true }),
            "not_null" => json!({ "_is_null": false }),
            "true" => json!({ "_eq": true }),
            "false" => json!({ "_eq": false }),
            other => {
                return Err(format!(
                    "is.{other}: is is null, not_null, true, false or unknown"
                ));
            }
        },
        other => {
            return Err(format!(
                "\"{other}\" is not an operator here (eq, neq, gt, gte, lt, lte, like, ilike, in, is)"
            ));
        }
    })
}

/// A value, its double quotes taken off (`"a,b"`, `\"` within).
fn unquote(v: &str) -> String {
    match v.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        Some(inner) => {
            let mut out = String::new();
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                } else {
                    out.push(c);
                }
            }
            out
        }
        None => v.to_string(),
    }
}

/// `or=(…)`, `and=(…)` and their `not.`: a list of conditions and nested
/// `and(…)` / `or(…)`.
fn logic(kind: &str, value: &str) -> Result<Json, Bad> {
    let (negated, op) = match kind.strip_prefix("not.") {
        Some(k) => (true, k),
        None => (false, kind),
    };
    let inner = value
        .strip_prefix('(')
        .and_then(|v| v.strip_suffix(')'))
        .ok_or_else(|| format!("{kind}={value}: its conditions are in parentheses"))?;
    let mut parts = Vec::new();
    for item in split_top(inner, ',')? {
        let item = item.trim();
        let nested = ["and(", "or(", "not.and(", "not.or("]
            .iter()
            .find(|p| item.starts_with(**p));
        parts.push(match nested {
            Some(p) => logic(&p[..p.len() - 1], &item[p.len() - 1..])?,
            None => {
                // `column.op.value` (or `column.not.op.value`).
                let (column, rest) = item.split_once('.').ok_or_else(|| {
                    format!("\"{item}\": a condition is <column>.<operator>.<value>")
                })?;
                condition(column, rest)?
            }
        });
    }
    let mut m = Map::new();
    m.insert(format!("_{op}"), Json::Array(parts));
    let e = Json::Object(m);
    Ok(if negated { json!({ "_not": e }) } else { e })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Query {
        let pairs: Vec<(String, String)> = s
            .split('&')
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap();
                (k.to_string(), v.to_string())
            })
            .collect();
        read(&pairs).unwrap()
    }

    #[test]
    fn selects_and_embeddings() {
        let got = q("select=id,t:title,author(name),comments:posts(id,author(*))").select;
        assert_eq!(
            got.unwrap(),
            vec![
                Item::Column {
                    alias: None,
                    name: "id".into()
                },
                Item::Column {
                    alias: Some("t".into()),
                    name: "title".into()
                },
                Item::Embed {
                    alias: None,
                    name: "author".into(),
                    items: vec![Item::Column {
                        alias: None,
                        name: "name".into()
                    }]
                },
                Item::Embed {
                    alias: Some("comments".into()),
                    name: "posts".into(),
                    items: vec![
                        Item::Column {
                            alias: None,
                            name: "id".into()
                        },
                        Item::Embed {
                            alias: None,
                            name: "author".into(),
                            items: vec![Item::Star]
                        },
                    ]
                },
            ]
        );
        assert!(read(&[("select".into(), "id::text".into())]).is_err());
        assert!(read(&[("select".into(), "author!inner(id)".into())]).is_err());
        assert!(read(&[("select".into(), "a(b".into())]).is_err());
    }

    #[test]
    fn filters_and_logic() {
        let got = q(
            "age=gte.18&name=like.*ann*&id=in.(1,\"2,3\")&x=is.null&y=not.eq.a.b\
                     &or=(a.eq.1,and(b.gt.2,c.not.is.null))&posts.title=eq.hi",
        );
        let f: Vec<Json> = got.filters.iter().map(|(_, j)| j.clone()).collect();
        assert_eq!(f[0], json!({ "age": { "_gte": "18" } }));
        assert_eq!(f[1], json!({ "name": { "_like": "%ann%" } }));
        assert_eq!(f[2], json!({ "id": { "_in": ["1", "2,3"] } }));
        assert_eq!(f[3], json!({ "x": { "_is_null": true } }));
        assert_eq!(f[4], json!({ "_not": { "y": { "_eq": "a.b" } } }));
        assert_eq!(
            f[5],
            json!({ "_or": [
                { "a": { "_eq": "1" } },
                { "_and": [{ "b": { "_gt": "2" } }, { "_not": { "c": { "_is_null": true } } }] }
            ] })
        );
        assert_eq!(got.filters[6].0, vec!["posts".to_string()]);
        assert!(read(&[("a".into(), "near.1".into())]).is_err());
        assert!(read(&[("a".into(), "1".into())]).is_err());
    }

    #[test]
    fn orders_and_pages() {
        let got = q("order=score.desc.nullslast,author(name),id&limit=5&offset=10&posts.limit=2");
        assert_eq!(
            got.order[0].1,
            vec![
                Order {
                    via: None,
                    column: "score".into(),
                    direction: "desc_nulls_last".into()
                },
                Order {
                    via: Some("author".into()),
                    column: "name".into(),
                    direction: "asc".into()
                },
                Order {
                    via: None,
                    column: "id".into(),
                    direction: "asc".into()
                },
            ]
        );
        assert_eq!(got.limit, vec![(vec![], 5), (vec!["posts".to_string()], 2)]);
        assert_eq!(got.offset, vec![(vec![], 10)]);
        assert!(read(&[("limit".into(), "-1".into())]).is_err());
        assert!(read(&[("order".into(), "a.up".into())]).is_err());
    }
}
