// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A routine's expression compiled (PLAN.md §M30, gh #74): a tree whose
//! nodes know their type, which reads the routine's variables where they
//! are — no [`crate::expr::Ctx`], no parameters gathered, no value copied
//! to be compared.
//!
//! It answers only what is plain.  An error, a number past its range, a
//! value of another type than declared: it says [`Odd`], and
//! [`Expr::eval`] evaluates the expression from its start, as if it had
//! not been compiled — so what an expression means, and what it says when
//! it fails, is in one place.  That is free to do again: only expressions
//! that read their parameters and call immutable functions are compiled.

use std::borrow::Cow;
use std::cmp::Ordering;

use nucleus_kv::KvTxn;

use super::run::Used;
use crate::ast::{BinaryOp, UnaryOp};
use crate::expr::{Expr, check_float, in_values};
use crate::ext::{CallContext, FnRef, Registry};
use crate::types::{DataType, Value, total_cmp};

/// To be evaluated by [`Expr::eval`].
struct Odd;

/// A value, `None` for `NULL`.
type Got<T> = Result<Option<T>, Odd>;

/// What it is evaluated over.
pub(super) struct Over<'a> {
    pub(super) txn: &'a dyn KvTxn,
    pub(super) reg: &'a Registry,
    pub(super) values: &'a [Value],
}

/// A compiled expression.
pub(super) struct Code {
    what: What,
    /// Whether it calls nothing: the stack it takes is its own nodes'.
    pub(super) light: bool,
}

/// By what it gives.
enum What {
    Int(Int),
    Float(Float),
    Truth(Truth),
    Any(Any),
}

/// A variable, or a field of one.
#[derive(Clone, Copy)]
struct Place {
    slot: usize,
    field: Option<usize>,
}

/// An integer's expression.
enum Int {
    Const(i64),
    At(Place),
    Op(BinaryOp, Box<(Int, Int)>),
    /// A cast to a shorter one.
    Fit(Box<Int>, i64, i64),
    Neg(Box<Int>),
}

/// A `double precision`'s.
enum Float {
    Const(f64),
    At(Place),
    Of(Int),
    Op(BinaryOp, Box<(Float, Float)>),
    Neg(Box<Float>),
}

/// A condition's.
enum Truth {
    Const(bool),
    At(Place),
    Ints(BinaryOp, Int, Int),
    Floats(BinaryOp, Float, Float),
    Values(BinaryOp, Box<(Any, Any)>),
    And(Box<(Truth, Truth)>),
    Or(Box<(Truth, Truth)>),
    Not(Box<Truth>),
    Null(Box<Any>, bool),
    In(Box<Any>, Vec<Any>, bool),
    Of(Box<Any>),
}

/// Any other's.
enum Any {
    Const(Value),
    At(Place),
    Int(Int),
    Float(Float),
    Truth(Box<Truth>),
    Unary(UnaryOp, Box<Any>),
    Binary(BinaryOp, Box<(Any, Any)>),
    Cast(Box<Any>, DataType),
    /// `a[i]` of a variable: the element alone copied.
    Element(Place, Int),
    Case(Vec<(Truth, Any)>, Option<Box<Any>>),
    Call(FnRef, Vec<Any>),
}

impl Code {
    /// `x` compiled, its parameters the variables `used`; `None` where a
    /// node of it is not one of these.
    pub(super) fn of(x: &Expr, used: &[Used]) -> Option<Code> {
        let mut light = true;
        x.walk(&mut |x| light &= !matches!(x, Expr::Call(..)));
        Some(Code {
            what: compile(x, used)?,
            light,
        })
    }

    /// Its value; `None`: [`Expr::eval`] is to say.
    pub(super) fn value(&self, at: &Over) -> Option<Value> {
        match &self.what {
            What::Int(x) => x.get(at).map(int),
            What::Float(x) => x.get(at).map(float),
            What::Truth(x) => x.get(at).map(truth),
            What::Any(x) => x.get(at).map(Cow::into_owned),
        }
        .ok()
    }

    /// Whether it holds (`NULL` does not), where it is a condition.
    pub(super) fn holds(&self, at: &Over) -> Option<bool> {
        match &self.what {
            What::Truth(x) => x.get(at).ok().map(|t| t == Some(true)),
            _ => None,
        }
    }
}

fn int(x: Option<i64>) -> Value {
    x.map_or(Value::Null, Value::Int)
}

fn float(x: Option<f64>) -> Value {
    x.map_or(Value::Null, Value::Float)
}

fn truth(x: Option<bool>) -> Value {
    x.map_or(Value::Null, Value::Bool)
}

fn compile(x: &Expr, used: &[Used]) -> Option<What> {
    use BinaryOp::*;
    Some(match x {
        Expr::Literal(v) => constant(v.clone()),
        Expr::Param(i) => {
            let u = used.get(*i)?;
            let at = Place {
                slot: u.slot,
                field: u.field,
            };
            match u.ty {
                DataType::SmallInt | DataType::Integer | DataType::BigInt => What::Int(Int::At(at)),
                DataType::Float => What::Float(Float::At(at)),
                DataType::Bool => What::Truth(Truth::At(at)),
                // (A record's fields go with it.)
                DataType::Record | DataType::Composite(_) => return None,
                _ => What::Any(Any::At(at)),
            }
        }
        Expr::Unary(op, x) => match (op, compile(x, used)?) {
            (UnaryOp::Neg, What::Int(x)) => What::Int(Int::Neg(Box::new(x))),
            (UnaryOp::Neg, What::Float(x)) => What::Float(Float::Neg(Box::new(x))),
            (UnaryOp::Not, x) => What::Truth(Truth::Not(Box::new(x.truth()?))),
            (op, x) => What::Any(Any::Unary(*op, Box::new(x.any()))),
        },
        Expr::Binary(op, a, b) => {
            let (a, b) = (compile(a, used)?, compile(b, used)?);
            match (op, a, b) {
                (And, a, b) => What::Truth(Truth::And(Box::new((a.truth()?, b.truth()?)))),
                (Or, a, b) => What::Truth(Truth::Or(Box::new((a.truth()?, b.truth()?)))),
                (Add | Sub | Mul | Div | Mod, What::Int(a), What::Int(b)) => {
                    What::Int(Int::Op(*op, Box::new((a, b))))
                }
                (Eq | NotEq | Lt | LtEq | Gt | GtEq, What::Int(a), What::Int(b)) => {
                    What::Truth(Truth::Ints(*op, a, b))
                }
                (
                    Add | Sub | Mul | Div | Mod | Eq | NotEq | Lt | LtEq | Gt | GtEq,
                    a @ (What::Int(_) | What::Float(_)),
                    b @ (What::Int(_) | What::Float(_)),
                ) => {
                    let (a, b) = (a.float()?, b.float()?);
                    match op {
                        Add | Sub | Mul | Div | Mod => {
                            What::Float(Float::Op(*op, Box::new((a, b))))
                        }
                        _ => What::Truth(Truth::Floats(*op, a, b)),
                    }
                }
                (Eq | NotEq | Lt | LtEq | Gt | GtEq, a, b) => {
                    What::Truth(Truth::Values(*op, Box::new((a.any(), b.any()))))
                }
                (_, a, b) => What::Any(Any::Binary(*op, Box::new((a.any(), b.any())))),
            }
        }
        Expr::IsNull(x, negated) => {
            What::Truth(Truth::Null(Box::new(compile(x, used)?.any()), *negated))
        }
        Expr::InList(x, list, negated) => What::Truth(Truth::In(
            Box::new(compile(x, used)?.any()),
            anys(list, used)?,
            *negated,
        )),
        Expr::Cast(x, ty) => match (compile(x, used)?, ty) {
            (What::Int(x), DataType::BigInt) => What::Int(x),
            (What::Int(x), DataType::Integer) => {
                What::Int(Int::Fit(Box::new(x), i32::MIN.into(), i32::MAX.into()))
            }
            (What::Int(x), DataType::SmallInt) => {
                What::Int(Int::Fit(Box::new(x), i16::MIN.into(), i16::MAX.into()))
            }
            (What::Int(x), DataType::Float) => What::Float(Float::Of(x)),
            (What::Float(x), DataType::Float) => What::Float(x),
            // (Of a type that is no table's to change.)
            (What::Any(Any::Const(v)), DataType::Float | DataType::Numeric | DataType::Text) => {
                constant(v.cast(*ty).ok()?)
            }
            (_, DataType::Record | DataType::Composite(_)) => return None,
            (x, ty) => What::Any(Any::Cast(Box::new(x.any()), *ty)),
        },
        Expr::Subscript(a, i) => match (compile(a, used)?, compile(i, used)?) {
            (What::Any(Any::At(a)), What::Int(i)) => What::Any(Any::Element(a, i)),
            _ => return None,
        },
        Expr::Case {
            operand: None,
            whens,
            otherwise,
        } => What::Any(Any::Case(
            whens
                .iter()
                .map(|(w, t)| Some((compile(w, used)?.truth()?, compile(t, used)?.any())))
                .collect::<Option<_>>()?,
            match otherwise {
                Some(x) => Some(Box::new(compile(x, used)?.any())),
                None => None,
            },
        )),
        Expr::Call(f, args) => What::Any(Any::Call(f.clone(), anys(args, used)?)),
        _ => return None,
    })
}

fn anys(all: &[Expr], used: &[Used]) -> Option<Vec<Any>> {
    all.iter().map(|x| Some(compile(x, used)?.any())).collect()
}

fn constant(v: Value) -> What {
    match v {
        Value::Int(n) => What::Int(Int::Const(n)),
        Value::Float(x) => What::Float(Float::Const(x)),
        Value::Bool(b) => What::Truth(Truth::Const(b)),
        v => What::Any(Any::Const(v)),
    }
}

impl What {
    fn any(self) -> Any {
        match self {
            What::Int(x) => Any::Int(x),
            What::Float(x) => Any::Float(x),
            What::Truth(x) => Any::Truth(Box::new(x)),
            What::Any(x) => x,
        }
    }

    fn truth(self) -> Option<Truth> {
        match self {
            What::Truth(x) => Some(x),
            What::Any(x) => Some(Truth::Of(Box::new(x))),
            What::Int(_) | What::Float(_) => None,
        }
    }

    fn float(self) -> Option<Float> {
        match self {
            What::Int(x) => Some(Float::Of(x)),
            What::Float(x) => Some(x),
            _ => None,
        }
    }
}

impl Place {
    #[inline]
    fn get<'a>(self, at: &Over<'a>) -> &'a Value {
        let v = &at.values[self.slot];
        match (v, self.field) {
            (v, None) => v,
            (Value::Record(f), Some(i)) => f.get(i).unwrap_or(&Value::Null),
            (_, Some(_)) => &Value::Null,
        }
    }
}

/// Both, each evaluated: what is wrong with one is said though the other
/// is `NULL`.
#[inline]
fn both<T>(a: Got<T>, b: Got<T>) -> Got<(T, T)> {
    Ok(a?.zip(b?))
}

fn is(op: BinaryOp, o: Ordering) -> bool {
    match op {
        BinaryOp::Eq => o.is_eq(),
        BinaryOp::NotEq => o.is_ne(),
        BinaryOp::Lt => o.is_lt(),
        BinaryOp::LtEq => o.is_le(),
        BinaryOp::Gt => o.is_gt(),
        _ => o.is_ge(),
    }
}

impl Int {
    fn get(&self, at: &Over) -> Got<i64> {
        Ok(Some(match self {
            Int::Const(n) => *n,
            Int::At(p) => match p.get(at) {
                Value::Int(n) => *n,
                Value::Null => return Ok(None),
                _ => return Err(Odd),
            },
            Int::Op(op, x) => {
                let Some((a, b)) = both(x.0.get(at), x.1.get(at))? else {
                    return Ok(None);
                };
                match op {
                    BinaryOp::Add => a.checked_add(b),
                    BinaryOp::Sub => a.checked_sub(b),
                    BinaryOp::Mul => a.checked_mul(b),
                    BinaryOp::Div => a.checked_div(b),
                    // (By 0, or the least by -1.)
                    _ => a.checked_rem(b),
                }
                .ok_or(Odd)?
            }
            Int::Fit(x, least, most) => match x.get(at)? {
                Some(n) if n < *least || n > *most => return Err(Odd),
                n => return Ok(n),
            },
            Int::Neg(x) => match x.get(at)? {
                Some(n) => n.checked_neg().ok_or(Odd)?,
                None => return Ok(None),
            },
        }))
    }
}

impl Float {
    fn get(&self, at: &Over) -> Got<f64> {
        Ok(Some(match self {
            Float::Const(x) => *x,
            Float::At(p) => match p.get(at) {
                Value::Float(x) => *x,
                Value::Null => return Ok(None),
                _ => return Err(Odd),
            },
            Float::Of(x) => return Ok(x.get(at)?.map(|n| n as f64)),
            Float::Op(op, x) => {
                let Some((a, b)) = both(x.0.get(at), x.1.get(at))? else {
                    return Ok(None);
                };
                let r = match op {
                    BinaryOp::Add => a + b,
                    BinaryOp::Sub => a - b,
                    BinaryOp::Mul => a * b,
                    _ if b == 0.0 => return Err(Odd),
                    BinaryOp::Div => a / b,
                    _ => a % b,
                };
                check_float(
                    *op,
                    r.is_infinite(),
                    r == 0.0,
                    [a.is_infinite(), b.is_infinite()],
                    [a == 0.0, b == 0.0],
                )
                .map_err(|_| Odd)?;
                r
            }
            Float::Neg(x) => return Ok(x.get(at)?.map(|x| -x)),
        }))
    }
}

impl Truth {
    fn get(&self, at: &Over) -> Got<bool> {
        Ok(match self {
            Truth::Const(b) => Some(*b),
            Truth::At(p) => p.get(at).truth().map_err(|_| Odd)?,
            Truth::Ints(op, a, b) => both(a.get(at), b.get(at))?.map(|(a, b)| is(*op, a.cmp(&b))),
            Truth::Floats(op, a, b) => {
                both(a.get(at), b.get(at))?.map(|(a, b)| is(*op, total_cmp(a, b)))
            }
            Truth::Values(op, x) => {
                let (a, b) = (x.0.get(at)?, x.1.get(at)?);
                match op {
                    BinaryOp::Eq => a.sql_eq(&b).map_err(|_| Odd)?,
                    BinaryOp::NotEq => a.sql_eq(&b).map_err(|_| Odd)?.map(|e| !e),
                    op => a.sql_cmp(&b).map_err(|_| Odd)?.map(|o| is(*op, o)),
                }
            }
            Truth::And(x) => match x.0.get(at)? {
                Some(false) => Some(false),
                a => match (a, x.1.get(at)?) {
                    (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                },
            },
            Truth::Or(x) => match x.0.get(at)? {
                Some(true) => Some(true),
                a => match (a, x.1.get(at)?) {
                    (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                },
            },
            Truth::Not(x) => x.get(at)?.map(|b| !b),
            Truth::Null(x, negated) => Some(x.get(at)?.is_null() != *negated),
            Truth::In(x, list, negated) => {
                let v = x.get(at)?;
                let items = list.iter().map(|x| x.get(at));
                let items = items.collect::<Result<Vec<_>, Odd>>()?;
                in_values(&v, items.iter().map(|v| &**v), *negated)
                    .and_then(|v| v.truth())
                    .map_err(|_| Odd)?
            }
            Truth::Of(x) => x.get(at)?.truth().map_err(|_| Odd)?,
        })
    }
}

impl Any {
    fn get<'a>(&'a self, at: &Over<'a>) -> Result<Cow<'a, Value>, Odd> {
        Ok(Cow::Owned(match self {
            Any::Const(v) => return Ok(Cow::Borrowed(v)),
            Any::At(p) => return Ok(Cow::Borrowed(p.get(at))),
            Any::Int(x) => int(x.get(at)?),
            Any::Float(x) => float(x.get(at)?),
            Any::Truth(x) => truth(x.get(at)?),
            Any::Unary(op, x) => {
                crate::expr::unary(*op, x.get(at)?.into_owned()).map_err(|_| Odd)?
            }
            Any::Binary(op, x) => {
                let (a, b) = (x.0.get(at)?, x.1.get(at)?);
                crate::expr::binary(*op, a.into_owned(), b.into_owned()).map_err(|_| Odd)?
            }
            Any::Cast(x, ty) => {
                crate::enums::cast(at.txn, x.get(at)?.into_owned(), *ty).map_err(|_| Odd)?
            }
            Any::Element(p, i) => match (p.get(at), i.get(at)?) {
                (Value::Array(items), Some(n)) => {
                    let n = usize::try_from(n).ok().and_then(|n| n.checked_sub(1));
                    return Ok(match n.and_then(|n| items.get(n)) {
                        Some(v) => Cow::Borrowed(v),
                        None => Cow::Owned(Value::Null),
                    });
                }
                (Value::Null, _) | (Value::Array(_), None) => Value::Null,
                _ => return Err(Odd),
            },
            Any::Case(whens, otherwise) => {
                for (w, t) in whens {
                    if w.get(at)? == Some(true) {
                        return t.get(at);
                    }
                }
                match otherwise {
                    Some(x) => return x.get(at),
                    None => Value::Null,
                }
            }
            Any::Call(f, args) => {
                let mut given = Vec::with_capacity(args.len());
                for a in args {
                    given.push(a.get(at)?.into_owned());
                }
                if f.strict() && given.iter().any(Value::is_null) {
                    Value::Null
                } else {
                    f.call(&CallContext::new(at.txn, at.reg), &given)
                        .map_err(|_| Odd)?
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use nucleus_kv::{Database, Kv, Options, TxnOptions};
    use nucleus_platform::{Rng, SplitMix64};

    use super::*;
    use crate::expr::Ctx;

    /// The variables, a type and what it may hold there.
    fn holds(rng: &SplitMix64, ty: DataType) -> Value {
        let pick = |n: u64| rng.below(n) as usize;
        if rng.below(6) == 0 {
            return Value::Null;
        }
        match ty {
            DataType::SmallInt => Value::Int([0, 1, -7, 32767, -32768][pick(5)]),
            DataType::Integer => Value::Int([0, 1, 3, -2, 2147483647, -2147483648][pick(6)]),
            DataType::BigInt => Value::Int([0, -1, 5, i64::MAX, i64::MIN][pick(5)]),
            DataType::Float => Value::Float(
                [0.0, -0.0, 1.5, -2.0, 1e300, 1e-300, f64::NAN, f64::INFINITY][pick(8)],
            ),
            DataType::Real => Value::Real([0.0, 0.1, 3e38, -1.0][pick(4)]),
            DataType::Bool => Value::Bool(rng.below(2) == 0),
            DataType::Text => Value::Text(["", "a", "ab", "12", "t"][pick(5)].into()),
            DataType::Char => Value::Char(["a  ", "ab"][pick(2)].into()),
            DataType::Numeric => {
                let n = ["0", "1.50", "-3", "0.1"][pick(4)];
                Value::Text(n.into()).cast(DataType::Numeric).unwrap()
            }
            _ => Value::Array(vec![Value::Int(4), Value::Null, Value::Int(6)]),
        }
    }

    const TYPES: [DataType; 10] = [
        DataType::SmallInt,
        DataType::Integer,
        DataType::BigInt,
        DataType::Float,
        DataType::Real,
        DataType::Bool,
        DataType::Text,
        DataType::Char,
        DataType::Numeric,
        DataType::Array(&DataType::Integer),
    ];

    /// An expression, sensible or not.
    fn grown(rng: &SplitMix64, reg: &Registry, high: u32) -> Expr {
        use BinaryOp::*;
        let one = || Box::new(grown(rng, reg, high - 1));
        if high == 0 || rng.below(6) == 0 {
            return match rng.below(4) {
                0 => Expr::Literal(holds(rng, TYPES[rng.below(9) as usize])),
                _ => Expr::Param(rng.below(TYPES.len() as u64) as usize),
            };
        }
        match rng.below(16) {
            0..=6 => {
                let ops = [
                    Add, Sub, Mul, Div, Mod, Eq, NotEq, Lt, LtEq, Gt, GtEq, Concat,
                ];
                Expr::Binary(ops[rng.below(12) as usize], one(), one())
            }
            7 | 8 => Expr::Binary([And, Or][rng.below(2) as usize], one(), one()),
            9 => {
                let ops = [UnaryOp::Neg, UnaryOp::Not, UnaryOp::Plus, UnaryOp::BitNot];
                Expr::Unary(ops[rng.below(4) as usize], one())
            }
            10 => Expr::IsNull(one(), rng.below(2) == 0),
            11 => Expr::Cast(one(), TYPES[rng.below(9) as usize]),
            12 => Expr::Subscript(Box::new(Expr::Param(9)), one()),
            13 => Expr::InList(one(), vec![*one(), *one()].into(), rng.below(2) == 0),
            14 => Expr::Case {
                operand: None,
                whens: vec![(*one(), *one())],
                otherwise: (rng.below(2) == 0).then(one),
            },
            _ => {
                let f = ["length", "coalesce", "abs", "upper"][rng.below(4) as usize];
                let f = reg.function(f).expect("built in").clone();
                Expr::Call(f, vec![*one()])
            }
        }
    }

    /// What a compiled expression answers is what [`Expr::eval`] does; and
    /// it answers most of those that have a value.
    #[test]
    fn a_compiled_expression_gives_what_the_bound_one_does() {
        let kv = Database::open_in_memory(Options::in_memory()).unwrap();
        let txn = kv.begin(TxnOptions::read_only()).unwrap();
        let reg = Registry::builtin();
        let used: Vec<Used> = (TYPES.iter().enumerate())
            .map(|(slot, ty)| Used {
                slot,
                field: None,
                ty: *ty,
            })
            .collect();
        let (mut valued, mut answered, mut held) = (0u32, 0u32, 0u32);
        for seed in 0..60_000 {
            let rng = SplitMix64::new(seed);
            let x = grown(&rng, &reg, 1 + (seed % 4) as u32);
            let Some(code) = Code::of(&x, &used) else {
                continue;
            };
            for _ in 0..3 {
                let values: Vec<Value> = TYPES.iter().map(|t| holds(&rng, *t)).collect();
                let ctx = Ctx::new(&*txn, &reg, &values);
                let bound = x.eval(&crate::exec::env(&Vec::new(), &ctx, None));
                let at = Over {
                    txn: &*txn,
                    reg: &reg,
                    values: &values,
                };
                valued += u32::from(bound.is_ok());
                if let Some(v) = code.value(&at) {
                    answered += 1;
                    // (As they are written: a NaN is one, -0 is not 0.)
                    let same = matches!(&bound, Ok(b) if format!("{b:?}") == format!("{v:?}"));
                    assert!(
                        same,
                        "seed {seed}: {x:?} of {values:?}: {v:?}, not {bound:?}"
                    );
                }
                if let Some(h) = code.holds(&at) {
                    held += 1;
                    assert_eq!(h, bound.unwrap() == Value::Bool(true), "seed {seed}: {x:?}");
                }
            }
        }
        assert!(valued > 20_000 && held > 5_000, "{valued} {held}");
        assert!(answered * 100 > valued * 97, "{answered} of {valued}");
    }
}
