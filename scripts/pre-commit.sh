#!/usr/bin/env bash
# The checks of .github/workflows/ci.yml, with CI's commands and toolchain,
# cheapest first. Fails at the first step that fails and names it.
#
#   scripts/pre-commit.sh               the commit gate: lint, unit tests, build
#   scripts/pre-commit.sh clippy test   the named steps, in the order given
#
# Steps:
#   tests-in-own-files  scripts/check-tests-in-own-files.sh, the staged change
#            (CI checks a pull request's commits)
#   fmt      cargo fmt --all -- --check                                  (CI)
#   typos    typos, the version ci.yml pins for crate-ci/typos           (CI)
#   clippy   cargo clippy --workspace --all-targets --all-features -- -D warnings (CI)
#   no-default  scripts/check-no-default-build.sh: quorum-rs without the agent
#            runtime passes clippy and depends on none of its packages    (CI)
#   deny     cargo deny check                                            (CI)
#   dep-age  scripts/check-dep-age.py, when Cargo.lock changed            (CI)
#   unit     cargo test --workspace --all-features --lib --bins, then the
#            quorum-rs tests of the public interface that need no model
#            (`--test workers_passthrough`, `--test seat_request_prefix`,
#            `--test seat_request_cache`, `--test llms_provider_usage`)
#   build    cargo test --workspace --all-features --no-run
#   test     cargo test --workspace --all-features                       (CI)
#
# The commit gate runs tests-in-own-files to build. scripts/pre-push.sh runs them, then
# test, which is all of CI; CI runs its steps through scripts/pre-push.sh.
#
# - typos must be the version ci.yml pins; another version knows other words.
# - dep-age checks a staged Cargo.lock against HEAD, or, with
#   GATE_DEP_AGE_TARGET set (scripts/pre-push.sh sets it), a Cargo.lock that
#   differs from that commit. CI checks it against the pull request's base.
# - unit and test start a throwaway JetStream NATS (nats-server, else docker)
#   and a throwaway Postgres (docker, CI's postgres:alpine image), each on a
#   free port, and remove both on exit. With CI set they use the NATS_URL and
#   QUORUM_TEST_DATABASE_URL the job provides. REQUIRE_NATS=1 and
#   REQUIRE_POSTGRES=1 as in CI, so no test skips for want of either.
# - REQUIRE_FFMPEG=1, as in CI, only when ffmpeg is installed: without it the
#   HLS transcode tests skip, and the step says so.
# - Validate PR Title (commit-lint.yml) is not run: it checks a pull request's
#   title, which a commit does not have.
#
# CARGO_TARGET_DIR is used when set. The checks write nothing to the tree.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"

# Read the index before git's hook variables are dropped below.
lock_staged=0
if git diff --cached --name-only | grep -qE '(^|/)Cargo\.lock$'; then
  lock_staged=1
fi

# A hook runs with git's variables pointing at this repository. cargo-deny's
# advisory fetch and the tests that make their own git repositories would act
# on this one instead.
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_PREFIX

need() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "pre-commit: $1 is not installed. Install it with: $2" >&2
    return 1
  }
}

free_port() {
  python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

# Waits up to 30s for a TCP listener on 127.0.0.1:$1.
wait_port() {
  for _ in $(seq 1 30); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 1
  done
  echo "pre-commit: nothing answered on port $1 within 30s" >&2
  return 1
}

nats_pid=""
nats_dir=""
containers=()
cleanup() {
  if [ -n "$nats_pid" ]; then
    kill "$nats_pid" 2>/dev/null || true
    wait "$nats_pid" 2>/dev/null || true
  fi
  [ -n "$nats_dir" ] && rm -rf "$nats_dir"
  for c in ${containers[@]+"${containers[@]}"}; do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
  return 0
}
trap cleanup EXIT

start_nats() {
  local port
  port=$(free_port) || return 1
  if command -v nats-server >/dev/null 2>&1; then
    nats_dir=$(mktemp -d) || return 1
    nats-server -a 127.0.0.1 -p "$port" -js -sd "$nats_dir" >"$nats_dir/log" 2>&1 &
    nats_pid=$!
  else
    need docker "Docker Desktop, or install nats-server" || return 1
    containers+=("quorum-gate-nats-$$")
    docker run -d --name "quorum-gate-nats-$$" -p "127.0.0.1:$port:4222" nats:alpine -js >/dev/null || return 1
  fi
  wait_port "$port" || return 1
  export NATS_URL="nats://127.0.0.1:$port"
  echo "NATS for the tests: $NATS_URL"
}

start_postgres() {
  local port name="quorum-gate-postgres-$$"
  need docker "Docker Desktop" || return 1
  port=$(free_port) || return 1
  containers+=("$name")
  docker run -d --name "$name" -p "127.0.0.1:$port:5432" \
    -e POSTGRES_USER=postgres -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_DB=postgres \
    postgres:alpine >/dev/null || return 1
  for _ in $(seq 1 30); do
    if docker exec "$name" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1; then
      export QUORUM_TEST_DATABASE_URL="postgres://postgres@127.0.0.1:$port/postgres"
      echo "Postgres for the tests: $QUORUM_TEST_DATABASE_URL"
      return 0
    fi
    sleep 1
  done
  echo "pre-commit: Postgres did not become ready within 30s" >&2
  return 1
}

# NATS, Postgres and the variables CI's test job sets.
test_env_ready=0
test_env() {
  [ "$test_env_ready" = 1 ] && return 0
  if [ -z "${CI:-}" ]; then
    start_nats || return 1
    start_postgres || return 1
  fi
  test_env_ready=1
  export REQUIRE_NATS=1 REQUIRE_POSTGRES=1 RUST_LOG="${RUST_LOG:-info}"
  if command -v ffmpeg >/dev/null 2>&1; then
    export REQUIRE_FFMPEG=1
  elif [ -z "${REQUIRE_FFMPEG:-}" ]; then
    echo "ffmpeg is not installed: the HLS transcode tests skip (CI runs them)"
  fi
}

step_tests_in_own_files() { scripts/check-tests-in-own-files.sh; }

step_fmt() { cargo fmt --all -- --check; }

step_typos() {
  local want have
  want=$(sed -n 's/.*crate-ci\/typos@v\([0-9.]*\).*/\1/p' .github/workflows/ci.yml)
  need typos "cargo install typos-cli --version $want --locked" || return 1
  have=$(typos --version | awk '{print $2}')
  if [ "$have" != "$want" ]; then
    echo "pre-commit: typos $have is installed, CI runs $want. Install it with: cargo install typos-cli --version $want --locked" >&2
    return 1
  fi
  typos
}

step_clippy() { cargo clippy --workspace --all-targets --all-features -- -D warnings; }

step_no_default() { scripts/check-no-default-build.sh; }

step_deny() {
  need cargo-deny "cargo install cargo-deny" || return 1
  cargo deny check
}

step_dep_age() {
  local target=HEAD changed=$lock_staged
  if [ -n "${GATE_DEP_AGE_TARGET:-}" ]; then
    target=$GATE_DEP_AGE_TARGET
    changed=0
    git diff --quiet "$target" -- Cargo.lock || changed=1
  fi
  if [ "$changed" = 1 ]; then
    python3 scripts/check-dep-age.py --min-age-days 7 --target "$target" --allow-missing-metadata
  else
    echo "Cargo.lock unchanged against $target: nothing to check"
  fi
}

step_unit() {
  test_env || return 1
  cargo test --workspace --all-features --lib --bins &&
    cargo test -p quorum-rs --all-features --test workers_passthrough --test seat_request_prefix --test seat_request_cache --test llms_provider_usage
}

step_build() { cargo test --workspace --all-features --no-run; }

step_test() {
  test_env || return 1
  cargo test --workspace --all-features
}

if [ $# -eq 0 ]; then
  set -- tests-in-own-files fmt typos clippy no-default deny dep-age unit build
fi

total_start=$(date +%s)
for step in "$@"; do
  case $step in
  tests-in-own-files | fmt | typos | clippy | no-default | deny | dep-age | unit | build | test) ;;
  *)
    echo "pre-commit: unknown step '$step' (steps: tests-in-own-files fmt typos clippy no-default deny dep-age unit build test)" >&2
    exit 2
    ;;
  esac
  echo "── $step"
  start=$(date +%s)
  if ! "step_${step//-/_}"; then
    echo "pre-commit: FAILED at $step after $(($(date +%s) - start))s" >&2
    exit 1
  fi
  echo "── $step passed in $(($(date +%s) - start))s"
done
echo "pre-commit: all steps passed in $(($(date +%s) - total_start))s"
