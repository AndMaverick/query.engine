#!/usr/bin/env bash
# Reproducible measurement of query.engine: records the environment, counts source lines, runs
# the test suite and the benchmark, and writes everything to bench/results/.
#
# Usage: tools/measure.sh [--quick] [--no-tests] [--no-bench]
#   --quick     50,000 row benchmark smoke run instead of 500,000 rows
#   --no-tests  skip `cargo test`
#   --no-bench  skip the benchmark
# Environment: QE_BENCH_ROWS, QE_BENCH_DIR (see bench/qe_bench.rs).
# Run on an otherwise idle machine; the load average is recorded before and after so a noisy
# run is visible in its own record.
set -u
cd "$(dirname "$0")/.."
quick=0; tests=1; bench=1
for a in "$@"; do
  case "$a" in
    --quick) quick=1 ;;
    --no-tests) tests=0 ;;
    --no-bench) bench=0 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done
mkdir -p bench/results
stamp=$(date -u +%Y%m%dT%H%M%SZ)
out="bench/results/measurement-$stamp.txt"
{
  echo "== query.engine measurement $stamp"
  echo "commit:   $(git rev-parse --short HEAD 2>/dev/null || echo unknown)$(git diff --quiet 2>/dev/null || echo ' (uncommitted changes present)')"
  echo "rustc:    $(rustc --version)"
  echo "cargo:    $(cargo --version)"
  echo "kernel:   $(uname -srm)"
  echo "cpu:      $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cpus:     $(nproc)"
  echo "memory:   $(grep MemTotal /proc/meminfo | awk '{printf "%.1f GiB", $2/1048576}')"
  echo "bench fs: $(df -T "${QE_BENCH_DIR:-${TMPDIR:-/tmp}}" | tail -1 | awk '{print $2, $1}')"
  echo "load average at start (1, 5, 15 min): $(cut -d' ' -f1-3 /proc/loadavg)"
  echo
  echo "== source measurement (tools/loc.py)"
  python3 tools/loc.py
  echo
  if [ "$tests" = 1 ]; then
    echo "== cargo test -j1"
    cargo test -j1 2>&1 | grep -E '^(test result|     Running|failures:)' 
    echo
  fi
  if [ "$bench" = 1 ]; then
    echo "== benchmark"
    if [ "$quick" = 1 ]; then export QE_BENCH_QUICK=1; fi
    export QE_BENCH_OUT="$PWD/bench/results/bench-$stamp.json"
    cargo bench -j1 --bench qe_bench 2>&1 | grep -v '^ *Compiling' 
    cp "$QE_BENCH_OUT" bench/results/latest.json
  fi
  echo
  echo "load average at end: $(cut -d' ' -f1-3 /proc/loadavg)"
} 2>&1 | tee "$out"
echo "record written to $out"
