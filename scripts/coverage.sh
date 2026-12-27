#!/usr/bin/env bash
#
# Run the tests, require that they run every line, and refresh the coverage
# badge in README.md.
#
# CI runs this with --check as its test step, so a pull request fails while any
# line is uncovered. The badge is a plain static shields.io badge whose number
# lives in README.md.
#
#   scripts/coverage.sh           recompute and rewrite the README badge
#   scripts/coverage.sh --check   recompute and fail if the badge is stale
#
# Both fail below 100%, and list the lines no test ran.
#
# Needs cargo-llvm-cov: cargo install --locked cargo-llvm-cov
#
# Leaves its measurements under target/ so you can drill in with:
#   cargo llvm-cov report --html --open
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

profile=target/coverage.lcov
cargo llvm-cov --locked --lcov --output-path "$profile"

# Count lines in the profile itself. The totals cargo-llvm-cov prints count a
# generic function once per type it's used with, so a line that runs for one type
# and not for another is half covered there, though a test does run it.
uncovered=$(awk -F '[:,]' -v root="$PWD/" '
	/^SF:/ { file = substr($0, 4); sub(root, "", file) }
	/^DA:/ && $3 == 0 { print "  " file ":" $2 }
' "$profile")
if [ -n "$uncovered" ]; then
	echo "coverage: 100% is required, and no test ran these lines:" >&2
	echo "$uncovered" >&2
	exit 1
fi

pct=$(awk -F '[:,]' '/^DA:/ { all++; run += $3 > 0 } END { if (all) printf "%.1f", 100 * run / all }' "$profile")
if [ -z "$pct" ]; then
	echo "coverage: could not read a total from $profile" >&2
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
