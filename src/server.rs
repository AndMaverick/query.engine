//! Network server: one thread per connection, line delimited JSON over TCP.
//!
//! Protocol version 1. Every message is one JSON object on one line (UTF-8, `\n`
//! terminated, at most `max_line_bytes`). On connect the server sends a greeting:
//!
//! ```text
//! {"server":"query.engine","protocol":1,"version":"0.1.0","auth":"required","nonce":"<64 hex>"}
//! ```
//!
//! When auth is required the first request must be `{"auth":"<proof>"}` where
//! `proof = hex(sha256(nonce + ":" + hex(sha256(token))))`; see [`auth_proof`]. The server
//! answers `{"ok":"AUTH"}` or an AUTH error and closes the connection. Requests afterwards:
//!
//! * `{"sql":"SELECT ...","params":[1,"x",null]}` runs one statement.
//! * `{"script":"...; ...;"}` runs several statements and answers `{"results":[...]}`; it
//!   stops at the first failing statement and reports it as `{"error":...,"completed":n}`.
//! * `{"op":"ping"}` answers `{"ok":"PONG"}`; `{"op":"close"}` ends the session.
//!
//! An optional `"id"` member of any request is echoed in its response. Each TCP connection
//! owns one database [`Connection`], so transaction state, settings and prepared state live
//! as long as the TCP connection. Closing the socket rolls back an open transaction.
//!
//! The protocol is not encrypted. Bind to loopback, or put the port behind TLS termination
//! or an SSH tunnel; see SECURITY.md.

use crate::db::{Connection, Database};
use crate::error::{Error, Result};
use crate::wire::{PROTOCOL_VERSION, error_to_json, output_to_json, params_from_json};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub addr: String,
    /// Shared secret. `None` disables authentication.
    pub token: Option<String>,
    pub max_connections: usize,
    pub max_line_bytes: usize,
    pub max_result_rows: usize,
    /// Upper bound applied to every connection's `memory_limit` setting, in bytes.
    pub max_memory_limit: usize,
    /// Close a connection with no open transaction after this much silence.
    pub idle_timeout: Duration,
    /// Close (and roll back) a connection with an open transaction after this much silence,
    /// so an abandoned transaction cannot hold the single writer indefinitely.
    pub txn_idle_timeout: Duration,
    /// Pause after a failed authentication attempt, before the connection is closed.
    pub auth_failure_delay: Duration,
    /// Time a new connection has to complete authentication before it is closed.
    pub auth_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            addr: "127.0.0.1:7878".into(),
            token: None,
            max_connections: 64,
            max_line_bytes: 16 << 20,
            max_result_rows: 1_000_000,
            max_memory_limit: 1 << 30,
            idle_timeout: Duration::from_secs(600),
            txn_idle_timeout: Duration::from_secs(60),
            auth_failure_delay: Duration::from_millis(250),
            auth_timeout: Duration::from_secs(10),
        }
    }
}

/// Lower case hex of the SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// The proof a client sends for `nonce` and `token`.
pub fn auth_proof(nonce: &str, token: &str) -> String {
    proof_from_hash(nonce, &sha256_hex(token.as_bytes()))
}

fn proof_from_hash(nonce: &str, token_hash: &str) -> String {
    sha256_hex(format!("{nonce}:{token_hash}").as_bytes())
}

fn random_nonce() -> Result<String> {
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| Error::Io(std::io::Error::other(format!("cannot read /dev/urandom for the authentication nonce: {e}"))))?;
    Ok(hex(&b))
}

/// Longest request line accepted before authentication (the proof is 64 hex characters).
const PRE_AUTH_LINE_BYTES: usize = 4096;

struct Shared {
    db: Arc<Database>,
    cfg: ServerConfig,
    /// Hash of the token; the token itself is not retained.
    token_hash: Option<String>,
    stop: AtomicBool,
    active: AtomicUsize,
}

/// A running server. Dropping it stops it.
pub struct Server {
    shared: Arc<Shared>,
    addr: SocketAddr,
    accept: Option<JoinHandle<()>>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Server {
    /// Bind and start accepting connections on a background thread.
    pub fn start(db: Arc<Database>, cfg: ServerConfig) -> Result<Server> {
        let listener = TcpListener::bind(&cfg.addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let token_hash = cfg.token.as_ref().map(|t| sha256_hex(t.as_bytes()));
        let mut cfg = cfg;
        cfg.token = None;
        let shared = Arc::new(Shared { db, cfg, token_hash, stop: AtomicBool::new(false), active: AtomicUsize::new(0) });
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let (s2, c2) = (shared.clone(), conns.clone());
        let accept = std::thread::Builder::new().name("qe-accept".into()).spawn(move || accept_loop(listener, s2, c2)).map_err(Error::Io)?;
        Ok(Server { shared, addr, accept: Some(accept), conns })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Number of client connections currently open.
    pub fn active_connections(&self) -> usize {
        self.shared.active.load(Ordering::SeqCst)
    }

    /// Stop accepting, close every connection (rolling back open transactions) and wait for
    /// all threads to finish.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.conns.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>, conns: Arc<Mutex<Vec<JoinHandle<()>>>>) {
    while !shared.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                // Reserve a slot atomically so the limit holds under a burst of connections.
                let prev = shared.active.fetch_add(1, Ordering::SeqCst);
                if prev >= shared.cfg.max_connections {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    let mut s = stream;
                    let _ = writeln!(s, "{}", error_to_json(&Error::Resource(format!("too many connections (limit {})", shared.cfg.max_connections))));
                    let _ = s.shutdown(Shutdown::Both);
                    continue;
                }
                let sh = shared.clone();
                let h = std::thread::Builder::new().name(format!("qe-conn-{peer}")).spawn(move || {
                    let _ = serve(&sh, stream);
                    sh.active.fetch_sub(1, Ordering::SeqCst);
                });
                match h {
                    Ok(h) => {
                        let mut g = conns.lock().unwrap();
                        g.retain(|h| !h.is_finished());
                        g.push(h);
                    }
                    Err(_) => {
                        shared.active.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(15)),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

enum Line {
    Data,
    Eof,
    Idle,
    TooLong,
}

/// Read one `\n` terminated line into `buf` without ever buffering more than `max` bytes.
/// Returns `Idle` on a socket read timeout, or once `deadline` has passed even while bytes keep
/// arriving, so the caller can check for shutdown and deadlines; partial
/// data stays in `buf` and the next call continues the same line.
fn read_line(r: &mut BufReader<TcpStream>, buf: &mut Vec<u8>, max: usize, deadline: Option<Instant>) -> std::io::Result<Line> {
    loop {
        if deadline.is_some_and(|d| Instant::now() > d) {
            return Ok(Line::Idle);
        }
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Ok(Line::Idle),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            return Ok(if buf.is_empty() { Line::Eof } else { Line::Data });
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                if buf.len() + i > max {
                    return Ok(Line::TooLong);
                }
                buf.extend_from_slice(&chunk[..i]);
                r.consume(i + 1);
                return Ok(Line::Data);
            }
            None => {
                let n = chunk.len();
                if buf.len() + n > max {
                    return Ok(Line::TooLong);
                }
                buf.extend_from_slice(chunk);
                r.consume(n);
            }
        }
    }
}

fn send(w: &mut TcpStream, j: &Json) -> std::io::Result<()> {
    let mut s = j.to_string();
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}

fn serve(sh: &Shared, stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut w = stream.try_clone()?;
    let mut r = BufReader::new(stream);
    let nonce = match random_nonce() {
        Ok(n) => n,
        Err(e) => {
            send(&mut w, &error_to_json(&e))?;
            return Ok(());
        }
    };
    let mut hello = json!({"server": "query.engine", "protocol": PROTOCOL_VERSION, "version": env!("CARGO_PKG_VERSION"), "auth": if sh.token_hash.is_some() { "required" } else { "none" }});
    if sh.token_hash.is_some() {
        hello["nonce"] = json!(nonce);
    }
    send(&mut w, &hello)?;

    let mut conn: Connection = sh.db.connect();
    conn.set_memory_ceiling(sh.cfg.max_memory_limit);
    let mut authed = sh.token_hash.is_none();
    let mut buf: Vec<u8> = Vec::new();
    let mut last = Instant::now();
    let connected = Instant::now();
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            let _ = send(&mut w, &error_to_json(&Error::Resource("server is shutting down".into())));
            return Ok(());
        }
        // Anonymous peers get a short deadline (not extended by trickling bytes) and a small
        // request line limit, so they cannot hold connection slots or buffer megabytes.
        if !authed && connected.elapsed() > sh.cfg.auth_timeout {
            let _ = send(&mut w, &error_to_json(&Error::Auth("authentication timed out".into())));
            return Ok(());
        }
        let line_limit = if authed { sh.cfg.max_line_bytes } else { sh.cfg.max_line_bytes.min(PRE_AUTH_LINE_BYTES) };
        match read_line(&mut r, &mut buf, line_limit, if authed { None } else { Some(connected + sh.cfg.auth_timeout) })? {
            Line::Eof => return Ok(()),
            Line::Idle => {
                let limit = if conn.in_transaction() { sh.cfg.txn_idle_timeout } else { sh.cfg.idle_timeout };
                if last.elapsed() > limit {
                    let _ = send(&mut w, &error_to_json(&Error::Resource(if conn.in_transaction() { "idle transaction timed out and was rolled back".into() } else { "idle timeout".into() })));
                    return Ok(());
                }
                continue;
            }
            Line::TooLong => {
                let _ = send(&mut w, &error_to_json(&Error::Protocol(format!("request line exceeds {line_limit} bytes"))));
                return Ok(());
            }
            Line::Data => {}
        }
        last = Instant::now();
        let line = std::mem::take(&mut buf);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let req: Json = match serde_json::from_slice(&line) {
            Ok(j) => j,
            Err(e) => {
                send(&mut w, &error_to_json(&Error::Protocol(format!("request is not valid JSON: {e}"))))?;
                if !authed {
                    return Ok(());
                }
                continue;
            }
        };
        if !authed {
            let ok = match (req.get("auth").and_then(|a| a.as_str()), &sh.token_hash) {
                (Some(proof), Some(h)) => {
                    let expect = proof_from_hash(&nonce, h);
                    proof.len() == expect.len() && bool::from(proof.as_bytes().ct_eq(expect.as_bytes()))
                }
                _ => false,
            };
            if ok {
                authed = true;
                send(&mut w, &json!({"ok": "AUTH"}))?;
                continue;
            }
            std::thread::sleep(sh.cfg.auth_failure_delay);
            let _ = send(&mut w, &error_to_json(&Error::Auth("authentication required or proof invalid".into())));
            return Ok(());
        }
        let id = req.get("id").cloned();
        let (mut resp, close) = handle(sh, &mut conn, &req);
        if let (Some(id), Some(o)) = (id, resp.as_object_mut()) {
            o.insert("id".into(), id);
        }
        // Resource ceiling: a client may lower its memory limit but not raise it past the server's.
        if conn.settings().memory_limit > sh.cfg.max_memory_limit {
            conn.settings_mut().memory_limit = sh.cfg.max_memory_limit;
        }
        send(&mut w, &resp)?;
        if close {
            return Ok(());
        }
    }
}

/// Execute one authenticated request. Returns the response and whether to close afterwards.
fn handle(sh: &Shared, conn: &mut Connection, req: &Json) -> (Json, bool) {
    if let Some(op) = req.get("op").and_then(|o| o.as_str()) {
        return match op {
            "ping" => (json!({"ok": "PONG"}), false),
            "close" => (json!({"ok": "CLOSE"}), true),
            other => (error_to_json(&Error::Protocol(format!("unknown op '{other}'"))), false),
        };
    }
    if let Some(sql) = req.get("sql").and_then(|s| s.as_str()) {
        let r = params_from_json(req.get("params")).and_then(|p| conn.execute_params(sql, &p)).and_then(|o| output_to_json(o, sh.cfg.max_result_rows));
        return (r.unwrap_or_else(|e| error_to_json(&e)), false);
    }
    if let Some(script) = req.get("script").and_then(|s| s.as_str()) {
        let mut results = Vec::new();
        let r = conn.script_with(script, |out| {
            results.push(output_to_json(out, sh.cfg.max_result_rows)?);
            Ok(())
        });
        return match r {
            Ok(()) => (json!({"results": results}), false),
            Err(e) => {
                let mut j = error_to_json(&e);
                j["completed"] = json!(results.len());
                (j, false)
            }
        };
    }
    (error_to_json(&Error::Protocol("request needs a 'sql', 'script' or 'op' member".into())), false)
}
