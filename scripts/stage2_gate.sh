#!/usr/bin/env bash
# The product gate's jobs that run a compiler, run again with the port built
# by itself in the Rust compiler's place. CI runs this every night
# (.github/workflows/nightly.yml); locally this one command does.
#
# The optimized Rust compiler proves the port (target/stage2-proof) and the
# full chain is built from it (scripts/bootstrap.py full, kept in
# target/stage2): stage1 by the Rust compiler, stage2 by stage1, stage3 by
# stage2, each with `bmb build`. The script stops unless stage2 and stage3
# are the same bytes. Then stage2 is the compiler of every job below:
#
#   test ..            every test executable, with BMB_UNDER_TEST=stage2: the
#                      tests that run the command line run stage2's (the
#                      others call the Rust library and do not change).
#                      The tests of a surface the port does not have are
#                      left out: tests/port/stage2_skips.json is the one
#                      list of them, and the gate stops when the port
#                      answers for a surface the list says it lacks
#                      (scripts/stage2_skips.py)
#   port proof         stage2 proves the port from empty caches, in as many
#                      processes as there are cores, gives the verdict from
#                      the merged cache, and the rows are within the bounds
#                      of the self-proof
#   port difftest I/N  the port's differential cases: side a is the Rust
#                      compiler, side b stage2 and the BMB programs stage2
#                      built (target/stage2-build)
#   port checks, surface fingerprint, early fixed point, query equivalence,
#   key audit, conformance suite
#                      as in scripts/check.sh, asking stage2
#
# One job of the gate that asks a compiler cannot run through stage2: the
# touch audit reads the rows `BMB_TOUCH_AUDIT` makes the Rust compiler's
# encoder write (compiler/src/touch.rs), an instrument the port does not
# have. What the gate runs that no compiler binary answers stays with
# scripts/check.sh alone: formatting and lints of the Rust source, the
# generated documents, the self-tests of the gate's scripts, the components
# ledger and the documentation tests.
#
#   scripts/stage2_gate.sh
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '== %s\n' "$1"; }

built=$(mktemp)
trap 'rm -f "$built" "$built.port"' EXIT

step "build"
cargo build --release --quiet
cargo build --release --quiet --examples
cargo test --no-run --quiet --message-format=json-render-diagnostics > "$built"
rust="$PWD/target/release/bmb"

step "port proof by the Rust compiler"
rm -rf target/stage2-proof target/stage2 target/stage2-build target/stage2-self
python3 scripts/port_proof.py --bmb "$rust" target/stage2-proof selfhost/*.bmb > /dev/null

step "full chain"
python3 scripts/bootstrap.py full --bmb "$rust" --proof target/stage2-proof --keep target/stage2
stage2="$PWD/target/stage2/2/stage1"

step "programs of the differential cases, built by stage2"
python3 scripts/difftest.py build tests/port/cases.json target/stage2-build --bmb "$rust" \
  --proof target/stage2-proof --port "$stage2" > /dev/null || true

port_shards=10
port_jobs=()
for i in $(seq 1 "$port_shards"); do
  port_jobs+=(--job "port difftest $i/$port_shards=python3 scripts/difftest.py run tests/port/cases.json --bmb $rust --built target/stage2-build --shard $i/$port_shards")
done

# The key audit as audit_shards jobs, each a part of its programs: whole, it
# was the longest job and passed the time limit on a slow machine. What only
# all the parts tell together, a table of the checker that no edit changes,
# is asked after the jobs.
audit_shards=5
audit_jobs=()
audit_parts=()
rm -rf target/stage2-key-audit
mkdir -p target/stage2-key-audit
for i in $(seq 1 "$audit_shards"); do
  audit_parts+=("target/stage2-key-audit/$i.json")
  audit_jobs+=(--job "key audit $i/$audit_shards=python3 scripts/key_audit.py --jobs 2 --bmb $stage2 --shard $i/$audit_shards --tables target/stage2-key-audit/$i.json")
done

step "tests left out"
python3 scripts/stage2_skips.py check --rust "$rust" --port "$stage2" --cargo-json "$built"

step "jobs through stage2 (concurrent)"
export BMB_UNDER_TEST="$stage2" BMB="$stage2"
python3 scripts/gate_jobs.py --prefix "stage2 " --cargo-json "$built" --skips tests/port/stage2_skips.json "${port_jobs[@]}" "${audit_jobs[@]}" \
  --job "port proof=python3 scripts/port_proof.py --bmb $stage2 target/stage2-self selfhost/*.bmb > /dev/null && $stage2 verify --cache target/stage2-self selfhost/*.bmb > $built.port && python3 scripts/trusted_steps.py rows $built.port" \
  --job "port checks=python3 scripts/std_units.py check > /dev/null && python3 scripts/codegen_text.py check > /dev/null && python3 scripts/builtins.py check > /dev/null && $stage2 fmt --check selfhost/*.bmb && $stage2 fmt --check lib/std/*.bmb" \
  --job "surface fingerprint=python3 scripts/surface.py check --bmb $stage2" \
  --job "early fixed point=python3 scripts/bootstrap.py run --bmb $stage2 > /dev/null" \
  --job "query equivalence=python3 scripts/query_equiv.py --jobs 2 --bmb $stage2" \
  --job "conformance suite=python3 scripts/conformance.py run --bmb $stage2"
step "key audit, all parts"
python3 scripts/key_audit.py --joined "${audit_parts[@]}"
echo "all jobs passed through stage2"
