//! Proves that tools/measure.sh reports failed steps through its exit status, including when
//! the failing command's output goes through a pipe (the original defect was a pipeline that
//! swallowed the status of `cargo test` and `cargo bench`).
mod common;
use common::TempDir;
use std::process::{Command, Output};

fn run(args: &[&str], test_cmd: &str, bench_cmd: &str) -> (Output, String) {
    let d = TempDir::new("measure");
    let out = Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tools/measure.sh"))
        .args(args)
        .env("QE_MEASURE_OUT_DIR", d.path())
        .env("QE_MEASURE_TEST_CMD", test_cmd)
        .env("QE_MEASURE_BENCH_CMD", bench_cmd)
        .output()
        .unwrap();
    let record: String = std::fs::read_dir(d.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("measurement-"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    (out, record)
}

#[test]
fn success_exits_zero() {
    let (o, rec) = run(&[], "echo tests fine", "echo bench fine");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    assert!(rec.contains("RESULT: ok") && rec.contains("tests fine") && rec.contains("bench fine"));
}

#[test]
fn failing_tests_make_the_script_fail_even_through_a_pipe() {
    let (o, rec) = run(&["--no-bench"], "echo 'test result: FAILED. 1 failed'; exit 101", "true");
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stdout));
    assert!(rec.contains("FAILED with exit status 101") && rec.contains("RESULT: FAILED"), "{rec}");
}

#[test]
fn failing_benchmark_makes_the_script_fail_even_through_a_pipe() {
    let (o, rec) = run(&["--no-tests"], "true", "echo partial output; exit 3");
    assert_eq!(o.status.code(), Some(1));
    assert!(rec.contains("FAILED with exit status 3") && rec.contains("partial output"), "{rec}");
}

#[test]
fn a_failure_in_one_step_does_not_hide_the_other_step() {
    let (o, rec) = run(&[], "exit 5", "echo bench ran");
    assert_eq!(o.status.code(), Some(1));
    assert!(rec.contains("bench ran") && rec.contains("FAILED with exit status 5"), "{rec}");
}

#[test]
fn unknown_option_is_a_usage_error() {
    let (o, _) = run(&["--bogus"], "true", "true");
    assert_eq!(o.status.code(), Some(2));
}
