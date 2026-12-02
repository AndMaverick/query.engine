//! query.engine network server.
//!
//! Usage: qe-server <DATABASE> [OPTIONS]. See `--help`.

use query_engine::db::{Config, Database, parse_size};
use query_engine::server::{Server, ServerConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
mod sig {
    // The C library is already linked by std, so declaring `signal` needs no extra crate.
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    extern "C" fn on_signal(_: i32) {
        super::STOP.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn install() {
        const SIGINT: i32 = 2;
        const SIGTERM: i32 = 15;
        unsafe {
            signal(SIGINT, on_signal as extern "C" fn(i32) as usize);
            signal(SIGTERM, on_signal as extern "C" fn(i32) as usize);
        }
    }
}
#[cfg(not(unix))]
mod sig {
    pub fn install() {}
}

const HELP: &str = "qe-server: query.engine network server

Usage: qe-server <DATABASE> [OPTIONS]

Options:
  --listen ADDR          address to bind (default 127.0.0.1:7878)
  --token-file PATH      file whose first line is the shared secret clients must prove knowledge of
                         (the QE_TOKEN environment variable is used when no file is given)
  --no-auth              run without authentication; allowed only on a loopback address
  --max-connections N    concurrent client limit (default 64)
  --max-memory SIZE      ceiling for any connection's memory_limit (default 1gb)
  --max-result-rows N    largest result a single statement may return (default 1000000)
  --idle-timeout SECS    close idle connections after this long (default 600)
  --txn-idle-timeout SECS  close and roll back idle open transactions (default 60)
  --auth-timeout SECS    close a connection that has not authenticated after this long (default 10)
  --temp-dir DIR         directory for spill files (default system temp directory)
  --no-sync              do not fsync on commit (not crash safe)
  -h, --help             show this help

SIGINT and SIGTERM stop the server cleanly: connections are closed, open transactions
are rolled back and the database is checkpointed.
";

fn fail(msg: &str) -> ! {
    eprintln!("qe-server: {msg}");
    std::process::exit(2);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut db_path: Option<String> = None;
    let mut cfg = ServerConfig::default();
    let mut dbcfg = Config::default();
    let mut token_file: Option<String> = None;
    let mut no_auth = false;
    while let Some(a) = args.next() {
        let mut val = |n: &str| args.next().unwrap_or_else(|| fail(&format!("{n} needs a value")));
        let num = |s: String, n: &str| s.parse::<u64>().unwrap_or_else(|_| fail(&format!("{n} needs a whole number")));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return;
            }
            "--listen" => cfg.addr = val("--listen"),
            "--token-file" => token_file = Some(val("--token-file")),
            "--no-auth" => no_auth = true,
            "--max-connections" => cfg.max_connections = num(val("--max-connections"), "--max-connections") as usize,
            "--max-memory" => cfg.max_memory_limit = parse_size(&val("--max-memory")).unwrap_or_else(|e| fail(&e.to_string())),
            "--max-result-rows" => cfg.max_result_rows = num(val("--max-result-rows"), "--max-result-rows") as usize,
            "--idle-timeout" => cfg.idle_timeout = Duration::from_secs(num(val("--idle-timeout"), "--idle-timeout")),
            "--auth-timeout" => cfg.auth_timeout = Duration::from_secs(num(val("--auth-timeout"), "--auth-timeout")),
            "--txn-idle-timeout" => cfg.txn_idle_timeout = Duration::from_secs(num(val("--txn-idle-timeout"), "--txn-idle-timeout")),
            "--temp-dir" => dbcfg.temp_dir = val("--temp-dir").into(),
            "--no-sync" => dbcfg.sync = false,
            s if s.starts_with('-') => fail(&format!("unknown option '{s}' (try --help)")),
            _ => {
                if db_path.is_some() {
                    fail("only one database path may be given");
                }
                db_path = Some(a);
            }
        }
    }
    let Some(path) = db_path else {
        eprint!("{HELP}");
        std::process::exit(2);
    };
    cfg.token = match (&token_file, std::env::var("QE_TOKEN")) {
        (Some(f), _) => {
            let t = std::fs::read_to_string(f).unwrap_or_else(|e| fail(&format!("cannot read {f}: {e}")));
            let t = t.lines().next().unwrap_or("").trim().to_string();
            if t.len() < 16 {
                fail("the token must be at least 16 characters");
            }
            Some(t)
        }
        (None, Ok(t)) if !t.is_empty() => {
            if t.len() < 16 {
                fail("QE_TOKEN must be at least 16 characters");
            }
            Some(t)
        }
        _ => None,
    };
    if cfg.token.is_none() {
        if !no_auth {
            fail("no token configured: pass --token-file, set QE_TOKEN, or pass --no-auth for loopback use");
        }
        let loopback = cfg.addr.rsplit_once(':').map(|(h, _)| matches!(h.trim_matches(['[', ']']), "127.0.0.1" | "::1" | "localhost")).unwrap_or(false);
        if !loopback {
            fail("--no-auth is only allowed on a loopback address");
        }
    } else if no_auth {
        fail("--no-auth conflicts with a configured token");
    }
    let db = Database::open(&path, dbcfg).unwrap_or_else(|e| {
        eprintln!("qe-server: cannot open {path}: {e}");
        std::process::exit(1);
    });
    sig::install();
    let server = Server::start(db.clone(), cfg).unwrap_or_else(|e| {
        eprintln!("qe-server: cannot start: {e}");
        std::process::exit(1);
    });
    // Machine readable line so supervisors and tests can find the bound port.
    println!("listening on {}", server.local_addr());
    use std::io::Write;
    let _ = std::io::stdout().flush();
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("qe-server: shutting down");
    server.stop();
    drop(db);
}
