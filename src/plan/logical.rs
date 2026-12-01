//! Logical (relational algebra) plans.

use super::expr::*;
use crate::sql::ast::{Frame, SetOpKind};
use crate::storage::catalog::TableDef;
use crate::value::DataType;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub qualifier: Option<String>,
    pub name: String,
    pub ty: DataType,
}

impl Field {
    pub fn new(q: Option<&str>, name: &str, ty: DataType) -> Field {
        Field { qualifier: q.map(|s| s.to_string()), name: name.to_string(), ty }
    }
    pub fn display(&self) -> String {
        match &self.qualifier {
            Some(q) => format!("{q}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

pub type Schema = Vec<Field>;

pub fn schema_names(s: &Schema) -> Vec<String> {
    s.iter().map(|f| f.display()).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Semi,
    Anti,
}

impl JoinType {
    pub fn name(self) -> &'static str {
        match self {
            JoinType::Inner => "Inner",
            JoinType::Left => "Left",
            JoinType::Right => "Right",
            JoinType::Full => "Full",
            JoinType::Semi => "Semi",
            JoinType::Anti => "Anti",
        }
    }
    /// Join types that output only the left input's columns.
    pub fn left_only(self) -> bool {
        matches!(self, JoinType::Semi | JoinType::Anti)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    pub func: AggFn,
    pub arg: Option<Expr>,
    pub distinct: bool,
    pub ty: DataType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinFn {
    RowNumber,
    Rank,
    DenseRank,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    Agg(AggFn),
}

impl WinFn {
    pub fn name(self) -> &'static str {
        match self {
            WinFn::RowNumber => "row_number",
            WinFn::Rank => "rank",
            WinFn::DenseRank => "dense_rank",
            WinFn::Ntile => "ntile",
            WinFn::Lag => "lag",
            WinFn::Lead => "lead",
            WinFn::FirstValue => "first_value",
            WinFn::LastValue => "last_value",
            WinFn::Agg(a) => a.name(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowCall {
    pub func: WinFn,
    pub args: Vec<Expr>,
    pub distinct: bool,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<SortKey>,
    pub frame: Frame,
    pub ty: DataType,
}

#[derive(Clone, Debug)]
pub enum LogicalPlan {
    Scan {
        table: Arc<TableDef>,
        alias: String,
        /// Table column indexes produced, in output order.
        projection: Vec<usize>,
        /// Conjuncts over *table* column indexes, evaluated while scanning.
        filters: Vec<Expr>,
        /// Append the row id as a hidden trailing column (used by UPDATE/DELETE).
        rowid: bool,
        schema: Schema,
    },
    Values { rows: Vec<Vec<Expr>>, schema: Schema },
    Empty { schema: Schema },
    Filter { input: Box<LogicalPlan>, predicate: Expr },
    Project { input: Box<LogicalPlan>, exprs: Vec<Expr>, schema: Schema },
    Join { left: Box<LogicalPlan>, right: Box<LogicalPlan>, kind: JoinType, on: Option<Expr>, schema: Schema },
    Aggregate { input: Box<LogicalPlan>, group_by: Vec<Expr>, aggs: Vec<AggCall>, schema: Schema },
    Window { input: Box<LogicalPlan>, calls: Vec<WindowCall>, schema: Schema },
    Sort { input: Box<LogicalPlan>, keys: Vec<SortKey> },
    Limit { input: Box<LogicalPlan>, limit: Option<u64>, offset: u64 },
    Distinct { input: Box<LogicalPlan> },
    SetOp { op: SetOpKind, all: bool, left: Box<LogicalPlan>, right: Box<LogicalPlan>, schema: Schema },
}

impl LogicalPlan {
    pub fn schema(&self) -> &Schema {
        match self {
            LogicalPlan::Scan { schema, .. }
            | LogicalPlan::Values { schema, .. }
            | LogicalPlan::Empty { schema }
            | LogicalPlan::Project { schema, .. }
            | LogicalPlan::Join { schema, .. }
            | LogicalPlan::Aggregate { schema, .. }
            | LogicalPlan::Window { schema, .. }
            | LogicalPlan::SetOp { schema, .. } => schema,
            LogicalPlan::Filter { input, .. } | LogicalPlan::Sort { input, .. } | LogicalPlan::Limit { input, .. } | LogicalPlan::Distinct { input } => input.schema(),
        }
    }

    pub fn children(&self) -> Vec<&LogicalPlan> {
        match self {
            LogicalPlan::Scan { .. } | LogicalPlan::Values { .. } | LogicalPlan::Empty { .. } => vec![],
            LogicalPlan::Filter { input, .. }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Aggregate { input, .. }
            | LogicalPlan::Window { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Distinct { input } => vec![input],
            LogicalPlan::Join { left, right, .. } | LogicalPlan::SetOp { left, right, .. } => vec![left, right],
        }
    }

    /// Rebuild the node with transformed children.
    pub fn map_children(self, f: &mut impl FnMut(LogicalPlan) -> LogicalPlan) -> LogicalPlan {
        let mut b = |p: Box<LogicalPlan>| Box::new(f(*p));
        match self {
            p @ (LogicalPlan::Scan { .. } | LogicalPlan::Values { .. } | LogicalPlan::Empty { .. }) => p,
            LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter { input: b(input), predicate },
            LogicalPlan::Project { input, exprs, schema } => LogicalPlan::Project { input: b(input), exprs, schema },
            LogicalPlan::Aggregate { input, group_by, aggs, schema } => LogicalPlan::Aggregate { input: b(input), group_by, aggs, schema },
            LogicalPlan::Window { input, calls, schema } => LogicalPlan::Window { input: b(input), calls, schema },
            LogicalPlan::Sort { input, keys } => LogicalPlan::Sort { input: b(input), keys },
            LogicalPlan::Limit { input, limit, offset } => LogicalPlan::Limit { input: b(input), limit, offset },
            LogicalPlan::Distinct { input } => LogicalPlan::Distinct { input: b(input) },
            LogicalPlan::Join { left, right, kind, on, schema } => {
                let l = b(left);
                let r = b(right);
                LogicalPlan::Join { left: l, right: r, kind, on, schema }
            }
            LogicalPlan::SetOp { op, all, left, right, schema } => {
                let l = b(left);
                let r = b(right);
                LogicalPlan::SetOp { op, all, left: l, right: r, schema }
            }
        }
    }

    pub fn is_empty_plan(&self) -> bool {
        matches!(self, LogicalPlan::Empty { .. })
    }
}

/// Output schema of a join of two inputs.
pub fn join_schema(l: &Schema, r: &Schema, kind: JoinType) -> Schema {
    let nullable = |s: &Schema| s.clone();
    match kind {
        JoinType::Semi | JoinType::Anti => l.clone(),
        _ => nullable(l).into_iter().chain(nullable(r)).collect(),
    }
}
