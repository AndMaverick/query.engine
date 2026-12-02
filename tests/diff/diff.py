#!/usr/bin/env python3
"""Randomised differential test of query.engine against SQLite.

For every seed the harness generates a schema, data, a set of random queries and a set of
random data modifications. Each statement runs on SQLite (the reference, via the Python
standard library) and on the `qe` command line client. Queries run on qe under several
engine configurations (join algorithms, optimizer on and off, tiny memory limits that force
spilling, tiny batch sizes), and every configuration must produce SQLite's result.

Comparison rules (see docs/TESTING.md):
  * rows are compared as sequences when the generated ORDER BY is total, else as multisets;
  * numbers compare by value (3 equals 3.0, reals within a relative 1e-9);
  * booleans compare as 0/1 (SQLite has no boolean type);
  * both engines failing counts as agreement, one failing is a divergence, except that qe
    answering UNSUPPORTED for valid SQL is tallied separately as a documented limitation.
"""
import argparse
import json
import math
import os
import random
import sqlite3
import subprocess
import sys
import tempfile
from collections import Counter

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))

VOCAB = ["a", "b", "ab", "abc", "ba", "", "B", "x y", "12", "3x", " 7", "zz", "a%", "_b"]


# ----------------------------------------------------------------------------- schema


class Table:
    def __init__(self, name, cols):
        self.name = name
        self.cols = cols  # list of (name, type, notnull); type in i r s
        self.rows = 0

    def ddl(self):
        parts = ["id INTEGER PRIMARY KEY"]
        for n, t, nn in self.cols:
            parts.append("%s %s%s" % (n, {"i": "INTEGER", "r": "REAL", "s": "TEXT"}[t], " NOT NULL" if nn else ""))
        return "CREATE TABLE %s (%s)" % (self.name, ", ".join(parts))


WIDE = [False]


def lit(rng, t, nullable):
    if nullable and rng.random() < 0.13:
        return "NULL"
    if t == "i":
        if WIDE[0]:
            return str(rng.randint(0, 1500))
        if rng.random() < 0.05:
            return str(rng.randint(-1000, 1000))
        return str(rng.randint(-3, 12))
    if t == "r":
        return repr(rng.randint(-20, 40) / 4.0)
    v = rng.choice(VOCAB)
    return "'" + v.replace("'", "''") + "'"


def gen_schema(rng, ntables):
    tables = []
    for k in range(ntables):
        cols = []
        ncols = rng.randint(3, 6)
        types = ["i", "r", "s"] + [rng.choice("irs") for _ in range(ncols - 3)]
        rng.shuffle(types)
        counts = Counter()
        for t in types:
            counts[t] += 1
            cols.append(("%s%d" % (t, counts[t]), t, rng.random() < 0.2))
        tables.append(Table("t%d" % (k + 1), cols))
    return tables


def gen_inserts(rng, tab, nrows):
    stmts = []
    ids = list(range(1, nrows + 1))
    if rng.random() < 0.5:
        rng.shuffle(ids)
    rows = []
    for i in ids:
        vals = [str(i)] + [lit(rng, t, not nn) for _, t, nn in tab.cols]
        rows.append("(" + ", ".join(vals) + ")")
    for j in range(0, len(rows), 40):
        stmts.append("INSERT INTO %s VALUES %s" % (tab.name, ", ".join(rows[j:j + 40])))
    tab.rows = nrows
    return stmts


# -------------------------------------------------------------------------- expressions


class Gen:
    """Typed random SQL generator. A scope is a list of (reference, type) column entries."""

    def __init__(self, rng, tables, allow_cross=True):
        self.large = not allow_cross
        self.rng = rng
        self.tables = tables
        self.alias_n = 0
        self.allow_cross = allow_cross

    def pick(self, scope, t):
        c = [r for r, ty in scope if ty == t]
        return self.rng.choice(c) if c else None

    def small_int(self):
        return str(self.rng.randint(-3, 9))

    def int_expr(self, scope, d):
        r = self.rng
        if d <= 0 or r.random() < 0.25:
            c = self.pick(scope, "i")
            return c if c and r.random() < 0.75 else self.small_int()
        k = r.randint(0, 12)
        a = lambda: self.int_expr(scope, d - 1)
        if k <= 2:
            return "(%s %s %s)" % (a(), r.choice(["+", "-", "*"]), a())
        if k == 3:
            return "(%s %s %s)" % (a(), r.choice(["/", "%"]), a())
        if k == 4:
            return "abs(%s)" % a()
        if k == 5:
            return "(- %s)" % a()
        if k == 6:
            return "length(%s)" % self.text_expr(scope, d - 1)
        if k == 7:
            return "coalesce(%s, %s)" % (a(), a())
        if k == 8:
            return "CASE WHEN %s THEN %s ELSE %s END" % (self.bool_expr(scope, d - 1), a(), a())
        if k == 9:
            return "CAST(%s AS INTEGER)" % self.real_expr(scope, d - 1)
        if k == 10:
            return "instr(%s, %s)" % (self.text_expr(scope, d - 1), self.text_expr(scope, d - 1))
        if k == 11:
            return "%s(%s, %s)" % (r.choice(["min", "max"]), a(), a())
        return "nullif(%s, %s)" % (a(), a())

    def real_expr(self, scope, d):
        r = self.rng
        if d <= 0 or r.random() < 0.25:
            c = self.pick(scope, "r")
            return c if c and r.random() < 0.75 else repr(r.randint(-8, 16) / 4.0)
        k = r.randint(0, 8)
        a = lambda: self.real_expr(scope, d - 1)
        mix = lambda: self.rng.choice([a, lambda: self.int_expr(scope, d - 1)])()
        if k <= 2:
            return "(%s %s %s)" % (a(), r.choice(["+", "-", "*"]), mix())
        if k == 3:
            return "(%s / %s)" % (a(), mix())
        if k == 4:
            return "abs(%s)" % a()
        if k == 5:
            return "round(%s)" % a()
        if k == 6:
            return "round(%s, %d)" % (a(), r.randint(0, 2))
        if k == 7:
            return "CAST(%s AS REAL)" % self.int_expr(scope, d - 1)
        return "coalesce(%s, %s)" % (a(), a())

    def text_expr(self, scope, d):
        r = self.rng
        if d <= 0 or r.random() < 0.3:
            c = self.pick(scope, "s")
            return c if c and r.random() < 0.8 else "'" + r.choice(VOCAB).replace("'", "''") + "'"
        k = r.randint(0, 11)
        a = lambda: self.text_expr(scope, d - 1)
        if k <= 1:
            return "(%s || %s)" % (a(), a())
        if k == 2:
            return "lower(%s)" % a()
        if k == 3:
            return "upper(%s)" % a()
        if k == 4:
            return "substr(%s, %s, %s)" % (a(), r.randint(-3, 4), r.randint(0, 4))
        if k == 5:
            return "%s(%s)" % (r.choice(["trim", "ltrim", "rtrim"]), a())
        if k == 6:
            return "replace(%s, '%s', '%s')" % (a(), r.choice("abx"), r.choice(["", "z", "yy"]))
        if k == 7:
            return "coalesce(%s, %s)" % (a(), a())
        if k == 8:
            return "CASE WHEN %s THEN %s ELSE %s END" % (self.bool_expr(scope, d - 1), a(), a())
        if k == 9:
            return "CAST(%s AS TEXT)" % self.int_expr(scope, d - 1)
        if k == 10:
            return "substr(%s, %s)" % (a(), r.randint(-3, 4))
        return "(%s || CAST(%s AS TEXT))" % (a(), self.int_expr(scope, d - 1))

    def num_expr(self, scope, d):
        return self.rng.choice([self.int_expr, self.real_expr])(scope, d)

    def bool_expr(self, scope, d):
        r = self.rng
        k = r.randint(0, 14) if d > 0 else r.randint(0, 6)
        if k <= 2:
            t = r.choice("irs")
            f = {"i": self.int_expr, "r": self.real_expr, "s": self.text_expr}[t]
            if t != "s" and r.random() < 0.3:
                f2 = self.num_expr
            else:
                f2 = f
            return "(%s %s %s)" % (f(scope, d - 1), r.choice(["=", "<>", "<", "<=", ">", ">="]), f2(scope, d - 1))
        if k == 3:
            t = r.choice("irs")
            f = {"i": self.int_expr, "r": self.real_expr, "s": self.text_expr}[t]
            return "(%s IS %sNULL)" % (f(scope, d - 1), r.choice(["", "NOT "]))
        if k == 4:
            f = self.int_expr
            return "(%s %sBETWEEN %s AND %s)" % (f(scope, d - 1), r.choice(["", "NOT "]), self.small_int(), self.small_int())
        if k == 5:
            t = r.choice("is")
            if t == "i":
                items = [self.small_int() for _ in range(r.randint(1, 4))] + (["NULL"] if r.random() < 0.25 else [])
                return "(%s %sIN (%s))" % (self.int_expr(scope, d - 1), r.choice(["", "NOT "]), ", ".join(items))
            items = ["'%s'" % r.choice(VOCAB) for _ in range(r.randint(1, 3))] + (["NULL"] if r.random() < 0.25 else [])
            return "(%s %sIN (%s))" % (self.text_expr(scope, d - 1), r.choice(["", "NOT "]), ", ".join(items))
        if k == 6:
            c = self.pick(scope, "s")
            if c is None:
                return "(1 = 1)"
            return "(%s %sLIKE '%s')" % (c, r.choice(["", "NOT "]), r.choice(["a%", "%b", "_b%", "%", "ab_", "%a%", "a", "%x y%", "12%", "\\_b"]).replace("\\", ""))
        if k <= 9:
            return "(%s %s %s)" % (self.bool_expr(scope, d - 1), r.choice(["AND", "OR"]), self.bool_expr(scope, d - 1))
        if k == 10:
            return "(NOT %s)" % self.bool_expr(scope, d - 1)
        if k == 11:
            return self.subquery_pred(scope, d)
        if k == 12:
            return self.subquery_pred(scope, d)
        if k == 13:
            return "(%s IS %s)" % (self.int_expr(scope, d - 1), self.int_expr(scope, d - 1))
        return "(%s %s %s)" % (self.int_expr(scope, d - 1), r.choice(["<", ">", "="]), self.scalar_subquery("i"))

    # ---- subqueries

    def table_scope(self, tab, alias):
        s = [("%s.id" % alias, "i")]
        s += [("%s.%s" % (alias, n), t) for n, t, _ in tab.cols]
        return s

    def fresh(self):
        self.alias_n += 1
        return "q%d" % self.alias_n

    def scalar_subquery(self, ty):
        r = self.rng
        tab = r.choice(self.tables)
        al = self.fresh()
        cands = [n for n, t, _ in tab.cols if t == ty] or [n for n, t, _ in tab.cols if t == "i"]
        col = "%s.%s" % (al, r.choice(cands))
        agg = r.choice(["max", "min", "count", "sum"]) if ty != "s" else r.choice(["max", "min"])
        where = ""
        if r.random() < 0.5:
            where = " WHERE %s" % self.bool_expr(self.table_scope(tab, al), 1)
        e = "(SELECT %s(%s) FROM %s AS %s%s)" % (agg, col, tab.name, al, where)
        if ty == "r" and agg in ("count",):
            return e
        return e

    def subquery_pred(self, scope, d):
        r = self.rng
        tab = r.choice(self.tables)
        al = self.fresh()
        inner = self.table_scope(tab, al)
        k = r.randint(0, 3)
        if k == 0:
            t = r.choice("is")
            outer = self.pick(scope, t)
            cands = [n for n, ty, _ in tab.cols if ty == t]
            if not cands or outer is None:
                return "(1 = 1)"
            col = "%s.%s" % (al, r.choice(cands))
            w = (" WHERE %s" % self.bool_expr(inner, 1)) if r.random() < 0.5 else ""
            return "(%s %sIN (SELECT %s FROM %s AS %s%s))" % (outer, r.choice(["", "NOT "]), col, tab.name, al, w)
        # EXISTS, correlated or not
        conds = []
        oc = self.pick(scope, "i")
        ic = self.pick(inner, "i")
        if oc and r.random() < 0.8:
            conds.append("%s %s %s" % (ic, r.choice(["=", "<", ">", "<>"]), oc))
        if r.random() < 0.5:
            conds.append(self.bool_expr(inner, 1))
        w = (" WHERE " + " AND ".join(conds)) if conds else ""
        return "(%sEXISTS (SELECT 1 FROM %s AS %s%s))" % (r.choice(["", "NOT "]), tab.name, al, w)

    # ---- FROM clauses

    def from_clause(self, nrel_max=3):
        """Returns (sql, scope, single_table_alias_or_None, uses_cross_or_large)."""
        r = self.rng
        n = r.choice([1, 1, 2, 2, 3][:nrel_max + 2])
        tabs = [r.choice(self.tables) for _ in range(n)]
        aliases = [chr(ord("a") + i) for i in range(n)]
        sql = "%s AS %s" % (tabs[0].name, aliases[0])
        scope = self.table_scope(tabs[0], aliases[0])
        if n == 1 and r.random() < 0.18:
            # derived table
            tab = tabs[0]
            sc = self.table_scope(tab, "z")
            cols = [r.choice(sc) for _ in range(r.randint(2, 4))]
            names = ["c%d" % i for i in range(len(cols))]
            sel = ", ".join("%s AS %s" % (c[0], nm) for c, nm in zip(cols, names))
            w = (" WHERE %s" % self.bool_expr(sc, 1)) if r.random() < 0.5 else ""
            sql = "(SELECT %s FROM %s AS z%s) AS d" % (sel, tab.name, w)
            return sql, [("d.%s" % nm, c[1]) for c, nm in zip(cols, names)], None
        for i in range(1, n):
            tab, al = tabs[i], aliases[i]
            rs = self.table_scope(tab, al)
            kind = r.choice(["JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "CROSS JOIN"] if self.allow_cross else ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"])
            if kind == "CROSS JOIN":
                sql += " CROSS JOIN %s AS %s" % (tab.name, al)
            else:
                t = r.choice("ii" if self.large else "iis")
                lc, rc = self.pick(scope, t), self.pick(rs, t)
                if lc is None or rc is None:
                    lc, rc = self.pick(scope, "i"), self.pick(rs, "i")
                on = "%s = %s" % (lc, rc)
                if r.random() < 0.3:
                    on += " AND %s" % self.bool_expr(scope + rs, 1)
                elif r.random() < 0.1 and not self.large:
                    on = "%s %s %s" % (lc, r.choice(["<", ">="]), rc)
                sql += " %s %s AS %s ON %s" % (kind, tab.name, al, on)
            scope = scope + rs
        return sql, scope, (aliases[0] if n == 1 else None)

    # ---- full queries

    def total_order(self, ncols, extra=None):
        r = self.rng
        keys = []
        for _ in range(r.randint(0, 2)):
            keys.append("%d%s" % (r.randint(1, ncols), r.choice(["", " DESC"])))
        keys += [str(i + 1) for i in range(ncols)]
        return " ORDER BY " + ", ".join(keys)

    def select_list(self, scope, n):
        r = self.rng
        items = []
        for _ in range(n):
            k = r.random()
            if k < 0.35:
                items.append(r.choice(scope)[0])
            elif k < 0.55:
                items.append(self.int_expr(scope, 2))
            elif k < 0.7:
                items.append(self.real_expr(scope, 2))
            elif k < 0.85:
                items.append(self.text_expr(scope, 2))
            elif k < 0.93:
                items.append(self.bool_expr(scope, 1))
            else:
                items.append(self.scalar_subquery(r.choice("is")))
        return items

    def plain_query(self):
        r = self.rng
        sql, scope, single = self.from_clause()
        items = self.select_list(scope, r.randint(1, 4))
        distinct = "DISTINCT " if r.random() < 0.2 else ""
        w = (" WHERE %s" % self.bool_expr(scope, 2)) if r.random() < 0.7 else ""
        q = "SELECT %s%s FROM %s%s" % (distinct, ", ".join(items), sql, w)
        if r.random() < 0.6:
            q += self.total_order(len(items))
            if r.random() < 0.4:
                q += " LIMIT %d" % r.randint(0, 8)
                if r.random() < 0.5:
                    q += " OFFSET %d" % r.randint(0, 5)
            return q, True
        return q, False

    def agg_call(self, scope):
        r = self.rng
        k = r.randint(0, 9)
        if k == 0:
            return "count(*)"
        if k == 1:
            return "count(%s)" % r.choice(scope)[0]
        if k == 2:
            return "count(DISTINCT %s)" % r.choice(scope)[0]
        if k == 3:
            return "sum(%s)" % self.int_expr(scope, 1)
        if k == 4:
            return "sum(%s)" % self.real_expr(scope, 1)
        if k == 5:
            return "avg(%s)" % self.num_expr(scope, 1)
        if k == 6:
            return "%s(%s)" % (r.choice(["min", "max"]), r.choice(scope)[0])
        if k == 7:
            return "sum(DISTINCT %s)" % self.int_expr(scope, 0)
        if k == 8:
            return "%s(%s)" % (r.choice(["min", "max"]), self.text_expr(scope, 1))
        return "count(%s)" % self.bool_expr(scope, 1)

    def agg_query(self):
        r = self.rng
        sql, scope, single = self.from_clause(2)
        ngroup = r.choice([0, 1, 1, 2])
        keys = []
        for _ in range(ngroup):
            keys.append(r.choice(scope)[0] if r.random() < 0.8 else self.int_expr(scope, 1))
        keys = list(dict.fromkeys(keys))
        aggs = [self.agg_call(scope) for _ in range(r.randint(1, 3))]
        items = list(keys)
        if r.random() < 0.4:
            items.append("(%s + 1)" % aggs[0] if aggs[0].startswith(("count", "sum(")) else aggs[0])
        items += aggs
        w = (" WHERE %s" % self.bool_expr(scope, 1)) if r.random() < 0.5 else ""
        q = "SELECT %s FROM %s%s" % (", ".join(items), sql, w)
        if keys:
            q += " GROUP BY " + ", ".join(keys)
            if r.random() < 0.4:
                num = [a for a in aggs if a.startswith(("count", "sum", "avg"))]
                if num:
                    q += " HAVING %s %s %s" % (r.choice(num), r.choice([">", "<=", "<>"]), r.choice(["1", "2", "0", "3.5"]))
        if r.random() < 0.7:
            return q + self.total_order(len(items)), True
        return q, False

    def window_query(self):
        r = self.rng
        tab = r.choice(self.tables)
        al = "a"
        scope = self.table_scope(tab, al)
        parts = []
        outs = ["a.id"]
        for _ in range(r.randint(1, 3)):
            part = ""
            if r.random() < 0.6:
                part = "PARTITION BY %s " % r.choice(scope)[0]
            order_col = r.choice(scope)[0]
            order = "ORDER BY %s%s, a.id" % (order_col, r.choice(["", " DESC"]))
            k = r.randint(0, 9)
            frame = ""
            if k == 0:
                f = "row_number() OVER (%s%s)" % (part, order)
            elif k == 1:
                f = "rank() OVER (%s%s)" % (part, "ORDER BY %s" % order_col)
            elif k == 2:
                f = "dense_rank() OVER (%s%s)" % (part, "ORDER BY %s" % order_col)
            elif k == 3:
                f = "%s(%s) OVER (%s%s)" % (r.choice(["lag", "lead"]), r.choice(scope)[0], part, order)
            elif k == 4:
                f = "%s(%s, %d, -1) OVER (%s%s)" % (r.choice(["lag", "lead"]), self.pick(scope, "i"), r.randint(0, 3), part, order)
            elif k == 5:
                f = "%s(%s) OVER (%s%s)" % (r.choice(["first_value", "last_value"]), r.choice(scope)[0], part, order)
            elif k == 6:
                f = "%s(%s) OVER (%s%s)" % (r.choice(["sum", "count", "min", "max"]), self.pick(scope, "i"), part, "ORDER BY %s" % order_col)
            elif k == 7:
                lo = r.choice(["UNBOUNDED PRECEDING", "1 PRECEDING", "2 PRECEDING", "CURRENT ROW"])
                hi = r.choice(["CURRENT ROW", "1 FOLLOWING", "2 FOLLOWING", "UNBOUNDED FOLLOWING"])
                if lo == "CURRENT ROW" and hi == "CURRENT ROW" and r.random() < 0.5:
                    hi = "1 FOLLOWING"
                f = "%s(%s) OVER (%s%s ROWS BETWEEN %s AND %s)" % (r.choice(["sum", "avg", "count", "min", "max"]), self.num_expr(scope, 0), part, order, lo, hi)
            elif k == 8:
                f = "ntile(%d) OVER (%s%s)" % (r.randint(1, 4), part, order)
            else:
                f = "%s(%s) OVER (%s)" % (r.choice(["sum", "count", "max"]), self.pick(scope, "i"), part.strip())
            outs.append(f)
        w = (" WHERE %s" % self.bool_expr(scope, 1)) if r.random() < 0.4 else ""
        q = "SELECT %s FROM %s AS a%s ORDER BY 1" % (", ".join(outs), tab.name, w)
        return q, True

    def setop_query(self):
        r = self.rng
        n = r.randint(1, 3)
        types = [r.choice("isr") for _ in range(n)]

        def one():
            sql, scope, _ = self.from_clause(2)
            items = []
            for t in types:
                f = {"i": self.int_expr, "r": self.real_expr, "s": self.text_expr}[t]
                items.append(f(scope, 1))
            w = (" WHERE %s" % self.bool_expr(scope, 1)) if r.random() < 0.5 else ""
            return "SELECT %s FROM %s%s" % (", ".join(items), sql, w)

        op = r.choice(["UNION", "UNION ALL", "INTERSECT", "EXCEPT"])
        q = "%s %s %s" % (one(), op, one())
        if r.random() < 0.3:
            q = "%s %s %s" % (q, r.choice(["UNION", "UNION ALL", "EXCEPT"]), one())
        return q + " ORDER BY " + ", ".join(str(i + 1) for i in range(n)), True

    def cte_query(self):
        r = self.rng
        tab = r.choice(self.tables)
        sc = self.table_scope(tab, "z")
        cols = [r.choice(sc) for _ in range(r.randint(2, 4))]
        names = ["c%d" % i for i in range(len(cols))]
        sel = ", ".join("%s AS %s" % (c[0], nm) for c, nm in zip(cols, names))
        w = (" WHERE %s" % self.bool_expr(sc, 1)) if r.random() < 0.5 else ""
        scope = [("w.%s" % nm, c[1]) for c, nm in zip(cols, names)]
        items = self.select_list(scope, r.randint(1, 3))
        q = "WITH w AS (SELECT %s FROM %s AS z%s) SELECT %s FROM w%s" % (sel, tab.name, w, ", ".join(items), (" WHERE %s" % self.bool_expr(scope, 1)) if r.random() < 0.5 else "")
        return q + self.total_order(len(items)), True

    def query(self):
        r = self.rng.random()
        if r < 0.38:
            return self.plain_query()
        if r < 0.62:
            return self.agg_query()
        if r < 0.76:
            return self.window_query()
        if r < 0.9:
            return self.setop_query()
        return self.cte_query()

    # ---- data modification

    def dml(self, tab):
        r = self.rng
        sc = self.table_scope(tab, tab.name)
        sc_plain = [(ref.split(".", 1)[1], t) for ref, t in sc]
        k = r.randint(0, 6)
        if k == 0:
            vals = [str(r.randint(1, tab.rows + 5))] + [lit(r, t, True) for _, t, _ in tab.cols]
            return "INSERT INTO %s VALUES (%s)" % (tab.name, ", ".join(vals))
        if k == 1:
            tab.rows += 3
            base = 100000 + r.randint(0, 1000) * 10
            rows = []
            for j in range(3):
                rows.append("(%d, %s)" % (base + j, ", ".join(lit(r, t, not nn) for _, t, nn in tab.cols)))
            return "INSERT INTO %s VALUES %s" % (tab.name, ", ".join(rows))
        if k <= 3:
            cname, ct, nn = r.choice(tab.cols)
            f = {"i": self.int_expr, "r": self.real_expr, "s": self.text_expr}[ct]
            val = f(sc_plain, 1)
            if nn:
                val = "coalesce(%s, %s)" % (val, {"i": "0", "r": "0.0", "s": "''"}[ct])
            w = (" WHERE %s" % self.bool_expr(sc_plain, 1)) if r.random() < 0.8 else ""
            return "UPDATE %s SET %s = %s%s" % (tab.name, cname, val, w)
        if k == 4:
            return "UPDATE %s SET id = id + 1000000 WHERE %s" % (tab.name, self.bool_expr(sc_plain, 1))
        return "DELETE FROM %s WHERE %s" % (tab.name, self.bool_expr(sc_plain, 1))


# ---------------------------------------------------------------------------- execution


def sqlite_run(conn, sql):
    try:
        cur = conn.execute(sql)
        rows = cur.fetchall()
        return ("ok", rows)
    except sqlite3.Error as e:
        return ("err", str(e))


def norm_val(v):
    if v is None:
        return None
    if isinstance(v, bool):
        return int(v)
    if isinstance(v, (int, float)):
        return v
    return v


def num_eq(a, b):
    if a == b:
        return True
    return abs(a - b) <= 1e-9 * max(1.0, abs(a), abs(b))


def val_eq(a, b):
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, str) or isinstance(b, str):
        return isinstance(a, str) and isinstance(b, str) and a == b
    return num_eq(float(a), float(b)) if (isinstance(a, float) or isinstance(b, float)) else a == b


def row_eq(r1, r2):
    return len(r1) == len(r2) and all(val_eq(a, b) for a, b in zip(r1, r2))


def sort_key(row):
    out = []
    for v in row:
        if v is None:
            out.append((0, 0, ""))
        elif isinstance(v, str):
            out.append((2, 0, v))
        else:
            out.append((1, round(float(v), 6), ""))
    return out


def rows_equal(a, b, ordered):
    if len(a) != len(b):
        return False
    if ordered:
        return all(row_eq(x, y) for x, y in zip(a, b))
    sa, sb = sorted(a, key=sort_key), sorted(b, key=sort_key)
    if all(row_eq(x, y) for x, y in zip(sa, sb)):
        return True
    rest = list(sb)
    for x in sa:
        for i, y in enumerate(rest):
            if row_eq(x, y):
                del rest[i]
                break
        else:
            return False
    return True


CONFIGS = {
    "default": [],
    "hash": ["SET join_algo = hash"],
    "merge": ["SET join_algo = merge"],
    "nested_loop": ["SET join_algo = nested_loop"],
    "naive": ["SET optimizer = off", "SET use_indexes = off", "SET join_reorder = off"],
    "spill": ["SET memory_limit = 16384", "SET batch_size = 7"],
    "spill_merge": ["SET memory_limit = 16384", "SET join_algo = merge"],
    "spill_hash": ["SET memory_limit = 16384", "SET join_algo = hash"],
    "spill64k": ["SET memory_limit = 65536"],
    "tiny_batch": ["SET batch_size = 1"],
}
RESET = ["SET join_algo = auto", "SET optimizer = on", "SET use_indexes = on", "SET join_reorder = on", "SET memory_limit = 268435456", "SET batch_size = 1024"]


def run_qe(qe, setup_stmts, steps):
    """Run a script on qe. `steps` is a list of statements, one JSON result line each."""
    with tempfile.TemporaryDirectory() as d:
        script = os.path.join(d, "s.sql")
        with open(script, "w") as f:
            for s in setup_stmts + steps:
                f.write(s.rstrip().rstrip(";") + ";\n")
        p = subprocess.run([qe, ":memory:", "--json", "--keep-going", "--no-sync", "-f", script], capture_output=True, text=True, timeout=600)
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    res = []
    for l in lines:
        try:
            res.append(json.loads(l))
        except json.JSONDecodeError:
            res.append({"error": {"code": "HARNESS", "message": "unparseable output: " + l[:200]}})
    need = len(setup_stmts) + len(steps)
    if len(res) != need:
        raise RuntimeError("qe produced %d results for %d statements; stderr: %s" % (len(res), need, p.stderr[:500]))
    return res[len(setup_stmts):]


def _qe_script(qe, db, stmts, extra=()):
    with tempfile.TemporaryDirectory() as d:
        script = os.path.join(d, "s.sql")
        with open(script, "w") as f:
            for s in stmts:
                f.write(s.rstrip().rstrip(";") + ";\n")
        p = subprocess.run([qe, db, "--json", "--keep-going", "--no-sync", "-f", script, *extra], capture_output=True, text=True, timeout=600)
    return [json.loads(l) for l in p.stdout.splitlines() if l.strip()], p.stderr


def _qe_session(qe, db, stmts, kill):
    """Feed statements to one interactive qe process (its shell, on a pseudo terminal), one at a
    time, reading each statement's JSON result before sending the next. With `kill` the process
    is SIGKILLed afterwards (no clean shutdown, no final checkpoint), otherwise it is asked to
    exit normally."""
    import pty
    import tty
    master, slave = pty.openpty()
    tty.setraw(slave)
    p = subprocess.Popen([qe, db, "--json", "--keep-going", "--no-sync"], stdin=slave, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    os.close(slave)
    fd = p.stdout.fileno()

    def read_until_prompt():
        buf = b""
        while not buf.endswith(b"qe> "):
            chunk = os.read(fd, 65536)
            if not chunk:
                raise RuntimeError("qe session ended early")
            buf += chunk
        return buf[:-4].decode()

    out = []
    try:
        read_until_prompt()  # banner
        for st in stmts:
            os.write(master, (st.rstrip().rstrip(";") + ";\n").encode())
            text = read_until_prompt()
            lines = [l for l in text.splitlines() if l.strip()]
            if len(lines) != 1:
                raise RuntimeError("expected one result line, got %r" % text[:200])
            out.append(json.loads(lines[0]))
        if kill:
            p.kill()
        else:
            os.write(master, b".quit\n")
        p.wait(timeout=120)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        os.close(master)
        p.stdout.close()
    return out


def run_qe_persist(qe, setup_stmts, steps, rng, gen=None, tables=None):
    """Like run_qe, but against a database file that is closed and reopened between small
    chunks of the workload: a clean exit (checkpoint at close), or SIGKILL (the next open
    recovers from the log), with explicit PRAGMA checkpoint statements injected at random
    (including right before a crash) and, now and then, an uncommitted transaction that is
    killed and must vanish. Returns one result per step."""
    results = []
    with tempfile.TemporaryDirectory() as d:
        db = os.path.join(d, "p.qdb")
        res, err = _qe_script(qe, db, setup_stmts)
        if len(res) != len(setup_stmts):
            raise RuntimeError("persistent setup produced %d results for %d statements; %s" % (len(res), len(setup_stmts), err[:300]))
        i = 0
        while i < len(steps):
            n = rng.randint(1, 5)
            chunk = steps[i:i + n]
            if "BEGIN" in chunk and "ROLLBACK" not in chunk:
                j = steps.index("ROLLBACK", i)
                chunk = steps[i:j + 1]
            i += len(chunk)
            mix, marks = [], []
            for s in chunk:
                if rng.random() < 0.35:
                    mix.append("PRAGMA checkpoint")
                    marks.append(False)
                mix.append(s)
                marks.append(True)
            if rng.random() < 0.3:
                mix.append("PRAGMA checkpoint")
                marks.append(False)
            kill = rng.random() < 0.5
            out = _qe_session(qe, db, mix, kill)
            results += [r for r, keep in zip(out, marks) if keep]
            if gen is not None and tables and rng.random() < 0.25:
                # an uncommitted transaction that dies with the process must leave no trace
                doomed = ["BEGIN"] + [gen.dml(rng.choice(tables)) for _ in range(rng.randint(1, 3))]
                _qe_session(qe, db, doomed, True)
        # final reopen: everything must verify after recovery
        out = _qe_session(qe, db, ["PRAGMA integrity_check"], False)
        results.append(out[0])
    return results


class Stats:
    def __init__(self):
        self.queries = 0
        self.compared = 0
        self.both_error = 0
        self.unsupported = Counter()
        self.resource = 0
        self.resource_msgs = Counter()
        self.divergences = []
        self.dml = 0
        self.per_config = Counter()
        self.persist_runs = 0


def run_seed(seed, qe, st, scale, nq, outdir, persist=False):
    rng = random.Random(seed)
    WIDE[0] = scale == "large"
    tables = gen_schema(rng, rng.randint(2, 3))
    setup = []
    for t in tables:
        setup.append(t.ddl())
    for t in tables:
        n = rng.choice([0, 1, 5, 20, 40]) if scale == "small" else rng.randint(1500, 2500)
        setup += gen_inserts(rng, t, n)
    for t in tables:
        for _ in range(rng.randint(0, 3)):
            cols = rng.sample([c[0] for c in t.cols], rng.randint(1, min(2, len(t.cols))))
            setup.append("CREATE INDEX ix_%s_%d ON %s (%s)" % (t.name, rng.randint(0, 10 ** 6), t.name, ", ".join(cols)))
    if rng.random() < 0.5:
        setup.append("ANALYZE")
    gen = Gen(rng, tables, allow_cross=(scale == "small"))
    lite = sqlite3.connect(":memory:", isolation_level=None)
    lite.execute("PRAGMA case_sensitive_like = ON")
    for s in setup:
        lite.execute(s)
    items = []  # (sql, ordered, config)
    for _ in range(nq):
        q, ordered = gen.query()
        cfgs = ["default"] + rng.sample([c for c in CONFIGS if c != "default"], 3)
        items.append((q, ordered, cfgs))
    steps, meta = [], []
    for q, ordered, cfgs in items:
        for c in cfgs:
            steps += CONFIGS[c] + [q] + RESET
            meta.append((q, ordered, c, len(CONFIGS[c]) + 1 + len(RESET)))
    # data modification phase, interleaved with dumps of every table
    dml_steps = []
    for _ in range(14 if scale == "small" else 6):
        t = rng.choice(tables)
        dml_steps.append(gen.dml(t))
    dumps = ["SELECT * FROM %s ORDER BY id" % t.name for t in tables]
    post_queries = [gen.query() for _ in range(max(6, nq // 5))]

    all_steps = list(steps)
    qe_res = run_qe(qe, setup, all_steps)
    pos = 0
    for q, ordered, c, width in meta:
        r = qe_res[pos + len(CONFIGS[c])]
        pos += width
        compare(st, seed, q, ordered, c, sqlite_run(lite, q), r, setup, CONFIGS[c], outdir)

    # DML phase: run on both, then compare table dumps
    phase = []
    for s in dml_steps:
        phase.append(s)
        phase += dumps
    # transaction rollback check
    phase += ["BEGIN"] + [gen.dml(rng.choice(tables)) for _ in range(3)] + ["ROLLBACK"] + dumps
    post = []
    for q, ordered in post_queries:
        post.append(q)
    phase += post + ["PRAGMA integrity_check"]
    if persist:
        res = run_qe_persist(qe, setup, phase, random.Random(seed * 7919 + 11), gen, tables)
        # the final reopen's integrity check is appended after the phase's own results
        final_integrity = res.pop()
        if final_integrity.get("rows") != [["ok"]]:
            st.divergences.append((seed, "<final reopen integrity_check>", "integrity check failed after the last reopen: %s" % final_integrity, setup + phase))
        st.persist_runs += 1
    else:
        res = run_qe(qe, setup, phase)
    i = 0
    for s in phase:
        r = res[i]
        i += 1
        if s in ("BEGIN", "ROLLBACK"):
            lite.execute(s)
            continue
        if s == "PRAGMA integrity_check":
            if "rows" not in r or r["rows"] != [["ok"]]:
                st.divergences.append((seed, s, "integrity check failed: %s" % r, setup + phase[:i - 1]))
            continue
        is_query = s.lstrip().upper().startswith(("SELECT", "WITH"))
        if is_query:
            ordered = "ORDER BY" in s
            compare(st, seed, s, ordered, "post-dml", sqlite_run(lite, s), r, setup + phase[:i - 1], [], outdir)
        else:
            if "error" in r and r["error"].get("code") in ("UNSUPPORTED", "RESOURCE"):
                # qe declined the statement: skip it on the reference too so both states stay equal
                st.unsupported[r["error"].get("message", "")[:90]] += 1
                continue
            st.dml += 1
            try:
                lite.execute(s)
                lerr = None
            except sqlite3.Error as e:
                lerr = str(e)
            qerr = "error" in r
            if (lerr is None) != (not qerr):
                # a constraint failure must fail in both; other disagreements are divergences
                st.divergences.append((seed, s, "dml status differs: sqlite=%s qe=%s" % (lerr, r.get("error")), setup + phase[:i - 1]))
    lite.close()


def compare(st, seed, q, ordered, cfg, lres, r, setup, cfg_steps, outdir):
    st.queries += 1
    st.per_config[cfg] += 1
    qerr = r.get("error")
    if lres[0] == "err" and qerr:
        st.both_error += 1
        return
    if qerr:
        code = qerr.get("code")
        if code == "UNSUPPORTED":
            st.unsupported[qerr.get("message", "")[:90]] += 1
            return
        if code == "RESOURCE":
            st.resource += 1
            st.resource_msgs[qerr.get("message", "")[:100]] += 1
            return
        st.divergences.append((seed, q, "qe error [%s] %s; sqlite returned %d rows" % (code, qerr.get("message"), len(lres[1])), setup + cfg_steps))
        return
    if lres[0] == "err":
        st.divergences.append((seed, q, "sqlite error '%s' but qe returned %d rows" % (lres[1], len(r["rows"])), setup + cfg_steps))
        return
    st.compared += 1
    a = [tuple(norm_val(v) for v in row) for row in lres[1]]
    b = [tuple(norm_val(v) for v in row) for row in r["rows"]]
    if not rows_equal(a, b, ordered):
        sa, sb = (a, b) if ordered else (sorted(a, key=sort_key), sorted(b, key=sort_key))
        first = next((i for i in range(min(len(sa), len(sb))) if not row_eq(sa[i], sb[i])), None)
        where = "first difference at row %s: sqlite %s vs qe %s" % (first, sa[first] if first is not None else "-", sb[first] if first is not None else "-")
        st.divergences.append((seed, q, "[%s] results differ: sqlite %d rows, qe %d rows; %s" % (cfg, len(a), len(b), where), setup + cfg_steps))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--qe", default=os.path.join(ROOT, "target", "debug", "qe"))
    ap.add_argument("--seeds", default="0:20", help="start:stop (stop exclusive)")
    ap.add_argument("--queries", type=int, default=40)
    ap.add_argument("--scale", choices=["small", "large"], default="small")
    ap.add_argument("--out", default=os.path.join(HERE, "failures"))
    ap.add_argument("--max-report", type=int, default=15)
    ap.add_argument("--persist", action="store_true", help="run the data modification phase against a file that is reopened (clean exit or SIGKILL) and checkpointed between small chunks")
    a = ap.parse_args()
    lo, hi = [int(x) for x in a.seeds.split(":")]
    st = Stats()
    os.makedirs(a.out, exist_ok=True)
    for seed in range(lo, hi):
        try:
            run_seed(seed, a.qe, st, a.scale, a.queries, a.out, a.persist)
        except Exception as e:  # harness or process failure is itself a failure
            st.divergences.append((seed, "<harness>", "%s: %s" % (type(e).__name__, e), []))
    print("seeds %d..%d scale=%s: %d statements, %d compared equal-or-diverged, %d both errored, %d resource-limited, %d dml" % (lo, hi, a.scale, st.queries, st.compared, st.both_error, st.resource, st.dml))
    if a.persist:
        print("persistent runs (file database reopened, killed and checkpointed between chunks): %d" % st.persist_runs)
    print("unsupported (qe answered UNSUPPORTED to SQL that SQLite accepts): %d" % sum(st.unsupported.values()))
    for m, n in st.unsupported.most_common(10):
        print("   %4d  %s" % (n, m))
    for m, n in st.resource_msgs.most_common(6):
        print("   resource %4d  %s" % (n, m))
    print("divergences: %d" % len(st.divergences))
    seen, uniq = set(), []
    for d in st.divergences:
        if (d[0], d[1]) not in seen:
            seen.add((d[0], d[1]))
            uniq.append(d)
    print("distinct divergent statements: %d" % len(uniq))
    for seed, q, msg, setup in uniq[: a.max_report]:
        print("--- seed %d\n    %s\n    %s" % (seed, q, msg[:600]))
        fn = os.path.join(a.out, "seed%d_%d.sql" % (seed, abs(hash(q)) % 100000))
        with open(fn, "w") as f:
            for s in setup:
                f.write(s.rstrip().rstrip(";") + ";\n")
            f.write(q.rstrip().rstrip(";") + ";\n")
    return 1 if st.divergences else 0


if __name__ == "__main__":
    sys.exit(main())
