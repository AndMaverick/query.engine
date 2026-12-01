//! Bound (resolved and typed) expressions plus traversal helpers.

use super::logical::LogicalPlan;
use super::physical::PhysicalPlan;
use crate::sql::ast::BinOp;
use crate::value::*;
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarFn {
    Abs,
    Length,
    Lower,
    Upper,
    Substr,
    Trim,
    Ltrim,
    Rtrim,
    Replace,
    Round,
    Coalesce,
    NullIf,
    Least,
    Greatest,
    Instr,
}

impl ScalarFn {
    pub fn name(self) -> &'static str {
        match self {
            ScalarFn::Abs => "abs",
            ScalarFn::Length => "length",
            ScalarFn::Lower => "lower",
            ScalarFn::Upper => "upper",
            ScalarFn::Substr => "substr",
            ScalarFn::Trim => "trim",
            ScalarFn::Ltrim => "ltrim",
            ScalarFn::Rtrim => "rtrim",
            ScalarFn::Replace => "replace",
            ScalarFn::Round => "round",
            ScalarFn::Coalesce => "coalesce",
            ScalarFn::NullIf => "nullif",
            ScalarFn::Least => "min",
            ScalarFn::Greatest => "max",
            ScalarFn::Instr => "instr",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggFn {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFn {
    pub fn name(self) -> &'static str {
        match self {
            AggFn::CountStar => "count(*)",
            AggFn::Count => "count",
            AggFn::Sum => "sum",
            AggFn::Avg => "avg",
            AggFn::Min => "min",
            AggFn::Max => "max",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubKind {
    Scalar,
    Exists,
    In,
}

pub enum SubResult {
    Scalar(Value),
    Exists(bool),
    Set { values: HashSet<GroupKey>, has_null: bool },
}

#[derive(Clone, Debug)]
pub enum SubPlan {
    Logical(Box<LogicalPlan>),
    Physical(Box<PhysicalPlan>),
}

/// Uncorrelated subquery used as an expression. Its result is computed once per
/// execution before the surrounding plan runs.
#[derive(Debug)]
pub struct SubqueryExpr {
    pub kind: SubKind,
    pub negated: bool,
    /// Left operand of `IN` (an expression over the outer row).
    pub test: Option<Expr>,
    pub plan: SubPlan,
    pub cell: OnceLock<SubResult>,
}

impl std::fmt::Debug for SubResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubResult")
    }
}

#[derive(Clone, Debug)]
pub enum Expr {
    Literal(Value),
    /// Column of the operator's input row.
    Column(usize),
    /// Column of the enclosing query's row (only present inside correlated subquery plans).
    OuterRef(usize),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Binary { op: BinOp, left: Box<Expr>, right: Box<Expr> },
    IsNull { expr: Box<Expr>, negated: bool },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool },
    Like { expr: Box<Expr>, pattern: Box<Expr>, negated: bool },
    Case { whens: Vec<(Expr, Expr)>, else_expr: Option<Box<Expr>> },
    Cast { expr: Box<Expr>, to: DataType },
    Func { func: ScalarFn, args: Vec<Expr> },
    Subquery(Arc<SubqueryExpr>),
}

impl PartialEq for Expr {
    fn eq(&self, o: &Expr) -> bool {
        use Expr::*;
        match (self, o) {
            (Literal(a), Literal(b)) => a == b,
            (Column(a), Column(b)) | (OuterRef(a), OuterRef(b)) => a == b,
            (Not(a), Not(b)) | (Neg(a), Neg(b)) => a == b,
            (Binary { op: o1, left: l1, right: r1 }, Binary { op: o2, left: l2, right: r2 }) => o1 == o2 && l1 == l2 && r1 == r2,
            (IsNull { expr: a, negated: n1 }, IsNull { expr: b, negated: n2 }) => a == b && n1 == n2,
            (InList { expr: a, list: l1, negated: n1 }, InList { expr: b, list: l2, negated: n2 }) => a == b && l1 == l2 && n1 == n2,
            (Like { expr: a, pattern: p1, negated: n1 }, Like { expr: b, pattern: p2, negated: n2 }) => a == b && p1 == p2 && n1 == n2,
            (Case { whens: w1, else_expr: e1 }, Case { whens: w2, else_expr: e2 }) => w1 == w2 && e1 == e2,
            (Cast { expr: a, to: t1 }, Cast { expr: b, to: t2 }) => a == b && t1 == t2,
            (Func { func: f1, args: a1 }, Func { func: f2, args: a2 }) => f1 == f2 && a1 == a2,
            (Subquery(a), Subquery(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Expr {
    pub fn lit(v: Value) -> Expr {
        Expr::Literal(v)
    }
    pub fn col(i: usize) -> Expr {
        Expr::Column(i)
    }
    pub fn binary(op: BinOp, l: Expr, r: Expr) -> Expr {
        Expr::Binary { op, left: Box::new(l), right: Box::new(r) }
    }
    pub fn and(l: Expr, r: Expr) -> Expr {
        Expr::binary(BinOp::And, l, r)
    }
    pub fn is_literal(&self) -> bool {
        matches!(self, Expr::Literal(_))
    }
    pub fn as_literal(&self) -> Option<&Value> {
        match self {
            Expr::Literal(v) => Some(v),
            _ => None,
        }
    }

    pub fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Literal(_) | Expr::Column(_) | Expr::OuterRef(_) => vec![],
            Expr::Not(e) | Expr::Neg(e) => vec![e],
            Expr::Binary { left, right, .. } => vec![left, right],
            Expr::IsNull { expr, .. } => vec![expr],
            Expr::InList { expr, list, .. } => std::iter::once(&**expr).chain(list.iter()).collect(),
            Expr::Like { expr, pattern, .. } => vec![expr, pattern],
            Expr::Case { whens, else_expr } => whens.iter().flat_map(|(a, b)| [a, b]).chain(else_expr.as_deref()).collect(),
            Expr::Cast { expr, .. } => vec![expr],
            Expr::Func { args, .. } => args.iter().collect(),
            Expr::Subquery(s) => s.test.iter().collect(),
        }
    }

    pub fn walk(&self, f: &mut impl FnMut(&Expr)) {
        f(self);
        for c in self.children() {
            c.walk(f);
        }
    }

    /// Rebuild bottom-up, applying `f` to every node after its children.
    pub fn transform(self, f: &mut impl FnMut(Expr) -> Expr) -> Expr {
        let b = |e: Box<Expr>, f: &mut dyn FnMut(Expr) -> Expr| Box::new(transform_dyn(*e, f));
        let f: &mut dyn FnMut(Expr) -> Expr = f;
        let out = match self {
            Expr::Literal(_) | Expr::Column(_) | Expr::OuterRef(_) => self,
            Expr::Not(e) => Expr::Not(b(e, f)),
            Expr::Neg(e) => Expr::Neg(b(e, f)),
            Expr::Binary { op, left, right } => Expr::Binary { op, left: b(left, f), right: b(right, f) },
            Expr::IsNull { expr, negated } => Expr::IsNull { expr: b(expr, f), negated },
            Expr::InList { expr, list, negated } => Expr::InList { expr: b(expr, f), list: list.into_iter().map(|e| transform_dyn(e, f)).collect(), negated },
            Expr::Like { expr, pattern, negated } => Expr::Like { expr: b(expr, f), pattern: b(pattern, f), negated },
            Expr::Case { whens, else_expr } => Expr::Case {
                whens: whens.into_iter().map(|(a, c)| (transform_dyn(a, f), transform_dyn(c, f))).collect(),
                else_expr: else_expr.map(|e| b(e, f)),
            },
            Expr::Cast { expr, to } => Expr::Cast { expr: b(expr, f), to },
            Expr::Func { func, args } => Expr::Func { func, args: args.into_iter().map(|e| transform_dyn(e, f)).collect() },
            Expr::Subquery(s) => match &s.test {
                None => Expr::Subquery(s),
                Some(t) => {
                    let t = transform_dyn(t.clone(), f);
                    Expr::Subquery(Arc::new(SubqueryExpr { kind: s.kind, negated: s.negated, test: Some(t), plan: s.plan.clone(), cell: OnceLock::new() }))
                }
            },
        };
        f(out)
    }

    pub fn columns(&self) -> BTreeSet<usize> {
        let mut s = BTreeSet::new();
        self.walk(&mut |e| {
            if let Expr::Column(i) = e {
                s.insert(*i);
            }
        });
        s
    }

    pub fn remap(self, m: &impl Fn(usize) -> usize) -> Expr {
        self.transform(&mut |e| match e {
            Expr::Column(i) => Expr::Column(m(i)),
            e => e,
        })
    }

    pub fn has_outer_ref(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, Expr::OuterRef(_)));
        found
    }

    pub fn has_subquery(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, Expr::Subquery(_)));
        found
    }

    /// No column, outer reference or subquery: depends on nothing but itself.
    pub fn is_constant(&self) -> bool {
        let mut c = true;
        self.walk(&mut |e| c &= !matches!(e, Expr::Column(_) | Expr::OuterRef(_) | Expr::Subquery(_)));
        c
    }

    /// Replace each `Column(i)` by `exprs[i]`.
    pub fn substitute(self, exprs: &[Expr]) -> Expr {
        self.transform(&mut |e| match e {
            Expr::Column(i) => exprs[i].clone(),
            e => e,
        })
    }

    /// Replace `OuterRef(i)` with `Column(map(i))`.
    pub fn outer_to_columns(self, map: &impl Fn(usize) -> usize) -> Expr {
        self.transform(&mut |e| match e {
            Expr::OuterRef(i) => Expr::Column(map(i)),
            e => e,
        })
    }

    /// Pretty print for EXPLAIN. `names` resolves column positions.
    pub fn display(&self, names: &[String]) -> String {
        let d = |e: &Expr| e.display(names);
        match self {
            Expr::Literal(Value::Text(s)) => format!("'{s}'"),
            Expr::Literal(Value::Null) => "NULL".into(),
            Expr::Literal(v) => v.to_text(),
            Expr::Column(i) => names.get(*i).cloned().unwrap_or_else(|| format!("#{i}")),
            Expr::OuterRef(i) => format!("outer#{i}"),
            Expr::Not(e) => format!("NOT {}", d(e)),
            Expr::Neg(e) => format!("-{}", d(e)),
            Expr::Binary { op, left, right } => format!("({} {} {})", d(left), op.symbol(), d(right)),
            Expr::IsNull { expr, negated } => format!("{} IS {}NULL", d(expr), if *negated { "NOT " } else { "" }),
            Expr::InList { expr, list, negated } => format!("{} {}IN ({})", d(expr), if *negated { "NOT " } else { "" }, list.iter().map(d).collect::<Vec<_>>().join(", ")),
            Expr::Like { expr, pattern, negated } => format!("{} {}LIKE {}", d(expr), if *negated { "NOT " } else { "" }, d(pattern)),
            Expr::Case { whens, else_expr } => {
                let mut s = "CASE".to_string();
                for (c, t) in whens {
                    s += &format!(" WHEN {} THEN {}", d(c), d(t));
                }
                if let Some(e) = else_expr {
                    s += &format!(" ELSE {}", d(e));
                }
                s + " END"
            }
            Expr::Cast { expr, to } => format!("CAST({} AS {})", d(expr), to),
            Expr::Func { func, args } => format!("{}({})", func.name(), args.iter().map(d).collect::<Vec<_>>().join(", ")),
            Expr::Subquery(s) => match s.kind {
                SubKind::Scalar => "(subquery)".into(),
                SubKind::Exists => format!("{}EXISTS(subquery)", if s.negated { "NOT " } else { "" }),
                SubKind::In => format!("{} {}IN (subquery)", s.test.as_ref().map(d).unwrap_or_default(), if s.negated { "NOT " } else { "" }),
            },
        }
    }
}

fn transform_dyn(e: Expr, f: &mut dyn FnMut(Expr) -> Expr) -> Expr {
    e.transform(&mut |x| f(x))
}

/// Split a predicate into its top level AND conjuncts.
pub fn conjuncts(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Binary { op: BinOp::And, left, right } => {
            conjuncts(*left, out);
            conjuncts(*right, out);
        }
        e => out.push(e),
    }
}

pub fn split_conjuncts(e: Expr) -> Vec<Expr> {
    let mut v = Vec::new();
    conjuncts(e, &mut v);
    v
}

pub fn and_all(es: Vec<Expr>) -> Option<Expr> {
    es.into_iter().reduce(Expr::and)
}
