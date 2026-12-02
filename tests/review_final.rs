//! Final acceptance review of the executors and cost model: regression tests for defects found.
mod common;
use common::*;

/// A ROWS frame offset near the top of the i64 range used to be added to the row index with
/// plain arithmetic: it panicked in debug builds and wrapped in release builds, so a frame such
/// as `CURRENT ROW AND 9223372036854775807 FOLLOWING` came back empty (NULL sums).
#[test]
fn rows_frame_with_a_huge_offset_does_not_overflow() {
    let dir = TempDir::new("rf-frame");
    let db = query_engine::db::Database::open(dir.file("d.qdb"), test_config()).unwrap();
    let mut c = db.connect();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)");
    run(&mut c, "INSERT INTO t VALUES (1,10),(2,20),(3,30),(4,40)");
    assert_eq!(
        q(&mut c, "SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 9223372036854775807 FOLLOWING) FROM t ORDER BY id"),
        rows(&[&["1", "100"], &["2", "90"], &["3", "70"], &["4", "40"]])
    );
    assert_eq!(
        q(&mut c, "SELECT id, count(*) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 9223372036854775807 FOLLOWING) FROM t ORDER BY id"),
        rows(&[&["1", "3"], &["2", "2"], &["3", "1"], &["4", "0"]])
    );
    assert_eq!(
        q(&mut c, "SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN 9223372036854775807 FOLLOWING AND UNBOUNDED FOLLOWING) FROM t ORDER BY id"),
        rows(&[&["1", "NULL"], &["2", "NULL"], &["3", "NULL"], &["4", "NULL"]])
    );
    assert_eq!(
        q(&mut c, "SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN 9223372036854775807 PRECEDING AND CURRENT ROW) FROM t ORDER BY id"),
        rows(&[&["1", "10"], &["2", "30"], &["3", "60"], &["4", "100"]])
    );
}
