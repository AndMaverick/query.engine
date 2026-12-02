//! Cargo wrapper for the SQLite differential harness (tests/diff/diff.py). The harness
//! generates seeded random schemas, queries and DML, runs them on SQLite (Python's sqlite3
//! module is the oracle) and on `qe` under several planner and memory configurations, and
//! compares results. Any divergence fails the test.
//!
//! Default workload: seeds 0..12 at small scale and seed 9000 at large scale (spilling
//! configurations). Set QE_DIFF_SEEDS=lo:hi for a different small-scale range.
use std::process::Command;

fn harness(args: &[&str]) -> String {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/diff/diff.py");
    let out_dir = std::env::temp_dir().join(format!("qe-diff-out-{}", std::process::id()));
    let out = Command::new("python3").arg(&script).args(["--qe", env!("CARGO_BIN_EXE_qe"), "--out", out_dir.to_str().unwrap()]).args(args).output();
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            assert!(std::env::var("QE_SKIP_PYTHON").is_ok(), "python3 is required for the differential test ({e}); set QE_SKIP_PYTHON=1 to skip it explicitly");
            return String::new();
        }
    };
    let _ = std::fs::remove_dir_all(&out_dir);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success() && text.contains("divergences: 0"), "differential harness reported divergences or failed:\n{text}\n{}", String::from_utf8_lossy(&out.stderr));
    text
}

#[test]
fn small_scale_matches_sqlite() {
    let seeds = std::env::var("QE_DIFF_SEEDS").unwrap_or_else(|_| "0:12".into());
    let text = harness(&["--seeds", &seeds]);
    eprintln!("{}", text.lines().next().unwrap_or(""));
}

#[test]
fn large_scale_with_spilling_matches_sqlite() {
    let text = harness(&["--seeds", "9000:9001", "--scale", "large"]);
    eprintln!("{}", text.lines().next().unwrap_or(""));
}

#[test]
fn reopen_kill_and_checkpoint_between_chunks_matches_sqlite() {
    // Round IV: the data modification phase runs against a file that is closed (cleanly or with
    // SIGKILL), recovered and checkpointed between small chunks of the workload.
    let seeds = std::env::var("QE_DIFF_PERSIST_SEEDS").unwrap_or_else(|_| "300:312".into());
    let text = harness(&["--seeds", &seeds, "--persist", "--queries", "10"]);
    eprintln!("{}", text.lines().next().unwrap_or(""));
}
