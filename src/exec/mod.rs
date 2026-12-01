//! Query execution: a pull based tree of batch operators built from a physical plan.
//!
//! Every operator implements [`Operator::next`], which returns the next batch of
//! rows or `None` at the end. Operators that buffer data (sort, hash aggregate,
//! hash join, window) reserve memory from the per query [`memory::MemTracker`] and
//! spill to temporary files when the budget is exhausted.

pub mod agg;
pub mod join;
pub mod memory;
pub mod misc;
pub mod scan;
pub mod sort;
pub mod window;

use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::plan::explain::{OpProfile, node_count};
use crate::plan::expr::*;
use crate::plan::physical::*;
use crate::storage::pager::PageRead;
use crate::value::*;
use memory::{MemTracker, SpillDir};
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Shared state of one query execution.
pub struct ExecCtx {
    pub view: Arc<dyn PageRead>,
    pub mem: Arc<MemTracker>,
    pub spill: Arc<SpillDir>,
    pub batch_size: usize,
    pub prof: Option<Arc<Mutex<Vec<OpProfile>>>>,
    pub deadline: Option<Instant>,
}

/// Smallest working budget given to any buffering operator, whatever the query limit.
pub const MIN_OP_BUDGET: usize = 8 * 1024;

/// How many budget shares a plan node needs: buffering operators get one, a merge join three
/// (two sorts and the group of equal keys), streaming operators none.
fn weight(p: &PhysicalPlan) -> usize {
    match &p.op {
        PhysOp::HashAggregate { .. } | PhysOp::Distinct { .. } | PhysOp::SetOp { .. } | PhysOp::Window { .. } | PhysOp::Sort { .. } | PhysOp::HashJoin { .. } | PhysOp::NestedLoopJoin { .. } => 1,
        PhysOp::MergeJoin { .. } => 3,
        _ => 0,
    }
}

fn total_weight(p: &PhysicalPlan) -> usize {
    weight(p) + p.children().iter().map(|c| total_weight(c)).sum::<usize>()
}

impl ExecCtx {
    /// A copy of this context whose memory tracker is limited to `bytes` (and reports to the query tracker).
    pub fn with_budget(&self, bytes: usize) -> Arc<ExecCtx> {
        Arc::new(ExecCtx { view: self.view.clone(), mem: self.mem.child(bytes), spill: self.spill.clone(), batch_size: self.batch_size, prof: self.prof.clone(), deadline: self.deadline })
    }

    pub fn check_deadline(&self) -> Result<()> {
        match self.deadline {
            Some(d) if Instant::now() >= d => Err(Error::Resource("statement timeout exceeded".into())),
            _ => Ok(()),
        }
    }
}

pub trait Operator: Send {
    fn next(&mut self) -> Result<Option<Batch>>;
    /// Bytes this operator has written to spill files so far.
    fn spilled(&self) -> u64 {
        0
    }
}

pub type BoxOp = Box<dyn Operator>;

/// Fast non cryptographic hasher (FxHash style) for in-memory hash tables.
#[derive(Default, Clone, Copy)]
pub struct FastHasher(u64);

const K: u64 = 0x517c_c1b7_2722_0a95;

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        // Final avalanche so that the low bits (used by the table) are well mixed.
        let mut h = self.0;
        h ^= h >> 32;
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^ (h >> 29)
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut v = 0u64;
            for (i, b) in chunk.iter().enumerate() {
                v |= (*b as u64) << (i * 8);
            }
            self.write_u64(v);
        }
    }
    fn write_u8(&mut self, i: u8) {
        self.write_u64(i as u64)
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(K);
    }
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64)
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64)
    }
}

#[derive(Default, Clone, Copy)]
pub struct FastBuild;
impl BuildHasher for FastBuild {
    type Hasher = FastHasher;
    fn build_hasher(&self) -> FastHasher {
        FastHasher(0)
    }
}

pub type FastMap<K, V> = std::collections::HashMap<K, V, FastBuild>;

pub fn new_map<K, V>() -> FastMap<K, V> {
    FastMap::with_hasher(FastBuild)
}

/// Expressions evaluated directly by a plan node (not those of child nodes).
fn node_exprs(p: &PhysicalPlan) -> Vec<&Expr> {
    match &p.op {
        PhysOp::SeqScan { filters, .. } | PhysOp::RowidScan { filters, .. } | PhysOp::IndexScan { filters, .. } => filters.iter().collect(),
        PhysOp::Values { rows } => rows.iter().flatten().collect(),
        PhysOp::Empty => vec![],
        PhysOp::Filter { predicate, .. } => vec![predicate],
        PhysOp::Project { exprs, .. } => exprs.iter().collect(),
        PhysOp::HashJoin { keys, residual, .. } | PhysOp::MergeJoin { keys, residual, .. } => keys.iter().flat_map(|(a, b)| [a, b]).chain(residual.iter()).collect(),
        PhysOp::NestedLoopJoin { on, .. } => on.iter().collect(),
        PhysOp::HashAggregate { group_by, aggs, .. } => group_by.iter().chain(aggs.iter().filter_map(|a| a.arg.as_ref())).collect(),
        PhysOp::Window { calls, .. } => calls.iter().flat_map(|c| c.args.iter().chain(c.partition_by.iter()).chain(c.order_by.iter().map(|k| &k.expr))).collect(),
        PhysOp::Sort { keys, .. } | PhysOp::TopN { keys, .. } => keys.iter().map(|k| &k.expr).collect(),
        PhysOp::Limit { .. } | PhysOp::Distinct { .. } | PhysOp::SetOp { .. } => vec![],
    }
}

/// Evaluate every uncorrelated subquery that appears in the plan and store its result in
/// the expression's cell, so that expression evaluation never has to run a query.
pub fn run_subqueries(plan: &PhysicalPlan, ctx: &Arc<ExecCtx>) -> Result<()> {
    let mut subs: Vec<Arc<SubqueryExpr>> = Vec::new();
    collect_subs(plan, &mut subs);
    for s in subs {
        if s.cell.get().is_some() {
            continue;
        }
        let r = eval_subplan(&s, ctx)?;
        let _ = s.cell.set(r);
    }
    Ok(())
}

fn collect_subs(plan: &PhysicalPlan, out: &mut Vec<Arc<SubqueryExpr>>) {
    for e in node_exprs(plan) {
        e.walk(&mut |x| {
            if let Expr::Subquery(s) = x {
                out.push(s.clone());
            }
        });
    }
    for c in plan.children() {
        collect_subs(c, out);
    }
}

/// Plan expressions outside of a plan tree (UPDATE assignments) may contain subqueries too.
pub fn run_expr_subqueries(exprs: &[&Expr], ctx: &Arc<ExecCtx>) -> Result<()> {
    let mut subs = Vec::new();
    for e in exprs {
        e.walk(&mut |x| {
            if let Expr::Subquery(s) = x {
                subs.push(s.clone());
            }
        });
    }
    for s in subs {
        if s.cell.get().is_none() {
            let r = eval_subplan(&s, ctx)?;
            let _ = s.cell.set(r);
        }
    }
    Ok(())
}

fn eval_subplan(s: &SubqueryExpr, ctx: &Arc<ExecCtx>) -> Result<SubResult> {
    let SubPlan::Physical(p) = &s.plan else {
        return Err(Error::Runtime("subquery was not planned".into()));
    };
    // Subqueries run without profiling so the numbering of the outer plan stays valid.
    let sub_ctx = Arc::new(ExecCtx { view: ctx.view.clone(), mem: ctx.mem.clone(), spill: ctx.spill.clone(), batch_size: ctx.batch_size, prof: None, deadline: ctx.deadline });
    let mut op = build(p, &sub_ctx)?;
    match s.kind {
        SubKind::Exists => {
            while let Some(b) = op.next()? {
                if b.len > 0 {
                    return Ok(SubResult::Exists(true));
                }
            }
            Ok(SubResult::Exists(false))
        }
        SubKind::Scalar => {
            let mut val: Option<Value> = None;
            while let Some(b) = op.next()? {
                for i in 0..b.len {
                    if val.is_some() {
                        return Err(Error::Runtime("scalar subquery returned more than one row".into()));
                    }
                    val = Some(b.cols[0][i].clone());
                }
            }
            Ok(SubResult::Scalar(val.unwrap_or(Value::Null)))
        }
        SubKind::In => {
            let mut values: HashSet<GroupKey> = HashSet::new();
            let mut has_null = false;
            let mut res = memory::Reservation::new(&sub_ctx.mem);
            while let Some(b) = op.next()? {
                for v in &b.cols[0] {
                    if v.is_null() {
                        has_null = true;
                    } else {
                        let k = GroupKey(vec![v.clone()]);
                        if !values.contains(&k) {
                            res.grow(v.mem_size() + 48, "IN subquery result set")?;
                            values.insert(k);
                        }
                    }
                }
            }
            Ok(SubResult::Set { values, has_null })
        }
    }
}

/// Build the operator tree for a plan. Subqueries are evaluated first.
pub fn build(plan: &PhysicalPlan, ctx: &Arc<ExecCtx>) -> Result<BoxOp> {
    run_subqueries(plan, ctx)?;
    if ctx.prof.is_some() {
        let n = node_count(plan);
        if let Some(p) = &ctx.prof {
            let mut g = p.lock().unwrap();
            if g.len() < n {
                g.resize(n, OpProfile::default());
            }
        }
    }
    let mut id = 0;
    // The query limit is divided evenly among the buffering operators so that operators which
    // run at the same time cannot starve one another of memory.
    let unit = (ctx.mem.limit() / total_weight(plan).max(1)).max(MIN_OP_BUDGET);
    build_node(plan, ctx, unit, &mut id)
}

fn build_node(plan: &PhysicalPlan, qctx: &Arc<ExecCtx>, unit: usize, id: &mut usize) -> Result<BoxOp> {
    let my = *id;
    *id += 1;
    let mut kids: Vec<BoxOp> = Vec::new();
    for c in plan.children() {
        kids.push(build_node(c, qctx, unit, id)?);
    }
    let w = weight(plan);
    let owned;
    let ctx: &Arc<ExecCtx> = if w == 0 || unit.saturating_mul(w) >= qctx.mem.limit() {
        qctx
    } else {
        owned = qctx.with_budget(unit * w);
        &owned
    };
    let mut kids = kids.into_iter();
    let mut child = || kids.next().expect("plan node has fewer children than its operator expects");
    let ncols = plan.schema.len();
    let op: BoxOp = match &plan.op {
        PhysOp::SeqScan { table, projection, filters, rowid, .. } => scan::table_scan(ctx, table, projection, filters, *rowid, None, None)?,
        PhysOp::RowidScan { table, projection, filters, rowid, lo, hi, .. } => scan::table_scan(ctx, table, projection, filters, *rowid, Some(*lo), Some(*hi))?,
        PhysOp::IndexScan { table, index, bounds, projection, filters, rowid, .. } => scan::index_scan(ctx, table, *index, bounds, projection, filters, *rowid)?,
        PhysOp::Values { rows } => Box::new(misc::ValuesOp::new(rows.clone(), ncols, ctx.batch_size)),
        PhysOp::Empty => Box::new(misc::EmptyOp),
        PhysOp::Filter { predicate, .. } => Box::new(misc::FilterOp { input: child(), pred: predicate.clone() }),
        PhysOp::Project { exprs, .. } => Box::new(misc::ProjectOp { input: child(), exprs: exprs.clone() }),
        PhysOp::Limit { limit, offset, .. } => Box::new(misc::LimitOp::new(child(), *limit, *offset)),
        PhysOp::Sort { keys, .. } => Box::new(sort::SortOp::new(child(), keys.clone(), ncols, ctx.clone())),
        PhysOp::TopN { keys, limit, offset, .. } => Box::new(sort::TopNOp::new(child(), keys.clone(), *limit, *offset, ncols)),
        PhysOp::HashAggregate { group_by, aggs, .. } => Box::new(agg::AggregateOp::new(child(), group_by.clone(), aggs.clone(), ctx.clone())),
        PhysOp::Distinct { .. } => Box::new(agg::DistinctOp::new(child(), ncols, ctx.clone())),
        PhysOp::SetOp { op, all, .. } => {
            let l = child();
            let r = child();
            Box::new(agg::SetOpOp::new(l, r, *op, *all, ncols, ctx.clone()))
        }
        PhysOp::Window { calls, input } => Box::new(window::WindowOp::new(child(), calls.clone(), input.schema.len(), ctx.clone())),
        PhysOp::HashJoin { kind, keys, residual, build_left, left, right } => {
            let (l, r) = (child(), child());
            Box::new(join::HashJoinOp::new(l, r, *kind, keys.clone(), residual.clone(), *build_left, left.schema.len(), right.schema.len(), ctx.clone()))
        }
        PhysOp::MergeJoin { kind, keys, residual, left, right } => {
            let (l, r) = (child(), child());
            Box::new(join::MergeJoinOp::new(l, r, *kind, keys.clone(), residual.clone(), left.schema.len(), right.schema.len(), ctx.clone()))
        }
        PhysOp::NestedLoopJoin { kind, on, left, right } => {
            let (l, r) = (child(), child());
            Box::new(join::NestedLoopJoinOp::new(l, r, *kind, on.clone(), left.schema.len(), right.schema.len(), ctx.clone()))
        }
    };
    Ok(match &ctx.prof {
        Some(p) => Box::new(Profiled { inner: op, id: my, prof: p.clone() }),
        None => op,
    })
}

struct Profiled {
    inner: BoxOp,
    id: usize,
    prof: Arc<Mutex<Vec<OpProfile>>>,
}

impl Operator for Profiled {
    fn next(&mut self) -> Result<Option<Batch>> {
        let t = Instant::now();
        let r = self.inner.next();
        let us = t.elapsed().as_micros() as u64;
        let spilled = self.inner.spilled();
        let mut g = self.prof.lock().unwrap();
        let p = &mut g[self.id];
        p.micros += us;
        p.spilled_bytes = spilled;
        if let Ok(Some(b)) = &r {
            p.rows += b.len as u64;
            p.batches += 1;
        }
        r
    }
    fn spilled(&self) -> u64 {
        self.inner.spilled()
    }
}

/// Run an operator to completion and collect the rows.
pub fn collect_rows(op: &mut BoxOp) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(b) = op.next()? {
        out.extend(b.into_rows());
    }
    Ok(out)
}

/// Helper used by buffering operators: split a long row list into batches.
pub fn rows_to_batches(rows: Vec<Row>, ncols: usize, size: usize) -> Vec<Batch> {
    let mut out = Vec::new();
    let mut it = rows.into_iter().peekable();
    while it.peek().is_some() {
        let chunk: Vec<Row> = it.by_ref().take(size).collect();
        out.push(Batch::from_rows(chunk, ncols));
    }
    out
}

/// Accumulates output rows column-wise and hands out full batches.
pub struct OutBuf {
    pub cols: Vec<Vec<Value>>,
    pub n: usize,
    size: usize,
}

impl OutBuf {
    pub fn new(ncols: usize, size: usize) -> OutBuf {
        OutBuf { cols: vec![Vec::new(); ncols], n: 0, size }
    }
    pub fn push_row(&mut self, row: impl IntoIterator<Item = Value>) {
        for (c, v) in self.cols.iter_mut().zip(row) {
            c.push(v);
        }
        self.n += 1;
    }
    pub fn push_batch(&mut self, b: &Batch) {
        for (c, s) in self.cols.iter_mut().zip(&b.cols) {
            c.extend(s.iter().cloned());
        }
        self.n += b.len;
    }
    pub fn full(&self) -> bool {
        self.n >= self.size
    }
    pub fn take(&mut self) -> Option<Batch> {
        if self.n == 0 {
            return None;
        }
        let nc = self.cols.len();
        let cols = std::mem::replace(&mut self.cols, vec![Vec::new(); nc]);
        let n = std::mem::take(&mut self.n);
        Some(Batch::from_columns(cols, n))
    }
}
