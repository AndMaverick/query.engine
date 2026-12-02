//! Backward compatibility: a database file written by an earlier commit.
//!
//! `tests/fixtures/legacy_481128a/` holds a database and write ahead log produced by the `qe`
//! binary built from commit 481128a (the end to end and crash test commit, before the catalog
//! cache fix, the savepoint undo log and the Round IV recovery rule). `load.sql` is the script
//! that built the schema and data (a table with an index and a 20,000 byte overflow value, a
//! table with a unique index, deletes and updates); the process was then sent SIGKILL during a
//! stream of autocommit inserts, so the log holds 32 durable commits that were never
//! checkpointed. The expected values below were read from the same files with the 481128a
//! binary, not computed by the current engine.
mod common;
use common::*;
use query_engine::db::Database;

fn copy_fixture(dir: &TempDir) -> std::path::PathBuf {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy_481128a");
    for f in ["legacy.db", "legacy.db-wal"] {
        std::fs::copy(src.join(f), dir.file(f)).unwrap();
    }
    dir.file("legacy.db")
}

#[test]
fn database_and_log_written_by_an_earlier_commit_open_and_read_correctly() {
    let dir = TempDir::new("legacy");
    let path = copy_fixture(&dir);
    let db = Database::open(&path, test_config()).unwrap();
    assert_eq!(db.integrity_check().unwrap(), Vec::<String>::new());
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&["344"]]));
    assert_eq!(q(&mut c, "SELECT sum(v) FROM t"), rows(&[&["164709.5"]]));
    assert_eq!(q(&mut c, "SELECT length(big) FROM t WHERE big IS NOT NULL"), rows(&[&["20000"]]));
    assert_eq!(q(&mut c, "SELECT count(*) FROM t WHERE name = 'n7'"), rows(&[&["6"]]));
    // the 20 rows of the load script plus the 32 autocommit inserts that reached the log
    assert_eq!(q(&mut c, "SELECT count(*), max(k) FROM u"), rows(&[&["52", "1031"]]));
    assert_eq!(q(&mut c, "SELECT count(*) FROM u WHERE s = 'k31'"), rows(&[&["1"]]));
}

#[test]
fn an_earlier_file_accepts_new_writes_ddl_and_a_checkpoint_and_reopens() {
    let dir = TempDir::new("legacy-write");
    let path = copy_fixture(&dir);
    {
        let db = Database::open(&path, test_config()).unwrap();
        let mut c = db.connect();
        run(&mut c, "INSERT INTO u VALUES (-1, 'written by the current build')");
        run(&mut c, "CREATE INDEX u_k ON u (k)");
        run(&mut c, "UPDATE t SET v = 0 WHERE id = 1");
        run(&mut c, "PRAGMA checkpoint");
        run(&mut c, "INSERT INTO u VALUES (-2, 'after the checkpoint')");
    }
    let db = Database::open(&path, test_config()).unwrap();
    assert_eq!(db.integrity_check().unwrap(), Vec::<String>::new());
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT count(*) FROM u"), rows(&[&["54"]]));
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&["344"]]));
    assert_eq!(q(&mut c, "SELECT min(k) FROM u"), rows(&[&["-2"]]));
}
