#!/bin/sh
# Warns when a pull request changes more lines than .pr-size.toml allows, as
# the Rust project's bot does with its [large-pull-requests] settings. It
# counts additions plus deletions between the merge base of <base-ref> and
# HEAD, leaves out the files exclude-files names, and skips a pull request
# whose title holds one of exclude-titles (case ignored). Binary files count
# 0; a renamed file counts its changed lines only.
#
# Usage: scripts/pr-size.sh <base-ref> [title]
#   scripts/pr-size.sh origin/dev
# Prints the total and the largest files; over the threshold, one line that
# starts with "warning: ", which CI turns into a warning annotation. It warns
# and never refuses: the exit status is always 0.
set -u

base=${1:?usage: scripts/pr-size.sh <base-ref> [title]}
title=${2:-}
cd "$(dirname "$0")/.." || exit 0
config=.pr-size.toml

# The values of one key of [large-pull-requests], one per line: a number as
# written, an array (on one line) as its quoted strings.
setting() {
	awk -v key="$1" '
		/^[[:space:]]*\[/ { in_section = ($0 ~ /^[[:space:]]*\[large-pull-requests\]/); next }
		!in_section { next }
		{ sub(/^[[:space:]]+/, "") }
		index($0, key) != 1 { next }
		{
			rest = substr($0, length(key) + 1)
			if (rest !~ /^[[:space:]]*=/) next
			sub(/^[[:space:]]*=[[:space:]]*/, "", rest)
			if (rest ~ /^\[/) {
				while (match(rest, /"[^"]*"/)) {
					print substr(rest, RSTART + 1, RLENGTH - 2)
					rest = substr(rest, RSTART + RLENGTH)
				}
			} else {
				sub(/[[:space:]]*(#.*)?$/, "", rest)
				print rest
			}
		}' "$config"
}

lower() { printf '%s' "$1" | tr '[:upper:]' '[:lower:]'; }

threshold=$(setting threshold)
case $threshold in
'' | *[!0-9]*)
	echo "warning: pull-request size not counted: $config has no numeric threshold"
	exit 0
	;;
esac

if [ -n "$title" ]; then
	while IFS= read -r excluded; do
		[ -n "$excluded" ] || continue
		case $(lower "$title") in
		*"$(lower "$excluded")"*)
			echo "Pull-request size not counted: the title holds \"$excluded\"."
			exit 0
			;;
		esac
	done <<EOF
$(setting exclude-titles)
EOF
fi

# An entry that ends in "/*" names a directory, left out wherever it sits
# (tests/*: tests/, crates/x/tests/, bridge/tests/); any other entry is a
# glob, matched at any depth.
set -- .
while IFS= read -r pattern; do
	case $pattern in
	'') ;;
	*/\*)
		dir=${pattern%\*}
		set -- "$@" ":(exclude,glob)$dir**" ":(exclude,glob)**/$dir**"
		;;
	*) set -- "$@" ":(exclude,glob)$pattern" ":(exclude,glob)**/$pattern" ;;
	esac
done <<EOF
$(setting exclude-files)
EOF

if ! numstat=$(git diff --numstat -M "$base...HEAD" -- "$@"); then
	echo "warning: pull-request size not counted: cannot diff HEAD against $base"
	exit 0
fi

sizes=$(printf '%s\n' "$numstat" | awk -F '\t' '
	NF >= 3 {
		lines = ($1 == "-" ? 0 : $1) + ($2 == "-" ? 0 : $2)
		if (lines > 0) print lines "\t" $3
	}' | sort -rn)
total=$(printf '%s\n' "$sizes" | awk -F '\t' '{ sum += $1 } END { print sum + 0 }')
not_counted=$(setting exclude-files | paste -sd ' ' -)

echo "Pull-request size: $total lines changed against $base (threshold $threshold; not counted: $not_counted)"
if [ -n "$sizes" ]; then
	echo "Largest files:"
	printf '%s\n' "$sizes" | head -n 10 | awk -F '\t' '{ printf "  %6d  %s\n", $1, $2 }'
fi
if [ "$total" -gt "$threshold" ]; then
	echo "warning: this pull request changes $total lines, more than $threshold (tests not counted); consider splitting it."
fi
exit 0
