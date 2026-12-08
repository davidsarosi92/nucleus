// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The schema as GraphQL describes itself (the specification, §4):
//! `__schema` and `__type(name:)`, answered from the type system the
//! catalog's schema makes — the types the compiler takes, so tools
//! (GraphiQL, code generators) see what a request may ask.

use crate::compile::{Compiler, GraphqlError, Result};
use crate::parse::{Field, Selection};
use crate::schema::{Scalar, Schema, Table};

/// A JSON value written in its fields' order.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    /// `null`.
    Null,
    /// `true`, `false`.
    Bool(bool),
    /// A string.
    Str(String),
    /// An array.
    List(Vec<Out>),
    /// An object, in order.
    Obj(Vec<(String, Out)>),
}

impl Out {
    /// Its JSON text.
    pub fn text(&self) -> String {
        let mut s = String::new();
        self.write(&mut s);
        s
    }

    fn write(&self, s: &mut String) {
        match self {
            Out::Null => s.push_str("null"),
            Out::Bool(b) => s.push_str(if *b { "true" } else { "false" }),
            Out::Str(t) => string(s, t),
            Out::List(items) => {
                s.push('[');
                for (i, x) in items.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    x.write(s);
                }
                s.push(']');
            }
            Out::Obj(fields) => {
                s.push('{');
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    string(s, k);
                    s.push(':');
                    v.write(s);
                }
                s.push('}');
            }
        }
    }
}

/// A JSON string.
pub fn string(s: &mut String, t: &str) {
    s.push('"');
    for c in t.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            c if (c as u32) < 0x20 => s.push_str(&format!("\\u{:04x}", c as u32)),
            c => s.push(c),
        }
    }
    s.push('"');
}

fn text(t: &str) -> Out {
    Out::Str(t.to_string())
}

fn opt(t: Option<&str>) -> Out {
    t.map_or(Out::Null, text)
}

/// A type reference.
#[derive(Clone, Debug, PartialEq)]
pub enum TypeRef {
    /// A named type.
    Named(String),
    /// A list.
    List(Box<TypeRef>),
    /// Never null.
    NonNull(Box<TypeRef>),
}

fn named(n: &str) -> TypeRef {
    TypeRef::Named(n.into())
}

fn non_null(t: TypeRef) -> TypeRef {
    TypeRef::NonNull(Box::new(t))
}

fn list(t: TypeRef) -> TypeRef {
    TypeRef::List(Box::new(t))
}

/// A type's kind (`__TypeKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `SCALAR`.
    Scalar,
    /// `OBJECT`.
    Object,
    /// `INPUT_OBJECT`.
    InputObject,
    /// `ENUM`.
    Enum,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Scalar => "SCALAR",
            Kind::Object => "OBJECT",
            Kind::InputObject => "INPUT_OBJECT",
            Kind::Enum => "ENUM",
        }
    }
}

/// A named type of the schema.
#[derive(Clone, Debug)]
pub struct TypeDef {
    /// Its kind.
    pub kind: Kind,
    /// Its name.
    pub name: String,
    /// Its description.
    pub description: Option<String>,
    /// An object's fields.
    pub fields: Vec<FieldDef>,
    /// An input object's fields.
    pub inputs: Vec<InputDef>,
    /// An enum's values and their descriptions.
    pub values: Vec<(String, Option<String>)>,
}

impl TypeDef {
    fn new(kind: Kind, name: &str, description: Option<&str>) -> Self {
        Self {
            kind,
            name: name.into(),
            description: description.map(str::to_string),
            fields: Vec::new(),
            inputs: Vec::new(),
            values: Vec::new(),
        }
    }
}

/// A field of an object type.
#[derive(Clone, Debug)]
pub struct FieldDef {
    /// Its name.
    pub name: String,
    /// Its description.
    pub description: Option<String>,
    /// Its arguments.
    pub args: Vec<InputDef>,
    /// Its type.
    pub ty: TypeRef,
}

fn field(name: &str, ty: TypeRef, description: Option<&str>, args: Vec<InputDef>) -> FieldDef {
    FieldDef {
        name: name.into(),
        description: description.map(str::to_string),
        args,
        ty,
    }
}

/// An argument, or an input object's field.
#[derive(Clone, Debug)]
pub struct InputDef {
    /// Its name.
    pub name: String,
    /// Its description.
    pub description: Option<String>,
    /// Its type.
    pub ty: TypeRef,
    /// Its default, as GraphQL writes it.
    pub default: Option<String>,
}

fn input(name: &str, ty: TypeRef, description: Option<&str>) -> InputDef {
    InputDef {
        name: name.into(),
        description: description.map(str::to_string),
        ty,
        default: None,
    }
}

/// The arguments of a list of a table's rows.
fn list_args(t: &Table) -> Vec<InputDef> {
    vec![
        input(
            "where",
            named(&format!("{}_bool_exp", t.name)),
            Some("Which rows."),
        ),
        input(
            "order_by",
            list(non_null(named(&format!("{}_order_by", t.name)))),
            Some("In what order: an object per key, in turn."),
        ),
        input("limit", named("Int"), Some("At most this many rows.")),
        input("offset", named("Int"), Some("Skip this many rows first.")),
    ]
}

/// A column's type.
fn column_type(c: &crate::schema::Column) -> TypeRef {
    let mut t = named(c.scalar.name());
    if c.list {
        t = list(t);
    }
    if !c.nullable {
        t = non_null(t);
    }
    t
}

/// The type system of `schema`: its types, in order, the introspection
/// types last.
pub fn types(schema: &Schema) -> Vec<TypeDef> {
    let mut out = Vec::new();
    let mut query = TypeDef::new(
        Kind::Object,
        "Query",
        Some("The tables, and their rows by key."),
    );
    for t in &schema.tables {
        query.fields.push(field(
            &t.name,
            non_null(list(non_null(named(&t.name)))),
            Some(&format!("The rows of \"{}\".", t.sql)),
            list_args(t),
        ));
        if !t.primary_key.is_empty() {
            let args = t
                .primary_key
                .iter()
                .map(|&i| {
                    let c = &t.columns[i];
                    input(&c.name, non_null(named(c.scalar.name())), None)
                })
                .collect();
            query.fields.push(field(
                &format!("{}_by_pk", t.name),
                named(&t.name),
                Some(&format!("A row of \"{}\" by its primary key.", t.sql)),
                args,
            ));
        }
    }
    // Subscriptions (§M16.6b G3, over a WebSocket): the query's fields,
    // their answers sent again after each change.
    let mut subscription = query.clone();
    subscription.name = "Subscription".into();
    subscription.description = Some(
        "The tables, and their rows by key, sent again after each change (over a WebSocket)."
            .into(),
    );
    out.push(query);
    if !schema.tables.is_empty() {
        out.push(mutation(schema));
        out.push(subscription);
    }
    for t in &schema.tables {
        out.extend(mutation_types(t));
    }
    for t in &schema.tables {
        let mut obj = TypeDef::new(Kind::Object, &t.name, t.description.as_deref());
        for c in &t.columns {
            obj.fields.push(field(
                &c.name,
                column_type(c),
                c.description.as_deref(),
                Vec::new(),
            ));
        }
        for r in &t.relations {
            let target = &schema.tables[r.table];
            if r.many {
                obj.fields.push(field(
                    &r.name,
                    non_null(list(non_null(named(&target.name)))),
                    Some(&format!(
                        "The rows of \"{}\" that refer to this one.",
                        target.sql
                    )),
                    list_args(target),
                ));
            } else {
                let ty = named(&target.name);
                obj.fields.push(field(
                    &r.name,
                    if r.nullable { ty } else { non_null(ty) },
                    Some(&format!(
                        "The row of \"{}\" this one refers to.",
                        target.sql
                    )),
                    Vec::new(),
                ));
            }
        }
        out.push(obj);
        let exp = format!("{}_bool_exp", t.name);
        let mut b = TypeDef::new(
            Kind::InputObject,
            &exp,
            Some(&format!("A condition on the rows of \"{}\".", t.sql)),
        );
        b.inputs.push(input(
            "_and",
            list(non_null(named(&exp))),
            Some("All of these."),
        ));
        b.inputs.push(input(
            "_or",
            list(non_null(named(&exp))),
            Some("Any of these."),
        ));
        b.inputs.push(input("_not", named(&exp), Some("Not this.")));
        for c in &t.columns {
            let cmp = if c.list {
                format!("{}_array_comparison_exp", c.scalar.name())
            } else {
                format!("{}_comparison_exp", c.scalar.name())
            };
            b.inputs.push(input(&c.name, named(&cmp), None));
        }
        for r in &t.relations {
            let target = &schema.tables[r.table];
            b.inputs.push(input(
                &r.name,
                named(&format!("{}_bool_exp", target.name)),
                Some(if r.many {
                    "Some row it leads to meets this."
                } else {
                    "The row it leads to meets this."
                }),
            ));
        }
        out.push(b);
        let mut o = TypeDef::new(
            Kind::InputObject,
            &format!("{}_order_by", t.name),
            Some(&format!("An ordering of the rows of \"{}\".", t.sql)),
        );
        for c in &t.columns {
            o.inputs.push(input(&c.name, named("order_by"), None));
        }
        for r in t.relations.iter().filter(|r| !r.many) {
            let target = &schema.tables[r.table];
            o.inputs.push(input(
                &r.name,
                named(&format!("{}_order_by", target.name)),
                None,
            ));
        }
        out.push(o);
    }
    let mut order = TypeDef::new(Kind::Enum, "order_by", Some("A column's direction."));
    for (v, d) in [
        ("asc", "Ascending, nulls last."),
        ("asc_nulls_first", "Ascending, nulls first."),
        ("asc_nulls_last", "Ascending, nulls last."),
        ("desc", "Descending, nulls first."),
        ("desc_nulls_first", "Descending, nulls first."),
        ("desc_nulls_last", "Descending, nulls last."),
    ] {
        order.values.push((v.into(), Some(d.into())));
    }
    out.push(order);
    for s in schema.scalars() {
        out.push(comparison(&s));
        let mut a = TypeDef::new(
            Kind::InputObject,
            &format!("{}_array_comparison_exp", s.name()),
            Some("A condition on a list column."),
        );
        a.inputs.push(input("_is_null", named("Boolean"), None));
        out.push(a);
        let description = match &s {
            Scalar::Named(n) => Some(format!("The database's \"{n}\", as its JSON writes it.")),
            _ => None,
        };
        out.push(TypeDef::new(Kind::Scalar, s.name(), description.as_deref()));
    }
    out.extend(introspection_types());
    out
}

/// A column as an input: its type, never required.
fn input_type(c: &crate::schema::Column) -> TypeRef {
    let t = named(c.scalar.name());
    if c.list { list(t) } else { t }
}

/// The root of mutations (§M16.6b G2).
fn mutation(schema: &Schema) -> TypeDef {
    let mut m = TypeDef::new(
        Kind::Object,
        "Mutation",
        Some("Rows inserted, updated and deleted: a request's in order, in one transaction."),
    );
    for t in &schema.tables {
        let n = &t.name;
        let response = || named(&format!("{n}_mutation_response"));
        let conflict = || {
            input(
                "on_conflict",
                named(&format!("{n}_on_conflict")),
                Some("What a row that conflicts with a constraint does instead."),
            )
        };
        let changes = || {
            let mut a = vec![input(
                "_set",
                named(&format!("{n}_set_input")),
                Some("Columns set to these values."),
            )];
            if t.columns.iter().any(|c| c.numeric()) {
                a.push(input(
                    "_inc",
                    named(&format!("{n}_inc_input")),
                    Some("Columns increased by these."),
                ));
            }
            a
        };
        let where_ = || {
            input(
                "where",
                non_null(named(&format!("{n}_bool_exp"))),
                Some("Which rows."),
            )
        };
        let mut insert_args = vec![input(
            "objects",
            non_null(list(non_null(named(&format!("{n}_insert_input"))))),
            Some("The rows."),
        )];
        let mut one_args = vec![input(
            "object",
            non_null(named(&format!("{n}_insert_input"))),
            Some("The row."),
        )];
        if !t.constraints.is_empty() {
            insert_args.push(conflict());
            one_args.push(conflict());
        }
        m.fields.push(field(
            &format!("insert_{n}"),
            response(),
            Some(&format!("Rows inserted into \"{}\".", t.sql)),
            insert_args,
        ));
        m.fields.push(field(
            &format!("insert_{n}_one"),
            named(n),
            Some(&format!("A row inserted into \"{}\".", t.sql)),
            one_args,
        ));
        let mut args = vec![where_()];
        args.extend(changes());
        m.fields.push(field(
            &format!("update_{n}"),
            response(),
            Some(&format!("Rows of \"{}\" updated.", t.sql)),
            args,
        ));
        if !t.primary_key.is_empty() {
            let mut args = vec![input(
                "pk_columns",
                non_null(named(&format!("{n}_pk_columns_input"))),
                Some("The row's primary key."),
            )];
            args.extend(changes());
            m.fields.push(field(
                &format!("update_{n}_by_pk"),
                named(n),
                Some(&format!(
                    "A row of \"{}\" updated, by its primary key.",
                    t.sql
                )),
                args,
            ));
        }
        m.fields.push(field(
            &format!("delete_{n}"),
            response(),
            Some(&format!("Rows of \"{}\" deleted.", t.sql)),
            vec![where_()],
        ));
        if !t.primary_key.is_empty() {
            let args = t
                .primary_key
                .iter()
                .map(|&i| {
                    let c = &t.columns[i];
                    input(&c.name, non_null(named(c.scalar.name())), None)
                })
                .collect();
            m.fields.push(field(
                &format!("delete_{n}_by_pk"),
                named(n),
                Some(&format!(
                    "A row of \"{}\" deleted, by its primary key.",
                    t.sql
                )),
                args,
            ));
        }
    }
    m
}

/// A table's types for mutations: its response, inputs and enums.
fn mutation_types(t: &Table) -> Vec<TypeDef> {
    let n = &t.name;
    let mut out = Vec::new();
    let mut r = TypeDef::new(
        Kind::Object,
        &format!("{n}_mutation_response"),
        Some(&format!("The rows of \"{}\" a mutation changed.", t.sql)),
    );
    r.fields.push(field(
        "affected_rows",
        non_null(named("Int")),
        Some("How many."),
        Vec::new(),
    ));
    r.fields.push(field(
        "returning",
        non_null(list(non_null(named(n)))),
        Some("The rows, as the mutation left them."),
        Vec::new(),
    ));
    out.push(r);
    let columns_input =
        |name: String, description: &str, keep: &dyn Fn(&crate::schema::Column) -> bool| {
            let mut i = TypeDef::new(Kind::InputObject, &name, Some(description));
            for c in t.columns.iter().filter(|c| keep(c)) {
                i.inputs
                    .push(input(&c.name, input_type(c), c.description.as_deref()));
            }
            i
        };
    out.push(columns_input(
        format!("{n}_insert_input"),
        "A row to insert: a column left out takes its default.",
        &|_| true,
    ));
    out.push(columns_input(
        format!("{n}_set_input"),
        "Columns' new values.",
        &|_| true,
    ));
    if t.columns.iter().any(|c| c.numeric()) {
        out.push(columns_input(
            format!("{n}_inc_input"),
            "What to add to numeric columns.",
            &|c| c.numeric(),
        ));
    }
    if !t.primary_key.is_empty() {
        let mut k = TypeDef::new(
            Kind::InputObject,
            &format!("{n}_pk_columns_input"),
            Some("A row's primary key."),
        );
        for &i in &t.primary_key {
            let c = &t.columns[i];
            k.inputs
                .push(input(&c.name, non_null(named(c.scalar.name())), None));
        }
        out.push(k);
    }
    if !t.constraints.is_empty() {
        let mut o = TypeDef::new(
            Kind::InputObject,
            &format!("{n}_on_conflict"),
            Some(
                "On a conflict with `constraint`: these columns updated from the row inserted (where `where` holds), or, with none, the row left out.",
            ),
        );
        o.inputs.push(input(
            "constraint",
            non_null(named(&format!("{n}_constraint"))),
            None,
        ));
        let mut u = input(
            "update_columns",
            non_null(list(non_null(named(&format!("{n}_update_column"))))),
            None,
        );
        u.default = Some("[]".into());
        o.inputs.push(u);
        o.inputs
            .push(input("where", named(&format!("{n}_bool_exp")), None));
        out.push(o);
        let mut e = TypeDef::new(
            Kind::Enum,
            &format!("{n}_constraint"),
            Some(&format!("The unique constraints of \"{}\".", t.sql)),
        );
        for c in &t.constraints {
            e.values.push((c.clone(), None));
        }
        out.push(e);
    }
    let mut e = TypeDef::new(
        Kind::Enum,
        &format!("{n}_update_column"),
        Some(&format!("The columns of \"{}\".", t.sql)),
    );
    for c in &t.columns {
        e.values.push((c.name.clone(), None));
    }
    out.push(e);
    out
}

/// `<Scalar>_comparison_exp`.
fn comparison(s: &Scalar) -> TypeDef {
    let mut c = TypeDef::new(
        Kind::InputObject,
        &format!("{}_comparison_exp", s.name()),
        Some(&format!("A condition on a value of type \"{}\".", s.name())),
    );
    let me = || named(s.name());
    for op in ["_eq", "_neq", "_gt", "_gte", "_lt", "_lte"] {
        c.inputs.push(input(op, me(), None));
    }
    c.inputs.push(input("_in", list(non_null(me())), None));
    c.inputs.push(input("_nin", list(non_null(me())), None));
    c.inputs.push(input("_is_null", named("Boolean"), None));
    if s.textual() {
        for op in ["_like", "_nlike", "_ilike", "_nilike"] {
            c.inputs.push(input(op, named("String"), None));
        }
    }
    c
}

/// The introspection types (§4.5).
fn introspection_types() -> Vec<TypeDef> {
    let s = |n: &str| named(n);
    let nn = |t: TypeRef| non_null(t);
    let deprecated = || {
        let mut i = input("includeDeprecated", named("Boolean"), None);
        i.default = Some("false".into());
        vec![i]
    };
    let mut schema = TypeDef::new(Kind::Object, "__Schema", None);
    schema.fields = vec![
        field("description", s("String"), None, vec![]),
        field("types", nn(list(nn(s("__Type")))), None, vec![]),
        field("queryType", nn(s("__Type")), None, vec![]),
        field("mutationType", s("__Type"), None, vec![]),
        field("subscriptionType", s("__Type"), None, vec![]),
        field("directives", nn(list(nn(s("__Directive")))), None, vec![]),
    ];
    let mut ty = TypeDef::new(Kind::Object, "__Type", None);
    ty.fields = vec![
        field("kind", nn(s("__TypeKind")), None, vec![]),
        field("name", s("String"), None, vec![]),
        field("description", s("String"), None, vec![]),
        field("specifiedByURL", s("String"), None, vec![]),
        field("fields", list(nn(s("__Field"))), None, deprecated()),
        field("interfaces", list(nn(s("__Type"))), None, vec![]),
        field("possibleTypes", list(nn(s("__Type"))), None, vec![]),
        field("enumValues", list(nn(s("__EnumValue"))), None, deprecated()),
        field(
            "inputFields",
            list(nn(s("__InputValue"))),
            None,
            deprecated(),
        ),
        field("ofType", s("__Type"), None, vec![]),
    ];
    let mut f = TypeDef::new(Kind::Object, "__Field", None);
    f.fields = vec![
        field("name", nn(s("String")), None, vec![]),
        field("description", s("String"), None, vec![]),
        field("args", nn(list(nn(s("__InputValue")))), None, deprecated()),
        field("type", nn(s("__Type")), None, vec![]),
        field("isDeprecated", nn(s("Boolean")), None, vec![]),
        field("deprecationReason", s("String"), None, vec![]),
    ];
    let mut iv = TypeDef::new(Kind::Object, "__InputValue", None);
    iv.fields = vec![
        field("name", nn(s("String")), None, vec![]),
        field("description", s("String"), None, vec![]),
        field("type", nn(s("__Type")), None, vec![]),
        field("defaultValue", s("String"), None, vec![]),
        field("isDeprecated", nn(s("Boolean")), None, vec![]),
        field("deprecationReason", s("String"), None, vec![]),
    ];
    let mut ev = TypeDef::new(Kind::Object, "__EnumValue", None);
    ev.fields = vec![
        field("name", nn(s("String")), None, vec![]),
        field("description", s("String"), None, vec![]),
        field("isDeprecated", nn(s("Boolean")), None, vec![]),
        field("deprecationReason", s("String"), None, vec![]),
    ];
    let mut d = TypeDef::new(Kind::Object, "__Directive", None);
    d.fields = vec![
        field("name", nn(s("String")), None, vec![]),
        field("description", s("String"), None, vec![]),
        field(
            "locations",
            nn(list(nn(s("__DirectiveLocation")))),
            None,
            vec![],
        ),
        field("args", nn(list(nn(s("__InputValue")))), None, deprecated()),
        field("isRepeatable", nn(s("Boolean")), None, vec![]),
    ];
    let mut kind = TypeDef::new(Kind::Enum, "__TypeKind", None);
    for k in [
        "SCALAR",
        "OBJECT",
        "INTERFACE",
        "UNION",
        "ENUM",
        "INPUT_OBJECT",
        "LIST",
        "NON_NULL",
    ] {
        kind.values.push((k.into(), None));
    }
    let mut loc = TypeDef::new(Kind::Enum, "__DirectiveLocation", None);
    for l in [
        "QUERY",
        "MUTATION",
        "SUBSCRIPTION",
        "FIELD",
        "FRAGMENT_DEFINITION",
        "FRAGMENT_SPREAD",
        "INLINE_FRAGMENT",
        "VARIABLE_DEFINITION",
    ] {
        loc.values.push((l.into(), None));
    }
    vec![schema, ty, f, iv, ev, d, kind, loc]
}

/// What introspection resolves fields on.
enum Node<'t> {
    Schema,
    Type(&'t TypeRef),
    Named(&'t TypeDef),
    Field(&'t FieldDef),
    Input(&'t InputDef),
    Value(&'t (String, Option<String>)),
    Directive(&'static str),
}

struct Types {
    defs: Vec<TypeDef>,
    refs: Vec<TypeRef>,
}

/// Answers `__schema` or `__type(name:)` selecting `selection`.
pub(crate) fn answer(c: &mut Compiler<'_>, f: &Field, selection: &[Selection]) -> Result<Out> {
    let defs = types(c.schema);
    let refs = defs.iter().map(|d| named(&d.name)).collect();
    let types = Types { defs, refs };
    if f.name == "__schema" {
        return resolve(c, &types, &Node::Schema, f, selection);
    }
    let name = match f.argument("name").map(|v| c.resolve(v)).transpose()? {
        Some(serde_json::Value::String(n)) => n,
        _ => {
            return Err(GraphqlError::at(
                f,
                "Field \"__type\" argument \"name\" of type \"String!\" is required.",
            ));
        }
    };
    match types.defs.iter().find(|d| d.name == name) {
        Some(d) => resolve(c, &types, &Node::Named(d), f, selection),
        None => Ok(Out::Null),
    }
}

fn type_name(n: &Node<'_>) -> &'static str {
    match n {
        Node::Schema => "__Schema",
        Node::Type(_) | Node::Named(_) => "__Type",
        Node::Field(_) => "__Field",
        Node::Input(_) => "__InputValue",
        Node::Value(_) => "__EnumValue",
        Node::Directive(_) => "__Directive",
    }
}

fn resolve(
    c: &mut Compiler<'_>,
    types: &Types,
    node: &Node<'_>,
    at: &Field,
    selection: &[Selection],
) -> Result<Out> {
    if selection.is_empty() {
        return Err(GraphqlError::at(
            at,
            format!(
                "Field \"{}\" of type \"{}\" must have a selection of subfields.",
                at.name,
                type_name(node)
            ),
        ));
    }
    // A named reference is its definition.
    let node = match node {
        Node::Type(TypeRef::Named(n)) => match types.defs.iter().find(|d| &d.name == n) {
            Some(d) => Node::Named(d),
            None => return Ok(Out::Null),
        },
        Node::Type(t) => Node::Type(t),
        Node::Schema => Node::Schema,
        Node::Named(d) => Node::Named(d),
        Node::Field(f) => Node::Field(f),
        Node::Input(i) => Node::Input(i),
        Node::Value(v) => Node::Value(v),
        Node::Directive(d) => Node::Directive(d),
    };
    let mut out = Vec::new();
    for (key, fields) in c.collect(selection, type_name(&node))? {
        let f = fields[0];
        let sub = Compiler::merged(&fields);
        let many = |c: &mut Compiler<'_>, nodes: Vec<Node<'_>>| -> Result<Out> {
            Ok(Out::List(
                nodes
                    .iter()
                    .map(|n| resolve(c, types, n, f, &sub))
                    .collect::<Result<_>>()?,
            ))
        };
        let one = |c: &mut Compiler<'_>, n: Node<'_>| resolve(c, types, &n, f, &sub);
        let value = match (&node, f.name.as_str()) {
            (_, "__typename") => text(type_name(&node)),
            (Node::Schema, "description") => Out::Null,
            (Node::Schema, "types") => many(c, types.refs.iter().map(Node::Type).collect())?,
            (Node::Schema, "queryType") => one(c, Node::Named(&types.defs[0]))?,
            (Node::Schema, "mutationType") => {
                match types.defs.iter().find(|d| d.name == "Mutation") {
                    Some(d) => one(c, Node::Named(d))?,
                    None => Out::Null,
                }
            }
            (Node::Schema, "subscriptionType") => {
                match types.defs.iter().find(|d| d.name == "Subscription") {
                    Some(d) => one(c, Node::Named(d))?,
                    None => Out::Null,
                }
            }
            (Node::Schema, "directives") => {
                many(c, vec![Node::Directive("include"), Node::Directive("skip")])?
            }
            (Node::Type(t), name) => match (t, name) {
                (TypeRef::List(_), "kind") => text("LIST"),
                (TypeRef::NonNull(_), "kind") => text("NON_NULL"),
                (TypeRef::List(inner) | TypeRef::NonNull(inner), "ofType") => {
                    one(c, Node::Type(inner))?
                }
                (_, "fields" | "interfaces" | "possibleTypes" | "enumValues" | "inputFields") => {
                    Out::Null
                }
                (_, "name" | "description" | "specifiedByURL") => Out::Null,
                _ => return Err(unknown(f, "__Type")),
            },
            (Node::Named(d), name) => match name {
                "kind" => text(d.kind.name()),
                "name" => text(&d.name),
                "description" => opt(d.description.as_deref()),
                "specifiedByURL" | "ofType" => Out::Null,
                "fields" if d.kind == Kind::Object => {
                    many(c, d.fields.iter().map(Node::Field).collect())?
                }
                "interfaces" if d.kind == Kind::Object => Out::List(Vec::new()),
                "inputFields" if d.kind == Kind::InputObject => {
                    many(c, d.inputs.iter().map(Node::Input).collect())?
                }
                "enumValues" if d.kind == Kind::Enum => {
                    many(c, d.values.iter().map(Node::Value).collect())?
                }
                "fields" | "interfaces" | "possibleTypes" | "enumValues" | "inputFields" => {
                    Out::Null
                }
                _ => return Err(unknown(f, "__Type")),
            },
            (Node::Field(x), name) => match name {
                "name" => text(&x.name),
                "description" => opt(x.description.as_deref()),
                "args" => many(c, x.args.iter().map(Node::Input).collect())?,
                "type" => one(c, Node::Type(&x.ty))?,
                "isDeprecated" => Out::Bool(false),
                "deprecationReason" => Out::Null,
                _ => return Err(unknown(f, "__Field")),
            },
            (Node::Input(x), name) => match name {
                "name" => text(&x.name),
                "description" => opt(x.description.as_deref()),
                "type" => one(c, Node::Type(&x.ty))?,
                "defaultValue" => opt(x.default.as_deref()),
                "isDeprecated" => Out::Bool(false),
                "deprecationReason" => Out::Null,
                _ => return Err(unknown(f, "__InputValue")),
            },
            (Node::Value(v), name) => match name {
                "name" => text(&v.0),
                "description" => opt(v.1.as_deref()),
                "isDeprecated" => Out::Bool(false),
                "deprecationReason" => Out::Null,
                _ => return Err(unknown(f, "__EnumValue")),
            },
            (Node::Directive(d), name) => match name {
                "name" => text(d),
                "description" => text(if *d == "skip" {
                    "Leaves this out if the argument is true."
                } else {
                    "Takes this in only if the argument is true."
                }),
                "locations" => Out::List(
                    ["FIELD", "FRAGMENT_SPREAD", "INLINE_FRAGMENT"]
                        .into_iter()
                        .map(text)
                        .collect(),
                ),
                "args" => {
                    let arg = input("if", non_null(named("Boolean")), None);
                    Out::List(vec![resolve(c, types, &Node::Input(&arg), f, &sub)?])
                }
                "isRepeatable" => Out::Bool(false),
                _ => return Err(unknown(f, "__Directive")),
            },
            (Node::Schema, _) => return Err(unknown(f, "__Schema")),
        };
        out.push((key, value));
    }
    Ok(Out::Obj(out))
}

fn unknown(f: &Field, on: &str) -> GraphqlError {
    GraphqlError::at(
        f,
        format!("Cannot query field \"{}\" on type \"{on}\".", f.name),
    )
}

#[cfg(test)]
mod tests {
    use crate::compile::{Limits, Part, compile, operation};
    use crate::parse::parse;
    use crate::schema::Schema;
    use crate::schema::tests::blog;

    fn ask(q: &str) -> serde_json::Value {
        let schema = Schema::new(&blog());
        let doc = parse(q).unwrap();
        let op = operation(&doc, None).unwrap();
        let p = compile(
            &schema,
            &doc,
            op,
            &serde_json::Map::new(),
            Limits::default(),
        )
        .unwrap();
        let Part::Json(j) = &p.parts[0].1 else {
            panic!()
        };
        serde_json::from_str(j).unwrap()
    }

    #[test]
    fn the_schema_describes_itself() {
        let s = ask(
            "{ __schema { queryType { name } subscriptionType { name fields { name } } types { kind name } directives { name args { name type { kind ofType { name } } } } } }",
        );
        assert_eq!(s["queryType"]["name"], "Query");
        assert_eq!(s["subscriptionType"]["name"], "Subscription");
        let fields: Vec<&str> = s["subscriptionType"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert!(
            fields.contains(&"posts") && fields.contains(&"posts_by_pk"),
            "{fields:?}"
        );
        let names: Vec<&str> = s["types"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for n in [
            "Query",
            "posts",
            "posts_bool_exp",
            "posts_order_by",
            "order_by",
            "Int_comparison_exp",
            "String_comparison_exp",
            "bigint",
            "__Schema",
            "__TypeKind",
        ] {
            assert!(names.contains(&n), "{n} in {names:?}");
        }
        assert_eq!(s["directives"][1]["name"], "skip");
        assert_eq!(s["directives"][1]["args"][0]["type"]["kind"], "NON_NULL");
        assert_eq!(
            s["directives"][1]["args"][0]["type"]["ofType"]["name"],
            "Boolean"
        );
    }

    #[test]
    fn a_type_by_name() {
        let t = ask(
            r#"{ __type(name: "posts") { kind name ...F } } fragment F on __Type { fields { name type { kind name ofType { kind name } } args { name } } }"#,
        );
        assert_eq!(t["kind"], "OBJECT");
        let fields = t["fields"].as_array().unwrap();
        let author = fields.iter().find(|f| f["name"] == "author").unwrap();
        assert_eq!(author["type"]["kind"], "OBJECT");
        let title = fields.iter().find(|f| f["name"] == "title").unwrap();
        assert_eq!(title["type"]["kind"], "NON_NULL");
        assert_eq!(title["type"]["ofType"]["name"], "String");
        let a = ask(r#"{ __type(name: "authors") { fields { name args { name } } } }"#);
        let posts = a["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "posts")
            .unwrap();
        assert_eq!(posts["args"].as_array().unwrap().len(), 4);
        assert_eq!(
            ask(r#"{ __type(name: "nope") { name } }"#),
            serde_json::Value::Null
        );
        let e = ask(r#"{ __type(name: "order_by") { enumValues { name } inputFields { name } } }"#);
        assert_eq!(e["enumValues"][0]["name"], "asc");
        assert!(e["inputFields"].is_null());
    }
}
