# ADR-0194: A bounded run reports the input on which an undecided definition stops

- Status: Rejected (the maintainer closed it on 2026-12-17, on the measurements under "Result")
- Date: 2026-12-14
- Related: ADR-0108 (undecided obligations carry a verdict), ADR-0050 (text is cut at character boundaries), ADR-0060 (a struct's invariant is a predicate), DESIGN.md §6 (an undecided obligation is a failure)

## Context

- A definition the solver could neither prove nor refute gets `E0811` ("solver could not decide") and a place. Whoever wrote it cannot tell whether the body is wrong or the prover did not follow.
- ADR-0108 added a search that asks the same encoding once more with the inputs bounded. On 84 mutants of two materials whose public definitions carry functional contracts, each rejected only as undecided, that search gave a counterexample for none. A measuring script that built each mutated body with every runtime check kept (`bmb emit-llvm --all-checks`) and ran it on every short input found, for 53 of the 84, an input on which a check of an executable obligation (an index, a cut, an overflow) stops the run. For the other 31 the run breaks the postcondition, which is outside this record.
- In that measurement three things were done by hand: the inputs were chosen, a driver was written for each definition, and the place of the stop was read (a check that fails stops the program without saying which check it was).
- The fact "this body stops on this input" is computed from what the compiler already has: the checks are in code generation (an obligation that is not proved stays as a check that stops), and the types of the inputs are in the signature. The meaning of the language and the encoding of proofs do not change. The layer is the tool.
- ADR-0108 rejected "run small inputs in an interpreter" because a specification (quantifiers, `spec fn`) would need an interpreter of its own whose meaning could differ from the encoding. That reason is about running specifications. This record runs executable code and the checks that are already there.

## Decision

1. **What runs.** For a definition that ended undecided, and only when asked for, the compiler generates a driver, builds it on the path of `--all-checks`, and runs it on inputs enumerated from the types of the parameters. The code that runs is the product's code generation; there is no interpreter.
2. **What is reported.** For each check that stops, the first input in the order of enumeration. The fact is attached to the `E0811` diagnostic of the obligation whose check it is: a field read by machines, `run: {"input": {..}, "check": "E0802", "complete": true}`, and one line of text. The word is "run", not "counterexample": a counterexample is a model of the encoding, this is a fact about execution.
3. **The verdict does not change.** Undecided stays a failure. Nothing that a run finds goes to the solver, and no obligation is proved or assumed by it. That no input stopped says nothing and is not printed as a result.
4. **Preconditions: the executable fragment only.** A precondition that the path lowering a body's expressions accepts (parameters, integer and boolean operations, lengths, indexes) is lowered by that same path and filters the inputs. A definition with any other precondition (a quantifier, a `spec fn`, a ghost value) is passed over without a report; its row carries `skipped: "requires"` in the field read by machines and no text. A precondition is never dropped to run anyway. Unfolding a non-recursive `spec fn` and asking the solver whether a precondition holds for a closed input are left to the decision on running postconditions.
5. **Types that are enumerated.** `bool`; the integers (bounds, the values next to them, and each integer constant `c` of the bodies the definition reaches as `c-1`, `c`, `c+1`, at most `K` values); byte slices, `Vec<u8>` and `[u8; N]` up to length `L`; `&str` and `String` as valid UTF-8 only, with one two-byte character; structs, enums, `Option` and tuples of these that carry no invariant; `&T`; and `&mut T`, given an enumerated value whose result is not looked at. A definition with any other parameter is passed over with `skipped` naming the reason: a type with an invariant, a remaining type parameter, a trait object, a closure, a recursive type, a `Vec` of another element, an effect outside `pure` and `alloc`, a call to an external or trusted function. Filtering enumerated values by an executable invariant comes after the path of decision 4 stands; constructors and a depth bound for recursive types come after the counts of `skipped` are measured.
6. **The bound is steps, not time.** Only this kind of build carries a counter, incremented at every backward branch and every call. A run that passes `F` steps ends with a fixed exit code and is not reported as a stop: the row carries `fuel: F` in the field read by machines and no text, since "does not terminate" is not something this tool can say. `F` starts at 1,000,000 steps a run. The sizes start at `K = 8`, `L = 3` and at most `M = 4,096` inputs a definition; when the product exceeds `M` the shorter inputs come first and the row says `complete: false`. All four are starting values to be set by the first measurement.
7. **A check says which check it is.** In this kind of build a failing check leaves its number in a fixed form before it ends, and the driver reads it. The number resolves to the place and code of an executable obligation. If that obligation was proved, the stop is not a report but an internal error: evidence of a defect in the prover or in code generation.
8. **The flag is its own.** It is not folded into `--bounded-search`: the two differ in what they cost and what they mean, and one of them measured 0 where the other measured 53.
9. **Determinism.** The order of enumeration, the sizes, and the order in which constants are collected are fixed, and there is no seed. The same program and the same compiler give the same report. Both compilers give the same bytes, the instrumentation included.

## Rationale

- **One meaning.** Running the built code keeps one meaning of execution. An interpreter would give the step count and the place of a stop for nothing, and would bring back, for bodies, the reason ADR-0108 rejected concrete execution for specifications.
- **Why not widen the bounded search.** It was measured: 0 of 84. The cause of an undecided answer (the encoding is heavy for the solver) is still there when the inputs are bounded.
- **Why a definition is passed over and not run without its precondition.** A stop on an input no caller can give is not a fact about the program. The report is worth something only if every reported input is one a caller can give.
- **Why steps.** A wall-clock bound reports or does not report an input near the bound depending on the machine, and on a slow machine the first stopping input changes. The solver's own limit is a count for the same reason.
- **Why the counter is not always in `--all-checks`.** That would change what an existing flag means for those who use it: their runs would slow down and could be cut.
- **Why the fact sits in the diagnostic of the obligation.** One place for what is known of an undecided obligation, the same place and shape as the `bounded` field of ADR-0108. A diagnostic code of its own would read as one more failure.
- **Alternatives not taken.** An interpreter (two meanings); a wider bounded search (measured at 0); dropping preconditions (reports that are not facts); a wall-clock bound (not deterministic); keeping the measuring script as the only tool (a number that cannot be claimed of the compiler).
- **Open, and decided elsewhere.** What it means to run a postcondition (the other 31 of the 84); whether every `--all-checks` build should say which check stopped, which has a use outside this record and, done first, would make decision 7 a reader of it.

## What this costs (information, not a reason)

Both compilers gain, in code generation, the number a check leaves and the step counter, the generation of a driver, and one field of a diagnostic. The Rust compiler's bound on lines is nearly used up; the implementation needs a decision on that bound.

## Lines to register before the implementation is measured (draft)

To be registered in a commit before the first measurement, with the values of the day.

| | Hypothesis | How it is measured | Line | Refuted when | What the result decides |
| --- | --- | --- | --- | --- | --- |
| R1 | The inputs enumerated from types reach what hand-picked inputs reached | The 84 mutants rejected only as undecided in the two materials of the earlier measurement, one run with the flag on; a mutant counts when some check of an executable obligation is reported for it | At least 51 of the 53 that stopped in the earlier measurement (the two whose precondition is a `spec fn` are passed over by decision 4) | Fewer than 45 (what collecting constants from the changed body alone would give) | Below the line: the enumeration (constants of reached definitions, the two-byte character, the order when the values exceed `K`) is examined before anything is claimed. Refuted: the flag stays off and the shape is redesigned |
| R2 | Every reported input is one a caller can give, and the stop is real | Each report is replayed by the measuring script of the earlier measurement on the same mutant | 0 reports that the script does not reproduce | 1 or more | Any: a defect, fixed before the flag is documented |
| R3 | The report is deterministic | The same run twice, and once on each compiler | Byte-identical output | Any difference | Any: a defect |
| R4 | Nothing else changes | The gate's comparison of the two compilers, the port's proof with the flag off | No verdict changes; the generated IR without the flag is byte-identical to before | Any change | Any: not merged |
| R5 | The step bound does not lose reports | The number of runs that end at `F` among the runs of R1 | Reported, no line | — | Sets `F`; a mutant lost to the bound is listed |
| R6 | How far the narrow shape reaches on real material | The compiler's own port and the official packages: definitions passed over, by reason | Reported, no line | — | Sets what is widened next (invariants filtered, constructors, depth) |

Not claimed by these lines: anything about undecided definitions written by a person or a model. The 84 are mutants.

## Result (2026-12-17)

The shape was implemented on an experiment branch of the Rust compiler that was never merged, and measured twice, each time against lines written down before the run. The rows are in the [`bmb-bench`](https://github.com/lang-bmb/bmb-bench) repository, `bench/units/results/` (the files named `brun` and `brun2`).

| | Material | Reported | Line | Verdict |
| --- | --- | --- | --- | --- |
| First | The 53 of the 84 mutants where the hand-written runs had stopped | 17 of 53 | At least 51; refuted below 45 | Refuted. 50 mutants were lost to one defect of the implementation (drop glue emitted for types the run build did not carry) |
| Second, after the defect was fixed and the order of values changed | The same 53, shown but not judged (the change was made knowing them) | 51 of 53 | — | — |
| Second | New material: every mutant of two official packages (`semver`, `siphash`) that was rejected only as undecided, 361 of them. The mutants of a third package (`hex`) could not be applied by the harness and are not in the count | 51 of 361 (14.1%) | At least 80%; refuted below 60% | Refuted |

What stood both times: every reported input reproduced when replayed (71 inputs), two runs gave the same bytes, and with the flag off no verdict and no byte of generated IR changed.

Why the new material was missed, read mutant by mutant from the rows and the sources:

| Cause | Mutants |
| --- | --- |
| The mutated body stops on no input at all: it returns a wrong value, and what fails is a postcondition or a loop invariant | 244 |
| Some input stops it, and that input was outside the enumeration (cut at `M`, or one element longer than `L`) | 8 |
| Passed over: a precondition that is a `spec fn` (47), a parameter type that is not enumerated (11) | 58 |

So the miss is not in how inputs are chosen. Decision 2 reports stopping checks only, and two thirds of these undecided mutants break no executable check on any input. With a perfect choice of inputs the count is 59 of 361 (16.3%); if every definition passed over were also reached, 117 of 361 (32.4%). Neither is near the line. The bodies of this material guard their indexes with the loop condition and do arithmetic through `checked_*` and `wrapping_*`, written that way to pass the proof gate: a body written to be proved leaves few places where a mutant can stop.

What this closes: the flag, the driver, the step counter and the `run` field are not added to either compiler. Getting inputs from the solver's candidate models instead of from the types is bound by the same ceiling and is not proposed.

What it leaves open is the question this record set aside under "Open, and decided elsewhere": what it means to judge a postcondition on a closed input. A later proposal starts from the table above: among undecided mutants of bodies written to be proved, the common case is a wrong value, not a stop.
