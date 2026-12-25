#!/usr/bin/env bash
# Everything CI runs: the commit gate (scripts/pre-commit.sh), then the whole
# test suite as CI runs it. With arguments, runs only the named steps of
# scripts/pre-commit.sh; CI calls it that way, one step per job step.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

if [ $# -gt 0 ]; then
  exec scripts/pre-commit.sh "$@"
fi

# A push checks a Cargo.lock that changed since the branch left dev, as CI
# checks it against the pull request's base.
if base=$(git merge-base HEAD origin/dev 2>/dev/null); then
  export GATE_DEP_AGE_TARGET=$base
elif git rev-parse --verify -q HEAD~1 >/dev/null; then
  export GATE_DEP_AGE_TARGET=HEAD~1
fi

start=$(date +%s)
# The commits being pushed: a new Rust test lives in a file of its own.
scripts/check-tests-in-own-files.sh origin/dev...HEAD
scripts/pre-commit.sh
scripts/pre-commit.sh test
echo "pre-push: everything CI runs passed in $(($(date +%s) - start))s"
