//! Join operators: hash join (with Grace style partition spilling), sort merge join and
//! block nested loop join. All six join types are supported by each algorithm.

use super::memory::*;
use super::sort::SortOp;
use super::{BoxOp, ExecCtx, FastMap, Operator, OutBuf, new_map};
use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::plan::eval::{eval_batch, select_true};
use crate::plan::expr::Expr;
use crate::plan::logical::{JoinType, SortKey};
use crate::value::*;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Arc;

const PARTS: usize = 16;
const MAX_LEVEL: u32 = 5;

fn nulls(n: usize) -> impl Iterator<Item = Value> {
    std::iter::repeat_n(Value::Null, n)
}

fn part_of(key: &[Value], level: u32) -> usize {
    let h = hash_values(key) ^ (level as u64 + 7).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let h = h.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    ((h >> 32) as usize) % PARTS
}

// ---------------------------------------------------------------------------------------
// Hash join
// ---------------------------------------------------------------------------------------

struct Core {
    rows: Vec<Row>,
    table: FastMap<GroupKey, Vec<u32>>,
    matched: Vec<bool>,
    res: Reservation,
}

impl Core {
    fn new(ctx: &Arc<ExecCtx>) -> Core {
        Core { rows: Vec::new(), table: new_map(), matched: Vec::new(), res: Reservation::new(&ctx.mem) }
    }

    /// Add a build row with its key. False when the memory budget does not allow it.
    fn add(&mut self, row: Row, key: Option<Vec<Value>>) -> std::result::Result<(), Row> {
        let sz = row_mem_size(&row) + 56;
        if !self.res.try_grow(sz) {
            return Err(row);
        }
        let idx = self.rows.len() as u32;
        if let Some(k) = key {
            self.table.entry(GroupKey(k)).or_default().push(idx);
        }
        self.rows.push(row);
        self.matched.push(false);
        Ok(())
    }
}

enum ProbeSrc {
    Child(BoxOp),
    Run(SpillReader, usize),
    Empty,
}

impl ProbeSrc {
    fn next_batch(&mut self, size: usize) -> Result<Option<Batch>> {
        match self {
            ProbeSrc::Empty => Ok(None),
            ProbeSrc::Child(op) => op.next(),
            ProbeSrc::Run(rd, ncols) => {
                let mut rows = Vec::new();
                while rows.len() < size {
                    match rd.next_row()? {
                        Some(r) => rows.push(r),
                        None => break,
                    }
                }
                Ok(if rows.is_empty() { None } else { Some(Batch::from_rows(rows, *ncols)) })
            }
        }
    }
}

struct PartPair {
    build: Option<SpillRun>,
    probe: Option<SpillRun>,
    level: u32,
}

enum St {
    Start,
    Probing(Core, ProbeSrc),
    Parts(VecDeque<PartPair>, Option<(Core, ProbeSrc)>),
    Done,
}

struct Logic {
    kind: JoinType,
    keys_l: Vec<Expr>,
    keys_r: Vec<Expr>,
    residual: Option<Expr>,
    build_left: bool,
    lw: usize,
    rw: usize,
    preserve_probe: bool,
    preserve_build: bool,
    semi_anti: bool,
}

impl Logic {
    fn build_keys(&self) -> &[Expr] {
        if self.build_left { &self.keys_l } else { &self.keys_r }
    }
    fn probe_keys(&self) -> &[Expr] {
        if self.build_left { &self.keys_r } else { &self.keys_l }
    }
    fn build_w(&self) -> usize {
        if self.build_left { self.lw } else { self.rw }
    }
    fn probe_w(&self) -> usize {
        if self.build_left { self.rw } else { self.lw }
    }

    fn padded_probe(&self, probe: Row) -> Row {
        if self.build_left { nulls(self.lw).chain(probe).collect() } else { probe.into_iter().chain(nulls(self.rw)).collect() }
    }

    fn emit_null_build(&self, row: &Row, out: &mut OutBuf) {
        if self.preserve_build {
            out.push_row(self.padded_build(row));
        } else if self.semi_anti && self.build_left && self.kind == JoinType::Anti {
            out.push_row(row.iter().cloned());
        }
    }

    fn padded_build(&self, build: &[Value]) -> Row {
        if self.build_left { build.iter().cloned().chain(nulls(self.rw)).collect() } else { nulls(self.lw).chain(build.iter().cloned()).collect() }
    }

    fn combined_batch(&self, pb: &Batch, rows: &[Row], pairs: &[(u32, u32)]) -> Batch {
        let pcols = pairs.len();
        let probe_cols: Vec<Vec<Value>> = (0..self.probe_w()).map(|c| pairs.iter().map(|&(i, _)| pb.cols[c][i as usize].clone()).collect()).collect();
        let build_cols: Vec<Vec<Value>> = (0..self.build_w()).map(|c| pairs.iter().map(|&(_, j)| rows[j as usize][c].clone()).collect()).collect();
        let cols = if self.build_left { build_cols.into_iter().chain(probe_cols).collect() } else { probe_cols.into_iter().chain(build_cols).collect() };
        Batch::from_columns(cols, pcols)
    }

    fn probe_batch(&self, core: &mut Core, pb: Batch, out: &mut OutBuf) -> Result<()> {
        let n = pb.len;
        let kcols = self.probe_keys().iter().map(|e| eval_batch(e, &pb)).collect::<Result<Vec<_>>>()?;
        let need_pairs = self.residual.is_some() || !self.semi_anti;
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        let mut pmatched = vec![false; n];
        for i in 0..n {
            if kcols.iter().any(|c| c[i].is_null()) {
                continue;
            }
            let key = GroupKey(kcols.iter().map(|c| c[i].clone()).collect());
            if let Some(list) = core.table.get(&key) {
                if !need_pairs {
                    pmatched[i] = true;
                    if self.build_left {
                        for &j in list {
                            core.matched[j as usize] = true;
                        }
                    }
                } else {
                    for &j in list {
                        pairs.push((i as u32, j));
                    }
                }
            }
        }
        if need_pairs && !pairs.is_empty() {
            let comb = self.combined_batch(&pb, &core.rows, &pairs);
            let keep: Option<Vec<usize>> = match &self.residual {
                Some(r) => Some(select_true(r, &comb)?),
                None => None,
            };
            match &keep {
                Some(k) => {
                    for &x in k {
                        let (i, j) = pairs[x];
                        pmatched[i as usize] = true;
                        core.matched[j as usize] = true;
                    }
                }
                None => {
                    for &(i, j) in &pairs {
                        pmatched[i as usize] = true;
                        core.matched[j as usize] = true;
                    }
                }
            }
            if !self.semi_anti {
                match keep {
                    Some(k) if k.len() != comb.len => out.push_batch(&comb.select(&k)),
                    _ => out.push_batch(&comb),
                }
            }
        }
        #[allow(clippy::needless_range_loop)] // `i` also indexes the batch rows
        for i in 0..n {
            if self.semi_anti {
                if !self.build_left && ((self.kind == JoinType::Semi) == pmatched[i]) {
                    out.push_row(pb.row(i));
                }
            } else if self.preserve_probe && !pmatched[i] {
                out.push_row(self.padded_probe(pb.row(i)));
            }
        }
        Ok(())
    }

    /// Emit rows owed by the build side once every probe row has been seen.
    fn finish_core(&self, core: &Core, out: &mut OutBuf) {
        for (j, row) in core.rows.iter().enumerate() {
            if self.semi_anti {
                if self.build_left && ((self.kind == JoinType::Semi) == core.matched[j]) {
                    out.push_row(row.iter().cloned());
                }
            } else if self.preserve_build && !core.matched[j] {
                out.push_row(self.padded_build(row));
            }
        }
    }

    fn partition_batch(&self, b: &Batch, build_side: bool, parts: &mut [SpillWriter], level: u32) -> Result<()> {
        let exprs = if build_side { self.build_keys() } else { self.probe_keys() };
        let kcols = exprs.iter().map(|e| eval_batch(e, b)).collect::<Result<Vec<_>>>()?;
        for i in 0..b.len {
            let p = if kcols.iter().any(|c| c[i].is_null()) {
                0
            } else {
                let k: Vec<Value> = kcols.iter().map(|c| c[i].clone()).collect();
                part_of(&k, level)
            };
            parts[p].write_row(&b.row(i))?;
        }
        Ok(())
    }

    fn key_of(&self, row: &Row, kcol_values: &[Vec<Value>], i: usize) -> Option<Vec<Value>> {
        let _ = row;
        if kcol_values.iter().any(|c| c[i].is_null()) { None } else { Some(kcol_values.iter().map(|c| c[i].clone()).collect()) }
    }
}

pub struct HashJoinOp {
    lg: Logic,
    left: Option<BoxOp>,
    right: Option<BoxOp>,
    ctx: Arc<ExecCtx>,
    state: St,
    out: OutBuf,
    ready: VecDeque<Batch>,
    spilled: u64,
}

impl HashJoinOp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(left: BoxOp, right: BoxOp, kind: JoinType, keys: Vec<(Expr, Expr)>, residual: Option<Expr>, build_left: bool, lw: usize, rw: usize, ctx: Arc<ExecCtx>) -> HashJoinOp {
        let (keys_l, keys_r): (Vec<Expr>, Vec<Expr>) = keys.into_iter().unzip();
        let preserve_probe = matches!((kind, build_left), (JoinType::Full, _) | (JoinType::Left, false) | (JoinType::Right, true));
        let preserve_build = matches!((kind, build_left), (JoinType::Full, _) | (JoinType::Left, true) | (JoinType::Right, false));
        let out_w = if kind.left_only() { lw } else { lw + rw };
        let lg = Logic { kind, keys_l, keys_r, residual, build_left, lw, rw, preserve_probe, preserve_build, semi_anti: kind.left_only() };
        let size = ctx.batch_size;
        HashJoinOp { lg, left: Some(left), right: Some(right), ctx, state: St::Start, out: OutBuf::new(out_w, size), ready: VecDeque::new(), spilled: 0 }
    }

    fn flush(&mut self, force: bool) {
        if (self.out.full() || (force && self.out.n > 0))
            && let Some(b) = self.out.take() {
                self.ready.push_back(b);
            }
    }

    /// Read the build input; either everything fits (returns a core) or the join switches to partitioned mode.
    fn start(&mut self) -> Result<St> {
        let (mut build_in, probe_in) = if self.lg.build_left { (self.left.take().unwrap(), self.right.take().unwrap()) } else { (self.right.take().unwrap(), self.left.take().unwrap()) };
        let mut core = Core::new(&self.ctx);
        let mut parts: Option<Vec<SpillWriter>> = None;
        while let Some(b) = build_in.next()? {
            self.ctx.check_deadline()?;
            if let Some(p) = parts.as_mut() {
                self.lg.partition_batch(&b, true, p, 0)?;
                continue;
            }
            let kcols = self.lg.build_keys().iter().map(|e| eval_batch(e, &b)).collect::<Result<Vec<_>>>()?;
            let mut i = 0;
            while i < b.len {
                let row = b.row(i);
                let key = self.lg.key_of(&row, &kcols, i);
                if key.is_none() {
                    // A build row with a NULL key can never match: emit it now if the join owes it, never store it.
                    self.lg.emit_null_build(&row, &mut self.out);
                    i += 1;
                    continue;
                }
                match core.add(row, key) {
                    Ok(()) => i += 1,
                    Err(_) => {
                        // Switch to partitioned mode: move what is built so far into the partitions.
                        let mut p: Vec<SpillWriter> = (0..PARTS).map(|_| self.ctx.spill.create()).collect::<Result<_>>()?;
                        let built = std::mem::replace(&mut core, Core::new(&self.ctx));
                        let bw = self.lg.build_w();
                        for chunk in built.rows.chunks(1024) {
                            let cb = Batch::from_rows(chunk.to_vec(), bw);
                            self.lg.partition_batch(&cb, true, &mut p, 0)?;
                        }
                        drop(built);
                        let rest = b.slice(i, b.len);
                        self.lg.partition_batch(&rest, true, &mut p, 0)?;
                        parts = Some(p);
                        break;
                    }
                }
            }
        }
        match parts {
            None => Ok(St::Probing(core, ProbeSrc::Child(probe_in))),
            Some(mut bparts) => {
                drop(core);
                let mut probe_in = probe_in;
                let mut pparts: Vec<SpillWriter> = (0..PARTS).map(|_| self.ctx.spill.create()).collect::<Result<_>>()?;
                while let Some(b) = probe_in.next()? {
                    self.ctx.check_deadline()?;
                    self.lg.partition_batch(&b, false, &mut pparts, 0)?;
                }
                let mut queue = VecDeque::new();
                for (bw, pw) in bparts.drain(..).zip(pparts) {
                    self.spilled += bw.bytes + pw.bytes;
                    let build = if bw.rows > 0 { Some(bw.finish()?) } else { None };
                    let probe = if pw.rows > 0 { Some(pw.finish()?) } else { None };
                    queue.push_back(PartPair { build, probe, level: 1 });
                }
                Ok(St::Parts(queue, None))
            }
        }
    }

    /// Try to load the build run of a partition pair. On overflow the pair is split further.
    fn open_pair(&mut self, pair: PartPair, queue: &mut VecDeque<PartPair>) -> Result<Option<(Core, ProbeSrc)>> {
        let bw = self.lg.build_w();
        let mut core = Core::new(&self.ctx);
        if let Some(run) = &pair.build {
            let mut rd = run.reader()?;
            let mut pending: Vec<Row> = Vec::new();
            let mut overflow = false;
            // Rows owed by this partition are held back until it is known to fit (otherwise it is split and re-read).
            let mut tmp = OutBuf::new(self.out.cols.len(), usize::MAX);
            'load: loop {
                pending.clear();
                for _ in 0..1024 {
                    match rd.next_row()? {
                        Some(r) => pending.push(r),
                        None => break,
                    }
                }
                if pending.is_empty() {
                    break;
                }
                let b = Batch::from_rows(pending.clone(), bw);
                let kcols = self.lg.build_keys().iter().map(|e| eval_batch(e, &b)).collect::<Result<Vec<_>>>()?;
                for (i, row) in pending.drain(..).enumerate() {
                    let key = self.lg.key_of(&row, &kcols, i);
                    if key.is_none() {
                        self.lg.emit_null_build(&row, &mut tmp);
                        continue;
                    }
                    if core.add(row, key).is_err() {
                        overflow = true;
                        break 'load;
                    }
                }
            }
            if overflow {
                drop(core);
                if pair.level >= MAX_LEVEL {
                    return Err(Error::Resource("hash join build side does not fit in the memory limit even after repartitioning (heavy key skew)".into()));
                }
                let lvl = pair.level;
                let mut bparts: Vec<SpillWriter> = (0..PARTS).map(|_| self.ctx.spill.create()).collect::<Result<_>>()?;
                let mut rd = run.reader()?;
                loop {
                    let mut rows = Vec::new();
                    while rows.len() < 1024 {
                        match rd.next_row()? {
                            Some(r) => rows.push(r),
                            None => break,
                        }
                    }
                    if rows.is_empty() {
                        break;
                    }
                    self.lg.partition_batch(&Batch::from_rows(rows, bw), true, &mut bparts, lvl)?;
                }
                let mut pparts: Vec<SpillWriter> = (0..PARTS).map(|_| self.ctx.spill.create()).collect::<Result<_>>()?;
                if let Some(prun) = &pair.probe {
                    let mut src = ProbeSrc::Run(prun.reader()?, self.lg.probe_w());
                    while let Some(b) = src.next_batch(1024)? {
                        self.lg.partition_batch(&b, false, &mut pparts, lvl)?;
                    }
                }
                let mut subs = Vec::new();
                for (b, p) in bparts.into_iter().zip(pparts) {
                    self.spilled += b.bytes + p.bytes;
                    subs.push(PartPair { build: if b.rows > 0 { Some(b.finish()?) } else { None }, probe: if p.rows > 0 { Some(p.finish()?) } else { None }, level: lvl + 1 });
                }
                for s in subs.into_iter().rev() {
                    queue.push_front(s);
                }
                return Ok(None);
            }
            if let Some(b) = tmp.take() {
                self.out.push_batch(&b);
            }
        }
        // Open file handles stay valid after the run files are removed when `pair` drops.
        let probe = match &pair.probe {
            Some(run) => ProbeSrc::Run(run.reader()?, self.lg.probe_w()),
            None => ProbeSrc::Empty,
        };
        Ok(Some((core, probe)))
    }
}

impl Operator for HashJoinOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            if let Some(b) = self.ready.pop_front() {
                return Ok(Some(b));
            }
            self.ctx.check_deadline()?;
            match std::mem::replace(&mut self.state, St::Done) {
                St::Start => {
                    self.state = self.start()?;
                }
                St::Probing(mut core, mut src) => match src.next_batch(self.ctx.batch_size)? {
                    Some(b) => {
                        self.lg.probe_batch(&mut core, b, &mut self.out)?;
                        self.flush(false);
                        self.state = St::Probing(core, src);
                    }
                    None => {
                        self.lg.finish_core(&core, &mut self.out);
                        self.flush(true);
                        self.state = St::Done;
                    }
                },
                St::Parts(mut queue, cur) => match cur {
                    Some((mut core, mut src)) => match src.next_batch(self.ctx.batch_size)? {
                        Some(b) => {
                            self.lg.probe_batch(&mut core, b, &mut self.out)?;
                            self.flush(false);
                            self.state = St::Parts(queue, Some((core, src)));
                        }
                        None => {
                            self.lg.finish_core(&core, &mut self.out);
                            self.flush(true);
                            self.state = St::Parts(queue, None);
                        }
                    },
                    None => match queue.pop_front() {
                        None => self.state = St::Done,
                        Some(pair) => {
                            let opened = self.open_pair(pair, &mut queue)?;
                            self.state = St::Parts(queue, opened);
                        }
                    },
                },
                St::Done => {
                    self.flush(true);
                    return Ok(self.ready.pop_front());
                }
            }
        }
    }
    fn spilled(&self) -> u64 {
        self.spilled
    }
}

// ---------------------------------------------------------------------------------------
// Sort merge join
// ---------------------------------------------------------------------------------------

/// One sorted input of a merge join with a cursor over its current row.
struct Side {
    op: BoxOp,
    keys: Vec<Expr>,
    batch: Option<Batch>,
    kcols: Vec<Vec<Value>>,
    pos: usize,
    eof: bool,
}

impl Side {
    fn new(op: BoxOp, keys: Vec<Expr>) -> Side {
        Side { op, keys, batch: None, kcols: vec![], pos: 0, eof: false }
    }

    /// True when a current row is available.
    fn peek(&mut self) -> Result<bool> {
        loop {
            if let Some(b) = &self.batch
                && self.pos < b.len {
                    return Ok(true);
                }
            if self.eof {
                return Ok(false);
            }
            match self.op.next()? {
                None => {
                    self.eof = true;
                    self.batch = None;
                    return Ok(false);
                }
                Some(b) => {
                    self.kcols = self.keys.iter().map(|e| eval_batch(e, &b)).collect::<Result<Vec<_>>>()?;
                    self.batch = Some(b);
                    self.pos = 0;
                }
            }
        }
    }

    fn key(&self) -> Vec<Value> {
        self.kcols.iter().map(|c| c[self.pos].clone()).collect()
    }

    fn row(&self) -> Row {
        self.batch.as_ref().unwrap().row(self.pos)
    }

    fn advance(&mut self) {
        self.pos += 1;
    }
}

fn cmp_key_vals(a: &[Value], b: &[Value]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let o = x.total_cmp(y);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

pub struct MergeJoinOp {
    kind: JoinType,
    left: Side,
    right: Side,
    residual: Option<Expr>,
    lw: usize,
    rw: usize,
    ctx: Arc<ExecCtx>,
    out: OutBuf,
    ready: VecDeque<Batch>,
    finished: bool,
    res: Reservation,
}

impl MergeJoinOp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(left: BoxOp, right: BoxOp, kind: JoinType, keys: Vec<(Expr, Expr)>, residual: Option<Expr>, lw: usize, rw: usize, ctx: Arc<ExecCtx>) -> MergeJoinOp {
        let (kl, kr): (Vec<Expr>, Vec<Expr>) = keys.into_iter().unzip();
        let sort_keys = |ks: &[Expr]| -> Vec<SortKey> { ks.iter().map(|e| SortKey { expr: e.clone(), desc: false, nulls_first: true }).collect() };
        // The operator's budget is split among its two sorts and the buffer for a group of equal keys.
        let third = (ctx.mem.limit() / 3).max(super::MIN_OP_BUDGET);
        let ls: BoxOp = Box::new(SortOp::new(left, sort_keys(&kl), lw, ctx.with_budget(third)));
        let rs: BoxOp = Box::new(SortOp::new(right, sort_keys(&kr), rw, ctx.with_budget(third)));
        let out_w = if kind.left_only() { lw } else { lw + rw };
        let size = ctx.batch_size;
        let res = Reservation::new(&ctx.mem.child(third));
        MergeJoinOp { kind, left: Side::new(ls, kl), right: Side::new(rs, kr), residual, lw, rw, ctx, out: OutBuf::new(out_w, size), ready: VecDeque::new(), finished: false, res }
    }

    fn flush(&mut self) {
        if self.out.full()
            && let Some(b) = self.out.take() {
                self.ready.push_back(b);
            }
    }

    fn left_unmatched(&mut self, row: Row) {
        match self.kind {
            JoinType::Left | JoinType::Full => self.out.push_row(row.into_iter().chain(nulls(self.rw))),
            JoinType::Anti => self.out.push_row(row),
            _ => {}
        }
        self.flush();
    }

    fn right_unmatched(&mut self, row: Row) {
        if matches!(self.kind, JoinType::Right | JoinType::Full) {
            self.out.push_row(nulls(self.lw).chain(row));
        }
        self.flush();
    }

    fn step(&mut self) -> Result<()> {
        let (hl, hr) = (self.left.peek()?, self.right.peek()?);
        match (hl, hr) {
            (false, false) => {
                self.finished = true;
            }
            (true, false) => {
                let r = self.left.row();
                self.left.advance();
                self.left_unmatched(r);
            }
            (false, true) => {
                let r = self.right.row();
                self.right.advance();
                self.right_unmatched(r);
            }
            (true, true) => {
                let (lk, rk) = (self.left.key(), self.right.key());
                if lk.iter().any(|v| v.is_null()) {
                    let r = self.left.row();
                    self.left.advance();
                    self.left_unmatched(r);
                    return Ok(());
                }
                if rk.iter().any(|v| v.is_null()) {
                    let r = self.right.row();
                    self.right.advance();
                    self.right_unmatched(r);
                    return Ok(());
                }
                match cmp_key_vals(&lk, &rk) {
                    Ordering::Less => {
                        let r = self.left.row();
                        self.left.advance();
                        self.left_unmatched(r);
                    }
                    Ordering::Greater => {
                        let r = self.right.row();
                        self.right.advance();
                        self.right_unmatched(r);
                    }
                    Ordering::Equal => self.group(lk)?,
                }
            }
        }
        Ok(())
    }

    /// Join every left row with key `k` against every right row with the same key.
    fn group(&mut self, k: Vec<Value>) -> Result<()> {
        let mut lrows: Vec<Row> = Vec::new();
        let mut rrows: Vec<Row> = Vec::new();
        while self.left.peek()? && cmp_key_vals(&self.left.key(), &k) == Ordering::Equal {
            let r = self.left.row();
            self.res.grow(row_mem_size(&r), "merge join group of equal keys")?;
            lrows.push(r);
            self.left.advance();
        }
        while self.right.peek()? && cmp_key_vals(&self.right.key(), &k) == Ordering::Equal {
            let r = self.right.row();
            self.res.grow(row_mem_size(&r), "merge join group of equal keys")?;
            rrows.push(r);
            self.right.advance();
        }
        let mut lm = vec![false; lrows.len()];
        let mut rm = vec![false; rrows.len()];
        let emit_pairs = !self.kind.left_only();
        // Evaluate the residual (or accept every pair) one left row at a time.
        for (i, l) in lrows.iter().enumerate() {
            if self.kind.left_only() && lm[i] && self.residual.is_none() {
                continue;
            }
            match &self.residual {
                None => {
                    for (j, r) in rrows.iter().enumerate() {
                        lm[i] = true;
                        rm[j] = true;
                        if emit_pairs {
                            self.out.push_row(l.iter().chain(r.iter()).cloned());
                            self.flush();
                        }
                    }
                }
                Some(res) => {
                    let n = rrows.len();
                    let cols: Vec<Vec<Value>> = (0..self.lw).map(|c| vec![l[c].clone(); n]).chain((0..self.rw).map(|c| rrows.iter().map(|r| r[c].clone()).collect())).collect();
                    let comb = Batch::from_columns(cols, n);
                    for j in select_true(res, &comb)? {
                        lm[i] = true;
                        rm[j] = true;
                        if emit_pairs {
                            self.out.push_row(comb.row(j));
                            self.flush();
                        }
                    }
                }
            }
        }
        for (i, l) in lrows.into_iter().enumerate() {
            match self.kind {
                JoinType::Semi if lm[i] => self.out.push_row(l),
                JoinType::Anti if !lm[i] => self.out.push_row(l),
                JoinType::Left | JoinType::Full if !lm[i] => self.out.push_row(l.into_iter().chain(nulls(self.rw))),
                _ => {}
            }
            self.flush();
        }
        if matches!(self.kind, JoinType::Right | JoinType::Full) {
            for (j, r) in rrows.into_iter().enumerate() {
                if !rm[j] {
                    self.out.push_row(nulls(self.lw).chain(r));
                    self.flush();
                }
            }
        }
        self.res.shrink_all();
        Ok(())
    }
}

impl Operator for MergeJoinOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            if let Some(b) = self.ready.pop_front() {
                return Ok(Some(b));
            }
            if self.finished {
                return Ok(self.out.take());
            }
            self.ctx.check_deadline()?;
            self.step()?;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Nested loop join
// ---------------------------------------------------------------------------------------

enum RightStore {
    Mem(Vec<Batch>),
    Disk(SpillRun),
}

pub struct NestedLoopJoinOp {
    kind: JoinType,
    on: Option<Expr>,
    left: BoxOp,
    right: Option<BoxOp>,
    store: Option<RightStore>,
    rmatched: Vec<bool>,
    lw: usize,
    rw: usize,
    ctx: Arc<ExecCtx>,
    out: OutBuf,
    ready: VecDeque<Batch>,
    left_done: bool,
    tail_done: bool,
    spilled: u64,
    res: Reservation,
}

impl NestedLoopJoinOp {
    pub fn new(left: BoxOp, right: BoxOp, kind: JoinType, on: Option<Expr>, lw: usize, rw: usize, ctx: Arc<ExecCtx>) -> NestedLoopJoinOp {
        let out_w = if kind.left_only() { lw } else { lw + rw };
        let size = ctx.batch_size;
        let res = Reservation::new(&ctx.mem);
        NestedLoopJoinOp { kind, on, left, right: Some(right), store: None, rmatched: vec![], lw, rw, ctx, out: OutBuf::new(out_w, size), ready: VecDeque::new(), left_done: false, tail_done: false, spilled: 0, res }
    }

    fn load_right(&mut self) -> Result<()> {
        let mut inp = self.right.take().unwrap();
        let mut mem: Vec<Batch> = Vec::new();
        let mut disk: Option<SpillWriter> = None;
        let mut total = 0usize;
        while let Some(b) = inp.next()? {
            total += b.len;
            if let Some(w) = disk.as_mut() {
                for i in 0..b.len {
                    w.write_row(&b.row(i))?;
                }
                continue;
            }
            if !self.res.try_grow(b.mem_size()) {
                let mut w = self.ctx.spill.create()?;
                for old in mem.drain(..) {
                    for i in 0..old.len {
                        w.write_row(&old.row(i))?;
                    }
                }
                self.res.shrink_all();
                for i in 0..b.len {
                    w.write_row(&b.row(i))?;
                }
                disk = Some(w);
            } else {
                mem.push(b);
            }
        }
        self.store = Some(match disk {
            Some(w) => {
                self.spilled += w.bytes;
                RightStore::Disk(w.finish()?)
            }
            None => RightStore::Mem(mem),
        });
        if matches!(self.kind, JoinType::Right | JoinType::Full) {
            self.rmatched = vec![false; total];
        }
        Ok(())
    }

    /// Visit the right input in chunks, with the global index of the first row of each chunk.
    fn for_each_right(&self, f: &mut dyn FnMut(&Batch, usize) -> Result<()>) -> Result<()> {
        match self.store.as_ref().unwrap() {
            RightStore::Mem(bs) => {
                let mut base = 0;
                for b in bs {
                    f(b, base)?;
                    base += b.len;
                }
            }
            RightStore::Disk(run) => {
                let mut rd = run.reader()?;
                let mut base = 0;
                loop {
                    let mut rows = Vec::new();
                    while rows.len() < self.ctx.batch_size {
                        match rd.next_row()? {
                            Some(r) => rows.push(r),
                            None => break,
                        }
                    }
                    if rows.is_empty() {
                        break;
                    }
                    let b = Batch::from_rows(rows, self.rw);
                    f(&b, base)?;
                    base += b.len;
                }
            }
        }
        Ok(())
    }

    fn process_left(&mut self, lb: Batch) -> Result<()> {
        let l = lb.len;
        let mut lmatched = vec![false; l];
        let mut rmatched = std::mem::take(&mut self.rmatched);
        let mut produced: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
        let track_right = !rmatched.is_empty();
        let left_only = self.kind.left_only();
        let (lw, on) = (self.lw, self.on.clone());
        let deadline_ctx = self.ctx.clone();
        let mut emitted = OutBuf::new(self.out.cols.len(), usize::MAX);
        {
            let lb = &lb;
            let lmatched = &mut lmatched;
            let rmatched = &mut rmatched;
            let emitted = &mut emitted;
            let _ = &mut produced;
            self.for_each_right(&mut |chunk: &Batch, base: usize| {
                deadline_ctx.check_deadline()?;
                for i in 0..l {
                    if left_only && lmatched[i] {
                        continue;
                    }
                    let keep: Vec<usize> = match &on {
                        None => (0..chunk.len).collect(),
                        Some(pred) => {
                            let cols: Vec<Vec<Value>> = (0..lw).map(|c| vec![lb.cols[c][i].clone(); chunk.len]).chain(chunk.cols.iter().cloned()).collect();
                            select_true(pred, &Batch::from_columns(cols, chunk.len))?
                        }
                    };
                    if !keep.is_empty() {
                        lmatched[i] = true;
                    }
                    for &j in &keep {
                        if track_right {
                            rmatched[base + j] = true;
                        }
                        if !left_only {
                            emitted.push_row(lb.cols.iter().map(|c| c[i].clone()).chain(chunk.cols.iter().map(|c| c[j].clone())));
                        }
                    }
                }
                Ok(())
            })?;
        }
        self.rmatched = rmatched;
        if let Some(b) = emitted.take() {
            self.out.push_batch(&b);
        }
        #[allow(clippy::needless_range_loop)] // `i` also indexes the batch rows
        for i in 0..l {
            match self.kind {
                JoinType::Semi if lmatched[i] => self.out.push_row(lb.row(i)),
                JoinType::Anti if !lmatched[i] => self.out.push_row(lb.row(i)),
                JoinType::Left | JoinType::Full if !lmatched[i] => self.out.push_row(lb.row(i).into_iter().chain(nulls(self.rw))),
                _ => {}
            }
        }
        if self.out.n > 0
            && let Some(b) = self.out.take() {
                self.ready.push_back(b);
            }
        Ok(())
    }

    fn emit_unmatched_right(&mut self) -> Result<()> {
        if !matches!(self.kind, JoinType::Right | JoinType::Full) {
            return Ok(());
        }
        let rmatched = std::mem::take(&mut self.rmatched);
        let lw = self.lw;
        let mut out = OutBuf::new(self.out.cols.len(), usize::MAX);
        self.for_each_right(&mut |chunk: &Batch, base: usize| {
            for j in 0..chunk.len {
                if !rmatched[base + j] {
                    out.push_row(nulls(lw).chain(chunk.cols.iter().map(|c| c[j].clone())));
                }
            }
            Ok(())
        })?;
        if let Some(b) = out.take() {
            self.ready.push_back(b);
        }
        Ok(())
    }
}

impl Operator for NestedLoopJoinOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.store.is_none() {
            self.load_right()?;
        }
        loop {
            if let Some(b) = self.ready.pop_front() {
                return Ok(Some(b));
            }
            self.ctx.check_deadline()?;
            if !self.left_done {
                match self.left.next()? {
                    Some(b) => self.process_left(b)?,
                    None => self.left_done = true,
                }
                continue;
            }
            if !self.tail_done {
                self.tail_done = true;
                self.emit_unmatched_right()?;
                continue;
            }
            return Ok(None);
        }
    }
    fn spilled(&self) -> u64 {
        self.spilled
    }
}
