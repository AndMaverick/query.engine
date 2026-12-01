//! Row and index maintenance on top of the B+tree, plus statistics collection.

use super::btree::{self, Cursor, InsertMode};
use super::catalog::*;
use super::pager::{PageRead, WriteTx};
use crate::error::{Error, Result};
use crate::value::*;
use std::collections::HashMap;

/// Hard cap on rows examined by ANALYZE; larger tables are sampled.
pub const ANALYZE_SAMPLE: usize = 200_000;
pub const HIST_BUCKETS: usize = 32;
pub const MCV_SLOTS: usize = 8;

pub fn index_prefix(idx: &IndexDef, row: &[Value]) -> Vec<u8> {
    let mut k = Vec::new();
    for &c in &idx.columns {
        encode_key_value(&row[c], &mut k);
    }
    k
}

pub fn index_key(idx: &IndexDef, row: &[Value], rowid: i64) -> Vec<u8> {
    let mut k = index_prefix(idx, row);
    k.extend_from_slice(&encode_rowid(rowid));
    k
}

pub fn rowid_from_index_key(k: &[u8]) -> i64 {
    decode_rowid(&k[k.len() - 8..])
}

/// Validate NOT NULL constraints and coerce values to the declared column types.
pub fn coerce_row(def: &TableDef, row: &mut [Value]) -> Result<()> {
    for (i, c) in def.columns.iter().enumerate() {
        let v = &mut row[i];
        if v.is_null() {
            if c.not_null && def.rowid_alias != Some(i) {
                return Err(Error::Constraint(format!("NOT NULL constraint failed: {}.{}", def.name, c.name)));
            }
            continue;
        }
        let ok = match (v.data_type(), c.ty) {
            (a, b) if a == b => true,
            (DataType::Int, DataType::Real) => {
                *v = Value::Real(v.as_f64().unwrap());
                true
            }
            _ => false,
        };
        if !ok {
            return Err(Error::type_err(format!("cannot store {} in column {}.{} of type {}", v.data_type(), def.name, c.name, c.ty)));
        }
    }
    Ok(())
}

fn check_unique(tx: &WriteTx, def: &TableDef, idx: &IndexDef, row: &[Value]) -> Result<()> {
    if idx.unique && idx.columns.iter().all(|&c| !row[c].is_null()) && btree::has_prefix(tx, idx.root, &index_prefix(idx, row))? {
        let cols: Vec<&str> = idx.columns.iter().map(|&c| def.columns[c].name.as_str()).collect();
        return Err(Error::Constraint(format!("UNIQUE constraint failed: {}.{}", def.name, cols.join(", "))));
    }
    Ok(())
}

/// Insert a (coerced) row. Assigns a row id when the alias column is NULL. Returns the row id.
pub fn insert_row(tx: &WriteTx, def: &mut TableDef, mut row: Row) -> Result<i64> {
    let rowid = match def.rowid_alias {
        Some(a) => match row[a] {
            Value::Int(i) => i,
            _ => {
                let id = def.next_rowid;
                row[a] = Value::Int(id);
                id
            }
        },
        None => def.next_rowid,
    };
    for idx in &def.indexes {
        check_unique(tx, def, idx, &row)?;
    }
    let mut stored = row.clone();
    if let Some(a) = def.rowid_alias {
        stored[a] = Value::Null;
    }
    if !btree::insert(tx, def.root, &encode_rowid(rowid), &encode_row(&stored), InsertMode::IfAbsent)? {
        let col = def.rowid_alias.map(|a| def.columns[a].name.as_str()).unwrap_or("rowid");
        return Err(Error::Constraint(format!("PRIMARY KEY constraint failed: {}.{} = {}", def.name, col, rowid)));
    }
    for idx in &def.indexes {
        btree::insert(tx, idx.root, &index_key(idx, &row, rowid), &[], InsertMode::Upsert)?;
    }
    def.next_rowid = def.next_rowid.max(rowid.saturating_add(1));
    def.row_count += 1;
    Ok(rowid)
}

pub fn delete_row(tx: &WriteTx, def: &mut TableDef, rowid: i64, row: &[Value]) -> Result<()> {
    for idx in &def.indexes {
        btree::delete(tx, idx.root, &index_key(idx, row, rowid))?;
    }
    if !btree::delete(tx, def.root, &encode_rowid(rowid))? {
        return Err(Error::corrupt(format!("row {rowid} of {} vanished during delete", def.name)));
    }
    def.row_count = def.row_count.saturating_sub(1);
    Ok(())
}

pub fn update_row(tx: &WriteTx, def: &mut TableDef, rowid: i64, old: &[Value], new: Row) -> Result<i64> {
    let new_rowid = match def.rowid_alias {
        Some(a) => match new[a] {
            Value::Int(i) => i,
            _ => rowid,
        },
        None => rowid,
    };
    if new_rowid != rowid {
        delete_row(tx, def, rowid, old)?;
        return insert_row(tx, def, new);
    }
    for idx in &def.indexes {
        let changed = idx.columns.iter().any(|&c| old[c].total_cmp(&new[c]) != std::cmp::Ordering::Equal);
        if changed {
            btree::delete(tx, idx.root, &index_key(idx, old, rowid))?;
            check_unique(tx, def, idx, &new)?;
            btree::insert(tx, idx.root, &index_key(idx, &new, rowid), &[], InsertMode::Upsert)?;
        }
    }
    let mut stored = new;
    if let Some(a) = def.rowid_alias {
        stored[a] = Value::Null;
    }
    btree::insert(tx, def.root, &encode_rowid(rowid), &encode_row(&stored), InsertMode::Upsert)?;
    Ok(rowid)
}

/// Decode a table record into a row, re-attaching the row id alias value.
pub fn decode_table_row(def: &TableDef, rowid: i64, bytes: &[u8], wanted: Option<&[bool]>) -> Result<Row> {
    let mut row = decode_row(bytes, wanted)?;
    if row.len() != def.columns.len() {
        return Err(Error::corrupt(format!("row {rowid} of {} has {} columns, expected {}", def.name, row.len(), def.columns.len())));
    }
    if let Some(a) = def.rowid_alias {
        row[a] = Value::Int(rowid);
    }
    Ok(row)
}

pub fn get_row(view: &dyn PageRead, def: &TableDef, rowid: i64, wanted: Option<&[bool]>) -> Result<Option<Row>> {
    match btree::get(view, def.root, &encode_rowid(rowid))? {
        Some(b) => Ok(Some(decode_table_row(def, rowid, &b, wanted)?)),
        None => Ok(None),
    }
}

/// Cursor over table rows in row id order.
pub struct TableCursor<'a> {
    cur: Cursor<'a>,
    def: &'a TableDef,
    wanted: Option<Vec<bool>>,
}

impl<'a> TableCursor<'a> {
    pub fn open(view: impl Into<btree::View<'a>>, def: &'a TableDef, wanted: Option<Vec<bool>>, lo: Option<(i64, bool)>, hi: Option<(i64, bool)>) -> Result<TableCursor<'a>> {
        let enc = |b: Option<(i64, bool)>| b.map(|(k, i)| (encode_rowid(k).to_vec(), i));
        Ok(TableCursor { cur: btree::seek(view, def.root, enc(lo), enc(hi))?, def, wanted })
    }
    pub fn next_row(&mut self) -> Result<Option<(i64, Row)>> {
        match self.cur.next_entry()? {
            None => Ok(None),
            Some((k, v)) => {
                let id = decode_rowid(&k);
                Ok(Some((id, decode_table_row(self.def, id, &v, self.wanted.as_deref())?)))
            }
        }
    }
}

/// Populate a freshly created index from existing rows.
pub fn build_index(tx: &WriteTx, def: &TableDef, idx: &IndexDef) -> Result<()> {
    let mut seen: HashMap<Vec<u8>, ()> = HashMap::new();
    let mut cur = TableCursor::open(tx, def, None, None, None)?;
    let mut rows = Vec::new();
    while let Some(r) = cur.next_row()? {
        rows.push(r);
    }
    for (rowid, row) in rows {
        if idx.unique && idx.columns.iter().all(|&c| !row[c].is_null()) && seen.insert(index_prefix(idx, &row), ()).is_some() {
            let cols: Vec<&str> = idx.columns.iter().map(|&c| def.columns[c].name.as_str()).collect();
            return Err(Error::Constraint(format!("UNIQUE constraint failed: {}.{}", def.name, cols.join(", "))));
        }
        btree::insert(tx, idx.root, &index_key(idx, &row, rowid), &[], InsertMode::Upsert)?;
    }
    Ok(())
}

/// Compute column statistics (exact below `ANALYZE_SAMPLE` rows, sampled above).
pub fn analyze(view: &dyn PageRead, def: &TableDef) -> Result<TableStats> {
    let ncols = def.columns.len();
    let total = def.row_count.max(1);
    let mut cols: Vec<Vec<Value>> = vec![Vec::new(); ncols];
    let mut cur = TableCursor::open(view, def, None, None, None)?;
    let (mut seen, mut sampled, mut bytes) = (0u64, 0u64, 0u64);
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut sample_rows: Vec<Row> = Vec::new();
    while let Some((_, row)) = cur.next_row()? {
        seen += 1;
        bytes += row_mem_size(&row) as u64;
        if sample_rows.len() < ANALYZE_SAMPLE {
            sample_rows.push(row);
        } else {
            // Reservoir sampling with a fixed seed keeps ANALYZE deterministic.
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let j = (rng % seen) as usize;
            if j < ANALYZE_SAMPLE {
                sample_rows[j] = row;
            }
        }
    }
    for row in sample_rows {
        sampled += 1;
        for (i, v) in row.into_iter().enumerate() {
            cols[i].push(v);
        }
    }
    let scale = if sampled == 0 { 1.0 } else { seen as f64 / sampled as f64 };
    let mut out = Vec::with_capacity(ncols);
    for mut vals in cols {
        let nulls = vals.iter().filter(|v| v.is_null()).count() as u64;
        vals.retain(|v| !v.is_null());
        vals.sort_by(|a, b| a.total_cmp(b));
        let m = vals.len();
        // distinct counting over the sorted sample
        let (mut d, mut f1, mut run) = (0u64, 0u64, 0u64);
        let mut freq: Vec<(Value, u64)> = Vec::new();
        for i in 0..m {
            if i == 0 || vals[i].total_cmp(&vals[i - 1]) != std::cmp::Ordering::Equal {
                if i > 0 {
                    if run == 1 {
                        f1 += 1;
                    }
                    freq.push((vals[i - 1].clone(), run));
                }
                d += 1;
                run = 1;
            } else {
                run += 1;
            }
        }
        if m > 0 {
            if run == 1 {
                f1 += 1;
            }
            freq.push((vals[m - 1].clone(), run));
        }
        let ndv = if sampled == seen || m == 0 {
            d
        } else {
            // Haas-Stokes "Duj1" estimator for sampled data.
            let n = m as f64;
            let nn = seen as f64 * (m as f64 / sampled as f64);
            ((n * d as f64) / (n - f1 as f64 + f1 as f64 * n / nn)).round().max(d as f64) as u64
        };
        let mut hist = Vec::new();
        if m > 0 {
            let b = HIST_BUCKETS.min(m);
            for i in 0..=b {
                hist.push(vals[i * (m - 1) / b].clone());
            }
        }
        freq.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.total_cmp(&b.0)));
        let mcv = freq.into_iter().filter(|(_, c)| *c >= 2).take(MCV_SLOTS).map(|(v, c)| (v, (c as f64 * scale).round() as u64)).collect();
        out.push(ColStats { null_count: (nulls as f64 * scale).round() as u64, ndv: ndv.min(total).max(if m > 0 { 1 } else { 0 }), min: vals.first().cloned(), max: vals.last().cloned(), hist, mcv });
    }
    Ok(TableStats { rows: seen, sampled, avg_row_bytes: if seen == 0 { 0.0 } else { bytes as f64 / seen as f64 }, cols: out })
}
