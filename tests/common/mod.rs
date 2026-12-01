#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct TempDir(PathBuf);
static N: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("qe-test-{}-{}-{}", tag, std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Small deterministic generator for tests.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

use query_engine::db::{Config, Connection, Database};
use query_engine::value::Value;
use std::sync::Arc;

pub fn test_config() -> Config {
    Config { sync: false, ..Config::default() }
}

/// A private temporary database and one connection to it.
pub fn mem() -> (Arc<Database>, Connection) {
    let db = Database::open(":memory:", test_config()).unwrap();
    let c = db.connect();
    (db, c)
}

pub fn show(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Text(s) => s.to_string(),
        other => other.to_text(),
    }
}

/// Run a query and render every cell as text (NULL as `NULL`).
pub fn q(c: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    match c.execute(sql).and_then(|o| o.rows()) {
        Ok(rows) => rows.iter().map(|r| r.iter().map(show).collect()).collect(),
        Err(e) => panic!("query failed: {sql}\n  {e}"),
    }
}

pub fn run(c: &mut Connection, sql: &str) {
    if let Err(e) = c.script(sql) {
        panic!("statement failed: {sql}\n  {e}");
    }
}

/// Error code of a failing statement.
pub fn err(c: &mut Connection, sql: &str) -> String {
    match c.execute(sql).and_then(|o| o.rows()) {
        Ok(_) => panic!("expected an error from: {sql}"),
        Err(e) => e.code().to_string(),
    }
}

pub fn rows(v: &[&[&str]]) -> Vec<Vec<String>> {
    v.iter().map(|r| r.iter().map(|s| s.to_string()).collect()).collect()
}
