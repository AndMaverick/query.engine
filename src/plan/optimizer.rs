//! Rule based logical optimizer.
//!
//! Rules, in order: subquery rewriting (decorrelation into semi/anti joins),
//! expression simplification and constant folding, predicate pushdown (with
//! outer join simplification), projection merging, column pruning and common
//! subexpression elimination.

use super::eval;
use super::expr::*;
use super::logical::*;
use crate::error::{Error, Result};
use crate::sql::ast::{BinOp, SetOpKind};
use crate::value::*;
use std::collections::{BTreeSet, HashMap};

#[derive(Clone, Debug)]
pub struct OptimizerConfig {
    /// Run the optional rewrite rules. Subquery decorrelation always runs because it is required for correctness.
    pub enabled: bool,
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        OptimizerConfig { enabled: true }
    }
}

/// Names of rules that changed the plan, for EXPLAIN output and tests.
#[derive(Default, Debug, Clone)]
pub struct RuleLog(pub Vec<&'static str>);

pub fn optimize(plan: LogicalPlan, cfg: &OptimizerConfig, log: &mut RuleLog) -> Result<LogicalPlan> {
    let before = format!("{plan:?}");
    let mut plan = rewrite_subqueries(plan, log)?;
    check_no_outer_refs(&plan)?;
    if !cfg.enabled {
        return Ok(plan);
    }
    let snap = |p: &LogicalPlan| format!("{p:?}");
    let mut s = snap(&plan);
    let step = |name: &'static str, plan: LogicalPlan, s: &mut String, log: &mut RuleLog| {
        let n = snap(&plan);
        if n != *s {
            log.0.push(name);
            *s = n;
        }
        plan
    };
    plan = simplify_plan(plan);
    plan = step("constant folding and simplification", plan, &mut s, log);
    plan = pushdown(plan, vec![]);
    plan = step("predicate pushdown", plan, &mut s, log);
    plan = simplify_plan(plan);
    plan = merge_projects(plan);
    plan = step("projection merging", plan, &mut s, log);
    let width = plan.schema().len();
    let (p, _) = prune(plan, (0..width).collect());
    plan = step("projection pruning", p, &mut s, log);
    plan = cse(plan);
    plan = step("common subexpression elimination", plan, &mut s, log);
    let _ = before;
    Ok(plan)
}

// ------------------------------------------------------------ subqueries

fn plan_has_outer_ref(p: &LogicalPlan) -> bool {
    let mut found = false;
    visit_plan_exprs(p, &mut |e| found |= e.has_outer_ref());
    found
}

fn visit_plan_exprs(p: &LogicalPlan, f: &mut dyn FnMut(&Expr)) {
    match p {
        LogicalPlan::Scan { filters, .. } => filters.iter().for_each(&mut *f),
        LogicalPlan::Values { rows, .. } => rows.iter().flatten().for_each(&mut *f),
        LogicalPlan::Filter { predicate, .. } => f(predicate),
        LogicalPlan::Project { exprs, .. } => exprs.iter().for_each(&mut *f),
        LogicalPlan::Join { on, .. } => on.iter().for_each(&mut *f),
        LogicalPlan::Aggregate { group_by, aggs, .. } => {
            group_by.iter().for_each(&mut *f);
            aggs.iter().filter_map(|a| a.arg.as_ref()).for_each(&mut *f);
        }
        LogicalPlan::Window { calls, .. } => {
            for c in calls {
                c.args.iter().chain(&c.partition_by).for_each(&mut *f);
                c.order_by.iter().for_each(|k| f(&k.expr));
            }
        }
        LogicalPlan::Sort { keys, .. } => keys.iter().for_each(|k| f(&k.expr)),
        _ => {}
    }
    for c in p.children() {
        visit_plan_exprs(c, f);
    }
    // Subquery expressions hide their own plans; correlated references inside them
    // refer to *this* query's row only when they sit at depth one, which we check separately.
}

fn check_no_outer_refs(p: &LogicalPlan) -> Result<()> {
    if plan_has_outer_ref(p) {
        return Err(Error::unsupported(
            "correlated subqueries are only supported as top level conjuncts of WHERE: EXISTS, NOT EXISTS and positive IN",
        ));
    }
    Ok(())
}

struct Decorrelated {
    base: LogicalPlan,
    /// Correlated conjuncts over (base columns, outer refs).
    corr: Vec<Expr>,
    /// Select list of the subquery over base columns.
    select: Vec<Expr>,
}

fn decorrelate(plan: &LogicalPlan) -> Result<Decorrelated> {
    let unsupported = || Error::unsupported("this correlated subquery shape is not supported (aggregates, LIMIT, set operations or correlation below joins)");
    let (mut cur, select) = match plan {
        LogicalPlan::Project { input, exprs, .. } => ((**input).clone(), exprs.clone()),
        _ => return Err(unsupported()),
    };
    // Sorting and DISTINCT do not change whether a row exists.
    loop {
        match cur {
            LogicalPlan::Sort { input, .. } | LogicalPlan::Distinct { input } => cur = *input,
            _ => break,
        }
    }
    let mut corr = Vec::new();
    let mut rest = Vec::new();
    while let LogicalPlan::Filter { input, predicate } = cur {
        for c in split_conjuncts(predicate) {
            if c.has_outer_ref() { corr.push(c) } else { rest.push(c) }
        }
        cur = *input;
    }
    let mut base = cur;
    if plan_has_outer_ref(&base) || select.iter().any(|e| e.has_outer_ref()) {
        return Err(unsupported());
    }
    if let Some(p) = and_all(rest) {
        base = LogicalPlan::Filter { input: Box::new(base), predicate: p };
    }
    // A correlated predicate may itself hold a nested subquery; that is not supported.
    if corr.iter().any(|c| c.has_subquery()) {
        return Err(unsupported());
    }
    Ok(Decorrelated { base, corr, select })
}

fn rewrite_subqueries(plan: LogicalPlan, log: &mut RuleLog) -> Result<LogicalPlan> {
    // Rewrite children first so nested filters are handled bottom-up.
    let mut err: Option<Error> = None;
    let plan = plan.map_children(&mut |c| match rewrite_subqueries(c, log) {
        Ok(p) => p,
        Err(e) => {
            err.get_or_insert(e);
            LogicalPlan::Empty { schema: vec![] }
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    let LogicalPlan::Filter { input, predicate } = plan else { return Ok(plan) };
    let mut left = *input;
    let mut remaining = Vec::new();
    for c in split_conjuncts(predicate) {
        let Expr::Subquery(sq) = &c else {
            remaining.push(c);
            continue;
        };
        let SubPlan::Logical(sub) = &sq.plan else {
            remaining.push(c);
            continue;
        };
        if !plan_has_outer_ref(sub) {
            remaining.push(c);
            continue;
        }
        let ln = left.schema().len();
        match sq.kind {
            SubKind::Scalar => return Err(Error::unsupported("correlated scalar subqueries")),
            SubKind::In if sq.negated => return Err(Error::unsupported("correlated NOT IN subqueries (use NOT EXISTS)")),
            _ => {}
        }
        let d = decorrelate(sub)?;
        let shift = |e: Expr| {
            e.transform(&mut |x| match x {
                Expr::Column(j) => Expr::Column(ln + j),
                Expr::OuterRef(i) => Expr::Column(i),
                x => x,
            })
        };
        let mut conds: Vec<Expr> = d.corr.into_iter().map(shift).collect();
        if sq.kind == SubKind::In {
            let test = sq.test.clone().ok_or_else(|| Error::Runtime("IN subquery without operand".into()))?;
            conds.push(Expr::binary(BinOp::Eq, test, shift(d.select[0].clone())));
        }
        let kind = if sq.kind == SubKind::Exists && sq.negated { JoinType::Anti } else { JoinType::Semi };
        let schema = left.schema().clone();
        left = LogicalPlan::Join { left: Box::new(left), right: Box::new(d.base), kind, on: and_all(conds), schema };
        log.0.push("subquery rewriting (decorrelation to semi/anti join)");
    }
    Ok(match and_all(remaining) {
        Some(p) => LogicalPlan::Filter { input: Box::new(left), predicate: p },
        None => left,
    })
}

// ------------------------------------------------------------ simplification

fn is_null_lit(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Value::Null))
}
fn bool_lit(e: &Expr) -> Option<bool> {
    match e {
        Expr::Literal(Value::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn negate_cmp(op: BinOp) -> Option<BinOp> {
    Some(match op {
        BinOp::Eq => BinOp::Ne,
        BinOp::Ne => BinOp::Eq,
        BinOp::Lt => BinOp::Ge,
        BinOp::Le => BinOp::Gt,
        BinOp::Gt => BinOp::Le,
        BinOp::Ge => BinOp::Lt,
        _ => return None,
    })
}

pub fn simplify_expr(e: Expr) -> Expr {
    e.transform(&mut |e| simplify_node(e))
}

fn simplify_node(e: Expr) -> Expr {
    // Constant folding.
    if !matches!(e, Expr::Literal(_) | Expr::Column(_) | Expr::OuterRef(_)) && e.is_constant() {
        if let Ok(v) = eval::eval(&e, &[]) {
            return Expr::Literal(v);
        }
    }
    match e {
        Expr::Not(x) => match *x {
            Expr::Not(inner) => *inner,
            Expr::Binary { op, left, right } if negate_cmp(op).is_some() => Expr::Binary { op: negate_cmp(op).unwrap(), left, right },
            Expr::Binary { op: BinOp::And, left, right } => simplify_node(Expr::Binary { op: BinOp::Or, left: Box::new(simplify_node(Expr::Not(left))), right: Box::new(simplify_node(Expr::Not(right))) }),
            Expr::Binary { op: BinOp::Or, left, right } => simplify_node(Expr::Binary { op: BinOp::And, left: Box::new(simplify_node(Expr::Not(left))), right: Box::new(simplify_node(Expr::Not(right))) }),
            Expr::IsNull { expr, negated } => Expr::IsNull { expr, negated: !negated },
            Expr::InList { expr, list, negated } => Expr::InList { expr, list, negated: !negated },
            Expr::Like { expr, pattern, negated } => Expr::Like { expr, pattern, negated: !negated },
            other => Expr::Not(Box::new(other)),
        },
        Expr::Binary { op: BinOp::And, left, right } => match (bool_lit(&left), bool_lit(&right)) {
            (Some(true), _) => *right,
            (_, Some(true)) => *left,
            (Some(false), _) | (_, Some(false)) => Expr::Literal(Value::Bool(false)),
            _ if left == right => *left,
            _ => Expr::Binary { op: BinOp::And, left, right },
        },
        Expr::Binary { op: BinOp::Or, left, right } => match (bool_lit(&left), bool_lit(&right)) {
            (Some(false), _) => *right,
            (_, Some(false)) => *left,
            (Some(true), _) | (_, Some(true)) => Expr::Literal(Value::Bool(true)),
            _ if left == right => *left,
            _ => Expr::Binary { op: BinOp::Or, left, right },
        },
        Expr::Binary { op, left, right } if op.is_comparison() && (is_null_lit(&left) || is_null_lit(&right)) => Expr::Literal(Value::Null),
        Expr::Binary { op, left, right } if op.is_comparison() && left.is_literal() && !right.is_literal() => Expr::Binary { op: op.flip(), left: right, right: left },
        Expr::Binary { op: BinOp::Add | BinOp::Sub, left, right } if matches!(*right, Expr::Literal(Value::Int(0))) && !left.is_literal() => *left,
        Expr::Binary { op: BinOp::Mul | BinOp::Div, left, right } if matches!(*right, Expr::Literal(Value::Int(1))) && !left.is_literal() => *left,
        Expr::Case { whens, else_expr } => {
            let mut kept = Vec::new();
            for (c, t) in whens {
                match bool_lit(&c) {
                    Some(true) if kept.is_empty() => return t,
                    Some(true) => {
                        kept.push((c, t));
                        break;
                    }
                    Some(false) => {}
                    None if is_null_lit(&c) => {}
                    None => kept.push((c, t)),
                }
            }
            if kept.is_empty() {
                else_expr.map(|e| *e).unwrap_or(Expr::Literal(Value::Null))
            } else {
                Expr::Case { whens: kept, else_expr }
            }
        }
        Expr::InList { expr, mut list, negated } => {
            let mut seen: Vec<Expr> = Vec::new();
            list.retain(|x| {
                if seen.contains(x) {
                    false
                } else {
                    seen.push(x.clone());
                    true
                }
            });
            if list.len() == 1 {
                Expr::Binary { op: if negated { BinOp::Ne } else { BinOp::Eq }, left: expr, right: Box::new(list.pop().unwrap()) }
            } else {
                Expr::InList { expr, list, negated }
            }
        }
        Expr::Func { func: ScalarFn::Coalesce, args } => {
            let mut out = Vec::new();
            for a in args {
                if is_null_lit(&a) {
                    continue;
                }
                let non_null_lit = a.is_literal();
                out.push(a);
                if non_null_lit {
                    break;
                }
            }
            match out.len() {
                0 => Expr::Literal(Value::Null),
                1 => out.pop().unwrap(),
                _ => Expr::Func { func: ScalarFn::Coalesce, args: out },
            }
        }
        e => e,
    }
}

fn map_plan_exprs(plan: LogicalPlan, f: &impl Fn(Expr) -> Expr) -> LogicalPlan {
    let plan = plan.map_children(&mut |c| map_plan_exprs(c, f));
    match plan {
        LogicalPlan::Scan { table, alias, projection, filters, rowid, schema } => LogicalPlan::Scan { table, alias, projection, filters: filters.into_iter().map(f).collect(), rowid, schema },
        LogicalPlan::Values { rows, schema } => LogicalPlan::Values { rows: rows.into_iter().map(|r| r.into_iter().map(f).collect()).collect(), schema },
        LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter { input, predicate: f(predicate) },
        LogicalPlan::Project { input, exprs, schema } => LogicalPlan::Project { input, exprs: exprs.into_iter().map(f).collect(), schema },
        LogicalPlan::Join { left, right, kind, on, schema } => LogicalPlan::Join { left, right, kind, on: on.map(f), schema },
        LogicalPlan::Aggregate { input, group_by, aggs, schema } => LogicalPlan::Aggregate {
            input,
            group_by: group_by.into_iter().map(f).collect(),
            aggs: aggs.into_iter().map(|mut a| {
                a.arg = a.arg.map(f);
                a
            }).collect(),
            schema,
        },
        LogicalPlan::Window { input, calls, schema } => LogicalPlan::Window {
            input,
            calls: calls
                .into_iter()
                .map(|mut c| {
                    c.args = c.args.into_iter().map(f).collect();
                    c.partition_by = c.partition_by.into_iter().map(f).collect();
                    c.order_by = c.order_by.into_iter().map(|mut k| {
                        k.expr = f(k.expr);
                        k
                    }).collect();
                    c
                })
                .collect(),
            schema,
        },
        LogicalPlan::Sort { input, keys } => LogicalPlan::Sort {
            input,
            keys: keys.into_iter().map(|mut k| {
                k.expr = f(k.expr);
                k
            }).collect(),
        },
        p => p,
    }
}

fn simplify_plan(plan: LogicalPlan) -> LogicalPlan {
    let plan = map_plan_exprs(plan, &simplify_expr);
    drop_trivial(plan)
}

/// Remove filters that are always true and replace always-false ones by an empty relation.
fn drop_trivial(plan: LogicalPlan) -> LogicalPlan {
    let plan = plan.map_children(&mut drop_trivial);
    match plan {
        LogicalPlan::Filter { input, predicate } => match &predicate {
            Expr::Literal(Value::Bool(true)) => *input,
            Expr::Literal(Value::Bool(false)) | Expr::Literal(Value::Null) => LogicalPlan::Empty { schema: input.schema().clone() },
            _ => LogicalPlan::Filter { input, predicate },
        },
        LogicalPlan::Scan { table, alias, projection, mut filters, rowid, schema } => {
            filters.retain(|f| !matches!(f, Expr::Literal(Value::Bool(true))));
            if filters.iter().any(|f| matches!(f, Expr::Literal(Value::Bool(false)) | Expr::Literal(Value::Null))) {
                return LogicalPlan::Empty { schema };
            }
            LogicalPlan::Scan { table, alias, projection, filters, rowid, schema }
        }
        LogicalPlan::Join { left, right, kind, on, schema } => {
            let on_false = matches!(&on, Some(Expr::Literal(Value::Bool(false))) | Some(Expr::Literal(Value::Null)));
            let on = match on {
                Some(Expr::Literal(Value::Bool(true))) => None,
                o => o,
            };
            match kind {
                JoinType::Inner | JoinType::Semi if (on_false || left.is_empty_plan() || right.is_empty_plan()) => LogicalPlan::Empty { schema },
                JoinType::Anti if left.is_empty_plan() => LogicalPlan::Empty { schema },
                JoinType::Anti if right.is_empty_plan() || on_false => *left,
                JoinType::Left if left.is_empty_plan() => LogicalPlan::Empty { schema },
                JoinType::Right if right.is_empty_plan() => LogicalPlan::Empty { schema },
                _ => LogicalPlan::Join { left, right, kind, on, schema },
            }
        }
        LogicalPlan::Limit { input, limit: Some(0), .. } => LogicalPlan::Empty { schema: input.schema().clone() },
        LogicalPlan::Project { input, exprs, schema } if input.is_empty_plan() => {
            let _ = exprs;
            LogicalPlan::Empty { schema }
        }
        p => p,
    }
}

// ----------------------------------------------------------------- pushdown

fn all_cols_in(e: &Expr, lo: usize, hi: usize) -> bool {
    e.columns().iter().all(|&c| c >= lo && c < hi)
}

/// Does `e` evaluate to NULL/false whenever every column in `side` is NULL?
fn null_rejecting(e: &Expr, side: &BTreeSet<usize>) -> bool {
    match e {
        Expr::Binary { op, left, right } if op.is_comparison() || matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem | BinOp::Concat) => strict_null(left, side) || strict_null(right, side),
        Expr::Binary { op: BinOp::And, left, right } => null_rejecting(left, side) || null_rejecting(right, side),
        Expr::Binary { op: BinOp::Or, left, right } => null_rejecting(left, side) && null_rejecting(right, side),
        Expr::IsNull { expr, negated: true } => strict_null(expr, side),
        Expr::Like { expr, pattern, .. } => strict_null(expr, side) || strict_null(pattern, side),
        Expr::InList { expr, negated: false, .. } => strict_null(expr, side),
        _ => false,
    }
}

/// Is the value of `e` NULL whenever every column in `side` is NULL?
fn strict_null(e: &Expr, side: &BTreeSet<usize>) -> bool {
    match e {
        Expr::Column(i) => side.contains(i),
        Expr::Binary { op, left, right } if op.is_comparison() || matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem | BinOp::Concat) => strict_null(left, side) || strict_null(right, side),
        Expr::Neg(x) | Expr::Cast { expr: x, .. } => strict_null(x, side),
        // Only functions that return NULL for any NULL argument are strict; COALESCE, NULLIF and the
        // multi-argument MIN/MAX are not (NULLIF(x, NULL) is x).
        Expr::Func { func, args } if !matches!(func, ScalarFn::Coalesce | ScalarFn::NullIf | ScalarFn::Least | ScalarFn::Greatest) => args.iter().any(|a| strict_null(a, side)),
        _ => false,
    }
}

fn wrap_filter(plan: LogicalPlan, preds: Vec<Expr>) -> LogicalPlan {
    match and_all(preds) {
        Some(p) => LogicalPlan::Filter { input: Box::new(plan), predicate: p },
        None => plan,
    }
}

fn pushdown(plan: LogicalPlan, preds: Vec<Expr>) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter { input, predicate } => {
            let mut p = preds;
            conjuncts(predicate, &mut p);
            pushdown(*input, p)
        }
        LogicalPlan::Scan { table, alias, projection, mut filters, rowid, schema } => {
            let mut above = Vec::new();
            for p in preds {
                let cols = p.columns();
                if p.has_subquery() || cols.iter().any(|&c| c >= projection.len()) {
                    above.push(p);
                } else {
                    filters.push(p.remap(&|i| projection[i]));
                }
            }
            wrap_filter(LogicalPlan::Scan { table, alias, projection, filters, rowid, schema }, above)
        }
        LogicalPlan::Project { input, exprs, schema } => {
            let mut push = Vec::new();
            let mut keep = Vec::new();
            for p in preds {
                if p.has_subquery() {
                    keep.push(p);
                } else {
                    push.push(p.substitute(&exprs));
                }
            }
            let inner = pushdown(*input, push);
            wrap_filter(LogicalPlan::Project { input: Box::new(inner), exprs, schema }, keep)
        }
        LogicalPlan::Join { left, right, kind, on, schema } => push_join(*left, *right, kind, on, schema, preds),
        LogicalPlan::Aggregate { input, group_by, aggs, schema } => {
            let ng = group_by.len();
            let mut push = Vec::new();
            let mut keep = Vec::new();
            for p in preds {
                if !p.has_subquery() && p.columns().iter().all(|&c| c < ng) {
                    push.push(p.substitute(&group_by));
                } else {
                    keep.push(p);
                }
            }
            let inner = pushdown(*input, push);
            wrap_filter(LogicalPlan::Aggregate { input: Box::new(inner), group_by, aggs, schema }, keep)
        }
        LogicalPlan::Sort { input, keys } => LogicalPlan::Sort { input: Box::new(pushdown(*input, preds)), keys },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct { input: Box::new(pushdown(*input, preds)) },
        LogicalPlan::SetOp { op, all, left, right, schema } => {
            let l = pushdown(*left, preds.clone());
            let r = pushdown(*right, preds);
            let _ = SetOpKind::Union;
            LogicalPlan::SetOp { op, all, left: Box::new(l), right: Box::new(r), schema }
        }
        other @ (LogicalPlan::Window { .. } | LogicalPlan::Limit { .. }) => {
            let rebuilt = other.map_children(&mut |c| pushdown(c, vec![]));
            wrap_filter(rebuilt, preds)
        }
        other => wrap_filter(other, preds),
    }
}

fn push_join(left: LogicalPlan, right: LogicalPlan, mut kind: JoinType, on: Option<Expr>, schema: Schema, preds: Vec<Expr>) -> LogicalPlan {
    let ln = left.schema().len();
    let total = ln + right.schema().len();
    let lcols: BTreeSet<usize> = (0..ln).collect();
    let rcols: BTreeSet<usize> = (ln..total).collect();
    // Outer join simplification: a null rejecting filter on the padded side removes the padding.
    loop {
        let rej_r = preds.iter().any(|p| null_rejecting(p, &rcols));
        let rej_l = preds.iter().any(|p| null_rejecting(p, &lcols));
        let next = match kind {
            JoinType::Left if rej_r => JoinType::Inner,
            JoinType::Right if rej_l => JoinType::Inner,
            JoinType::Full if rej_l && rej_r => JoinType::Inner,
            JoinType::Full if rej_r => JoinType::Right,
            JoinType::Full if rej_l => JoinType::Left,
            k => k,
        };
        if next == kind {
            break;
        }
        kind = next;
    }
    let on_conj = on.map(split_conjuncts).unwrap_or_default();
    let (mut lp, mut rp, mut keep, mut new_on) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let shift_r = |e: Expr| e.remap(&|i| i - ln);
    match kind {
        JoinType::Inner => {
            for p in preds.into_iter().chain(on_conj) {
                if p.has_subquery() {
                    keep.push(p);
                } else if all_cols_in(&p, 0, ln) && !p.columns().is_empty() {
                    lp.push(p);
                } else if all_cols_in(&p, ln, total) && !p.columns().is_empty() {
                    rp.push(shift_r(p));
                } else {
                    new_on.push(p);
                }
            }
        }
        JoinType::Left | JoinType::Semi | JoinType::Anti => {
            for p in preds {
                if !p.has_subquery() && all_cols_in(&p, 0, ln) && !p.columns().is_empty() {
                    lp.push(p);
                } else {
                    keep.push(p);
                }
            }
            for p in on_conj {
                if !p.has_subquery() && all_cols_in(&p, ln, total) && !p.columns().is_empty() {
                    rp.push(shift_r(p));
                } else {
                    new_on.push(p);
                }
            }
        }
        JoinType::Right => {
            for p in preds {
                if !p.has_subquery() && all_cols_in(&p, ln, total) && !p.columns().is_empty() {
                    rp.push(shift_r(p));
                } else {
                    keep.push(p);
                }
            }
            for p in on_conj {
                if !p.has_subquery() && all_cols_in(&p, 0, ln) && !p.columns().is_empty() {
                    lp.push(p);
                } else {
                    new_on.push(p);
                }
            }
        }
        JoinType::Full => {
            keep = preds;
            new_on = on_conj;
        }
    }
    let l = pushdown(left, lp);
    let r = pushdown(right, rp);
    let schema = if kind == JoinType::Inner && schema.len() != total { join_schema(l.schema(), r.schema(), kind) } else { schema };
    wrap_filter(LogicalPlan::Join { left: Box::new(l), right: Box::new(r), kind, on: and_all(new_on), schema }, keep)
}

// ---------------------------------------------------------- project merging

fn merge_projects(plan: LogicalPlan) -> LogicalPlan {
    let plan = plan.map_children(&mut merge_projects);
    match plan {
        LogicalPlan::Project { input, exprs, schema } => match *input {
            LogicalPlan::Project { input: inner, exprs: inner_exprs, .. } if exprs.iter().all(|e| !e.has_subquery()) && inner_exprs.iter().all(|e| !e.has_subquery()) => {
                let merged = exprs.into_iter().map(|e| e.substitute(&inner_exprs)).collect();
                merge_projects(LogicalPlan::Project { input: inner, exprs: merged, schema })
            }
            other => {
                let identity = exprs.len() == other.schema().len() && exprs.iter().enumerate().all(|(i, e)| *e == Expr::Column(i)) && schema.iter().zip(other.schema()).all(|(a, b)| a.ty == b.ty);
                if identity {
                    // Keep the output names of the dropped projection.
                    rename_output(other, &schema)
                } else {
                    LogicalPlan::Project { input: Box::new(other), exprs, schema }
                }
            }
        },
        p => p,
    }
}

/// Give a plan the column names of `schema` when its top node allows it; otherwise keep the plan as is.
fn rename_output(plan: LogicalPlan, schema: &Schema) -> LogicalPlan {
    match plan {
        LogicalPlan::Project { input, exprs, .. } => LogicalPlan::Project { input, exprs, schema: schema.clone() },
        LogicalPlan::Aggregate { input, group_by, aggs, .. } => LogicalPlan::Aggregate { input, group_by, aggs, schema: schema.clone() },
        p => p,
    }
}

// ------------------------------------------------------------------ pruning

const GONE: usize = usize::MAX;

fn prune(plan: LogicalPlan, required: BTreeSet<usize>) -> (LogicalPlan, Vec<usize>) {
    let identity = |n: usize| (0..n).collect::<Vec<_>>();
    match plan {
        LogicalPlan::Scan { table, alias, projection, filters, rowid, schema } => {
            let np = projection.len();
            let mut mapping = vec![GONE; schema.len()];
            let (mut nproj, mut nschema) = (Vec::new(), Vec::new());
            for (i, &c) in projection.iter().enumerate() {
                if required.contains(&i) {
                    mapping[i] = nproj.len();
                    nproj.push(c);
                    nschema.push(schema[i].clone());
                }
            }
            let mut keep_rowid = false;
            if rowid && required.contains(&np) {
                mapping[np] = nproj.len();
                nschema.push(schema[np].clone());
                keep_rowid = true;
            }
            (LogicalPlan::Scan { table, alias, projection: nproj, filters, rowid: keep_rowid, schema: nschema }, mapping)
        }
        LogicalPlan::Project { input, exprs, schema } => {
            let mut keep = Vec::new();
            let mut mapping = vec![GONE; schema.len()];
            for (i, e) in exprs.into_iter().enumerate() {
                if required.contains(&i) {
                    mapping[i] = keep.len();
                    keep.push((e, schema[i].clone()));
                }
            }
            let need: BTreeSet<usize> = keep.iter().flat_map(|(e, _)| e.columns()).collect();
            let (inp, m) = prune(*input, need);
            let (exprs, fields): (Vec<_>, Vec<_>) = keep.into_iter().map(|(e, f)| (e.remap(&|i| m[i]), f)).unzip();
            (LogicalPlan::Project { input: Box::new(inp), exprs, schema: fields }, mapping)
        }
        LogicalPlan::Filter { input, predicate } => {
            let mut need = required;
            need.extend(predicate.columns());
            let (inp, m) = prune(*input, need);
            (LogicalPlan::Filter { input: Box::new(inp), predicate: predicate.remap(&|i| m[i]) }, m)
        }
        LogicalPlan::Sort { input, keys } => {
            let mut need = required;
            for k in &keys {
                need.extend(k.expr.columns());
            }
            let (inp, m) = prune(*input, need);
            let keys = keys.into_iter().map(|mut k| {
                k.expr = k.expr.remap(&|i| m[i]);
                k
            }).collect();
            (LogicalPlan::Sort { input: Box::new(inp), keys }, m)
        }
        LogicalPlan::Limit { input, limit, offset } => {
            let (inp, m) = prune(*input, required);
            (LogicalPlan::Limit { input: Box::new(inp), limit, offset }, m)
        }
        LogicalPlan::Distinct { input } => {
            let n = input.schema().len();
            let (inp, m) = prune(*input, (0..n).collect());
            (LogicalPlan::Distinct { input: Box::new(inp) }, m)
        }
        LogicalPlan::Join { left, right, kind, on, schema } => {
            let ln = left.schema().len();
            let mut need = required;
            if let Some(o) = &on {
                need.extend(o.columns());
            }
            let lneed: BTreeSet<usize> = need.iter().copied().filter(|&c| c < ln).collect();
            let rneed: BTreeSet<usize> = need.iter().copied().filter(|&c| c >= ln).map(|c| c - ln).collect();
            let (l, lm) = prune(*left, lneed);
            let (r, rm) = prune(*right, rneed);
            let nl = l.schema().len();
            let mut mapping = vec![GONE; schema.len()];
            for (i, &m) in lm.iter().enumerate() {
                mapping[i] = m;
            }
            for (j, &m) in rm.iter().enumerate() {
                if !kind.left_only() && m != GONE {
                    mapping[ln + j] = nl + m;
                }
            }
            let full_map = |i: usize| if i < ln { lm[i] } else { nl + rm[i - ln] };
            let on = on.map(|o| o.remap(&full_map));
            let nschema = join_schema(l.schema(), r.schema(), kind);
            (LogicalPlan::Join { left: Box::new(l), right: Box::new(r), kind, on, schema: nschema }, mapping)
        }
        LogicalPlan::Aggregate { input, group_by, aggs, schema } => {
            let ng = group_by.len();
            let mut mapping: Vec<usize> = (0..ng).collect();
            mapping.resize(schema.len(), GONE);
            let (mut kept, mut fields) = (Vec::new(), schema[..ng].to_vec());
            for (k, a) in aggs.into_iter().enumerate() {
                if required.contains(&(ng + k)) {
                    mapping[ng + k] = ng + kept.len();
                    fields.push(schema[ng + k].clone());
                    kept.push(a);
                }
            }
            let mut need: BTreeSet<usize> = group_by.iter().flat_map(|e| e.columns()).collect();
            for a in &kept {
                if let Some(x) = &a.arg {
                    need.extend(x.columns());
                }
            }
            let (inp, m) = prune(*input, need);
            let group_by = group_by.into_iter().map(|e| e.remap(&|i| m[i])).collect();
            let kept = kept.into_iter().map(|mut a| {
                a.arg = a.arg.map(|x| x.remap(&|i| m[i]));
                a
            }).collect();
            (LogicalPlan::Aggregate { input: Box::new(inp), group_by, aggs: kept, schema: fields }, mapping)
        }
        LogicalPlan::Window { input, calls, schema } => {
            let n_in = input.schema().len();
            let mut need: BTreeSet<usize> = required.iter().copied().filter(|&c| c < n_in).collect();
            let mut kept = Vec::new();
            let mut mapping = vec![GONE; schema.len()];
            for (k, c) in calls.into_iter().enumerate() {
                if required.contains(&(n_in + k)) {
                    for e in c.args.iter().chain(&c.partition_by) {
                        need.extend(e.columns());
                    }
                    for o in &c.order_by {
                        need.extend(o.expr.columns());
                    }
                    kept.push((k, c));
                }
            }
            let (inp, m) = prune(*input, need);
            let nin = inp.schema().len();
            let mut fields = inp.schema().clone();
            for (i, &mm) in m.iter().enumerate() {
                mapping[i] = mm;
            }
            let mut ncalls = Vec::new();
            for (pos, (k, mut c)) in kept.into_iter().enumerate() {
                mapping[n_in + k] = nin + pos;
                fields.push(schema[n_in + k].clone());
                c.args = c.args.into_iter().map(|e| e.remap(&|i| m[i])).collect();
                c.partition_by = c.partition_by.into_iter().map(|e| e.remap(&|i| m[i])).collect();
                c.order_by = c.order_by.into_iter().map(|mut o| {
                    o.expr = o.expr.remap(&|i| m[i]);
                    o
                }).collect();
                ncalls.push(c);
            }
            (LogicalPlan::Window { input: Box::new(inp), calls: ncalls, schema: fields }, mapping)
        }
        LogicalPlan::SetOp { op, all, left, right, schema } => {
            let n = schema.len();
            let (l, _) = prune(*left, (0..n).collect());
            let (r, _) = prune(*right, (0..n).collect());
            (LogicalPlan::SetOp { op, all, left: Box::new(l), right: Box::new(r), schema }, identity(n))
        }
        p @ (LogicalPlan::Values { .. } | LogicalPlan::Empty { .. }) => {
            let n = p.schema().len();
            (p, identity(n))
        }
    }
}

// ------------------------------------------------------------------ CSE

fn expr_size(e: &Expr) -> usize {
    1 + e.children().iter().map(|c| expr_size(c)).sum::<usize>()
}

const MARK: usize = usize::MAX / 2;

fn cse(plan: LogicalPlan) -> LogicalPlan {
    let plan = plan.map_children(&mut cse);
    let LogicalPlan::Project { input, mut exprs, schema } = plan else { return plan };
    if exprs.iter().any(|e| e.has_subquery()) {
        return LogicalPlan::Project { input, exprs, schema };
    }
    let mut shared: Vec<Expr> = Vec::new();
    for _ in 0..8 {
        let mut counts: HashMap<String, (usize, Expr)> = HashMap::new();
        let mut tally = |e: &Expr| {
            if matches!(e, Expr::Literal(_) | Expr::Column(_)) || expr_size(e) < 3 || e.columns().iter().any(|&c| c >= MARK) {
                return;
            }
            counts.entry(format!("{e:?}")).and_modify(|c| c.0 += 1).or_insert((1, e.clone()));
        };
        for e in &exprs {
            e.walk(&mut tally);
        }
        let best = counts.into_values().filter(|(n, _)| *n >= 2).max_by_key(|(n, e)| (expr_size(e), *n));
        let Some((_, cand)) = best else { break };
        let marker = MARK + shared.len();
        exprs = exprs.into_iter().map(|e| e.transform(&mut |x| if x == cand { Expr::Column(marker) } else { x })).collect();
        shared.push(cand);
    }
    if shared.is_empty() {
        return LogicalPlan::Project { input, exprs, schema };
    }
    let mut used: BTreeSet<usize> = BTreeSet::new();
    for e in exprs.iter() {
        used.extend(e.columns().into_iter().filter(|&c| c < MARK));
    }
    let used: Vec<usize> = used.into_iter().collect();
    let pos: HashMap<usize, usize> = used.iter().enumerate().map(|(i, &c)| (c, i)).collect();
    let w = used.len();
    let in_schema = input.schema().clone();
    let mut inner_exprs: Vec<Expr> = used.iter().map(|&c| Expr::Column(c)).collect();
    let mut inner_fields: Schema = used.iter().map(|&c| in_schema[c].clone()).collect();
    for (k, s) in shared.into_iter().enumerate() {
        let ty = super::binder::infer_type(&s, &in_schema);
        inner_fields.push(Field::new(None, &format!("cse#{k}"), ty));
        inner_exprs.push(s);
    }
    let inner = LogicalPlan::Project { input, exprs: inner_exprs, schema: inner_fields };
    let outer = exprs.into_iter().map(|e| e.remap(&|c| if c >= MARK { w + (c - MARK) } else { pos[&c] })).collect();
    LogicalPlan::Project { input: Box::new(inner), exprs: outer, schema }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(i: i64) -> Expr {
        Expr::lit(Value::Int(i))
    }

    #[test]
    fn folds_constants_and_boolean_identities() {
        let e = Expr::binary(BinOp::Add, lit(1), Expr::binary(BinOp::Mul, lit(2), lit(3)));
        assert_eq!(simplify_expr(e), lit(7));
        let c = Expr::binary(BinOp::Gt, Expr::col(0), lit(1));
        let e = Expr::and(Expr::lit(Value::Bool(true)), c.clone());
        assert_eq!(simplify_expr(e), c.clone());
        let e = Expr::Not(Box::new(Expr::and(c.clone(), Expr::binary(BinOp::Eq, Expr::col(1), lit(2)))));
        // De Morgan plus comparison negation
        let s = simplify_expr(e);
        assert!(matches!(s, Expr::Binary { op: BinOp::Or, .. }));
    }

    #[test]
    fn literal_on_left_is_flipped() {
        let e = Expr::binary(BinOp::Lt, lit(5), Expr::col(0));
        assert_eq!(simplify_expr(e), Expr::binary(BinOp::Gt, Expr::col(0), lit(5)));
    }

    #[test]
    fn null_rejection_analysis() {
        let side: BTreeSet<usize> = [2usize, 3].into_iter().collect();
        assert!(null_rejecting(&Expr::binary(BinOp::Eq, Expr::col(2), lit(1)), &side));
        assert!(!null_rejecting(&Expr::IsNull { expr: Box::new(Expr::col(2)), negated: false }, &side));
        assert!(!null_rejecting(&Expr::binary(BinOp::Or, Expr::binary(BinOp::Eq, Expr::col(2), lit(1)), Expr::binary(BinOp::Eq, Expr::col(0), lit(1))), &side));
    }
}
