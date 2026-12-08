# ADR-0188: The round-trip theorem is proved under every seed by a trigger that names the cell alone

- Status: Accepted (the maintainer adopted the rewrite on 2026-12-08: the proofs are written again so that they do not depend on the solver's seed)
- Date: 2026-12-08
- Related: ADR-0180 (the round-trip theorem), ADR-0185, ADR-0186 (the measurement under seeds), ADR-0187 (Open: the proofs depend on the seed)

## Context

- ADR-0186 measured the compiler under seeds 0 to 4 and found two definitions whose verdict depends on the seed: `incremental::escape_with` (not proved at seeds 1 and 3) and `incremental::unescape` (not at seed 3), the two halves of the round-trip theorem. The gate proves under seed 0.
- Every obligation that failed by seed had one shape: after an append to the buffer, "all cells written so far are still right" (`esc_cells(out', s, n)`). The hypothesis is the same statement about the buffer before the append.
- The predicate was `forall k. k < n ==> #[trigger] esc_cell(e, s, k)`: its trigger holds the buffer `e`. The negated goal gives the solver the term `esc_cell(out', s, k0)` and no term `esc_cell(out, s, k0)`, so the hypothesis about the old buffer is not instantiated at `k0` by matching. Where the proof stood, the solver's model-based instantiation had found `k0`; whether it does depends on the seed.
- The buffer before an append has no name in the function (`old(..)` names a `&mut` parameter at entry only), so a lemma that carries the cells across an append could not be called.

## Decision

1. **The two predicates over all cells take a trigger that names the cell alone.** `esc_at(k)` is a specification function of the index; `esc_cells` and `esc_dcells` are `forall k. #[trigger] esc_at(k) && k < n ==> cell(e, s, k)`. The negated goal now holds `esc_at(k0)`, which opens the hypothesis for the old buffer at the same cell.
2. **Nothing else changes**: the executable statements, the two contracts, the theorems `escape_round_trip` and `escape_never_bad`, the assertions and the lemmas are as they were. Six `#[uses(..)]` lists name `esc_at`.
3. **`esc_at(k)` is written `k == k`.** A specification function whose body does not read a parameter loses that parameter in the query, and a trigger made of it then binds nothing, without a diagnostic (see Open).

## Measured

Z3 4.15.4, limit 5,000,000. The text was changed looking at seeds 0 to 4 only; seeds 5 to 9 were run once, after.

| | Before | After |
| --- | --- | --- |
| The theorem as a text of its own, seeds 0 to 9: definitions whose verdict depends on the seed | 2 of 10 (seeds 0 to 4) | 0 of 10 (seeds 0 to 9) |
| The same text, seed 0: sum of `rlimit` | 12,609,550 | 4,583,757 |
| `escape_with`, seed 0; range over the seeds | 6,328,518; 6.3 to 21.9 million | 1,519,456; 1.4 to 1.7 million |
| `unescape`, seed 0; range over the seeds | 5,908,598; 4.1 to 6.7 million | 1,298,274; 1.2 to 1.7 million |
| IR with every check kept (`emit-llvm --all-checks`) | | byte for byte the same |
| Mutants of the two bodies rejected | 54 of 54 | 54 of 54 |
| The compiler, seeds 0 to 4: definitions whose verdict depends on the seed | 2 of 3,409 | 0 of 3,409 |

## Rationale

- A proof that stands under one seed and not another stands by chance: a change of the solver, or of an unrelated definition's text, can take it away. The gate's seed is one sample.
- The cause was read from the queries before the change was tried, and the change is the smallest that removes it. Three other structures were tried first and did not stand under seeds 0 to 4: a trigger on the position function (its recursive definition feeds the trigger without bound), a trigger on the source byte (the assertions that name a cell no longer open the predicate), and keeping the position function out of the context (the frame obligations still depended on the seed).

## Open

- **A trigger whose function drops the bound variable.** The checker requires every bound variable in some trigger (E0512); the encoder gives a specification function only the parameters its body reads. `spec fn at(k: usize) -> bool { true }` under `#[trigger]` therefore reaches the solver as a pattern without the variable, and the quantifier is never instantiated by it. Either the checker reports it or the encoder keeps the parameter of a function used as a trigger. Not decided here.
- Ten seeds are a sample. One theorem, one author.
- A ghost value that names the buffer before an append would let a lemma carry the cells across it, without relying on how a trigger is chosen. That is part of the measurement ADR-0187 leaves to the specification side.
- The nightly run now proves the compiler under five seeds, so a proof that comes to depend on the seed is seen the next night, not at the next measurement.
