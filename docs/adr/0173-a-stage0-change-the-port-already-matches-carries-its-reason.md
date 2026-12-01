# ADR-0173: A stage0 change the port already matches carries its reason

- Status: Accepted
- Date: 2026-12-01
- Related: ADR-0113 decision 2 (a change to a fixed component changes both sides in one commit), decision 5 (the gate does the detection)

## Context

- ADR-0113 decision 2 asks that the two sides of a fixed component behave alike after every change, and `scripts/components.py repin` enforces it by refusing a stage0 change that comes without a port change.
- Measured case: two lookups in stage0 scanned a whole table for each definition. `fmt::qualified_text` scanned every signature for the one declared at the function's span, and code generation scanned every proved obligation for those inside the function. On a program of 7,485 definitions with every proof cached, these scans were a large part of the fixed cost of `verify --cache` and `emit-llvm --cache`. The port already had the shape the fix gives stage0: a span index (`heads`) and a binary search over sorted keys (`usable_in`). The port needs no change, so the check refused the fix.
- The same check had accepted an earlier repin of the code generation component only because its recorded port digest was stale: it did not match the port files, which had not changed.

## Decision

1. **`components.py repin ID --port-unchanged REASON`** accepts a stage0 change of a pinned component without a port change when the port is unchanged. Unchanged means the port digest is the pinned one, or the port files are those of `HEAD` (a pin recorded stale). Without the flag the refusal stays as it is.
2. **The change is recorded with its reason.** The component's entry in `tests/port/components.json` gets a row under `stage0_only`: the stage0 digest before and after, the port digest before and after, and the reason. `check` accepts the new pin as any other.
3. **The conditions are shown, not only stated.** The differential tests of the port pass in the gate as for any change. The commit that uses the flag shows that the outputs are byte-identical (the keys, the proof results, the IR) on the program where the change was measured.

## Rationale

- The alternative is a cosmetic port edit that only satisfies the check. It would hide the reason, and the record would then claim a port change that did not happen.
- The flag keeps the default strict: a stage0 change without a port change still fails unless someone writes down why the port already matches.
