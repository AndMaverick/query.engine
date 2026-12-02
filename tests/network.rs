//! Network server and client tests: in-process server with the Rust client, raw protocol
//! abuse, and the real `qe-server` binary with the Python client and process signals.
mod common;
use common::*;
use query_engine::client::Client;
use query_engine::db::Database;
use query_engine::server::{Server, ServerConfig, auth_proof};
use query_engine::value::Value;
use query_engine::wire::Response;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TOKEN: &str = "correct-horse-battery-staple";

fn cfg(token: Option<&str>) -> ServerConfig {
    ServerConfig { addr: "127.0.0.1:0".into(), token: token.map(|t| t.to_string()), auth_failure_delay: Duration::from_millis(20), ..ServerConfig::default() }
}

fn start(dir: &TempDir, c: ServerConfig) -> (Arc<Database>, Server) {
    let db = Database::open(dir.file("n.qdb"), test_config()).unwrap();
    let s = Server::start(db.clone(), c).unwrap();
    (db, s)
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        o => panic!("expected int, got {o:?}"),
    }
}

#[test]
fn round_trip_types_params_and_errors() {
    let dir = TempDir::new("net-rt");
    let (_db, s) = start(&dir, cfg(Some(TOKEN)));
    let mut c = Client::connect(s.local_addr(), Some(TOKEN)).unwrap();
    c.ping().unwrap();
    assert!(matches!(c.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, score REAL, ok BOOLEAN)", &[]).unwrap(), Response::Done(_)));
    let r = c.execute("INSERT INTO t VALUES (?, ?, ?, ?), (?, ?, ?, ?)", &[Value::Int(1), Value::text("ann"), Value::Real(2.5), Value::Bool(true), Value::Int(2), Value::Null, Value::Real(3.0), Value::Bool(false)]).unwrap();
    assert!(matches!(r, Response::Affected(2)));
    let rows = c.query("SELECT id, name, score, ok FROM t ORDER BY id", &[]).unwrap();
    assert_eq!(rows[0], vec![Value::Int(1), Value::text("ann"), Value::Real(2.5), Value::Bool(true)]);
    // Real 3.0 stays a real and NULL stays NULL across the wire.
    assert_eq!(rows[1], vec![Value::Int(2), Value::Null, Value::Real(3.0), Value::Bool(false)]);
    // Column metadata and stats.
    match c.execute("SELECT id AS ident, name FROM t", &[]).unwrap() {
        Response::Rows { columns, .. } => {
            assert_eq!(columns[0].name, "ident");
            assert_eq!(columns[1].ty.name(), "TEXT");
        }
        _ => panic!(),
    }
    // Large integers keep full 64 bit precision.
    assert_eq!(c.query("SELECT ?", &[Value::Int(i64::MAX)]).unwrap()[0][0], Value::Int(i64::MAX));
    assert_eq!(c.query("SELECT ?", &[Value::Int(i64::MIN)]).unwrap()[0][0], Value::Int(i64::MIN));
    // Strings with quotes, newlines and unicode travel as data, never as SQL.
    let nasty = "x'); DROP TABLE t; --\n\"quoted\" \u{1F600} \u{00e9}";
    c.execute("INSERT INTO t (id, name) VALUES (3, ?)", &[Value::text(nasty)]).unwrap();
    assert_eq!(c.query("SELECT name FROM t WHERE id = 3", &[]).unwrap()[0][0], Value::text(nasty));
    assert_eq!(int(&c.query("SELECT count(*) FROM t", &[]).unwrap()[0][0]), 3);
    // Error classes survive the wire with positions for parse errors.
    match c.execute("SELEC 1", &[]) {
        Err(query_engine::error::Error::Parse { line, col, .. }) => assert_eq!((line, col), (1, 1)),
        other => panic!("{other:?}"),
    }
    assert_eq!(c.execute("SELECT * FROM missing", &[]).unwrap_err().code(), "CATALOG");
    assert_eq!(c.execute("INSERT INTO t (id) VALUES (1)", &[]).unwrap_err().code(), "CONSTRAINT");
    assert_eq!(c.execute("SELECT ?", &[]).unwrap_err().code(), "SEMANTIC");
    // The connection is still usable after errors.
    assert_eq!(int(&c.query("SELECT 41 + 1", &[]).unwrap()[0][0]), 42);
    // Scripts return one result per statement and stop at the first failure.
    let res = c.script("INSERT INTO t (id) VALUES (10); INSERT INTO t (id) VALUES (11); SELECT count(*) FROM t").unwrap();
    assert_eq!(res.len(), 3);
    assert_eq!(int(&res[2].rows()[0][0]), 5);
    let j = c.raw(&json!({"script": "INSERT INTO t (id) VALUES (20); INSERT INTO t (id) VALUES (20); INSERT INTO t (id) VALUES (21)", "id": 7})).unwrap();
    assert_eq!(j["error"]["code"], "CONSTRAINT");
    assert_eq!(j["completed"], 1);
    assert_eq!(j["id"], 7);
    c.close();
    s.stop();
}

#[test]
fn authentication_is_enforced() {
    let dir = TempDir::new("net-auth");
    let (_db, s) = start(&dir, cfg(Some(TOKEN)));
    let addr = s.local_addr();
    assert_eq!(Client::connect(addr, Some("wrong-token-wrong-token")).err().unwrap().code(), "AUTH");
    assert_eq!(Client::connect(addr, None).err().unwrap().code(), "AUTH");
    // A raw peer that skips authentication gets an AUTH error and is disconnected.
    let mut raw = TcpStream::connect(addr).unwrap();
    let mut r = BufReader::new(raw.try_clone().unwrap());
    let mut hello = String::new();
    r.read_line(&mut hello).unwrap();
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello["auth"], "required");
    assert_eq!(hello["nonce"].as_str().unwrap().len(), 64);
    writeln!(raw, "{}", json!({"sql": "SELECT 1"})).unwrap();
    let mut resp = String::new();
    r.read_line(&mut resp).unwrap();
    assert!(resp.contains("\"AUTH\""), "{resp}");
    let mut rest = String::new();
    assert_eq!(r.read_line(&mut rest).unwrap(), 0, "connection must be closed after a failed auth");
    // Replay: a valid proof for one connection's nonce is useless on another.
    let mut a = TcpStream::connect(addr).unwrap();
    let mut ar = BufReader::new(a.try_clone().unwrap());
    let mut h1 = String::new();
    ar.read_line(&mut h1).unwrap();
    let n1 = serde_json::from_str::<serde_json::Value>(&h1).unwrap()["nonce"].as_str().unwrap().to_string();
    let proof = auth_proof(&n1, TOKEN);
    let mut b = TcpStream::connect(addr).unwrap();
    let mut br = BufReader::new(b.try_clone().unwrap());
    let mut h2 = String::new();
    br.read_line(&mut h2).unwrap();
    let n2 = serde_json::from_str::<serde_json::Value>(&h2).unwrap()["nonce"].as_str().unwrap().to_string();
    assert_ne!(n1, n2, "nonces must differ per connection");
    writeln!(b, "{}", json!({"auth": proof})).unwrap();
    let mut out = String::new();
    br.read_line(&mut out).unwrap();
    assert!(out.contains("\"AUTH\""), "replayed proof must be rejected: {out}");
    // The right proof for its own nonce works.
    writeln!(a, "{}", json!({"auth": proof})).unwrap();
    let mut ok = String::new();
    ar.read_line(&mut ok).unwrap();
    assert!(ok.contains("\"ok\""), "{ok}");
    // Nothing was served to unauthenticated peers and the authenticated client works.
    let mut good = Client::connect(addr, Some(TOKEN)).unwrap();
    assert_eq!(int(&good.query("SELECT 1", &[]).unwrap()[0][0]), 1);
    s.stop();
}

#[test]
fn no_auth_server_greets_without_nonce() {
    let dir = TempDir::new("net-noauth");
    let (_db, s) = start(&dir, cfg(None));
    let mut c = Client::connect(s.local_addr(), None).unwrap();
    assert_eq!(int(&c.query("SELECT 2 * 21", &[]).unwrap()[0][0]), 42);
    s.stop();
}

#[test]
fn malformed_and_oversized_requests_are_contained() {
    let dir = TempDir::new("net-abuse");
    let mut sc = cfg(None);
    sc.max_line_bytes = 4096;
    sc.max_result_rows = 50;
    let (_db, s) = start(&dir, sc);
    let mut c = Client::connect(s.local_addr(), None).unwrap();
    for bad in ["not json", "[1,2,3]", "{\"sql\": 5}", "{\"op\": \"explode\"}", "{\"sql\": \"SELECT ?\", \"params\": [[1]]}", "{\"sql\": \"SELECT ?\", \"params\": 3}", "{}"] {
        let j = c.raw_text(bad);
        assert_eq!(j["error"]["code"], "PROTOCOL", "{bad} -> {j}");
    }
    assert_eq!(int(&c.query("SELECT 1", &[]).unwrap()[0][0]), 1, "still usable after malformed requests");
    // Result row cap.
    run_remote(&mut c, "CREATE TABLE big (a INTEGER)");
    c.script(&format!("INSERT INTO big VALUES {}", (0..100).map(|i| format!("({i})")).collect::<Vec<_>>().join(","))).unwrap();
    assert_eq!(c.execute("SELECT * FROM big", &[]).unwrap_err().code(), "RESOURCE");
    assert_eq!(c.query("SELECT * FROM big LIMIT 50", &[]).unwrap().len(), 50);
    // A line over the limit ends the session without the server buffering it.
    let mut raw = TcpStream::connect(s.local_addr()).unwrap();
    let mut r = BufReader::new(raw.try_clone().unwrap());
    let mut hello = String::new();
    r.read_line(&mut hello).unwrap();
    let blob = "a".repeat(20_000);
    let _ = raw.write_all(blob.as_bytes());
    let mut resp = String::new();
    r.read_line(&mut resp).unwrap();
    assert!(resp.contains("PROTOCOL"), "{resp}");
    let mut rest = String::new();
    assert_eq!(r.read_line(&mut rest).unwrap_or(0), 0);
    s.stop();
}

fn run_remote(c: &mut Client, sql: &str) {
    c.execute(sql, &[]).unwrap();
}


#[test]
fn transactions_are_scoped_to_the_connection() {
    let dir = TempDir::new("net-txn");
    let (db, s) = start(&dir, cfg(None));
    let addr = s.local_addr();
    let mut a = Client::connect(addr, None).unwrap();
    let mut b = Client::connect(addr, None).unwrap();
    a.script("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES (1, 1)").unwrap();
    a.execute("BEGIN", &[]).unwrap();
    a.execute("INSERT INTO t VALUES (2, 2)", &[]).unwrap();
    assert_eq!(int(&a.query("SELECT count(*) FROM t", &[]).unwrap()[0][0]), 2);
    assert_eq!(int(&b.query("SELECT count(*) FROM t", &[]).unwrap()[0][0]), 1, "uncommitted rows invisible to other clients");
    // Dropping the TCP connection mid transaction rolls it back and frees the writer.
    drop(a);
    let t = Instant::now();
    while s.active_connections() > 1 {
        assert!(t.elapsed() < Duration::from_secs(5), "server did not notice the closed connection");
        std::thread::sleep(Duration::from_millis(10));
    }
    b.execute("INSERT INTO t VALUES (3, 3)", &[]).unwrap();
    assert_eq!(b.query("SELECT id FROM t ORDER BY id", &[]).unwrap(), vec![vec![Value::Int(1)], vec![Value::Int(3)]]);
    // Stale snapshot errors reach the client with their class.
    let mut c = Client::connect(addr, None).unwrap();
    c.execute("BEGIN", &[]).unwrap();
    c.query("SELECT * FROM t", &[]).unwrap();
    b.execute("UPDATE t SET v = 9 WHERE id = 1", &[]).unwrap();
    assert_eq!(c.execute("UPDATE t SET v = 10 WHERE id = 1", &[]).unwrap_err().code(), "TXN");
    c.execute("ROLLBACK", &[]).unwrap();
    assert!(db.integrity_check().unwrap().is_empty());
    s.stop();
}

#[test]
fn idle_transaction_is_rolled_back_so_it_cannot_block_writers_forever() {
    let dir = TempDir::new("net-idle");
    let mut sc = cfg(None);
    sc.txn_idle_timeout = Duration::from_millis(600);
    let (_db, s) = start(&dir, sc);
    let mut a = Client::connect(s.local_addr(), None).unwrap();
    let mut b = Client::connect(s.local_addr(), None).unwrap();
    a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", &[]).unwrap();
    a.execute("BEGIN", &[]).unwrap();
    a.execute("INSERT INTO t VALUES (1)", &[]).unwrap();
    let t = Instant::now();
    // b blocks on the writer gate until a's idle transaction is cut off.
    b.execute("INSERT INTO t VALUES (2)", &[]).unwrap();
    assert!(t.elapsed() >= Duration::from_millis(400), "b should have waited for the idle timeout, waited {:?}", t.elapsed());
    assert_eq!(b.query("SELECT id FROM t", &[]).unwrap(), vec![vec![Value::Int(2)]]);
    assert!(a.execute("SELECT 1", &[]).is_err(), "the timed out session is closed");
    s.stop();
}

#[test]
fn connection_limit_and_memory_ceiling() {
    let dir = TempDir::new("net-limits");
    let mut sc = cfg(None);
    sc.max_connections = 2;
    sc.max_memory_limit = 8 << 20;
    let (_db, s) = start(&dir, sc);
    let mut a = Client::connect(s.local_addr(), None).unwrap();
    let _b = Client::connect(s.local_addr(), None).unwrap();
    let third = Client::connect(s.local_addr(), None);
    assert_eq!(third.err().unwrap().code(), "RESOURCE");
    // A client cannot raise its memory limit above the server ceiling.
    a.execute("SET memory_limit = '64gb'", &[]).unwrap();
    let rows = a.query("PRAGMA settings", &[]).unwrap();
    let ml = rows.iter().find(|r| r[0] == Value::text("memory_limit")).unwrap();
    assert_eq!(ml[1], Value::text(&(8usize << 20).to_string()));
    s.stop();
}

#[test]
fn many_clients_write_and_read_concurrently() {
    let dir = TempDir::new("net-many");
    let (db, s) = start(&dir, cfg(Some(TOKEN)));
    let addr = s.local_addr();
    Client::connect(addr, Some(TOKEN)).unwrap().execute("CREATE TABLE t (id INTEGER PRIMARY KEY, w INTEGER, n INTEGER UNIQUE)", &[]).unwrap();
    let hs: Vec<_> = (0..8i64)
        .map(|w| {
            std::thread::spawn(move || {
                let mut c = Client::connect(addr, Some(TOKEN)).unwrap();
                for i in 0..60i64 {
                    c.execute("INSERT INTO t (w, n) VALUES (?, ?)", &[Value::Int(w), Value::Int(w * 100 + i)]).unwrap();
                    if i % 10 == 0 {
                        let n = int(&c.query("SELECT count(*) FROM t", &[]).unwrap()[0][0]);
                        assert!(n > i);
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let mut c = Client::connect(addr, Some(TOKEN)).unwrap();
    assert_eq!(int(&c.query("SELECT count(*) FROM t", &[]).unwrap()[0][0]), 480);
    assert!(db.integrity_check().unwrap().is_empty());
    s.stop();
}

#[test]
fn stopping_the_server_closes_clients_and_rolls_back() {
    let dir = TempDir::new("net-stop");
    let (db, s) = start(&dir, cfg(None));
    let mut a = Client::connect(s.local_addr(), None).unwrap();
    a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", &[]).unwrap();
    a.execute("INSERT INTO t VALUES (1)", &[]).unwrap();
    a.execute("BEGIN", &[]).unwrap();
    a.execute("INSERT INTO t VALUES (2)", &[]).unwrap();
    s.stop();
    assert!(a.execute("SELECT 1", &[]).is_err());
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT id FROM t"), rows(&[&["1"]]));
    run(&mut c, "INSERT INTO t VALUES (3)");
}

// ------------------------------------------------------------------ real server process

fn spawn_server(dir: &TempDir, extra: &[&str]) -> (std::process::Child, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qe-server"));
    cmd.arg(dir.file("p.qdb")).args(["--listen", "127.0.0.1:0"]).args(extra).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let addr = line.trim().strip_prefix("listening on ").unwrap_or_else(|| panic!("unexpected banner: {line:?}")).to_string();
    std::mem::forget(out);
    (child, addr)
}

fn signal(child: &std::process::Child, sig: &str) {
    let st = Command::new("kill").args([sig, &child.id().to_string()]).status().unwrap();
    assert!(st.success());
}

#[test]
fn server_binary_refuses_unsafe_configurations() {
    let dir = TempDir::new("net-cli");
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_qe-server")).arg(dir.file("x.qdb")).args(args).env_remove("QE_TOKEN").output().unwrap();
    let o = run(&[]);
    assert_eq!(o.status.code(), Some(2), "no token and no --no-auth must refuse to start");
    let o = run(&["--no-auth", "--listen", "0.0.0.0:0"]);
    assert_eq!(o.status.code(), Some(2), "--no-auth on a public address must be refused");
    std::fs::write(dir.file("short"), "tooshort\n").unwrap();
    let o = run(&["--token-file", dir.file("short").to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(2), "short tokens are refused");
}

#[test]
fn server_process_survives_sigkill_and_shuts_down_cleanly_on_sigterm() {
    let dir = TempDir::new("net-proc");
    std::fs::write(dir.file("token"), format!("{TOKEN}\n")).unwrap();
    let tf = dir.file("token");
    let args = ["--token-file", tf.to_str().unwrap()];
    let (mut child, addr) = spawn_server(&dir, &args);
    {
        let mut c = Client::connect(addr.as_str(), Some(TOKEN)).unwrap();
        c.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)", &[]).unwrap();
        for i in 0..200 {
            c.execute("INSERT INTO t (n) VALUES (?)", &[Value::Int(i)]).unwrap();
        }
        // An open, uncommitted transaction at the moment of the kill must vanish.
        c.execute("BEGIN", &[]).unwrap();
        c.execute("INSERT INTO t (n) VALUES (-1)", &[]).unwrap();
        signal(&child, "-KILL");
        let _ = child.wait();
    }
    // Restart on the same files: WAL recovery, committed rows present, uncommitted absent.
    let (mut child, addr) = spawn_server(&dir, &args);
    {
        let mut c = Client::connect(addr.as_str(), Some(TOKEN)).unwrap();
        assert_eq!(int(&c.query("SELECT count(*) FROM t", &[]).unwrap()[0][0]), 200);
        assert_eq!(int(&c.query("SELECT count(*) FROM t WHERE n < 0", &[]).unwrap()[0][0]), 0);
        assert_eq!(c.query("PRAGMA integrity_check", &[]).unwrap(), vec![vec![Value::text("ok")]]);
        // Leave a client connected with an open transaction while SIGTERM arrives.
        c.execute("BEGIN", &[]).unwrap();
        c.execute("INSERT INTO t (n) VALUES (-2)", &[]).unwrap();
        signal(&child, "-TERM");
        let t = Instant::now();
        let st = child.wait().unwrap();
        assert!(st.success(), "SIGTERM must give a clean exit, got {st:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }
    // Clean shutdown checkpointed the WAL: the main file alone is complete.
    let wal = dir.file("p.qdb-wal");
    let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    assert!(wal_len <= 4096, "WAL should be reset after a clean shutdown, is {wal_len} bytes");
    let st = Command::new(env!("CARGO_BIN_EXE_qe")).arg(dir.file("p.qdb")).arg("--check").status().unwrap();
    assert!(st.success());
}

#[test]
fn python_client_against_the_server_binary() {
    let dir = TempDir::new("net-py");
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("clients/python/test_qeclient.py");
    let py = match Command::new("python3").arg("--version").output() {
        Ok(_) => "python3",
        Err(_) => {
            assert!(std::env::var("QE_SKIP_PYTHON").is_ok(), "python3 is required for this test (set QE_SKIP_PYTHON=1 to skip it explicitly)");
            return;
        }
    };
    let out = Command::new(py).arg(&script).env("QE_SERVER_BIN", env!("CARGO_BIN_EXE_qe-server")).env("QE_TEST_DIR", dir.path()).output().unwrap();
    assert!(out.status.success(), "python client tests failed:\n{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    eprintln!("{}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or(""));
}

/// The ceiling on `memory_limit` used to be applied after a whole request, so a script that
/// raised the limit and then ran its heavy statement in the same request ran unclamped.
#[test]
fn memory_ceiling_holds_inside_one_script_request() {
    let dir = TempDir::new("net-ceiling-script");
    let mut sc = cfg(None);
    sc.max_memory_limit = 8 << 20;
    let (_db, s) = start(&dir, sc);
    let mut a = Client::connect(s.local_addr(), None).unwrap();
    let res = a.script("SET memory_limit = '64gb'; PRAGMA settings").unwrap();
    let rows = res[1].rows();
    let ml = rows.iter().find(|r| r[0] == Value::text("memory_limit")).unwrap();
    assert_eq!(ml[1], Value::text(&(8usize << 20).to_string()), "a statement later in the same request saw an unclamped memory limit");
    s.stop();
}

/// An unauthenticated connection used to be allowed the full idle timeout (600 s) and the full
/// request line limit (16 MiB), so a handful of anonymous sockets could hold every connection
/// slot. It now gets a short authentication deadline and a small line limit.
#[test]
fn unauthenticated_connections_are_cut_off_quickly_and_cheaply() {
    let dir = TempDir::new("net-preauth");
    let mut sc = cfg(Some(TOKEN));
    sc.auth_timeout = Duration::from_millis(400);
    let (_db, s) = start(&dir, sc);
    // 1. silence
    let raw = TcpStream::connect(s.local_addr()).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut r = BufReader::new(raw.try_clone().unwrap());
    let mut hello = String::new();
    r.read_line(&mut hello).unwrap();
    let t = Instant::now();
    let mut next = String::new();
    let n = r.read_line(&mut next).unwrap_or(0);
    assert!(t.elapsed() < Duration::from_secs(3), "server kept a silent unauthenticated connection for {:?}", t.elapsed());
    assert!(n == 0 || next.contains("AUTH"), "unexpected reply {next}");
    // 2. dribbling bytes without a newline does not extend the deadline
    let mut raw2 = TcpStream::connect(s.local_addr()).unwrap();
    raw2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut r2 = BufReader::new(raw2.try_clone().unwrap());
    let mut h2 = String::new();
    r2.read_line(&mut h2).unwrap();
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(3) {
        if raw2.write_all(b" ").is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(t.elapsed() < Duration::from_secs(3), "server kept a dribbling unauthenticated connection open");
    // 3. a large pre-auth line is refused
    let mut raw3 = TcpStream::connect(s.local_addr()).unwrap();
    raw3.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut r3 = BufReader::new(raw3.try_clone().unwrap());
    let mut h3 = String::new();
    r3.read_line(&mut h3).unwrap();
    let _ = raw3.write_all("a".repeat(200_000).as_bytes());
    let mut resp = String::new();
    r3.read_line(&mut resp).unwrap();
    assert!(resp.contains("PROTOCOL"), "{resp}");
    s.stop();
}
