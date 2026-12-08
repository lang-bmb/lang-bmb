# ADR-0186: The full query of an obligation with ground instances stops at a tenth of the limit, and is asked again after them

- Status: Accepted (adopted by the maintainer on 2026-12-08)
- Date: 2026-12-08
- Related: ADR-0023 (ground-instance retry), ADR-0067 (probe), ADR-0089 (the retry at the probe's share), ADR-0131 (advisory limit), ADR-0152 (units of a query the backstop ended)

## Context

- An obligation the probe and the early retry leave undecided is asked in full, under the whole limit, and when that is undecided and there are quantified definitions, once more with their ground instances (ADR-0023, ADR-0089).
- A diagnosis of one expensive theorem of the compiler written in BMB found that 80% of its resource went into full queries that ended at the limit, each followed by a retry that proved the obligation cheaply. The quantified definition of a recursive specification function matches its own body again, and the full query spends its limit there.
- A prototype that stopped such full queries early was measured on the whole compiler written in BMB before this decision: no proof lost, 5.8% less resource.

## Decision

1. **The share.** When an obligation has a ground-instance retry (it reveals quantified definitions and `retry_script` gives instances), its full query runs under a tenth of the limit (`FULL_SHARE`, the same way the probe runs under a hundredth). Every other obligation keeps the whole limit.
2. **The order.** Probe, early retry, full query at its share, ground-instance retry under the whole limit, and then, when the share ended the full query and the retry did not decide, the full query under the whole limit. A full query that answered `unknown` below its share is not asked again: the answer would be the same.
3. **A failure reads as before.** When the full query is undecided under the whole limit too and the retry had answered, the retry is asked once more, so the solver holds what it held before this decision when the diagnostic reads a candidate model.
4. **Script.** The text written before the first answer does not change (`; obligation k` is the full query without a limit command). The retry's text follows when the retry ran. `scripts/solver_stability.py` reads an obligation as proved when some stage answers `unsat`; the full query under the whole limit and the retry give the verdict of the new order.
5. **Proof cache.** The stage bit `LATE_RETRY` means the retry after the full query ran, where it meant that it proved. The format is `bmb proof cache v6`; a file of the old format is read as an empty cache. The keys do not change.
6. **`rlimit_max`** stays the largest single run among the attempts other than the retries. Both runs of the full query count. For an obligation the share ended and the retry proved, the value is near a tenth of the limit, where it was what the full query spent.

## Rationale

- **Cause and layer:** the cost is the order in which the prover asks the solver, as in ADR-0067 and ADR-0089. The text and the meaning of every query are unchanged, and so is the rule for each answer.
- **No proof is lost by construction:** what the full query proved under the whole limit it still proves, in the last step. What changes is which attempt gets there first.
- **Measured** (seed 0, Z3 4.15.4, limit 5,000,000; before first):

  | | Before | This decision |
  | --- | --- | --- |
  | The compiler written in BMB (`selfhost/*.bmb`, with this change): definitions proved of 3,401 | 3,401 | 3,401 |
  | Its resource (sum of `rlimit`) | 415,108,955 | 390,914,028 (−5.8%) |
  | The standard library (`lib/std/*.bmb`, each alone) | 18,965,295 | 18,965,295 |
  | The proof corpus (`tests/verify/pass` and `fail`, status lines) | 20,791,898 | 21,813,667 (+4.9%) |
  | Diagnostics of the corpus that differ (code, position, text) | | 0 |
  | Definitions whose verdict under any of seeds 0 to 4 differs from before | | 0 of 3,409 (compiler), 0 of 224 (standard library) |

- Under seeds 0 to 4 every definition has, seed by seed, the verdict it had. Two definitions of the compiler are not proved under every seed, before and after alike: `incremental::escape_with` (not at seeds 1 and 3) and `incremental::unescape` (not at seed 3), the two halves of the round-trip theorem of ADR-0180. This decision does not change that; ADR-0187 records it.
- Two definitions of the corpus cost more: `const_division::implies` (692,148 → 1,211,893: its full query proves at 621,942, above the share, and the retry does not) and `pff::tri_le`, which fails (5,002,550 → 5,504,574). This is the price: an obligation whose full query needs between a tenth and the whole of the limit, and that the instances do not decide, pays the share and the retry before it.
- **Candidates:** (a) the order as it was. (b) Stopping every full query at a share: obligations without instances have nothing cheap to try next, so the share would only be added. (c) A limit on the unfolding of recursive specification functions (fuel): measured on the same prototype, 2.4% less on the compiler and nothing more when added to this decision, for a change that reaches declarations, counterexamples and cache keys. Not taken. (d) This decision.

## Consequences

- An obligation that fails undecided with ground instances costs up to a tenth of the limit more than before, and one more retry when that retry answers.
- The first run after the change proves again (cache format).
- Reverting: take the share out of `verify_pass` and of `prove::decide`, and the order is that of ADR-0089.

## Open

- The share is one number for every program. It was chosen on one program (the compiler written in BMB) and checked on the library and the corpus.
- Wall-clock time was not a criterion. Resource units are what the gate's verdict depends on.
