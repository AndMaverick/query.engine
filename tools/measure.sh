#!/usr/bin/env bash
# Reproducible measurement of query.engine: records the environment, counts source lines, runs
# the test suite and the benchmark, and writes everything to bench/results/.
#
# Usage: tools/measure.sh [--quick] [--no-tests] [--no-bench]
#   --quick     50,000 row benchmark smoke run instead of 500,000 rows
#   --no-tests  skip `cargo test`
#   --no-bench  skip the benchmark
# Environment:
#   QE_BENCH_ROWS, QE_BENCH_DIR   see bench/qe_bench.rs
#   QE_MEASURE_OUT_DIR            where records go (default bench/results)
#   QE_MEASURE_TEST_CMD           command run instead of `cargo test -j1` (used by the script's own test)
#   QE_MEASURE_BENCH_CMD          command run instead of `cargo bench -j1 --bench qe_bench`
# Exit status: 0 only if every requested step succeeded. A failing test run or benchmark makes
# the script exit 1 after the record is written; usage errors exit 2. Output is passed through
# `tee`, so each step's own status is taken from PIPESTATUS, not from the pipeline.
#
# Run on an otherwise idle machine; the load average is recorded before and after so a noisy
# run is visible in its own record.
set -u
set -o pipefail
cd "$(dirname "$0")/.." || exit 2
quick=0; tests=1; bench=1
for a in "$@"; do
  case "$a" in
    --quick) quick=1 ;;
    --no-tests) tests=0 ;;
    --no-bench) bench=0 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done
res="${QE_MEASURE_OUT_DIR:-bench/results}"
mkdir -p "$res" || exit 2
res=$(cd "$res" && pwd) || exit 2   # absolute, so QE_MEASURE_OUT_DIR may be relative or absolute
stamp=$(date -u +%Y%m%dT%H%M%SZ)
out="$res/measurement-$stamp.txt"
: > "$out"
failed=0

say() { printf '%s\n' "$*" | tee -a "$out"; }

# step NAME CMD...: run CMD, append its output to the record, remember a failure.
step() {
  local name=$1; shift
  say "== $name"
  "$@" 2>&1 | tee -a "$out"
  local st=${PIPESTATUS[0]}
  if [ "$st" -ne 0 ]; then
    say "!! step '$name' FAILED with exit status $st"
    failed=1
  fi
  return 0
}

say "== query.engine measurement $stamp"
say "commit:   $(git rev-parse --short HEAD 2>/dev/null || echo unknown)$(git diff --quiet 2>/dev/null || echo ' (uncommitted changes present)')"
say "rustc:    $(rustc --version 2>&1)"
say "cargo:    $(cargo --version 2>&1)"
say "kernel:   $(uname -srm)"
say "cpu:      $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
say "cpus:     $(nproc)"
say "memory:   $(grep MemTotal /proc/meminfo | awk '{printf "%.1f GiB", $2/1048576}')"
say "bench fs: $(df -T "${QE_BENCH_DIR:-${TMPDIR:-/tmp}}" | tail -1 | awk '{print $2, $1}')"
say "load average at start (1, 5, 15 min): $(cut -d' ' -f1-3 /proc/loadavg)"
say ""
step "source measurement (tools/loc.py)" python3 tools/loc.py

if [ "$tests" = 1 ]; then
  if [ -n "${QE_MEASURE_TEST_CMD:-}" ]; then
    step "tests" bash -c "$QE_MEASURE_TEST_CMD"
  else
    step "tests: cargo test -j1" cargo test -j1
  fi
fi

if [ "$bench" = 1 ]; then
  if [ "$quick" = 1 ]; then export QE_BENCH_QUICK=1; fi
  export QE_BENCH_OUT="$res/bench-$stamp.json"
  if [ -n "${QE_MEASURE_BENCH_CMD:-}" ]; then
    step "benchmark" bash -c "$QE_MEASURE_BENCH_CMD"
  else
    step "benchmark: cargo bench" cargo bench -j1 --bench qe_bench
  fi
  # latest.json is the record of the full size run; a --quick smoke run must not replace it.
  if [ -f "$QE_BENCH_OUT" ] && [ "$failed" = 0 ] && [ "$quick" = 0 ]; then
    cp "$QE_BENCH_OUT" "$res/latest.json" || failed=1
  fi
fi

say ""
say "load average at end: $(cut -d' ' -f1-3 /proc/loadavg)"
if [ "$failed" -ne 0 ]; then
  say "RESULT: FAILED (see the lines marked !! above)"
  echo "record written to $out"
  exit 1
fi
say "RESULT: ok"
echo "record written to $out"
