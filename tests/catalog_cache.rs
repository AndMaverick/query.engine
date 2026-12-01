//! Regression tests for catalog changes lost across automatic checkpoints. The per database
//! catalog cache was keyed by the commit sequence number alone, and a checkpoint restarts that
//! number at zero, so a later statement could be handed a catalog from before the checkpoint.
mod common;
use common::*;
use query_engine::db::{Config, Database};
use query_engine::value::Value;

#[test]
fn index_created_after_an_automatic_checkpoint_survives_analyze() {
    let dir = TempDir::new("catcache");
    // A tiny checkpoint threshold makes the bulk load below checkpoint on commit.
    let db = Database::open(dir.file("c.qdb"), Config { sync: false, checkpoint_frames: 16, ..Config::default() }).unwrap();
    let mut c = db.connect();
    run(&mut c, "CREATE TABLE dims (k INTEGER PRIMARY KEY, label TEXT); CREATE TABLE facts (id INTEGER PRIMARY KEY, k INTEGER, v REAL)");
    run(&mut c, "BEGIN");
    let ins = c.prepare("INSERT INTO facts (k, v) VALUES (?, ?)").unwrap();
    for i in 0..3000 {
        c.run(&ins, &[Value::Int(i % 100), Value::Real(i as f64)]).unwrap();
    }
    run(&mut c, "COMMIT");
    run(&mut c, "CREATE INDEX facts_k ON facts (k)");
    run(&mut c, "ANALYZE");
    assert_eq!(q(&mut c, "SHOW INDEXES").len(), 1, "the index disappeared from the catalog");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
    // A second connection and a reopen agree.
    let mut d = db.connect();
    assert_eq!(q(&mut d, "SHOW INDEXES").len(), 1);
    drop(c);
    drop(d);
    drop(db);
    let db = Database::open(dir.file("c.qdb"), Config { sync: false, ..Config::default() }).unwrap();
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SHOW INDEXES").len(), 1);
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

/// The failure seen first in the benchmark: concurrent autocommit writers with automatic row
/// ids and frequent checkpoints collided on row ids because a writer was handed a stale
/// catalog (and with it a stale next row id).
#[test]
fn concurrent_writers_never_collide_on_automatic_row_ids_across_checkpoints() {
    let dir = TempDir::new("catcache2");
    let db = Database::open(dir.file("c.qdb"), Config { sync: false, checkpoint_frames: 8, ..Config::default() }).unwrap();
    run(&mut db.connect(), "CREATE TABLE t (id INTEGER PRIMARY KEY, w INTEGER, n INTEGER)");
    let hs: Vec<_> = (0..4)
        .map(|w| {
            let db = db.clone();
            std::thread::spawn(move || {
                let mut c = db.connect();
                let ins = c.prepare("INSERT INTO t (w, n) VALUES (?, ?)").unwrap();
                for i in 0..400 {
                    c.run(&ins, &[Value::Int(w), Value::Int(i)]).unwrap();
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT count(*), count(DISTINCT id) FROM t"), rows(&[&["1600", "1600"]]));
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}
