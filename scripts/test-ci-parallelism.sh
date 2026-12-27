#!/usr/bin/env bash
# Tests of scripts/ci-parallelism.sh against a stand-in /proc, /sys and nproc.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci-parallelism.sh"
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
failures=0

# A machine of $1 cores and $2 kB available; $3, when given, the container's
# memory limit and $4 what it uses, in bytes.
machine() {
  rm -r "${work:?}/root" "${work:?}/bin" 2>/dev/null || true
  mkdir -p "$work/root/proc" "$work/root/sys/fs/cgroup" "$work/bin"
  printf 'MemTotal: 99999999 kB\nMemAvailable: %s kB\n' "$2" >"$work/root/proc/meminfo"
  printf '#!/bin/sh\necho %s\n' "$1" >"$work/bin/nproc"
  chmod +x "$work/bin/nproc"
  if [ -n "${3:-}" ]; then
    echo "$3" >"$work/root/sys/fs/cgroup/memory.max"
    echo "$4" >"$work/root/sys/fs/cgroup/memory.current"
  fi
}

run() {
  env GITHUB_ENV="$work/env" CI_PARALLELISM_ROOT="$work/root" PATH="$work/bin:$PATH" bash "$script" "$@"
}

expect() {
  local name=$1 want=$2 got=$3
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: want '$want', got '$got'"
    failures=$((failures + 1))
  fi
}

jobs_for() {
  : >"$work/env"
  run >/dev/null
  sed -n 's/^CARGO_BUILD_JOBS=//p' "$work/env"
}

machine 16 $((31 * 1024 * 1024))
expect "16 cores, 31 GB: memory bounds the jobs" 15 "$(jobs_for)"
expect "the log line names cores, memory and jobs" \
  "ci-parallelism: 16 cores, 31 GB available → 15 build jobs" "$(run)"

machine 4 $((31 * 1024 * 1024))
expect "4 cores, 31 GB: cores bound the jobs" 4 "$(jobs_for)"

machine 16 $((1024 * 1024))
expect "1 GB: never fewer than one job" 1 "$(jobs_for)"

machine 16 $((31 * 1024 * 1024)) $((8 * 1024 * 1024 * 1024)) $((2 * 1024 * 1024 * 1024))
expect "a container limit of 8 GB with 2 used: 3 jobs" 3 "$(jobs_for)"

machine 16 $((31 * 1024 * 1024))
status=0
out=$(run run sh -c 'kill -9 $$' 2>&1) || status=$?
expect "a killed step keeps its exit status" 137 "$status"
expect "a killed step says memory ran out" 1 "$(grep -c 'memory ran out' <<<"$out")"

status=0
out=$(run run sh -c 'echo "process didn'\''t exit successfully: rustc (signal: 9, SIGKILL: kill)"; exit 101' 2>&1) || status=$?
expect "cargo's SIGKILL line keeps cargo's status" 101 "$status"
expect "cargo's SIGKILL line says memory ran out" 1 "$(grep -c 'memory ran out' <<<"$out")"

status=0
out=$(run run sh -c 'echo failed; exit 1' 2>&1) || status=$?
expect "another failure keeps its status" 1 "$status"
expect "another failure says nothing of memory" 0 "$(grep -c 'memory ran out' <<<"$out" || true)"

expect "a passing step passes its output" hello "$(run run echo hello)"

[ "$failures" -eq 0 ] || exit 1
