#!/usr/bin/env bash
# Runs every property test (a #[test] inside proptest! { }) in the repository
# for FUZZTIME seconds (default 10), all at once, each on fresh random inputs.
# A failing input is saved under proptest-regressions/: commit it with the fix,
# and it runs first from then on.
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 1

fuzztime="${FUZZTIME:-10}"
if ! [[ $fuzztime =~ ^[1-9][0-9]*$ ]]; then
  echo "FUZZTIME is a whole number of seconds, not \"$fuzztime\"." >&2
  exit 2
fi

# rustfmt leaves the braces of a proptest! block alone on their indentation.
names="$(find src tests -name '*.rs' -exec awk '
  FNR == 1 { block = 0 }
  /^ *proptest! \{$/ { block = 1; close_at = $0; sub(/proptest! \{$/, "}", close_at); next }
  block && $0 == close_at { block = 0 }
  block && match($0, /^ *fn [a-z0-9_]+/) { sub(/^ *fn /, ""); sub(/[^a-z0-9_].*/, ""); print }
' {} +)"
cargo test --locked --no-run || exit 1
tests="$(cargo test --locked -- --list 2>/dev/null | sed -n 's/: test$//p' |
  grep -E "(^|::)($(paste -sd'|' <<<"$names"))\$" | sort)"
if [ -z "$names" ] || [ "$(wc -l <<<"$tests")" -ne "$(wc -l <<<"$names")" ]; then
  printf 'Expected to run these property tests:\n%s\nbut found:\n%s\n' "$names" "$tests" >&2
  exit 1
fi

# One batch of cases after another until the time is up.
export PROPTEST_CASES=2000 PROPTEST_MAX_GLOBAL_REJECTS=1000000
fuzz() {
  local name="$1" log="$2/$1" end=$((SECONDS + fuzztime)) batches=0
  while [ "$SECONDS" -lt "$end" ]; do
    cargo test --locked -- --exact "$name" >"$log" 2>&1 || return 1
    batches=$((batches + 1))
  done
  echo "$name: $((batches * PROPTEST_CASES)) cases"
}

logs="$(mktemp -d)"
trap 'rm -rf "$logs"' EXIT
declare -A running
while read -r name; do
  fuzz "$name" "$logs" &
  running[$name]=$!
done <<<"$tests"

failed=()
for name in "${!running[@]}"; do
  wait "${running[$name]}" || failed+=("$name")
done
if [ "${#failed[@]}" -gt 0 ]; then
  for name in "${failed[@]}"; do cat "$logs/$name" >&2; done
  printf 'Failed: %s\n' "${failed[@]}" >&2
  exit 1
fi
echo "All ${#running[@]} property tests passed, ${fuzztime}s each."
