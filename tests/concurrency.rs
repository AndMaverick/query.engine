//! Concurrency and isolation tests: snapshot isolation, single writer serialisation,
//! stale snapshot detection, abandoned transactions, and an invariant preserving workload.
mod common;
use common::*;
use query_engine::db::{Config, Database};
use query_engine::value::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

fn open(dir: &TempDir) -> Arc<Database> {
    Database::open(dir.file("c.qdb"), test_config()).unwrap()
}

fn one_int(c: &mut query_engine::db::Connection, sql: &str) -> i64 {
    match &c.query(sql).unwrap()[0][0] {
        Value::Int(i) => *i,
        other => panic!("expected integer from {sql}, got {other:?}"),
    }
}

#[test]
fn uncommitted_writes_are_invisible_and_rollback_leaves_nothing() {
    let dir = TempDir::new("conc-vis");
    let db = open(&dir);
    let mut a = db.connect();
    let mut b = db.connect();
    run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES (1, 10);");
    run(&mut a, "BEGIN; INSERT INTO t VALUES (2, 20); UPDATE t SET v = 11 WHERE id = 1;");
    // The writer sees its own changes, another connection sees none of them.
    assert_eq!(q(&mut a, "SELECT id, v FROM t ORDER BY id"), rows(&[&["1", "11"], &["2", "20"]]));
    assert_eq!(q(&mut b, "SELECT id, v FROM t ORDER BY id"), rows(&[&["1", "10"]]));
    run(&mut a, "ROLLBACK");
    assert_eq!(q(&mut b, "SELECT id, v FROM t ORDER BY id"), rows(&[&["1", "10"]]));
    assert_eq!(q(&mut a, "SELECT id, v FROM t ORDER BY id"), rows(&[&["1", "10"]]));
    run(&mut a, "BEGIN; INSERT INTO t VALUES (3, 30); COMMIT");
    assert_eq!(q(&mut b, "SELECT count(*) FROM t"), rows(&[&["2"]]));
    assert_eq!(q(&mut a, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn repeatable_read_inside_a_transaction() {
    let dir = TempDir::new("conc-rr");
    let db = open(&dir);
    let mut a = db.connect();
    let mut b = db.connect();
    run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES (1, 1);");
    run(&mut a, "BEGIN");
    assert_eq!(q(&mut a, "SELECT sum(v) FROM t"), rows(&[&["1"]]));
    run(&mut b, "INSERT INTO t VALUES (2, 100); UPDATE t SET v = 5 WHERE id = 1");
    // a keeps its snapshot even though b committed twice.
    assert_eq!(q(&mut a, "SELECT sum(v) FROM t"), rows(&[&["1"]]));
    run(&mut a, "COMMIT");
    assert_eq!(q(&mut a, "SELECT sum(v) FROM t"), rows(&[&["105"]]));
}

#[test]
fn stale_snapshot_write_is_rejected_and_retry_succeeds() {
    let dir = TempDir::new("conc-stale");
    let db = open(&dir);
    let mut a = db.connect();
    let mut b = db.connect();
    run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES (1, 1);");
    run(&mut a, "BEGIN");
    assert_eq!(q(&mut a, "SELECT v FROM t WHERE id = 1"), rows(&[&["1"]]));
    run(&mut b, "UPDATE t SET v = 2 WHERE id = 1");
    // a would be overwriting a value it never saw: lost update prevented.
    assert_eq!(err(&mut a, "UPDATE t SET v = v + 10 WHERE id = 1"), "TXN");
    run(&mut a, "ROLLBACK");
    run(&mut a, "BEGIN; UPDATE t SET v = v + 10 WHERE id = 1; COMMIT");
    assert_eq!(q(&mut b, "SELECT v FROM t"), rows(&[&["12"]]));
}

#[test]
fn abandoned_write_transaction_releases_the_writer() {
    let dir = TempDir::new("conc-drop");
    let db = open(&dir);
    {
        let mut a = db.connect();
        run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY)");
        run(&mut a, "BEGIN; INSERT INTO t VALUES (1)");
        // Connection dropped with an open write transaction.
    }
    let mut b = db.connect();
    run(&mut b, "INSERT INTO t VALUES (2)");
    assert_eq!(q(&mut b, "SELECT id FROM t"), rows(&[&["2"]]));
}

#[test]
fn writer_wait_honours_the_statement_timeout() {
    let dir = TempDir::new("conc-wait");
    let db = open(&dir);
    let mut a = db.connect();
    let mut b = db.connect();
    run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY)");
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1)");
    run(&mut b, "SET statement_timeout = 150");
    let t = Instant::now();
    assert_eq!(err(&mut b, "INSERT INTO t VALUES (2)"), "TXN");
    assert!(t.elapsed() >= Duration::from_millis(100) && t.elapsed() < Duration::from_secs(5));
    run(&mut a, "COMMIT");
    run(&mut b, "INSERT INTO t VALUES (2)");
    assert_eq!(q(&mut b, "SELECT count(*) FROM t"), rows(&[&["2"]]));
}

#[test]
fn blocked_writer_proceeds_after_commit() {
    let dir = TempDir::new("conc-block");
    let db = open(&dir);
    let mut a = db.connect();
    run(&mut a, "CREATE TABLE t (id INTEGER PRIMARY KEY)");
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1)");
    let db2 = db.clone();
    let h = thread::spawn(move || {
        let mut b = db2.connect();
        let t = Instant::now();
        run(&mut b, "INSERT INTO t VALUES (2)");
        t.elapsed()
    });
    thread::sleep(Duration::from_millis(300));
    run(&mut a, "COMMIT");
    let waited = h.join().unwrap();
    assert!(waited >= Duration::from_millis(250), "second writer should have waited, waited {waited:?}");
    assert_eq!(q(&mut a, "SELECT id FROM t ORDER BY id"), rows(&[&["1"], &["2"]]));
}

#[test]
fn many_connections_insert_without_loss_or_duplication() {
    let dir = TempDir::new("conc-many");
    let db = open(&dir);
    {
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, w INTEGER, n INTEGER UNIQUE)");
    }
    const THREADS: i64 = 12;
    const PER: i64 = 150;
    let start = Arc::new(Barrier::new(THREADS as usize));
    let hs: Vec<_> = (0..THREADS)
        .map(|w| {
            let db = db.clone();
            let start = start.clone();
            thread::spawn(move || {
                let mut c = db.connect();
                start.wait();
                for i in 0..PER {
                    // Unique `n` per row, so any lost or doubled statement shows in the final counts.
                    c.execute_params("INSERT INTO t (w, n) VALUES (?, ?)", &[Value::Int(w), Value::Int(w * 1000 + i)]).unwrap();
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let mut c = db.connect();
    assert_eq!(one_int(&mut c, "SELECT count(*) FROM t"), THREADS * PER);
    assert_eq!(one_int(&mut c, "SELECT count(DISTINCT n) FROM t"), THREADS * PER);
    assert_eq!(one_int(&mut c, "SELECT count(DISTINCT id) FROM t"), THREADS * PER);
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

/// Bank transfer workload: writers move money between accounts inside explicit transactions,
/// retrying on stale snapshot errors, while readers continuously verify that the total is
/// constant in every snapshot they observe. Any isolation violation shows as a wrong total.
#[test]
fn transfers_preserve_the_invariant_under_concurrent_readers() {
    let dir = TempDir::new("conc-bank");
    let db = open(&dir);
    const ACCOUNTS: i64 = 20;
    const START: i64 = 1000;
    {
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE acct (id INTEGER PRIMARY KEY, bal INTEGER NOT NULL)");
        for i in 0..ACCOUNTS {
            c.execute_params("INSERT INTO acct VALUES (?, ?)", &[Value::Int(i), Value::Int(START)]).unwrap();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let retries = Arc::new(AtomicU64::new(0));
    let commits = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicU64::new(0));

    let writers: Vec<_> = (0..4u64)
        .map(|w| {
            let (db, retries, commits) = (db.clone(), retries.clone(), commits.clone());
            thread::spawn(move || {
                let mut c = db.connect();
                let mut rng = Rng(0x9E3779B97F4A7C15 ^ (w + 1));
                for _ in 0..150 {
                    let from = rng.below(ACCOUNTS as u64) as i64;
                    let mut to = rng.below(ACCOUNTS as u64) as i64;
                    if to == from {
                        to = (to + 1) % ACCOUNTS;
                    }
                    let amt = 1 + rng.below(50) as i64;
                    loop {
                        c.execute("BEGIN").unwrap();
                        let r = (|| -> query_engine::error::Result<()> {
                            let bal = match &c.execute_params("SELECT bal FROM acct WHERE id = ?", &[Value::Int(from)])?.rows()?[0][0] {
                                Value::Int(b) => *b,
                                _ => unreachable!(),
                            };
                            if bal >= amt {
                                c.execute_params("UPDATE acct SET bal = bal - ? WHERE id = ?", &[Value::Int(amt), Value::Int(from)])?;
                                c.execute_params("UPDATE acct SET bal = bal + ? WHERE id = ?", &[Value::Int(amt), Value::Int(to)])?;
                            }
                            c.execute("COMMIT")?;
                            Ok(())
                        })();
                        match r {
                            Ok(()) => {
                                commits.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            Err(e) if e.code() == "TXN" => {
                                retries.fetch_add(1, Ordering::Relaxed);
                                let _ = c.execute("ROLLBACK");
                            }
                            Err(e) => panic!("unexpected error: {e}"),
                        }
                    }
                }
            })
        })
        .collect();

    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (db, stop, reads) = (db.clone(), stop.clone(), reads.clone());
            thread::spawn(move || {
                let mut c = db.connect();
                while !stop.load(Ordering::Relaxed) {
                    let r = c.query("SELECT sum(bal), count(*), min(bal) FROM acct").unwrap();
                    assert_eq!(r[0][0], Value::Int(ACCOUNTS * START), "reader saw a torn snapshot");
                    assert_eq!(r[0][1], Value::Int(ACCOUNTS));
                    assert!(matches!(r[0][2], Value::Int(m) if m >= 0), "negative balance observed");
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(commits.load(Ordering::Relaxed), 600);
    assert!(reads.load(Ordering::Relaxed) > 0);
    let mut c = db.connect();
    assert_eq!(one_int(&mut c, "SELECT sum(bal) FROM acct"), ACCOUNTS * START);
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
    eprintln!("bank workload: {} commits, {} stale snapshot retries, {} reader checks", commits.load(Ordering::Relaxed), retries.load(Ordering::Relaxed), reads.load(Ordering::Relaxed));
}

#[test]
fn long_reader_is_not_disturbed_by_checkpoints_and_writes() {
    let dir = TempDir::new("conc-long");
    let cfg = Config { sync: false, checkpoint_frames: 20, ..Config::default() };
    let db = Database::open(dir.file("c.qdb"), cfg).unwrap();
    let mut w = db.connect();
    run(&mut w, "CREATE TABLE t (id INTEGER PRIMARY KEY, pad TEXT)");
    for i in 0..300 {
        w.execute_params("INSERT INTO t (pad) VALUES (?)", &[Value::text(&"x".repeat(200 + i % 7))]).unwrap();
    }
    let mut r = db.connect();
    r.execute("BEGIN").unwrap();
    assert_eq!(one_int(&mut r, "SELECT count(*) FROM t"), 300);
    // Enough writes to trigger several automatic checkpoints while r holds its snapshot.
    for i in 0..400 {
        w.execute_params("INSERT INTO t (pad) VALUES (?)", &[Value::text(&"y".repeat(150 + i % 5))]).unwrap();
        if i % 50 == 0 {
            w.execute("DELETE FROM t WHERE id % 7 = 0 AND id < 100").unwrap();
        }
    }
    // The old snapshot is unchanged and fully readable.
    assert_eq!(one_int(&mut r, "SELECT count(*) FROM t"), 300);
    assert_eq!(one_int(&mut r, "SELECT count(*) FROM t WHERE pad LIKE 'y%'"), 0);
    r.execute("COMMIT").unwrap();
    assert!(one_int(&mut r, "SELECT count(*) FROM t WHERE pad LIKE 'y%'") == 400);
    assert_eq!(q(&mut r, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn concurrent_ddl_and_queries_stay_consistent() {
    let dir = TempDir::new("conc-ddl");
    let db = open(&dir);
    {
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE base (id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO base VALUES (1,1),(2,2),(3,3);");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(AtomicU64::new(0));
    let reader = {
        let (db, stop, seen) = (db.clone(), stop.clone(), seen.clone());
        thread::spawn(move || {
            let mut c = db.connect();
            while !stop.load(Ordering::Relaxed) {
                // base always exists and is always whole; scratch tables come and go.
                assert_eq!(c.query("SELECT sum(v) FROM base").unwrap()[0][0], Value::Int(6));
                seen.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    // Make sure the reader is running before and after the DDL storm.
    while seen.load(Ordering::Relaxed) == 0 {
        thread::sleep(Duration::from_millis(1));
    }
    let mut c = db.connect();
    for i in 0..40 {
        run(&mut c, &format!("CREATE TABLE s{i} (a INTEGER, b TEXT); CREATE INDEX s{i}_a ON s{i} (a); INSERT INTO s{i} VALUES (1,'a'),(2,'b');"));
        if i >= 3 {
            run(&mut c, &format!("DROP TABLE s{}", i - 3));
        }
    }
    let before = seen.load(Ordering::Relaxed);
    while seen.load(Ordering::Relaxed) == before {
        thread::sleep(Duration::from_millis(1));
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn committed_work_survives_reopen_after_concurrent_load() {
    let dir = TempDir::new("conc-reopen");
    {
        let db = open(&dir);
        {
            let mut c = db.connect();
            run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, w INTEGER)");
        }
        let hs: Vec<_> = (0..4)
            .map(|w| {
                let db = db.clone();
                thread::spawn(move || {
                    let mut c = db.connect();
                    for _ in 0..100 {
                        c.execute_params("INSERT INTO t (w) VALUES (?)", &[Value::Int(w)]).unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
    }
    let db = open(&dir);
    let mut c = db.connect();
    assert_eq!(one_int(&mut c, "SELECT count(*) FROM t"), 400);
    assert_eq!(q(&mut c, "SELECT w, count(*) FROM t GROUP BY w ORDER BY w"), rows(&[&["0", "100"], &["1", "100"], &["2", "100"], &["3", "100"]]));
}
