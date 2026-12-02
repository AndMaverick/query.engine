//! Crash safety: simulated power loss at every interesting point of a WAL commit, kill -9 of the
//! CLI mid-workload, and on-disk corruption. A crashed child is a real process abort.
mod common;
use common::*;
use query_engine::db::Database;
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

const BASE_ROWS: i64 = 40;
const FIRST_BATCH: i64 = 25;
const BIG_BATCH: i64 = 300;

fn insert_sql(from: i64, n: i64) -> String {
    let v: Vec<String> = (from..from + n).map(|i| format!("({i}, '{}')", format!("{i}-").repeat(60).chars().take(400).collect::<String>())).collect();
    format!("INSERT INTO t VALUES {}", v.join(","))
}

/// Entry point of the crashing child process: only runs when the parent set the environment.
#[test]
fn crash_child() {
    let Ok(path) = std::env::var("QE_CRASH_PATH") else { return };
    let cut: u64 = std::env::var("QE_CRASH_CUT").unwrap().parse().unwrap();
    let db = Database::open(&path, test_config()).unwrap();
    let mut c = db.connect();
    // A committed batch that stays in the WAL (never checkpointed), then the doomed commit.
    run(&mut c, &insert_sql(BASE_ROWS + 1, FIRST_BATCH));
    db.pager().inject_crash_after_wal_bytes(cut);
    let _ = c.execute(&insert_sql(BASE_ROWS + FIRST_BATCH + 1, BIG_BATCH));
    // Reached only if the injected crash did not fire: make that visible to the parent.
    std::process::exit(3);
}

fn run_child(path: &std::path::Path, cut: u64) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().unwrap())
        .args(["crash_child", "--exact", "--nocapture", "--test-threads=1"])
        .env("QE_CRASH_PATH", path)
        .env("QE_CRASH_CUT", cut.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
}

fn make_base(path: &std::path::Path) {
    let db = Database::open(path, test_config()).unwrap();
    let mut c = db.connect();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT); CREATE INDEX ts ON t (s)");
    run(&mut c, &insert_sql(1, BASE_ROWS));
}

#[test]
fn torn_wal_commit_is_never_visible() {
    let mut outcomes = Vec::new();
    for cut in [0u64, 1, 15, 16, 100, 4096, 4119, 5000, 20_000, 60_000, 100_000, u64::MAX - 1] {
        let dir = TempDir::new("crash");
        let path = dir.file("db.qdb");
        make_base(&path);
        let st = run_child(&path, cut);
        assert_eq!(st.signal(), Some(6), "child must abort (cut={cut}), got {st:?}");
        let db = Database::open(&path, test_config()).unwrap_or_else(|e| panic!("recovery failed at cut={cut}: {e}"));
        let mut c = db.connect();
        let n: i64 = q(&mut c, "SELECT count(*) FROM t")[0][0].parse().unwrap();
        let committed = BASE_ROWS + FIRST_BATCH;
        assert!(n == committed || n == committed + BIG_BATCH, "cut={cut}: {n} rows is neither before nor after the doomed commit");
        assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]), "cut={cut}");
        // The earlier commit that lived only in the WAL must have survived.
        assert_eq!(q(&mut c, &format!("SELECT count(*) FROM t WHERE id > {BASE_ROWS} AND id <= {committed}")), rows(&[&[&FIRST_BATCH.to_string()]]), "cut={cut}");
        // Index and table agree after recovery.
        let via_index = q(&mut c, "SELECT count(*) FROM t WHERE s >= ''");
        assert_eq!(via_index[0][0].parse::<i64>().unwrap(), n);
        // The database stays writable.
        run(&mut c, "INSERT INTO t VALUES (100000, 'after')");
        outcomes.push((cut, n == committed + BIG_BATCH));
    }
    // Commit visibility is monotone in the number of bytes that reached the log, with both
    // outcomes observed: partial writes lose the commit, a complete write keeps it.
    let first_durable = outcomes.iter().position(|o| o.1);
    assert!(first_durable.is_some() && first_durable != Some(0), "{outcomes:?}");
    assert!(outcomes[first_durable.unwrap()..].iter().all(|o| o.1), "{outcomes:?}");
    assert!(!outcomes[..first_durable.unwrap()].iter().any(|o| o.1), "{outcomes:?}");
    eprintln!("crash cut outcomes (cut bytes, commit durable): {outcomes:?}");
}

/// kill -9 the CLI while it commits autocommit inserts as fast as it can.
#[test]
fn kill_dash_9_during_writes() {
    let qe = env!("CARGO_BIN_EXE_qe");
    let dir = TempDir::new("kill9");
    let path = dir.file("db.qdb");
    {
        let db = Database::open(&path, test_config()).unwrap();
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT); CREATE INDEX ts ON t (s)");
    }
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let mut next_id = 1i64;
    let mut interrupted = 0;
    for round in 0..10 {
        let script: String = (next_id..next_id + 20_000).map(|i| format!("INSERT INTO t VALUES ({i}, 'payload-{i}');\n")).collect();
        let sf = dir.file(&format!("s{round}.sql"));
        std::fs::write(&sf, script).unwrap();
        let mut child = Command::new(qe).arg(&path).arg("-f").arg(&sf).arg("--no-sync").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40 + rng.below(250)));
        let _ = child.kill();
        let st = child.wait().unwrap();
        if st.signal() == Some(9) {
            interrupted += 1;
        }
        let db = Database::open(&path, test_config()).unwrap_or_else(|e| panic!("reopen after kill failed in round {round}: {e}"));
        let mut c = db.connect();
        assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]), "round {round}");
        // Statements committed one at a time in order, so the survivors are a prefix.
        let r = q(&mut c, "SELECT count(*), coalesce(max(id), 0) FROM t");
        let (n, mx): (i64, i64) = (r[0][0].parse().unwrap(), r[0][1].parse().unwrap());
        assert_eq!(n, mx, "round {round}: surviving rows must be a gap free prefix");
        assert_eq!(q(&mut c, "SELECT count(*) FROM t WHERE s >= ''")[0][0].parse::<i64>().unwrap(), n, "index agrees");
        next_id = mx + 1;
    }
    eprintln!("kill -9: {interrupted} of 10 rounds interrupted mid-run, {} rows survived in total", next_id - 1);
    assert!(interrupted >= 1, "the workload finished before every kill; raise the workload size");
    assert!(next_id > 1);
}

#[test]
fn corrupted_data_page_is_detected_not_trusted() {
    let dir = TempDir::new("corrupt");
    let path = dir.file("db.qdb");
    {
        let db = Database::open(&path, test_config()).unwrap();
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)");
        run(&mut c, &insert_sql(1, 200));
        db.checkpoint().unwrap();
    }
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(len >= 4096 * 4);
    let f = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, 4096 * 2 + 700).unwrap();
    b[0] ^= 0x5a;
    f.write_all_at(&b, 4096 * 2 + 700).unwrap();
    drop(f);
    // Either opening fails with a corruption error, or the integrity check names the damage.
    match Database::open(&path, test_config()) {
        Err(e) => assert_eq!(e.code(), "CORRUPTION"),
        Ok(db) => {
            let problems = db.integrity_check().unwrap();
            assert!(!problems.is_empty(), "a flipped byte went unnoticed");
            // Reading the damaged page must fail loudly, never return wrong data.
            let mut c = db.connect();
            let r = c.execute("SELECT count(*), sum(length(s)) FROM t").and_then(|o| o.rows());
            if let Err(e) = r {
                assert_eq!(e.code(), "CORRUPTION");
            }
        }
    }
}

#[test]
fn garbage_after_the_last_commit_in_the_wal_is_discarded() {
    let dir = TempDir::new("walgarbage");
    let path = dir.file("db.qdb");
    let wal = format!("{}-wal", path.display());
    make_base(&path);
    // The child commits one batch to the log and dies while writing the next one.
    assert_eq!(run_child(&path, 5000).signal(), Some(6));
    let mut data = std::fs::read(&wal).unwrap();
    assert!(data.len() > 16 + 4096, "the WAL should hold committed frames");
    data.extend(std::iter::repeat_n(0xAB, 3000));
    std::fs::write(&wal, data).unwrap();
    let db = Database::open(&path, test_config()).unwrap();
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&[&(BASE_ROWS + FIRST_BATCH).to_string()]]));
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn damage_before_a_later_commit_is_reported_as_corruption() {
    let dir = TempDir::new("walmid");
    let path = dir.file("db.qdb");
    let wal = format!("{}-wal", path.display());
    make_base(&path);
    // Both batches reach the log completely before the child dies.
    assert_eq!(run_child(&path, u64::MAX - 1).signal(), Some(6));
    let mut data = std::fs::read(&wal).unwrap();
    assert!(data.len() > 16 + 3 * 4200);
    data[16 + 100] ^= 0xff; // inside the first frame
    std::fs::write(&wal, data).unwrap();
    match Database::open(&path, test_config()) {
        Err(e) => assert_eq!(e.code(), "CORRUPTION"),
        Ok(_) => panic!("a damaged frame followed by later commits must not be silently dropped"),
    }
}

/// Frame numbers (0 based) of the log, with the commit sequence stored in each frame header.
fn wal_frame_seqs(data: &[u8]) -> Vec<u64> {
    let frame = 24 + 4096;
    (0..(data.len() - 16) / frame).map(|n| u64::from_le_bytes(data[16 + n * frame + 4..16 + n * frame + 12].try_into().unwrap())).collect()
}

/// Power loss can persist the tail of an unacknowledged commit (including its commit marker)
/// while an earlier frame of the same batch never reached the disk. That batch was never
/// acknowledged, so recovery must drop it and open; only damage before a LATER commit is
/// corruption.
#[test]
fn reordered_write_back_of_the_last_unacknowledged_commit_is_a_torn_tail_not_corruption() {
    let dir = TempDir::new("walreorder");
    let path = dir.file("db.qdb");
    let wal = format!("{}-wal", path.display());
    make_base(&path);
    assert_eq!(run_child(&path, u64::MAX - 1).signal(), Some(6));
    let mut data = std::fs::read(&wal).unwrap();
    let seqs = wal_frame_seqs(&data);
    let last = *seqs.last().unwrap();
    assert_eq!(last, 2, "two commits were written");
    let in_last: Vec<usize> = (0..seqs.len()).filter(|&i| seqs[i] == last).collect();
    assert!(in_last.len() > 4);
    let victim = in_last[in_last.len() / 2];
    data[16 + victim * (24 + 4096) + 24 + 100] ^= 0xff;
    std::fs::write(&wal, data).unwrap();
    let db = Database::open(&path, test_config()).expect("a damaged frame inside the final batch is a torn tail");
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&[&(BASE_ROWS + FIRST_BATCH).to_string()]]));
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

/// A crash in the middle of a checkpoint leaves the main file part old, part new (even with a
/// torn page) while the log is still complete. Recovery must replay the log over whatever the
/// main file holds and reach exactly the committed state.
#[test]
fn crash_in_the_middle_of_a_checkpoint_recovers_the_committed_state() {
    let dir = TempDir::new("ckpt-mid");
    let path = dir.file("db.qdb");
    let wal = format!("{}-wal", path.display());
    make_base(&path);
    let m0 = std::fs::read(&path).unwrap();
    let expected;
    let wal_bytes;
    {
        let db = Database::open(&path, test_config()).unwrap();
        let mut c = db.connect();
        run(&mut c, &insert_sql(BASE_ROWS + 1, 60));
        run(&mut c, "UPDATE t SET s = 'changed' WHERE id % 3 = 0");
        run(&mut c, "DELETE FROM t WHERE id % 7 = 0");
        run(&mut c, "CREATE TABLE u (a INTEGER)");
        run(&mut c, "INSERT INTO u VALUES (1), (2)");
        expected = (q(&mut c, "SELECT id, s FROM t ORDER BY id"), q(&mut c, "SELECT a FROM u ORDER BY a"));
        wal_bytes = std::fs::read(&wal).unwrap();
        assert!(wal_bytes.len() > 16 + 4120 * 4, "the commits must still be in the log");
        // db drops here: the checkpoint copies the log into the main file
    }
    let m1 = std::fs::read(&path).unwrap();
    assert!(m1.len() >= m0.len());
    let pages = m1.len() / 4096;
    let variants: Vec<(&str, Vec<u8>, bool)> = {
        let mut v = Vec::new();
        // (a) checkpoint finished writing and syncing the main file, log not yet reset
        v.push(("main new, log intact", m1.clone(), true));
        // (b) only every other page copied so far
        let mut half = m0.clone();
        half.resize(m1.len(), 0);
        for p in (0..pages).step_by(2) {
            half[p * 4096..(p + 1) * 4096].copy_from_slice(&m1[p * 4096..(p + 1) * 4096]);
        }
        v.push(("half the pages copied", half, true));
        // (c) a page torn in the middle of its write
        let mut torn = m0.clone();
        torn.resize(m1.len(), 0);
        for p in 1..pages {
            let (a, b) = (p * 4096, p * 4096 + 2048);
            torn[a..b].copy_from_slice(&m1[a..b]);
        }
        v.push(("torn pages", torn, true));
        // (d) main file complete, log already truncated to nothing
        v.push(("log reset", m1.clone(), false));
        // (e) main file complete, log holds only a fresh header (reset finished)
        v.push(("log reset with header", m1.clone(), false));
        v
    };
    for (name, main, with_log) in variants {
        let d2 = TempDir::new("ckpt-mid-v");
        let p2 = d2.file("db.qdb");
        std::fs::write(&p2, &main).unwrap();
        let w = if with_log {
            wal_bytes.clone()
        } else if name == "log reset" {
            Vec::new()
        } else {
            wal_bytes[..16].to_vec()
        };
        std::fs::write(format!("{}-wal", p2.display()), w).unwrap();
        let db = Database::open(&p2, test_config()).unwrap_or_else(|e| panic!("{name}: open failed: {e}"));
        let mut c = db.connect();
        assert_eq!((q(&mut c, "SELECT id, s FROM t ORDER BY id"), q(&mut c, "SELECT a FROM u ORDER BY a")), expected, "{name}");
        assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]), "{name}");
    }
}
