//! Reproducible benchmark suite for query.engine.
//!
//! Run with `cargo bench --bench qe_bench` (or `tools/measure.sh`, which also records the
//! hardware and load). Environment variables:
//!
//! * `QE_BENCH_ROWS`  rows in the fact table (default 500000)
//! * `QE_BENCH_DIR`   directory for the database files (default the system temp directory)
//! * `QE_BENCH_OUT`   path of the JSON results file (default bench/results/latest.json)
//! * `QE_BENCH_QUICK` set to 1 for a small smoke run (50000 rows, fewer repetitions)
//!
//! Every number is wall clock time measured in this process. Query timings are the median
//! of the repetitions with a warm cache (one untimed warm-up run each). Nothing here is
//! estimated.

use query_engine::client::Client;
use query_engine::db::{Config, Connection, Database, Output, QueryStats};
use query_engine::server::{Server, ServerConfig};
use query_engine::value::Value;
use serde_json::{Value as Json, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Env {
    rows: i64,
    dim: i64,
    reps: usize,
    dir: PathBuf,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn read_proc(file: &str, key: &str) -> Option<String> {
    std::fs::read_to_string(file).ok()?.lines().find(|l| l.starts_with(key)).map(|l| l[key.len()..].trim_start_matches(':').trim().to_string())
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg").map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" ")).unwrap_or_else(|_| "unknown".into())
}

fn rss_peak_kb() -> u64 {
    read_proc("/proc/self/status", "VmHWM").and_then(|s| s.split_whitespace().next().and_then(|n| n.parse().ok())).unwrap_or(0)
}

fn run_stats(c: &mut Connection, sql: &str) -> (u64, QueryStats) {
    match c.execute(sql).unwrap() {
        Output::Rows(mut rs) => {
            let mut n = 0u64;
            while let Some(b) = rs.next_batch().unwrap() {
                n += b.len as u64;
            }
            (n, rs.stats())
        }
        other => (other.affected(), QueryStats::default()),
    }
}

/// Time `sql` (warm-up plus `reps` timed runs). Returns a result record.
fn bench_query(env: &Env, c: &mut Connection, name: &str, sql: &str, input_rows: i64) -> Json {
    let _ = run_stats(c, sql);
    let mut times = Vec::new();
    let mut last = (0, QueryStats::default());
    for _ in 0..env.reps {
        let t = Instant::now();
        last = run_stats(c, sql);
        times.push(ms(t.elapsed()));
    }
    let min = times.iter().cloned().fold(f64::MAX, f64::min);
    let med = median(&mut times);
    let rate = if input_rows > 0 { input_rows as f64 / (med / 1000.0) } else { 0.0 };
    println!("{name:<44} median {med:>10.2} ms  min {min:>10.2} ms  out {:>8} rows  peak {:>10} B  spilled {:>10} B  {:>12.0} input rows/s", last.0, last.1.peak_memory, last.1.spilled_bytes, rate);
    json!({"name": name, "sql": sql, "median_ms": med, "min_ms": min, "output_rows": last.0, "peak_query_memory_bytes": last.1.peak_memory, "spilled_bytes": last.1.spilled_bytes, "input_rows": input_rows, "input_rows_per_sec": rate})
}

fn db_files_size(p: &Path) -> (u64, u64) {
    let a = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let b = std::fs::metadata(format!("{}-wal", p.display())).map(|m| m.len()).unwrap_or(0);
    (a, b)
}

fn rm_db(p: &Path) {
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(format!("{}-wal", p.display()));
}

struct Xor(u64);
impl Xor {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn config(sync: bool) -> Config {
    Config { sync, pool_pages: 16384, ..Config::default() }
}

// ---------------------------------------------------------------------------- phases

fn load(env: &Env, path: &Path) -> (Arc<Database>, Vec<Json>) {
    let mut out = Vec::new();
    rm_db(path);
    let db = Database::open(path, config(true)).unwrap();
    let mut c = db.connect();
    c.script("CREATE TABLE dims (k INTEGER PRIMARY KEY, label TEXT, region INTEGER); CREATE TABLE facts (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER, v REAL, s TEXT, ts INTEGER)").unwrap();
    let mut rng = Xor(0x1234_5678_9ABC_DEF1);
    let t = Instant::now();
    c.execute("BEGIN").unwrap();
    let ins = c.prepare("INSERT INTO dims VALUES (?, ?, ?)").unwrap();
    for k in 0..env.dim {
        c.run(&ins, &[Value::Int(k), Value::text(&format!("dim-{k:06}")), Value::Int(k % 20)]).unwrap();
    }
    let ins = c.prepare("INSERT INTO facts (k, g, v, s, ts) VALUES (?, ?, ?, ?, ?)").unwrap();
    for i in 0..env.rows {
        let k = (rng.next() % env.dim as u64) as i64;
        let g = (rng.next() % 1000) as i64;
        let v = (rng.next() % 1_000_000) as f64 / 100.0;
        c.run(&ins, &[Value::Int(k), Value::Int(g), Value::Real(v), Value::text(&format!("row-{:010}-{}", rng.next() % 10_000_000_000, "x".repeat((i % 12) as usize))), Value::Int(1_700_000_000 + i)]).unwrap();
    }
    c.execute("COMMIT").unwrap();
    let el = t.elapsed();
    let rate = env.rows as f64 / el.as_secs_f64();
    println!("{:<44} {:>10.0} ms  {:>12.0} rows/s (one transaction, prepared insert, fsync on commit)", "bulk load", ms(el), rate);
    out.push(json!({"name": "bulk load, one transaction", "ms": ms(el), "rows": env.rows, "rows_per_sec": rate}));
    let t = Instant::now();
    c.execute("CREATE INDEX facts_k ON facts (k)").unwrap();
    let el = t.elapsed();
    println!("{:<44} {:>10.0} ms  {:>12.0} rows/s", "CREATE INDEX on facts(k)", ms(el), env.rows as f64 / el.as_secs_f64());
    out.push(json!({"name": "create index on facts(k)", "ms": ms(el), "rows": env.rows, "rows_per_sec": env.rows as f64 / el.as_secs_f64()}));
    let t = Instant::now();
    c.execute("ANALYZE").unwrap();
    out.push(json!({"name": "analyze", "ms": ms(t.elapsed())}));
    let _ = c.execute("PRAGMA checkpoint");
    let (m, w) = db_files_size(path);
    println!("database file {:.1} MiB, WAL {:.1} MiB", m as f64 / 1048576.0, w as f64 / 1048576.0);
    out.push(json!({"name": "file sizes after load", "db_bytes": m, "wal_bytes": w, "bytes_per_row": m as f64 / env.rows as f64}));
    (db, out)
}

#[allow(clippy::vec_init_then_push)] // the pushes are the list of workloads, one per line
fn queries(env: &Env, db: &Arc<Database>) -> Vec<Json> {
    let mut c = db.connect();
    let n = env.rows;
    let mut out = Vec::new();
    out.push(bench_query(env, &mut c, "scan: count(*)", "SELECT count(*) FROM facts", n));
    out.push(bench_query(env, &mut c, "scan+filter+agg: sum(v) WHERE g < 100", "SELECT sum(v), count(*) FROM facts WHERE g < 100", n));
    out.push(bench_query(env, &mut c, "scan: LIKE on text", "SELECT count(*) FROM facts WHERE s LIKE 'row-00%'", n));
    out.push(bench_query(env, &mut c, "group by g (1000 groups)", "SELECT g, count(*), sum(v), avg(v), max(s) FROM facts GROUP BY g", n));
    out.push(bench_query(env, &mut c, "group by k (dim cardinality)", "SELECT k, count(*), sum(v) FROM facts GROUP BY k", n));
    out.push(bench_query(env, &mut c, "distinct g,k", "SELECT DISTINCT g, k FROM facts", n));
    out.push(bench_query(env, &mut c, "top-N: ORDER BY v DESC LIMIT 100", "SELECT id, v FROM facts ORDER BY v DESC LIMIT 100", n));
    out.push(bench_query(env, &mut c, "sort: ORDER BY s (full, default memory)", "SELECT id, s FROM facts ORDER BY s", n));
    out.push(bench_query(env, &mut c, "window: row_number() over (partition by g)", "SELECT id, row_number() OVER (PARTITION BY g ORDER BY id) FROM facts", n));
    out.push(bench_query(env, &mut c, "union (distinct)", "SELECT g FROM facts WHERE id % 2 = 0 UNION SELECT g FROM facts WHERE id % 3 = 0", n));
    // Joins, one algorithm at a time.
    for (algo, label) in [("hash", "hash"), ("merge", "merge"), ("auto", "auto (optimizer choice)")] {
        let mut cc = db.connect();
        cc.execute(&format!("SET join_algo = '{algo}'")).unwrap();
        out.push(bench_query(env, &mut cc, &format!("join facts x dims, {label}: group by region"), "SELECT d.region, count(*), sum(f.v) FROM facts f JOIN dims d ON f.k = d.k GROUP BY d.region", n + env.dim));
    }
    {
        let mut cc = db.connect();
        cc.execute("SET join_algo = 'nested_loop'").unwrap();
        out.push(bench_query(env, &mut cc, "join, nested loop (2000 facts x dims)", "SELECT d.region, count(*) FROM facts f JOIN dims d ON f.k = d.k WHERE f.id <= 2000 GROUP BY d.region", 2000 + env.dim));
    }
    out.push(bench_query(env, &mut c, "join, 3 way with filter", "SELECT d.region, count(*), sum(a.v + b.v) FROM facts a JOIN facts b ON a.id = b.id JOIN dims d ON a.k = d.k WHERE a.g < 50 GROUP BY d.region", 2 * n));
    {
        let mut cc = db.connect();
        cc.execute("SET memory_limit = '8mb'").unwrap();
        out.push(bench_query(env, &mut cc, "spill: ORDER BY s under 8mb", "SELECT id, s FROM facts ORDER BY s", n));
        out.push(bench_query(env, &mut cc, "spill: group by id under 8mb", "SELECT id, count(*), sum(v) FROM facts GROUP BY id", n));
        cc.execute("SET join_algo = 'hash'").unwrap();
        out.push(bench_query(env, &mut cc, "spill: self hash join under 8mb", "SELECT count(*), sum(a.v) FROM facts a JOIN facts b ON a.id = b.id", 2 * n));
    }
    out
}

fn index_bench(env: &Env, db: &Arc<Database>) -> Vec<Json> {
    let mut out = Vec::new();
    let mut c = db.connect();
    let probes: i64 = 20_000;
    let mut rng = Xor(777);
    let ids: Vec<i64> = (0..probes).map(|_| 1 + (rng.next() % env.rows as u64) as i64).collect();
    let ks: Vec<i64> = (0..probes).map(|_| (rng.next() % env.dim as u64) as i64).collect();
    let point = |name: &str, sql: &str, keys: &[i64], c: &mut Connection| {
        let p = c.prepare(sql).unwrap();
        let mut lat = Vec::with_capacity(keys.len());
        let t = Instant::now();
        let mut rows = 0usize;
        for &k in keys {
            let t1 = Instant::now();
            rows += c.run(&p, &[Value::Int(k)]).unwrap().rows().unwrap().len();
            lat.push(t1.elapsed().as_secs_f64() * 1e6);
        }
        let el = t.elapsed();
        lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let (p50, p99) = (lat[lat.len() / 2], lat[lat.len() * 99 / 100]);
        let rate = keys.len() as f64 / el.as_secs_f64();
        println!("{name:<44} {:>10.0} lookups/s  p50 {p50:>8.1} us  p99 {p99:>8.1} us  ({rows} rows)", rate);
        json!({"name": name, "sql": sql, "lookups": keys.len(), "lookups_per_sec": rate, "p50_us": p50, "p99_us": p99, "rows_returned": rows})
    };
    out.push(point("point lookup by primary key (rowid)", "SELECT id, v FROM facts WHERE id = ?", &ids, &mut c));
    out.push(point("point lookup by secondary index (k)", "SELECT count(*), sum(v) FROM facts WHERE k = ?", &ks[..2000], &mut c));
    {
        let mut cc = db.connect();
        cc.execute("SET use_indexes = off").unwrap();
        // Full scans: far fewer probes.
        out.push(point("same k lookup, indexes disabled (full scan)", "SELECT count(*), sum(v) FROM facts WHERE k = ?", &ks[..10], &mut cc));
    }
    out.push(bench_query(env, &mut c, "range scan, index on id: 1% of rows", &format!("SELECT count(*), sum(v) FROM facts WHERE id BETWEEN 1000 AND {}", 1000 + env.rows / 100), env.rows / 100));
    out.push(bench_query(env, &mut c, "range scan via secondary index: k < 100", "SELECT count(*), sum(v) FROM facts WHERE k < 100", 0));
    {
        let mut cc = db.connect();
        cc.execute("SET use_indexes = off").unwrap();
        out.push(bench_query(env, &mut cc, "same range, indexes disabled", "SELECT count(*), sum(v) FROM facts WHERE k < 100", env.rows));
    }
    out
}

fn txn_bench(env: &Env, path: &Path) -> Vec<Json> {
    let mut out = Vec::new();
    for sync in [true, false] {
        rm_db(path);
        let db = Database::open(path, config(sync)).unwrap();
        let mut c = db.connect();
        c.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, w INTEGER, n INTEGER, pad TEXT)").unwrap();
        let ins = c.prepare("INSERT INTO t (w, n, pad) VALUES (?, ?, ?)").unwrap();
        let pad = Value::text(&"p".repeat(40));
        // Single row autocommit transactions: one commit (and with sync, one fsync) each.
        let count = if sync { 1000 } else { 20_000 }.min(env.rows as usize);
        let t = Instant::now();
        for i in 0..count {
            c.run(&ins, &[Value::Int(0), Value::Int(i as i64), pad.clone()]).unwrap();
        }
        let el = t.elapsed();
        let rate = count as f64 / el.as_secs_f64();
        println!("{:<44} {:>10.0} commits/s  ({} autocommit inserts, {:.2} ms each)", format!("autocommit insert, fsync {}", if sync { "on" } else { "off" }), rate, count, ms(el) / count as f64);
        out.push(json!({"name": format!("autocommit insert, fsync {}", if sync { "on" } else { "off" }), "commits": count, "commits_per_sec": rate, "ms_per_commit": ms(el) / count as f64}));
        // Batched transactions of 1000 rows.
        let batches = if sync { 20 } else { 100 };
        let t = Instant::now();
        for b in 0..batches {
            c.execute("BEGIN").unwrap();
            for i in 0..1000 {
                c.run(&ins, &[Value::Int(1), Value::Int(b * 1000 + i), pad.clone()]).unwrap();
            }
            c.execute("COMMIT").unwrap();
        }
        let el = t.elapsed();
        let rows = batches * 1000;
        println!("{:<44} {:>10.0} rows/s  ({} txns of 1000 rows, {:.2} ms per txn)", format!("batched insert 1000/txn, fsync {}", if sync { "on" } else { "off" }), rows as f64 / el.as_secs_f64(), batches, ms(el) / batches as f64);
        out.push(json!({"name": format!("batched insert 1000 rows per txn, fsync {}", if sync { "on" } else { "off" }), "rows_per_sec": rows as f64 / el.as_secs_f64(), "ms_per_txn": ms(el) / batches as f64}));
        // Concurrent writers: serialised by the single writer gate.
        for threads in [1usize, 2, 4] {
            let per = if sync { 250 } else { 4000 };
            let t = Instant::now();
            let hs: Vec<_> = (0..threads)
                .map(|w| {
                    let db = db.clone();
                    std::thread::spawn(move || {
                        let mut c = db.connect();
                        let ins = c.prepare("INSERT INTO t (w, n, pad) VALUES (?, ?, ?)").unwrap();
                        let pad = Value::text(&"p".repeat(40));
                        for i in 0..per {
                            c.run(&ins, &[Value::Int(10 + w as i64), Value::Int(i), pad.clone()]).unwrap();
                        }
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
            let el = t.elapsed();
            let total = threads * per as usize;
            println!("{:<44} {:>10.0} commits/s  ({} writer threads, {} commits)", format!("concurrent autocommit writers x{threads}, fsync {}", if sync { "on" } else { "off" }), total as f64 / el.as_secs_f64(), threads, total);
            out.push(json!({"name": format!("concurrent autocommit writers x{threads}, fsync {}", if sync { "on" } else { "off" }), "threads": threads, "commits": total, "commits_per_sec": total as f64 / el.as_secs_f64()}));
        }
        // Readers while a writer runs: aggregate read throughput.
        if !sync {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let rs: Vec<_> = (0..2)
                .map(|_| {
                    let (db, stop, reads) = (db.clone(), stop.clone(), reads.clone());
                    std::thread::spawn(move || {
                        let mut c = db.connect();
                        let p = c.prepare("SELECT count(*) FROM t WHERE w = ?").unwrap();
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                            c.run(&p, &[Value::Int(1)]).unwrap().rows().unwrap();
                            reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    })
                })
                .collect();
            let t = Instant::now();
            for i in 0..10_000 {
                c.run(&ins, &[Value::Int(99), Value::Int(i), pad.clone()]).unwrap();
            }
            let el = t.elapsed();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            for r in rs {
                r.join().unwrap();
            }
            let nreads = reads.load(std::sync::atomic::Ordering::Relaxed);
            println!("{:<44} writer {:>8.0} commits/s while 2 reader threads ran {:>8.0} full-table counts/s", "mixed: 1 writer + 2 readers (fsync off)", 10_000.0 / el.as_secs_f64(), nreads as f64 / el.as_secs_f64());
            out.push(json!({"name": "mixed: 1 writer + 2 readers, fsync off", "writer_commits_per_sec": 10_000.0 / el.as_secs_f64(), "reader_queries_per_sec": nreads as f64 / el.as_secs_f64()}));
        }
    }
    rm_db(path);
    out
}

/// Child process mode: write `commits` autocommit transactions with a huge checkpoint
/// threshold, then abort without closing, leaving all of the work in the WAL.
fn child_write(path: &str, commits: i64) -> ! {
    let cfg = Config { sync: true, checkpoint_frames: u32::MAX, pool_pages: 16384, ..Config::default() };
    let db = Database::open(path, cfg).unwrap();
    let mut c = db.connect();
    c.execute("CREATE TABLE r (id INTEGER PRIMARY KEY, n INTEGER, pad TEXT)").unwrap();
    let ins = c.prepare("INSERT INTO r (n, pad) VALUES (?, ?)").unwrap();
    let pad = Value::text(&"r".repeat(100));
    for batch in 0..commits {
        c.execute("BEGIN").unwrap();
        for i in 0..100 {
            c.run(&ins, &[Value::Int(batch * 100 + i), pad.clone()]).unwrap();
        }
        c.execute("COMMIT").unwrap();
    }
    std::process::abort();
}

fn recovery_bench(env: &Env, path: &Path) -> Vec<Json> {
    let mut out = Vec::new();
    let me = std::env::current_exe().unwrap();
    for commits in [100i64, 1000, 5000] {
        rm_db(path);
        let t = Instant::now();
        let st = Command::new(&me).arg("--child-write").arg(path).arg(commits.to_string()).status().unwrap();
        let write_ms = ms(t.elapsed());
        assert!(!st.success(), "the writer child must die by abort");
        let (dbsz, walsz) = db_files_size(path);
        let t = Instant::now();
        let db = Database::open(path, config(true)).unwrap();
        let open_ms = ms(t.elapsed());
        let mut c = db.connect();
        let t = Instant::now();
        let n = match &c.query("SELECT count(*) FROM r").unwrap()[0][0] {
            Value::Int(n) => *n,
            _ => -1,
        };
        let count_ms = ms(t.elapsed());
        assert_eq!(n, commits * 100, "all committed rows must be recovered");
        let t = Instant::now();
        let problems = db.integrity_check().unwrap();
        let check_ms = ms(t.elapsed());
        assert!(problems.is_empty());
        println!("{:<44} WAL {:>7.1} MiB  recovery (open) {:>8.1} ms  count {:>7.1} ms  integrity_check {:>8.1} ms  rows {n}", format!("recovery after abort, {commits} commits"), walsz as f64 / 1048576.0, open_ms, count_ms, check_ms);
        out.push(json!({"name": format!("recovery after abort, {commits} commits of 100 rows"), "commits": commits, "rows": n, "wal_bytes_at_crash": walsz, "db_bytes_at_crash": dbsz, "open_ms": open_ms, "first_count_ms": count_ms, "integrity_check_ms": check_ms, "child_write_ms": write_ms}));
        drop(c);
        drop(db);
    }
    // Clean reopen of the large benchmark database is measured by the caller.
    let _ = env;
    rm_db(path);
    out
}

fn network_bench(db: &Arc<Database>) -> Vec<Json> {
    let mut out = Vec::new();
    let cfg = ServerConfig { addr: "127.0.0.1:0".into(), token: Some("bench-token-0123456789abcdef".into()), ..ServerConfig::default() };
    let server = Server::start(db.clone(), cfg).unwrap();
    let addr = server.local_addr();
    let mut c = Client::connect(addr, Some("bench-token-0123456789abcdef")).unwrap();
    let n = 5000;
    let mut lat = Vec::new();
    let t = Instant::now();
    for i in 0..n {
        let t1 = Instant::now();
        c.query("SELECT id, v FROM facts WHERE id = ?", &[Value::Int(1 + (i * 7919) % 1000)]).unwrap();
        lat.push(t1.elapsed().as_secs_f64() * 1e6);
    }
    let el = t.elapsed();
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("{:<44} {:>10.0} req/s  p50 {:>8.1} us  p99 {:>8.1} us (loopback, 1 client, point lookup)", "network: point lookup round trip", n as f64 / el.as_secs_f64(), lat[lat.len() / 2], lat[lat.len() * 99 / 100]);
    out.push(json!({"name": "network point lookup, 1 client", "requests_per_sec": n as f64 / el.as_secs_f64(), "p50_us": lat[lat.len() / 2], "p99_us": lat[lat.len() * 99 / 100]}));
    let clients = 4;
    let t = Instant::now();
    let hs: Vec<_> = (0..clients)
        .map(|w| {
            std::thread::spawn(move || {
                let mut c = Client::connect(addr, Some("bench-token-0123456789abcdef")).unwrap();
                for i in 0..2500 {
                    c.query("SELECT id, v FROM facts WHERE id = ?", &[Value::Int(1 + (i * 31 + w * 17) % 1000)]).unwrap();
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let el = t.elapsed();
    println!("{:<44} {:>10.0} req/s  ({clients} clients x 2500, server threads and clients share the same CPUs)", "network: 4 concurrent clients", (clients * 2500) as f64 / el.as_secs_f64());
    out.push(json!({"name": "network point lookup, 4 clients", "requests_per_sec": (clients * 2500) as f64 / el.as_secs_f64()}));
    let t = Instant::now();
    let rows = c.query("SELECT id, k, g, v, s, ts FROM facts WHERE id <= 50000", &[]).unwrap().len();
    let el = t.elapsed();
    println!("{:<44} {:>10.0} ms for {rows} rows ({:.0} rows/s over JSON)", "network: 50000 row result", ms(el), rows as f64 / el.as_secs_f64());
    out.push(json!({"name": "network 50000 row result", "ms": ms(el), "rows": rows, "rows_per_sec": rows as f64 / el.as_secs_f64()}));
    server.stop();
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--child-write" {
        child_write(&args[2], args[3].parse().unwrap());
    }
    let quick = std::env::var("QE_BENCH_QUICK").map(|v| v == "1").unwrap_or(false);
    let rows: i64 = std::env::var("QE_BENCH_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(if quick { 50_000 } else { 500_000 });
    let dir = PathBuf::from(std::env::var("QE_BENCH_DIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string()));
    let env = Env { rows, dim: (rows / 50).clamp(1000, 20_000), reps: if quick { 3 } else { 5 }, dir };
    std::fs::create_dir_all(&env.dir).unwrap();
    let path = env.dir.join(format!("qe-bench-{}.qdb", std::process::id()));
    let started = Instant::now();
    let load_before = loadavg();
    println!("query.engine benchmark: {} fact rows, {} dimension rows, dir {}, load average at start {}", env.rows, env.dim, env.dir.display(), load_before);

    let (db, mut load_res) = load(&env, &path);
    println!("\n-- queries");
    let q = queries(&env, &db);
    println!("\n-- indexes");
    let ix = index_bench(&env, &db);
    println!("\n-- network");
    let net = network_bench(&db);
    // Clean reopen time of the large database.
    drop(db);
    let t = Instant::now();
    let db = Database::open(&path, config(true)).unwrap();
    let reopen_ms = ms(t.elapsed());
    println!("{:<44} {:>10.2} ms (checkpointed database, {} rows)", "clean reopen", reopen_ms, env.rows);
    load_res.push(json!({"name": "clean reopen", "ms": reopen_ms}));
    let t = Instant::now();
    let probs = db.integrity_check().unwrap();
    let ic = ms(t.elapsed());
    println!("{:<44} {:>10.1} ms ({} problems)", "integrity_check, full database", ic, probs.len());
    load_res.push(json!({"name": "integrity_check, full database", "ms": ic, "problems": probs.len()}));
    drop(db);
    rm_db(&path);
    println!("\n-- transactions");
    let tx = txn_bench(&env, &path);
    println!("\n-- recovery");
    let rec = recovery_bench(&env, &path);

    let after = loadavg();
    let rss = rss_peak_kb();
    println!("\nprocess peak resident set {:.1} MiB, load average at end {after}, total wall time {:.1} s", rss as f64 / 1024.0, started.elapsed().as_secs_f64());
    let out = json!({
        "tool": "query.engine bench/qe_bench.rs",
        "unix_time": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "hardware": {
            "cpu_model": read_proc("/proc/cpuinfo", "model name"),
            "logical_cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
            "mem_total": read_proc("/proc/meminfo", "MemTotal"),
            "kernel": read_proc("/proc/version", "Linux version").or_else(|| std::fs::read_to_string("/proc/version").ok().map(|s| s.trim().to_string())),
        },
        "load_average_start": load_before,
        "load_average_end": after,
        "config": {"fact_rows": env.rows, "dim_rows": env.dim, "repetitions": env.reps, "buffer_pool_pages": 16384, "page_size": 4096, "directory": env.dir.to_string_lossy(), "quick": quick},
        "process_peak_rss_kb": rss,
        "wall_seconds": started.elapsed().as_secs_f64(),
        "load_and_maintenance": load_res,
        "queries": q,
        "indexes": ix,
        "network": net,
        "transactions": tx,
        "recovery": rec,
    });
    let target = std::env::var("QE_BENCH_OUT").unwrap_or_else(|_| format!("{}/bench/results/latest.json", env!("CARGO_MANIFEST_DIR")));
    if let Some(p) = Path::new(&target).parent() {
        let _ = std::fs::create_dir_all(p);
    }
    std::fs::write(&target, serde_json::to_string_pretty(&out).unwrap()).unwrap();
    println!("results written to {target}");
}
