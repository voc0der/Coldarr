#!/usr/bin/env bash
#
# Run the tests, require 100% statement coverage, and refresh the coverage
# badge in README.md.
#
# CI runs this with --check as its test step, so a pull request fails while any
# statement is uncovered. The badge is a plain static shields.io badge whose
# number lives in README.md.
#
#   scripts/coverage.sh           recompute and rewrite the README badge
#   scripts/coverage.sh --check   recompute and fail if the badge is stale
#
# Both fail below 100%, and list what no test ran.
#
# Leaves the profile at coverage.out (gitignored) so you can drill in with:
#   go tool cover -html=coverage.out
#
set -euo pipefail

cd "$(dirname "$0")/.."

check=0
case "${1:-}" in
	--check) check=1 ;;
	"") ;;
	*)
		echo "usage: scripts/coverage.sh [--check]" >&2
		exit 2
		;;
esac

go test ./... -race -covermode=atomic -coverprofile=coverage.out

# Read the profile itself: the total below is rounded, so it can say 100.0%
# with a statement still uncovered.
uncovered=$(awk 'NR > 1 && $2 > 0 && $3 == 0 {print "  " $1}' coverage.out)
if [ -n "$uncovered" ]; then
	echo "coverage: 100% is required, and no test ran these blocks:" >&2
	echo "$uncovered" >&2
	exit 1
fi

pct=$(go tool cover -func=coverage.out | awk '/^total:/ {print $3}')
pct=${pct%\%}
if [ -z "$pct" ]; then
	echo "coverage: could not read a total from coverage.out" >&2
	exit 1
fi

# shields.io's own coverage colour bands.
color=$(awk -v p="$pct" 'BEGIN {
	if (p >= 90) print "brightgreen"
	else if (p >= 80) print "green"
	else if (p >= 70) print "yellowgreen"
	else if (p >= 60) print "yellow"
	else if (p >= 50) print "orange"
	else print "red"
}')

badge="https://img.shields.io/badge/coverage-${pct}%25-${color}"
# Match only the number and colour, so the badge's style query survives.
current=$(grep -o 'https://img\.shields\.io/badge/coverage-[^"?)]*' README.md || true)

if [ -z "$current" ]; then
	echo "coverage: no coverage badge found in README.md" >&2
	exit 1
fi

echo
echo "total coverage: ${pct}%"

if [ "$current" = "$badge" ]; then
	echo "README badge already up to date."
	exit 0
fi

if [ "$check" -eq 1 ]; then
	echo "README badge is stale:" >&2
	echo "  have: $current" >&2
	echo "  want: $badge" >&2
	echo "Run scripts/coverage.sh to update it." >&2
	exit 1
fi

sed -i -E "s|https://img\.shields\.io/badge/coverage-[^\"?)]*|${badge}|" README.md
echo "README badge updated: $badge"
