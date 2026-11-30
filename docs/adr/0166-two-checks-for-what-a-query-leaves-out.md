# ADR-0166: Two checks for what a query leaves out and what a key holds

- Status: Accepted
- Date: 2026-11-30
- Related: ADR-0164 (a query holds what it reads), ADR-0165 (the key holds the leaves a spec fn takes), ADR-0032 (the proof key), ADR-0113 (the gate), DESIGN.md §8.1

## Context

- ADR-0164 made queries smaller by leaving things out. Its first form proved a false postcondition (a trait's spec method lost its parameters), and what caught it was one seed of one fuzzer.
- The same change left the proof key behind (ADR-0165): a reused proof that the changed program does not have. Nothing caught it; it was found by reading.
- Both are of one kind: an invariant between two ways of computing something (narrowed and whole queries; the key and the query it stands for) that no check looked at directly. More changes of this kind are planned (decision 3 of ADR-0164 narrows the key's type rows).

## Decision

1. **Whole queries stay available.** `bmb verify --whole-queries` writes each query with every local constant and every parameter of a spec fn. Its queries carry a mark in their head, so the caches of the two ways are apart.
2. **Verdict equivalence (`scripts/query_equiv.py`).** Each program is proved both ways and the diagnostics are compared place by place.
   - A counterexample of the whole query where the narrowed one proves fails the check, always.
   - Any other difference (one way decides what the other does not; a whole query proved from facts of an input the obligation does not read) is compared with a recorded list.
   - In the gate: the passing and failing corpus, the seeds and the library. Nightly: the programs the soundness fuzzers made in that run, every body mutation `bmb mutate` makes of the library and the passing corpus, and the compiler written in BMB.
3. **Key audit (`scripts/key_audit.py`).** Each program is proved into a cache, edited one place at a time, and each edit is proved with `--audit` over a copy of that cache. The edits are of what a definition reads of other items: inside spec fn bodies (a parameter, a field, a literal, a comparison, a connective), the order of a struct's fields, a literal in an `ensures`. A difference the audit reports fails the check.
4. **A change that narrows a query or a key adds its edit.** The change is not kept until the check that would have caught its mistake holds the kind of edit it is about.

## Rationale

- **Where the power is.** A program that proves says little about narrowing: both ways prove it. A false claim tells the two apart, so the equivalence check draws on the failing corpus, the fuzzers and body mutations. For the key, only an edit of the thing the key missed tells, so the audit draws on edits, not on programs.
- **Alternatives.** More fuzzer seeds: cheap, and still chance. A proof of the encoder: the principled answer, out of reach now. A second solver does not see either defect (both solvers get the same wrong query).
- **What is given up.** Gate time (about two minutes of CPU for the equivalence check and thirteen for the key audit, beside the other jobs), nightly time, and one more flag of `verify` that both compilers carry.
- **Limits.** The equivalence check sees a wrong narrowing only where some program in its inputs makes a false claim the narrowing proves. The key audit sees a missed read only for the kinds of edit it makes.

## Measured

- **Equivalence, gate groups.** 227 programs, 1,848 definitions: no difference.
- **Equivalence, the compiler written in BMB.** 3,565 definitions: no difference.
- **Equivalence, fuzzer programs.** 60 programs, 743 definitions: 2 differences, none a refutation (one obligation each way that one way decides and the other leaves undecided).
- **Equivalence, body mutations.** 2,976 mutants: 11 differences, none a refutation. Four are counterexamples the whole query finds where the narrowed one is undecided, four the reverse, two are proofs only the whole query reaches, and one is a proof only the narrowed query reaches (the whole one undecided).
- **The check sees the defect it is for.** With the projection of a trait's spec method put back as it first was (a mutant of the gate's power rules), the check reports a refutation.
- **Key audit.** 225 files, 1,188 edits that check: no difference. On the compiler before ADR-0165 the audit reports the difference on both programs that showed the defect.
