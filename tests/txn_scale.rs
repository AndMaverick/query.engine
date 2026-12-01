//! Regression tests for statement savepoints inside large transactions. An earlier version
//! copied every dirty page reference of the transaction at the start of each statement, so
//! the cost of a statement grew with the size of the transaction (300000 single row inserts
//! in one transaction took 20.9 s before the fix and 8.5 s after, measured through `qe`).
mod common;
use common::*;
use query_engine::value::Value;

#[test]
fn savepoint_cost_is_proportional_to_the_statement_not_the_transaction() {
    use query_engine::db::{Config, Database};
    use query_engine::storage::page::{Page, T_LEAF};
    use query_engine::storage::pager::PageRead;
    let dir = TempDir::new("txn-sp");
    let db = Database::open(dir.file("s.qdb"), Config { sync: false, ..Config::default() }).unwrap();
    let tx = db.pager().begin_write().unwrap();
    let mut ids = Vec::new();
    for _ in 0..5000 {
        ids.push(tx.alloc_page(T_LEAF).unwrap());
    }
    assert!(tx.dirty_pages() >= 5000);
    let mut marked = Page::zeroed();
    marked.set_kind(T_LEAF);
    marked.set_u32(8, 0xDEAD_BEEF);
    let sp = tx.savepoint();
    assert_eq!(tx.savepoint_saved_pages(), 0, "taking a savepoint must not copy the transaction");
    tx.write_page(ids[10], marked.clone()).unwrap();
    tx.write_page(ids[10], marked.clone()).unwrap();
    tx.write_page(ids[20], marked).unwrap();
    let fresh = tx.alloc_page(T_LEAF).unwrap();
    assert_eq!(tx.savepoint_saved_pages(), 3, "one saved image per page touched, however often it is rewritten");
    let before = tx.dirty_pages();
    assert!(tx.rollback_to(sp));
    assert_eq!(tx.dirty_pages(), before - 1, "the page allocated after the savepoint leaves the transaction");
    assert_eq!(tx.read_page(ids[10]).unwrap().u32_at(8), 0);
    assert_eq!(tx.read_page(ids[20]).unwrap().u32_at(8), 0);
    let _ = fresh;
}

#[test]
fn failed_statement_in_a_large_transaction_restores_exactly_its_own_changes() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, u INTEGER UNIQUE, pad TEXT)");
    run(&mut c, "CREATE INDEX t_pad ON t (pad)");
    run(&mut c, "BEGIN");
    for i in 0..3000 {
        c.execute_params("INSERT INTO t VALUES (?, ?, ?)", &[Value::Int(i), Value::Int(i), Value::text(&format!("{:0>60}", i))]).unwrap();
    }
    // 4000 rows are inserted (dirtying many new pages, splitting leaves) and then the last
    // one violates the unique constraint: everything this statement did must disappear.
    let mut values: Vec<String> = (10_000..14_000).map(|i| format!("({i}, {i}, '{:0>60}')", i)).collect();
    values.push("(20000, 5, 'dup')".into());
    assert_eq!(err(&mut c, &format!("INSERT INTO t VALUES {}", values.join(","))), "CONSTRAINT");
    assert_eq!(q(&mut c, "SELECT count(*), min(id), max(id) FROM t"), rows(&[&["3000", "0", "2999"]]));
    // A failed update and delete in the same transaction.
    assert_eq!(err(&mut c, "UPDATE t SET u = 7 WHERE id < 1000"), "CONSTRAINT");
    assert_eq!(q(&mut c, "SELECT count(*) FROM t WHERE u = id"), rows(&[&["3000"]]));
    run(&mut c, "DELETE FROM t WHERE id >= 1000");
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (500, 99999, 'dup pk')"), "CONSTRAINT");
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&["1000"]]));
    run(&mut c, "COMMIT");
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&["1000"]]));
    assert_eq!(q(&mut c, "SELECT count(*) FROM t WHERE pad LIKE '0%'"), rows(&[&["1000"]]));
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}
