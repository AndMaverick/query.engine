//! Column-major batch of rows, the unit of data flow between operators.

use crate::value::*;

pub const DEFAULT_BATCH: usize = 1024;

#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub cols: Vec<Vec<Value>>,
    pub len: usize,
}

impl Batch {
    pub fn empty(ncols: usize) -> Batch {
        Batch { cols: vec![Vec::new(); ncols], len: 0 }
    }
    pub fn from_rows(rows: Vec<Row>, ncols: usize) -> Batch {
        let len = rows.len();
        let mut cols: Vec<Vec<Value>> = (0..ncols).map(|_| Vec::with_capacity(len)).collect();
        for r in rows {
            debug_assert_eq!(r.len(), ncols);
            for (c, v) in cols.iter_mut().zip(r) {
                c.push(v);
            }
        }
        Batch { cols, len }
    }
    pub fn from_columns(cols: Vec<Vec<Value>>, len: usize) -> Batch {
        debug_assert!(cols.iter().all(|c| c.len() == len));
        Batch { cols, len }
    }
    pub fn ncols(&self) -> usize {
        self.cols.len()
    }
    pub fn row(&self, i: usize) -> Row {
        self.cols.iter().map(|c| c[i].clone()).collect()
    }
    pub fn push_row(&mut self, row: Row) {
        for (c, v) in self.cols.iter_mut().zip(row) {
            c.push(v);
        }
        self.len += 1;
    }
    pub fn select(&self, idx: &[usize]) -> Batch {
        Batch { cols: self.cols.iter().map(|c| idx.iter().map(|&i| c[i].clone()).collect()).collect(), len: idx.len() }
    }
    pub fn into_rows(self) -> Vec<Row> {
        let n = self.len;
        let mut it: Vec<_> = self.cols.into_iter().map(|c| c.into_iter()).collect();
        (0..n).map(|_| it.iter_mut().map(|c| c.next().unwrap()).collect()).collect()
    }
    pub fn mem_size(&self) -> usize {
        self.cols.iter().map(|c| c.iter().map(|v| v.mem_size()).sum::<usize>()).sum()
    }
    pub fn slice(&self, from: usize, to: usize) -> Batch {
        Batch { cols: self.cols.iter().map(|c| c[from..to].to_vec()).collect(), len: to - from }
    }
}
