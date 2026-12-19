// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The files of a pattern as one table, with columns their paths give
//! (PLAN.md §M24.5 Y1): a directory's `key=value` part a column of that
//! name (hive partitioning, as Hive, Spark and DuckDB lay out and read
//! files), and the file's own name a column (`filename_column`).  One
//! layer over the file connectors — CSV, NDJSON, JSON, Parquet — each
//! asked for one file at a time; a condition on a path's column sends
//! no file that fails it to them at all.

use std::sync::Arc;

use nucleus_sql::ext::foreign::{
    Columns, Conjunct, Connector, Context, Location, Options, Part, Request, Rows, SourceColumn,
    Support, matches,
};
use nucleus_sql::ext::{DataType, Error, Result, Value, Vector};

use super::{Access, infer, location};

/// Hive's name for a partition whose value is NULL.
const HIVE_NULL: &str = "__HIVE_DEFAULT_PARTITION__";

/// A file connector, its files listed here.
pub struct Listed<C>(pub C);

/// Where a table's column comes from.
#[derive(Clone, Debug, PartialEq)]
enum From {
    /// The file's column (its position among those the file connector
    /// is asked for).
    File(usize),
    /// A directory's `key=value` (the key's position in the path).
    Key(usize),
    /// The file's location.
    Name,
}

/// The `key=value` parts of a location's directories, in order (a value
/// `None`: NULL), percent-decoded as Hive writes them.
fn keys(file: &str) -> Vec<(String, Option<String>)> {
    let path = match file.split_once("://") {
        // A bucket's or a host's name is no directory of the path.
        Some((scheme, rest)) if scheme != "file" => rest.split_once('/').map_or("", |(_, p)| p),
        Some((_, rest)) => rest,
        None => file,
    };
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    parts
        .into_iter()
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            if k.is_empty() {
                return None;
            }
            let v = decode(v);
            Some((decode(k), (v != HIVE_NULL).then_some(v)))
        })
        .collect()
}

/// `%xx` escapes undone (a malformed one kept as written).
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// `hive_partitioning`, if given.
fn asked(o: &Options) -> Result<Option<bool>> {
    let Some(v) = o.get("hive_partitioning") else {
        return Ok(None);
    };
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Ok(Some(true)),
        "false" | "off" | "0" => Ok(Some(false)),
        _ => Err(Error::invalid_parameter(format!(
            "hive_partitioning is true or false, not \"{v}\""
        ))),
    }
}

/// Whether the files are read with their paths' keys as columns:
/// `hive_partitioning` 'true' or 'false', else when every file's path
/// has the same keys, at least one.
fn hive(o: &Options, files: &[String]) -> Result<Option<Vec<String>>> {
    let asked = asked(o)?;
    if asked == Some(false) {
        return Ok(None);
    }
    let names = |f: &String| keys(f).into_iter().map(|(k, _)| k).collect::<Vec<_>>();
    let first = files.first().map(names).unwrap_or_default();
    let same = !first.is_empty() && files.iter().all(|f| names(f) == first);
    match (same, asked) {
        (true, _) => Ok(Some(first)),
        (false, Some(true)) => Err(Error::invalid_parameter(format!(
            "hive_partitioning: the files' directories do not all have the same key=value \
             parts ({} has {})",
            files.first().map_or("", String::as_str),
            if first.is_empty() {
                "none".to_string()
            } else {
                first.join(", ")
            }
        ))),
        (false, _) => Ok(None),
    }
}

/// The name of the column of the file's location (`filename_column`).
fn name_column(o: &Options) -> Result<Option<String>> {
    match o.get("filename_column") {
        None => Ok(None),
        Some(n) if n.trim().is_empty() => {
            Err(Error::invalid_parameter("filename_column names a column"))
        }
        Some(n) => Ok(Some(n.to_string())),
    }
}

/// `o` reading `file` alone.
fn one_file(o: &Options, file: &str) -> Options {
    let mut v: Vec<(String, String)> =
        o.0.iter()
            .filter(|(k, _)| !matches!(k.as_str(), "location" | "filename" | "url"))
            .cloned()
            .collect();
    v.push(("location".into(), file.into()));
    Options(v)
}

/// A conjunct on another column.
fn moved(c: &Conjunct, to: usize) -> Conjunct {
    let mut c = c.clone();
    match &mut c {
        Conjunct::Compare { column, .. }
        | Conjunct::IsNull { column, .. }
        | Conjunct::In { column, .. }
        | Conjunct::Like { column, .. }
        | Conjunct::Bloom { column, .. } => *column = to,
    }
    c
}

/// A read planned: the files, each with its path's values; where each
/// of the table's columns comes from; what the file connector is asked.
struct Plan {
    files: Vec<(String, Vec<Value>)>,
    from: Vec<From>,
    /// The file connector's columns.
    inner: Vec<SourceColumn>,
    request: Request,
}

impl<C: Connector> Listed<C> {
    /// The read of `cols` planned — `None` when no column comes from a
    /// path (the file connector reads the pattern itself).
    fn plan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Plan>> {
        let name = name_column(o)?;
        let access = Access::new(cx, o);
        let files = access.expand(location(o)?)?;
        let hive = hive(o, &files)?;
        let mut from = Vec::with_capacity(cols.len());
        let mut inner = Vec::new();
        for c in cols {
            if name.as_deref() == Some(c.name.as_str()) {
                from.push(From::Name);
            } else if let Some(k) = hive
                .as_ref()
                .and_then(|h| h.iter().position(|k| *k == c.name))
            {
                from.push(From::Key(k));
            } else {
                from.push(From::File(inner.len()));
                inner.push(c.clone());
            }
        }
        if from.iter().all(|f| matches!(f, From::File(_))) {
            return Ok(None);
        }
        // Each file's values of the path's columns, of their types.
        let mut listed = Vec::with_capacity(files.len());
        for f in files {
            let ks = keys(&f);
            let mut vals = Vec::with_capacity(cols.len());
            for (c, src) in cols.iter().zip(&from) {
                let v = match src {
                    From::File(_) => Value::Null,
                    From::Name => Value::Text(f.clone()),
                    From::Key(k) => match &ks[*k].1 {
                        None => Value::Null,
                        Some(t) => Value::Text(t.clone()).cast(c.ty).map_err(|e| {
                            Error::invalid_text(format!(
                                "{f}: the partition {}={t}: {}",
                                c.name, e.message
                            ))
                        })?,
                    },
                };
                vals.push(v);
            }
            // A file a condition on a path's column rules out: not read.
            let kept = req
                .conjuncts
                .iter()
                .filter(|c| !matches!(from[c.column()], From::File(_)))
                .all(|c| matches(c, &vals));
            if kept {
                listed.push((f, vals));
            }
        }
        let file_col = |i: usize| match from[i] {
            From::File(j) => Some(j),
            _ => None,
        };
        let request = Request {
            columns: req
                .columns
                .as_ref()
                .map(|cs| cs.iter().filter_map(|&i| file_col(i)).collect()),
            conjuncts: req
                .conjuncts
                .iter()
                .filter_map(|c| file_col(c.column()).map(|j| moved(c, j)))
                .collect(),
            limit: req.limit,
            order: Vec::new(),
            aggregate: None,
            join: None,
            sample: None,
        };
        Ok(Some(Plan {
            files: listed,
            from,
            inner,
            request,
        }))
    }
}

impl<C: Connector> Connector for Listed<C> {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn extensions(&self) -> &[&str] {
        self.0.extensions()
    }

    fn check(&self, o: &Options) -> Result<()> {
        name_column(o)?;
        asked(o)?;
        self.0.check(o)
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        self.0.locations(o)
    }

    fn bid(&self, o: &Options, c: &[SourceColumn], j: &Conjunct) -> Support {
        // A path's column: decided per file here, exactly.
        self.0.bid(o, c, j)
    }

    fn estimate(&self, o: &Options) -> Option<f64> {
        self.0.estimate(o)
    }

    /// The first file's columns, then the path's keys (each typed by its
    /// values, as a CSV's columns are), then the location's.
    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let name = name_column(o)?;
        let access = Access::new(cx, o);
        let files = access.expand(location(o)?)?;
        let mut cols = self.0.columns(cx, &one_file(o, &files[0]))?;
        if let Some(keys_) = hive(o, &files)? {
            let all: Vec<Vec<(String, Option<String>)>> = files.iter().map(|f| keys(f)).collect();
            for (k, key) in keys_.iter().enumerate() {
                if cols.iter().any(|c| c.name == *key) {
                    return Err(Error::invalid_parameter(format!(
                        "\"{key}\" is both a column of the files and a key of their directories \
                         ({key}=…): hive_partitioning 'false' reads the files' own"
                    )));
                }
                let values: Vec<&str> = all.iter().filter_map(|ks| ks[k].1.as_deref()).collect();
                cols.push(SourceColumn {
                    name: key.clone(),
                    ty: infer(&values),
                    nullable: values.len() < files.len(),
                });
            }
        }
        if let Some(n) = name {
            if cols.iter().any(|c| c.name == n) {
                return Err(Error::invalid_parameter(format!(
                    "filename_column \"{n}\" is already a column"
                )));
            }
            cols.push(SourceColumn {
                name: n,
                ty: DataType::Text,
                nullable: false,
            });
        }
        Ok(cols)
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let Some(plan) = self.plan(cx, o, cols, req)? else {
            return self.0.scan(cx, o, cols, req);
        };
        // Each file's rows (read when the rows before them are done).
        let mut parts = Vec::with_capacity(plan.files.len());
        for (f, vals) in plan.files {
            let rows = self
                .0
                .scan(cx, &one_file(o, &f), &plan.inner, &plan.request)?;
            parts.push((rows, vals));
        }
        let from: Arc<[From]> = plan.from.into();
        let mut left = req.limit;
        let mut parts = parts.into_iter();
        let mut current: Option<(Rows, Vec<Value>)> = None;
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if left == Some(0) {
                    return None;
                }
                if current.is_none() {
                    current = Some(parts.next()?);
                }
                let (rows, vals) = current.as_mut().expect("opened");
                match rows.next() {
                    None => current = None,
                    Some(Err(e)) => return Some(Err(e)),
                    Some(Ok(mut inner)) => {
                        let row = from
                            .iter()
                            .zip(vals.iter())
                            .map(|(src, v)| match src {
                                From::File(j) => std::mem::replace(&mut inner[*j], Value::Null),
                                _ => v.clone(),
                            })
                            .collect();
                        if let Some(l) = &mut left {
                            *l -= 1;
                        }
                        return Some(Ok(row));
                    }
                }
            }
        })))
    }

    fn batches(&self, o: &Options) -> bool {
        self.0.batches(o)
    }

    fn scan_columns(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Vec<Part>>> {
        let Some(plan) = self.plan(cx, o, cols, req)? else {
            return self.0.scan_columns(cx, o, cols, req);
        };
        let from: Arc<[From]> = plan.from.into();
        let mut out: Vec<Part> = Vec::new();
        for (f, vals) in plan.files {
            let Some(parts) =
                self.0
                    .scan_columns(cx, &one_file(o, &f), &plan.inner, &plan.request)?
            else {
                return Ok(None);
            };
            let vals: Arc<[Value]> = vals.into();
            for p in parts {
                let from = from.clone();
                let vals = vals.clone();
                out.push(Box::new(p.map(move |c| {
                    c.map(|mut c: Columns| {
                        let vectors = from
                            .iter()
                            .zip(vals.iter())
                            .map(|(src, v)| match src {
                                From::File(j) => std::mem::replace(
                                    &mut c.vectors[*j],
                                    Vector::Const(Value::Null),
                                ),
                                _ => Vector::Const(v.clone()),
                            })
                            .collect();
                        Columns {
                            len: c.len,
                            vectors,
                            sel: c.sel,
                        }
                    })
                })));
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_come_from_directories() {
        assert_eq!(
            keys("data/year=2024/month=01/part-0.parquet"),
            vec![
                ("year".to_string(), Some("2024".to_string())),
                ("month".to_string(), Some("01".to_string()))
            ]
        );
        // Not the file's own name; a bucket's name is no directory.
        assert_eq!(
            keys("s3://b=1/x=a%20b/k=v.csv"),
            vec![("x".into(), Some("a b".into()))]
        );
        assert_eq!(
            keys(&format!("/d/k={HIVE_NULL}/f.csv")),
            vec![("k".into(), None)]
        );
        assert_eq!(keys("=x/plain/f.csv"), vec![]);
        assert_eq!(decode("a%2Fb%zz%4"), "a/b%zz%4");
    }
}
