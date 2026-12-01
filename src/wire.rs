//! JSON wire representation shared by the network server and the Rust client.
//!
//! Values map to JSON null, boolean, integer (when the number has no fraction or exponent
//! in its text), float and string. Real numbers always serialise with a decimal point so the
//! type survives the round trip. Non-finite reals have no JSON form and travel as null.

use crate::db::{ColumnInfo, Output};
use crate::error::{Error, Result};
use crate::value::{DataType, Row, Value};
use serde_json::{Value as Json, json};

pub const PROTOCOL_VERSION: u64 = 1;

pub fn value_to_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => json!(i),
        Value::Real(r) => {
            if r.is_finite() {
                json!(r)
            } else {
                Json::Null
            }
        }
        Value::Text(s) => Json::String(s.to_string()),
    }
}

pub fn json_to_value(j: &Json) -> Result<Value> {
    match j {
        Json::Null => Ok(Value::Null),
        Json::Bool(b) => Ok(Value::Bool(*b)),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Int(i))
            } else if let Some(f) = n.as_f64() {
                Ok(Value::Real(f))
            } else {
                Err(Error::Protocol(format!("number {n} is out of range")))
            }
        }
        Json::String(s) => Ok(Value::text(s)),
        Json::Array(_) | Json::Object(_) => Err(Error::Protocol("parameters must be null, boolean, number or string".into())),
    }
}

pub fn error_to_json(e: &Error) -> Json {
    match e {
        Error::Parse { msg, line, col } => json!({"error": {"code": e.code(), "message": msg, "line": line, "column": col}}),
        other => json!({"error": {"code": other.code(), "message": other.to_string()}}),
    }
}

/// Rebuild an [`Error`] from the `error` object of a response.
pub fn error_from_json(j: &Json) -> Error {
    let code = j.get("code").and_then(|c| c.as_str()).unwrap_or("PROTOCOL");
    let msg = j.get("message").and_then(|c| c.as_str()).unwrap_or("").to_string();
    match code {
        "PARSE" => Error::Parse { msg, line: j.get("line").and_then(|x| x.as_u64()).unwrap_or(0) as usize, col: j.get("column").and_then(|x| x.as_u64()).unwrap_or(0) as usize },
        "SEMANTIC" => Error::Semantic(strip(&msg, "semantic error: ")),
        "TYPE" => Error::Type(strip(&msg, "type error: ")),
        "CONSTRAINT" => Error::Constraint(strip(&msg, "constraint violation: ")),
        "CATALOG" => Error::Catalog(strip(&msg, "catalog error: ")),
        "UNSUPPORTED" => Error::Unsupported(strip(&msg, "unsupported: ")),
        "RUNTIME" => Error::Runtime(strip(&msg, "runtime error: ")),
        "RESOURCE" => Error::Resource(strip(&msg, "resource limit: ")),
        "CORRUPTION" => Error::Corruption(strip(&msg, "corruption detected: ")),
        "TXN" => Error::Txn(strip(&msg, "transaction error: ")),
        "AUTH" => Error::Auth(strip(&msg, "authentication error: ")),
        "IO" => Error::Io(std::io::Error::other(strip(&msg, "io error: "))),
        _ => Error::Protocol(strip(&msg, "protocol error: ")),
    }
}

fn strip(m: &str, prefix: &str) -> String {
    m.strip_prefix(prefix).unwrap_or(m).to_string()
}

/// Statistics reported with a result set.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WireStats {
    pub elapsed_ms: f64,
    pub peak_memory_bytes: u64,
    pub spilled_bytes: u64,
}

/// A decoded response to one statement.
#[derive(Clone, Debug)]
pub enum Response {
    Rows { columns: Vec<ColumnInfo>, rows: Vec<Row>, stats: WireStats },
    Affected(u64),
    Done(String),
}

impl Response {
    pub fn rows(&self) -> &[Row] {
        match self {
            Response::Rows { rows, .. } => rows,
            _ => &[],
        }
    }
}

/// Encode an engine output. Fails with a resource error when a result exceeds `max_rows`.
pub fn output_to_json(out: Output, max_rows: usize) -> Result<Json> {
    match out {
        Output::Affected(n) => Ok(json!({"affected": n})),
        Output::Done(m) => Ok(json!({"ok": m})),
        Output::Rows(mut rs) => {
            let cols: Vec<Json> = rs.columns.iter().map(|c| json!({"name": c.name, "type": c.ty.name()})).collect();
            let mut rows: Vec<Json> = Vec::new();
            while let Some(b) = rs.next_batch()? {
                for i in 0..b.len {
                    if rows.len() >= max_rows {
                        return Err(Error::Resource(format!("result exceeds the server limit of {max_rows} rows; add LIMIT or narrow the query")));
                    }
                    rows.push(Json::Array(b.cols.iter().map(|c| value_to_json(&c[i])).collect()));
                }
            }
            let st = rs.stats();
            let n = rows.len();
            Ok(json!({"columns": cols, "rows": rows, "row_count": n, "stats": {"elapsed_ms": st.elapsed.as_secs_f64() * 1000.0, "peak_memory_bytes": st.peak_memory, "spilled_bytes": st.spilled_bytes}}))
        }
    }
}

fn type_from_name(n: &str) -> DataType {
    match n {
        "BOOLEAN" => DataType::Bool,
        "INTEGER" => DataType::Int,
        "REAL" => DataType::Real,
        "TEXT" => DataType::Text,
        _ => DataType::Null,
    }
}

/// Decode one response object. An `error` member becomes `Err`.
pub fn response_from_json(j: &Json) -> Result<Response> {
    if let Some(e) = j.get("error") {
        return Err(error_from_json(e));
    }
    if let Some(n) = j.get("affected").and_then(|x| x.as_u64()) {
        return Ok(Response::Affected(n));
    }
    if let Some(m) = j.get("ok") {
        return Ok(Response::Done(m.as_str().unwrap_or("OK").to_string()));
    }
    let cols = j.get("columns").and_then(|c| c.as_array()).ok_or_else(|| Error::Protocol("response has no columns".into()))?;
    let columns = cols.iter().map(|c| ColumnInfo { name: c.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(), ty: type_from_name(c.get("type").and_then(|x| x.as_str()).unwrap_or("")) }).collect();
    let rows_j = j.get("rows").and_then(|c| c.as_array()).ok_or_else(|| Error::Protocol("response has no rows".into()))?;
    let mut rows = Vec::with_capacity(rows_j.len());
    for r in rows_j {
        let r = r.as_array().ok_or_else(|| Error::Protocol("row is not an array".into()))?;
        rows.push(r.iter().map(json_to_value).collect::<Result<Row>>()?);
    }
    let s = j.get("stats");
    let f = |k: &str| s.and_then(|s| s.get(k)).and_then(|x| x.as_f64()).unwrap_or(0.0);
    Ok(Response::Rows { columns, rows, stats: WireStats { elapsed_ms: f("elapsed_ms"), peak_memory_bytes: f("peak_memory_bytes") as u64, spilled_bytes: f("spilled_bytes") as u64 } })
}

pub fn params_from_json(j: Option<&Json>) -> Result<Vec<Value>> {
    match j {
        None | Some(Json::Null) => Ok(vec![]),
        Some(Json::Array(a)) => a.iter().map(json_to_value).collect(),
        Some(_) => Err(Error::Protocol("params must be an array".into())),
    }
}
