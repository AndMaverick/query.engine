"""Tests for qeclient. Starts the real qe-server binary (path in QE_SERVER_BIN)."""

import os
import subprocess
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import qeclient  # noqa: E402

TOKEN = "python-client-test-token-0123456789"


class ServerCase(unittest.TestCase):
    proc = None

    @classmethod
    def setUpClass(cls):
        binary = os.environ.get("QE_SERVER_BIN")
        if not binary:
            raise unittest.SkipTest("QE_SERVER_BIN not set")
        base = os.environ.get("QE_TEST_DIR") or tempfile.mkdtemp(prefix="qe-py-")
        token_file = os.path.join(base, "py-token")
        with open(token_file, "w") as f:
            f.write(TOKEN + "\n")
        cls.proc = subprocess.Popen(
            [binary, os.path.join(base, "py.qdb"), "--listen", "127.0.0.1:0", "--token-file", token_file, "--no-sync"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        banner = cls.proc.stdout.readline().strip()
        assert banner.startswith("listening on "), banner
        host, port = banner[len("listening on "):].rsplit(":", 1)
        cls.host, cls.port = host, int(port)

    @classmethod
    def tearDownClass(cls):
        if cls.proc:
            cls.proc.terminate()
            cls.proc.wait(timeout=10)

    def conn(self):
        return qeclient.connect(self.host, self.port, token=TOKEN)


class TestClient(ServerCase):
    def test_auth(self):
        with self.assertRaises(qeclient.Error) as cm:
            qeclient.connect(self.host, self.port, token="wrong-token-wrong-token")
        self.assertEqual(cm.exception.code, "AUTH")
        with self.assertRaises(qeclient.Error) as cm:
            qeclient.connect(self.host, self.port)
        self.assertEqual(cm.exception.code, "AUTH")

    def test_round_trip_types(self):
        with self.conn() as db:
            db.ping()
            db.execute("CREATE TABLE types (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, b BOOLEAN)")
            r = db.execute("INSERT INTO types VALUES (?, ?, ?, ?, ?)", [1, 2 ** 62, 3.0, "héllo \U0001F600", True])
            self.assertEqual(r.affected, 1)
            db.execute("INSERT INTO types VALUES (?, ?, ?, ?, ?)", [2, None, None, None, None])
            rows = db.query("SELECT i, r, s, b FROM types ORDER BY id")
            self.assertEqual(rows[0], [2 ** 62, 3.0, "héllo \U0001F600", True])
            self.assertIsInstance(rows[0][1], float)
            self.assertIsInstance(rows[0][0], int)
            self.assertEqual(rows[1], [None, None, None, None])
            res = db.execute("SELECT id AS ident, s FROM types")
            self.assertEqual(res.columns, ["ident", "s"])
            self.assertEqual(res.types, ["INTEGER", "TEXT"])
            self.assertEqual(res.dicts()[1], {"ident": 2, "s": None})
            self.assertEqual(db.query("SELECT ?", [-2 ** 63])[0][0], -2 ** 63)
            db.execute("DROP TABLE types")

    def test_injection_is_data(self):
        with self.conn() as db:
            db.execute("CREATE TABLE inj (id INTEGER PRIMARY KEY, v TEXT)")
            evil = "x'); DROP TABLE inj; --"
            db.execute("INSERT INTO inj (v) VALUES (?)", [evil])
            self.assertEqual(db.query("SELECT v FROM inj")[0][0], evil)
            self.assertEqual(db.query("SELECT count(*) FROM inj")[0][0], 1)
            db.execute("DROP TABLE inj")

    def test_errors_carry_codes(self):
        with self.conn() as db:
            with self.assertRaises(qeclient.Error) as cm:
                db.execute("SELEC 1")
            self.assertEqual((cm.exception.code, cm.exception.line, cm.exception.column), ("PARSE", 1, 1))
            with self.assertRaises(qeclient.Error) as cm:
                db.execute("SELECT * FROM nope")
            self.assertEqual(cm.exception.code, "CATALOG")
            with self.assertRaises(qeclient.Error) as cm:
                db.script("CREATE TABLE e (id INTEGER PRIMARY KEY); INSERT INTO e VALUES (1); INSERT INTO e VALUES (1)")
            self.assertEqual((cm.exception.code, cm.exception.completed), ("CONSTRAINT", 2))
            self.assertEqual(db.query("SELECT 1 + 1")[0][0], 2)
            db.execute("DROP TABLE e")

    def test_transactions_and_isolation(self):
        with self.conn() as a, self.conn() as b:
            a.execute("CREATE TABLE tx (id INTEGER PRIMARY KEY, v INTEGER)")
            a.execute("INSERT INTO tx VALUES (1, 1)")
            a.begin()
            a.execute("INSERT INTO tx VALUES (2, 2)")
            self.assertEqual(a.query("SELECT count(*) FROM tx")[0][0], 2)
            self.assertEqual(b.query("SELECT count(*) FROM tx")[0][0], 1)
            a.rollback()
            self.assertEqual(a.query("SELECT count(*) FROM tx")[0][0], 1)
            a.begin()
            a.execute("INSERT INTO tx VALUES (2, 2)")
            a.commit()
            self.assertEqual(b.query("SELECT count(*) FROM tx")[0][0], 2)
            b.execute("DROP TABLE tx")

    def test_threads_with_separate_connections(self):
        with self.conn() as db:
            db.execute("CREATE TABLE th (id INTEGER PRIMARY KEY, w INTEGER, n INTEGER UNIQUE)")
        errors = []

        def work(w):
            try:
                with self.conn() as c:
                    for i in range(40):
                        c.execute("INSERT INTO th (w, n) VALUES (?, ?)", [w, w * 1000 + i])
            except Exception as e:  # pragma: no cover
                errors.append(e)

        ts = [threading.Thread(target=work, args=(w,)) for w in range(6)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(errors, [])
        with self.conn() as db:
            self.assertEqual(db.query("SELECT count(*), count(DISTINCT n) FROM th")[0], [240, 240])
            db.execute("DROP TABLE th")


if __name__ == "__main__":
    unittest.main(verbosity=1)
