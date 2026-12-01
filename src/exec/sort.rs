//! External merge sort and bounded top-N.

use super::memory::*;
use super::{BoxOp, ExecCtx, Operator};
use crate::batch::Batch;
use crate::error::Result;
use crate::plan::eval::eval_batch;
use crate::plan::logical::SortKey;
use crate::value::*;
use std::cmp::Ordering;
use std::sync::Arc;

/// Maximum number of runs merged at once.
const FANIN: usize = 16;

pub fn cmp_keys(keys: &[SortKey], a: &[Value], b: &[Value]) -> Ordering {
    for (i, k) in keys.iter().enumerate() {
        let (x, y) = (&a[i], &b[i]);
        let o = match (x.is_null(), y.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if k.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, true) => {
                if k.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            _ => {
                let o = x.total_cmp(y);
                if k.desc { o.reverse() } else { o }
            }
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Rows are stored as `keys ++ columns` so runs can be merged without re-evaluating the keys.
pub struct Sorter {
    keys: Vec<SortKey>,
    nk: usize,
    ctx: Arc<ExecCtx>,
    buf: Vec<Row>,
    res: Reservation,
    runs: Vec<SpillRun>,
    spilled: u64,
}

impl Sorter {
    pub fn new(keys: Vec<SortKey>, ctx: Arc<ExecCtx>) -> Sorter {
        let res = Reservation::new(&ctx.mem);
        Sorter { nk: keys.len(), keys, ctx, buf: Vec::new(), res, runs: Vec::new(), spilled: 0 }
    }

    pub fn spilled_bytes(&self) -> u64 {
        self.spilled
    }

    pub fn push_batch(&mut self, b: Batch) -> Result<()> {
        let kc = self.keys.iter().map(|k| eval_batch(&k.expr, &b)).collect::<Result<Vec<_>>>()?;
        let n = b.len;
        let mut kit: Vec<_> = kc.into_iter().map(|c| c.into_iter()).collect();
        let mut cit: Vec<_> = b.cols.into_iter().map(|c| c.into_iter()).collect();
        for _ in 0..n {
            let mut row: Row = Vec::with_capacity(self.nk + cit.len());
            for it in kit.iter_mut() {
                row.push(it.next().unwrap());
            }
            for it in cit.iter_mut() {
                row.push(it.next().unwrap());
            }
            let sz = row_mem_size(&row);
            if !self.res.try_grow(sz) {
                self.spill_buffer()?;
                if !self.res.try_grow(sz) {
                    // A single row larger than the whole budget still has to be held.
                    self.res.force_grow(sz);
                }
            }
            self.buf.push(row);
        }
        self.ctx.check_deadline()?;
        Ok(())
    }

    fn sort_buf(&mut self) {
        let keys = &self.keys;
        let nk = self.nk;
        self.buf.sort_by(|a, b| cmp_keys(keys, &a[..nk], &b[..nk]));
    }

    fn spill_buffer(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.sort_buf();
        let mut w = self.ctx.spill.create()?;
        for r in self.buf.drain(..) {
            w.write_row(&r)?;
        }
        self.spilled += w.bytes;
        self.runs.push(w.finish()?);
        self.res.shrink_all();
        Ok(())
    }

    /// Finish and return the sorted stream.
    pub fn finish(mut self) -> Result<SortedRows> {
        if self.runs.is_empty() {
            self.sort_buf();
            let rows = std::mem::take(&mut self.buf);
            return Ok(SortedRows { nk: self.nk, src: SortedSrc::Mem(rows.into_iter()), _res: Some(self.res), spilled: self.spilled });
        }
        self.spill_buffer()?;
        // Reduce the number of runs with intermediate merge passes.
        while self.runs.len() > FANIN {
            let batch: Vec<SpillRun> = self.runs.drain(..FANIN).collect();
            let mut m = Merger::open(&self.keys, self.nk, &batch)?;
            let mut w = self.ctx.spill.create()?;
            while let Some(r) = m.next_row()? {
                w.write_row(&r)?;
            }
            self.spilled += w.bytes;
            self.runs.push(w.finish()?);
        }
        let m = Merger::open(&self.keys, self.nk, &self.runs)?;
        Ok(SortedRows { nk: self.nk, src: SortedSrc::Merge(m, std::mem::take(&mut self.runs)), _res: None, spilled: self.spilled })
    }
}

struct Merger {
    keys: Vec<SortKey>,
    nk: usize,
    readers: Vec<SpillReader>,
    heads: Vec<Option<Row>>,
}

impl Merger {
    fn open(keys: &[SortKey], nk: usize, runs: &[SpillRun]) -> Result<Merger> {
        let mut readers = Vec::new();
        let mut heads = Vec::new();
        for r in runs {
            let mut rd = r.reader()?;
            heads.push(rd.next_row()?);
            readers.push(rd);
        }
        Ok(Merger { keys: keys.to_vec(), nk, readers, heads })
    }

    fn next_row(&mut self) -> Result<Option<Row>> {
        let mut best: Option<usize> = None;
        for (i, h) in self.heads.iter().enumerate() {
            if let Some(r) = h {
                best = match best {
                    None => Some(i),
                    Some(b) => {
                        let br = self.heads[b].as_ref().unwrap();
                        if cmp_keys(&self.keys, &r[..self.nk], &br[..self.nk]) == Ordering::Less { Some(i) } else { Some(b) }
                    }
                };
            }
        }
        match best {
            None => Ok(None),
            Some(i) => {
                let out = self.heads[i].take();
                self.heads[i] = self.readers[i].next_row()?;
                Ok(out)
            }
        }
    }
}

enum SortedSrc {
    Mem(std::vec::IntoIter<Row>),
    /// The runs are kept alive so their files are not removed while merging.
    Merge(Merger, #[allow(dead_code)] Vec<SpillRun>),
}

pub struct SortedRows {
    nk: usize,
    src: SortedSrc,
    _res: Option<Reservation>,
    pub spilled: u64,
}

impl SortedRows {
    /// Next row without its sort keys.
    pub fn next_row(&mut self) -> Result<Option<Row>> {
        let r = match &mut self.src {
            SortedSrc::Mem(it) => it.next(),
            SortedSrc::Merge(m, _) => m.next_row()?,
        };
        Ok(r.map(|mut r| {
            r.drain(..self.nk);
            r
        }))
    }
}

pub struct SortOp {
    input: Option<BoxOp>,
    sorter: Option<Sorter>,
    out: Option<SortedRows>,
    ncols: usize,
    size: usize,
    spilled: u64,
}

impl SortOp {
    pub fn new(input: BoxOp, keys: Vec<SortKey>, ncols: usize, ctx: Arc<ExecCtx>) -> SortOp {
        let size = ctx.batch_size;
        SortOp { input: Some(input), sorter: Some(Sorter::new(keys, ctx)), out: None, ncols, size, spilled: 0 }
    }
}

impl Operator for SortOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.out.is_none() {
            let mut inp = self.input.take().expect("sort input");
            let mut s = self.sorter.take().unwrap();
            while let Some(b) = inp.next()? {
                s.push_batch(b)?;
            }
            let o = s.finish()?;
            self.spilled = o.spilled;
            self.out = Some(o);
        }
        let o = self.out.as_mut().unwrap();
        let mut rows = Vec::with_capacity(self.size);
        while rows.len() < self.size {
            match o.next_row()? {
                Some(r) => rows.push(r),
                None => break,
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Batch::from_rows(rows, self.ncols)))
    }
    fn spilled(&self) -> u64 {
        self.spilled
    }
}

/// Keeps only the best `limit + offset` rows; memory use is bounded by that count.
pub struct TopNOp {
    input: Option<BoxOp>,
    keys: Vec<SortKey>,
    keep: usize,
    offset: usize,
    limit: usize,
    ncols: usize,
    out: Option<std::vec::IntoIter<Row>>,
}

impl TopNOp {
    pub fn new(input: BoxOp, keys: Vec<SortKey>, limit: u64, offset: u64, ncols: usize) -> TopNOp {
        let keep = (limit as usize).saturating_add(offset as usize);
        TopNOp { input: Some(input), keys, keep, offset: offset as usize, limit: limit as usize, ncols, out: None }
    }
}

impl Operator for TopNOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.out.is_none() {
            let nk = self.keys.len();
            let mut buf: Vec<Row> = Vec::new();
            let mut inp = self.input.take().unwrap();
            if self.keep > 0 {
                while let Some(b) = inp.next()? {
                    let kc = self.keys.iter().map(|k| eval_batch(&k.expr, &b)).collect::<Result<Vec<_>>>()?;
                    for i in 0..b.len {
                        let mut row: Row = kc.iter().map(|c| c[i].clone()).collect();
                        row.extend(b.cols.iter().map(|c| c[i].clone()));
                        buf.push(row);
                    }
                    if buf.len() >= 2 * self.keep.max(64) {
                        let keys = &self.keys;
                        buf.sort_by(|a, c| cmp_keys(keys, &a[..nk], &c[..nk]));
                        buf.truncate(self.keep);
                    }
                }
            }
            let keys = &self.keys;
            buf.sort_by(|a, c| cmp_keys(keys, &a[..nk], &c[..nk]));
            let rows: Vec<Row> = buf
                .into_iter()
                .skip(self.offset)
                .take(self.limit)
                .map(|mut r| {
                    r.drain(..nk);
                    r
                })
                .collect();
            self.out = Some(rows.into_iter());
        }
        let it = self.out.as_mut().unwrap();
        let rows: Vec<Row> = it.take(1024).collect();
        if rows.is_empty() { Ok(None) } else { Ok(Some(Batch::from_rows(rows, self.ncols))) }
    }
}
