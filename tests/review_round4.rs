//! Round IV independent review: regression tests for defects found by the reviewer.
mod common;
use common::*;

/// A result set returned inside a write transaction keeps the transaction alive. COMMIT used to
/// report an error AND discard the transaction (the connection had already left it), so the
/// caller's retry found "no transaction is active" and the work was lost.
#[test]
fn commit_with_an_open_result_set_does_not_destroy_the_transaction() {
    let dir = TempDir::new("r4-commit-rs");
    let db = query_engine::db::Database::open(dir.file("d.qdb"), test_config()).unwrap();
    let mut a = db.connect();
    run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)");
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1)");
    let held = a.execute("SELECT * FROM t").unwrap();
    let first = a.execute("COMMIT");
    drop(held);
    if first.is_err() {
        // the transaction must still be open so the application can retry
        assert!(a.in_transaction(), "failed COMMIT must leave the transaction open");
        run(&mut a, "COMMIT");
    }
    let mut b = db.connect();
    assert_eq!(q(&mut b, "SELECT count(*) FROM t"), rows(&[&["1"]]));
}

use query_engine::db::{Config, Database};
use query_engine::value::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

/// Round IV stress: a checkpoint after almost every commit and a very small buffer pool, while
/// writers transfer money in explicit transactions, readers verify snapshot totals both in
/// autocommit and as repeatable reads inside BEGIN, another connection runs DDL (so the catalog
/// changes) and a thread forces checkpoints. Afterwards the file is reopened and verified.
#[test]
fn frequent_checkpoints_tiny_pool_ddl_and_pinned_readers() {
    let dir = TempDir::new("r4-stress");
    let path = dir.file("s.qdb");
    let cfg = Config { sync: false, checkpoint_frames: 3, pool_pages: 16, ..Config::default() };
    let db = Database::open(&path, cfg.clone()).unwrap();
    const ACCOUNTS: i64 = 12;
    const START: i64 = 500;
    {
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE acct (id INTEGER PRIMARY KEY, bal INTEGER NOT NULL)");
        run(&mut c, "CREATE TABLE log (id INTEGER PRIMARY KEY, w INTEGER, n INTEGER)");
        for i in 0..ACCOUNTS {
            c.execute_params("INSERT INTO acct VALUES (?, ?)", &[Value::Int(i), Value::Int(START)]).unwrap();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let writers: Vec<_> = (0..3u64)
        .map(|w| {
            let (db, commits) = (db.clone(), commits.clone());
            thread::spawn(move || {
                let mut c = db.connect();
                let mut rng = Rng(0xABCDEF ^ (w + 7));
                for n in 0..120i64 {
                    let from = rng.below(ACCOUNTS as u64) as i64;
                    let to = (from + 1 + rng.below(ACCOUNTS as u64 - 1) as i64) % ACCOUNTS;
                    let amt = 1 + rng.below(20) as i64;
                    loop {
                        let r = (|| -> query_engine::error::Result<()> {
                            c.execute("BEGIN")?;
                            c.execute_params("UPDATE acct SET bal = bal - ? WHERE id = ?", &[Value::Int(amt), Value::Int(from)])?;
                            c.execute_params("UPDATE acct SET bal = bal + ? WHERE id = ?", &[Value::Int(amt), Value::Int(to)])?;
                            c.execute_params("INSERT INTO log (w, n) VALUES (?, ?)", &[Value::Int(w as i64), Value::Int(n)])?;
                            c.execute("COMMIT")?;
                            Ok(())
                        })();
                        match r {
                            Ok(()) => {
                                commits.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            Err(e) if e.code() == "TXN" => {
                                let _ = c.execute("ROLLBACK");
                            }
                            Err(e) => panic!("writer error: {e}"),
                        }
                    }
                }
            })
        })
        .collect();
    let mut helpers = Vec::new();
    for kind in 0..4 {
        let (db, stop) = (db.clone(), stop.clone());
        helpers.push(thread::spawn(move || {
            let mut c = db.connect();
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                match kind {
                    0 => {
                        // autocommit snapshot reader
                        let r = c.query("SELECT sum(bal), count(*) FROM acct").unwrap();
                        assert_eq!(r[0][0], Value::Int(ACCOUNTS * START));
                    }
                    1 => {
                        // repeatable read: two reads in one BEGIN must agree even across checkpoints
                        c.execute("BEGIN").unwrap();
                        let a = c.query("SELECT sum(bal), (SELECT count(*) FROM log) FROM acct").unwrap();
                        thread::sleep(std::time::Duration::from_millis(2));
                        let b = c.query("SELECT sum(bal), (SELECT count(*) FROM log) FROM acct").unwrap();
                        assert_eq!(a, b, "non repeatable read inside a transaction");
                        assert_eq!(a[0][0], Value::Int(ACCOUNTS * START));
                        c.execute("ROLLBACK").unwrap();
                    }
                    2 => {
                        // DDL churn: the catalog changes while others cache it
                        let t = format!("scratch{}", i % 5);
                        let _ = c.execute(&format!("CREATE TABLE IF NOT EXISTS {t} (a INTEGER, b INTEGER)"));
                        let _ = c.execute(&format!("INSERT INTO {t} VALUES ({i}, 1)"));
                        let _ = c.execute(&format!("CREATE INDEX IF NOT EXISTS ix_{t} ON {t} (a)"));
                        if i.is_multiple_of(7) {
                            let _ = c.execute(&format!("DROP TABLE IF EXISTS {t}"));
                        }
                    }
                    _ => {
                        let _ = c.execute("PRAGMA checkpoint");
                        thread::yield_now();
                    }
                }
            }
        }));
    }
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for h in helpers {
        h.join().unwrap();
    }
    assert_eq!(commits.load(Ordering::Relaxed), 360);
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT sum(bal) FROM acct"), rows(&[&[&(ACCOUNTS * START).to_string()]]));
    // every committed transfer left exactly one log row, with unique automatic row ids
    assert_eq!(q(&mut c, "SELECT count(*), count(DISTINCT id) FROM log"), rows(&[&["360", "360"]]));
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
    drop(c);
    drop(db);
    let db2 = Database::open(&path, cfg).unwrap();
    let mut c2 = db2.connect();
    assert_eq!(q(&mut c2, "SELECT sum(bal), (SELECT count(*) FROM log) FROM acct"), rows(&[&[&(ACCOUNTS * START).to_string(), "360"]]));
    assert_eq!(q(&mut c2, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

/// The commit marker is durable once it is in the log. An automatic checkpoint that fails
/// afterwards used to turn into an error from COMMIT even though the transaction had committed,
/// inviting the caller to repeat it.
#[test]
fn failed_automatic_checkpoint_does_not_fail_a_durable_commit() {
    let dir = TempDir::new("r4-ckpt-fail");
    let path = dir.file("f.qdb");
    let cfg = Config { sync: false, checkpoint_frames: 1, ..Config::default() };
    let db = Database::open(&path, cfg.clone()).unwrap();
    let mut c = db.connect();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)");
    db.pager().inject_checkpoint_failure();
    c.execute("INSERT INTO t VALUES (1, 1)").expect("the commit is durable; a failed maintenance checkpoint must not be reported as a failed commit");
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&["1"]]));
    assert_eq!(q(&mut c, "PRAGMA stats").iter().find(|r| r[0] == "checkpoint_failures").unwrap()[1], "1");
    // the next commit checkpoints normally and nothing was lost or duplicated
    c.execute("INSERT INTO t VALUES (2, 2)").unwrap();
    drop(c);
    drop(db);
    let db = Database::open(&path, cfg).unwrap();
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT id FROM t ORDER BY id"), rows(&[&["1"], &["2"]]));
}
