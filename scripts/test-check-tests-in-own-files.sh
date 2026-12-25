#!/usr/bin/env sh
# Runs scripts/check-tests-in-own-files.sh in throwaway repositories: the cases
# of the machine-wide hook's test of the same check, a range of commits, and a
# pull request's branches.
set -eu
check=$(cd "$(dirname "$0")" && pwd)/check-tests-in-own-files.sh
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
# A commit hook sets these for the repository that is being committed to; CI
# sets the pull request's branches.
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_PREFIX GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GITHUB_BASE_REF GITHUB_HEAD_REF
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@localhost GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@localhost

repos=0
cases=0
repo() { repos=$((repos + 1)); r=$dir/$repos; git init -q --template= "$r"; git -C "$r" symbolic-ref HEAD "refs/heads/${1:-feat/case}"; }
stage() { mkdir -p "$(dirname "$r/$1")"; printf '%s\n' "$2" >"$r/$1"; git -C "$r" add -f "$1"; }
commit() { git -C "$r" commit -q --allow-empty -m "$1"; }
fail() { printf 'test-check-tests-in-own-files: %s\n%s\n' "$1" "$2" >&2; exit 1; }
# run [VAR=value ...] [check arguments]: the check in the current repository.
run() {
	out=$(
		cd "$r" || exit 2
		while [ $# -gt 0 ]; do case $1 in (*=*) export "${1?}" && shift ;; (*) break ;; esac; done
		sh "$check" "$@" 2>&1
	)
}
# refused <case> <expected refusal> [VAR=value ...] [check arguments]
refused() {
	name=$1 want=$2
	shift 2
	cases=$((cases + 1))
	if run "$@"; then fail "$name: not refused" "$out"; fi
	said "$name" "$want"
}
# said <case> <expected refusal>: the last run's output names it.
said() { case $out in *"$2"*) ;; *) fail "$1: expected '$2'" "$out" ;; esac; }
# passes <case> [VAR=value ...] [check arguments]
passes() {
	name=$1
	shift
	cases=$((cases + 1))
	run "$@" || fail "$name: refused" "$out"
}

# The refusals, each in a crate of its own, from one run.
repo
stage crates/one/src/lib.rs "fn two() -> u8 { 2 }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn it_is_two() { assert_eq!(two(), 2); }
}"
stage crates/two/src/work.rs "    #[tokio::test]
    async fn it_waits() {}"
stage crates/three/src/work.rs "fn two() -> u8 { 2 }
#[cfg(test)]
fn only_for_tests() -> u8 { two() }"
stage crates/four/src/work.rs "fn two() -> u8 { 2 }
#[cfg(all(test, unix))]
mod tests {
}"
refused "inline test module in a source file" "crates/one/src/lib.rs:2 adds #[cfg(test)] to a source file"
cases=$((cases + 3))
said "a test added inside a source file" "crates/two/src/work.rs:1 adds a test to a source file"
said "a test-only item in a source file" "crates/three/src/work.rs:2 adds #[cfg(test)] to a source file"
said "#[cfg(all(test, …))] in a source file" "crates/four/src/work.rs:2 adds #[cfg(test)] to a source file"

# What passes, from one run: a test under tests/, a module that declares its
# test file, a file named tests.rs, and #[cfg(not(test))] beside a string
# naming a test.
repo
stage crates/one/tests/two.rs "#[cfg(test)]
mod helpers {}
#[test]
fn it_is_two() {}"
stage crates/two/src/lib.rs "fn two() -> u8 { 2 }
#[cfg(test)]
#[path = \"../tests/unit/lib.rs\"]
mod tests;"
stage crates/two/tests/unit/lib.rs "use super::*;
#[test]
fn it_is_two() { assert_eq!(two(), 2); }"
stage crates/three/src/work/tests.rs "use super::*;
#[test]
fn it_is_two() {}"
stage crates/four/src/lib.rs "#[cfg(not(test))]
fn attest() -> &'static str {
    \"#[test] and #[cfg(test)] inside a string\"
}"
passes "tests in files of their own"
cases=$((cases + 3))

repo release/2026-12
stage crates/a/src/lib.rs "#[cfg(test)]
mod tests {
    #[test]
    fn replayed() {}
}"
passes "a replay on a release branch"

repo
stage crates/a/src/lib.rs "fn two() -> u8 { 2 }"
commit "feat: two"
git -C "$r" branch base
stage crates/a/src/lib.rs "fn two() -> u8 { 2 }
#[test]
fn it_is_two() {}"
commit "test: two"
passes "nothing staged"
refused "a test committed in a range" "crates/a/src/lib.rs:2 adds a test to a source file" base...HEAD

repo
stage crates/a/src/lib.rs "fn two() -> u8 { 2 }
#[cfg(test)]
mod tests {
}"
commit "feat: two, tested inline"
stage crates/a/src/lib.rs "fn two() -> u8 { 2 }
fn three() -> u8 { 3 }
#[cfg(test)]
mod tests {
}"
passes "an inline test module that exists"

repo
stage crates/a/src/lib.rs "#[test]
fn it_is_two() {}"
refused "a pull request into main" "crates/a/src/lib.rs:1 adds a test" GITHUB_BASE_REF=main GITHUB_HEAD_REF=dev
passes "a pull request from release/*" GITHUB_BASE_REF=dev GITHUB_HEAD_REF=release/2026-12
refused "a pull request into dev" "crates/a/src/lib.rs:1 adds a test" GITHUB_BASE_REF=dev GITHUB_HEAD_REF=feat/two

echo "tests-in-own-files: $cases cases passed"
