#!/usr/bin/env bash
# The parallelism a CI job takes on the machine it runs on, read when the job
# starts. Build jobs: one per core the job sees (nproc follows a container's
# cpu limit), at most one per GB_PER_BUILD_JOB of the memory it can use, never
# fewer than one. A rustc of a large crate or the linker of a test binary
# peaks near 2 GB. Jobs running at once each take what they see and the OS
# shares the cores; memory is read as available, so what jobs already running
# hold counts against it.
#
#   scripts/ci-parallelism.sh            logs the choice, exports it to $GITHUB_ENV
#   scripts/ci-parallelism.sh run CMD... runs CMD; when the kernel killed a
#                                        process of it, says memory ran out
#
# CI_PARALLELISM_ROOT is put before /proc and /sys (scripts/test-ci-parallelism.sh).
set -euo pipefail

GB_PER_BUILD_JOB=2
root=${CI_PARALLELISM_ROOT:-}

# Memory the job can use, in GB: the machine's available memory, or the room
# left under the container's memory limit when that is smaller.
available_gb() {
  local kb limit current room
  kb=$(awk '/^MemAvailable:/ { print $2 }' "$root/proc/meminfo")
  limit=$(cat "$root/sys/fs/cgroup/memory.max" 2>/dev/null || echo max)
  if [ "$limit" != max ]; then
    current=$(cat "$root/sys/fs/cgroup/memory.current")
    room=$(((limit - current) / 1024))
    if [ "$room" -lt "$kb" ]; then kb=$room; fi
  fi
  echo $((kb / 1024 / 1024))
}

oom_kills() {
  local n
  n=$(awk '/^oom_kill / { print $2 }' "$root/sys/fs/cgroup/memory.events" 2>/dev/null || true)
  echo "${n:-0}"
}

if [ "${1:-}" = run ]; then
  shift
  log=$(mktemp)
  before=$(oom_kills)
  set +e
  "$@" 2>&1 | tee "$log"
  status=${PIPESTATUS[0]}
  set -e
  if [ "$status" -ne 0 ] &&
    { [ "$status" -eq 137 ] || [ "$(oom_kills)" -gt "$before" ] || grep -q 'signal: 9, SIGKILL' "$log"; }; then
    echo "ci-parallelism: memory ran out: the kernel killed a process of this step. It ran with CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-unset}; the machine has $(nproc) cores and $(available_gb) GB available now, shared with the other jobs on it." >&2
  fi
  rm -f "$log"
  exit "$status"
fi

cores=$(nproc)
mem_gb=$(available_gb)
jobs=$((mem_gb / GB_PER_BUILD_JOB))
if [ "$jobs" -gt "$cores" ]; then jobs=$cores; fi
if [ "$jobs" -lt 1 ]; then jobs=1; fi
echo "ci-parallelism: $cores cores, $mem_gb GB available → $jobs build jobs"
if [ -n "${GITHUB_ENV:-}" ]; then
  echo "CARGO_BUILD_JOBS=$jobs" >>"$GITHUB_ENV"
fi
