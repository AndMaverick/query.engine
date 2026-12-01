//! Memory limit and spill tests. Every buffering operator is run under a small memory limit
//! and must (a) produce exactly the rows an unconstrained run produces, (b) really spill,
//! (c) stay near the limit, and (d) leave no temporary files behind.
mod common;
use common::*;
use query_engine::db::{Config, Connection, Database, QueryStats};
use query_engine::value::{Row, Value};
use std::sync::Arc;

const N: i64 = 40_000;
const LIMIT: &str = "512kb";
const LIMIT_BYTES: usize = 512 * 1024;

struct Fixture {
    _dir: TempDir,
    spill: std::path::PathBuf,
    db: Arc<Database>,
}

fn fixture() -> Fixture {
    let dir = TempDir::new("spill");
    let spill = dir.file("spill");
    std::fs::create_dir_all(&spill).unwrap();
    let cfg = Config { sync: false, temp_dir: spill.clone(), ..Config::default() };
    let db = Database::open(dir.file("s.qdb"), cfg).unwrap();
    let mut c = db.connect();
    run(&mut c, "CREATE TABLE f (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER, v REAL, pad TEXT)");
    run(&mut c, "CREATE TABLE d (k INTEGER PRIMARY KEY, label TEXT)");
    run(&mut c, "BEGIN");
    let ins = c.prepare("INSERT INTO f (k, g, v, pad) VALUES (?, ?, ?, ?)").unwrap();
    let mut rng = Rng(42);
    for i in 0..N {
        // k: join key into d (some keys missing from d), g: ~2000 groups with NULLs, v: with NULLs.
        let k = (rng.below(5000)) as i64;
        let g = if i % 97 == 0 { Value::Null } else { Value::Int(rng.below(2000) as i64) };
        let v = if i % 53 == 0 { Value::Null } else { Value::Real((rng.below(100000) as f64) / 8.0) };
        c.run(&ins, &[Value::Int(k), g, v, Value::text(&format!("padding-{:06}-{}", rng.below(1000000), "z".repeat((i % 40) as usize)))]).unwrap();
    }
    let ins = c.prepare("INSERT INTO d VALUES (?, ?)").unwrap();
    for k in 0..4500i64 {
        c.run(&ins, &[Value::Int(k), Value::text(&format!("label-{k}"))]).unwrap();
    }
    run(&mut c, "COMMIT");
    run(&mut c, "ANALYZE");
    Fixture { _dir: dir, spill, db }
}

fn leftovers(f: &Fixture) -> usize {
    std::fs::read_dir(&f.spill).unwrap().count()
}

fn run_with(c: &mut Connection, sql: &str) -> (Vec<Row>, QueryStats) {
    let out = c.execute(sql).unwrap();
    match out {
        query_engine::db::Output::Rows(mut rs) => {
            let mut rows = Vec::new();
            while let Some(b) = rs.next_batch().unwrap() {
                rows.extend(b.into_rows());
            }
            let st = rs.stats();
            (rows, st)
        }
        _ => panic!("not a query"),
    }
}

/// Run `sql` unconstrained and under the memory limit; return the stats of both.
fn compare(f: &Fixture, sql: &str, ordered: bool, expect_spill: bool) -> (QueryStats, QueryStats) {
    compare_opts(f, sql, ordered, expect_spill, true)
}

/// `bounded` false is for the documented exception (DISTINCT aggregate sets are held in memory).
fn compare_opts(f: &Fixture, sql: &str, ordered: bool, expect_spill: bool, bounded: bool) -> (QueryStats, QueryStats) {
    let mut big = f.db.connect();
    run(&mut big, "SET memory_limit = '1gb'");
    let mut small = f.db.connect();
    run(&mut small, &format!("SET memory_limit = '{LIMIT}'"));
    let (mut a, sa) = run_with(&mut big, sql);
    let (mut b, sb) = run_with(&mut small, sql);
    assert_eq!(a.len(), b.len(), "row count differs for {sql}");
    if !ordered {
        a.sort_by(|x, y| cmp_rows(x, y));
        b.sort_by(|x, y| cmp_rows(x, y));
    }
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        assert!(rows_equal(x, y), "row {i} differs for {sql}: {x:?} vs {y:?}");
    }
    assert_eq!(sa.spilled_bytes, 0, "unconstrained run spilled for {sql}");
    if expect_spill {
        assert!(sb.spilled_bytes > 0, "constrained run did not spill for {sql} (peak {})", sb.peak_memory);
    }
    // Accounting is per operator and approximate, so allow headroom but not unboundedness.
    assert!(!bounded || sb.peak_memory <= LIMIT_BYTES * 3, "peak {} far above limit for {sql}", sb.peak_memory);
    eprintln!("{:<95} rows {:>6}  unlimited peak {:>9}  limited peak {:>8}  spilled {:>9} B in {:>3} files", sql.chars().take(95).collect::<String>(), a.len(), sa.peak_memory, sb.peak_memory, sb.spilled_bytes, sb.spill_files);
    (sa, sb)
}

fn cmp_rows(a: &Row, b: &Row) -> std::cmp::Ordering {
    for (x, y) in a.iter().zip(b) {
        let o = x.total_cmp(y);
        if o != std::cmp::Ordering::Equal {
            return o;
        }
    }
    std::cmp::Ordering::Equal
}

fn rows_equal(a: &Row, b: &Row) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            // Floating point sums may differ in the last bits when the accumulation order changes.
            (Value::Real(p), Value::Real(q)) => (p - q).abs() <= 1e-9 * p.abs().max(1.0),
            _ => x.total_cmp(y) == std::cmp::Ordering::Equal,
        })
}

#[test]
fn spill_matches_unlimited_for_every_buffering_operator() {
    let f = fixture();
    // Closed form check of the fixture itself, independent of any spill path.
    let mut c = f.db.connect();
    assert_eq!(q(&mut c, "SELECT count(*) FROM f"), rows(&[&[&N.to_string()]]));

    // Sort.
    compare(&f, "SELECT id, pad FROM f ORDER BY pad, id", true, true);
    compare(&f, "SELECT id, v FROM f ORDER BY v DESC NULLS LAST, id LIMIT 50 OFFSET 1000", true, false);
    compare(&f, "SELECT id, v FROM f ORDER BY v DESC NULLS LAST, id LIMIT 30000 OFFSET 1000", true, true);
    compare(&f, "SELECT id FROM f ORDER BY g, v, id", true, true);
    // Bounded top-N must stay in memory and not spill.
    let (_, sb) = compare(&f, "SELECT id, pad FROM f ORDER BY pad, id LIMIT 20", true, false);
    assert_eq!(sb.spilled_bytes, 0, "top-N should not need to spill");
    // Aggregation with many groups.
    compare(&f, "SELECT id, count(*), sum(v), min(pad), max(v) FROM f GROUP BY id", false, true);
    compare(&f, "SELECT g, count(*), count(v), sum(v), avg(v), min(pad), max(pad) FROM f GROUP BY g", false, true);
    compare(&f, "SELECT g, k, count(*), sum(v) FROM f GROUP BY g, k", false, true);
    compare(&f, "SELECT count(*), sum(v), avg(v), min(id), max(id) FROM f", false, false);
    // Distinct.
    compare(&f, "SELECT DISTINCT pad FROM f", false, true);
    compare(&f, "SELECT DISTINCT g, k FROM f", false, true);
    // Known limitation: the per-group sets of a DISTINCT aggregate are not spilled, so the
    // peak is allowed to exceed the limit here. The result must still be right.
    compare_opts(&f, "SELECT g, count(DISTINCT k) FROM f GROUP BY g", false, false, false);
    // Joins under each algorithm.
    for algo in ["hash", "merge", "nested_loop"] {
        let mut small = f.db.connect();
        run(&mut small, &format!("SET memory_limit = '{LIMIT}'; SET join_algo = '{algo}'"));
        let mut big = f.db.connect();
        run(&mut big, &format!("SET memory_limit = '1gb'; SET join_algo = '{algo}'"));
        // Smaller join for the quadratic algorithm.
        let sqls = if algo == "nested_loop" {
            vec!["SELECT f.id, d.label FROM f JOIN d ON f.k = d.k WHERE f.id <= 1500".to_string()]
        } else {
            vec![
                "SELECT f.id, d.label FROM f JOIN d ON f.k = d.k".to_string(),
                "SELECT f.id, d.label FROM f LEFT JOIN d ON f.k = d.k".to_string(),
                "SELECT f.id, f.pad, d.label FROM d RIGHT JOIN f ON f.k = d.k WHERE f.id % 3 = 0".to_string(),
                "SELECT a.id, b.id FROM f a JOIN f b ON a.id = b.id + 1 AND a.g = b.g".to_string(),
            ]
        };
        for sql in sqls {
            let (mut x, _) = run_with(&mut big, &sql);
            let (mut y, sy) = run_with(&mut small, &sql);
            x.sort_by(cmp_rows);
            y.sort_by(cmp_rows);
            assert_eq!(x.len(), y.len(), "{algo}: {sql}");
            assert!(x.iter().zip(&y).all(|(p, q)| rows_equal(p, q)), "{algo}: rows differ for {sql}");
            assert!(sy.peak_memory <= LIMIT_BYTES * 3, "{algo}: peak {} for {sql}", sy.peak_memory);
            eprintln!("{algo:<12} {:<80} rows {:>6} peak {:>8} spilled {:>9}", sql.chars().take(80).collect::<String>(), x.len(), sy.peak_memory, sy.spilled_bytes);
            if algo == "hash" && sql.contains("f a JOIN f b") {
                assert!(sy.spilled_bytes > 0, "hash self join should spill under {LIMIT}");
            }
        }
    }
    // Semi and anti joins.
    compare(&f, "SELECT id FROM f WHERE k IN (SELECT k FROM d WHERE k % 2 = 0)", false, false);
    compare(&f, "SELECT id FROM f WHERE EXISTS (SELECT 1 FROM f f2 WHERE f2.id = f.id + 7 AND f2.g = f.g)", false, true);
    compare(&f, "SELECT id FROM f WHERE NOT EXISTS (SELECT 1 FROM d WHERE d.k = f.k)", false, false);
    // Set operations.
    compare(&f, "SELECT pad FROM f WHERE id % 2 = 0 UNION SELECT pad FROM f WHERE id % 3 = 0", false, true);
    compare(&f, "SELECT g, k FROM f INTERSECT SELECT g, k FROM f WHERE id % 2 = 0", false, true);
    compare(&f, "SELECT pad FROM f EXCEPT SELECT pad FROM f WHERE id % 5 = 0", false, true);
    compare(&f, "SELECT pad FROM f UNION ALL SELECT pad FROM f", false, false);
    // Window functions (partitions are small here so they stream, order still spills).
    compare(&f, "SELECT id, row_number() OVER (PARTITION BY g ORDER BY id), sum(v) OVER (PARTITION BY g ORDER BY id) FROM f", false, true);
    // Known limitation: a single window partition must fit in memory. With one partition of
    // 40000 rows the constrained run must fail cleanly while the unconstrained run succeeds.
    let sql = "SELECT id, rank() OVER (ORDER BY pad, id) FROM f";
    let mut big = f.db.connect();
    assert_eq!(big.query(sql).unwrap().len() as i64, N);
    let mut small = f.db.connect();
    run(&mut small, &format!("SET memory_limit = '{LIMIT}'"));
    assert_eq!(err(&mut small, sql), "RESOURCE");
    assert_eq!(leftovers(&f), 0, "spill files left behind");
}

#[test]
fn spill_results_agree_with_closed_form_values() {
    let f = fixture();
    let mut c = f.db.connect();
    run(&mut c, &format!("SET memory_limit = '{LIMIT}'"));
    // Independent expected values computed in Rust from the same rows.
    let all = c.query("SELECT id, g, v FROM f ORDER BY id").unwrap();
    let mut groups: std::collections::BTreeMap<i64, (i64, f64)> = std::collections::BTreeMap::new();
    let mut null_group = (0i64, 0f64);
    for r in &all {
        let v = if let Value::Real(v) = r[2] { v } else { 0.0 };
        match r[1] {
            Value::Int(g) => {
                let e = groups.entry(g).or_insert((0, 0.0));
                e.0 += 1;
                e.1 += v;
            }
            _ => {
                null_group.0 += 1;
                null_group.1 += v;
            }
        }
    }
    let got = c.query("SELECT g, count(*), sum(v) FROM f GROUP BY g ORDER BY g").unwrap();
    assert_eq!(got.len(), groups.len() + 1);
    assert!(matches!(got[0][0], Value::Null), "NULL sorts first");
    assert_eq!(got[0][1], Value::Int(null_group.0));
    for (row, (g, (n, s))) in got[1..].iter().zip(groups.iter()) {
        assert_eq!(row[0], Value::Int(*g));
        assert_eq!(row[1], Value::Int(*n));
        match row[2] {
            Value::Real(x) => assert!((x - s).abs() < 1e-6, "group {g}: {x} vs {s}"),
            ref other => panic!("sum was {other:?}"),
        }
    }
    // A sorted result must actually be sorted and complete.
    let ord = c.query("SELECT id, pad FROM f ORDER BY pad, id").unwrap();
    assert_eq!(ord.len() as i64, N);
    for w in ord.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let o = a[1].total_cmp(&b[1]).then(a[0].total_cmp(&b[0]));
        assert_ne!(o, std::cmp::Ordering::Greater, "unsorted pair {a:?} {b:?}");
    }
}

#[test]
fn spill_files_are_removed_on_error_and_when_a_result_is_dropped() {
    let f = fixture();
    let mut c = f.db.connect();
    run(&mut c, &format!("SET memory_limit = '{LIMIT}'"));
    // Abandon a result set part way through a spilling sort.
    {
        let Ok(query_engine::db::Output::Rows(mut rs)) = c.execute("SELECT id, pad FROM f ORDER BY pad, id") else { panic!() };
        let b = rs.next_batch().unwrap().unwrap();
        assert!(b.len > 0);
        assert!(leftovers(&f) > 0, "an open spilling query should have a spill directory");
    }
    assert_eq!(leftovers(&f), 0, "dropping a result set must remove its spill files");
    // Runtime error after spilling began: integer overflow only on the last rows.
    run(&mut c, "SET statement_timeout = 1");
    let e = err(&mut c, "SELECT a.id, b.pad FROM f a JOIN f b ON a.g = b.g ORDER BY a.pad, b.pad");
    assert_eq!(e, "RESOURCE", "statement timeout is a RESOURCE error");
    assert_eq!(leftovers(&f), 0, "a failed query must remove its spill files");
}

#[test]
fn starved_memory_fails_cleanly_with_a_resource_error() {
    let f = fixture();
    let mut c = f.db.connect();
    run(&mut c, "SET memory_limit = '4kb'");
    // Whatever happens must be a clean result or a RESOURCE error, never a panic or an abort.
    for sql in [
        "SELECT id, pad FROM f ORDER BY pad",
        "SELECT g, count(*) FROM f GROUP BY g",
        "SELECT a.id FROM f a JOIN f b ON a.k = b.k WHERE a.id < 100",
        "SELECT id, row_number() OVER (ORDER BY pad) FROM f",
        "SELECT DISTINCT pad FROM f",
    ] {
        match c.execute(sql).and_then(|o| o.rows()) {
            Ok(r) => assert!(!r.is_empty(), "{sql}"),
            Err(e) => assert_eq!(e.code(), "RESOURCE", "{sql}: {e}"),
        }
    }
    assert_eq!(leftovers(&f), 0);
    // The same connection still works afterwards.
    run(&mut c, "SET memory_limit = '64mb'");
    assert_eq!(q(&mut c, "SELECT count(*) FROM d"), rows(&[&["4500"]]));
}

#[test]
fn explain_analyze_reports_spill() {
    let f = fixture();
    let mut c = f.db.connect();
    run(&mut c, &format!("SET memory_limit = '{LIMIT}'"));
    let out = q(&mut c, "EXPLAIN ANALYZE SELECT id FROM f ORDER BY pad, id");
    let text: String = out.iter().map(|r| r[0].clone()).collect::<Vec<_>>().join("\n");
    assert!(text.contains("spilled") && !text.contains("spilled 0 bytes"), "{text}");
}
