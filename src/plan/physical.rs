//! Physical (executable) plans produced by the cost based planner.

use super::expr::*;
use super::logical::*;
use crate::sql::ast::SetOpKind;
use crate::storage::catalog::TableDef;
use crate::value::Value;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct PhysicalPlan {
    pub op: PhysOp,
    pub schema: Schema,
    /// Estimated output cardinality.
    pub rows: f64,
    /// Estimated cumulative cost in abstract units.
    pub cost: f64,
}

/// Bounds of an index range scan: equality on a leading prefix and an optional range on the next column.
#[derive(Clone, Debug, Default)]
pub struct IndexBounds {
    pub eq: Vec<Value>,
    pub lo: Option<(Value, bool)>,
    pub hi: Option<(Value, bool)>,
}

#[derive(Clone, Debug)]
pub enum PhysOp {
    SeqScan { table: Arc<TableDef>, alias: String, projection: Vec<usize>, filters: Vec<Expr>, rowid: bool },
    /// Range scan over the table's own row id tree (INTEGER PRIMARY KEY).
    RowidScan { table: Arc<TableDef>, alias: String, projection: Vec<usize>, filters: Vec<Expr>, rowid: bool, lo: Option<(i64, bool)>, hi: Option<(i64, bool)> },
    IndexScan { table: Arc<TableDef>, alias: String, index: usize, bounds: IndexBounds, projection: Vec<usize>, filters: Vec<Expr>, rowid: bool },
    Values { rows: Vec<Vec<Expr>> },
    Empty,
    Filter { input: Box<PhysicalPlan>, predicate: Expr },
    Project { input: Box<PhysicalPlan>, exprs: Vec<Expr> },
    HashJoin { left: Box<PhysicalPlan>, right: Box<PhysicalPlan>, kind: JoinType, keys: Vec<(Expr, Expr)>, residual: Option<Expr>, build_left: bool },
    MergeJoin { left: Box<PhysicalPlan>, right: Box<PhysicalPlan>, kind: JoinType, keys: Vec<(Expr, Expr)>, residual: Option<Expr> },
    NestedLoopJoin { left: Box<PhysicalPlan>, right: Box<PhysicalPlan>, kind: JoinType, on: Option<Expr> },
    HashAggregate { input: Box<PhysicalPlan>, group_by: Vec<Expr>, aggs: Vec<AggCall> },
    Window { input: Box<PhysicalPlan>, calls: Vec<WindowCall> },
    Sort { input: Box<PhysicalPlan>, keys: Vec<SortKey> },
    TopN { input: Box<PhysicalPlan>, keys: Vec<SortKey>, limit: u64, offset: u64 },
    Limit { input: Box<PhysicalPlan>, limit: Option<u64>, offset: u64 },
    Distinct { input: Box<PhysicalPlan> },
    SetOp { op: SetOpKind, all: bool, left: Box<PhysicalPlan>, right: Box<PhysicalPlan> },
}

impl PhysicalPlan {
    pub fn children(&self) -> Vec<&PhysicalPlan> {
        match &self.op {
            PhysOp::SeqScan { .. } | PhysOp::RowidScan { .. } | PhysOp::IndexScan { .. } | PhysOp::Values { .. } | PhysOp::Empty => vec![],
            PhysOp::Filter { input, .. }
            | PhysOp::Project { input, .. }
            | PhysOp::HashAggregate { input, .. }
            | PhysOp::Window { input, .. }
            | PhysOp::Sort { input, .. }
            | PhysOp::TopN { input, .. }
            | PhysOp::Limit { input, .. }
            | PhysOp::Distinct { input } => vec![input],
            PhysOp::HashJoin { left, right, .. } | PhysOp::MergeJoin { left, right, .. } | PhysOp::NestedLoopJoin { left, right, .. } | PhysOp::SetOp { left, right, .. } => vec![left, right],
        }
    }

    pub fn op_name(&self) -> &'static str {
        match &self.op {
            PhysOp::SeqScan { .. } => "SeqScan",
            PhysOp::RowidScan { .. } => "RowidScan",
            PhysOp::IndexScan { .. } => "IndexScan",
            PhysOp::Values { .. } => "Values",
            PhysOp::Empty => "Empty",
            PhysOp::Filter { .. } => "Filter",
            PhysOp::Project { .. } => "Project",
            PhysOp::HashJoin { .. } => "HashJoin",
            PhysOp::MergeJoin { .. } => "MergeJoin",
            PhysOp::NestedLoopJoin { .. } => "NestedLoopJoin",
            PhysOp::HashAggregate { .. } => "HashAggregate",
            PhysOp::Window { .. } => "Window",
            PhysOp::Sort { .. } => "Sort",
            PhysOp::TopN { .. } => "TopN",
            PhysOp::Limit { .. } => "Limit",
            PhysOp::Distinct { .. } => "Distinct",
            PhysOp::SetOp { .. } => "SetOp",
        }
    }
}
