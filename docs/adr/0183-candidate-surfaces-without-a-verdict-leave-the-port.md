# ADR-0183: The candidate surfaces without a verdict leave the port, and their claims are closed without measurement

- Status: Accepted (adopted by the maintainer on 2026-12-07)
- Date: 2026-12-07
- Related: ADR-0120 (candidate surfaces are deleted after the verdict; decision 3 is applied here), ADR-0101 (`write` is the official write surface), ADR-0154 and ADR-0181 (gate D), ADR-0071, ADR-0108, ADR-0109, ADR-0127, [`../CLAIMS.md`](../CLAIMS.md)

## Context

- ADR-0120 decided that the tools of a tuning hypothesis are deleted when the hypothesis is judged, and that a candidate surface with no verdict by the time the tools are ported is left out of the port and retires with the Rust compiler (decision 3). The port was nevertheless made command for command: it carried all three edit surfaces, the invariant probe and the flags of the measurement editions.
- The claims these surfaces serve (H-EDIT, H-PROBE, H-UNDECIDE, H-HISTORY) have had no measurement since early November, and no outcome of gate D depended on them (ADR-0154). Gate D is judged (ADR-0181). The condition the gate was judged under uses `--write-tool`, `--compact`, `--bounded`, `--rename-ops` and the bounded search of `verify`, and none of the candidates.
- What stays in the port is proved and kept through layer 9. The three modules of the candidates were 4,980 of the port's 86,195 lines, before the branches of the server that reach them.
- The frozen harnesses of `bmb-bench` drive the Rust compiler with these flags, so the Rust compiler cannot lose them while those harnesses are checked against it.

## Decision

1. **The port does not take the candidate surfaces.** Removed from `selfhost/`: the unified-diff edit surface (`--file-tools`: `read_file`, `edit_file`), the JSON syntax-tree edit surface (`--ast-tools`: `read_ast`, `edit_ast`, positions as pointers; and the command `bmb ast`), the invariant probe (`--probe-tool` and the command `bmb probe`), the `#[uses]` search of the server (`--undecided-info`), the tool descriptions of `--tool-docs`, and the second window size (`--bounded-16k`). The port refuses these flags and commands as it refuses any it does not know.
2. **The port keeps** `--write-tool`, `--compact`, `--bounded`, `--rename-ops`, `--stats`, `--item-docs` (its claim, H-ENCAP, is being measured) and `verify --bounded-search`. Tools not tied to a hypothesis are untouched (ADR-0120 decision 4).
3. **The Rust compiler is not changed.** It keeps every flag and command until it retires, and the frozen harnesses keep running against it.
4. **The port equals the Rust compiler on what it keeps.** The differential cases of the removed commands and sessions are removed; the sessions that mixed kept and removed flags run with the kept ones; the case of the usage text compares the port's text with the Rust compiler's after the removed parts are taken out of it by a filter that fails when the text is not the one it was written for.
5. **Four claims are closed without measurement**: H-EDIT, H-PROBE, H-UNDECIDE and H-HISTORY. The state is new in CLAIMS.md and means what it says: the claim was neither confirmed nor refuted, and its measurement will not be run. The frozen sets stay in `bmb-bench` as they are.

## Rationale

- This is ADR-0120 decision 3, late. Proving and maintaining through layer 9 the code of surfaces that no measurement chose, to delete it at the retirement of the Rust compiler, is cost without a reader.
- Only the port changes, so nothing that is measured changes: the harnesses build and drive the Rust compiler.
- "Closed without measurement" is more honest than "not measured" for a claim whose means of measurement the product no longer carries forward.

## Consequences

- `selfhost/` goes from 86,195 to 80,497 lines: `ast_json.bmb`, `udiff.bmb` and `probe.bmb` are gone, `mcp.bmb` goes from 1,629 to 1,012 lines, and `main.bmb`, `workspace.bmb`, `uses_fill.bmb` and `view.bmb` lose what only those surfaces reached.
- The port's differential cases go from 230 to 215. Every remaining case passes, the port proves, and the full fixed point holds.
- The port's usage text is no longer byte-equal to the Rust compiler's; the difference is exactly the filter of decision 4.
- When the Rust compiler retires, `bmb-bench` is pinned to the last commit that has it, and the default of `bmb mcp` changes at the same time.
- CLAIMS.md: "Not measured" goes from 14 to 10, "Closed without measurement" is 4.

## Alternatives

- Remove from both compilers now: the frozen harnesses would have to be pinned to an older commit at once, and pinned again at retirement.
- Remove at retirement only: layer 9 would carry the code until then.
