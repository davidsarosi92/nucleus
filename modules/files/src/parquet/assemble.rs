// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Rows from levels: record assembly as Dremel describes it (Melnik et
//! al., "Dremel: Interactive Analysis of Web-Scale Datasets", VLDB 2010),
//! written as a recursive descent over the schema rather than Dremel's
//! state machine.
//!
//! Each leaf's stream holds one entry per value or per absence: its
//! definition level says how deep the path is defined, its repetition
//! level at which repeated node a new element starts.  Reading a field at
//! the current entries: an optional node whose level is not reached is
//! NULL (one entry taken from every leaf under it); a repeated node takes
//! occurrences while the next entry repeats at its level.  The decisions
//! look at the first leaf under a node — every leaf under it agrees on
//! the levels down to it.
//!
//! The tree read is then given its logical meaning: `LIST` and `MAP`
//! groups by `LogicalTypes.md`'s rules (backward-compatible forms
//! included), a list of primitives as an SQL array, anything else nested
//! as JSON text.

use nucleus_sql::ext::{DataType, Value};

use super::page::LeafData;
use super::schema::{Repetition, Schema, list_element};
use crate::{Result, corrupt};

/// A field's value as read, before its logical meaning.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Tree {
    Null,
    Leaf(Value),
    /// A group's occurrence: its fields in order.
    Group(Vec<Tree>),
    /// A repeated field's occurrences.
    Rep(Vec<Tree>),
}

/// A leaf's stream and the reader's place in it.
pub(crate) struct Stream<'a> {
    pub(crate) data: &'a LeafData,
    pos: usize,
    vpos: usize,
    max_def: u16,
}

impl<'a> Stream<'a> {
    pub(crate) fn new(data: &'a LeafData, max_def: u16) -> Self {
        Stream {
            data,
            pos: 0,
            vpos: 0,
            max_def,
        }
    }

    fn def(&self) -> u16 {
        if self.data.defs.is_empty() {
            self.max_def
        } else {
            self.data.defs.get(self.pos).copied().unwrap_or(0)
        }
    }

    fn rep(&self) -> u16 {
        self.data.reps.get(self.pos).copied().unwrap_or(0)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.data.len
    }

    /// Takes the current entry (and its value, when defined).
    fn take(&mut self) -> Result<Option<Value>> {
        if self.at_end() {
            return Err(corrupt(
                "a column has fewer entries than its row group's rows",
            ));
        }
        let v = if self.def() == self.max_def {
            let v = self
                .data
                .values
                .get(self.vpos)
                .cloned()
                .ok_or_else(|| corrupt("fewer values than levels"))?;
            self.vpos += 1;
            Some(v)
        } else {
            None
        };
        self.pos += 1;
        Ok(v)
    }

    /// Skips `rows` rows (entries up to the `rows`-th next one at
    /// repetition level 0).
    pub(crate) fn skip_rows(&mut self, rows: usize) -> Result<()> {
        let mut seen = 0;
        while !self.at_end() {
            if self.rep() == 0 {
                if seen == rows {
                    return Ok(());
                }
                seen += 1;
            }
            if self.def() == self.max_def {
                self.vpos += 1;
            }
            self.pos += 1;
        }
        if seen == rows {
            Ok(())
        } else {
            Err(corrupt("a column has fewer rows than asked for"))
        }
    }
}

/// The reader of a top-level column's rows from its leaves' streams.
pub(crate) struct Assembler<'s, 'd> {
    schema: &'s Schema,
    /// The streams of the column's leaves, by leaf index minus `base`.
    streams: Vec<Stream<'d>>,
    base: usize,
}

impl<'s, 'd> Assembler<'s, 'd> {
    pub(crate) fn new(schema: &'s Schema, base: usize, streams: Vec<Stream<'d>>) -> Self {
        Assembler {
            schema,
            streams,
            base,
        }
    }

    fn first(&self, node: usize) -> &Stream<'d> {
        &self.streams[self.schema.nodes[node].first_leaf - self.base]
    }

    fn skip(&mut self, node: usize) -> Result<()> {
        let n = &self.schema.nodes[node];
        for l in n.first_leaf..n.end_leaf {
            self.streams[l - self.base].take()?;
        }
        Ok(())
    }

    /// The value of `node` (a field) at the current entries.
    pub(crate) fn field(&mut self, node: usize) -> Result<Tree> {
        let n = &self.schema.nodes[node];
        match n.repetition {
            Repetition::Required => self.occurrence(node),
            Repetition::Optional => {
                if self.first(node).def() < n.def {
                    self.skip(node)?;
                    Ok(Tree::Null)
                } else {
                    self.occurrence(node)
                }
            }
            Repetition::Repeated => {
                if self.first(node).def() < n.def {
                    self.skip(node)?;
                    return Ok(Tree::Rep(Vec::new()));
                }
                let mut items = Vec::new();
                loop {
                    items.push(self.occurrence(node)?);
                    let f = self.first(node);
                    if f.at_end() || f.rep() != n.rep {
                        break;
                    }
                }
                Ok(Tree::Rep(items))
            }
        }
    }

    fn occurrence(&mut self, node: usize) -> Result<Tree> {
        let n = &self.schema.nodes[node];
        if let Some(l) = n.leaf {
            return Ok(match self.streams[l - self.base].take()? {
                Some(v) => Tree::Leaf(v),
                None => Tree::Null,
            });
        }
        let children = n.children.clone();
        let mut fields = Vec::with_capacity(children.len());
        for c in children {
            fields.push(self.field(c)?);
        }
        Ok(Tree::Group(fields))
    }
}

/// How a top-level column's trees become values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// A primitive, not repeated: its value.
    Scalar,
    /// A list of primitives: an SQL array (`node` the element; `whole`
    /// whether elements are the repeated node's occurrences).
    Array { elem: usize, whole: bool },
    /// Anything else: JSON text.
    Json,
}

/// A top-level column's shape and SQL type.
pub(crate) fn shape(s: &Schema, node: usize) -> (Shape, DataType) {
    let n = &s.nodes[node];
    let elem_type = |e: usize| -> Option<DataType> {
        let en = &s.nodes[e];
        let l = en.leaf?;
        s.leaves[l].conv.data_type().array_of()
    };
    if let Some(l) = n.leaf {
        let t = s.leaves[l].conv.data_type();
        if n.repetition != Repetition::Repeated {
            return (Shape::Scalar, t);
        }
        // An unannotated repeated primitive: a list of it.
        if let Some(at) = t.array_of() {
            return (
                Shape::Array {
                    elem: node,
                    whole: true,
                },
                at,
            );
        }
    } else if n.list
        && n.repetition != Repetition::Repeated
        && let Some((e, whole)) = list_element(s, node)
        && (whole || s.nodes[e].repetition != Repetition::Repeated)
        && let Some(at) = elem_type(e)
    {
        return (Shape::Array { elem: e, whole }, at);
    }
    (Shape::Json, DataType::Text)
}

/// The value of a top-level column's tree.
pub(crate) fn to_value(s: &Schema, node: usize, shape: Shape, t: Tree) -> Result<Value> {
    Ok(match shape {
        Shape::Scalar => match t {
            Tree::Leaf(v) => v,
            _ => Value::Null,
        },
        Shape::Array { elem, whole } => {
            let items = if s.nodes[node].leaf.is_some() {
                // A repeated primitive at the top.
                match t {
                    Tree::Rep(items) => items,
                    _ => return Err(corrupt("repeated column without occurrences")),
                }
            } else {
                match t {
                    Tree::Null => return Ok(Value::Null),
                    Tree::Group(mut f) => match f.pop() {
                        Some(Tree::Rep(items)) => items,
                        _ => return Err(corrupt("list without its repeated field")),
                    },
                    _ => return Err(corrupt("list column read wrongly")),
                }
            };
            let _ = elem;
            Value::Array(
                items
                    .into_iter()
                    .map(|it| {
                        let leafy = if whole {
                            it
                        } else {
                            match it {
                                Tree::Group(mut f) => f.pop().unwrap_or(Tree::Null),
                                other => other,
                            }
                        };
                        match leafy {
                            Tree::Leaf(v) => v,
                            _ => Value::Null,
                        }
                    })
                    .collect(),
            )
        }
        Shape::Json => match t {
            Tree::Null => Value::Null,
            t => {
                let mut out = String::new();
                json_field(s, node, &t, &mut out);
                Value::Text(out)
            }
        },
    })
}

/// A field's value (as [`Assembler::field`] read it) as JSON.
fn json_field(s: &Schema, node: usize, t: &Tree, out: &mut String) {
    match t {
        Tree::Null => out.push_str("null"),
        Tree::Rep(items) => {
            out.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_occurrence(s, node, it, out);
            }
            out.push(']');
        }
        t => json_occurrence(s, node, t, out),
    }
}

/// One occurrence of `node` as JSON: a primitive's value, a list, a map
/// or an object.
fn json_occurrence(s: &Schema, node: usize, t: &Tree, out: &mut String) {
    let n = &s.nodes[node];
    match t {
        Tree::Null => out.push_str("null"),
        Tree::Leaf(v) => json_value(v, out),
        Tree::Rep(_) => json_field(s, node, t, out),
        Tree::Group(fields) => {
            if n.list
                && let (Some((e, whole)), [Tree::Rep(items)]) = (list_element(s, node), &fields[..])
            {
                {
                    let r = n.children[0];
                    out.push('[');
                    for (i, it) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        if whole {
                            json_occurrence(s, r, it, out);
                        } else {
                            match it {
                                Tree::Group(f) if f.len() == 1 => json_field(s, e, &f[0], out),
                                other => json_occurrence(s, r, other, out),
                            }
                        }
                    }
                    out.push(']');
                    return;
                }
            }
            if n.map
                && let ([r], [Tree::Rep(items)]) = (&n.children[..], &fields[..])
                && s.nodes[*r].leaf.is_none()
                && !s.nodes[*r].children.is_empty()
            {
                let rn = &s.nodes[*r];
                {
                    {
                        out.push('{');
                        for (i, it) in items.iter().enumerate() {
                            if i > 0 {
                                out.push(',');
                            }
                            let Tree::Group(kv) = it else { continue };
                            let key = match kv.first() {
                                Some(Tree::Leaf(Value::Text(k))) => k.clone(),
                                Some(Tree::Leaf(v)) => v.render(),
                                _ => "null".into(),
                            };
                            json_string(&key, out);
                            out.push(':');
                            match (rn.children.get(1), kv.get(1)) {
                                (Some(&vn), Some(vt)) => json_field(s, vn, vt, out),
                                _ => out.push_str("null"),
                            }
                        }
                        out.push('}');
                        return;
                    }
                }
            }
            out.push('{');
            for (i, (c, f)) in n.children.iter().zip(fields).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_string(&s.nodes[*c].name, out);
                out.push(':');
                json_field(s, *c, f, out);
            }
            out.push('}');
        }
    }
}

/// A primitive value as JSON: numbers and booleans as they are, anything
/// else as a string of its text form.
pub(crate) fn json_value(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Real(f) if f.is_finite() => out.push_str(&v.render()),
        Value::Float(f) if f.is_finite() => out.push_str(&v.render()),
        Value::Numeric(d) => out.push_str(&d.to_string()),
        Value::Text(t) => json_string(t, out),
        v => json_string(&v.render(), out),
    }
}

pub(crate) fn json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_strings_escape() {
        let mut s = String::new();
        json_string("a\"b\\c\n\u{1}é", &mut s);
        assert_eq!(s, r#""a\"b\\c\n\u0001é""#);
        let mut s = String::new();
        json_value(&Value::Float(f64::NAN), &mut s);
        assert_eq!(s, r#""NaN""#);
    }
}
