#!/usr/bin/env python3
"""Check the repository's documentation for broken references. Exit status 1 when any is found.

Checked in every tracked-style Markdown file (root, docs/, docs/adr/, clients/):
  1. Markdown links [text](target): relative file targets must exist; `#anchor` parts must match a
     heading of the target file (GitHub style slugs). http(s) and mailto links are not fetched.
  2. Bare or backticked mentions of Markdown documents (README.md, docs/TESTING.md, TESTING.md ...):
     must resolve relative to the mentioning file, the repository root, or docs/ or docs/adr/.
  3. Backticked repository paths that start with src/, tests/, tools/, bench/, docs/, clients/
     (wildcards, placeholders and generated outputs under bench/results/ are skipped): must exist.
Usage: tools/check_links.py [repository root]
"""
import os
import re
import sys

ROOT = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SKIP_DIRS = {"target", ".git", "node_modules", "__pycache__", "failures"}

def md_files():
    for base, dirs, files in os.walk(ROOT):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
        for f in files:
            if f.endswith(".md"):
                yield os.path.join(base, f)

def slug(h):
    h = re.sub(r"[`*_]", "", h.strip().lower())
    h = re.sub(r"[^\w\- ]", "", h)
    return h.replace(" ", "-")

def anchors(path):
    out = set()
    try:
        for line in open(path, encoding="utf-8"):
            m = re.match(r"^#{1,6}\s+(.*?)\s*#*\s*$", line)
            if m:
                out.add(slug(m.group(1)))
    except OSError:
        pass
    return out

def strip_fences(text):
    return re.sub(r"```.*?```", lambda m: "\n" * m.group(0).count("\n"), text, flags=re.S)

errors = []
LINK = re.compile(r"(?<!\!)\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
DOCREF = re.compile(r"(?<![\w/.\-])((?:[\w\-]+/)*[A-Z][A-Z0-9_\-]*\.md)\b")
PATHREF = re.compile(r"`((?:src|tests|tools|bench|docs|clients)/[^`\s]*)`")

def exists_doc(name, here):
    cands = [os.path.join(os.path.dirname(here), name), os.path.join(ROOT, name), os.path.join(ROOT, "docs", name), os.path.join(ROOT, "docs", "adr", name)]
    return any(os.path.isfile(c) for c in cands)

for f in sorted(md_files()):
    rel = os.path.relpath(f, ROOT)
    raw = open(f, encoding="utf-8").read()
    text = strip_fences(raw)
    for m in LINK.finditer(text):
        t = m.group(1)
        if re.match(r"^(https?:|mailto:)", t):
            continue
        path, _, frag = t.partition("#")
        target = f if path == "" else os.path.normpath(os.path.join(os.path.dirname(f), path))
        if not os.path.exists(target):
            errors.append("%s: link target does not exist: %s" % (rel, t))
        elif frag and target.endswith(".md") and slug(frag) not in anchors(target):
            errors.append("%s: no heading for anchor #%s in %s" % (rel, frag, os.path.relpath(target, ROOT)))
    for m in DOCREF.finditer(text):
        name = m.group(1)
        if not exists_doc(name, f):
            errors.append("%s: mentions document that does not exist: %s" % (rel, name))
    for m in PATHREF.finditer(text):
        p = m.group(1).rstrip(".,;:")
        if any(c in p for c in "*<>{}") or p.startswith("bench/results/") or p.startswith("tests/diff/failures"):
            continue
        if not os.path.exists(os.path.join(ROOT, p)):
            errors.append("%s: mentions path that does not exist: %s" % (rel, p))

if errors:
    for e in sorted(set(errors)):
        print(e)
    print("%d broken reference(s)" % len(set(errors)))
    sys.exit(1)
print("documentation links ok (%d Markdown files)" % len(list(md_files())))
