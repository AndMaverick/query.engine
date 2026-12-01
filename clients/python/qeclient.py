"""Python client for the query.engine network server.

Standard library only. One Connection is one server session: transaction state and SET
values live as long as the connection.

    import qeclient
    with qeclient.connect("127.0.0.1", 7878, token="...") as db:
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
        db.execute("INSERT INTO t (name) VALUES (?)", ["ann"])
        for row in db.query("SELECT id, name FROM t"):
            print(row)

Parameters are bound by the server (never spliced into SQL). Supported parameter types are
None, bool, int, float and str. Result rows are lists of the same Python types. Integers
keep full 64 bit precision; a REAL always arrives as float, an INTEGER as int.
"""

import hashlib
import json
import socket

PROTOCOL = 1
MAX_LINE = 64 << 20


class Error(Exception):
    """A statement or protocol failure. `code` is the engine's stable error class
    (PARSE, SEMANTIC, TYPE, CONSTRAINT, CATALOG, UNSUPPORTED, RUNTIME, RESOURCE,
    CORRUPTION, TXN, AUTH, PROTOCOL, IO). Parse errors also carry `line` and `column`."""

    def __init__(self, code, message, line=None, column=None, completed=None):
        super().__init__("%s: %s" % (code, message))
        self.code = code
        self.message = message
        self.line = line
        self.column = column
        self.completed = completed


class Result:
    """Outcome of one statement: rows (with columns and stats), an affected count, or a status."""

    def __init__(self, obj):
        self.columns = [c["name"] for c in obj.get("columns", [])]
        self.types = [c["type"] for c in obj.get("columns", [])]
        self.rows = obj.get("rows", [])
        self.affected = obj.get("affected")
        self.status = obj.get("ok")
        self.stats = obj.get("stats", {})

    def __iter__(self):
        return iter(self.rows)

    def __len__(self):
        return len(self.rows)

    def dicts(self):
        return [dict(zip(self.columns, r)) for r in self.rows]


def _raise(obj):
    e = obj["error"]
    raise Error(e.get("code", "PROTOCOL"), e.get("message", ""), e.get("line"), e.get("column"), obj.get("completed"))


def auth_proof(nonce, token):
    """hex(sha256(nonce + ":" + hex(sha256(token)))), matching the server."""
    h = hashlib.sha256(token.encode("utf-8")).hexdigest()
    return hashlib.sha256((nonce + ":" + h).encode("utf-8")).hexdigest()


class Connection:
    def __init__(self, host="127.0.0.1", port=7878, token=None, timeout=60.0):
        self._sock = socket.create_connection((host, port), timeout=timeout)
        self._sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self._file = self._sock.makefile("rb")
        hello = self._read()
        if "error" in hello:
            _raise(hello)
        if hello.get("server") != "query.engine":
            raise Error("PROTOCOL", "peer is not a query.engine server")
        if hello.get("protocol") != PROTOCOL:
            raise Error("PROTOCOL", "unsupported protocol version %r" % hello.get("protocol"))
        self.server_version = hello.get("version")
        if hello.get("auth") == "required":
            if token is None:
                self.close()
                raise Error("AUTH", "the server requires a token")
            self._send({"auth": auth_proof(hello["nonce"], token)})
            r = self._read()
            if "error" in r:
                self.close()
                _raise(r)

    def _send(self, obj):
        self._sock.sendall(json.dumps(obj, separators=(",", ":")).encode("utf-8") + b"\n")

    def _read(self):
        line = self._file.readline(MAX_LINE)
        if not line:
            raise Error("PROTOCOL", "connection closed by the server")
        return json.loads(line)

    def _call(self, obj):
        self._send(obj)
        r = self._read()
        if "error" in r:
            _raise(r)
        return r

    def execute(self, sql, params=None):
        """Run one statement. Returns a Result."""
        req = {"sql": sql}
        if params:
            req["params"] = list(params)
        return Result(self._call(req))

    def query(self, sql, params=None):
        """Run one statement and return its rows as a list of lists."""
        return self.execute(sql, params).rows

    def script(self, sql):
        """Run several `;` separated statements. Returns a list of Result. A failure raises
        Error whose `completed` attribute is the number of statements that ran."""
        return [Result(r) for r in self._call({"script": sql})["results"]]

    def ping(self):
        self._call({"op": "ping"})

    def begin(self):
        self.execute("BEGIN")

    def commit(self):
        self.execute("COMMIT")

    def rollback(self):
        self.execute("ROLLBACK")

    def close(self):
        try:
            self._send({"op": "close"})
        except OSError:
            pass
        try:
            self._file.close()
            self._sock.close()
        except OSError:
            pass

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


def connect(host="127.0.0.1", port=7878, token=None, timeout=60.0):
    return Connection(host, port, token, timeout)
