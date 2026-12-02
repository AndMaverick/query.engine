//! Window function evaluation. The planner sorts the input by partition and order keys, so the
//! operator streams one partition at a time; a partition must fit in the query memory budget.

use super::agg::RunningAgg;
use super::memory::*;
use super::{BoxOp, ExecCtx, Operator};
use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::plan::eval::eval_batch;
use crate::plan::expr::AggFn;
use crate::plan::logical::{WinFn, WindowCall};
use crate::sql::ast::{FrameBound, FrameUnit};
use crate::value::*;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Arc;

pub struct WindowOp {
    input: BoxOp,
    calls: Vec<WindowCall>,
    n_in: usize,
    ctx: Arc<ExecCtx>,
    rows: Vec<Row>,
    key: Option<Vec<Value>>,
    ready: VecDeque<Batch>,
    eof: bool,
    res: Reservation,
}

impl WindowOp {
    pub fn new(input: BoxOp, calls: Vec<WindowCall>, n_in: usize, ctx: Arc<ExecCtx>) -> WindowOp {
        let res = Reservation::new(&ctx.mem);
        WindowOp { input, calls, n_in, ctx, rows: Vec::new(), key: None, ready: VecDeque::new(), eof: false, res }
    }

    fn finish_partition(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.rows);
        let n = rows.len();
        let batch = Batch::from_rows(rows, self.n_in);
        let mut outs: Vec<Vec<Value>> = Vec::with_capacity(self.calls.len());
        for c in &self.calls {
            outs.push(eval_call(c, &batch, n)?);
        }
        let mut cols = batch.cols;
        cols.extend(outs);
        self.res.shrink_all();
        let total = Batch::from_columns(cols, n);
        let size = self.ctx.batch_size;
        let mut at = 0;
        while at < n {
            let to = (at + size).min(n);
            self.ready.push_back(total.slice(at, to));
            at = to;
        }
        Ok(())
    }
}

impl Operator for WindowOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            if let Some(b) = self.ready.pop_front() {
                return Ok(Some(b));
            }
            if self.eof {
                return Ok(None);
            }
            self.ctx.check_deadline()?;
            match self.input.next()? {
                None => {
                    self.eof = true;
                    self.finish_partition()?;
                }
                Some(b) => {
                    let pk = self.calls[0].partition_by.iter().map(|e| eval_batch(e, &b)).collect::<Result<Vec<_>>>()?;
                    for i in 0..b.len {
                        let k: Vec<Value> = pk.iter().map(|c| c[i].clone()).collect();
                        let same = match &self.key {
                            Some(cur) => GroupKey(cur.clone()) == GroupKey(k.clone()),
                            None => true,
                        };
                        if !same {
                            self.finish_partition()?;
                        }
                        self.key = Some(k);
                        let row = b.row(i);
                        self.res.grow(row_mem_size(&row) * 2, "window partition (a partition must fit in the query memory limit)")?;
                        self.rows.push(row);
                    }
                }
            }
        }
    }
}

fn eval_call(c: &WindowCall, b: &Batch, n: usize) -> Result<Vec<Value>> {
    // Peer groups: rows whose ORDER BY values are equal.
    let ocols = c.order_by.iter().map(|k| eval_batch(&k.expr, b)).collect::<Result<Vec<_>>>()?;
    let same_peer = |i: usize, j: usize| ocols.iter().all(|col| col[i].total_cmp(&col[j]) == Ordering::Equal);
    let mut peer_start = vec![0usize; n];
    let mut peer_end = vec![n; n];
    let mut group_no = vec![0usize; n];
    for i in 1..n {
        if same_peer(i, i - 1) {
            peer_start[i] = peer_start[i - 1];
            group_no[i] = group_no[i - 1];
        } else {
            peer_start[i] = i;
            group_no[i] = group_no[i - 1] + 1;
        }
    }
    for i in (0..n.saturating_sub(1)).rev() {
        if same_peer(i, i + 1) {
            peer_end[i] = peer_end[i + 1];
        } else {
            peer_end[i] = i + 1;
        }
    }
    let args = c.args.iter().map(|e| eval_batch(e, b)).collect::<Result<Vec<_>>>()?;
    let lit_int = |k: usize, default: i64| -> i64 {
        match args.get(k).and_then(|c| c.first()) {
            Some(Value::Int(i)) => *i,
            _ => default,
        }
    };
    let frame_of = |i: usize| -> (usize, usize) {
        let f = &c.frame;
        let (s, e): (i64, i64) = match f.unit {
            FrameUnit::Rows => {
                // Offsets can be as large as i64::MAX: saturate instead of overflowing.
                let off = |k: u64| -> i64 { k.min(i64::MAX as u64) as i64 };
                let ii = i as i64;
                let s = match f.start {
                    FrameBound::UnboundedPreceding => 0,
                    FrameBound::Preceding(k) => ii.saturating_sub(off(k)),
                    FrameBound::CurrentRow => ii,
                    FrameBound::Following(k) => ii.saturating_add(off(k)),
                    FrameBound::UnboundedFollowing => n as i64,
                };
                let e = match f.end {
                    FrameBound::UnboundedFollowing => n as i64,
                    FrameBound::Following(k) => ii.saturating_add(off(k)).saturating_add(1),
                    FrameBound::CurrentRow => ii + 1,
                    FrameBound::Preceding(k) => ii.saturating_sub(off(k)).saturating_add(1),
                    FrameBound::UnboundedPreceding => 0,
                };
                (s, e)
            }
            FrameUnit::Range => {
                let s = match f.start {
                    FrameBound::CurrentRow => peer_start[i] as i64,
                    _ => 0,
                };
                let e = match f.end {
                    FrameBound::CurrentRow => peer_end[i] as i64,
                    _ => n as i64,
                };
                (s, e)
            }
        };
        let s = s.clamp(0, n as i64) as usize;
        let e = e.clamp(0, n as i64) as usize;
        if s >= e { (s, s) } else { (s, e) }
    };
    let mut out = Vec::with_capacity(n);
    match c.func {
        WinFn::RowNumber => out.extend((0..n).map(|i| Value::Int(i as i64 + 1))),
        WinFn::Rank => out.extend((0..n).map(|i| Value::Int(peer_start[i] as i64 + 1))),
        WinFn::DenseRank => out.extend((0..n).map(|i| Value::Int(group_no[i] as i64 + 1))),
        WinFn::Ntile => {
            let buckets = lit_int(0, 1).max(1) as usize;
            let (q, r) = (n / buckets, n % buckets);
            let threshold = r * (q + 1);
            for i in 0..n {
                let v = if i < threshold { i / (q + 1) + 1 } else { r + (i - threshold) / q.max(1) + 1 };
                out.push(Value::Int(v as i64));
            }
        }
        WinFn::Lag | WinFn::Lead => {
            let off = lit_int(1, 1).max(0) as usize;
            for i in 0..n {
                let src = if c.func == WinFn::Lag { i.checked_sub(off) } else { i.checked_add(off).filter(|&j| j < n) };
                out.push(match src {
                    Some(j) => args[0][j].clone(),
                    None => args.get(2).map(|d| d[i].clone()).unwrap_or(Value::Null),
                });
            }
        }
        WinFn::FirstValue | WinFn::LastValue => {
            for i in 0..n {
                let (s, e) = frame_of(i);
                out.push(if s >= e {
                    Value::Null
                } else if c.func == WinFn::FirstValue {
                    args[0][s].clone()
                } else {
                    args[0][e - 1].clone()
                });
            }
        }
        WinFn::Agg(f) => {
            let placeholder = vec![Value::Null; n];
            let vals: &Vec<Value> = if f == AggFn::CountStar { &placeholder } else { &args[0] };
            // Frames that start at the partition start and only grow are evaluated incrementally.
            let growing = c.frame.start == FrameBound::UnboundedPreceding;
            if growing {
                let mut run = RunningAgg::new(f, c.ty);
                let mut added = 0usize;
                for i in 0..n {
                    let (_, e) = frame_of(i);
                    while added < e {
                        run.add(&vals[added])?;
                        added += 1;
                    }
                    out.push(run.value()?);
                }
            } else {
                for i in 0..n {
                    let (s, e) = frame_of(i);
                    let mut run = RunningAgg::new(f, c.ty);
                    for v in &vals[s..e] {
                        run.add(v)?;
                    }
                    out.push(run.value()?);
                }
            }
        }
    }
    if out.len() != n {
        return Err(Error::Runtime("window function produced a wrong number of values".into()));
    }
    Ok(out)
}
