//! Cardinality estimation and the cost model.
//!
//! Selectivity uses the persisted column statistics (most common values and an
//! equi-depth histogram) when ANALYZE has run, and fixed heuristics otherwise.
//! Cost units are abstract: one unit is one sequentially read page.

use super::expr::*;
use crate::sql::ast::BinOp;
use crate::storage::catalog::{ColStats, TableDef};
use crate::value::*;
use std::cmp::Ordering;
use std::sync::Arc;

pub const SEQ_PAGE: f64 = 1.0;
pub const RANDOM_PAGE: f64 = 2.0;
pub const CPU_ROW: f64 = 0.01;
pub const CPU_EXPR: f64 = 0.0025;
pub const CPU_HASH: f64 = 0.02;
pub const CPU_CMP: f64 = 0.01;
pub const SPILL_PER_ROW: f64 = 0.08;
pub const PAGE_BYTES: f64 = 4096.0;

pub const DEFAULT_SEL_RANGE: f64 = 1.0 / 3.0;
pub const DEFAULT_SEL_OTHER: f64 = 0.5;
pub const DEFAULT_SEL_LIKE_PREFIX: f64 = 0.1;
pub const DEFAULT_SEL_LIKE_ANY: f64 = 0.25;

#[derive(Clone, Debug)]
pub struct ColEst {
    pub ndv: f64,
    pub null_frac: f64,
    pub base: Option<(Arc<TableDef>, usize)>,
}

impl ColEst {
    pub fn unknown(rows: f64) -> ColEst {
        ColEst { ndv: rows.max(1.0).min((rows * 0.5).max(1.0)), null_frac: 0.0, base: None }
    }
    pub fn stats(&self) -> Option<&ColStats> {
        let (t, i) = self.base.as_ref()?;
        t.stats.as_ref()?.cols.get(*i)
    }
    pub fn stats_rows(&self) -> f64 {
        self.base.as_ref().and_then(|(t, _)| t.stats.as_ref()).map(|s| s.rows as f64).unwrap_or(0.0).max(1.0)
    }
}

pub fn table_cols(t: &Arc<TableDef>) -> Vec<ColEst> {
    let rows = t.row_count as f64;
    (0..t.columns.len())
        .map(|i| {
            let unique = t.rowid_alias == Some(i) || t.indexes.iter().any(|ix| ix.unique && ix.columns == [i]);
            let (mut ndv, mut nf) = (None, 0.0);
            if let Some(s) = t.stats.as_ref().and_then(|s| s.cols.get(i).map(|c| (s.rows as f64, c))) {
                let (srows, c) = s;
                if srows > 0.0 {
                    nf = c.null_count as f64 / srows;
                    let d = c.ndv as f64;
                    ndv = Some(if d >= 0.9 * srows { rows } else { d.min(rows) });
                }
            }
            let ndv = if unique { rows } else { ndv.unwrap_or((rows * 0.1).max(1.0)) };
            ColEst { ndv: ndv.max(1.0), null_frac: nf, base: Some((t.clone(), i)) }
        })
        .collect()
}

fn lit_of(e: &Expr) -> Option<&Value> {
    e.as_literal().filter(|v| !v.is_null())
}

fn numeric_pos(v: &Value, lo: &Value, hi: &Value) -> f64 {
    match (v.as_f64(), lo.as_f64(), hi.as_f64()) {
        (Some(v), Some(lo), Some(hi)) if hi > lo => ((v - lo) / (hi - lo)).clamp(0.0, 1.0),
        _ => 0.5,
    }
}

/// Fraction of non-null values strictly below `v`, from the histogram.
fn frac_lt(c: &ColEst, v: &Value) -> Option<f64> {
    let s = c.stats()?;
    if s.hist.len() < 2 {
        return None;
    }
    let b = &s.hist;
    let nb = (b.len() - 1) as f64;
    if v.total_cmp(&b[0]) != Ordering::Greater {
        return Some(0.0);
    }
    if v.total_cmp(&b[b.len() - 1]) == Ordering::Greater {
        return Some(1.0);
    }
    // last boundary strictly below v
    let i = b.partition_point(|x| x.total_cmp(v) == Ordering::Less).saturating_sub(1).min(b.len() - 2);
    Some(((i as f64) + numeric_pos(v, &b[i], &b[i + 1])) / nb)
}

fn eq_sel(c: &ColEst, v: &Value) -> f64 {
    if let Some(s) = c.stats() {
        let srows = c.stats_rows();
        if let Some((_, n)) = s.mcv.iter().find(|(x, _)| x.total_cmp(v) == Ordering::Equal) {
            return (*n as f64 / srows).min(1.0);
        }
        // outside the observed range
        if let (Some(lo), Some(hi)) = (&s.min, &s.max) {
            if v.total_cmp(lo) == Ordering::Less || v.total_cmp(hi) == Ordering::Greater {
                return 0.0;
            }
        }
        let mcv_frac: f64 = s.mcv.iter().map(|(_, n)| *n as f64).sum::<f64>() / srows;
        let rest_ndv = (c.ndv - s.mcv.len() as f64).max(1.0);
        return ((1.0 - c.null_frac - mcv_frac).max(0.0) / rest_ndv).clamp(0.0, 1.0);
    }
    ((1.0 - c.null_frac) / c.ndv.max(1.0)).clamp(0.0, 1.0)
}

fn range_sel(c: &ColEst, op: BinOp, v: &Value) -> f64 {
    let nn = 1.0 - c.null_frac;
    match frac_lt(c, v) {
        Some(lt) => {
            let eq = eq_sel(c, v) / nn.max(1e-9);
            let f = match op {
                BinOp::Lt => lt,
                BinOp::Le => lt + eq,
                BinOp::Gt => 1.0 - lt - eq,
                _ => 1.0 - lt,
            };
            (f.clamp(0.0, 1.0)) * nn
        }
        None => DEFAULT_SEL_RANGE * nn,
    }
}

/// Estimated fraction of rows for which `e` is TRUE.
pub fn selectivity(e: &Expr, cols: &[ColEst]) -> f64 {
    let s = match e {
        Expr::Literal(Value::Bool(true)) => 1.0,
        Expr::Literal(_) => 0.0,
        Expr::Binary { op: BinOp::And, left, right } => selectivity(left, cols) * selectivity(right, cols),
        Expr::Binary { op: BinOp::Or, left, right } => {
            let (a, b) = (selectivity(left, cols), selectivity(right, cols));
            a + b - a * b
        }
        Expr::Not(x) => 1.0 - selectivity(x, cols),
        Expr::IsNull { expr, negated } => {
            let nf = match &**expr {
                Expr::Column(i) => cols.get(*i).map(|c| c.null_frac).unwrap_or(0.0),
                _ => 0.0,
            };
            if *negated { 1.0 - nf } else { nf.max(0.001) }
        }
        Expr::Binary { op, left, right } if op.is_comparison() => match (&**left, &**right) {
            (Expr::Column(i), r) if lit_of(r).is_some() => {
                let c = &cols[*i];
                let v = lit_of(r).unwrap();
                match op {
                    BinOp::Eq => eq_sel(c, v),
                    BinOp::Ne => (1.0 - c.null_frac - eq_sel(c, v)).max(0.0),
                    _ => range_sel(c, *op, v),
                }
            }
            (Expr::Column(i), Expr::Column(j)) => match op {
                BinOp::Eq => 1.0 / cols[*i].ndv.max(cols[*j].ndv).max(1.0),
                BinOp::Ne => 1.0 - 1.0 / cols[*i].ndv.max(cols[*j].ndv).max(1.0),
                _ => DEFAULT_SEL_RANGE,
            },
            _ => match op {
                BinOp::Eq => 0.1,
                BinOp::Ne => 0.9,
                _ => DEFAULT_SEL_RANGE,
            },
        },
        Expr::InList { expr, list, negated } => {
            let one = |x: &Expr| match (&**expr, lit_of(x)) {
                (Expr::Column(i), Some(v)) => eq_sel(&cols[*i], v),
                _ => 0.1,
            };
            let s: f64 = list.iter().map(one).sum::<f64>().min(1.0);
            if *negated { 1.0 - s } else { s }
        }
        Expr::Like { pattern, negated, .. } => {
            let s = match lit_of(pattern) {
                Some(Value::Text(p)) if !p.contains('%') && !p.contains('_') => match &e {
                    Expr::Like { expr, .. } => match &**expr {
                        Expr::Column(i) => eq_sel(&cols[*i], &Value::Text(p.clone())),
                        _ => 0.05,
                    },
                    _ => 0.05,
                },
                Some(Value::Text(p)) if !p.starts_with('%') && !p.starts_with('_') => DEFAULT_SEL_LIKE_PREFIX,
                _ => DEFAULT_SEL_LIKE_ANY,
            };
            if *negated { 1.0 - s } else { s }
        }
        Expr::Subquery(s) => match s.kind {
            SubKind::Exists => 0.5,
            _ => 0.25,
        },
        _ => DEFAULT_SEL_OTHER,
    };
    s.clamp(0.0, 1.0)
}

pub fn row_width(ncols: usize) -> f64 {
    24.0 + ncols as f64 * 24.0
}

pub fn table_pages(t: &TableDef) -> f64 {
    let bytes = t.stats.as_ref().map(|s| s.avg_row_bytes).filter(|b| *b > 0.0).unwrap_or(100.0);
    ((t.row_count as f64 * (bytes * 0.7 + 8.0)) / PAGE_BYTES).ceil().max(1.0)
}

pub fn sort_cost(rows: f64, budget_rows: f64) -> f64 {
    let n = rows.max(2.0);
    let c = n * n.log2() * CPU_CMP;
    if rows > budget_rows { c + rows * SPILL_PER_ROW } else { c }
}

/// Expected rows of an equi join on keys with given distinct counts.
pub fn join_rows(l: f64, r: f64, key_ndvs: &[(f64, f64)]) -> f64 {
    let mut out = l * r;
    for (a, b) in key_ndvs {
        out /= a.max(*b).max(1.0);
    }
    out.max(if l > 0.0 && r > 0.0 && !key_ndvs.is_empty() { 1.0 } else { 0.0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::catalog::*;

    fn table_with_stats() -> Arc<TableDef> {
        let hist: Vec<Value> = (0..=10).map(|i| Value::Int(i * 100)).collect();
        Arc::new(TableDef {
            name: "t".into(),
            columns: vec![ColumnMeta { name: "a".into(), ty: DataType::Int, not_null: false, default: Value::Null }],
            rowid_alias: None,
            root: 2,
            next_rowid: 1,
            row_count: 1000,
            indexes: vec![],
            stats: Some(TableStats {
                rows: 1000,
                sampled: 1000,
                avg_row_bytes: 24.0,
                cols: vec![ColStats { null_count: 0, ndv: 1000, min: Some(Value::Int(0)), max: Some(Value::Int(1000)), hist, mcv: vec![(Value::Int(5), 100)] }],
            }),
        })
    }

    #[test]
    fn histogram_drives_range_selectivity() {
        let t = table_with_stats();
        let cols = table_cols(&t);
        let lt = Expr::binary(BinOp::Lt, Expr::col(0), Expr::lit(Value::Int(250)));
        let s = selectivity(&lt, &cols);
        assert!((s - 0.25).abs() < 0.02, "got {s}");
        let all = Expr::binary(BinOp::Ge, Expr::col(0), Expr::lit(Value::Int(-5)));
        assert!(selectivity(&all, &cols) > 0.95);
        let none = Expr::binary(BinOp::Gt, Expr::col(0), Expr::lit(Value::Int(5000)));
        assert!(selectivity(&none, &cols) < 0.01);
    }

    #[test]
    fn most_common_value_is_used_for_equality() {
        let t = table_with_stats();
        let cols = table_cols(&t);
        let eq = |v| selectivity(&Expr::binary(BinOp::Eq, Expr::col(0), Expr::lit(Value::Int(v))), &cols);
        assert!((eq(5) - 0.1).abs() < 1e-9);
        assert!(eq(7) < 0.01);
        assert_eq!(eq(99999), 0.0);
    }

    #[test]
    fn join_estimate_divides_by_larger_ndv() {
        assert_eq!(join_rows(1000.0, 100.0, &[(1000.0, 100.0)]), 100.0);
    }
}
