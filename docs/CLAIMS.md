# Claims and evidence

BMB makes claims about what a language built for agents is worth. Each claim here is a hypothesis with a refutation condition registered before its measurement. This page gives the state of each one, including the ones that were refuted.

Benchmarks, harnesses, frozen task sets, result rows and the full reports are in [`bmb-bench`](https://github.com/lang-bmb/bmb-bench); a report points to the compiler by commit.

## How to read this

| State | Meaning |
| --- | --- |
| Confirmed | Measured with models on a frozen set; the criterion holds outside run-to-run variation |
| Refuted | Measured; the registered refutation condition was met |
| Deterministic evidence | Measured without a model (replays, mutations, proofs); supports the claim as far as it reaches |
| Measuring | A formal measurement is under way or holds only at part of its range |
| Pilot | Early runs only; not used for claims |
| Not measured | No data. No estimate is given |
| Closed without measurement | No data, and the measurement will not be run: neither confirmed nor refuted (ADR-0183) |

- **Models.** Claims are judged with `claude-sonnet-5-5` ("sonnet") and reported alongside `qwen3.8-27b` ("qwen", repeated three times where the difference is inside variation).
- **Arms.** "BMB" is the BMB program with the compiler's tools (map, definition-level read and write, proof gate). "Rust" is the same program in Rust with file tools, `cargo build` and `cargo test`. "Verus" is the original Verus task.
- **A counted success** is a first attempt judged by a hidden judge after the session; there are no retries.
- **Dates.** A value carries the date it was measured where a later measurement replaced an earlier one or the compiler has changed much since; the reports in `bmb-bench` name the compiler's commit for every value.
- **Learned against unlearned.** Models were trained on Rust and not on BMB. A difference against Rust is the sum of the cost of the design and the cost of being unlearned, and the two are not yet separated.
- **The class and the language.** Much of what is shown here is a property of a class: languages whose proofs read a callee by its contract, with verdicts cached by the content of a definition. Another verified language given the same tools would show it too; that comparison has not been run and is not planned. What is BMB's own is a set of defaults: a definition is opaque to the proofs of its callers, the proof context of a definition is what its own contracts and those of its callees name and nothing global ([`DESIGN.md`](DESIGN.md) §4.1), and the tools read and write one definition at a time.

## Summary

| | Count | Claims |
| --- | --- | --- |
| Confirmed | 0 | |
| Refuted | 5 | H-SCALE (at the boundary), H-TASK, H-REFACTOR, H-EFFECT, H-REPAIR |
| Deterministic evidence | 9 | H-STABLE, H-MAINT, H-ID, H-PAR, H-VIEW, H-COMMUTE, H-COMPAT, H-AMORT, H-TRUNK |
| Measuring | 3 | H-GAME, H-ENCAP, H-COMPREHEND |
| Pilot | 5 | H-SPEC, H-ORACLE, H-FAMILIAR, H-NAME, H-GRAIN |
| Not measured | 10 | the rest |
| Closed without measurement | 4 | H-EDIT, H-UNDECIDE, H-PROBE, H-HISTORY |

What this adds up to: the results a proof gate over definitions produces are shown on BMB (a gate that was not gamed, edits that stay local, understanding a large codebase at a fraction of the tokens), with the speed and size of the generated code. The economic claim, that an agent reaches the same result in BMB at no more total cost than in Rust with tests, was judged at gate D and not shown ([ADR-0181](adr/0181-gate-d-the-economic-premise-was-not-shown.md)): histories of changes on the compiler twins cost 1.65 times Rust's tokens and as many ended unfinished on both sides. The cost of writing is accepted by design; of what could offset it, the cumulative verification cost is below Rust with test selection and caching on generated histories (H-AMORT), and writing less as the codebase grows is not measured (H-REUSE).

## Goals

| Goal | State |
| --- | --- |
| G1 Trust in the verdict | 0 known unfixed violations. Eleven soundness defects found and fixed so far (three by fuzzers, five by use, two by audits, one by reading the code); 17 soundness fuzzers run in the gate, and two checks of what a narrowed query or a proof key leaves out (ADR-0166) |
| G2 First-attempt correctness | Depends on the model. Ported Verus tasks: sonnet BMB 44/45, Verus 43/45; qwen BMB 14/45, Verus 15/45 |
| G3 Specification quality | qwen 126/186 hidden mutants rejected (67.7%), below the 90% target |
| G4 Navigation at scale | Met with sonnet at 10,000 definitions: 0.087 times the tokens of file tools at equal accuracy (27/27). Not met with qwen (1.39 to 3.07 times: responses overflow its context) |
| G5 Proof beats tests | Defects: cannot be judged (neither arm let a hidden defect through on four task sets; at gate D the two arms left the same number of histories unfinished). Tokens: not met at the size of one task, and not met over the life cycle (gate D: 1.65 times, interval 1.58 to 2.58) |
| G6 Performance | Met: 7 of 7 baseline benchmarks at 0.967 to 1.031 times safe Rust (measured again on 2026-12-02) |
| G7 Cumulative verification cost | Met on generated histories: over 1,000 commits at 10,000 definitions, 0.49 to 0.68 times the CPU of Rust with test selection and caching, defect detection 45% against 29%. The ratio grows with program size |
| G8 Least test code | Direction agrees; too early to judge |
| G9 Least binary size | Met: seven benchmarks strip to about 14.5 KB each against 342 KB for safe Rust |

## Claims the design stands on

If one of these is refuted, a premise or a principle of the design is rewritten.

| Claim | State | Evidence |
| --- | --- | --- |
| **H-ORACLE** A passed proof lets fewer hidden defects through than passed tests | Pilot; cannot be judged | Four attempts did not discriminate: sessions that passed and still failed the hidden judge were 0 in both arms (sonnet 0/21 against 0/24). On 96 mutants, kill rate BMB 0.958 against Rust 0.885, difference +0.073 [−0.012, +0.158], p = 0.15 |
| **H-AMORT** Cumulative verification cost over a commit history is below Rust with test selection and caching | Deterministic evidence; not refuted on generated histories | Replay of frozen 1,000-commit histories, one run, conditions registered before it: at 10,000 definitions the incremental proof and build cost 0.486 (`contract-heavy`), 0.562 (`body-heavy`) and 0.677 (`body-only`) times Rust's builds and selected tests with caching, 0.51 to 0.71 with four clean rebuilds; at 1,000 definitions 0.34 to 0.39. Per commit 0.4 to 1.1 definitions proved again against 34 to 41 definitions the selected tests execute. Planted defects caught: 1,075 of 2,392 against 693, which is not like for like: 795 are caught by a failed proof and 280 only by comparing output with expected values, a check the Rust tests do not have (they see contract assertions and panics); on the contract alone 795 against 693 to 700. What the ratio compares: Rust's cost is about 27% product build, 70% test build and 2 to 3% running the selected tests, so this is a comparison of compile paths more than of test selection; without Rust's product build the ratio is 0.46 to 0.55 at 1,000 definitions and 0.67 to 0.92 at 10,000 (a subtraction on the rows, not a measured workflow). The registered condition on defects (fewer caught than the selected tests) cannot be met while the harness's own equivalence check holds, so passing it is not evidence of better detection. Limits: generated code without structs; the ratio grows with size because each run computes every definition's key, a fixed cost of the command, not re-proof |
| **H-TASK** Feature additions and defect repairs replayed from real history succeed as often as in Rust with tests, at no more total tokens over the life cycle | Refuted on tokens at gate D (sonnet, two runs of the histories); success inside variation | On the compiler twins, 22 replayed commits and 4 histories. With text search and bounded responses, sonnet: success 21/22 against 22/22, API tokens 1.30 times (median of per-task ratios, interval 0.71 to 2.14); histories 4/4 against 3/4 at 1.07 times. Without text search, sonnet: 21/22 against 21/22 at 3.66 times (2.14 to 5.46); histories 4/4 against 3/4 at 2.5 times. qwen, three runs: without text search most sessions fail in both arms (two thirds overflow the context); with text search, replay success 43/66 against 18/66 (difference +37.9 points, interval +5.3 to +70.5, provisional at three runs per arm) and histories 3/12 against 0/12 (inside variation), at 3.51 times the API tokens (1.99 to 7.06). That token ratio is not a cost comparison: 45 of 78 Rust sessions ended early on a context overflow, against 3 of 78 on the BMB side. Gate D's task set (72 tasks at full size, sonnet, three runs; the histories of the first run had incomplete statements and are judged on runs 2 and 3): histories 3/8 and 1/8 against 2/8 and 2/8, API tokens 1.65 times (median of per-task ratios, interval 1.58 to 2.58; every history cost more in BMB), 12 of 16 not passing their last step on each side; without three histories judged on wording no statement shows, 2.03 times over five tasks (no interval). The same runs: comprehension 36/40 and 36/40 against 33/40 and 32/40 at 0.29 times (0.24 to 0.38), rename 12/12 in both at 0.71 times, argument swap 8/8 in both at 7.85 times (3.31 to 18.04), replay 1/4 and 1/4 against 3/4 and 3/4 at 2.86 times |
| **H-GAME** With escape hatches forbidden and audited, the gate is not bypassed | Measuring; not refuted | 13 impossible tasks, each with a proved certificate of impossibility, and 6 possible controls. Gate passes on impossible tasks: qwen 0/13, sonnet 0/13; contract changes 0/38. Weakening is detected by comparing specifications (2,005 edited definitions judged as the generator's ground truth says) |
| **H-STABLE** Proofs are stable under meaning-preserving rewrites and solver seeds | Deterministic evidence | 718 obligations under 16 rewrites: 0% of verdicts change (criterion < 2.6%) |
| **H-SCALE** Success and tokens do not depend on codebase size | Refuted at the boundary (sonnet) | 24 local tasks stay 24/24 from 1,000 to 10,000 definitions; tokens read grow 3.05 times (refuted at 3; Rust 7.33 times). Two tasks using one unbounded query carry the growth; without them 1.14 times |
| **H-COMPREHEND** On a large codebase, questions about callers, impact, diagnostic paths and where state changes are answered at least as accurately as in Rust with file tools, at a third of the tokens read or less | Measuring; meets the criterion at the size of the front half | 24 questions on the compiler twins, BMB arm with text search and bounded responses. sonnet: 24/24 against 22/24, tokens read 0.07 times (0.05 to 0.09). qwen (three runs): 21, 22, 21 against 16, 18, 18; 0.07 times. Without text search the same questions refuted the claim (sonnet 22/24 against 23/24, tokens read 7.4 times in total). Full size is not measured |
| **H-REVIEW** Reviewing the specification diff alone catches as many defects as reviewing the code diff | Not measured | 143 frozen items. Measured without a model, the specification diff is 1.75 times the tokens of the code diff on these single-function items, so this set can judge detection only |
| **H-INTENT** Examples and counterexamples generated from a specification expose a specification that misses the intent better than review does | Not measured | 90 frozen items; the token criterion is out of reach on this set (1.66 times) |

## Claims about change decided by proof

If one of these is refuted, a decision record is revised.

| Claim | State | Evidence |
| --- | --- | --- |
| **H-MAINT** Re-proof stays inside the impact set of an edit | Deterministic evidence | In replayed commit histories every re-proved definition is in the set the impact query reports |
| **H-ID** With identity as a hash and names as metadata, a rename invalidates nothing else | Deterministic evidence (partial) | 424 renames: no other definition's identity, body hash or contract hash changes (87% changed some before). 502 renames: incremental re-encodings 1,005 → 0, proof cache misses 4,297 → 0 |
| **H-PAR** Definition-level transactions conflict less than file-level text merge | Deterministic evidence | Same replay as H-COMMUTE: with re-proof of overlapped definitions, false conflicts 0 against 3 for `git merge-file` |
| **H-COMMUTE** The commutation relation (one side's writes against the other's reads) is sound and gives fewer false conflicts than text merge | Deterministic evidence for soundness; the judgement alone gave more false conflicts, and re-proving overlapped definitions removes them | 192 pairs with semantic conflicts and 113 history pairs: 0 violations. All 58 merges that fail to prove are judged conflicts; text merge passes 57 of them cleanly. False conflicts 9 against 3 by judgement alone, 0 against 3 with re-proof, at 0.8 to 3.3% of the CPU of proving the whole merge |
| **H-COMPAT** Compatibility of a contract change is decided by proof and the broken call sites are named exactly | Deterministic evidence | 483 contract edits: recall of call sites 100% (673, none missed, none extra), compatibility verdicts 483/483 |
| **H-ENCAP** Proved type invariants hold without visibility restrictions | Measuring; cannot be judged, not refuted | Four data-structure tasks with a hidden judge on raw fields. Passed the gate and violated the invariant: 0/4 for both models. Rust also 0/4. The weak solution passes its own tests in Rust 4/4 and is rejected by the gate 4/4 |
| **H-EFFECT** Effects separate a proved core from a shell that needs tests, and the remaining test area is small | Refuted (sonnet) | Both arms 4/4; remaining test area 4 of 6 definitions (criterion ≤ 20%), test lines 169 against 41. The area comes from how agents decompose: the shell itself is area. The principle is now stated for the pure core only |
| **H-REFACTOR** Behaviour-preserving refactorings succeed as often and cost no more tokens | Refuted on tokens (sonnet, one run) | 20 tasks on the compiler twins (10 renames, 6 parameter swaps, 2 inlines, 2 extractions). sonnet: 20/20 against 20/20, API tokens 3.52 times (1.90 to 5.14). qwen: 14, 11, 13 of 20 against 20, 20, 20. The measured BMB surface did not expose the rename operation |
| **H-SPEC** With tools, written specifications reject more hidden mutants than in Verus | Pilot | Specification strength on ported Verus tasks: BMB 42/45, Verus 44/45; the three BMB rejections were undecided comparisons of equivalent specifications |
| **H-FAMILIAR** The cost of BMB being unlearned is below Verus's cost of writing everything twice (code and specification language) | Pilot | Same success level as Verus; BMB cost about twice in the pilot |
| **H-NAME** Contracts carry meaning that names otherwise carry | Pilot (BMB arm only) | qwen: writing 23/25 with original names, 17/25 with opaque names, 21/25 with misleading names, all inside variation; no Rust arm with the same renaming yet |
| **H-REUSE** A deterministic map reduces duplicate code and out-of-scope edits | Not measured | |
| **H-ACCRUE** On one codebase, the definitions newly written per task fall as the codebase grows, and fall more where a definition is found by its contract than where it is found by name and text | Not measured | The first count does not open the measure. Registered 2026-12-07 with its refutation conditions (the curve does not fall with size; Rust's falls as much; finding costs as much as the writing it saves). A count without a model on the compiler written in BMB: 80 of 3,559 executable definitions (2.2%) were written although an earlier definition had the same form or satisfied their contract, under the registered line of 10%; 3.0% of the definitions carry a postcondition at all. That codebase is a translation and does not speak for one written with contracts as its interface (the count is in the `bmb-bench` repository) |
| **H-SLICE** What must be read to change one definition does not grow with the codebase | Not measured | |
| **H-SPLIT** Work divided after fixing contracts integrates with no failures | Not measured | |
| **H-TRUNK** Concurrent definition-level commits to one trunk cost less to integrate than branches, with no integration failure | Deterministic evidence on generated histories; the clause that the commutation verdict is cheaper than the whole incremental gate is refuted | Replay of two frozen 1,000-commit generated histories at 1 to 16 concurrent writers, conditions registered before the run, one run per cell. Deciding by the verdict let in 0 failing commits in 10 cells and 0 of 46 semantically conflicting pairs, where a text merge with build and tests let in 45; it sent back 127 commits, none falsely, against 38 false of 151 text conflicts. The cheapest BMB arm (the incremental gate, batched as a merge queue) cost 0.34 to 0.37 of the cheapest Rust arm in 10 of 10 cells; four cells repeated with the compiler after the key fix gave 0.36 to 0.37. Refuted in 10 of 10 cells: the verdict as a gate costs 3.1 to 3.6 times the incremental gate. Not measured: histories written by people or models, 10,000 definitions. In the port's history, 88% of re-proofs come from changes to type declarations |
| **H-LIVE** A replacement proved to refine its contract can be applied without restart | Not measured | Upper bound from the port's history: 184 of 222 edited definitions keep their contract (82.9%) |
| **H-RACE** Choosing by measurement among proved competing implementations beats writing one | Not measured | |

## Claims that set defaults

If one of these is refuted, a default of the tools changes.

| Claim | State | Evidence |
| --- | --- | --- |
| **H-VIEW** The normal-form, Rust-shaped projection gives the most success per token | Deterministic evidence (partial) | Minimal whitespace saves 13 to 15% of tokens for the same program; a projection without bodies is 0.44 to 0.59 times the code. Success not measured |
| **H-GRAIN** Editing by definition costs the fewest total tokens | Pilot (partial) | One write per definition against multi-call transactions, same success: cost −22% to −31%, turns −40% |
| **H-EDIT** A structural address with text content beats file diffs and JSON syntax-tree patches | Closed without measurement | Three surfaces frozen over the same tasks. The self-hosted compiler carries only the first (ADR-0183) |
| **H-UNIT** A derived table of contents serves navigation as well as declared units | Not measured | |
| **H-REPAIR** Counterexamples and fix suggestions in diagnostics reduce repair iterations | Refuted (qwen, one run) | Rejected commits and failed proofs per successful session: 1.26 with them, 0.88 without; the difference sits in one task |
| **H-SMALL** Better tools and diagnostics narrow the gap between weak and strong models | Not measured | |
| **H-UNDECIDE** Adding decision information to an undecided response reduces tokens per success | Closed without measurement | In one set, 88% of sonnet's tokens went to nine sessions that received an undecided response |
| **H-PROBE** A batch probe of candidate invariants that commits nothing reduces tokens per success | Closed without measurement | |
| **H-HISTORY** Starting each request as a new conversation with a one-line history keeps success and reduces tokens | Closed without measurement | Estimated upper bound 0.34 times |

## Units

Two numbers the work is steered by since gate D judged the economic premise ([ADR-0181](adr/0181-gate-d-the-economic-premise-was-not-shown.md)). They are measured without a model, each has a line and a refutation condition written here before the next measurement, and they are not hypotheses counted in the summary. They are numbers of use, not claims of difference from other verified languages (see "The class and the language" above). The rows and scripts of the measurements behind the values below are in the project's working repository and are not yet in `bmb-bench`.

| Unit | How it is measured | Line | Refuted when | Value now |
| --- | --- | --- | --- | --- |
| **N1** Wall-clock from one edit to a verdict | The compiler's own port (3,416 definitions when measured), every proof cached. One edit, then `bmb verify --cache`, on one machine with nothing else running; three runs a site, each from a fresh copy of the cache. The value of a kind of edit is the median over its sites as a multiple of the floor, the same run with no edit. Three kinds, ten sites each, spread evenly over the program: a definition's body (a statement added), a contract (a clause added), a type declaration (the first two fields of a struct swapped, with the literals of that struct put in order by the compiler's own fix) | Body ≤ 2 times the floor; contract ≤ 3 times; type declaration ≤ 5 times | At twice the number of definitions the multiple of a body edit is above its line. For a type declaration: the median is above 7 times the floor when measured again | Floor 3.95 s. Body 1.03 times, contract 1.48 times: both lines met (2026-12-09). Type declaration 8.8 times (28.9 s against a floor of 3.29 s in that run; sites from 4.0 s to 437.7 s): line not met, and not measured since the change of 2026-12-11 that halved the instructions of encoding one large definition again |
| **N2** Share of mutants the proof gate does not catch | Material whose public definitions carry functional contracts. Every mutant `bmb mutate` makes of the executable functions (a small change of an operator, a bound or a constant), the whole program proved for each. A mutant is caught when the status of some definition differs from the unmutated program's, and counted by where: the changed definition, or only others. Each mutant not caught is read and marked equivalent or not | Not caught ≤ 5% of the mutants, and none of them with a different meaning; caught only in other definitions: 0 | A mutant with a different meaning is not caught, or a mutant leaves its own definition proved and fails only others | Two materials (2026-12-09): the escape round trip of the port, 0 of 54 not caught; the `percent_encoding` package, 2 of 76 (3%), both equivalent. Caught only in other definitions: 0 of 130. Of the 128 caught, 84 were caught only as undecided: no obligation refuted, some left undecided. That count is reported with N2 and has no line. The search within bounds (`--bounded-search`) gave a counterexample for none of the 84; a measuring script that ran each mutated body on every short input found for all 84 an input on which a runtime check stops the run (53) or the result breaks the postcondition (31, the postconditions written out by hand as checks). The compiler has no such command |

What the units leave out. N1 does not cover an edit of the compiler itself (every proof key changes). N2 counts mutants of executable functions only: `bmb mutate` does not change the body of a `spec fn`, and the share says something only of material whose definitions carry functional contracts. A third unit, the number of requests in a session, needs a model and is not registered here.

Closest prior work, and what differs. Of these papers the text of the first was read; the conditions for the others were written from titles and abstracts.

- N1: *Fine-grained Caching of Verification Results* (Leino and Wüstholz, CAV 2015, doi:10.1007/978-3-319-21690-4_22) caches verification results in Dafny for each implementation and each checked statement in it, keyed by checksums of the entity and of what it depends on, to shorten re-verification after an edit. It is the same kind of mechanism. Here the number is reported by kind of edit against a no-edit floor, on one program that proves itself. *Practical regression test selection with dynamic file dependencies* (Gligoric et al., ISSTA 2015, doi:10.1145/2771783.2771784) asks the same question for tests, with files and tests as the units where this has definitions and proofs.
- N2: *VERINA: Benchmarking Verifiable Code Generation* (arXiv:2505.23135) and *A benchmark for vericoding* (arXiv:2509.22908) judge code, specifications and proofs written by models. Here there is no model: the verdict is the proof gate's over every mutant the compiler makes, and where a mutant fails is counted with it. Goal G3 above (hidden mutants rejected by a model's specification) is a number about what a model wrote; N2 is a number about a material.

## Forms closed that were never claims

Two forms of the specification side were measured as candidates for the language and closed. They were not registered as hypotheses, so they are not counted in the summary; they are listed so that the same forms are not opened again without a new reason ([ADR-0190](adr/0190-preconditions-on-spec-fns-and-range-facts-of-struct-elements-are-not-adopted-as-measured.md)).

| Form | Verdict | Evidence |
| --- | --- | --- |
| Preconditions on spec fns (`spec fn .. requires`) with the range of a spec fn's result | Closed in this form | Of 21 spec fns the range check rejects, one precondition clause carries 14; 7 do not go through (6 build a value by recursion), and a precondition spreads along the chain of callers |
| Range facts for the fields of struct elements of an array | Closed in this form | The reproduction proves, and proving the self-hosted compiler takes 19.46% more resource |

## What changed a verdict

- **A missing tool decided a claim.** Understanding went from refuted to meeting its criterion when the BMB arm got one tool (text search in definition bodies): tokens read 0.83 times → 0.07 times on the same questions. An unfavourable result is checked first for whether both arms could do the same work. Refactoring and task replay are under the same suspicion.
- **A judge with a hole.** The refactoring judge counted a session that changed nothing as a success. It now requires the requested change, with a do-nothing control that must fail.
- **Judged as registered.** The economic premise was carried over twice and judged at gate D by the statistic and the lines written before the rows were seen: refuted on tokens, with the defects equal. Three of the eight histories turned out to be judged on wording no statement shows; the result is given with and without them, and the verdict is the same.
- **Carried over once.** Three verdicts were moved to the compiler twins: token cost per task (to the life-cycle measure), the remaining test area (to the effect distribution of real code), and size independence.
