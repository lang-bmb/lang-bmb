# BMB roadmap

This document says what BMB has to become, where it stands, and what comes next. The design is in [`DESIGN.md`](DESIGN.md), the reasons for decisions in [`adr/`](adr/), and the state of each claim in [`CLAIMS.md`](CLAIMS.md).

## Rules

- **A stage closes on a criterion.** The criterion is measurable and the stage closes when the measurement is committed, not on an estimate.
- **Claims are measured before anything is built on them.** A hypothesis that distinguishes BMB gets a minimal experiment first.
- **The proof gate is on from the start.** A feature that cannot be verified does not enter the language.
- **A large investment has a decision gate in front of it.** The action for each outcome is registered before the measurement. A verdict may be carried over to a later measurement once.
- **Benchmarks are committed with a fair baseline and their harness.** Tasks and prompts are frozen before the first run, and first-attempt success is reported without retries.
- **The ecosystem comes last.** Packages and bindings open only after the claims they rest on (proof replaces tests; access goes through tools) are shown by measurement. Official packages and the package manager are built before that as working material for development and measurement, and are not declared usable by others until gate E ([ADR-0156](adr/0156-packages-as-working-material-before-gate-e.md)).

## Mission

> With the same model and the same budget, code an agent writes in BMB has fewer defects than code it writes in Rust with tests, a higher first-attempt success rate than code it writes in a verified language (Verus), a navigation cost that does not grow with the codebase, and the performance of safe Rust.

| Goal | Measure | Target |
| --- | --- | --- |
| G1 Trust in the verdict | Known unfixed soundness violations and false counterexamples | 0 |
| G2 First-attempt correctness | Success rate of writing tasks, specification strength included | ≥ 60%; +10 points over Verus on the ported Verus tasks |
| G3 Specification quality | Share of hidden mutants the written specification rejects | ≥ 90% |
| G4 Navigation at scale | Tokens against file-based tools at 10,000 definitions, at equal accuracy | ≤ 1/3 |
| G5 Proof beats tests | Hidden defect rate and total tokens against Rust with tests | Defects ≤ 1/2; total tokens no more |
| G6 Performance | Run time against safe Rust | Within ±5% |
| G7 Cumulative verification cost | CPU time over a replayed commit history against Rust with test selection and caching | No more, at equal or better defect detection |
| G8 Least test code | Test code needed to pass the same hidden judge | ≤ 1/10 of Rust |
| G9 Least binary size | Stripped size against safe Rust (`panic=abort`) | ≤ 1/10 |

Where each goal stands is in [`CLAIMS.md`](CLAIMS.md). The mission is the target the measurements are held against, not a statement of what is shown: the comparison with Rust with tests on total cost was judged at gate D and not shown.

## The whole sequence

A language that stands as "a proved systems language that agents write" has to pass ten layers. A layer closes only after the one before it, but work on them overlaps.

<!-- state:layers begin (docs/state.json, scripts/docs_state.py write; do not edit by hand) -->
```mermaid
flowchart LR
    L1["1 Language core<br/>done"]
    L2["2 Remaining features<br/>done"]
    L3["3 Runtime and system interface<br/>done"]
    L4["4 Standard library<br/>done"]
    L5["5 Surface decisions, freeze<br/>done"]
    L6["6 Port, front half<br/>done"]
    L7["7 Early fixed point<br/>done"]
    L8["8 Port, back half<br/>full fixed point<br/>done"]
    L9["9 Self-proof<br/>Rust compiler retired"]
    L10["10 Maturity, ecosystem"]
    L1 --> L2
    L2 --> L5
    L3 --> L6
    L4 --> L6
    L5 --> L6
    L6 --> L7
    L7 --> L8
    L8 --> L9
    L9 --> L10
```

| Layer | Content | State |
| --- | --- | --- |
| 1 Language core | Integers, `bool`, functions, contracts, loops, data types, conversions, escape hatches, effects, `Vec` and moves, bytes, generics and traits, owned types and recursion, early exit, bit operations, proof functions, type invariants | Done |
| 2 Remaining features | `String`, `&str`, `char`; method syntax; `f64`; constants; closures | Done |
| 3 Runtime and system interface | Input, files and directories, processes with pipes, arguments and environment, monotonic clock, stack size, I/O errors; no FFI, a closed list of built-ins over libc | Done |
| 4 Standard library | Byte buffers and text, number formatting and parsing, sorted maps and sets, sorting, JSON, interning; all with contracts and proofs | Done (11 units) |
| 5 Surface decisions and freeze | The surface is settled before the port; the Rust compiler stops gaining features | Done (`0.1.0`) |
| 6 Port, front half | Lexer, parser, checker, normal form, identity hash, code generation in BMB. Each component closes when its command output is byte-identical to the Rust compiler's | Done: about 41,000 lines, every definition proved |
| 7 Early fixed point | The Rust compiler builds the port (stage 1); stage 1 builds it again (stage 2); stage 2 builds it again (stage 3); stage 2 IR = stage 3 IR | Done, checked on every commit |
| 8 Port, back half; full fixed point | Proof encoding and the solver connection, map, caches, tools, workspace, MCP, command line. Then the whole chain again with the whole compiler | Done. Every command of the Rust compiler is ported and byte-identical to it. The full chain holds and is checked on every commit: each stage is made by `bmb build` (proof, dropped checks, incremental cache, clang), and stage 1, stage 2 and stage 3 are the same executable, byte for byte (`scripts/bootstrap.py full`). Every job of the gate that asks a compiler passes through stage 2 except the touch audit, whose instrument only the Rust compiler has; that run takes as long as the gate again and is made every night (`scripts/stage2_gate.sh`) |
| 9 Self-proof; retirement | The BMB compiler passes its own proof gate under a bound on unproved area; the Rust compiler is frozen and kept as the seed | Not started |
| 10 Maturity and ecosystem | Specification and conformance tests, stability policy, reproducible builds, more targets, debug information, tools; packages and bindings | Reference and conformance tests exist; the rest waits |
<!-- state:layers end -->

## Decision gates

```mermaid
flowchart LR
    A{{"A Freeze<br/>passed"}} --> B0{{"B0 Port cost<br/>passed"}} --> P3["Port: checker"]
    P3 --> B{{"B Economics<br/>carried to D"}}
    P3 --> C{{"C Early fixed point<br/>passed"}}
    B --> P5["Port: back half"]
    C --> P5
    P5 --> D{{"D Full fixed point<br/>premise not shown"}} --> SP["Self-proof, retirement"] --> E{{"E Ecosystem"}}
```

| Gate | Question | State |
| --- | --- | --- |
| A Freeze | Is the surface settled enough to port the compiler onto it? | Passed. The surface is frozen at `0.1.0` |
| B0 Port cost | Does the measured cost of the first components keep the whole port within the estimate? | Passed. The lexer and parser came to 1.00 times the Rust lines; the whole port was estimated at 66,000 to 75,000 lines. With every command ported it was about 85,000 lines, 1.2 times the Rust compiler's 70,000: above the estimate. Without the candidate surfaces that no measurement chose it is about 80,500 (ADR-0183) |
| B Economics | On a real codebase (the Rust compiler and its BMB port as twins), does an agent understand, refactor and extend BMB at no more cost than Rust with tests? | **Carried over to gate D** ([ADR-0149](adr/0149-gate-b-verdict-carried-over.md)): it cannot be judged yet. Understanding meets its criterion once the BMB side has text search; task replay costs 1.07 to 1.30 times Rust in tokens with text search (one run; the interval contains 1), against 1.9 to 3.7 times without; refactoring was refuted on tokens without text search and has not been measured again. The verdict is made at gate D with the measurements that follow. See [`CLAIMS.md`](CLAIMS.md) |
| C Early fixed point | Does the ported front half build itself to a fixed point, and how fast is it? | Passed. Stage 1 checks its own source in 1.2 to 1.5 s against 1.1 s for the Rust compiler in release mode |
| D Full fixed point | Does the whole compiler build itself byte-identically and pass the whole gate, and do the claims hold at full size? | **Judged** ([ADR-0181](adr/0181-gate-d-the-economic-premise-was-not-shown.md)). The compiler built by itself is the same executable at stage 1, 2 and 3, and the gate's jobs pass through stage 2 (one job cannot run there, layer 8); stage 2 takes 1.1 to 1.3 times the Rust compiler in release mode on its own source. The economic premise was not shown: on the compiler twins at full size, histories of five changes cost 1.65 times Rust's tokens (median of per-task ratios, 95% interval 1.58 to 2.58, two runs of eight tasks) and as many ended unfinished on both sides (12 of 16). Comprehension costs 0.29 times and succeeds more often. The claims are narrowed (below) |
| E Ecosystem | Is the claim the ecosystem rests on shown: changes and merges decided by proof, measured on real material? | After layer 9 |

Registered actions for gate B: if the claim holds, the port goes on as planned. If it is refuted, the back half does not start; the failure is attributed to a layer (language, compiler, tools, harness) and a direction is decided: repair that layer and measure once more, revise the premise, or limit the claims to what was shown. If it cannot be judged, the verdict is carried to gate D once.

Registered actions for gate D ([ADR-0154](adr/0154-gate-d-outcomes-and-the-north-star-measures.md)): three measures judge the economic premise (cumulative verification cost over a replayed history, life-cycle tokens on the compiler twins, concurrent work on one trunk), with a control arm that separates the cost of being unlearned from the cost of the design. If the premise holds, the plan goes on. If it is refuted or cannot be judged, there is no further carry-over: the documents say that it was not shown, the claims are narrowed to what was shown (a higher first-attempt success rate than a verified language, a gate that is not gamed, changes and merges decided by proof), and gate E is judged on the third of these.

The verdict of gate D is the second of these ([ADR-0181](adr/0181-gate-d-the-economic-premise-was-not-shown.md)). What BMB claims after it: a first-attempt success rate at the level of a verified language, a gate that is not gamed, and changes and merges decided by proof. That an agent reaches the same result in BMB at no more total cost than in Rust with tests is not claimed. The cost of writing is accepted by design; what the measurements report is how much of it is recovered elsewhere.

Layer 9 closes on the conditions of [ADR-0153](adr/0153-what-self-proof-means-and-the-oracle-after-retirement.md): every definition proved, the named soundness properties proved (the verdict's discipline, the condition of dropping a check and the reuse of a cached proof are, each as a chain of contracts with the steps between them read. For the cache, [ADR-0162](adr/0162-the-values-of-self-proof-after-the-minimal-experiment.md): a proof or a stored result is given only under a key equal to the one asked, a proof is stored only for a proved verdict, and the text the proof cache's key is the digest of is the solver's version, the memory limit and the query, with no byte more and one reading. That the key is the digest of that text is a contract since [ADR-0178](adr/0178-the-key-of-the-proof-cache-is-the-digest-of-its-text-by-contract.md); that no two keyed texts share a digest is the one assumption named there. That a definition's key covers everything its encoding reads is not a statement a contract makes: it is measured by `bmb verify --audit`), unproved area under its bounds (no escape hatch, and a closed list of trusted steps, nine since ADR-0178, which took one of the ten of [ADR-0163](adr/0163-the-steps-read-after-the-cache-was-proved.md) off; the gate holds the bound and the places a text check can find, `scripts/trusted_steps.py`), frozen expected outputs in place of the Rust compiler as oracle, the soundness fuzzers running against the binary, and the chain of releases reproduced from the seed. Theorems about what a function computes are not among these conditions ([ADR-0180](adr/0180-functional-theorems-wait-for-the-specification-side.md)): one was proved and its cost measured (the escape of a cache line reads back: 3.2 times the lines of its bodies, 61 times the solver resource of their safety proof), and the measurement is repeated when the specification side can carry such a theorem more cheaply.

## Horizons

The design is held against a long-run picture ([ADR-0155](adr/0155-the-anchor-and-the-roads-kept-open.md)). Each horizon opens only when the one before it has met its criterion.

| Horizon | What it is | State |
| --- | --- | --- |
| H1 One proved program | An agent writes and changes one program under the proof gate; the compiler builds and proves itself | This roadmap, up to layer 9 |
| H2 Change decided by proof | Several agents change one codebase without branches; merges and compatibility are decided by proof; a package's interface is its contracts | Hypothesis. The relations are decided deterministically today; not measured with a model |
| H3 Change while running | A replacement that keeps its contract is applied without a restart; proved implementations of one contract compete | Hypothesis |
| H4 Systems | Contracts between systems, deployment and configuration as programs, effects that cannot be undone, authority | Hypothesis |

## Now

1. **After gate D.** The verdict is made ([ADR-0181](adr/0181-gate-d-the-economic-premise-was-not-shown.md)). What follows it: the cause of the writing cost is separated by layer (language, compiler, tools, harness) on a few diagnosed sessions; the specification side of the surface is measured on one prototype (a proof function using what a contract says of a result symbol); and the claim that an agent writes less as the codebase grows, because what it needs is found by contract, is registered with its line of refutation before anything is counted.
2. **Finish the repository split.** The benchmarks, their harnesses, frozen sets and result rows are in [`bmb-bench`](https://github.com/lang-bmb/bmb-bench), which checks itself against a checkout of this repository. The programs the compiler's own tests read stay here as `tests/corpus`. Still to move: the measurement reports, in English.
3. **Build the first official packages.** Programs needed for development and measurement are built as real packages in [`bmb-packages`](https://github.com/lang-bmb/bmb-packages), ported from existing libraries with their tests as the judge, together with a tool that rewrites Rust source toward BMB and the package manager [`gotgan`](https://github.com/lang-bmb/gotgan) ([ADR-0156](adr/0156-packages-as-working-material-before-gate-e.md)). A decision record ([ADR-0193](adr/0193-the-official-packages-are-headed-for-callers-in-the-languages-models-already-write.md)) says where this work is headed: the essential small libraries, proved here and called from the languages models already write. It builds nothing and leaves gate E as it is.

Open work beside these: the remaining gap between the compiler built by itself and the Rust compiler (1.1 to 1.3 times), the time of the full chain in the gate (two builds of the whole port through the proof gate, six to seven minutes each alone), insertion cost of the standard library's sorted maps, the cost every command pays to compute the keys of the whole program whatever changed, a specification that can name the result of a pure executable function. Closed as measured: a bounded run that reports the input on which an undecided definition stops ([ADR-0194](adr/0194-a-bounded-run-reports-the-input-on-which-an-undecided-definition-stops.md), Rejected: 51 of 361 undecided mutants against a line of 80%). What it leaves open is how to judge a postcondition on a closed input.

## Later

- Reproducible builds, a second target (aarch64), DWARF line information.
- A release procedure: version tags, binaries, a change log.
- A documentation generator from the map; a runner for the test area the compiler reports as not covered by proof.
- The decision on opening packages and bindings (gate E).
