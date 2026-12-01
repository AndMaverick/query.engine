//! Command line client tests: output formats, exit codes, scripts, standard input, settings
//! and the integrity check.
mod common;
use common::TempDir;
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn qe(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_qe")).args(args).output().unwrap()
}
fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn errs(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

const SETUP: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, score REAL); INSERT INTO t VALUES (1,'ann',1.5),(2,'b,\"q\"',NULL),(3,'line\nbreak',3.0)";

#[test]
fn table_csv_tsv_and_json_formats() {
    let d = TempDir::new("cli-fmt");
    let db = d.file("c.qdb");
    let db = db.to_str().unwrap();
    assert!(qe(&[db, "-c", SETUP]).status.success());
    let t = out(&qe(&[db, "-c", "SELECT id, name, score FROM t WHERE id < 3 ORDER BY id"]));
    assert!(t.contains("id | name") && t.contains("NULL") && t.contains("(2 rows)"), "{t}");
    let csv = out(&qe(&[db, "--format", "csv", "-c", "SELECT id, name, score FROM t ORDER BY id"]));
    assert_eq!(csv, "id,name,score\n1,ann,1.5\n2,\"b,\"\"q\"\"\",\n3,\"line\nbreak\",3.0\n");
    let tsv = out(&qe(&[db, "--format", "tsv", "-c", "SELECT id, name FROM t ORDER BY id"]));
    assert!(tsv.starts_with("id\tname\n1\tann\n"), "{tsv}");
    let js = out(&qe(&[db, "--json", "-c", "SELECT id, name, score FROM t ORDER BY id"]));
    let v: serde_json::Value = serde_json::from_str(js.lines().next().unwrap()).unwrap();
    assert_eq!(v["row_count"], 3);
    assert_eq!(v["rows"][0], serde_json::json!([1, "ann", 1.5]));
    assert_eq!(v["rows"][1][2], serde_json::Value::Null);
    assert_eq!(v["columns"][0]["type"], "INTEGER");
    // Affected counts and status messages in JSON mode.
    let js = out(&qe(&[db, "--json", "-c", "UPDATE t SET score = 0 WHERE id = 1; CREATE TABLE u (a INT)"]));
    let lines: Vec<&str> = js.lines().collect();
    assert_eq!(serde_json::from_str::<serde_json::Value>(lines[0]).unwrap()["affected"], 1);
    assert!(serde_json::from_str::<serde_json::Value>(lines[1]).unwrap().get("ok").is_some());
}

#[test]
fn errors_set_the_exit_status_and_json_errors_carry_positions() {
    let d = TempDir::new("cli-err");
    let db = d.file("c.qdb");
    let db = db.to_str().unwrap();
    let o = qe(&[db, "-c", "SELEC 1"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(errs(&o).contains("syntax error at line 1, column 1"), "{}", errs(&o));
    let o = qe(&[db, "--json", "-c", "SELECT * FROM missing"]);
    assert_eq!(o.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(out(&o).lines().next().unwrap()).unwrap();
    assert_eq!(v["error"]["code"], "CATALOG");
    let o = qe(&[db, "--json", "-c", "SELECT 1 +"]);
    let v: serde_json::Value = serde_json::from_str(out(&o).lines().next().unwrap()).unwrap();
    assert_eq!(v["error"]["code"], "PARSE");
    assert!(v["error"]["line"].is_number() && v["error"]["column"].is_number());
    // Stops at the first failure by default, continues with --keep-going and still exits 1.
    let o = qe(&[db, "-c", "SELECT 1; SELECT * FROM nope; SELECT 2"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(!out(&o).contains("\n2\n") && !out(&o).contains("| 2"), "{}", out(&o));
    let o = qe(&[db, "--keep-going", "-c", "SELECT 1; SELECT * FROM nope; SELECT 2"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).contains("(1 row)") && out(&o).matches("(1 row)").count() == 2, "{}", out(&o));
}

#[test]
fn argument_errors_use_exit_status_two() {
    assert_eq!(qe(&[]).status.code(), Some(2));
    assert_eq!(qe(&[":memory:", "--bogus"]).status.code(), Some(2));
    assert_eq!(qe(&[":memory:", "--format", "xml", "-c", "SELECT 1"]).status.code(), Some(2));
    assert_eq!(qe(&[":memory:", "--set", "nonsense", "-c", "SELECT 1"]).status.code(), Some(2));
    assert_eq!(qe(&[":memory:", "--set", "no_such_setting=1", "-c", "SELECT 1"]).status.code(), Some(2));
    let o = qe(&["--help"]);
    assert!(o.status.success() && out(&o).contains("Usage: qe"));
}

#[test]
fn files_stdin_and_settings() {
    let d = TempDir::new("cli-in");
    let db = d.file("c.qdb");
    let db = db.to_str().unwrap();
    let f = d.file("s.sql");
    std::fs::write(&f, format!("{SETUP};\n-- comment with ; semicolon\nSELECT count(*) FROM t;\n")).unwrap();
    let o = qe(&[db, "-f", f.to_str().unwrap()]);
    assert!(o.status.success(), "{}", errs(&o));
    assert!(out(&o).contains("| 3") || out(&o).contains("3\n"), "{}", out(&o));
    // Script on standard input.
    let mut child = Command::new(env!("CARGO_BIN_EXE_qe")).arg(db).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"SELECT sum(id) FROM t;").unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success() && out(&o).contains("6"), "{}", out(&o));
    // A semicolon inside a string literal does not split the statement.
    let o = qe(&[db, "--format", "csv", "-c", "SELECT 'a;b' AS s"]);
    assert_eq!(out(&o), "s\na;b\n");
    // --set applies before the statements run.
    let o = qe(&[db, "--set", "memory_limit=64mb", "--format", "csv", "-c", "PRAGMA settings"]);
    assert!(out(&o).contains("memory_limit,67108864"), "{}", out(&o));
    // Data persists across invocations and the timer goes to stderr.
    let o = qe(&[db, "--timer", "-c", "SELECT count(*) FROM t"]);
    assert!(errs(&o).contains("time:"), "{}", errs(&o));
}

#[test]
fn integrity_check_flag() {
    let d = TempDir::new("cli-check");
    let dbp = d.file("c.qdb");
    let db = dbp.to_str().unwrap();
    assert!(qe(&[db, "-c", SETUP]).status.success());
    let o = qe(&[db, "--check"]);
    assert!(o.status.success());
    assert_eq!(out(&o).trim(), "ok");
    // Flip a byte inside a data page of the checkpointed file.
    let mut bytes = std::fs::read(&dbp).unwrap();
    assert!(bytes.len() >= 3 * 4096);
    bytes[4096 + 100] ^= 0xFF;
    std::fs::write(&dbp, &bytes).unwrap();
    let _ = std::fs::remove_file(format!("{db}-wal"));
    let o = qe(&[db, "--check"]);
    assert_eq!(o.status.code(), Some(1), "stdout {} stderr {}", out(&o), errs(&o));
}
