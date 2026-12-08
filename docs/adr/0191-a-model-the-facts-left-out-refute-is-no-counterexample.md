# ADR-0191: A model that the facts left out refute is no counterexample

- Status: Accepted (the maintainer adopted the recommended rule on 2026-12-08)
- Date: 2026-12-08
- Related: ADR-0164 (a proof reads the fields it names), ADR-0108 (the search within bounds), ADR-0153 (a definition is proved only by `unsat`), ADR-0174 and ADR-0175 (what a proof key holds)

## Context

- The query of an obligation declares the constants the obligation reads and states the facts about those (ADR-0164). The constants it does not read, and the facts about them alone (the range of a field's type, the invariant of a struct over fields the obligation does not name), are left out.
- When such a query has a model, the compiler adds the constants left out with their facts after the answer and asks again, to show a counterexample whose inputs are whole values their types allow. When that second question answered `unsat`, the compiler declared the constants without their facts, showed the model, and the obligation failed.
- The text of the second question is the whole query: what the obligation reads, what it does not, and the negated goal. `unsat` there says that the obligation holds under the facts the function has. `bmb verify --whole-queries`, which leaves nothing out, proves the same program. So the verdict depended on how much of the query was written: the nightly soundness fuzzer found a struct whose invariant no value satisfies (`!(p.b <= p.b)`), where a function that reads only the other field failed with a "counterexample" that is not a value of the type.
- The rule that an obligation is proved only by `unsat` (ADR-0153) is not at issue: the answer that would prove it is an `unsat`, of a query that says no less than the narrowed one.

## Decision

1. **When the query of an obligation has a model and the facts it left out, added to that model's query, are answered `unsat`, the obligation is proved.** The second question is asked before the verdict is written, at the limit of a full query.
2. **Only a definite `unsat` proves.** When the second answer is `sat`, the obligation fails with the whole model, as before. When it is `unknown` or ends at the limit, the obligation fails as before, and the constants left out are declared without their facts for the model shown.
3. **The model of a search within bounds (ADR-0108) is left as it is.** The solver then holds the bounds, and `unsat` under them says nothing of the whole query.
4. **An obligation whose first answer is `unknown` fails as before.**
5. **Such a proof is not kept in the per-obligation proof cache**, whose key is the text of the narrowed query. It is asked again in each run that proves the definition. The script of the definition has the second question (`; whole query of obligation K`), so `--emit-smt` shows what decided it.
6. Both compilers follow the rule and give the same verdicts, resources and scripts. The surface does not change.

## Rationale

- **Why the second answer is a proof.** The text the first answer came from is the full query of the obligation, the same with its definitions as macros, or its ground instances (consequences of the definitions, so no stronger than the query). What is added is true of the function's inputs: the facts of the constants left out, and the declarations and revealed definitions those facts name. If that text is unsatisfiable, so is every stronger one, the whole query among them.
- **Cause and layer.** Narrowing is the encoder's way of writing less (ADR-0164). It was meant to change the cost of a proof and what a proof key holds, not a verdict. The verdict is corrected where the narrowing is undone, not in the program: a struct whose invariant cannot hold is a fact about the program that `bmb lint` reports on its own (W0905: the end of the body is unreachable in its proof, and every obligation after it holds vacuously).
- **Alternatives.**

| Candidate | Complete | Note |
| --- | --- | --- |
| (a) Leave the verdict and keep the fuzzer from generating such invariants | No | the two forms of one query keep two verdicts, and the gate that compares them stops looking where they differ |
| (b) Ask the whole query for every obligation | Yes | gives up the narrowing: every proof pays for facts it does not read (ADR-0164 measured the cost) |
| **(c) A model is a counterexample only if the facts left out can hold with it (this record)** | Yes | a second question only where the first one found a model, which the compiler already asked to show the model |

- **What is given up.** A failing obligation's second question was outside the verdict, so its cost was not in the definition's resource count; when it proves the obligation it now is. A function over a type no value has is reported as proved, as under `--whole-queries` and as with a `requires` that cannot hold; the lint's W0905 is what says so.

## Measured

Measured once, after the lines were written down, on the tree this record lands with.

| Line | Result |
| --- | --- |
| The program the fuzzer found, reduced (`tests/verify/fail/unread_facts_refute.bmb`: `first` and `both` over a struct no value has, `open` over one that has values) | Before: both compilers fail `first` and `both` with models that are not values of the type. After: both prove them, fail `open` with a whole value (`b = 7` under `b >= 7`), and give the same bytes |
| Definitions of the port whose verdict changes | 0 of 3,415 (all proved before and after) |
| Resource of the port's proof | 386,492,767 against 385,360,640 (+0.29%), all of it in the three definitions of the port this record edits |
| Expected outputs of the test corpora that change | None. The one new expected output is the test above |
| The data-type soundness fuzzer on the 64 seeds from the one that found it | No disagreement between the narrowed and the whole query |
| Incremental proofs | A definition proved this way and then given a satisfiable invariant is proved again and fails; `--audit` reports no difference (both compilers) |

## Open

- A definition proved this way pays the second question in every run, since the per-obligation cache does not keep it. No program of the port or the standard library has such an obligation, so the cost is not measured on real code.
- An obligation whose second answer is `unknown` still fails with constants declared without their facts. Whether that model should be shown as a counterexample at all is not decided here.
