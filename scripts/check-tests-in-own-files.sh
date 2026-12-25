#!/usr/bin/env sh
# A new Rust test lives in a file of its own: under a tests/ or test/
# directory, or in a file named tests.rs or *_test(s).rs that its module
# declares in one line. tests-in-own-files.awk, next to this script, names
# what it refuses.
#
#   scripts/check-tests-in-own-files.sh           the staged change
#   scripts/check-tests-in-own-files.sh <range>   the commits of a range, e.g. origin/dev...HEAD
#
# Prints each refusal and exits 1 on any. A release/* branch replays commits
# that exist and is not judged.
set -eu
here=$(cd "$(dirname "$0")" && pwd)

head=${GITHUB_HEAD_REF:-$(git symbolic-ref --quiet --short HEAD 2>/dev/null || true)}
case $head in
release/*)
	echo "tests-in-own-files: $head replays commits that exist; not judged"
	exit 0
	;;
esac

if [ $# -eq 0 ]; then
	set -- --cached
fi
diff=$(git -c core.quotePath=false diff --no-color --no-ext-diff --no-textconv -U3 \
	--src-prefix=a/ --dst-prefix=b/ --diff-filter=ACMR "$@" -- ':(top)*.rs')
printf '%s\n' "$diff" | LC_ALL=C awk -v hook=tests-in-own-files -f "$here/tests-in-own-files.awk" >&2
