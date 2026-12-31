#!/usr/bin/env bash
# What goes stale, checked in seconds: the generated
# documents and blocks, the surface fingerprint, the port's normal form and
# allow-list, and the gate-power mutants.
# The gate
# runs this first: these used to fail forty minutes into a run, three times
# in one plan.
#
#   scripts/fresh.sh           # build target/debug/bmb, then check
#   scripts/regen.sh           # write what this finds stale
#
# Every check runs; the exit code is non-zero when any fails.
# BMB_FRESH_NO_BUILD=1 takes target/debug/bmb as it is (the script's test).
set -uo pipefail
cd "$(dirname "$0")/.."

if [ -z "${BMB_FRESH_NO_BUILD:-}" ]; then
  cargo build --quiet || exit 1
fi
bmb=target/debug/bmb
[ -x "$bmb" ] || { echo "fresh: $bmb is missing" >&2; exit 1; }

bad=0
check() {
  local name=$1 out
  shift
  if ! out=$("$@" 2>&1); then
    printf 'fresh: %s\n' "$name" >&2
    printf '%s\n' "$out" | tail -8 | sed 's/^/  /' >&2
    bad=1
  fi
}
diagnostics() {
  "$bmb" codes --md | diff -q docs/diagnostics.md - > /dev/null \
    || { echo "docs/diagnostics.md is stale: run scripts/regen.sh"; return 1; }
}
# An expected output that prints the proof rows of lib/std changes with a definition there.
std_rows() {
  local want file bad=0
  while read -r want; do
    file=${want#tests/verify/}
    (cd tests/verify && diff -q "$file" <("../../$bmb" verify "${file%.jsonl}.bmb") > /dev/null) \
      || { echo "$want is stale: BMB_BLESS=1 cargo test --test verify, and read what changed"; bad=1; }
  done < <(grep -l '"def":"std::' tests/verify/fail/*.jsonl)
  return $bad
}

# The two slowest (about 12 s) run beside the others.
side=$(mktemp -d)
trap 'rm -rf "$side"' EXIT
"$bmb" fmt --check selfhost/*.bmb > "$side/form" 2>&1 & form=$!
python3 scripts/port_emit.py check "$bmb" > "$side/emit" 2>&1 & emit=$!

check "diagnostic codes document" diagnostics
check "language reference index" python3 scripts/reference.py check
check "surface fingerprint" python3 scripts/surface.py check
check "conformance table" python3 scripts/conformance.py check
check "the repository reads on its own" python3 scripts/standalone.py check
check "documents agree with their sources" python3 scripts/docs_state.py check
check "the port's copy of lib/std" python3 scripts/std_units.py check
check "proof rows of lib/std in the corpus" std_rows
check "components and port ledger" python3 scripts/components.py quick
# A gate-power run applies one mutant, so its mutants do not all apply.
if [ -z "${BMB_GATE_POWER_RUN:-}" ]; then
  check "gate-power mutants" python3 scripts/gate_power.py check
fi
# `check` runs its command in a subshell, which cannot wait for these.
for job in "$form form the port in normal form" "$emit emit the port's emit allow-list"; do
  read -r pid out name <<< "$job"
  if ! wait "$pid"; then
    printf 'fresh: %s\n' "$name" >&2
    tail -8 "$side/$out" | cut -c1-300 | sed 's/^/  /' >&2
    bad=1
  fi
done
exit $bad
