//! Simple streaming operators: values, filter, projection, limit.

use super::{BoxOp, Operator};
use crate::batch::Batch;
use crate::error::Result;
use crate::plan::eval::{eval, eval_batch, select_true};
use crate::plan::expr::*;

pub struct EmptyOp;
impl Operator for EmptyOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        Ok(None)
    }
}

pub struct ValuesOp {
    rows: std::vec::IntoIter<Vec<Expr>>,
    ncols: usize,
    size: usize,
}

impl ValuesOp {
    pub fn new(rows: Vec<Vec<Expr>>, ncols: usize, size: usize) -> ValuesOp {
        ValuesOp { rows: rows.into_iter(), ncols, size }
    }
}

impl Operator for ValuesOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        let mut b = Batch::empty(self.ncols);
        while b.len < self.size {
            let Some(r) = self.rows.next() else { break };
            let vals = r.iter().map(|e| eval(e, &[])).collect::<Result<Vec<_>>>()?;
            b.push_row(vals);
        }
        Ok(if b.len == 0 { None } else { Some(b) })
    }
}

pub struct FilterOp {
    pub input: BoxOp,
    pub pred: Expr,
}

impl Operator for FilterOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        while let Some(b) = self.input.next()? {
            let keep = select_true(&self.pred, &b)?;
            if keep.len() == b.len {
                return Ok(Some(b));
            }
            if !keep.is_empty() {
                return Ok(Some(b.select(&keep)));
            }
        }
        Ok(None)
    }
    fn spilled(&self) -> u64 {
        0
    }
}

pub struct ProjectOp {
    pub input: BoxOp,
    pub exprs: Vec<Expr>,
}

impl Operator for ProjectOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        let Some(b) = self.input.next()? else { return Ok(None) };
        let cols = self.exprs.iter().map(|e| eval_batch(e, &b)).collect::<Result<Vec<_>>>()?;
        Ok(Some(Batch::from_columns(cols, b.len)))
    }
}

pub struct LimitOp {
    input: BoxOp,
    limit: Option<u64>,
    skip: u64,
    emitted: u64,
}

impl LimitOp {
    pub fn new(input: BoxOp, limit: Option<u64>, offset: u64) -> LimitOp {
        LimitOp { input, limit, skip: offset, emitted: 0 }
    }
}

impl Operator for LimitOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            if let Some(l) = self.limit {
                if self.emitted >= l {
                    return Ok(None);
                }
            }
            let Some(mut b) = self.input.next()? else { return Ok(None) };
            if self.skip > 0 {
                if (b.len as u64) <= self.skip {
                    self.skip -= b.len as u64;
                    continue;
                }
                b = b.slice(self.skip as usize, b.len);
                self.skip = 0;
            }
            if let Some(l) = self.limit {
                let room = l - self.emitted;
                if (b.len as u64) > room {
                    b = b.slice(0, room as usize);
                }
            }
            self.emitted += b.len as u64;
            if b.len > 0 {
                return Ok(Some(b));
            }
        }
    }
}
