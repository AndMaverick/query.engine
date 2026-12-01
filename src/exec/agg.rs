//! Hash aggregation with partitioned spilling, plus DISTINCT and set operations built on it.

use super::memory::*;
use super::{BoxOp, ExecCtx, FastMap, Operator, new_map};
use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::plan::eval::eval_batch;
use crate::plan::expr::{AggFn, Expr};
use crate::plan::logical::AggCall;
use crate::sql::ast::SetOpKind;
use crate::value::*;
use std::collections::HashSet;
use std::sync::Arc;

/// Number of spill partitions per repartitioning level.
const PARTS: usize = 16;
/// Repartitioning depth after which the input is declared too large (16^6 partitions).
const MAX_LEVEL: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    CountStar,
    Count,
    SumInt,
    SumReal,
    Avg,
    Min,
    Max,
    /// Set operation helpers: count rows that came from the left (side 0) or right (side 1) input.
    SideLeft,
    SideRight,
}

#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub kind: Kind,
    pub distinct: bool,
}

impl Spec {
    pub fn from_call(a: &AggCall) -> Spec {
        let kind = match a.func {
            AggFn::CountStar => Kind::CountStar,
            AggFn::Count => Kind::Count,
            AggFn::Sum => {
                if a.ty == DataType::Real {
                    Kind::SumReal
                } else {
                    Kind::SumInt
                }
            }
            AggFn::Avg => Kind::Avg,
            AggFn::Min => Kind::Min,
            AggFn::Max => Kind::Max,
        };
        Spec { kind, distinct: a.distinct && !matches!(kind, Kind::CountStar) }
    }
}

/// Running sum with Neumaier compensation.
#[derive(Clone, Copy, Default)]
struct Kahan {
    s: f64,
    c: f64,
}
impl Kahan {
    fn add(&mut self, x: f64) {
        let t = self.s + x;
        if self.s.abs() >= x.abs() {
            self.c += (self.s - t) + x;
        } else {
            self.c += (x - t) + self.s;
        }
        self.s = t;
    }
    fn total(&self) -> f64 {
        self.s + self.c
    }
}

#[derive(Clone)]
enum Acc {
    Count(i64),
    SumInt(Option<i64>),
    SumReal(Option<Kahan>),
    Avg(Kahan, i64),
    Best(Option<Value>),
    Distinct(HashSet<GroupKey>),
}

fn new_acc(s: &Spec) -> Acc {
    if s.distinct {
        return Acc::Distinct(HashSet::new());
    }
    match s.kind {
        Kind::CountStar | Kind::Count | Kind::SideLeft | Kind::SideRight => Acc::Count(0),
        Kind::SumInt => Acc::SumInt(None),
        Kind::SumReal => Acc::SumReal(None),
        Kind::Avg => Acc::Avg(Kahan::default(), 0),
        Kind::Min | Kind::Max => Acc::Best(None),
    }
}

fn overflow() -> Error {
    Error::Runtime("integer overflow".into())
}

fn update(acc: &mut Acc, s: &Spec, v: &Value) -> Result<()> {
    match (acc, s.kind) {
        (Acc::Count(n), Kind::CountStar) => *n += 1,
        (Acc::Count(n), Kind::Count) => *n += !v.is_null() as i64,
        (Acc::Count(n), Kind::SideLeft) => *n += matches!(v, Value::Int(0)) as i64,
        (Acc::Count(n), Kind::SideRight) => *n += matches!(v, Value::Int(1)) as i64,
        (Acc::SumInt(sum), _) => match v {
            Value::Null => {}
            Value::Int(i) => *sum = Some(sum.unwrap_or(0).checked_add(*i).ok_or_else(overflow)?),
            o => return Err(Error::type_err(format!("sum() cannot add {}", o.data_type()))),
        },
        (Acc::SumReal(sum), _) => {
            if let Some(x) = v.as_f64() {
                sum.get_or_insert_with(Kahan::default).add(x);
            }
        }
        (Acc::Avg(k, n), _) => {
            if let Some(x) = v.as_f64() {
                k.add(x);
                *n += 1;
            }
        }
        (Acc::Best(best), kind) => {
            if !v.is_null() {
                let replace = match best {
                    None => true,
                    Some(b) => {
                        let o = v.total_cmp(b);
                        if kind == Kind::Min { o == std::cmp::Ordering::Less } else { o == std::cmp::Ordering::Greater }
                    }
                };
                if replace {
                    *best = Some(v.clone());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn finalize(acc: Acc, s: &Spec) -> Result<Value> {
    Ok(match acc {
        Acc::Count(n) => Value::Int(n),
        Acc::SumInt(x) => x.map(Value::Int).unwrap_or(Value::Null),
        Acc::SumReal(x) => x.map(|k| Value::real(k.total())).unwrap_or(Value::Null),
        Acc::Avg(k, n) => {
            if n == 0 {
                Value::Null
            } else {
                Value::real(k.total() / n as f64)
            }
        }
        Acc::Best(b) => b.unwrap_or(Value::Null),
        Acc::Distinct(set) => {
            // Sort the distinct values so floating point sums do not depend on hash order.
            let mut vals: Vec<Value> = set.into_iter().map(|k| k.0.into_iter().next().unwrap()).collect();
            vals.sort_by(|a, b| a.total_cmp(b));
            let inner = Spec { kind: s.kind, distinct: false };
            let mut a = new_acc(&inner);
            for v in &vals {
                update(&mut a, &inner, v)?;
            }
            finalize(a, &inner)?
        }
    })
}

/// Incremental aggregate used by window frames.
pub struct RunningAgg {
    spec: Spec,
    acc: Acc,
}

impl RunningAgg {
    pub fn new(func: AggFn, ty: DataType) -> RunningAgg {
        let spec = Spec::from_call(&AggCall { func, arg: None, distinct: false, ty });
        RunningAgg { acc: new_acc(&spec), spec }
    }
    pub fn add(&mut self, v: &Value) -> Result<()> {
        update(&mut self.acc, &self.spec, v)
    }
    pub fn value(&self) -> Result<Value> {
        finalize(self.acc.clone(), &self.spec)
    }
}

fn part_of(key: &[Value], level: u32) -> usize {
    let h = hash_values(key) ^ (level as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let h = h.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    ((h >> 32) as usize) % PARTS
}

/// Prepared rows have the layout `group values ++ one argument value per aggregate`.
pub struct Aggregator {
    g: usize,
    specs: Arc<Vec<Spec>>,
    map: FastMap<GroupKey, Vec<Acc>>,
    res: Reservation,
    ctx: Arc<ExecCtx>,
    parts: Option<Vec<SpillWriter>>,
    level: u32,
    pub spilled: u64,
}

impl Aggregator {
    pub fn new(g: usize, specs: Arc<Vec<Spec>>, ctx: Arc<ExecCtx>, level: u32) -> Aggregator {
        let res = Reservation::new(&ctx.mem);
        Aggregator { g, specs, map: new_map(), res, ctx, parts: None, level, spilled: 0 }
    }

    pub fn add_row(&mut self, row: &[Value]) -> Result<()> {
        let key = GroupKey(row[..self.g].to_vec());
        if let Some(accs) = self.map.get_mut(&key) {
            for (i, (a, s)) in accs.iter_mut().zip(self.specs.iter()).enumerate() {
                let v = &row[self.g + i];
                if let Acc::Distinct(set) = a {
                    if v.is_null() && s.kind != Kind::CountStar {
                        continue;
                    }
                    let k = GroupKey(vec![v.clone()]);
                    if !set.contains(&k) {
                        let sz = v.mem_size() + 48;
                        if !self.res.try_grow(sz) {
                            self.res.force_grow(sz);
                        }
                        set.insert(k);
                    }
                } else {
                    update(a, s, v)?;
                }
            }
            return Ok(());
        }
        if let Some(parts) = &mut self.parts {
            let p = part_of(&key.0, self.level);
            parts[p].write_row(row)?;
            return Ok(());
        }
        let est = row_mem_size(&key.0) + self.specs.len() * 56 + 96;
        if !self.res.try_grow(est) {
            if self.level >= MAX_LEVEL {
                return Err(Error::Resource("aggregation does not fit in the memory limit even after repartitioning".into()));
            }
            let mut parts = Vec::with_capacity(PARTS);
            for _ in 0..PARTS {
                parts.push(self.ctx.spill.create()?);
            }
            let p = part_of(&key.0, self.level);
            parts[p].write_row(row)?;
            self.parts = Some(parts);
            return Ok(());
        }
        let mut accs: Vec<Acc> = self.specs.iter().map(new_acc).collect();
        for (i, (a, s)) in accs.iter_mut().zip(self.specs.iter()).enumerate() {
            let v = &row[self.g + i];
            if let Acc::Distinct(set) = a {
                if v.is_null() && s.kind != Kind::CountStar {
                    continue;
                }
                let sz = v.mem_size() + 48;
                if !self.res.try_grow(sz) {
                    self.res.force_grow(sz);
                }
                set.insert(GroupKey(vec![v.clone()]));
            } else {
                update(a, s, v)?;
            }
        }
        self.map.insert(key, accs);
        Ok(())
    }

    pub fn finish(mut self) -> Result<AggStream> {
        if self.g == 0 && self.map.is_empty() && self.parts.is_none() {
            let accs = self.specs.iter().map(new_acc).collect();
            self.map.insert(GroupKey(vec![]), accs);
        }
        let mut pending = Vec::new();
        if let Some(parts) = self.parts.take() {
            for w in parts {
                self.spilled += w.bytes;
                if w.rows > 0 {
                    pending.push(w.finish()?);
                }
            }
        }
        let groups: Vec<(GroupKey, Vec<Acc>)> = self.map.drain().collect();
        Ok(AggStream { g: self.g, specs: self.specs.clone(), groups: groups.into_iter(), pending, res: Some(std::mem::replace(&mut self.res, Reservation::new(&self.ctx.mem))), ctx: self.ctx.clone(), level: self.level, spilled: self.spilled })
    }
}

pub struct AggStream {
    g: usize,
    specs: Arc<Vec<Spec>>,
    groups: std::vec::IntoIter<(GroupKey, Vec<Acc>)>,
    pending: Vec<SpillRun>,
    res: Option<Reservation>,
    ctx: Arc<ExecCtx>,
    level: u32,
    pub spilled: u64,
}

impl AggStream {
    /// Up to `max` finished rows (group values followed by aggregate results); empty when exhausted.
    pub fn next_rows(&mut self, max: usize) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        loop {
            while out.len() < max {
                match self.groups.next() {
                    Some((k, accs)) => {
                        let mut row = k.0;
                        for (a, s) in accs.into_iter().zip(self.specs.iter()) {
                            row.push(finalize(a, s)?);
                        }
                        out.push(row);
                    }
                    None => break,
                }
            }
            if out.len() >= max {
                return Ok(out);
            }
            if self.groups.len() == 0 {
                if let Some(r) = self.res.as_mut() {
                    r.shrink_all();
                }
            }
            let Some(run) = self.pending.pop() else { return Ok(out) };
            self.ctx.check_deadline()?;
            if self.level + 1 > MAX_LEVEL {
                return Err(Error::Resource("aggregation does not fit in the memory limit even after repartitioning".into()));
            }
            let mut sub = Aggregator::new(self.g, self.specs.clone(), self.ctx.clone(), self.level + 1);
            let mut rd = run.reader()?;
            while let Some(r) = rd.next_row()? {
                sub.add_row(&r)?;
            }
            drop(rd);
            drop(run);
            let s = sub.finish()?;
            self.spilled += s.spilled;
            self.groups = s.groups;
            self.pending.extend(s.pending);
            self.res = s.res;
            self.level = s.level;
        }
    }
}

pub struct AggregateOp {
    input: Option<BoxOp>,
    group_by: Vec<Expr>,
    aggs: Vec<AggCall>,
    ctx: Arc<ExecCtx>,
    stream: Option<AggStream>,
    ncols: usize,
    spilled: u64,
}

impl AggregateOp {
    pub fn new(input: BoxOp, group_by: Vec<Expr>, aggs: Vec<AggCall>, ctx: Arc<ExecCtx>) -> AggregateOp {
        let ncols = group_by.len() + aggs.len();
        AggregateOp { input: Some(input), group_by, aggs, ctx, stream: None, ncols, spilled: 0 }
    }
}

impl Operator for AggregateOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.stream.is_none() {
            let specs: Arc<Vec<Spec>> = Arc::new(self.aggs.iter().map(Spec::from_call).collect());
            let mut agg = Aggregator::new(self.group_by.len(), specs, self.ctx.clone(), 0);
            let mut inp = self.input.take().unwrap();
            let g = self.group_by.len();
            while let Some(b) = inp.next()? {
                let mut cols = Vec::with_capacity(g + self.aggs.len());
                for e in &self.group_by {
                    cols.push(eval_batch(e, &b)?);
                }
                for a in &self.aggs {
                    cols.push(match &a.arg {
                        Some(e) => eval_batch(e, &b)?,
                        None => vec![Value::Null; b.len],
                    });
                }
                for i in 0..b.len {
                    let row: Vec<Value> = cols.iter().map(|c| c[i].clone()).collect();
                    agg.add_row(&row)?;
                }
                self.ctx.check_deadline()?;
            }
            let s = agg.finish()?;
            self.spilled = s.spilled;
            self.stream = Some(s);
        }
        let s = self.stream.as_mut().unwrap();
        let rows = s.next_rows(self.ctx.batch_size)?;
        self.spilled = self.spilled.max(s.spilled);
        if rows.is_empty() { Ok(None) } else { Ok(Some(Batch::from_rows(rows, self.ncols))) }
    }
    fn spilled(&self) -> u64 {
        self.spilled
    }
}

pub struct DistinctOp {
    input: Option<BoxOp>,
    ncols: usize,
    ctx: Arc<ExecCtx>,
    stream: Option<AggStream>,
    spilled: u64,
}

impl DistinctOp {
    pub fn new(input: BoxOp, ncols: usize, ctx: Arc<ExecCtx>) -> DistinctOp {
        DistinctOp { input: Some(input), ncols, ctx, stream: None, spilled: 0 }
    }
}

impl Operator for DistinctOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.stream.is_none() {
            let mut agg = Aggregator::new(self.ncols, Arc::new(vec![]), self.ctx.clone(), 0);
            let mut inp = self.input.take().unwrap();
            while let Some(b) = inp.next()? {
                for i in 0..b.len {
                    agg.add_row(&b.row(i))?;
                }
                self.ctx.check_deadline()?;
            }
            let s = agg.finish()?;
            self.spilled = s.spilled;
            self.stream = Some(s);
        }
        let s = self.stream.as_mut().unwrap();
        let rows = s.next_rows(self.ctx.batch_size)?;
        self.spilled = self.spilled.max(s.spilled);
        if rows.is_empty() { Ok(None) } else { Ok(Some(Batch::from_rows(rows, self.ncols))) }
    }
    fn spilled(&self) -> u64 {
        self.spilled
    }
}

/// UNION, INTERSECT and EXCEPT, with and without ALL.
pub struct SetOpOp {
    left: Option<BoxOp>,
    right: Option<BoxOp>,
    op: SetOpKind,
    all: bool,
    ncols: usize,
    ctx: Arc<ExecCtx>,
    stream: Option<AggStream>,
    spilled: u64,
}

impl SetOpOp {
    pub fn new(left: BoxOp, right: BoxOp, op: SetOpKind, all: bool, ncols: usize, ctx: Arc<ExecCtx>) -> SetOpOp {
        SetOpOp { left: Some(left), right: Some(right), op, all, ncols, ctx, stream: None, spilled: 0 }
    }
}

impl Operator for SetOpOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.op == SetOpKind::Union && self.all {
            if let Some(l) = self.left.as_mut() {
                if let Some(b) = l.next()? {
                    return Ok(Some(b));
                }
                self.left = None;
            }
            return match self.right.as_mut() {
                Some(r) => r.next(),
                None => Ok(None),
            };
        }
        if self.stream.is_none() {
            let specs = Arc::new(vec![Spec { kind: Kind::SideLeft, distinct: false }, Spec { kind: Kind::SideRight, distinct: false }]);
            let mut agg = Aggregator::new(self.ncols, specs, self.ctx.clone(), 0);
            for side in 0..2i64 {
                let mut inp = if side == 0 { self.left.take() } else { self.right.take() }.unwrap();
                while let Some(b) = inp.next()? {
                    for i in 0..b.len {
                        let mut row = b.row(i);
                        row.push(Value::Int(side));
                        row.push(Value::Int(side));
                        agg.add_row(&row)?;
                    }
                    self.ctx.check_deadline()?;
                }
            }
            let s = agg.finish()?;
            self.spilled = s.spilled;
            self.stream = Some(s);
        }
        let mut out = Batch::empty(self.ncols);
        loop {
            if out.len >= self.ctx.batch_size {
                return Ok(Some(out));
            }
            let s = self.stream.as_mut().unwrap();
            let rows = s.next_rows(256)?;
            self.spilled = self.spilled.max(s.spilled);
            if rows.is_empty() {
                return Ok(if out.len == 0 { None } else { Some(out) });
            }
            for mut r in rows {
                let (Value::Int(l), Value::Int(rt)) = (r[self.ncols].clone(), r[self.ncols + 1].clone()) else { continue };
                r.truncate(self.ncols);
                let copies = match (self.op, self.all) {
                    (SetOpKind::Union, _) => 1,
                    (SetOpKind::Intersect, false) => (l > 0 && rt > 0) as i64,
                    (SetOpKind::Intersect, true) => l.min(rt),
                    (SetOpKind::Except, false) => (l > 0 && rt == 0) as i64,
                    (SetOpKind::Except, true) => (l - rt).max(0),
                };
                for _ in 0..copies {
                    out.push_row(r.clone());
                }
            }
        }
    }
    fn spilled(&self) -> u64 {
        self.spilled
    }
}
