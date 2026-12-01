//! Table scans: sequential, row id range and secondary index range scans.

use super::{BoxOp, ExecCtx, Operator};
use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::plan::eval::select_true;
use crate::plan::expr::*;
use crate::plan::physical::IndexBounds;
use crate::storage::btree::{self, Cursor, View};
use crate::storage::catalog::TableDef;
use crate::storage::table::{decode_table_row, rowid_from_index_key};
use crate::value::*;
use std::sync::Arc;

/// Columns that must be decoded: the projection plus everything the filters read.
struct Needed {
    /// Table column indexes, ascending.
    cols: Vec<usize>,
    wanted: Vec<bool>,
    /// Table column index -> position among `cols`.
    local: Vec<usize>,
}

impl Needed {
    fn new(def: &TableDef, projection: &[usize], filters: &[Expr]) -> Needed {
        let n = def.columns.len();
        let mut wanted = vec![false; n];
        for &c in projection {
            wanted[c] = true;
        }
        for f in filters {
            for c in f.columns() {
                wanted[c] = true;
            }
        }
        let cols: Vec<usize> = (0..n).filter(|&i| wanted[i]).collect();
        let mut local = vec![usize::MAX; n];
        for (k, &c) in cols.iter().enumerate() {
            local[c] = k;
        }
        Needed { cols, wanted, local }
    }
}

enum Source {
    Table(Cursor<'static>),
    Index(Cursor<'static>),
}

struct ScanOp {
    ctx: Arc<ExecCtx>,
    def: Arc<TableDef>,
    src: Source,
    need: Needed,
    filter: Option<Expr>,
    /// Positions (among the needed columns) of the output columns.
    out: Vec<usize>,
    rowid: bool,
    done: bool,
}

pub fn table_scan(ctx: &Arc<ExecCtx>, def: &Arc<TableDef>, projection: &[usize], filters: &[Expr], rowid: bool, lo: Option<Option<(i64, bool)>>, hi: Option<Option<(i64, bool)>>) -> Result<BoxOp> {
    let enc = |b: Option<(i64, bool)>| b.map(|(k, i)| (encode_rowid(k).to_vec(), i));
    let cur = btree::seek(View::Shared(ctx.view.clone()), def.root, enc(lo.flatten()), enc(hi.flatten()))?;
    Ok(Box::new(ScanOp::new(ctx, def, Source::Table(cur), projection, filters, rowid)))
}

/// Smallest key greater than every key that starts with `p`, or `None` when no such key exists.
pub fn prefix_successor(p: &[u8]) -> Option<Vec<u8>> {
    let mut v = p.to_vec();
    while let Some(&last) = v.last() {
        if last == 0xFF {
            v.pop();
        } else {
            *v.last_mut().unwrap() += 1;
            return Some(v);
        }
    }
    None
}

pub fn index_scan(ctx: &Arc<ExecCtx>, def: &Arc<TableDef>, index: usize, bounds: &IndexBounds, projection: &[usize], filters: &[Expr], rowid: bool) -> Result<BoxOp> {
    let idx = &def.indexes[index];
    let mut prefix = Vec::new();
    for v in &bounds.eq {
        encode_key_value(v, &mut prefix);
    }
    let with = |v: &Value| {
        let mut k = prefix.clone();
        encode_key_value(v, &mut k);
        k
    };
    // Lower bound.
    let lo: Option<(Vec<u8>, bool)> = match &bounds.lo {
        Some((v, true)) => Some((with(v), true)),
        Some((v, false)) => prefix_successor(&with(v)).map(|k| (k, true)),
        None if !prefix.is_empty() => Some((prefix.clone(), true)),
        None => None,
    };
    // Upper bound (exclusive unless noted).
    let hi: Option<(Vec<u8>, bool)> = match &bounds.hi {
        Some((v, true)) => prefix_successor(&with(v)).map(|k| (k, false)),
        Some((v, false)) => Some((with(v), false)),
        None if !prefix.is_empty() => prefix_successor(&prefix).map(|k| (k, false)),
        None => None,
    };
    // An exclusive lower bound with no successor means the range is empty.
    if matches!(&bounds.lo, Some((_, false))) && lo.is_none() {
        return Ok(Box::new(super::misc::EmptyOp));
    }
    let _ = idx;
    let cur = btree::seek(View::Shared(ctx.view.clone()), idx.root, lo, hi)?;
    Ok(Box::new(ScanOp::new(ctx, def, Source::Index(cur), projection, filters, rowid)))
}

impl ScanOp {
    fn new(ctx: &Arc<ExecCtx>, def: &Arc<TableDef>, src: Source, projection: &[usize], filters: &[Expr], rowid: bool) -> ScanOp {
        let need = Needed::new(def, projection, filters);
        let local = need.local.clone();
        let remap = move |i: usize| local[i];
        let filter = crate::plan::expr::and_all(filters.iter().cloned().map(|f| f.remap(&remap)).collect());
        let out = projection.iter().map(|&c| need.local[c]).collect();
        ScanOp { ctx: ctx.clone(), def: def.clone(), src, need, filter, out, rowid, done: false }
    }

    fn read_row(&mut self) -> Result<Option<(i64, Row)>> {
        match &mut self.src {
            Source::Table(c) => match c.next_entry()? {
                None => Ok(None),
                Some((k, v)) => {
                    let id = decode_rowid(&k);
                    Ok(Some((id, decode_table_row(&self.def, id, &v, Some(&self.need.wanted))?)))
                }
            },
            Source::Index(c) => match c.next_key()? {
                None => Ok(None),
                Some(k) => {
                    let id = rowid_from_index_key(&k);
                    match btree::get(&*self.ctx.view, self.def.root, &encode_rowid(id))? {
                        Some(v) => Ok(Some((id, decode_table_row(&self.def, id, &v, Some(&self.need.wanted))?))),
                        None => Err(Error::corrupt(format!("index entry points to missing row {id} of {}", self.def.name))),
                    }
                }
            },
        }
    }
}

impl Operator for ScanOp {
    fn next(&mut self) -> Result<Option<Batch>> {
        while !self.done {
            self.ctx.check_deadline()?;
            let nl = self.need.cols.len();
            let mut cols: Vec<Vec<Value>> = vec![Vec::with_capacity(self.ctx.batch_size); nl];
            let mut ids: Vec<Value> = Vec::new();
            let mut n = 0;
            while n < self.ctx.batch_size {
                match self.read_row()? {
                    None => {
                        self.done = true;
                        break;
                    }
                    Some((id, mut row)) => {
                        for (k, &c) in self.need.cols.iter().enumerate() {
                            cols[k].push(std::mem::replace(&mut row[c], Value::Null));
                        }
                        if self.rowid {
                            ids.push(Value::Int(id));
                        }
                        n += 1;
                    }
                }
            }
            if n == 0 {
                continue;
            }
            let mut b = Batch::from_columns(cols, n);
            let mut ids = ids;
            if let Some(f) = &self.filter {
                let keep = select_true(f, &b)?;
                if keep.len() != n {
                    b = b.select(&keep);
                    if self.rowid {
                        ids = keep.iter().map(|&i| ids[i].clone()).collect();
                    }
                }
            }
            if b.len == 0 {
                continue;
            }
            let len = b.len;
            let mut out: Vec<Vec<Value>> = Vec::with_capacity(self.out.len() + 1);
            // Move each needed column out once; clone only when a column is projected twice.
            let mut taken: Vec<Option<Vec<Value>>> = b.cols.into_iter().map(Some).collect();
            let mut uses = vec![0usize; taken.len()];
            for &o in &self.out {
                uses[o] += 1;
            }
            for &o in &self.out {
                uses[o] -= 1;
                if uses[o] == 0 {
                    out.push(taken[o].take().unwrap());
                } else {
                    out.push(taken[o].as_ref().unwrap().clone());
                }
            }
            if self.rowid {
                out.push(ids);
            }
            return Ok(Some(Batch::from_columns(out, len)));
        }
        Ok(None)
    }
}
