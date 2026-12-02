//! Cost based physical planning: access path selection, join ordering
//! (dynamic programming over relation subsets) and physical operator choice.

use super::cost::*;
use super::expr::*;
use super::logical::*;
use super::optimizer::{OptimizerConfig, RuleLog, optimize};
use super::physical::*;
use crate::error::{Error, Result};
use crate::sql::ast::{BinOp, SetOpKind};
use crate::storage::catalog::{IndexDef, TableDef};
use crate::value::*;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinAlgo {
    Auto,
    Hash,
    NestedLoop,
    Merge,
}

#[derive(Clone, Debug)]
pub struct PlannerConfig {
    pub optimizer: OptimizerConfig,
    pub join_algo: JoinAlgo,
    pub use_indexes: bool,
    pub join_reorder: bool,
    /// Per query memory budget in bytes, also used by the cost model to anticipate spilling.
    pub memory_limit: usize,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        PlannerConfig { optimizer: OptimizerConfig::default(), join_algo: JoinAlgo::Auto, use_indexes: true, join_reorder: true, memory_limit: 256 << 20 }
    }
}

pub struct Planned {
    pub p: PhysicalPlan,
    pub cols: Vec<ColEst>,
}

/// Optimize and plan a logical query. Output column names are preserved.
pub fn plan_query(lp: LogicalPlan, cfg: &PlannerConfig) -> Result<(PhysicalPlan, RuleLog)> {
    let names = lp.schema().clone();
    let mut log = RuleLog::default();
    let opt = optimize(lp, &cfg.optimizer, &mut log)?;
    let mut planned = Planner { cfg }.node(&opt)?;
    for (f, n) in planned.p.schema.iter_mut().zip(&names) {
        f.name = n.name.clone();
        f.qualifier = n.qualifier.clone();
    }
    Ok((planned.p, log))
}

pub struct Planner<'a> {
    pub cfg: &'a PlannerConfig,
}

fn mk(op: PhysOp, schema: Schema, rows: f64, cost: f64) -> PhysicalPlan {
    PhysicalPlan { op, schema, rows, cost }
}

fn width_of(s: &Schema) -> f64 {
    row_width(s.len())
}

fn scale_cols(cols: &[ColEst], rows: f64) -> Vec<ColEst> {
    cols.iter().map(|c| ColEst { ndv: c.ndv.min(rows.max(1.0)), null_frac: c.null_frac, base: c.base.clone() }).collect()
}

fn lit_for(col_ty: DataType, v: &Value) -> Option<Value> {
    match (col_ty, v) {
        (DataType::Int, Value::Int(_)) | (DataType::Text, Value::Text(_)) | (DataType::Bool, Value::Bool(_)) | (DataType::Real, Value::Real(_)) => Some(v.clone()),
        (DataType::Real, Value::Int(i)) => Some(Value::Real(*i as f64)),
        _ => None,
    }
}

struct Access {
    op: PhysOp,
    cost: f64,
    matched: f64,
}

/// An optional rowid bound: (value, inclusive).
type Bound = Option<(i64, bool)>;

impl Planner<'_> {
    fn budget_rows(&self, schema: &Schema) -> f64 {
        self.cfg.memory_limit as f64 * 0.8 / width_of(schema)
    }

    /// Plan subqueries nested inside expressions.
    pub fn px(&self, e: Expr) -> Result<Expr> {
        if !e.has_subquery() {
            return Ok(e);
        }
        let err: std::cell::RefCell<Option<Error>> = Default::default();
        let out = e.transform(&mut |x| match x {
            Expr::Subquery(s) => match &s.plan {
                SubPlan::Logical(lp) => {
                    let mut log = RuleLog::default();
                    let planned = optimize((**lp).clone(), &self.cfg.optimizer, &mut log).and_then(|o| self.node(&o));
                    match planned {
                        Ok(pl) => Expr::Subquery(Arc::new(SubqueryExpr { kind: s.kind, negated: s.negated, test: s.test.clone(), plan: SubPlan::Physical(Box::new(pl.p)), cell: OnceLock::new() })),
                        Err(e) => {
                            err.borrow_mut().get_or_insert(e);
                            Expr::Subquery(s)
                        }
                    }
                }
                _ => Expr::Subquery(s),
            },
            x => x,
        });
        match err.into_inner() {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    fn pxs(&self, es: Vec<Expr>) -> Result<Vec<Expr>> {
        es.into_iter().map(|e| self.px(e)).collect()
    }

    pub fn node(&self, lp: &LogicalPlan) -> Result<Planned> {
        match lp {
            LogicalPlan::Scan { table, alias, projection, filters, rowid, schema } => self.scan(table, alias, projection, filters, *rowid, schema),
            LogicalPlan::Values { rows, schema } => {
                let n = rows.len() as f64;
                let rows = rows.iter().map(|r| self.pxs(r.clone())).collect::<Result<Vec<_>>>()?;
                Ok(Planned { p: mk(PhysOp::Values { rows }, schema.clone(), n, n * CPU_ROW), cols: schema.iter().map(|_| ColEst::unknown(n)).collect() })
            }
            LogicalPlan::Empty { schema } => Ok(Planned { p: mk(PhysOp::Empty, schema.clone(), 0.0, 0.0), cols: schema.iter().map(|_| ColEst::unknown(0.0)).collect() }),
            LogicalPlan::Filter { input, predicate } => {
                let inp = self.node(input)?;
                let sel = selectivity(predicate, &inp.cols);
                let rows = if sel > 0.0 { (inp.p.rows * sel).max(1.0) } else { 0.0 };
                let cost = inp.p.cost + inp.p.rows * CPU_EXPR * split_conjuncts(predicate.clone()).len() as f64;
                let cols = scale_cols(&inp.cols, rows);
                let schema = inp.p.schema.clone();
                Ok(Planned { p: mk(PhysOp::Filter { predicate: self.px(predicate.clone())?, input: Box::new(inp.p) }, schema, rows, cost), cols })
            }
            LogicalPlan::Project { input, exprs, schema } => {
                let inp = self.node(input)?;
                let cols = exprs
                    .iter()
                    .map(|e| match e {
                        Expr::Column(i) => inp.cols[*i].clone(),
                        Expr::Literal(_) => ColEst { ndv: 1.0, null_frac: 0.0, base: None },
                        _ => ColEst { ndv: inp.p.rows.max(1.0), null_frac: 0.0, base: None },
                    })
                    .collect();
                let cost = inp.p.cost + inp.p.rows * CPU_EXPR * exprs.iter().filter(|e| !matches!(e, Expr::Column(_))).count() as f64;
                let rows = inp.p.rows;
                Ok(Planned { p: mk(PhysOp::Project { exprs: self.pxs(exprs.clone())?, input: Box::new(inp.p) }, schema.clone(), rows, cost), cols })
            }
            LogicalPlan::Join { kind: JoinType::Inner, .. } if self.cfg.join_reorder => self.inner_cluster(lp),
            LogicalPlan::Join { left, right, kind, on, schema } => {
                let l = self.node(left)?;
                let r = self.node(right)?;
                self.join_pair(l, r, *kind, on.clone(), schema.clone())
            }
            LogicalPlan::Aggregate { input, group_by, aggs, schema } => {
                let inp = self.node(input)?;
                let groups = if group_by.is_empty() {
                    1.0
                } else {
                    let prod: f64 = group_by
                        .iter()
                        .map(|g| match g {
                            Expr::Column(i) => inp.cols[*i].ndv,
                            _ => inp.p.rows.sqrt().max(1.0),
                        })
                        .product();
                    prod.min(inp.p.rows).max(1.0)
                };
                let rows = if inp.p.rows == 0.0 && !group_by.is_empty() { 0.0 } else { groups };
                let cost = inp.p.cost + inp.p.rows * CPU_HASH + if groups * width_of(schema) > self.cfg.memory_limit as f64 { inp.p.rows * SPILL_PER_ROW } else { 0.0 };
                let cols = schema.iter().map(|_| ColEst { ndv: rows.max(1.0), null_frac: 0.0, base: None }).collect();
                let aggs = aggs
                    .iter()
                    .map(|a| {
                        let mut a = a.clone();
                        a.arg = a.arg.map(|x| self.px(x)).transpose()?;
                        Ok(a)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Planned { p: mk(PhysOp::HashAggregate { input: Box::new(inp.p), group_by: self.pxs(group_by.clone())?, aggs }, schema.clone(), rows, cost), cols })
            }
            LogicalPlan::Window { input, calls, schema } => self.window(input, calls, schema),
            LogicalPlan::Sort { input, keys } => {
                let inp = self.node(input)?;
                let cost = inp.p.cost + sort_cost(inp.p.rows, self.budget_rows(&inp.p.schema));
                let (rows, schema) = (inp.p.rows, inp.p.schema.clone());
                let keys = self.sort_keys(keys)?;
                Ok(Planned { cols: inp.cols, p: mk(PhysOp::Sort { input: Box::new(inp.p), keys }, schema, rows, cost) })
            }
            LogicalPlan::Limit { input, limit, offset } => {
                if let (LogicalPlan::Sort { input: sin, keys }, Some(l)) = (&**input, limit) {
                    let inp = self.node(sin)?;
                    let k = (*l + *offset) as f64;
                    if k * width_of(&inp.p.schema) < self.cfg.memory_limit as f64 / 2.0 {
                        let rows = (inp.p.rows - *offset as f64).clamp(0.0, *l as f64);
                        let cost = inp.p.cost + inp.p.rows * k.max(2.0).log2() * CPU_CMP;
                        let schema = inp.p.schema.clone();
                        let keys = self.sort_keys(keys)?;
                        return Ok(Planned { cols: scale_cols(&inp.cols, rows), p: mk(PhysOp::TopN { input: Box::new(inp.p), keys, limit: *l, offset: *offset }, schema, rows, cost) });
                    }
                }
                let inp = self.node(input)?;
                let rows = (inp.p.rows - *offset as f64).max(0.0).min(limit.map(|l| l as f64).unwrap_or(f64::MAX));
                let schema = inp.p.schema.clone();
                let cost = inp.p.cost;
                Ok(Planned { cols: scale_cols(&inp.cols, rows), p: mk(PhysOp::Limit { input: Box::new(inp.p), limit: *limit, offset: *offset }, schema, rows, cost) })
            }
            LogicalPlan::Distinct { input } => {
                let inp = self.node(input)?;
                let prod: f64 = inp.cols.iter().map(|c| c.ndv).product();
                let rows = prod.min(inp.p.rows).max(if inp.p.rows > 0.0 { 1.0 } else { 0.0 });
                let cost = inp.p.cost + inp.p.rows * CPU_HASH;
                let schema = inp.p.schema.clone();
                Ok(Planned { cols: scale_cols(&inp.cols, rows), p: mk(PhysOp::Distinct { input: Box::new(inp.p) }, schema, rows, cost) })
            }
            LogicalPlan::SetOp { op, all, left, right, schema } => {
                let l = self.node(left)?;
                let r = self.node(right)?;
                let rows = match (op, all) {
                    (SetOpKind::Union, true) => l.p.rows + r.p.rows,
                    (SetOpKind::Union, false) => (l.p.rows + r.p.rows) * 0.9,
                    (SetOpKind::Intersect, _) => l.p.rows.min(r.p.rows) * 0.5,
                    (SetOpKind::Except, _) => l.p.rows * 0.5,
                };
                let cost = l.p.cost + r.p.cost + (l.p.rows + r.p.rows) * CPU_HASH;
                let cols = schema.iter().map(|_| ColEst { ndv: rows.max(1.0), null_frac: 0.0, base: None }).collect();
                Ok(Planned { p: mk(PhysOp::SetOp { op: *op, all: *all, left: Box::new(l.p), right: Box::new(r.p) }, schema.clone(), rows, cost), cols })
            }
        }
    }

    fn sort_keys(&self, keys: &[SortKey]) -> Result<Vec<SortKey>> {
        keys.iter()
            .map(|k| {
                let mut k = k.clone();
                k.expr = self.px(k.expr)?;
                Ok(k)
            })
            .collect()
    }

    fn window(&self, input: &LogicalPlan, calls: &[WindowCall], schema: &Schema) -> Result<Planned> {
        let mut cur = self.node(input)?;
        let n_in = input.schema().len();
        let mut i = 0;
        while i < calls.len() {
            let mut j = i + 1;
            while j < calls.len() && calls[j].partition_by == calls[i].partition_by && calls[j].order_by == calls[i].order_by {
                j += 1;
            }
            let mut keys: Vec<SortKey> = calls[i].partition_by.iter().map(|e| SortKey { expr: e.clone(), desc: false, nulls_first: true }).collect();
            keys.extend(calls[i].order_by.iter().cloned());
            let mut p = cur.p;
            if !keys.is_empty() {
                let cost = p.cost + sort_cost(p.rows, self.budget_rows(&p.schema));
                let (rows, sch) = (p.rows, p.schema.clone());
                p = mk(PhysOp::Sort { input: Box::new(p), keys: self.sort_keys(&keys)? }, sch, rows, cost);
            }
            let mut sch = p.schema.clone();
            for (k, c) in calls[i..j].iter().enumerate() {
                sch.push(schema[n_in + i + k].clone());
                let _ = c;
            }
            let (rows, cost) = (p.rows, p.cost + p.rows * CPU_ROW * (j - i) as f64);
            let wc = calls[i..j]
                .iter()
                .map(|c| {
                    let mut c = c.clone();
                    c.args = self.pxs(c.args)?;
                    Ok(c)
                })
                .collect::<Result<Vec<_>>>()?;
            let mut cols = cur.cols;
            cols.extend(calls[i..j].iter().map(|_| ColEst { ndv: rows.max(1.0), null_frac: 0.0, base: None }));
            cur = Planned { p: mk(PhysOp::Window { input: Box::new(p), calls: wc }, sch, rows, cost), cols };
            i = j;
        }
        Ok(cur)
    }

    // ------------------------------------------------------------- scans

    fn scan(&self, table: &Arc<TableDef>, alias: &str, projection: &[usize], filters: &[Expr], rowid: bool, schema: &Schema) -> Result<Planned> {
        let all = table_cols(table);
        let rows_total = table.row_count as f64;
        let sel: f64 = filters.iter().map(|f| selectivity(f, &all)).product();
        let out_rows = if sel > 0.0 { (rows_total * sel).max(if rows_total > 0.0 { 1.0 } else { 0.0 }) } else { 0.0 };
        let filters_px = self.pxs(filters.to_vec())?;
        let seq_cost = table_pages(table) * SEQ_PAGE + rows_total * (CPU_ROW + CPU_EXPR * filters.len() as f64);
        let mut best = Access { op: PhysOp::SeqScan { table: table.clone(), alias: alias.to_string(), projection: projection.to_vec(), filters: filters_px.clone(), rowid }, cost: seq_cost, matched: rows_total };
        if self.cfg.use_indexes && !filters.is_empty() && rows_total > 0.0 {
            if let Some(a) = self.rowid_access(table, alias, projection, &filters_px, rowid, &all, rows_total)
                && a.cost < best.cost {
                    best = a;
                }
            for (ix, def) in table.indexes.iter().enumerate() {
                if let Some(a) = self.index_access(table, alias, ix, def, projection, &filters_px, rowid, &all, rows_total)
                    && a.cost < best.cost {
                        best = a;
                    }
            }
        }
        let _ = best.matched;
        let mut cols: Vec<ColEst> = projection.iter().map(|&c| all[c].clone()).collect();
        if rowid {
            cols.push(ColEst { ndv: out_rows.max(1.0), null_frac: 0.0, base: None });
        }
        let cols = scale_cols(&cols, out_rows);
        Ok(Planned { p: mk(best.op, schema.clone(), out_rows, best.cost), cols })
    }

    #[allow(clippy::too_many_arguments)]
    fn rowid_access(&self, table: &Arc<TableDef>, alias: &str, projection: &[usize], filters: &[Expr], rowid: bool, all: &[ColEst], rows_total: f64) -> Option<Access> {
        let a = table.rowid_alias?;
        let (mut lo, mut hi): (Bound, Bound) = (None, None);
        let mut used = Vec::new();
        for f in filters {
            if let Expr::Binary { op, left, right } = f
                && let (Expr::Column(c), Expr::Literal(Value::Int(v))) = (&**left, &**right) {
                    if *c != a {
                        continue;
                    }
                    let tighter_lo = |cur: &Option<(i64, bool)>, n: (i64, bool)| match cur {
                        None => true,
                        Some((cv, ci)) => n.0 > *cv || (n.0 == *cv && *ci && !n.1),
                    };
                    let tighter_hi = |cur: &Option<(i64, bool)>, n: (i64, bool)| match cur {
                        None => true,
                        Some((cv, ci)) => n.0 < *cv || (n.0 == *cv && *ci && !n.1),
                    };
                    match op {
                        BinOp::Eq => {
                            if tighter_lo(&lo, (*v, true)) {
                                lo = Some((*v, true));
                            }
                            if tighter_hi(&hi, (*v, true)) {
                                hi = Some((*v, true));
                            }
                        }
                        BinOp::Gt | BinOp::Ge if tighter_lo(&lo, (*v, *op == BinOp::Ge)) => lo = Some((*v, *op == BinOp::Ge)),
                        BinOp::Lt | BinOp::Le if tighter_hi(&hi, (*v, *op == BinOp::Le)) => hi = Some((*v, *op == BinOp::Le)),
                        _ => continue,
                    }
                    used.push(f.clone());
                }
        }
        if used.is_empty() {
            return None;
        }
        let sel: f64 = used.iter().map(|f| selectivity(f, all)).product();
        let matched = rows_total * sel;
        let cost = RANDOM_PAGE + table_pages(table) * sel * SEQ_PAGE + matched * (CPU_ROW + CPU_EXPR * filters.len() as f64);
        Some(Access { op: PhysOp::RowidScan { table: table.clone(), alias: alias.to_string(), projection: projection.to_vec(), filters: filters.to_vec(), rowid, lo, hi }, cost, matched })
    }

    #[allow(clippy::too_many_arguments)]
    fn index_access(&self, table: &Arc<TableDef>, alias: &str, ix: usize, def: &IndexDef, projection: &[usize], filters: &[Expr], rowid: bool, all: &[ColEst], rows_total: f64) -> Option<Access> {
        let col_cmp = |c: usize| -> Vec<(BinOp, Value, &Expr)> {
            filters
                .iter()
                .filter_map(|f| match f {
                    Expr::Binary { op, left, right } if op.is_comparison() && *op != BinOp::Ne => match (&**left, &**right) {
                        (Expr::Column(i), Expr::Literal(v)) if *i == c && !v.is_null() => lit_for(table.columns[c].ty, v).map(|v| (*op, v, f)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        let mut bounds = IndexBounds::default();
        let mut used: Vec<&Expr> = Vec::new();
        for &c in &def.columns {
            match col_cmp(c).into_iter().find(|(op, _, _)| *op == BinOp::Eq) {
                Some((_, v, f)) => {
                    bounds.eq.push(v);
                    used.push(f);
                }
                None => break,
            }
        }
        if bounds.eq.len() < def.columns.len() {
            let c = def.columns[bounds.eq.len()];
            for (op, v, f) in col_cmp(c) {
                match op {
                    BinOp::Gt | BinOp::Ge if bounds.lo.is_none() => {
                        bounds.lo = Some((v, op == BinOp::Ge));
                        used.push(f);
                    }
                    BinOp::Lt | BinOp::Le if bounds.hi.is_none() => {
                        bounds.hi = Some((v, op == BinOp::Le));
                        used.push(f);
                    }
                    _ => {}
                }
            }
        }
        if used.is_empty() {
            return None;
        }
        let mut sel: f64 = used.iter().map(|f| selectivity(f, all)).product();
        if def.unique && bounds.eq.len() == def.columns.len() {
            sel = sel.min(1.0 / rows_total.max(1.0));
        }
        let matched = (rows_total * sel).max(if sel > 0.0 { 1.0 } else { 0.0 });
        let height = (rows_total.max(2.0).ln() / 100f64.ln()).ceil().max(1.0);
        let leaf_pages = (matched * 24.0 / PAGE_BYTES).ceil();
        let fetched = matched.min(table_pages(table));
        let cost = RANDOM_PAGE * height + leaf_pages * SEQ_PAGE + fetched * RANDOM_PAGE + matched * (CPU_ROW + CPU_EXPR * filters.len() as f64);
        Some(Access { op: PhysOp::IndexScan { table: table.clone(), alias: alias.to_string(), index: ix, bounds, projection: projection.to_vec(), filters: filters.to_vec(), rowid }, cost, matched })
    }

    // -------------------------------------------------------------- joins

    /// Split `on` into equi-join key pairs and a residual predicate. Columns below `ln` belong to the left input.
    fn split_keys(&self, on: Option<Expr>, ln: usize) -> (Vec<(Expr, Expr)>, Option<Expr>) {
        let (mut keys, mut rest) = (Vec::new(), Vec::new());
        for c in on.map(split_conjuncts).unwrap_or_default() {
            if let Expr::Binary { op: BinOp::Eq, left, right } = &c {
                let (lc, rc) = (left.columns(), right.columns());
                let side = |s: &std::collections::BTreeSet<usize>| if s.is_empty() { 0 } else if s.iter().all(|&i| i < ln) { 1 } else if s.iter().all(|&i| i >= ln) { 2 } else { 3 };
                if !left.has_subquery() && !right.has_subquery() {
                    match (side(&lc), side(&rc)) {
                        (1, 2) => {
                            keys.push(((**left).clone(), (**right).clone().remap(&|i| i - ln)));
                            continue;
                        }
                        (2, 1) => {
                            keys.push(((**right).clone(), (**left).clone().remap(&|i| i - ln)));
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            rest.push(c);
        }
        (keys, and_all(rest))
    }

    fn key_ndv(&self, e: &Expr, cols: &[ColEst], rows: f64) -> f64 {
        match e {
            Expr::Column(i) => cols[*i].ndv,
            _ => rows.sqrt().max(1.0),
        }
    }

    /// Choose the physical algorithm and estimate the result for a join of two planned inputs.
    #[allow(clippy::type_complexity)]
    fn choose_algo(&self, l: &Planned, r: &Planned, _kind: JoinType, keys: &[(Expr, Expr)], residual: &Option<Expr>, out_rows: f64) -> (Algo, f64) {
        let (lr, rr) = (l.p.rows, r.p.rows);
        let nk = keys.len().max(1) as f64;
        let rw = width_of(&r.p.schema);
        let lw = width_of(&l.p.schema);
        let base = l.p.cost + r.p.cost;
        let mem = self.cfg.memory_limit as f64;
        let hash = |build_left: bool| {
            let (b, p, bw) = if build_left { (lr, rr, lw) } else { (rr, lr, rw) };
            let spill = if b * bw > mem * 0.8 { (b + p) * SPILL_PER_ROW } else { 0.0 };
            base + b * CPU_HASH + p * CPU_EXPR * (1.0 + nk) + out_rows * CPU_ROW + spill
        };
        let nl_penalty = if rr * rw > mem * 0.8 { 1e15 } else { 0.0 };
        let nl = base + rr * CPU_ROW + lr * rr * CPU_EXPR * (keys.len() as f64 + residual.is_some() as usize as f64).max(1.0) + out_rows * CPU_ROW + nl_penalty;
        let merge = base + sort_cost(lr, mem * 0.8 / lw) + sort_cost(rr, mem * 0.8 / rw) + (lr + rr) * CPU_CMP + out_rows * CPU_ROW;
        let mut cands: Vec<(Algo, f64)> = vec![(Algo::NestedLoop, nl)];
        if !keys.is_empty() {
            cands.push((Algo::Hash { build_left: false }, hash(false)));
            cands.push((Algo::Hash { build_left: true }, hash(true)));
            cands.push((Algo::Merge, merge));
        }
        match self.cfg.join_algo {
            JoinAlgo::Auto => {}
            JoinAlgo::NestedLoop => cands.retain(|c| c.0 == Algo::NestedLoop),
            JoinAlgo::Hash => {
                if !keys.is_empty() {
                    cands.retain(|c| matches!(c.0, Algo::Hash { .. }))
                }
            }
            JoinAlgo::Merge => {
                if !keys.is_empty() {
                    cands.retain(|c| c.0 == Algo::Merge)
                }
            }
        }
        cands.into_iter().min_by(|a, b| a.1.total_cmp(&b.1)).unwrap()
    }

    fn est_join_rows(&self, l: &Planned, r: &Planned, kind: JoinType, keys: &[(Expr, Expr)], residual: &Option<Expr>, combined: &[ColEst]) -> f64 {
        let (lr, rr) = (l.p.rows, r.p.rows);
        let ndvs: Vec<(f64, f64)> = keys.iter().map(|(a, b)| (self.key_ndv(a, &l.cols, lr), self.key_ndv(b, &r.cols, rr))).collect();
        let rsel = residual.as_ref().map(|x| selectivity(x, combined)).unwrap_or(1.0);
        let inner = if keys.is_empty() { lr * rr * rsel } else { join_rows(lr, rr, &ndvs) * rsel };
        match kind {
            JoinType::Inner => inner,
            JoinType::Left => inner.max(lr),
            JoinType::Right => inner.max(rr),
            JoinType::Full => inner.max(lr).max(rr).max(lr + rr - inner.min(lr + rr)),
            JoinType::Semi | JoinType::Anti => {
                let frac = if keys.is_empty() { rsel.min(1.0) } else { ndvs.iter().map(|(a, b)| (b / a.max(1.0)).min(1.0)).product::<f64>() * rsel };
                let semi = lr * frac.clamp(0.0, 1.0);
                if kind == JoinType::Semi { semi.max(if lr > 0.0 && rr > 0.0 { 1.0 } else { 0.0 }) } else { (lr - semi).max(if lr > 0.0 { 1.0 } else { 0.0 }) }
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // every argument is a distinct property of the join being built
    fn make_join(&self, l: Planned, r: Planned, kind: JoinType, algo: Algo, keys: Vec<(Expr, Expr)>, residual: Option<Expr>, on: Option<Expr>, schema: Schema, rows: f64, cost: f64) -> Result<PhysicalPlan> {
        let (l, r) = (Box::new(l.p), Box::new(r.p));
        let op = match algo {
            Algo::NestedLoop => PhysOp::NestedLoopJoin { left: l, right: r, kind, on: on.map(|e| self.px(e)).transpose()? },
            Algo::Hash { build_left } => PhysOp::HashJoin { left: l, right: r, kind, keys, residual: residual.map(|e| self.px(e)).transpose()?, build_left },
            Algo::Merge => PhysOp::MergeJoin { left: l, right: r, kind, keys, residual: residual.map(|e| self.px(e)).transpose()? },
        };
        Ok(mk(op, schema, rows, cost))
    }

    fn join_pair(&self, l: Planned, r: Planned, kind: JoinType, on: Option<Expr>, schema: Schema) -> Result<Planned> {
        let ln = l.p.schema.len();
        let (keys, residual) = self.split_keys(on.clone(), ln);
        let combined: Vec<ColEst> = l.cols.iter().chain(&r.cols).cloned().collect();
        let rows = self.est_join_rows(&l, &r, kind, &keys, &residual, &combined);
        let (algo, cost) = self.choose_algo(&l, &r, kind, &keys, &residual, rows);
        let cols = if kind.left_only() { scale_cols(&l.cols, rows) } else { scale_cols(&combined, rows) };
        Ok(Planned { cols, p: self.make_join(l, r, kind, algo, keys, residual, on, schema, rows, cost)? })
    }

    /// Reorder a cluster of inner joins with dynamic programming over relation subsets.
    fn inner_cluster(&self, lp: &LogicalPlan) -> Result<Planned> {
        fn flatten<'a>(lp: &'a LogicalPlan, rels: &mut Vec<&'a LogicalPlan>, conds: &mut Vec<Expr>, off: usize) -> usize {
            match lp {
                LogicalPlan::Join { left, right, kind: JoinType::Inner, on, .. } => {
                    let lw = flatten(left, rels, conds, off);
                    let rw = flatten(right, rels, conds, off + lw);
                    if let Some(o) = on {
                        conds.extend(split_conjuncts(o.clone().remap(&|i| i + off)));
                    }
                    lw + rw
                }
                other => {
                    rels.push(other);
                    other.schema().len()
                }
            }
        }
        let (mut rels, mut conds) = (Vec::new(), Vec::new());
        flatten(lp, &mut rels, &mut conds, 0);
        let n = rels.len();
        if n > 12 {
            return Err(Error::unsupported("joins of more than 12 relations"));
        }
        let widths: Vec<usize> = rels.iter().map(|r| r.schema().len()).collect();
        let mut offs = vec![0usize; n + 1];
        for i in 0..n {
            offs[i + 1] = offs[i] + widths[i];
        }
        let total = offs[n];
        let rel_of = |g: usize| (0..n).find(|&i| g >= offs[i] && g < offs[i + 1]).unwrap();
        let mut planned: Vec<Option<Planned>> = Vec::new();
        let mut single: Vec<Vec<Expr>> = vec![vec![]; n];
        let mut multi: Vec<(u32, Expr)> = Vec::new();
        let mut constant: Vec<Expr> = Vec::new();
        for c in conds {
            let mask = c.columns().iter().fold(0u32, |m, &g| m | 1 << rel_of(g));
            match mask.count_ones() {
                0 => constant.push(c),
                1 => single[mask.trailing_zeros() as usize].push(c),
                _ => multi.push((mask, c)),
            }
        }
        for (i, r) in rels.iter().enumerate() {
            let mut p = self.node(r)?;
            if !single[i].is_empty() {
                let pred = and_all(single[i].iter().cloned().map(|e| e.remap(&|g| g - offs[i])).collect()).unwrap();
                let sel = selectivity(&pred, &p.cols);
                let rows = (p.p.rows * sel).max(if sel > 0.0 { 1.0 } else { 0.0 });
                let (sch, cost) = (p.p.schema.clone(), p.p.cost + p.p.rows * CPU_EXPR);
                p = Planned { cols: scale_cols(&p.cols, rows), p: mk(PhysOp::Filter { input: Box::new(p.p), predicate: self.px(pred)? }, sch, rows, cost) };
            }
            planned.push(Some(p));
        }

        struct Cand {
            rows: f64,
            cost: f64,
            cols: Vec<ColEst>,
            order: Vec<usize>,
            recipe: Recipe,
        }
        enum Recipe {
            Leaf(usize),
            Join { l: u32, r: u32, algo: Algo, keys: Vec<(Expr, Expr)>, residual: Option<Expr>, on: Option<Expr> },
        }
        let mut best: HashMap<u32, Cand> = HashMap::new();
        for (i, p) in planned.iter().enumerate().take(n) {
            let p = p.as_ref().unwrap();
            best.insert(1 << i, Cand { rows: p.p.rows, cost: p.p.cost, cols: p.cols.clone(), order: vec![i], recipe: Recipe::Leaf(i) });
        }
        let full: u32 = (1 << n) - 1;
        // Position map of a relation order: original column -> position in the concatenation.
        let positions = |order: &[usize]| -> Vec<usize> {
            let mut pos = vec![0usize; total];
            let mut at = 0;
            for &r in order {
                for k in 0..widths[r] {
                    pos[offs[r] + k] = at + k;
                }
                at += widths[r];
            }
            pos
        };
        let use_dp = n <= 10;
        let masks: Vec<u32> = {
            let mut m: Vec<u32> = (1..=full).filter(|m| m.count_ones() >= 2).collect();
            m.sort_by_key(|m| m.count_ones());
            m
        };
        if use_dp {
            for &mask in &masks {
                for pass in 0..2 {
                    let mut found = false;
                    let mut a = (mask - 1) & mask;
                    while a > 0 {
                        let b = mask ^ a;
                        let (Some(ca), Some(cb)) = (best.get(&a), best.get(&b)) else {
                            a = (a - 1) & mask;
                            continue;
                        };
                        let here: Vec<&(u32, Expr)> = multi.iter().filter(|(m, _)| m & mask == *m && m & a != 0 && m & b != 0).collect();
                        if pass == 0 && here.is_empty() {
                            a = (a - 1) & mask;
                            continue;
                        }
                        found = true;
                        let order: Vec<usize> = ca.order.iter().chain(&cb.order).copied().collect();
                        let pos = positions(&order);
                        let on_exprs: Vec<Expr> = here.iter().map(|(_, e)| e.clone().remap(&|g| pos[g])).collect();
                        let on = and_all(on_exprs);
                        let ln: usize = ca.order.iter().map(|&r| widths[r]).sum();
                        let (keys, residual) = self.split_keys(on.clone(), ln);
                        let combined: Vec<ColEst> = ca.cols.iter().chain(&cb.cols).cloned().collect();
                        let lp_ = Planned { p: mk(PhysOp::Empty, vec![Field::new(None, "", DataType::Null); ln], ca.rows, ca.cost), cols: ca.cols.clone() };
                        let rp_ = Planned { p: mk(PhysOp::Empty, vec![Field::new(None, "", DataType::Null); combined.len() - ln], cb.rows, cb.cost), cols: cb.cols.clone() };
                        let rows = self.est_join_rows(&lp_, &rp_, JoinType::Inner, &keys, &residual, &combined);
                        let (algo, cost) = self.choose_algo(&lp_, &rp_, JoinType::Inner, &keys, &residual, rows);
                        let better = best.get(&mask).is_none_or(|c| cost < c.cost);
                        if better {
                            let cols = scale_cols(&combined, rows);
                            best.insert(mask, Cand { rows, cost, cols, order, recipe: Recipe::Join { l: a, r: b, algo, keys, residual, on } });
                        }
                        a = (a - 1) & mask;
                    }
                    if found {
                        break;
                    }
                }
            }
        } else {
            // Greedy: repeatedly join the cheapest connected pair of current components.
            let mut comps: Vec<u32> = (0..n).map(|i| 1u32 << i).collect();
            while comps.len() > 1 {
                let mut pick: Option<(usize, usize, Cand, u32)> = None;
                for i in 0..comps.len() {
                    for j in 0..comps.len() {
                        if i == j {
                            continue;
                        }
                        let (a, b) = (comps[i], comps[j]);
                        let mask = a | b;
                        let here: Vec<&(u32, Expr)> = multi.iter().filter(|(m, _)| m & mask == *m && m & a != 0 && m & b != 0).collect();
                        if here.is_empty() && comps.len() > 2 && multi.iter().any(|(m, _)| m & a != 0 && m & !a != 0) {
                            continue;
                        }
                        let (ca, cb) = (&best[&a], &best[&b]);
                        let order: Vec<usize> = ca.order.iter().chain(&cb.order).copied().collect();
                        let pos = positions(&order);
                        let on = and_all(here.iter().map(|(_, e)| e.clone().remap(&|g| pos[g])).collect());
                        let ln: usize = ca.order.iter().map(|&r| widths[r]).sum();
                        let (keys, residual) = self.split_keys(on.clone(), ln);
                        let combined: Vec<ColEst> = ca.cols.iter().chain(&cb.cols).cloned().collect();
                        let lp_ = Planned { p: mk(PhysOp::Empty, vec![Field::new(None, "", DataType::Null); ln], ca.rows, ca.cost), cols: ca.cols.clone() };
                        let rp_ = Planned { p: mk(PhysOp::Empty, vec![Field::new(None, "", DataType::Null); combined.len() - ln], cb.rows, cb.cost), cols: cb.cols.clone() };
                        let rows = self.est_join_rows(&lp_, &rp_, JoinType::Inner, &keys, &residual, &combined);
                        let (algo, cost) = self.choose_algo(&lp_, &rp_, JoinType::Inner, &keys, &residual, rows);
                        if pick.as_ref().is_none_or(|p| cost < p.2.cost) {
                            let cols = scale_cols(&combined, rows);
                            pick = Some((i, j, Cand { rows, cost, cols, order, recipe: Recipe::Join { l: a, r: b, algo, keys, residual, on } }, mask));
                        }
                    }
                }
                let (i, j, cand, mask) = pick.ok_or_else(|| Error::Runtime("join planning failed".into()))?;
                best.insert(mask, cand);
                let (hi, lo) = (i.max(j), i.min(j));
                comps.remove(hi);
                comps.remove(lo);
                comps.push(mask);
            }
        }
        let root = best.get(&full).ok_or_else(|| Error::Runtime("join planning produced no plan".into()))?;
        let order = root.order.clone();
        // Materialise the physical tree from the recipes.
        fn build(me: &Planner, mask: u32, best: &mut HashMap<u32, Cand>, planned: &mut [Option<Planned>]) -> Result<Planned> {
            let cand = best.remove(&mask).unwrap();
            match cand.recipe {
                Recipe::Leaf(i) => Ok(planned[i].take().unwrap()),
                Recipe::Join { l, r, algo, keys, residual, on } => {
                    let lp = build(me, l, best, planned)?;
                    let rp = build(me, r, best, planned)?;
                    let schema: Schema = lp.p.schema.iter().chain(&rp.p.schema).cloned().collect();
                    let p = me.make_join(lp, rp, JoinType::Inner, algo, keys, residual, on, schema, cand.rows, cand.cost)?;
                    Ok(Planned { p, cols: cand.cols })
                }
            }
        }
        let built = build(self, full, &mut best, &mut planned)?;
        let pos = positions(&order);
        let mut result = built;
        if !constant.is_empty() {
            let pred = and_all(constant).unwrap();
            let (rows, cost, sch) = (result.p.rows, result.p.cost, result.p.schema.clone());
            result.p = mk(PhysOp::Filter { input: Box::new(result.p), predicate: self.px(pred)? }, sch, rows, cost);
        }
        // Restore the column order the rest of the plan expects.
        let identity = (0..total).all(|g| pos[g] == g);
        if !identity {
            let schema = lp.schema().clone();
            let exprs: Vec<Expr> = (0..total).map(|g| Expr::Column(pos[g])).collect();
            let cols: Vec<ColEst> = (0..total).map(|g| result.cols[pos[g]].clone()).collect();
            let (rows, cost) = (result.p.rows, result.p.cost + result.p.rows * CPU_EXPR);
            result = Planned { cols, p: mk(PhysOp::Project { input: Box::new(result.p), exprs }, schema, rows, cost) };
        } else {
            result.p.schema = lp.schema().clone();
        }
        Ok(result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algo {
    NestedLoop,
    Hash { build_left: bool },
    Merge,
}
