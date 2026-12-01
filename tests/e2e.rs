//! End to end SQL tests through the embedded API. Expected results are written by hand from
//! SQL semantics, independently of the engine.
mod common;
use common::*;
use query_engine::value::Value;

fn seed(c: &mut query_engine::db::Connection) {
    run(
        c,
        "CREATE TABLE emp (id INTEGER PRIMARY KEY, name TEXT NOT NULL, dept INTEGER, salary REAL, boss INTEGER);
         CREATE TABLE dept (id INTEGER PRIMARY KEY, name TEXT);
         INSERT INTO dept VALUES (1,'eng'),(2,'ops'),(3,'empty');
         INSERT INTO emp VALUES (1,'ann',1,100.5,NULL),(2,'bob',1,90,1),(3,'cy',2,70,1),(4,'di',2,NULL,3),(5,'ed',NULL,50,3);",
    );
}

#[test]
fn ddl_and_dml_roundtrip() {
    let (_db, mut c) = mem();
    seed(&mut c);
    assert_eq!(q(&mut c, "SELECT count(*) FROM emp"), rows(&[&["5"]]));
    assert_eq!(c.execute("UPDATE emp SET salary = salary + 1 WHERE dept = 1").unwrap().affected(), 2);
    assert_eq!(q(&mut c, "SELECT salary FROM emp WHERE id <= 2 ORDER BY id"), rows(&[&["101.5"], &["91.0"]]));
    assert_eq!(c.execute("DELETE FROM emp WHERE salary IS NULL").unwrap().affected(), 1);
    assert_eq!(q(&mut c, "SELECT count(*) FROM emp"), rows(&[&["4"]]));
    run(&mut c, "DROP TABLE dept");
    assert_eq!(err(&mut c, "SELECT * FROM dept"), "CATALOG");
    run(&mut c, "DROP TABLE IF EXISTS dept");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn insert_select_and_defaults() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER DEFAULT 7, b TEXT DEFAULT 'x', c REAL);");
    run(&mut c, "INSERT INTO t (id) VALUES (1); INSERT INTO t (id, b) VALUES (2, 'y'); INSERT INTO t (c) VALUES (3);");
    assert_eq!(q(&mut c, "SELECT id, a, b, c FROM t ORDER BY id"), rows(&[&["1", "7", "x", "NULL"], &["2", "7", "y", "NULL"], &["3", "7", "x", "3.0"]]));
    run(&mut c, "CREATE TABLE u (n INTEGER); INSERT INTO u SELECT id * 10 FROM t;");
    assert_eq!(q(&mut c, "SELECT n FROM u ORDER BY n"), rows(&[&["10"], &["20"], &["30"]]));
}

#[test]
fn constraints_and_statement_atomicity() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, code INTEGER UNIQUE); INSERT INTO t VALUES (1,'a',10),(2,'b',20);");
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (1,'dup',30)"), "CONSTRAINT");
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (3,NULL,30)"), "CONSTRAINT");
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (3,'c',10)"), "CONSTRAINT");
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (3,'c','text')"), "TYPE");
    // A multi row insert that fails midway leaves nothing behind.
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (5,'e',50),(6,'f',20)"), "CONSTRAINT");
    assert_eq!(q(&mut c, "SELECT count(*) FROM t"), rows(&[&["2"]]));
    // Inside an explicit transaction a failed statement does not abort the transaction.
    run(&mut c, "BEGIN; INSERT INTO t VALUES (3,'c',30);");
    assert_eq!(err(&mut c, "INSERT INTO t VALUES (4,'d',30)"), "CONSTRAINT");
    run(&mut c, "COMMIT");
    assert_eq!(q(&mut c, "SELECT id FROM t ORDER BY id"), rows(&[&["1"], &["2"], &["3"]]));
    // NULLs do not collide in a unique index.
    run(&mut c, "INSERT INTO t VALUES (7,'x',NULL),(8,'y',NULL)");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn null_semantics() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE t (a INTEGER, b INTEGER); INSERT INTO t VALUES (1,1),(2,NULL),(NULL,NULL),(4,5);");
    assert_eq!(q(&mut c, "SELECT count(*), count(a), count(b), sum(a), min(b), max(b), avg(a) FROM t"), rows(&[&["4", "3", "2", "7", "1", "5", "2.3333333333333335"]]));
    assert_eq!(q(&mut c, "SELECT a FROM t WHERE a = b"), rows(&[&["1"]]));
    assert_eq!(q(&mut c, "SELECT a FROM t WHERE NOT (a = b) ORDER BY a"), rows(&[&["4"]]));
    assert_eq!(q(&mut c, "SELECT count(*) FROM t WHERE a IS NULL AND b IS NULL"), rows(&[&["1"]]));
    assert_eq!(q(&mut c, "SELECT a FROM t WHERE a IN (1, NULL) ORDER BY a"), rows(&[&["1"]]));
    assert_eq!(q(&mut c, "SELECT a FROM t WHERE a NOT IN (1, NULL)"), Vec::<Vec<String>>::new());
    assert_eq!(q(&mut c, "SELECT NULL AND false, NULL OR true, NULL AND true, NOT NULL"), rows(&[&["false", "true", "NULL", "NULL"]]));
    assert_eq!(q(&mut c, "SELECT sum(a), count(*), min(a), avg(a) FROM t WHERE a > 100"), rows(&[&["NULL", "0", "NULL", "NULL"]]));
    assert_eq!(q(&mut c, "SELECT a, count(*) FROM t WHERE a > 100 GROUP BY a"), Vec::<Vec<String>>::new());
    assert_eq!(q(&mut c, "SELECT a FROM t ORDER BY a"), rows(&[&["NULL"], &["1"], &["2"], &["4"]]));
    assert_eq!(q(&mut c, "SELECT a FROM t ORDER BY a DESC"), rows(&[&["4"], &["2"], &["1"], &["NULL"]]));
    assert_eq!(q(&mut c, "SELECT a FROM t ORDER BY a DESC NULLS FIRST LIMIT 2"), rows(&[&["NULL"], &["4"]]));
    assert_eq!(q(&mut c, "SELECT coalesce(a, b, -1), nullif(a, 1) FROM t ORDER BY 1"), rows(&[&["-1", "NULL"], &["1", "NULL"], &["2", "2"], &["4", "4"]]));
    assert_eq!(q(&mut c, "SELECT DISTINCT b FROM t ORDER BY 1"), rows(&[&["NULL"], &["1"], &["5"]]));
}

#[test]
fn arithmetic_and_errors() {
    let (_db, mut c) = mem();
    assert_eq!(q(&mut c, "SELECT 7 / 2, -7 / 2, 7 % 3, -7 % 3, 7 / 2.0, 1 / 0, 1 % 0, 2 * 3 + 4"), rows(&[&["3", "-3", "1", "-1", "3.5", "NULL", "NULL", "10"]]));
    assert_eq!(err(&mut c, "SELECT 9223372036854775807 + 1"), "RUNTIME");
    assert_eq!(err(&mut c, "SELECT 'a' + 1"), "TYPE");
    assert_eq!(q(&mut c, "SELECT CAST('42abc' AS INTEGER), CAST(3.9 AS INTEGER), CAST(-3.9 AS INTEGER), CAST(7 AS TEXT), CAST('2.5' AS REAL)"), rows(&[&["42", "3", "-3", "7", "2.5"]]));
    assert_eq!(q(&mut c, "SELECT abs(-5), abs(-2.5), round(2.5), round(-2.5), round(3.14159, 2), length('héllo'), upper('aBc'), lower('aBc')"), rows(&[&["5", "2.5", "3.0", "-3.0", "3.14", "5", "ABC", "abc"]]));
    assert_eq!(q(&mut c, "SELECT substr('hello', 2, 3), substr('hello', -3), trim('  x '), ltrim('xxhi', 'x'), replace('a-b-c', '-', '+'), instr('hello', 'll'), 'a' || 'b' || 1"), rows(&[&["ell", "llo", "x", "hi", "a+b+c", "3", "ab1"]]));
    assert_eq!(q(&mut c, "SELECT 'abc' LIKE 'a%', 'abc' LIKE 'A%', 'abc' LIKE '_b_', 'abc' NOT LIKE '%z'"), rows(&[&["true", "false", "true", "true"]]));
    assert_eq!(q(&mut c, "SELECT CASE WHEN 1 > 2 THEN 'a' WHEN 2 > 1 THEN 'b' ELSE 'c' END, CASE 3 WHEN 1 THEN 'x' WHEN 3 THEN 'y' END, 5 BETWEEN 1 AND 5"), rows(&[&["b", "y", "true"]]));
}

#[test]
fn joins_agree_across_algorithms() {
    let (_db, mut c) = mem();
    seed(&mut c);
    let queries = [
        ("SELECT e.name, d.name FROM emp e JOIN dept d ON e.dept = d.id ORDER BY 1", rows(&[&["ann", "eng"], &["bob", "eng"], &["cy", "ops"], &["di", "ops"]])),
        ("SELECT d.name, e.name FROM dept d LEFT JOIN emp e ON e.dept = d.id ORDER BY 1, 2", rows(&[&["empty", "NULL"], &["eng", "ann"], &["eng", "bob"], &["ops", "cy"], &["ops", "di"]])),
        ("SELECT e.name, d.name FROM emp e RIGHT JOIN dept d ON e.dept = d.id ORDER BY 2, 1", rows(&[&["NULL", "empty"], &["ann", "eng"], &["bob", "eng"], &["cy", "ops"], &["di", "ops"]])),
        ("SELECT e.name, d.name FROM emp e FULL JOIN dept d ON e.dept = d.id ORDER BY 1, 2", rows(&[&["NULL", "empty"], &["ann", "eng"], &["bob", "eng"], &["cy", "ops"], &["di", "ops"], &["ed", "NULL"]])),
        ("SELECT e.name FROM emp e WHERE EXISTS (SELECT 1 FROM dept d WHERE d.id = e.dept) ORDER BY 1", rows(&[&["ann"], &["bob"], &["cy"], &["di"]])),
        ("SELECT e.name FROM emp e WHERE NOT EXISTS (SELECT 1 FROM dept d WHERE d.id = e.dept) ORDER BY 1", rows(&[&["ed"]])),
        ("SELECT e.name, b.name FROM emp e JOIN emp b ON e.boss = b.id ORDER BY 1", rows(&[&["bob", "ann"], &["cy", "ann"], &["di", "cy"], &["ed", "cy"]])),
        ("SELECT count(*) FROM emp, dept", rows(&[&["15"]])),
        ("SELECT e.name, d.name FROM emp e JOIN dept d ON e.dept = d.id AND e.salary > 80 ORDER BY 1", rows(&[&["ann", "eng"], &["bob", "eng"]])),
        ("SELECT e.name, d.name FROM emp e LEFT JOIN dept d ON e.dept = d.id AND d.name = 'ops' ORDER BY 1", rows(&[&["ann", "NULL"], &["bob", "NULL"], &["cy", "ops"], &["di", "ops"], &["ed", "NULL"]])),
        ("SELECT e.name FROM emp e JOIN dept d ON e.dept < d.id ORDER BY 1, d.id", rows(&[&["ann"], &["ann"], &["bob"], &["bob"], &["cy"], &["di"]])),
    ];
    for algo in ["auto", "hash", "merge", "nested_loop"] {
        run(&mut c, &format!("SET join_algo = {algo}"));
        for (sql, want) in &queries {
            assert_eq!(&q(&mut c, sql), want, "join_algo={algo}: {sql}");
        }
    }
}

#[test]
fn aggregation() {
    let (_db, mut c) = mem();
    seed(&mut c);
    assert_eq!(q(&mut c, "SELECT dept, count(*), sum(salary), min(name), max(name) FROM emp GROUP BY dept ORDER BY dept"), rows(&[&["NULL", "1", "50.0", "ed", "ed"], &["1", "2", "190.5", "ann", "bob"], &["2", "2", "70.0", "cy", "di"]]));
    assert_eq!(q(&mut c, "SELECT dept FROM emp GROUP BY dept HAVING count(*) > 1 ORDER BY 1"), rows(&[&["1"], &["2"]]));
    assert_eq!(q(&mut c, "SELECT count(DISTINCT dept), count(DISTINCT boss), sum(DISTINCT boss) FROM emp"), rows(&[&["2", "2", "4"]]));
    assert_eq!(q(&mut c, "SELECT dept, avg(salary) FROM emp GROUP BY dept ORDER BY 1"), rows(&[&["NULL", "50.0"], &["1", "95.25"], &["2", "70.0"]]));
    assert_eq!(q(&mut c, "SELECT dept % 2 AS p, count(*) FROM emp WHERE dept IS NOT NULL GROUP BY dept % 2 ORDER BY p"), rows(&[&["0", "2"], &["1", "2"]]));
    assert_eq!(err(&mut c, "SELECT name, count(*) FROM emp"), "SEMANTIC");
    assert_eq!(err(&mut c, "SELECT dept FROM emp GROUP BY name"), "SEMANTIC");
}

#[test]
fn ordering_limits_and_topn() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE n (v INTEGER); INSERT INTO n VALUES (5),(3),(9),(1),(7),(3);");
    assert_eq!(q(&mut c, "SELECT v FROM n ORDER BY v LIMIT 3"), rows(&[&["1"], &["3"], &["3"]]));
    assert_eq!(q(&mut c, "SELECT v FROM n ORDER BY v DESC LIMIT 2 OFFSET 1"), rows(&[&["7"], &["5"]]));
    assert_eq!(q(&mut c, "SELECT v FROM n ORDER BY v LIMIT 0"), Vec::<Vec<String>>::new());
    assert_eq!(q(&mut c, "SELECT v FROM n ORDER BY v LIMIT 10 OFFSET 4"), rows(&[&["7"], &["9"]]));
    assert_eq!(q(&mut c, "SELECT v, v * 2 AS d FROM n ORDER BY d DESC, v LIMIT 2"), rows(&[&["9", "18"], &["7", "14"]]));
    assert_eq!(q(&mut c, "SELECT v FROM n ORDER BY 1 LIMIT 1 OFFSET 2"), rows(&[&["3"]]));
}

#[test]
fn set_operations() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE a (v INTEGER); CREATE TABLE b (v INTEGER); INSERT INTO a VALUES (1),(1),(2),(3),(NULL); INSERT INTO b VALUES (1),(3),(3),(4),(NULL);");
    assert_eq!(q(&mut c, "SELECT v FROM a UNION SELECT v FROM b ORDER BY 1"), rows(&[&["NULL"], &["1"], &["2"], &["3"], &["4"]]));
    assert_eq!(q(&mut c, "SELECT count(*) FROM (SELECT v FROM a UNION ALL SELECT v FROM b) u"), rows(&[&["10"]]));
    assert_eq!(q(&mut c, "SELECT v FROM a INTERSECT SELECT v FROM b ORDER BY 1"), rows(&[&["NULL"], &["1"], &["3"]]));
    assert_eq!(q(&mut c, "SELECT v FROM a EXCEPT SELECT v FROM b ORDER BY 1"), rows(&[&["2"]]));
    assert_eq!(q(&mut c, "SELECT v FROM a INTERSECT ALL SELECT v FROM b ORDER BY 1"), rows(&[&["NULL"], &["1"], &["3"]]));
    assert_eq!(q(&mut c, "SELECT v FROM a EXCEPT ALL SELECT v FROM b ORDER BY 1"), rows(&[&["1"], &["2"]]));
    assert_eq!(err(&mut c, "SELECT v FROM a UNION SELECT v, v FROM b"), "SEMANTIC");
}

#[test]
fn window_functions() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE w (id INTEGER PRIMARY KEY, g TEXT, v INTEGER); INSERT INTO w VALUES (1,'a',10),(2,'a',20),(3,'a',20),(4,'b',5),(5,'b',NULL),(6,'b',7);");
    assert_eq!(
        q(&mut c, "SELECT id, row_number() OVER (PARTITION BY g ORDER BY v, id), rank() OVER (PARTITION BY g ORDER BY v), dense_rank() OVER (PARTITION BY g ORDER BY v) FROM w ORDER BY id"),
        rows(&[&["1", "1", "1", "1"], &["2", "2", "2", "2"], &["3", "3", "2", "2"], &["4", "2", "2", "2"], &["5", "1", "1", "1"], &["6", "3", "3", "3"]])
    );
    assert_eq!(q(&mut c, "SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id) FROM w ORDER BY id"), rows(&[&["1", "10"], &["2", "30"], &["3", "50"], &["4", "5"], &["5", "5"], &["6", "12"]]));
    assert_eq!(q(&mut c, "SELECT id, sum(v) OVER (PARTITION BY g ORDER BY v) FROM w WHERE g = 'a' ORDER BY id"), rows(&[&["1", "10"], &["2", "50"], &["3", "50"]]));
    assert_eq!(q(&mut c, "SELECT id, lag(v) OVER (ORDER BY id), lead(v, 2, -1) OVER (ORDER BY id) FROM w ORDER BY id"), rows(&[&["1", "NULL", "20"], &["2", "10", "5"], &["3", "20", "NULL"], &["4", "20", "7"], &["5", "5", "-1"], &["6", "NULL", "-1"]]));
    assert_eq!(q(&mut c, "SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w ORDER BY id"), rows(&[&["1", "30"], &["2", "50"], &["3", "45"], &["4", "25"], &["5", "12"], &["6", "7"]]));
    assert_eq!(q(&mut c, "SELECT id, first_value(v) OVER (PARTITION BY g ORDER BY id), last_value(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM w ORDER BY id"), rows(&[&["1", "10", "20"], &["2", "10", "20"], &["3", "10", "20"], &["4", "5", "7"], &["5", "5", "7"], &["6", "5", "7"]]));
    assert_eq!(q(&mut c, "SELECT id, ntile(4) OVER (ORDER BY id) FROM w ORDER BY id"), rows(&[&["1", "1"], &["2", "1"], &["3", "2"], &["4", "2"], &["5", "3"], &["6", "4"]]));
    assert_eq!(q(&mut c, "SELECT count(*) OVER (), count(v) OVER () FROM w LIMIT 1"), rows(&[&["6", "5"]]));
}

#[test]
fn subqueries_and_ctes() {
    let (_db, mut c) = mem();
    seed(&mut c);
    assert_eq!(q(&mut c, "SELECT name FROM emp WHERE dept IN (SELECT id FROM dept WHERE name <> 'ops') ORDER BY 1"), rows(&[&["ann"], &["bob"]]));
    assert_eq!(q(&mut c, "SELECT name FROM emp WHERE dept NOT IN (SELECT id FROM dept WHERE name = 'ops') ORDER BY 1"), rows(&[&["ann"], &["bob"]]));
    assert_eq!(q(&mut c, "SELECT name FROM emp WHERE salary > (SELECT avg(salary) FROM emp) ORDER BY 1"), rows(&[&["ann"], &["bob"]]));
    assert_eq!(q(&mut c, "SELECT (SELECT max(salary) FROM emp), (SELECT count(*) FROM dept)"), rows(&[&["100.5", "3"]]));
    assert_eq!(err(&mut c, "SELECT (SELECT id FROM dept)"), "RUNTIME");
    assert_eq!(q(&mut c, "WITH hi AS (SELECT * FROM emp WHERE salary >= 70) SELECT count(*), max(name) FROM hi"), rows(&[&["3", "cy"]]));
    assert_eq!(q(&mut c, "WITH a(x) AS (SELECT id FROM dept), b AS (SELECT x * 2 AS y FROM a) SELECT y FROM b ORDER BY y"), rows(&[&["2"], &["4"], &["6"]]));
    assert_eq!(q(&mut c, "SELECT d.name, t.n FROM dept d JOIN (SELECT dept, count(*) n FROM emp GROUP BY dept) t ON t.dept = d.id ORDER BY 1"), rows(&[&["eng", "2"], &["ops", "2"]]));
    assert_eq!(q(&mut c, "SELECT EXISTS (SELECT 1 FROM emp WHERE salary > 1000), NOT EXISTS (SELECT 1 FROM emp WHERE salary > 1000)"), rows(&[&["false", "true"]]));
    assert_eq!(q(&mut c, "SELECT 1 IN (SELECT boss FROM emp), 2 IN (SELECT boss FROM emp), 2 NOT IN (SELECT boss FROM emp)"), rows(&[&["true", "NULL", "NULL"]]));
}

#[test]
fn prepared_statements_and_parameters() {
    let (_db, mut c) = mem();
    seed(&mut c);
    let p = c.prepare("SELECT name FROM emp WHERE dept = ? AND salary > ? ORDER BY name").unwrap();
    assert_eq!(p.param_count, 2);
    let r = c.run(&p, &[Value::Int(1), Value::Real(95.0)]).unwrap().rows().unwrap();
    assert_eq!(r.len(), 1);
    let r = c.run(&p, &[Value::Int(2), Value::Int(0)]).unwrap().rows().unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(c.run(&p, &[Value::Int(1)]).err().map(|e| e.code()), Some("SEMANTIC"));
    let ins = c.prepare("INSERT INTO dept VALUES (?, ?)").unwrap();
    assert_eq!(c.run(&ins, &[Value::Int(9), Value::text("it's")]).unwrap().affected(), 1);
    assert_eq!(q(&mut c, "SELECT name FROM dept WHERE id = 9"), rows(&[&["it's"]]));
    // Parameters never change the statement structure: an injection attempt is just text.
    c.run(&ins, &[Value::Int(10), Value::text("x'); DROP TABLE dept; --")]).unwrap();
    assert_eq!(q(&mut c, "SELECT count(*) FROM dept"), rows(&[&["5"]]));
}

#[test]
fn transactions_and_snapshot_isolation() {
    let (db, mut c1) = mem();
    let mut c2 = db.connect();
    run(&mut c1, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER); INSERT INTO t VALUES (1, 10);");
    run(&mut c2, "BEGIN");
    assert_eq!(q(&mut c2, "SELECT v FROM t"), rows(&[&["10"]]));
    run(&mut c1, "UPDATE t SET v = 20");
    assert_eq!(q(&mut c2, "SELECT v FROM t"), rows(&[&["10"]]), "a transaction keeps reading its snapshot");
    assert_eq!(q(&mut c1, "SELECT v FROM t"), rows(&[&["20"]]));
    assert_eq!(err(&mut c2, "UPDATE t SET v = 30"), "TXN");
    run(&mut c2, "ROLLBACK");
    assert_eq!(q(&mut c2, "SELECT v FROM t"), rows(&[&["20"]]));
    // Rollback undoes data and schema changes.
    run(&mut c1, "BEGIN; INSERT INTO t VALUES (2, 1); CREATE TABLE z (a INTEGER); INSERT INTO z VALUES (1); DELETE FROM t WHERE id = 1;");
    assert_eq!(q(&mut c1, "SELECT id FROM t"), rows(&[&["2"]]), "a transaction sees its own writes");
    assert_eq!(q(&mut c2, "SELECT id FROM t"), rows(&[&["1"]]), "others do not");
    run(&mut c1, "ROLLBACK");
    assert_eq!(q(&mut c1, "SELECT id FROM t"), rows(&[&["1"]]));
    assert_eq!(err(&mut c1, "SELECT * FROM z"), "CATALOG");
    run(&mut c1, "BEGIN; INSERT INTO t VALUES (3, 3); COMMIT");
    assert_eq!(q(&mut c2, "SELECT count(*) FROM t"), rows(&[&["2"]]));
    assert_eq!(err(&mut c1, "COMMIT"), "TXN");
    assert_eq!(err(&mut c1, "BEGIN; BEGIN").len() > 0, true);
    assert_eq!(q(&mut c1, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn persistence_across_reopen() {
    let dir = TempDir::new("persist");
    let path = dir.file("db.qdb");
    {
        let db = query_engine::db::Database::open(&path, test_config()).unwrap();
        let mut c = db.connect();
        run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT); CREATE INDEX ts ON t (s);");
        let vals: Vec<String> = (1..=500).map(|i| format!("({i}, 'row{i}')")).collect();
        run(&mut c, &format!("INSERT INTO t VALUES {}", vals.join(",")));
        run(&mut c, "DELETE FROM t WHERE id % 2 = 0; ANALYZE");
    }
    let db = query_engine::db::Database::open(&path, test_config()).unwrap();
    let mut c = db.connect();
    assert_eq!(q(&mut c, "SELECT count(*), min(id), max(id) FROM t"), rows(&[&["250", "1", "499"]]));
    assert_eq!(q(&mut c, "SELECT id FROM t WHERE s = 'row251'"), rows(&[&["251"]]));
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
    assert_eq!(q(&mut c, "SHOW TABLES"), rows(&[&["t", "2", "250", "true"]]));
}

#[test]
fn dropped_pages_are_reused() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE big (id INTEGER PRIMARY KEY, s TEXT)");
    let vals: Vec<String> = (1..=2000).map(|i| format!("({i}, '{}')", "x".repeat(60))).collect();
    run(&mut c, &format!("INSERT INTO big VALUES {}", vals.join(",")));
    let pages = |c: &mut query_engine::db::Connection| -> i64 { q(c, "PRAGMA stats").iter().find(|r| r[0] == "page_count").unwrap()[1].parse().unwrap() };
    let before = pages(&mut c);
    run(&mut c, "DROP TABLE big; CREATE TABLE big (id INTEGER PRIMARY KEY, s TEXT)");
    run(&mut c, &format!("INSERT INTO big VALUES {}", vals.join(",")));
    assert!(pages(&mut c) <= before + 2, "the file must not grow when a dropped table is rebuilt");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
}

#[test]
fn indexes_are_used_and_maintained() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT); CREATE INDEX ta ON t (a); CREATE INDEX tab ON t (a, b);");
    let vals: Vec<String> = (1..=3000).map(|i| format!("({i}, {}, 'k{}')", i % 100, i % 7)).collect();
    run(&mut c, &format!("INSERT INTO t VALUES {}", vals.join(",")));
    run(&mut c, "ANALYZE");
    let plan = |c: &mut query_engine::db::Connection, s: &str| q(c, &format!("EXPLAIN {s}")).iter().map(|r| r[0].clone()).collect::<Vec<_>>().join("\n");
    assert!(plan(&mut c, "SELECT id FROM t WHERE a = 5").contains("IndexScan"));
    assert!(plan(&mut c, "SELECT id FROM t WHERE id = 5").contains("RowidScan"));
    assert!(plan(&mut c, "SELECT id FROM t WHERE id BETWEEN 10 AND 20").contains("RowidScan"));
    assert!(plan(&mut c, "SELECT id FROM t WHERE b = 'k1'").contains("SeqScan"));
    let want = q(&mut c, "SELECT id FROM t WHERE a = 5 AND b = 'k5' ORDER BY id");
    run(&mut c, "SET use_indexes = off");
    assert_eq!(q(&mut c, "SELECT id FROM t WHERE a = 5 AND b = 'k5' ORDER BY id"), want);
    run(&mut c, "SET use_indexes = on");
    // Maintenance: update the indexed column, delete, reinsert; every row stays findable.
    run(&mut c, "UPDATE t SET a = a + 1000 WHERE id % 3 = 0; DELETE FROM t WHERE id % 5 = 0; INSERT INTO t VALUES (9999, 5, 'k5')");
    for sql in ["SELECT count(*) FROM t WHERE a = 5", "SELECT count(*) FROM t WHERE a > 1050", "SELECT count(*) FROM t WHERE a >= 1099 OR a < 1", "SELECT count(*) FROM t WHERE a = 5 AND b = 'k5'", "SELECT count(*) FROM t WHERE a < 3"] {
        run(&mut c, "SET use_indexes = on");
        let with = q(&mut c, sql);
        run(&mut c, "SET use_indexes = off");
        assert_eq!(with, q(&mut c, sql), "{sql}");
    }
    run(&mut c, "SET use_indexes = on");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
    run(&mut c, "DROP INDEX ta");
    assert_eq!(err(&mut c, "DROP INDEX t_pk"), "CATALOG");
    assert_eq!(q(&mut c, "PRAGMA integrity_check"), rows(&[&["ok"]]));
    assert_eq!(err(&mut c, "CREATE UNIQUE INDEX tu ON t (b)"), "CONSTRAINT");
}

#[test]
fn explain_analyze_reports_actual_rows() {
    let (_db, mut c) = mem();
    seed(&mut c);
    let out: Vec<String> = q(&mut c, "EXPLAIN ANALYZE SELECT d.name, count(*) FROM emp e JOIN dept d ON e.dept = d.id GROUP BY d.name").into_iter().map(|r| r[0].clone()).collect();
    let text = out.join("\n");
    assert!(text.contains("actual rows=2"), "{text}");
    assert!(text.contains("execution: 2 rows"), "{text}");
    assert!(text.contains("HashAggregate"), "{text}");
}

#[test]
fn parse_errors_carry_positions() {
    let (_db, mut c) = mem();
    match c.execute("SELECT 1\nFROM WHERE") {
        Err(query_engine::error::Error::Parse { line, col, .. }) => {
            assert_eq!(line, 2);
            assert!(col >= 6);
        }
        other => panic!("expected a parse error, got {:?}", other.map(|_| ())),
    }
    assert_eq!(err(&mut c, "SELECT nope FROM nothing"), "CATALOG");
    assert_eq!(err(&mut c, "SELEC 1"), "PARSE");
    assert_eq!(err(&mut c, "SELECT 1 +"), "PARSE");
    assert_eq!(err(&mut c, "SELECT 1; SELECT 2"), "PARSE");
}

#[test]
fn statement_timeout_and_settings() {
    let (_db, mut c) = mem();
    run(&mut c, "CREATE TABLE n (v INTEGER)");
    let vals: Vec<String> = (1..=300).map(|i| format!("({i})")).collect();
    run(&mut c, &format!("INSERT INTO n VALUES {}", vals.join(",")));
    run(&mut c, "SET statement_timeout = 1; SET join_algo = nested_loop");
    // 300^3 comparisons cannot finish in a millisecond.
    assert_eq!(err(&mut c, "SELECT count(*) FROM n a, n b, n c WHERE a.v + b.v + c.v > 0"), "RESOURCE");
    run(&mut c, "SET statement_timeout = 0; SET join_algo = auto");
    assert_eq!(q(&mut c, "SELECT count(*) FROM n"), rows(&[&["300"]]));
    assert_eq!(err(&mut c, "SET no_such_setting = 1"), "SEMANTIC");
    assert_eq!(err(&mut c, "SET memory_limit = lots"), "SEMANTIC");
}
