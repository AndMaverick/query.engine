//! Parser and planner fuzzing: seeded mutation of valid SQL. The property is that no input
//! panics, hangs or overflows the stack; every outcome is either a result or a classified error.
mod common;
use common::*;
use query_engine::db::Connection;
use query_engine::sql::parser::parse_script;
use std::panic::{AssertUnwindSafe, catch_unwind};

const CORPUS: &[&str] = &[
    "SELECT a, b FROM t WHERE a > 1 AND b LIKE 'x%' ORDER BY a DESC LIMIT 5 OFFSET 2",
    "SELECT t.a, u.c FROM t JOIN u ON t.a = u.a LEFT JOIN v ON v.k = u.c WHERE t.b IS NOT NULL",
    "SELECT a, count(*), sum(b), avg(a) FROM t GROUP BY a HAVING count(*) > 1 ORDER BY 2",
    "SELECT a, row_number() OVER (PARTITION BY b ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t",
    "WITH x AS (SELECT a FROM t), y(z) AS (SELECT a FROM x) SELECT * FROM y",
    "SELECT a FROM t WHERE a IN (SELECT a FROM u) AND EXISTS (SELECT 1 FROM v WHERE v.k = t.a)",
    "SELECT a FROM t UNION ALL SELECT a FROM u INTERSECT SELECT a FROM v EXCEPT SELECT 1",
    "SELECT CASE WHEN a > 1 THEN 'x' ELSE 'y' END, CAST(a AS TEXT), coalesce(a, b, 3), a BETWEEN 1 AND 3 FROM t",
    "SELECT DISTINCT a, b FROM t WHERE a NOT IN (1, 2, NULL) OR b <> 'q' ORDER BY a NULLS FIRST",
    "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')",
    "UPDATE t SET b = 'z', a = a + 1 WHERE a = 1",
    "DELETE FROM t WHERE a IN (SELECT a FROM u)",
    "CREATE TABLE n1 (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'q', v REAL UNIQUE)",
    "CREATE UNIQUE INDEX ix ON t (a, b)",
    "EXPLAIN ANALYZE SELECT * FROM t WHERE a = 1",
    "SET memory_limit = '64MB'; BEGIN; COMMIT; ROLLBACK; PRAGMA integrity_check; SHOW TABLES; DESCRIBE t",
    "SELECT 1.5e3, 0x10, 'it''s', \"quoted col\", -a, +a, NOT a, a || b, a % 2, a << 1 FROM t",
    "SELECT * FROM t WHERE a = ? AND b = $1",
];

const FRAGMENTS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "(", ")", ",", ";", "'", "\"", "--", "/*", "*/", "NULL", "OVER", "JOIN", "ON", "GROUP BY", "ORDER BY", "UNION", "WITH", "CASE", "WHEN", "END", "1e999", "9223372036854775808", "-9223372036854775808", "%", "||", "*", ".", "@", "\u{0}", "\u{1F600}", "é", "\\", "?", "$99999", "LIMIT -1", "IN (", "NOT", "BETWEEN", "CAST(", "AS", "DISTINCT", "ALL", "ROWS", "RANGE", "UNBOUNDED", "FOLLOWING",
];

fn mutate(rng: &mut Rng, s: &str) -> String {
    let mut b: Vec<char> = s.chars().collect();
    for _ in 0..1 + rng.below(8) / 6 {
        if b.is_empty() {
            b.push('x');
        }
        let at = rng.below(b.len() as u64) as usize;
        match rng.below(8) {
            0 => {
                b.remove(at);
            }
            1 => b.truncate(at),
            2 => {
                let f = FRAGMENTS[rng.below(FRAGMENTS.len() as u64) as usize];
                for (k, ch) in f.chars().enumerate() {
                    b.insert((at + k).min(b.len()), ch);
                }
            }
            3 => b[at] = char::from_u32(rng.below(0x250) as u32).unwrap_or('?'),
            4 => {
                let to = (at + rng.below(12) as usize).min(b.len());
                let chunk: Vec<char> = b[at..to].to_vec();
                let ins = rng.below(b.len() as u64 + 1) as usize;
                for (k, ch) in chunk.into_iter().enumerate() {
                    b.insert((ins + k).min(b.len()), ch);
                }
            }
            5 => {
                let o = rng.below(b.len() as u64) as usize;
                b.swap(at, o)
            }
            6 => {
                let other = CORPUS[rng.below(CORPUS.len() as u64) as usize];
                let tail: String = other.chars().skip(rng.below(other.chars().count() as u64) as usize).collect();
                b.truncate(at);
                b.extend(tail.chars());
            }
            _ => b[at] = ['(', ')', '\'', ',', ' ', ';'][rng.below(6) as usize],
        }
    }
    b.into_iter().collect()
}

fn setup() -> Connection {
    let (db, mut c) = mem();
    run(
        &mut c,
        "CREATE TABLE t (a INTEGER, b TEXT); CREATE TABLE u (a INTEGER, c INTEGER); CREATE TABLE v (k INTEGER, w REAL);
         INSERT INTO t VALUES (1,'x'),(2,'y'),(2,'xx'),(NULL,'z'); INSERT INTO u VALUES (1,10),(2,20),(3,30); INSERT INTO v VALUES (10,1.5),(20,2.5);",
    );
    run(&mut c, "SET statement_timeout = 2000; SET memory_limit = '8MB'");
    // Keep the database alive for the life of the connection.
    Box::leak(Box::new(db));
    c
}

#[test]
fn mutated_sql_never_panics() {
    let mut c = setup();
    let mut rng = Rng(0xDEADBEEFCAFE1234);
    let (mut parsed_ok, mut parse_err, mut exec_ok, mut exec_err) = (0u32, 0u32, 0u32, 0u32);
    let iterations = 12_000;
    for i in 0..iterations {
        let base = CORPUS[rng.below(CORPUS.len() as u64) as usize];
        let sql = mutate(&mut rng, base);
        let r = catch_unwind(AssertUnwindSafe(|| match parse_script(&sql) {
            Ok(_) => true,
            Err(e) => {
                assert!(!e.code().is_empty());
                false
            }
        }));
        match r {
            Ok(true) => parsed_ok += 1,
            Ok(false) => parse_err += 1,
            Err(_) => panic!("parser panicked on input #{i}: {sql:?}"),
        }
        // Run it for real. Mutated DDL and DML are fine: the database is private to this test.
        let r = catch_unwind(AssertUnwindSafe(|| {
            let _ = c.execute("ROLLBACK");
            match c.script(&sql) {
                Ok(_) => true,
                Err(e) => {
                    assert!(["PARSE", "SEMANTIC", "TYPE", "CONSTRAINT", "CATALOG", "UNSUPPORTED", "RUNTIME", "RESOURCE", "TXN"].contains(&e.code()), "unexpected error class {}: {e}", e.code());
                    false
                }
            }
        }));
        match r {
            Ok(true) => exec_ok += 1,
            Ok(false) => exec_err += 1,
            Err(_) => panic!("engine panicked on input #{i}: {sql:?}"),
        }
    }
    eprintln!("fuzz: {iterations} inputs, parsed ok {parsed_ok}, parse errors {parse_err}, executed ok {exec_ok}, execution errors {exec_err}");
    assert!(parsed_ok > 500 && parse_err > 500, "the mutator must exercise both outcomes");
    let _ = c.execute("ROLLBACK");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(42);
    for _ in 0..3000 {
        let n = rng.below(80) as usize;
        let s: String = (0..n).map(|_| char::from_u32(rng.below(0x3000) as u32).filter(|c| !c.is_control() || *c == '\n').unwrap_or(' ')).collect();
        let r = catch_unwind(|| parse_script(&s).is_ok());
        assert!(r.is_ok(), "parser panicked on {s:?}");
    }
    let mut ascii = Rng(7);
    let alphabet: Vec<char> = "SELECTFROMWHEREANDORNOT0123456789 (),.;'\"*+-/<>=%|_abc".chars().collect();
    for _ in 0..5000 {
        let n = ascii.below(60) as usize;
        let s: String = (0..n).map(|_| alphabet[ascii.below(alphabet.len() as u64) as usize]).collect();
        assert!(catch_unwind(|| parse_script(&s).is_ok()).is_ok(), "parser panicked on {s:?}");
    }
}

#[test]
fn pathological_shapes_are_bounded() {
    // Deep nesting is rejected with an error rather than overflowing the stack.
    for open in ["(", "NOT ", "-", "CASE WHEN ", "SELECT * FROM (", "a IN ("] {
        let s = format!("SELECT {}1", open.repeat(100_000));
        assert!(parse_script(&s).is_err(), "{open:?}");
    }
    let mut c = setup();
    // Long left associative chains are bounded at parse time so later passes cannot overflow.
    let chain = |n: usize, op: &str, term: &str| (0..n).map(|_| term).collect::<Vec<_>>().join(op);
    assert_eq!(q(&mut c, &format!("SELECT {}", chain(900, "+", "1"))), rows(&[&["900"]]));
    assert_eq!(q(&mut c, &format!("SELECT count(*) FROM t WHERE {}", chain(900, " OR ", "a = 2"))), rows(&[&["2"]]));
    for (op, term) in [("+", "1"), (" AND ", "1 = 1"), (" || ", "'a'"), (" OR ", "a = 1"), (" - ", "2"), (" = ", "1"), (" < ", "1")] {
        let r = c.execute(&format!("SELECT {}", chain(30_000, op, term)));
        assert_eq!(r.err().map(|e| e.code()), Some("PARSE"), "op {op:?}");
    }
    // Chains of set operations and joins also stay bounded: an error or a result, never a crash.
    {
        let n = 20_000usize;
        let u = chain(n, " UNION ALL ", "SELECT 1");
        let r = c.execute(&u).and_then(|o| o.rows());
        assert!(r.is_ok() || ["PARSE", "SEMANTIC", "RESOURCE", "UNSUPPORTED"].contains(&r.as_ref().err().unwrap().code()));
        let j = format!("SELECT count(*) FROM t x0 {}", (1..n / 4).map(|i| format!("JOIN t x{i} ON x{i}.a = x0.a")).collect::<Vec<_>>().join(" "));
        let r = c.execute(&j).and_then(|o| o.rows());
        assert!(r.is_ok() || ["PARSE", "SEMANTIC", "RESOURCE", "UNSUPPORTED"].contains(&r.as_ref().err().unwrap().code()));
    }
    let many_cols = (0..5000).map(|i| format!("{i} AS c{i}")).collect::<Vec<_>>().join(",");
    let r = c.execute(&format!("SELECT {many_cols}")).and_then(|o| o.rows()).unwrap();
    assert_eq!(r[0].len(), 5000);
    let in_list = (0..50_000).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let r = q(&mut c, &format!("SELECT count(*) FROM t WHERE a IN ({in_list})"));
    assert_eq!(r, rows(&[&["3"]]));
    // A very long string literal and identifier.
    let long = "x".repeat(1_000_000);
    assert_eq!(q(&mut c, &format!("SELECT length('{long}')")), rows(&[&["1000000"]]));
    assert!(c.execute(&format!("SELECT {long} FROM t")).is_err());
    // Unterminated constructs.
    for s in ["SELECT 'abc", "SELECT \"abc", "SELECT /* abc", "SELECT 1 --", "SELECT 0x", "SELECT 1e", "SELECT $"] {
        let _ = parse_script(s);
    }
}
