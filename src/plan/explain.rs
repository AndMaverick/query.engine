//! EXPLAIN rendering with optional per-operator runtime profile.

use super::expr::*;
use super::logical::*;
use super::physical::*;
use crate::storage::catalog::TableDef;
use crate::value::Value;

#[derive(Clone, Debug, Default)]
pub struct OpProfile {
    pub rows: u64,
    pub batches: u64,
    /// Wall time spent in the operator including its children, in microseconds.
    pub micros: u64,
    pub spilled_bytes: u64,
    pub peak_mem: u64,
}

fn table_names(t: &TableDef, alias: &str) -> Vec<String> {
    t.columns.iter().map(|c| format!("{alias}.{}", c.name)).collect()
}

fn list(es: &[Expr], names: &[String]) -> String {
    es.iter().map(|e| e.display(names)).collect::<Vec<_>>().join(", ")
}

fn sort_list(keys: &[SortKey], names: &[String]) -> String {
    keys.iter().map(|k| format!("{}{}", k.expr.display(names), if k.desc { " DESC" } else { "" })).collect::<Vec<_>>().join(", ")
}

fn val(v: &Value) -> String {
    match v {
        Value::Text(s) => format!("'{s}'"),
        v => v.to_text(),
    }
}

/// Number the nodes of a plan in pre-order; the executor uses the same numbering for its profile.
pub fn node_count(p: &PhysicalPlan) -> usize {
    1 + p.children().iter().map(|c| node_count(c)).sum::<usize>()
}

pub fn explain(p: &PhysicalPlan, profile: Option<&[OpProfile]>) -> String {
    let mut out = String::new();
    let mut id = 0;
    render(p, 0, &mut id, profile, &mut out);
    out
}

fn render(p: &PhysicalPlan, depth: usize, id: &mut usize, prof: Option<&[OpProfile]>, out: &mut String) {
    let my = *id;
    *id += 1;
    let child_names = |i: usize| -> Vec<String> { p.children().get(i).map(|c| schema_names(&c.schema)).unwrap_or_default() };
    let detail = match &p.op {
        PhysOp::SeqScan { table, alias, projection, filters, rowid } => {
            let names = table_names(table, alias);
            let cols: Vec<&str> = projection.iter().map(|&c| table.columns[c].name.as_str()).collect();
            format!("{} AS {alias} cols=[{}]{}{}", table.name, cols.join(", "), if *rowid { " +rowid" } else { "" }, if filters.is_empty() { String::new() } else { format!(" filter=[{}]", list(filters, &names)) })
        }
        PhysOp::RowidScan { table, alias, projection, filters, lo, hi, .. } => {
            let names = table_names(table, alias);
            let cols: Vec<&str> = projection.iter().map(|&c| table.columns[c].name.as_str()).collect();
            let rng = |b: &Option<(i64, bool)>, l: bool| b.map(|(v, i)| format!("{}{}{v}", if l { "" } else { "" }, if i { "[=]" } else { "(open)" })).unwrap_or_else(|| "-inf/+inf".into());
            format!("{} AS {alias} cols=[{}] range lo={} hi={}{}", table.name, cols.join(", "), rng(lo, true), rng(hi, false), if filters.is_empty() { String::new() } else { format!(" filter=[{}]", list(filters, &names)) })
        }
        PhysOp::IndexScan { table, alias, index, bounds, projection, filters, .. } => {
            let ix = &table.indexes[*index];
            let names = table_names(table, alias);
            let cols: Vec<&str> = projection.iter().map(|&c| table.columns[c].name.as_str()).collect();
            let ixcols: Vec<&str> = ix.columns.iter().map(|&c| table.columns[c].name.as_str()).collect();
            let mut b = Vec::new();
            for (i, v) in bounds.eq.iter().enumerate() {
                b.push(format!("{} = {}", ixcols[i], val(v)));
            }
            if let Some((v, i)) = &bounds.lo {
                b.push(format!("{} {} {}", ixcols[bounds.eq.len()], if *i { ">=" } else { ">" }, val(v)));
            }
            if let Some((v, i)) = &bounds.hi {
                b.push(format!("{} {} {}", ixcols[bounds.eq.len()], if *i { "<=" } else { "<" }, val(v)));
            }
            format!("{} AS {alias} USING {} ({}) cols=[{}] bounds=[{}]{}", table.name, ix.name, ixcols.join(", "), cols.join(", "), b.join(", "), if filters.is_empty() { String::new() } else { format!(" recheck=[{}]", list(filters, &names)) })
        }
        PhysOp::Values { rows } => format!("{} rows", rows.len()),
        PhysOp::Empty => String::new(),
        PhysOp::Filter { predicate, .. } => predicate.display(&child_names(0)),
        PhysOp::Project { exprs, .. } => list(exprs, &child_names(0)),
        PhysOp::HashJoin { kind, keys, residual, build_left, left, right } => {
            let (ln, rn) = (schema_names(&left.schema), schema_names(&right.schema));
            let all: Vec<String> = ln.iter().chain(&rn).cloned().collect();
            let k: Vec<String> = keys.iter().map(|(a, b)| format!("{} = {}", a.display(&ln), b.display(&rn))).collect();
            format!("[{}] keys=[{}] build={}{}", kind.name(), k.join(", "), if *build_left { "left" } else { "right" }, residual.as_ref().map(|r| format!(" residual={}", r.display(&all))).unwrap_or_default())
        }
        PhysOp::MergeJoin { kind, keys, residual, left, right } => {
            let (ln, rn) = (schema_names(&left.schema), schema_names(&right.schema));
            let all: Vec<String> = ln.iter().chain(&rn).cloned().collect();
            let k: Vec<String> = keys.iter().map(|(a, b)| format!("{} = {}", a.display(&ln), b.display(&rn))).collect();
            format!("[{}] keys=[{}]{}", kind.name(), k.join(", "), residual.as_ref().map(|r| format!(" residual={}", r.display(&all))).unwrap_or_default())
        }
        PhysOp::NestedLoopJoin { kind, on, left, right } => {
            let all: Vec<String> = schema_names(&left.schema).into_iter().chain(schema_names(&right.schema)).collect();
            format!("[{}]{}", kind.name(), on.as_ref().map(|r| format!(" on={}", r.display(&all))).unwrap_or_else(|| " (cross)".into()))
        }
        PhysOp::HashAggregate { group_by, aggs, .. } => {
            let n = child_names(0);
            let a: Vec<String> = aggs.iter().map(|a| format!("{}({}{})", a.func.name().trim_end_matches("(*)"), if a.distinct { "DISTINCT " } else { "" }, a.arg.as_ref().map(|x| x.display(&n)).unwrap_or_else(|| "*".into()))).collect();
            format!("group=[{}] aggs=[{}]", list(group_by, &n), a.join(", "))
        }
        PhysOp::Window { calls, .. } => {
            let n = child_names(0);
            calls.iter().map(|c| format!("{}({}) partition=[{}] order=[{}]", c.func.name(), list(&c.args, &n), list(&c.partition_by, &n), sort_list(&c.order_by, &n))).collect::<Vec<_>>().join("; ")
        }
        PhysOp::Sort { keys, .. } => sort_list(keys, &child_names(0)),
        PhysOp::TopN { keys, limit, offset, .. } => format!("{} limit={limit} offset={offset}", sort_list(keys, &child_names(0))),
        PhysOp::Limit { limit, offset, .. } => format!("limit={} offset={offset}", limit.map(|l| l.to_string()).unwrap_or_else(|| "none".into())),
        PhysOp::Distinct { .. } => String::new(),
        PhysOp::SetOp { op, all, .. } => format!("{:?}{}", op, if *all { " ALL" } else { "" }),
    };
    out.push_str(&"  ".repeat(depth));
    out.push_str(p.op_name());
    if !detail.is_empty() {
        out.push(' ');
        out.push_str(&detail);
    }
    out.push_str(&format!("  (est rows={:.0} cost={:.1})", p.rows, p.cost));
    if let Some(pr) = prof.and_then(|v| v.get(my)) {
        out.push_str(&format!("  [actual rows={} batches={} time={:.3}ms", pr.rows, pr.batches, pr.micros as f64 / 1000.0));
        if pr.spilled_bytes > 0 {
            out.push_str(&format!(" spilled={}B", pr.spilled_bytes));
        }
        out.push(']');
    }
    out.push('\n');
    for c in p.children() {
        render(c, depth + 1, id, prof, out);
    }
}
