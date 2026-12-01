//! Persistent catalog: table, index and statistics definitions.
//!
//! One catalog B+tree (rooted at the database header's `catalog_root`) maps a table
//! name to its serialised definition, which embeds its indexes and statistics.

use super::btree::{self, InsertMode};
use super::page::PageId;
use super::pager::{PageRead, WriteTx};
use crate::error::{Error, Result};
use crate::value::*;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnMeta {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub default: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexDef {
    pub name: String,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub root: PageId,
    /// Created implicitly by a PRIMARY KEY or UNIQUE constraint.
    pub implicit: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ColStats {
    pub null_count: u64,
    pub ndv: u64,
    pub min: Option<Value>,
    pub max: Option<Value>,
    /// Equi-depth histogram boundaries over non-null values (buckets + 1 entries).
    pub hist: Vec<Value>,
    /// Most common values with their frequency in the analysed sample.
    pub mcv: Vec<(Value, u64)>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct TableStats {
    /// Row count when ANALYZE ran.
    pub rows: u64,
    pub sampled: u64,
    pub avg_row_bytes: f64,
    pub cols: Vec<ColStats>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableDef {
    pub name: String,
    pub columns: Vec<ColumnMeta>,
    /// INTEGER PRIMARY KEY column that aliases the row id.
    pub rowid_alias: Option<usize>,
    pub root: PageId,
    pub next_rowid: i64,
    pub row_count: u64,
    pub indexes: Vec<IndexDef>,
    pub stats: Option<TableStats>,
}

impl TableDef {
    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Arc<TableDef>>,
}

impl Catalog {
    pub fn table(&self, name: &str) -> Result<&Arc<TableDef>> {
        self.tables.get(name).ok_or_else(|| Error::Catalog(format!("no such table: {name}")))
    }
    pub fn find_index(&self, name: &str) -> Option<(&Arc<TableDef>, usize)> {
        self.tables.values().find_map(|t| t.indexes.iter().position(|i| i.name == name).map(|i| (t, i)))
    }
    pub fn load(view: &dyn PageRead, root: PageId) -> Result<Catalog> {
        let mut c = btree::seek(view, root, None, None)?;
        let mut cat = Catalog::default();
        while let Some((_, v)) = c.next_entry()? {
            let t = decode_table(&v)?;
            cat.tables.insert(t.name.clone(), Arc::new(t));
        }
        Ok(cat)
    }
}

pub fn save_table(tx: &WriteTx, root: PageId, t: &TableDef) -> Result<()> {
    btree::insert(tx, root, t.name.as_bytes(), &encode_table(t), InsertMode::Upsert)?;
    Ok(())
}

pub fn remove_table(tx: &WriteTx, root: PageId, name: &str) -> Result<()> {
    btree::delete(tx, root, name.as_bytes())?;
    Ok(())
}

// ------------------------------------------------------------ serialisation

struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v)
    }
    fn u64(&mut self, v: u64) {
        put_varint(&mut self.0, v)
    }
    fn f64(&mut self, v: f64) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn str(&mut self, s: &str) {
        put_varint(&mut self.0, s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn vals(&mut self, v: &[Value]) {
        let e = encode_row(v);
        put_varint(&mut self.0, e.len() as u64);
        self.0.extend_from_slice(&e);
    }
}
struct R<'a>(&'a [u8], usize);
impl R<'_> {
    fn u8(&mut self) -> Result<u8> {
        let v = *self.0.get(self.1).ok_or_else(|| Error::corrupt("truncated catalog entry"))?;
        self.1 += 1;
        Ok(v)
    }
    fn u64(&mut self) -> Result<u64> {
        get_varint(self.0, &mut self.1)
    }
    fn f64(&mut self) -> Result<f64> {
        let b = self.0.get(self.1..self.1 + 8).ok_or_else(|| Error::corrupt("truncated catalog entry"))?;
        self.1 += 8;
        Ok(f64::from_le_bytes(b.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<&[u8]> {
        let n = self.u64()? as usize;
        let b = self.0.get(self.1..self.1 + n).ok_or_else(|| Error::corrupt("truncated catalog entry"))?;
        self.1 += n;
        Ok(b)
    }
    fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| Error::corrupt("invalid utf8 in catalog"))
    }
    fn vals(&mut self) -> Result<Vec<Value>> {
        decode_row(self.bytes()?, None)
    }
}

pub fn encode_table(t: &TableDef) -> Vec<u8> {
    let mut w = W(Vec::new());
    w.str(&t.name);
    w.u64(t.root as u64);
    w.u64(zz(t.next_rowid));
    w.u64(t.row_count);
    w.u64(t.rowid_alias.map(|i| i as u64 + 1).unwrap_or(0));
    w.u64(t.columns.len() as u64);
    for c in &t.columns {
        w.str(&c.name);
        w.u8(c.ty.tag());
        w.u8(c.not_null as u8);
        w.vals(std::slice::from_ref(&c.default));
    }
    w.u64(t.indexes.len() as u64);
    for i in &t.indexes {
        w.str(&i.name);
        w.u64(i.columns.len() as u64);
        for &c in &i.columns {
            w.u64(c as u64);
        }
        w.u8(i.unique as u8);
        w.u64(i.root as u64);
        w.u8(i.implicit as u8);
    }
    match &t.stats {
        None => w.u8(0),
        Some(s) => {
            w.u8(1);
            w.u64(s.rows);
            w.u64(s.sampled);
            w.f64(s.avg_row_bytes);
            w.u64(s.cols.len() as u64);
            for c in &s.cols {
                w.u64(c.null_count);
                w.u64(c.ndv);
                w.vals(&[c.min.clone().unwrap_or(Value::Null), c.max.clone().unwrap_or(Value::Null)]);
                w.u8(c.min.is_some() as u8);
                w.vals(&c.hist);
                let (vs, cs): (Vec<Value>, Vec<u64>) = c.mcv.iter().cloned().unzip();
                w.vals(&vs);
                for n in cs {
                    w.u64(n);
                }
            }
        }
    }
    w.0
}

fn zz(i: i64) -> u64 {
    ((i << 1) ^ (i >> 63)) as u64
}
fn unzz(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

pub fn decode_table(b: &[u8]) -> Result<TableDef> {
    let mut r = R(b, 0);
    let name = r.str()?;
    let root = r.u64()? as u32;
    let next_rowid = unzz(r.u64()?);
    let row_count = r.u64()?;
    let alias = r.u64()?;
    let ncols = r.u64()? as usize;
    let mut columns = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let name = r.str()?;
        let ty = DataType::from_tag(r.u8()?)?;
        let not_null = r.u8()? != 0;
        let default = r.vals()?.into_iter().next().unwrap_or(Value::Null);
        columns.push(ColumnMeta { name, ty, not_null, default });
    }
    let nidx = r.u64()? as usize;
    let mut indexes = Vec::with_capacity(nidx);
    for _ in 0..nidx {
        let name = r.str()?;
        let nc = r.u64()? as usize;
        let cols = (0..nc).map(|_| r.u64().map(|v| v as usize)).collect::<Result<Vec<_>>>()?;
        let unique = r.u8()? != 0;
        let root = r.u64()? as u32;
        let implicit = r.u8()? != 0;
        indexes.push(IndexDef { name, columns: cols, unique, root, implicit });
    }
    let stats = if r.u8()? == 0 {
        None
    } else {
        let rows = r.u64()?;
        let sampled = r.u64()?;
        let avg_row_bytes = r.f64()?;
        let nc = r.u64()? as usize;
        let mut cols = Vec::with_capacity(nc);
        for _ in 0..nc {
            let null_count = r.u64()?;
            let ndv = r.u64()?;
            let mm = r.vals()?;
            let has = r.u8()? != 0;
            let hist = r.vals()?;
            let vs = r.vals()?;
            let mcv = vs.into_iter().map(|v| r.u64().map(|c| (v, c))).collect::<Result<Vec<_>>>()?;
            let (min, max) = if has && mm.len() == 2 { (Some(mm[0].clone()), Some(mm[1].clone())) } else { (None, None) };
            cols.push(ColStats { null_count, ndv, min, max, hist, mcv });
        }
        Some(TableStats { rows, sampled, avg_row_bytes, cols })
    };
    let rowid_alias = if alias == 0 { None } else { Some(alias as usize - 1) };
    Ok(TableDef { name, columns, rowid_alias, root, next_rowid, row_count, indexes, stats })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_definition_roundtrips() {
        let t = TableDef {
            name: "t".into(),
            columns: vec![
                ColumnMeta { name: "id".into(), ty: DataType::Int, not_null: true, default: Value::Null },
                ColumnMeta { name: "s".into(), ty: DataType::Text, not_null: false, default: Value::text("d") },
            ],
            rowid_alias: Some(0),
            root: 7,
            next_rowid: -5,
            row_count: 99,
            indexes: vec![IndexDef { name: "i".into(), columns: vec![1, 0], unique: true, root: 9, implicit: false }],
            stats: Some(TableStats {
                rows: 10,
                sampled: 10,
                avg_row_bytes: 12.5,
                cols: vec![ColStats { null_count: 1, ndv: 3, min: Some(Value::Int(1)), max: Some(Value::Int(9)), hist: vec![Value::Int(1), Value::Int(9)], mcv: vec![(Value::Int(4), 3)] }],
            }),
        };
        assert_eq!(decode_table(&encode_table(&t)).unwrap(), t);
    }
}
