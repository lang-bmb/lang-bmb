# ADR-0187: Prover automation did not bring the round-trip theorem under its line; what remains is the specification side

- Status: Accepted (adopted by the maintainer on 2026-12-08)
- Date: 2026-12-08
- Related: ADR-0180 (functional theorems are not a closing criterion of layer 9, decision 3), ADR-0185 (13 assertions), ADR-0186 (the share of the full query), ADR-0177

## Context

- ADR-0180 decision 3: the round-trip theorem of the cache line's escape is measured again when the specification side changes, and "less than twice its bodies without a chain of assertions" is the line at which a record proposes round trips as a criterion.
- Between that decision and a change of the language, three ways to reach the line without changing the language were tried, each written down with its line before it was measured. This record states what they gave, so that the next measurement starts from it.
- The measurements were made on prototypes that are not in this repository: a compiler in which a proof function may use what an `ensures` says of a result symbol, and a text of the theorem in which the reader takes the written text as two more parameters that its body does not read (a ghost parameter simulated by an ordinary one). "Without a chain of assertions" was read as at most 9 assertions in the two executable functions, a quarter of the first count.

## What was measured

| Text of the theorem | Added lines ÷ the 61 lines of the bodies | Assertions, minimized | Resource (sum of `rlimit`) |
| --- | --- | --- | --- |
| In the compiler (two models, ADR-0180, ADR-0185) | 3.1 | 13 (writer 11, reader 2) | 44.8 million |
| Reader with the simulated ghost parameters | 1.7 | 12 (writer 11, reader 1) | 24.2 million |

The simulated ghost parameters remove the reader's model and the lemmas that joined it to the writer's (12 specification functions and 3 proof functions fewer), and all 54 mutants of the bodies are still rejected. The lines are under the line. The assertions are not: 11 of the 12 are in the writer, where a fact about the buffer is stated again after each append.

Three means of automation were then tried on the writer:

| Means | What it is | Result |
| --- | --- | --- |
| A rule that carries facts across an append | After a call that changes a value through `&mut`, the prover tries again the facts that held just before and name that value, and keeps those it proves | The text without the 4 assertions the rule would make does not prove, with the candidates added by machine. Not for want of the facts: the loop invariant's preservation is undecided |
| A limit on unfolding (fuel) | The definition of a recursive specification function unfolds at most twice from one term | The writer's resource falls from 20.9 to 11.6 million. The rule above still does not prove; the solver then stops with an incomplete theory, not at the limit |
| The share of the full query (ADR-0186) | A full query that ground instances can follow stops at a tenth of the limit | The writer's resource falls to 7.4 million. The rule above still does not prove |

## Decision

1. **The line of ADR-0180 decision 3 was not reached by automation of the prover.** With the reader's ghost parameters simulated the lines are under twice the bodies (1.7), and the assertions stay at 12 against 9. None of the three means lowered that count.
2. **The rule that carries facts across an append is not built.** It does not replace the assertions an author chooses: those give the solver the terms to look at, and "every fact that held" does not.
3. **The limit on unfolding is not built** (ADR-0186, candidate c).
4. **The share of the full query is in the compiler** for its own value (ADR-0186): it makes this theorem cheaper and does not make it shorter.
5. **What remains is the specification side**, as ADR-0180 decision 3 names it: a ghost value that can be passed and returned, and the contract of a result symbol inside a proof function. The theorem is measured again when a prototype has them as the language would (a ghost parameter that the executable code cannot read and that leaves no code), not simulated.

## Rationale

- The measurement that ADR-0180 asked for needs a number to start from. Without this record the next reader would try the same three means.
- The first diagnosis read the failure of the carrying rule as a matter of cost (the invariant's query was at the limit). Fuel took the cost away and the rule still failed, for another reason. The reading was corrected by measuring; it is stated here because the corrected one changes what is worth building.

## Open

- The proofs of the theorem in the compiler depend on the solver's seed. Under seeds 0 to 4 the writer (`incremental::escape_with`) is not proved within the limit at seeds 1 and 3, and the reader (`incremental::unescape`) at seed 3; the gate proves under seed 0, and every number above is that seed's. This was measured for ADR-0186 and is the same before and after it. A text of the theorem that is proved under every seed is part of what the next measurement has to show. (ADR-0188 gives such a text of the proofs in the compiler: no definition's verdict depends on the seed under seeds 0 to 4.)
- One theorem, one author. The minimized counts depend on the order in which assertions are removed.
- Whether 9 is the right reading of "without a chain of assertions". At 12 against 13 the two texts are equal on that count; what the ghost parameters changed is the lines and the resource.
- Whether the writer can be written so that the buffer's facts need not be restated (a ghost result that names the text written so far). This is part of the next measurement.
