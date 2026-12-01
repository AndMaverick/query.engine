//! Semantic analysis: resolves names, infers and checks types, resolves
//! functions, binds parameters and produces a logical plan.

use super::eval;
use super::expr::*;
use super::logical::*;
use crate::error::{Error, Result};
use crate::sql::ast::{self, BinOp, Frame, FrameBound, FrameUnit, SetOpKind, UnOp};
use crate::storage::catalog::{Catalog, TableDef};
use crate::value::*;
use std::sync::Arc;

/// Window output columns are numbered from here until the final position is known.
const WIN_BASE: usize = usize::MAX / 2;

pub struct InsertPlan {
    pub table: Arc<TableDef>,
    pub columns: Vec<usize>,
    pub source: LogicalPlan,
}

pub struct UpdatePlan {
    pub table: Arc<TableDef>,
    pub assignments: Vec<(usize, Expr)>,
    /// Scan of the table (all columns plus trailing row id) with the WHERE clause applied.
    pub source: LogicalPlan,
}

pub struct DeletePlan {
    pub table: Arc<TableDef>,
    pub source: LogicalPlan,
}

struct AggState {
    group_exprs: Vec<Expr>,
    aggs: Vec<AggCall>,
}

struct ExprCx {
    scope: Schema,
    hidden: Vec<usize>,
    outer: Option<Schema>,
    agg: Option<AggState>,
    wins: Option<Vec<WindowCall>>,
    /// Aggregate calls are legal in this context (select list, HAVING, ORDER BY).
    allow_agg: bool,
}

impl ExprCx {
    fn plain(scope: Schema, outer: Option<Schema>) -> ExprCx {
        ExprCx { scope, hidden: vec![], outer, agg: None, wins: None, allow_agg: false }
    }
}

pub struct Binder<'a> {
    cat: &'a Catalog,
    params: Option<&'a [Value]>,
    ctes: Vec<(String, LogicalPlan)>,
}

fn is_agg_name(n: &str, nargs: usize) -> bool {
    match n {
        "count" | "sum" | "avg" => true,
        "min" | "max" => nargs == 1,
        _ => false,
    }
}

fn ast_has_agg(e: &ast::Expr) -> bool {
    use ast::Expr as E;
    match e {
        E::Function { name, args, over, star, .. } => {
            if over.is_none() && (*star || is_agg_name(name, args.len())) {
                return true;
            }
            args.iter().any(ast_has_agg)
                || over.as_ref().is_some_and(|o| o.partition_by.iter().any(ast_has_agg) || o.order_by.iter().any(|i| ast_has_agg(&i.expr)))
        }
        E::Literal(_) | E::Param(_) | E::Column(_) | E::Exists { .. } | E::Subquery(_) => false,
        E::Unary { expr, .. } | E::IsNull { expr, .. } | E::Cast { expr, .. } => ast_has_agg(expr),
        E::Binary { left, right, .. } => ast_has_agg(left) || ast_has_agg(right),
        E::Between { expr, low, high, .. } => ast_has_agg(expr) || ast_has_agg(low) || ast_has_agg(high),
        E::InList { expr, list, .. } => ast_has_agg(expr) || list.iter().any(ast_has_agg),
        E::InSubquery { expr, .. } => ast_has_agg(expr),
        E::Like { expr, pattern, .. } => ast_has_agg(expr) || ast_has_agg(pattern),
        E::Case { operand, whens, else_expr } => {
            operand.as_deref().is_some_and(ast_has_agg) || whens.iter().any(|(a, b)| ast_has_agg(a) || ast_has_agg(b)) || else_expr.as_deref().is_some_and(ast_has_agg)
        }
    }
}

fn unify_types(a: DataType, b: DataType, what: &str) -> Result<DataType> {
    DataType::unify(a, b).ok_or_else(|| Error::type_err(format!("incompatible types in {what}: {a} and {b}")))
}

fn cast_to(e: Expr, from: DataType, to: DataType) -> Expr {
    if from == to || from == DataType::Null || to == DataType::Null {
        e
    } else if let Expr::Literal(v) = &e {
        v.cast(to).map(Expr::Literal).unwrap_or_else(|_| Expr::Cast { expr: Box::new(e), to })
    } else {
        Expr::Cast { expr: Box::new(e), to }
    }
}

fn default_nulls_first(desc: bool, explicit: Option<bool>) -> bool {
    explicit.unwrap_or(!desc)
}

impl<'a> Binder<'a> {
    pub fn new(cat: &'a Catalog, params: Option<&'a [Value]>) -> Binder<'a> {
        Binder { cat, params, ctes: vec![] }
    }

    // ------------------------------------------------------------ queries

    pub fn bind_query(&mut self, q: &ast::Query, outer: Option<&Schema>) -> Result<LogicalPlan> {
        let saved = self.ctes.len();
        for cte in &q.ctes {
            let mut plan = self.bind_query(&cte.query, None)?;
            if !cte.columns.is_empty() {
                let sch = plan.schema().clone();
                if cte.columns.len() != sch.len() {
                    return Err(Error::semantic(format!("CTE {} declares {} columns but its query returns {}", cte.name, cte.columns.len(), sch.len())));
                }
                let exprs = (0..sch.len()).map(Expr::Column).collect();
                let fields = sch.iter().zip(&cte.columns).map(|(f, n)| Field::new(None, n, f.ty)).collect();
                plan = LogicalPlan::Project { input: Box::new(plan), exprs, schema: fields };
            }
            self.ctes.push((cte.name.clone(), plan));
        }
        let mut plan = match &q.body {
            ast::SetExpr::Select(s) => self.bind_select(s, &q.order_by, outer)?,
            body => {
                let p = self.bind_set_expr(body, outer)?;
                self.apply_output_order(p, &q.order_by)?
            }
        };
        plan = self.apply_limit(plan, q.limit.as_ref(), q.offset.as_ref())?;
        self.ctes.truncate(saved);
        Ok(plan)
    }

    fn const_int(&mut self, e: &ast::Expr, what: &str) -> Result<Option<i64>> {
        let mut cx = ExprCx::plain(vec![], None);
        let (b, _) = self.bind_expr(e, &mut cx)?;
        if !b.is_constant() {
            return Err(Error::semantic(format!("{what} must be a constant expression")));
        }
        match eval::eval(&b, &[])? {
            Value::Int(i) => Ok(Some(i)),
            Value::Null => Ok(None),
            o => Err(Error::type_err(format!("{what} must be an integer, found {}", o.data_type()))),
        }
    }

    fn apply_limit(&mut self, plan: LogicalPlan, limit: Option<&ast::Expr>, offset: Option<&ast::Expr>) -> Result<LogicalPlan> {
        if limit.is_none() && offset.is_none() {
            return Ok(plan);
        }
        let l = match limit {
            Some(e) => self.const_int(e, "LIMIT")?.filter(|&n| n >= 0).map(|n| n as u64),
            None => None,
        };
        let o = match offset {
            Some(e) => self.const_int(e, "OFFSET")?.unwrap_or(0).max(0) as u64,
            None => 0,
        };
        Ok(LogicalPlan::Limit { input: Box::new(plan), limit: l, offset: o })
    }

    fn bind_set_expr(&mut self, body: &ast::SetExpr, outer: Option<&Schema>) -> Result<LogicalPlan> {
        match body {
            ast::SetExpr::Select(s) => self.bind_select(s, &[], outer),
            ast::SetExpr::Nested(q) => self.bind_query(q, outer),
            ast::SetExpr::Values(rows) => self.bind_values(rows),
            ast::SetExpr::SetOp { op, all, left, right } => {
                let l = self.bind_set_expr(left, outer)?;
                let r = self.bind_set_expr(right, outer)?;
                self.make_set_op(*op, *all, l, r)
            }
        }
    }

    fn make_set_op(&mut self, op: SetOpKind, all: bool, l: LogicalPlan, r: LogicalPlan) -> Result<LogicalPlan> {
        let (ls, rs) = (l.schema().clone(), r.schema().clone());
        if ls.len() != rs.len() {
            return Err(Error::semantic(format!("set operation inputs have {} and {} columns", ls.len(), rs.len())));
        }
        let mut types = Vec::new();
        for (a, b) in ls.iter().zip(&rs) {
            types.push(unify_types(a.ty, b.ty, "set operation")?);
        }
        let l = self.coerce_plan(l, &types);
        let r = self.coerce_plan(r, &types);
        let schema = ls.iter().zip(&types).map(|(f, t)| Field::new(None, &f.name, *t)).collect();
        Ok(LogicalPlan::SetOp { op, all, left: Box::new(l), right: Box::new(r), schema })
    }

    /// Insert casts so the plan's columns have exactly `types`.
    fn coerce_plan(&self, plan: LogicalPlan, types: &[DataType]) -> LogicalPlan {
        let sch = plan.schema().clone();
        if sch.iter().zip(types).all(|(f, t)| f.ty == *t) {
            return plan;
        }
        let exprs = sch.iter().zip(types).enumerate().map(|(i, (f, t))| cast_to(Expr::Column(i), f.ty, *t)).collect();
        let fields = sch.iter().zip(types).map(|(f, t)| Field { qualifier: f.qualifier.clone(), name: f.name.clone(), ty: *t }).collect();
        LogicalPlan::Project { input: Box::new(plan), exprs, schema: fields }
    }

    fn bind_values(&mut self, rows: &[Vec<ast::Expr>]) -> Result<LogicalPlan> {
        let n = rows[0].len();
        let mut bound: Vec<Vec<(Expr, DataType)>> = Vec::new();
        for r in rows {
            if r.len() != n {
                return Err(Error::semantic("VALUES rows must all have the same number of columns"));
            }
            let mut cx = ExprCx::plain(vec![], None);
            bound.push(r.iter().map(|e| self.bind_expr(e, &mut cx)).collect::<Result<_>>()?);
        }
        let mut types = vec![DataType::Null; n];
        for r in &bound {
            for (i, (_, t)) in r.iter().enumerate() {
                types[i] = unify_types(types[i], *t, "VALUES")?;
            }
        }
        let rows = bound.into_iter().map(|r| r.into_iter().enumerate().map(|(i, (e, t))| cast_to(e, t, types[i])).collect()).collect();
        let schema = types.iter().enumerate().map(|(i, t)| Field::new(None, &format!("column{}", i + 1), *t)).collect();
        Ok(LogicalPlan::Values { rows, schema })
    }

    /// ORDER BY over the output of a set operation or VALUES: ordinals, output names or expressions of output columns.
    fn apply_output_order(&mut self, plan: LogicalPlan, order_by: &[ast::OrderItem]) -> Result<LogicalPlan> {
        if order_by.is_empty() {
            return Ok(plan);
        }
        let schema = plan.schema().clone();
        let mut keys = Vec::new();
        for item in order_by {
            let expr = match &item.expr {
                ast::Expr::Literal(Value::Int(n)) => {
                    if *n < 1 || *n as usize > schema.len() {
                        return Err(Error::semantic(format!("ORDER BY position {n} is out of range")));
                    }
                    Expr::Column(*n as usize - 1)
                }
                e => {
                    let mut cx = ExprCx::plain(schema.clone(), None);
                    self.bind_expr(e, &mut cx)?.0
                }
            };
            keys.push(SortKey { expr, desc: item.desc, nulls_first: default_nulls_first(item.desc, item.nulls_first) });
        }
        Ok(LogicalPlan::Sort { input: Box::new(plan), keys })
    }

    // --------------------------------------------------------------- FROM

    fn bind_from(&mut self, f: &ast::FromItem) -> Result<(LogicalPlan, Vec<usize>)> {
        match f {
            ast::FromItem::Table { name, alias } => {
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                if let Some((_, plan)) = self.ctes.iter().rev().find(|(n, _)| n == name) {
                    return Ok((requalify(plan.clone(), &qual), vec![]));
                }
                let table = self.cat.table(name)?.clone();
                let schema: Schema = table.columns.iter().map(|c| Field::new(Some(&qual), &c.name, c.ty)).collect();
                let projection = (0..table.columns.len()).collect();
                Ok((LogicalPlan::Scan { table, alias: qual, projection, filters: vec![], rowid: false, schema }, vec![]))
            }
            ast::FromItem::Subquery { query, alias } => {
                let p = self.bind_query(query, None)?;
                Ok((requalify(p, alias), vec![]))
            }
            ast::FromItem::Join { left, right, kind, constraint } => {
                let (l, lh) = self.bind_from(left)?;
                let (r, rh) = self.bind_from(right)?;
                let ln = l.schema().len();
                let mut hidden = lh;
                hidden.extend(rh.into_iter().map(|i| i + ln));
                let schema = join_schema(l.schema(), r.schema(), JoinType::Inner);
                let jt = match kind {
                    ast::JoinKind::Inner | ast::JoinKind::Cross => JoinType::Inner,
                    ast::JoinKind::Left => JoinType::Left,
                    ast::JoinKind::Right => JoinType::Right,
                    ast::JoinKind::Full => JoinType::Full,
                };
                let on = match constraint {
                    ast::JoinConstraint::None => None,
                    ast::JoinConstraint::On(e) => {
                        let mut cx = ExprCx::plain(schema.clone(), None);
                        cx.hidden = hidden.clone();
                        let (b, t) = self.bind_expr(e, &mut cx)?;
                        if !matches!(t, DataType::Bool | DataType::Null) {
                            return Err(Error::type_err("JOIN ... ON needs a boolean expression"));
                        }
                        Some(b)
                    }
                    ast::JoinConstraint::Using(cols) => {
                        if matches!(jt, JoinType::Full) {
                            return Err(Error::unsupported("USING with FULL JOIN"));
                        }
                        let mut conj = Vec::new();
                        for c in cols {
                            let li = l.schema().iter().enumerate().filter(|(i, f)| f.name == *c && !hidden.contains(i)).map(|(i, _)| i).collect::<Vec<_>>();
                            let ri = r.schema().iter().position(|f| f.name == *c);
                            let (Some(&li), Some(ri)) = (li.first(), ri) else {
                                return Err(Error::semantic(format!("USING column {c} must exist on both sides of the join")));
                            };
                            let (lt, rt) = (l.schema()[li].ty, r.schema()[ri].ty);
                            unify_types(lt, rt, "USING")?;
                            conj.push(Expr::binary(BinOp::Eq, Expr::Column(li), Expr::Column(ln + ri)));
                            if jt == JoinType::Right {
                                hidden.push(li);
                            } else {
                                hidden.push(ln + ri);
                            }
                        }
                        and_all(conj)
                    }
                };
                Ok((LogicalPlan::Join { left: Box::new(l), right: Box::new(r), kind: jt, on, schema }, hidden))
            }
        }
    }

    // ------------------------------------------------------------- SELECT

    fn bind_select(&mut self, s: &ast::Select, order_by: &[ast::OrderItem], outer: Option<&Schema>) -> Result<LogicalPlan> {
        let (mut plan, hidden) = match &s.from {
            Some(f) => self.bind_from(f)?,
            None => (LogicalPlan::Values { rows: vec![vec![]], schema: vec![] }, vec![]),
        };
        let scope = plan.schema().clone();
        let outer_s = outer.cloned();

        if let Some(w) = &s.filter {
            if ast_has_agg(w) {
                return Err(Error::semantic("aggregate functions are not allowed in WHERE"));
            }
            let mut cx = ExprCx::plain(scope.clone(), outer_s.clone());
            cx.hidden = hidden.clone();
            let (p, t) = self.bind_expr(w, &mut cx)?;
            if !matches!(t, DataType::Bool | DataType::Null) {
                return Err(Error::type_err(format!("WHERE needs a boolean expression, found {t}")));
            }
            plan = LogicalPlan::Filter { input: Box::new(plan), predicate: p };
        }

        // Expand the select list.
        struct Item {
            ast: Option<ast::Expr>,
            direct: Option<usize>,
            name: String,
        }
        let mut items: Vec<Item> = Vec::new();
        for it in &s.items {
            match it {
                ast::SelectItem::Wildcard => {
                    for (i, f) in scope.iter().enumerate() {
                        if !hidden.contains(&i) {
                            items.push(Item { ast: None, direct: Some(i), name: f.name.clone() });
                        }
                    }
                    if scope.is_empty() {
                        return Err(Error::semantic("SELECT * requires a FROM clause"));
                    }
                }
                ast::SelectItem::QualifiedWildcard(q) => {
                    let before = items.len();
                    for (i, f) in scope.iter().enumerate() {
                        if f.qualifier.as_deref() == Some(q) && !hidden.contains(&i) {
                            items.push(Item { ast: None, direct: Some(i), name: f.name.clone() });
                        }
                    }
                    if items.len() == before {
                        return Err(Error::semantic(format!("no table named {q} in FROM clause")));
                    }
                }
                ast::SelectItem::Expr { expr, alias } => {
                    let name = alias.clone().unwrap_or_else(|| match expr {
                        ast::Expr::Column(p) => p.last().unwrap().clone(),
                        _ => String::new(),
                    });
                    items.push(Item { ast: Some(expr.clone()), direct: None, name });
                }
            }
        }

        let is_agg = !s.group_by.is_empty() || s.having.is_some() || items.iter().any(|i| i.ast.as_ref().is_some_and(ast_has_agg)) || order_by.iter().any(|o| ast_has_agg(&o.expr));
        let has_window = items.iter().any(|i| i.ast.as_ref().is_some_and(contains_window)) || order_by.iter().any(|o| contains_window(&o.expr));

        let mut cx = ExprCx::plain(scope.clone(), outer_s.clone());
        cx.hidden = hidden.clone();
        cx.allow_agg = true;
        if has_window {
            cx.wins = Some(vec![]);
        }

        // GROUP BY.
        let mut group_asts: Vec<ast::Expr> = Vec::new();
        if is_agg {
            for g in &s.group_by {
                let resolved = match g {
                    ast::Expr::Literal(Value::Int(n)) => {
                        let Some(it) = items.get((*n as usize).wrapping_sub(1)).filter(|_| *n >= 1) else {
                            return Err(Error::semantic(format!("GROUP BY position {n} is out of range")));
                        };
                        match (&it.ast, it.direct) {
                            (Some(a), _) => a.clone(),
                            (None, Some(d)) => ast::Expr::Column(vec![scope[d].qualifier.clone().unwrap_or_default(), scope[d].name.clone()].into_iter().filter(|p| !p.is_empty()).collect()),
                            _ => unreachable!(),
                        }
                    }
                    ast::Expr::Column(p) if p.len() == 1 && !scope.iter().any(|f| f.name == p[0]) => {
                        match items.iter().find(|i| i.name == p[0] && i.ast.is_some()) {
                            Some(i) => i.ast.clone().unwrap(),
                            None => g.clone(),
                        }
                    }
                    other => other.clone(),
                };
                if ast_has_agg(&resolved) {
                    return Err(Error::semantic("aggregate functions are not allowed in GROUP BY"));
                }
                group_asts.push(resolved);
            }
            let mut gexprs = Vec::new();
            for g in &group_asts {
                let (e, _) = self.bind_expr(g, &mut cx)?;
                gexprs.push(e);
            }
            cx.agg = Some(AggState { group_exprs: gexprs, aggs: vec![] });
        }

        // Select list.
        let mut out_exprs: Vec<Expr> = Vec::new();
        let mut out_types: Vec<DataType> = Vec::new();
        let mut out_names: Vec<String> = Vec::new();
        for it in &items {
            let (e, t) = match (&it.ast, it.direct) {
                (Some(a), _) => self.bind_expr(a, &mut cx)?,
                (None, Some(d)) => {
                    if is_agg {
                        let ast_col = ast::Expr::Column(match &scope[d].qualifier {
                            Some(q) => vec![q.clone(), scope[d].name.clone()],
                            None => vec![scope[d].name.clone()],
                        });
                        self.bind_expr(&ast_col, &mut cx)?
                    } else {
                        (Expr::Column(d), scope[d].ty)
                    }
                }
                _ => unreachable!(),
            };
            out_names.push(if it.name.is_empty() { String::new() } else { it.name.clone() });
            out_exprs.push(e);
            out_types.push(t);
        }

        // HAVING.
        let having = match &s.having {
            Some(h) => {
                let (e, t) = self.bind_expr(h, &mut cx)?;
                if !matches!(t, DataType::Bool | DataType::Null) {
                    return Err(Error::type_err("HAVING needs a boolean expression"));
                }
                Some(e)
            }
            None => None,
        };

        // ORDER BY: resolve to output positions, adding hidden columns when needed.
        let n_items = out_exprs.len();
        let mut sort_keys: Vec<SortKey> = Vec::new();
        for o in order_by {
            let pos = match &o.expr {
                ast::Expr::Literal(Value::Int(n)) => {
                    if *n < 1 || *n as usize > n_items {
                        return Err(Error::semantic(format!("ORDER BY position {n} is out of range")));
                    }
                    Some(*n as usize - 1)
                }
                ast::Expr::Column(p) if p.len() == 1 => out_names.iter().position(|n| *n == p[0]),
                _ => None,
            };
            let col = match pos {
                Some(p) => p,
                None => {
                    let (e, t) = self.bind_expr(&o.expr, &mut cx)?;
                    match out_exprs.iter().position(|x| *x == e) {
                        Some(p) => p,
                        None => {
                            if s.distinct {
                                return Err(Error::semantic("with SELECT DISTINCT, ORDER BY expressions must appear in the select list"));
                            }
                            out_exprs.push(e);
                            out_types.push(t);
                            out_names.push(String::new());
                            out_exprs.len() - 1
                        }
                    }
                }
            };
            sort_keys.push(SortKey { expr: Expr::Column(col), desc: o.desc, nulls_first: default_nulls_first(o.desc, o.nulls_first) });
        }

        // Assemble: Aggregate -> Filter(having) -> Window -> Project -> Distinct -> Sort -> strip.
        let mut width = scope.len();
        if let Some(agg) = cx.agg.take() {
            let mut fields: Schema = Vec::new();
            let names = schema_names(&scope);
            for (i, g) in agg.group_exprs.iter().enumerate() {
                let t = infer_type(g, &scope);
                fields.push(Field::new(None, &g.display(&names), t));
                let _ = i;
            }
            for a in &agg.aggs {
                let label = match &a.arg {
                    Some(x) => format!("{}({}{})", a.func.name(), if a.distinct { "distinct " } else { "" }, x.display(&names)),
                    None => a.func.name().to_string(),
                };
                fields.push(Field::new(None, &label, a.ty));
            }
            width = fields.len();
            plan = LogicalPlan::Aggregate { input: Box::new(plan), group_by: agg.group_exprs, aggs: agg.aggs, schema: fields };
            if let Some(h) = having {
                plan = LogicalPlan::Filter { input: Box::new(plan), predicate: h };
            }
        }
        let fix = |e: Expr, w: usize| e.remap(&|i| if i >= WIN_BASE { w + (i - WIN_BASE) } else { i });
        if let Some(calls) = cx.wins.take() {
            let mut fields = plan.schema().clone();
            for (k, c) in calls.iter().enumerate() {
                fields.push(Field::new(None, &format!("{}#{k}", c.func.name()), c.ty));
            }
            let w = width;
            let calls = calls
                .into_iter()
                .map(|mut c| {
                    c.args = c.args.into_iter().map(|e| fix(e, w)).collect();
                    c.partition_by = c.partition_by.into_iter().map(|e| fix(e, w)).collect();
                    c.order_by = c.order_by.into_iter().map(|mut k| {
                        k.expr = fix(k.expr, w);
                        k
                    }).collect();
                    c
                })
                .collect();
            plan = LogicalPlan::Window { input: Box::new(plan), calls, schema: fields };
        }
        let in_names = schema_names(plan.schema());
        let out_exprs: Vec<Expr> = out_exprs.into_iter().map(|e| fix(e, width)).collect();
        let fields: Schema = out_exprs
            .iter()
            .zip(&out_types)
            .zip(&out_names)
            .map(|((e, t), n)| Field::new(None, &if n.is_empty() { e.display(&in_names) } else { n.clone() }, *t))
            .collect();
        plan = LogicalPlan::Project { input: Box::new(plan), exprs: out_exprs, schema: fields };
        if s.distinct {
            plan = LogicalPlan::Distinct { input: Box::new(plan) };
        }
        if !sort_keys.is_empty() {
            plan = LogicalPlan::Sort { input: Box::new(plan), keys: sort_keys };
        }
        if plan.schema().len() > n_items {
            let sch: Schema = plan.schema()[..n_items].to_vec();
            plan = LogicalPlan::Project { input: Box::new(plan), exprs: (0..n_items).map(Expr::Column).collect(), schema: sch };
        }
        Ok(plan)
    }

    // -------------------------------------------------------- expressions

    fn bind_plain(&mut self, e: &ast::Expr, cx: &mut ExprCx) -> Result<(Expr, DataType)> {
        let (agg, wins, allow) = (cx.agg.take(), cx.wins.take(), cx.allow_agg);
        cx.allow_agg = false;
        let r = self.bind_expr(e, cx);
        cx.agg = agg;
        cx.wins = wins;
        cx.allow_agg = allow;
        r
    }

    fn bind_expr(&mut self, e: &ast::Expr, cx: &mut ExprCx) -> Result<(Expr, DataType)> {
        use ast::Expr as A;
        // In an aggregate query an expression equal to a GROUP BY expression is a group column.
        if cx.agg.is_some() && !matches!(e, A::Literal(_) | A::Param(_)) {
            let is_call = matches!(e, A::Function { name, args, star, over, .. } if over.is_some() || *star || is_agg_name(name, args.len()));
            if !is_call && !ast_has_agg(e) {
                if let Ok((pe, ty)) = self.bind_plain(e, cx) {
                    if let Some(i) = cx.agg.as_ref().unwrap().group_exprs.iter().position(|g| *g == pe) {
                        return Ok((Expr::Column(i), ty));
                    }
                }
            }
        }
        match e {
            A::Literal(v) => Ok((Expr::Literal(v.clone()), v.data_type())),
            A::Param(i) => match self.params {
                None => Ok((Expr::Literal(Value::Null), DataType::Null)),
                Some(p) => {
                    let v = p.get(*i).ok_or_else(|| Error::semantic(format!("parameter {} was not supplied", i + 1)))?;
                    Ok((Expr::Literal(v.clone()), v.data_type()))
                }
            },
            A::Column(parts) => {
                if cx.agg.is_some() {
                    return Err(Error::semantic(format!("column {} must appear in the GROUP BY clause or be used in an aggregate function", parts.join("."))));
                }
                resolve_column(cx, parts)
            }
            A::Unary { op, expr } => {
                let (x, t) = self.bind_expr(expr, cx)?;
                match op {
                    UnOp::Plus => {
                        if !t.is_numeric() && t != DataType::Null {
                            return Err(Error::type_err(format!("unary + needs a number, found {t}")));
                        }
                        Ok((x, t))
                    }
                    UnOp::Neg => {
                        if !t.is_numeric() && t != DataType::Null {
                            return Err(Error::type_err(format!("cannot negate {t}")));
                        }
                        Ok((Expr::Neg(Box::new(x)), t))
                    }
                    UnOp::Not => {
                        if !matches!(t, DataType::Bool | DataType::Null) {
                            return Err(Error::type_err(format!("NOT needs a boolean, found {t}")));
                        }
                        Ok((Expr::Not(Box::new(x)), DataType::Bool))
                    }
                }
            }
            A::Binary { op, left, right } => {
                let (l, lt) = self.bind_expr(left, cx)?;
                let (r, rt) = self.bind_expr(right, cx)?;
                let ty = binary_type(*op, lt, rt)?;
                Ok((Expr::binary(*op, l, r), ty))
            }
            A::IsNull { expr, negated } => {
                let (x, _) = self.bind_expr(expr, cx)?;
                Ok((Expr::IsNull { expr: Box::new(x), negated: *negated }, DataType::Bool))
            }
            A::Between { expr, low, high, negated } => {
                let (x, xt) = self.bind_expr(expr, cx)?;
                let (lo, lt) = self.bind_expr(low, cx)?;
                let (hi, ht) = self.bind_expr(high, cx)?;
                binary_type(BinOp::Ge, xt, lt)?;
                binary_type(BinOp::Le, xt, ht)?;
                let e = Expr::and(Expr::binary(BinOp::Ge, x.clone(), lo), Expr::binary(BinOp::Le, x, hi));
                Ok((if *negated { Expr::Not(Box::new(e)) } else { e }, DataType::Bool))
            }
            A::InList { expr, list, negated } => {
                let (x, xt) = self.bind_expr(expr, cx)?;
                if list.is_empty() {
                    return Ok((Expr::Literal(Value::Bool(*negated)), DataType::Bool));
                }
                let mut items = Vec::new();
                for i in list {
                    let (b, t) = self.bind_expr(i, cx)?;
                    binary_type(BinOp::Eq, xt, t)?;
                    items.push(b);
                }
                Ok((Expr::InList { expr: Box::new(x), list: items, negated: *negated }, DataType::Bool))
            }
            A::InSubquery { expr, query, negated } => {
                let (x, xt) = self.bind_expr(expr, cx)?;
                let outer = if cx.agg.is_some() { None } else { Some(cx.scope.clone()) };
                let plan = self.bind_query(query, outer.as_ref())?;
                if plan.schema().len() != 1 {
                    return Err(Error::semantic(format!("IN subquery must return one column, it returns {}", plan.schema().len())));
                }
                binary_type(BinOp::Eq, xt, plan.schema()[0].ty)?;
                Ok((
                    Expr::Subquery(Arc::new(SubqueryExpr { kind: SubKind::In, negated: *negated, test: Some(x), plan: SubPlan::Logical(Box::new(plan)), cell: Default::default() })),
                    DataType::Bool,
                ))
            }
            A::Exists { query, negated } => {
                let outer = if cx.agg.is_some() { None } else { Some(cx.scope.clone()) };
                let plan = self.bind_query(query, outer.as_ref())?;
                Ok((
                    Expr::Subquery(Arc::new(SubqueryExpr { kind: SubKind::Exists, negated: *negated, test: None, plan: SubPlan::Logical(Box::new(plan)), cell: Default::default() })),
                    DataType::Bool,
                ))
            }
            A::Subquery(query) => {
                let outer = if cx.agg.is_some() { None } else { Some(cx.scope.clone()) };
                let plan = self.bind_query(query, outer.as_ref())?;
                if plan.schema().len() != 1 {
                    return Err(Error::semantic(format!("scalar subquery must return one column, it returns {}", plan.schema().len())));
                }
                let t = plan.schema()[0].ty;
                Ok((Expr::Subquery(Arc::new(SubqueryExpr { kind: SubKind::Scalar, negated: false, test: None, plan: SubPlan::Logical(Box::new(plan)), cell: Default::default() })), t))
            }
            A::Like { expr, pattern, negated } => {
                let (x, xt) = self.bind_expr(expr, cx)?;
                let (p, pt) = self.bind_expr(pattern, cx)?;
                for t in [xt, pt] {
                    if !matches!(t, DataType::Text | DataType::Null) {
                        return Err(Error::type_err(format!("LIKE needs text operands, found {t}")));
                    }
                }
                Ok((Expr::Like { expr: Box::new(x), pattern: Box::new(p), negated: *negated }, DataType::Bool))
            }
            A::Case { operand, whens, else_expr } => {
                let op = match operand {
                    Some(o) => Some(self.bind_expr(o, cx)?),
                    None => None,
                };
                let mut branches = Vec::new();
                let mut rty = DataType::Null;
                for (c, t) in whens {
                    let (ce, ct) = self.bind_expr(c, cx)?;
                    let cond = match &op {
                        Some((oe, ot)) => {
                            binary_type(BinOp::Eq, *ot, ct)?;
                            Expr::binary(BinOp::Eq, oe.clone(), ce)
                        }
                        None => {
                            if !matches!(ct, DataType::Bool | DataType::Null) {
                                return Err(Error::type_err("CASE WHEN needs a boolean condition"));
                            }
                            ce
                        }
                    };
                    let (te, tt) = self.bind_expr(t, cx)?;
                    rty = unify_types(rty, tt, "CASE")?;
                    branches.push((cond, te, tt));
                }
                let el = match else_expr {
                    Some(x) => {
                        let (xe, xt) = self.bind_expr(x, cx)?;
                        rty = unify_types(rty, xt, "CASE")?;
                        Some((xe, xt))
                    }
                    None => None,
                };
                Ok((
                    Expr::Case {
                        whens: branches.into_iter().map(|(c, t, tt)| (c, cast_to(t, tt, rty))).collect(),
                        else_expr: el.map(|(x, xt)| Box::new(cast_to(x, xt, rty))),
                    },
                    rty,
                ))
            }
            A::Cast { expr, to } => {
                let (x, _) = self.bind_expr(expr, cx)?;
                Ok((Expr::Cast { expr: Box::new(x), to: *to }, *to))
            }
            A::Function { name, args, distinct, star, over } => self.bind_function(name, args, *distinct, *star, over.as_ref(), cx),
        }
    }

    fn bind_function(&mut self, name: &str, args: &[ast::Expr], distinct: bool, star: bool, over: Option<&ast::WindowSpec>, cx: &mut ExprCx) -> Result<(Expr, DataType)> {
        if let Some(spec) = over {
            return self.bind_window(name, args, distinct, star, spec, cx);
        }
        if star || is_agg_name(name, args.len()) {
            if name != "count" && star {
                return Err(Error::semantic(format!("{name}(*) is not valid")));
            }
            if !cx.allow_agg || cx.agg.is_none() {
                return Err(Error::semantic(format!("aggregate function {name} is not allowed here")));
            }
            let call = self.bind_agg_call(name, args, distinct, star, cx)?;
            let agg = cx.agg.as_mut().unwrap();
            let k = match agg.aggs.iter().position(|a| *a == call) {
                Some(k) => k,
                None => {
                    agg.aggs.push(call.clone());
                    agg.aggs.len() - 1
                }
            };
            return Ok((Expr::Column(agg.group_exprs.len() + k), call.ty));
        }
        let mut bound = Vec::new();
        for a in args {
            bound.push(self.bind_expr(a, cx)?);
        }
        scalar_function(name, bound)
    }

    fn bind_agg_call(&mut self, name: &str, args: &[ast::Expr], distinct: bool, star: bool, cx: &mut ExprCx) -> Result<AggCall> {
        if star {
            return Ok(AggCall { func: AggFn::CountStar, arg: None, distinct: false, ty: DataType::Int });
        }
        if args.len() != 1 {
            return Err(Error::semantic(format!("{name}() takes exactly one argument")));
        }
        let (a, t) = self.bind_plain(&args[0], cx)?;
        let (func, ty) = match name {
            "count" => (AggFn::Count, DataType::Int),
            "sum" | "avg" => {
                if !t.is_numeric() && t != DataType::Null {
                    return Err(Error::type_err(format!("{name}() needs a numeric argument, found {t}")));
                }
                if name == "sum" { (AggFn::Sum, if t == DataType::Null { DataType::Int } else { t }) } else { (AggFn::Avg, DataType::Real) }
            }
            "min" => (AggFn::Min, t),
            _ => (AggFn::Max, t),
        };
        Ok(AggCall { func, arg: Some(a), distinct, ty })
    }

    fn bind_window(&mut self, name: &str, args: &[ast::Expr], distinct: bool, star: bool, spec: &ast::WindowSpec, cx: &mut ExprCx) -> Result<(Expr, DataType)> {
        if cx.wins.is_none() {
            return Err(Error::semantic("window functions are only allowed in the select list and ORDER BY"));
        }
        if distinct {
            return Err(Error::unsupported("DISTINCT in window functions"));
        }
        let mut bargs = Vec::new();
        for a in args {
            bargs.push(self.bind_expr(a, cx)?);
        }
        let mut partition_by = Vec::new();
        for p in &spec.partition_by {
            partition_by.push(self.bind_expr(p, cx)?.0);
        }
        let mut order_by = Vec::new();
        for o in &spec.order_by {
            order_by.push(SortKey { expr: self.bind_expr(&o.expr, cx)?.0, desc: o.desc, nulls_first: default_nulls_first(o.desc, o.nulls_first) });
        }
        let lit_int = |e: &Expr, what: &str| -> Result<i64> {
            match e {
                Expr::Literal(Value::Int(i)) => Ok(*i),
                _ => Err(Error::semantic(format!("{what} must be an integer literal"))),
            }
        };
        let arity = |n: std::ops::RangeInclusive<usize>| -> Result<()> {
            if n.contains(&bargs.len()) { Ok(()) } else { Err(Error::semantic(format!("wrong number of arguments to window function {name}"))) }
        };
        let (func, ty, wargs): (WinFn, DataType, Vec<Expr>) = match name {
            "row_number" | "rank" | "dense_rank" => {
                arity(0..=0)?;
                (
                    match name {
                        "row_number" => WinFn::RowNumber,
                        "rank" => WinFn::Rank,
                        _ => WinFn::DenseRank,
                    },
                    DataType::Int,
                    vec![],
                )
            }
            "ntile" => {
                arity(1..=1)?;
                if lit_int(&bargs[0].0, "ntile bucket count")? < 1 {
                    return Err(Error::semantic("ntile bucket count must be positive"));
                }
                (WinFn::Ntile, DataType::Int, vec![bargs[0].0.clone()])
            }
            "lag" | "lead" => {
                arity(1..=3)?;
                let mut ty = bargs[0].1;
                let mut w = vec![bargs[0].0.clone()];
                if bargs.len() > 1 {
                    if lit_int(&bargs[1].0, "lag/lead offset")? < 0 {
                        return Err(Error::semantic("lag/lead offset must not be negative"));
                    }
                    w.push(bargs[1].0.clone());
                } else {
                    w.push(Expr::Literal(Value::Int(1)));
                }
                if bargs.len() > 2 {
                    ty = unify_types(ty, bargs[2].1, "lag/lead default")?;
                    w.push(bargs[2].0.clone());
                }
                (if name == "lag" { WinFn::Lag } else { WinFn::Lead }, ty, w)
            }
            "first_value" | "last_value" => {
                arity(1..=1)?;
                (if name == "first_value" { WinFn::FirstValue } else { WinFn::LastValue }, bargs[0].1, vec![bargs[0].0.clone()])
            }
            "count" | "sum" | "avg" | "min" | "max" => {
                if star {
                    (WinFn::Agg(AggFn::CountStar), DataType::Int, vec![])
                } else {
                    arity(1..=1)?;
                    let t = bargs[0].1;
                    let (f, ty) = match name {
                        "count" => (AggFn::Count, DataType::Int),
                        "sum" | "avg" => {
                            if !t.is_numeric() && t != DataType::Null {
                                return Err(Error::type_err(format!("{name}() needs a numeric argument, found {t}")));
                            }
                            if name == "sum" { (AggFn::Sum, if t == DataType::Null { DataType::Int } else { t }) } else { (AggFn::Avg, DataType::Real) }
                        }
                        "min" => (AggFn::Min, t),
                        _ => (AggFn::Max, t),
                    };
                    (WinFn::Agg(f), ty, vec![bargs[0].0.clone()])
                }
            }
            other => return Err(Error::semantic(format!("unknown window function {other}"))),
        };
        let frame = match &spec.frame {
            Some(f) => {
                if f.unit == FrameUnit::Range && (!matches!(f.start, FrameBound::UnboundedPreceding | FrameBound::CurrentRow) || !matches!(f.end, FrameBound::UnboundedFollowing | FrameBound::CurrentRow)) {
                    return Err(Error::unsupported("RANGE frames with offsets"));
                }
                let rank = |b: FrameBound| match b {
                    FrameBound::UnboundedPreceding => (0, 0i128),
                    FrameBound::Preceding(n) => (1, -(n as i128)),
                    FrameBound::CurrentRow => (1, 0),
                    FrameBound::Following(n) => (1, n as i128),
                    FrameBound::UnboundedFollowing => (2, 0),
                };
                if rank(f.start) > rank(f.end) {
                    return Err(Error::semantic("window frame start must not come after its end"));
                }
                *f
            }
            None if order_by.is_empty() => Frame { unit: FrameUnit::Range, start: FrameBound::UnboundedPreceding, end: FrameBound::UnboundedFollowing },
            None => Frame { unit: FrameUnit::Range, start: FrameBound::UnboundedPreceding, end: FrameBound::CurrentRow },
        };
        let call = WindowCall { func, args: wargs, distinct: false, partition_by, order_by, frame, ty };
        let wins = cx.wins.as_mut().unwrap();
        let k = match wins.iter().position(|c| *c == call) {
            Some(k) => k,
            None => {
                wins.push(call);
                wins.len() - 1
            }
        };
        Ok((Expr::Column(WIN_BASE + k), ty))
    }

    // ---------------------------------------------------------------- DML

    pub fn bind_insert(&mut self, ins: &ast::Insert) -> Result<InsertPlan> {
        let table = self.cat.table(&ins.table)?.clone();
        let columns: Vec<usize> = if ins.columns.is_empty() {
            (0..table.columns.len()).collect()
        } else {
            let mut v = Vec::new();
            for c in &ins.columns {
                let i = table.col_index(c).ok_or_else(|| Error::semantic(format!("table {} has no column {c}", table.name)))?;
                if v.contains(&i) {
                    return Err(Error::semantic(format!("column {c} specified more than once")));
                }
                v.push(i);
            }
            v
        };
        let source = match &ins.source {
            ast::InsertSource::Values(rows) => self.bind_values(rows)?,
            ast::InsertSource::Query(q) => self.bind_query(q, None)?,
        };
        if source.schema().len() != columns.len() {
            return Err(Error::semantic(format!("INSERT has {} target columns but {} values", columns.len(), source.schema().len())));
        }
        for (f, &c) in source.schema().iter().zip(&columns) {
            let ct = table.columns[c].ty;
            if f.ty != DataType::Null && f.ty != ct && !(f.ty == DataType::Int && ct == DataType::Real) {
                return Err(Error::type_err(format!("cannot insert {} into column {}.{} of type {}", f.ty, table.name, table.columns[c].name, ct)));
            }
        }
        Ok(InsertPlan { table, columns, source })
    }

    fn table_scan(&self, table: &Arc<TableDef>) -> (LogicalPlan, Schema) {
        let mut schema: Schema = table.columns.iter().map(|c| Field::new(Some(&table.name), &c.name, c.ty)).collect();
        let scope = schema.clone();
        schema.push(Field::new(None, "__rowid", DataType::Int));
        (LogicalPlan::Scan { table: table.clone(), alias: table.name.clone(), projection: (0..table.columns.len()).collect(), filters: vec![], rowid: true, schema }, scope)
    }

    pub fn bind_update(&mut self, u: &ast::Update) -> Result<UpdatePlan> {
        let table = self.cat.table(&u.table)?.clone();
        let (mut plan, scope) = self.table_scan(&table);
        if let Some(f) = &u.filter {
            let mut cx = ExprCx::plain(scope.clone(), None);
            let (p, t) = self.bind_expr(f, &mut cx)?;
            if !matches!(t, DataType::Bool | DataType::Null) {
                return Err(Error::type_err("WHERE needs a boolean expression"));
            }
            plan = LogicalPlan::Filter { input: Box::new(plan), predicate: p };
        }
        let mut assignments = Vec::new();
        for (c, e) in &u.assignments {
            let i = table.col_index(c).ok_or_else(|| Error::semantic(format!("table {} has no column {c}", table.name)))?;
            if assignments.iter().any(|(j, _)| *j == i) {
                return Err(Error::semantic(format!("column {c} assigned more than once")));
            }
            let mut cx = ExprCx::plain(scope.clone(), None);
            let (b, t) = self.bind_expr(e, &mut cx)?;
            let ct = table.columns[i].ty;
            if t != DataType::Null && t != ct && !(t == DataType::Int && ct == DataType::Real) {
                return Err(Error::type_err(format!("cannot assign {t} to column {}.{c} of type {ct}", table.name)));
            }
            assignments.push((i, b));
        }
        Ok(UpdatePlan { table, assignments, source: plan })
    }

    pub fn bind_delete(&mut self, d: &ast::Delete) -> Result<DeletePlan> {
        let table = self.cat.table(&d.table)?.clone();
        let (mut plan, scope) = self.table_scan(&table);
        if let Some(f) = &d.filter {
            let mut cx = ExprCx::plain(scope, None);
            let (p, t) = self.bind_expr(f, &mut cx)?;
            if !matches!(t, DataType::Bool | DataType::Null) {
                return Err(Error::type_err("WHERE needs a boolean expression"));
            }
            plan = LogicalPlan::Filter { input: Box::new(plan), predicate: p };
        }
        Ok(DeletePlan { table, source: plan })
    }
}

fn contains_window(e: &ast::Expr) -> bool {
    use ast::Expr as E;
    match e {
        E::Function { args, over, .. } => over.is_some() || args.iter().any(contains_window),
        E::Unary { expr, .. } | E::IsNull { expr, .. } | E::Cast { expr, .. } => contains_window(expr),
        E::Binary { left, right, .. } => contains_window(left) || contains_window(right),
        E::Between { expr, low, high, .. } => contains_window(expr) || contains_window(low) || contains_window(high),
        E::InList { expr, list, .. } => contains_window(expr) || list.iter().any(contains_window),
        E::Like { expr, pattern, .. } => contains_window(expr) || contains_window(pattern),
        E::Case { operand, whens, else_expr } => {
            operand.as_deref().is_some_and(contains_window) || whens.iter().any(|(a, b)| contains_window(a) || contains_window(b)) || else_expr.as_deref().is_some_and(contains_window)
        }
        _ => false,
    }
}

/// Re-label every output column with `alias` as its qualifier.
fn requalify(plan: LogicalPlan, alias: &str) -> LogicalPlan {
    let sch = plan.schema().clone();
    let fields = sch.iter().map(|f| Field::new(Some(alias), &f.name, f.ty)).collect();
    LogicalPlan::Project { input: Box::new(plan), exprs: (0..sch.len()).map(Expr::Column).collect(), schema: fields }
}

fn resolve_column(cx: &ExprCx, parts: &[String]) -> Result<(Expr, DataType)> {
    let find = |schema: &Schema, hidden: &[usize]| -> Result<Option<usize>> {
        let matches: Vec<usize> = schema
            .iter()
            .enumerate()
            .filter(|(_, f)| match parts.len() {
                1 => f.name == parts[0],
                _ => f.name == parts[1] && f.qualifier.as_deref() == Some(parts[0].as_str()),
            })
            .map(|(i, _)| i)
            .collect();
        let visible: Vec<usize> = matches.iter().copied().filter(|i| !hidden.contains(i)).collect();
        match visible.len() {
            0 => Ok(matches.first().copied().filter(|_| false)),
            1 => Ok(Some(visible[0])),
            _ => Err(Error::semantic(format!("column reference {} is ambiguous", parts.join(".")))),
        }
    };
    if let Some(i) = find(&cx.scope, &cx.hidden)? {
        return Ok((Expr::Column(i), cx.scope[i].ty));
    }
    if let Some(o) = &cx.outer {
        if let Some(i) = find(o, &[])? {
            return Ok((Expr::OuterRef(i), o[i].ty));
        }
    }
    Err(Error::semantic(format!("unknown column {}", parts.join("."))))
}

pub fn binary_type(op: BinOp, l: DataType, r: DataType) -> Result<DataType> {
    use DataType::*;
    let bad = || Error::type_err(format!("operator {} cannot be applied to {l} and {r}", op.symbol()));
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => match (l, r) {
            (Int, Int) | (Int, Null) | (Null, Int) => Ok(Int),
            (Real, x) | (x, Real) if x.is_numeric() || x == Null => Ok(Real),
            (Null, Null) => Ok(Int),
            _ => Err(bad()),
        },
        BinOp::Rem => match (l, r) {
            (Int | Null, Int | Null) => Ok(Int),
            _ => Err(Error::type_err(format!("operator % requires integers, found {l} and {r}"))),
        },
        BinOp::Concat => Ok(Text),
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::NullSafeEq => {
            DataType::unify(l, r).map(|_| Bool).ok_or_else(|| Error::type_err(format!("cannot compare {l} with {r}")))
        }
        BinOp::And | BinOp::Or => match (l, r) {
            (Bool | Null, Bool | Null) => Ok(Bool),
            _ => Err(bad()),
        },
    }
}

fn scalar_function(name: &str, args: Vec<(Expr, DataType)>) -> Result<(Expr, DataType)> {
    use DataType::*;
    let n = args.len();
    let want = |lo: usize, hi: usize| -> Result<()> {
        if n >= lo && n <= hi { Ok(()) } else { Err(Error::semantic(format!("wrong number of arguments to {name}()"))) }
    };
    let (f, ty) = match name {
        "abs" => {
            want(1, 1)?;
            if !args[0].1.is_numeric() && args[0].1 != Null {
                return Err(Error::type_err("abs() needs a number"));
            }
            (ScalarFn::Abs, if args[0].1 == Null { Int } else { args[0].1 })
        }
        "length" => {
            want(1, 1)?;
            (ScalarFn::Length, Int)
        }
        "lower" | "upper" => {
            want(1, 1)?;
            (if name == "lower" { ScalarFn::Lower } else { ScalarFn::Upper }, Text)
        }
        "substr" | "substring" => {
            want(2, 3)?;
            for a in &args[1..] {
                if !matches!(a.1, Int | Null) {
                    return Err(Error::type_err("substr() positions must be integers"));
                }
            }
            (ScalarFn::Substr, Text)
        }
        "trim" | "ltrim" | "rtrim" => {
            want(1, 2)?;
            (
                match name {
                    "trim" => ScalarFn::Trim,
                    "ltrim" => ScalarFn::Ltrim,
                    _ => ScalarFn::Rtrim,
                },
                Text,
            )
        }
        "replace" => {
            want(3, 3)?;
            (ScalarFn::Replace, Text)
        }
        "round" => {
            want(1, 2)?;
            if !args[0].1.is_numeric() && args[0].1 != Null {
                return Err(Error::type_err("round() needs a number"));
            }
            if n == 2 && !matches!(args[1].1, Int | Null) {
                return Err(Error::type_err("round() digits must be an integer"));
            }
            (ScalarFn::Round, Real)
        }
        "coalesce" | "ifnull" => {
            if name == "ifnull" {
                want(2, 2)?;
            } else {
                want(2, usize::MAX)?;
            }
            let mut t = Null;
            for a in &args {
                t = unify_types(t, a.1, "coalesce")?;
            }
            let es = args.into_iter().map(|(e, et)| cast_to(e, et, t)).collect();
            return Ok((Expr::Func { func: ScalarFn::Coalesce, args: es }, t));
        }
        "nullif" => {
            want(2, 2)?;
            binary_type(BinOp::Eq, args[0].1, args[1].1)?;
            (ScalarFn::NullIf, args[0].1)
        }
        "min" | "max" => {
            want(2, usize::MAX)?;
            let mut t = Null;
            for a in &args {
                t = unify_types(t, a.1, name)?;
            }
            let es = args.into_iter().map(|(e, et)| cast_to(e, et, t)).collect();
            return Ok((Expr::Func { func: if name == "min" { ScalarFn::Least } else { ScalarFn::Greatest }, args: es }, t));
        }
        "instr" => {
            want(2, 2)?;
            (ScalarFn::Instr, Int)
        }
        _ => return Err(Error::semantic(format!("unknown function {name}()"))),
    };
    Ok((Expr::Func { func: f, args: args.into_iter().map(|a| a.0).collect() }, ty))
}

/// Result type of a bound expression over `schema`.
pub fn infer_type(e: &Expr, schema: &Schema) -> DataType {
    match e {
        Expr::Literal(v) => v.data_type(),
        Expr::Column(i) => schema.get(*i).map(|f| f.ty).unwrap_or(DataType::Null),
        Expr::OuterRef(_) => DataType::Null,
        Expr::Not(_) | Expr::IsNull { .. } | Expr::InList { .. } | Expr::Like { .. } => DataType::Bool,
        Expr::Neg(x) => infer_type(x, schema),
        Expr::Binary { op, left, right } => binary_type(*op, infer_type(left, schema), infer_type(right, schema)).unwrap_or(DataType::Null),
        Expr::Case { whens, else_expr } => {
            let mut t = DataType::Null;
            for (_, th) in whens {
                t = DataType::unify(t, infer_type(th, schema)).unwrap_or(t);
            }
            if let Some(e) = else_expr {
                t = DataType::unify(t, infer_type(e, schema)).unwrap_or(t);
            }
            t
        }
        Expr::Cast { to, .. } => *to,
        Expr::Func { func, args } => match func {
            ScalarFn::Abs | ScalarFn::NullIf => args.first().map(|a| infer_type(a, schema)).unwrap_or(DataType::Null),
            ScalarFn::Length | ScalarFn::Instr => DataType::Int,
            ScalarFn::Round => DataType::Real,
            ScalarFn::Coalesce | ScalarFn::Least | ScalarFn::Greatest => args.iter().fold(DataType::Null, |t, a| DataType::unify(t, infer_type(a, schema)).unwrap_or(t)),
            _ => DataType::Text,
        },
        Expr::Subquery(s) => match s.kind {
            SubKind::Scalar => match &s.plan {
                SubPlan::Logical(p) => p.schema().first().map(|f| f.ty).unwrap_or(DataType::Null),
                SubPlan::Physical(p) => p.schema.first().map(|f| f.ty).unwrap_or(DataType::Null),
            },
            _ => DataType::Bool,
        },
    }
}

