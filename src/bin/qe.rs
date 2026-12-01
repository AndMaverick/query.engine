//! Command line client for query.engine.
//!
//! Usage: qe [OPTIONS] <DATABASE> [-c SQL]... [-f FILE]
//!
//! With neither -c nor -f, SQL is read from standard input: interactively (with a prompt)
//! when standard input is a terminal, otherwise as a script.

use query_engine::db::{Config, Connection, Database, Output, ResultSet};
use query_engine::error::{Error, Result};
use query_engine::value::*;
use serde_json::{Value as Json, json};
use std::io::{BufRead, IsTerminal, Read, Write};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Table,
    Csv,
    Tsv,
    Json,
}

struct Opts {
    db: Option<String>,
    cmds: Vec<String>,
    files: Vec<String>,
    format: Format,
    keep_going: bool,
    timer: bool,
    sets: Vec<(String, String)>,
    sync: bool,
    check: bool,
}

const HELP: &str = "qe: query.engine command line client

Usage: qe [OPTIONS] <DATABASE> [-c SQL]... [-f FILE]...

DATABASE is a file path, or :memory: for a private temporary database.

Options:
  -c, --command SQL     execute SQL and exit (repeatable)
  -f, --file FILE       execute the statements in FILE (repeatable)
      --format FMT      table (default), csv, tsv or json
      --json            same as --format json: one JSON object per statement
      --set NAME=VALUE  apply a setting before running (for example memory_limit=64mb)
      --keep-going      continue after a failing statement (exit status is still 1)
      --timer           print the elapsed time of each statement to stderr
      --no-sync         do not fsync on commit (faster, not crash safe)
      --check           run the integrity check and exit (status 0 when healthy)
  -h, --help            show this help

Interactive commands: .help .tables .indexes .schema NAME .settings .timer .quit
Statements end with a semicolon.
";

fn parse_args() -> std::result::Result<Opts, String> {
    let mut o = Opts { db: None, cmds: vec![], files: vec![], format: Format::Table, keep_going: false, timer: false, sets: vec![], sync: true, check: false };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-c" | "--command" => o.cmds.push(val("-c")?),
            "-f" | "--file" => o.files.push(val("-f")?),
            "--format" => {
                o.format = match val("--format")?.as_str() {
                    "table" => Format::Table,
                    "csv" => Format::Csv,
                    "tsv" => Format::Tsv,
                    "json" => Format::Json,
                    other => return Err(format!("unknown format '{other}'")),
                }
            }
            "--json" => o.format = Format::Json,
            "--set" => {
                let v = val("--set")?;
                let (k, x) = v.split_once('=').ok_or("--set expects NAME=VALUE")?;
                o.sets.push((k.trim().to_string(), x.trim().to_string()));
            }
            "--keep-going" => o.keep_going = true,
            "--timer" => o.timer = true,
            "--no-sync" => o.sync = false,
            "--check" => o.check = true,
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option '{s}' (try --help)")),
            _ => {
                if o.db.is_some() {
                    return Err("only one database path may be given".into());
                }
                o.db = Some(a);
            }
        }
    }
    Ok(o)
}

fn to_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Int(i) => json!(i),
        Value::Real(r) => json!(r),
        Value::Text(s) => json!(&**s),
    }
}

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        other => other.to_text(),
    }
}

fn csv_field(s: &str, sep: char) -> String {
    if s.contains(sep) || s.contains('"') || s.contains('\n') || s.contains('\r') { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

fn print_rows(mut rs: ResultSet, fmt: Format, out: &mut impl Write) -> Result<u64> {
    let names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
    match fmt {
        Format::Json => {
            let cols: Vec<Json> = rs.columns.iter().map(|c| json!({"name": c.name, "type": c.ty.name()})).collect();
            let mut rows: Vec<Json> = Vec::new();
            while let Some(b) = rs.next_batch()? {
                for i in 0..b.len {
                    rows.push(Json::Array(b.cols.iter().map(|c| to_json(&c[i])).collect()));
                }
            }
            let st = rs.stats();
            let n = rows.len() as u64;
            let obj = json!({"columns": cols, "rows": rows, "row_count": n, "stats": {"elapsed_ms": st.elapsed.as_secs_f64() * 1000.0, "peak_memory_bytes": st.peak_memory, "spilled_bytes": st.spilled_bytes}});
            writeln!(out, "{obj}").map_err(Error::Io)?;
            Ok(n)
        }
        Format::Csv | Format::Tsv => {
            let sep = if fmt == Format::Csv { ',' } else { '\t' };
            let esc = |s: &str| if fmt == Format::Csv { csv_field(s, sep) } else { s.replace('\t', " ").replace('\n', " ") };
            writeln!(out, "{}", names.iter().map(|n| esc(n)).collect::<Vec<_>>().join(&sep.to_string())).map_err(Error::Io)?;
            let mut n = 0;
            while let Some(b) = rs.next_batch()? {
                for i in 0..b.len {
                    let line: Vec<String> = b.cols.iter().map(|c| if c[i].is_null() { String::new() } else { esc(&c[i].to_text()) }).collect();
                    writeln!(out, "{}", line.join(&sep.to_string())).map_err(Error::Io)?;
                    n += 1;
                }
            }
            Ok(n)
        }
        Format::Table => {
            let mut rows: Vec<Vec<String>> = Vec::new();
            while let Some(b) = rs.next_batch()? {
                for i in 0..b.len {
                    rows.push(b.cols.iter().map(|c| cell(&c[i]).replace('\n', "\\n")).collect());
                }
            }
            let mut w: Vec<usize> = names.iter().map(|n| n.chars().count()).collect();
            for r in &rows {
                for (i, c) in r.iter().enumerate() {
                    w[i] = w[i].max(c.chars().count());
                }
            }
            let numeric: Vec<bool> = rs.columns.iter().map(|c| c.ty.is_numeric()).collect();
            let line = |cells: &[String]| -> String {
                cells
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let pad = w[i] - c.chars().count();
                        if numeric[i] { format!("{}{}", " ".repeat(pad), c) } else { format!("{}{}", c, " ".repeat(pad)) }
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            writeln!(out, "{}", line(&names).trim_end()).map_err(Error::Io)?;
            writeln!(out, "{}", w.iter().map(|&n| "-".repeat(n)).collect::<Vec<_>>().join("-+-")).map_err(Error::Io)?;
            for r in &rows {
                writeln!(out, "{}", line(r).trim_end()).map_err(Error::Io)?;
            }
            writeln!(out, "({} row{})", rows.len(), if rows.len() == 1 { "" } else { "s" }).map_err(Error::Io)?;
            Ok(rows.len() as u64)
        }
    }
}

fn print_output(o: Output, fmt: Format, out: &mut impl Write) -> Result<()> {
    match o {
        Output::Rows(rs) => {
            print_rows(rs, fmt, out)?;
        }
        Output::Affected(n) => {
            if fmt == Format::Json {
                writeln!(out, "{}", json!({"affected": n})).map_err(Error::Io)?;
            } else {
                writeln!(out, "{n} row{} affected", if n == 1 { "" } else { "s" }).map_err(Error::Io)?;
            }
        }
        Output::Done(m) => {
            if fmt == Format::Json {
                writeln!(out, "{}", json!({"ok": m})).map_err(Error::Io)?;
            } else {
                writeln!(out, "{m}").map_err(Error::Io)?;
            }
        }
    }
    Ok(())
}

fn error_json(e: &Error) -> Json {
    match e {
        Error::Parse { msg, line, col } => json!({"error": {"code": e.code(), "message": msg, "line": line, "column": col}}),
        other => json!({"error": {"code": other.code(), "message": other.to_string()}}),
    }
}

/// Run a script statement by statement. Returns false when a statement failed.
fn run_script(conn: &mut Connection, sql: &str, o: &Opts) -> bool {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut ok = true;
    for piece in split_statements(sql) {
        let t = Instant::now();
        let r = conn.execute(&piece).and_then(|out_| print_output(out_, o.format, &mut out));
        if o.timer {
            eprintln!("time: {:.3} ms", t.elapsed().as_secs_f64() * 1000.0);
        }
        if let Err(e) = r {
            report(&e, o.format);
            ok = false;
            if !o.keep_going {
                return false;
            }
        }
    }
    ok
}

fn report(e: &Error, fmt: Format) {
    if fmt == Format::Json {
        println!("{}", error_json(e));
    } else {
        eprintln!("error: {e}");
    }
}

/// Split a script on semicolons that are outside quotes and comments.
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(c);
                if c == q {
                    if chars.peek() == Some(&q) {
                        cur.push(chars.next().unwrap());
                    } else {
                        quote = None;
                    }
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    cur.push(c);
                }
                '-' if chars.peek() == Some(&'-') => {
                    for d in chars.by_ref() {
                        if d == '\n' {
                            break;
                        }
                    }
                    cur.push('\n');
                }
                ';' => {
                    if !cur.trim().is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    cur.clear();
                }
                _ => cur.push(c),
            },
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn repl(conn: &mut Connection, o: &mut Opts) {
    let stdin = std::io::stdin();
    let mut buf = String::new();
    let interactive = stdin.is_terminal();
    if interactive {
        println!("query.engine shell. Statements end with ';'. Type .help for commands.");
    }
    loop {
        if interactive {
            print!("{}", if buf.is_empty() { "qe> " } else { "...> " });
            let _ = std::io::stdout().flush();
        }
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let t = line.trim();
        if buf.is_empty() && t.starts_with('.') {
            let mut parts = t.split_whitespace();
            match parts.next().unwrap() {
                ".quit" | ".exit" => break,
                ".help" => print!("{HELP}"),
                ".timer" => {
                    o.timer = !o.timer;
                    println!("timer {}", if o.timer { "on" } else { "off" });
                }
                ".tables" => drop(run_script(conn, "SHOW TABLES;", o)),
                ".indexes" => drop(run_script(conn, "SHOW INDEXES;", o)),
                ".settings" => drop(run_script(conn, "PRAGMA settings;", o)),
                ".schema" => match parts.next() {
                    Some(n) => drop(run_script(conn, &format!("DESCRIBE \"{}\";", n.replace('"', "")), o)),
                    None => eprintln!(".schema needs a table name"),
                },
                other => eprintln!("unknown command {other}"),
            }
            continue;
        }
        buf.push_str(&line);
        if buf.trim_end().ends_with(';') && split_statements(&buf).len() >= 1 && !in_open_quote(&buf) {
            let sql = std::mem::take(&mut buf);
            run_script(conn, &sql, o);
        }
    }
    if !buf.trim().is_empty() {
        run_script(conn, &buf, o);
    }
}

fn in_open_quote(s: &str) -> bool {
    let mut q: Option<char> = None;
    for c in s.chars() {
        match q {
            Some(x) if c == x => q = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => q = Some(c),
            None => {}
        }
    }
    q.is_some()
}

fn main() {
    let mut o = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("qe: {e}");
            std::process::exit(2);
        }
    };
    let Some(path) = o.db.clone() else {
        eprint!("{HELP}");
        std::process::exit(2);
    };
    let cfg = Config { sync: o.sync, ..Config::default() };
    let db = match Database::open(&path, cfg) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("qe: cannot open {path}: {e}");
            std::process::exit(1);
        }
    };
    if o.check {
        match db.integrity_check() {
            Ok(p) if p.is_empty() => {
                println!("ok");
                return;
            }
            Ok(p) => {
                for l in p {
                    println!("{l}");
                }
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("qe: {e}");
                std::process::exit(1);
            }
        }
    }
    let mut conn = db.connect();
    for (k, v) in o.sets.clone() {
        if let Err(e) = conn.settings_mut().set(&k, &v) {
            eprintln!("qe: {e}");
            std::process::exit(2);
        }
    }
    let mut ok = true;
    let mut ran = false;
    for c in o.cmds.clone() {
        ran = true;
        ok &= run_script(&mut conn, &c, &o);
        if !ok && !o.keep_going {
            break;
        }
    }
    if ok || o.keep_going {
        for f in o.files.clone() {
            ran = true;
            let text = if f == "-" {
                let mut s = String::new();
                let _ = std::io::stdin().read_to_string(&mut s);
                s
            } else {
                match std::fs::read_to_string(&f) {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("qe: cannot read {f}: {e}");
                        std::process::exit(2);
                    }
                }
            };
            ok &= run_script(&mut conn, &text, &o);
            if !ok && !o.keep_going {
                break;
            }
        }
    }
    if !ran {
        if std::io::stdin().is_terminal() {
            repl(&mut conn, &mut o);
        } else {
            let mut s = String::new();
            let _ = std::io::stdin().read_to_string(&mut s);
            ok &= run_script(&mut conn, &s, &o);
        }
    }
    drop(conn);
    drop(db);
    std::process::exit(if ok { 0 } else { 1 });
}
