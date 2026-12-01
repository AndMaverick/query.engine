#!/usr/bin/env python3
"""Source line, module and function counts, application and test code measured separately.

Inline unit tests (the `#[cfg(test)] mod tests { ... }` block that ends a src file) are counted
as test lines, not application lines. Counts are textual (no parser): `fn` items are lines that
declare a function, including methods and nested functions; types are `struct`, `enum` and
`trait` declarations. Lines are reported as total and as non-blank.
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

def read(p):
    with open(os.path.join(ROOT, p), encoding="utf-8") as f:
        return f.read().split("\n")[:-1] if True else []

def walk(d, ext):
    out = []
    for base, _, files in os.walk(os.path.join(ROOT, d)):
        if "__pycache__" in base or os.sep + "failures" in base or os.sep + "results" in base:
            continue
        for f in files:
            if f.endswith(ext):
                out.append(os.path.relpath(os.path.join(base, f), ROOT))
    return sorted(out)

def blank(l):
    return not l.strip()

FN = re.compile(r"^\s*(pub(\([a-z]+\))?\s+)?(const\s+)?(async\s+)?(unsafe\s+)?fn\s+\w+")
FNPY = re.compile(r"^\s*def\s+\w+")
TY = re.compile(r"^\s*(pub(\([a-z]+\))?\s+)?(struct|enum|trait)\s+\w+")
CLS = re.compile(r"^\s*class\s+\w+")

class C:
    def __init__(self):
        self.total = self.nonblank = self.fns = self.types = self.files = 0
    def add(self, lines, fn_re, ty_re=None):
        self.total += len(lines)
        self.nonblank += sum(1 for l in lines if not blank(l))
        self.fns += sum(1 for l in lines if fn_re.match(l))
        if ty_re:
            self.types += sum(1 for l in lines if ty_re.match(l))
    def row(self, name):
        return "%-48s %7d total %7d non-blank %5d files %5d fn %4d types" % (name, self.total, self.nonblank, self.files, self.fns, self.types)

app_rs, unit_rs, app_py, tests_rs, tests_py, bench_rs = C(), C(), C(), C(), C(), C()
for p in walk("src", ".rs"):
    lines = read(p)
    cut = next((i for i, l in enumerate(lines) if l.strip() == "#[cfg(test)]"), None)
    app = lines if cut is None else lines[:cut]
    app_rs.files += 1
    app_rs.add(app, FN, TY)
    if cut is not None:
        unit_rs.files += 1
        unit_rs.add(lines[cut:], FN, TY)
for p in walk("clients/python", ".py"):
    lines = read(p)
    (tests_py if os.path.basename(p).startswith("test_") else app_py).files += 1
    (tests_py if os.path.basename(p).startswith("test_") else app_py).add(lines, FNPY, CLS)
for p in walk("tests", ".rs"):
    tests_rs.files += 1
    tests_rs.add(read(p), FN, TY)
for p in walk("tests", ".py"):
    tests_py.files += 1
    tests_py.add(read(p), FNPY, CLS)
for p in walk("bench", ".rs"):
    bench_rs.files += 1
    bench_rs.add(read(p), FN, TY)

print(app_rs.row("application, Rust (src/, excluding unit tests)"))
print(app_py.row("application, Python client"))
print(unit_rs.row("tests, Rust unit tests inside src/"))
print(tests_rs.row("tests, Rust integration tests (tests/)"))
print(tests_py.row("tests, Python (differential harness, client tests)"))
print(bench_rs.row("benchmark program (bench/)"))
mods = sum(1 for p in walk("src", ".rs"))
print("Rust modules (source files under src/): %d" % mods)
n_unit = sum(1 for p in walk("src", ".rs") for l in read(p) if l.strip() == "#[test]")
n_int = sum(1 for p in walk("tests", ".rs") for l in read(p) if l.strip() == "#[test]")
n_py = sum(1 for p in walk("clients/python", ".py") for l in read(p) if re.match(r"\s+def test_", l))
print("test functions: %d unit, %d integration, %d Python client tests" % (n_unit, n_int, n_py))
