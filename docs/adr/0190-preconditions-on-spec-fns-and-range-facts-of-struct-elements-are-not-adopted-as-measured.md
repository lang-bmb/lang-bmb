# ADR-0190: Preconditions on spec fns and range facts of struct elements are not adopted in the forms measured

- Status: Rejected (the maintainer closed both forms on 2026-12-08, on the measurements below)
- Date: 2026-12-08
- Related: ADR-0022 (the arguments of a spec fn), ADR-0027 (structs as leaves), ADR-0164, ADR-0187 (what remains is the specification side)

## Context

Two changes were proposed while the specification side was looked at after ADR-0187. Each was written down with its line before it was measured, on a prototype of the Rust compiler that is not in this repository. Neither is adopted in the form measured; this record keeps what was measured, so that a later proposal starts from it.

## What was proposed and measured

### A. `spec fn .. requires P`, with the result of a spec fn in its declared type

- **The form.** A spec fn may state a precondition. Where it is defined, "the arguments in their types and the precondition give a result in the declared type" is proved; where it is applied outside a quantifier, the same statement is taken as a fact. No obligation at the application (an application outside the precondition gets no fact; it is not rejected).
- **The hypothesis.** The 21 spec fns of the standard library and the official packages whose results are not provably in their declared type all pass once a precondition of one clause is written on each. Refuted at three or more that a precondition does not help; and at one proof of the compiler written in BMB lost with the fact switched on.

| Line | Measured | Verdict |
| --- | --- | --- |
| All 21 pass with one clause | 14 pass, 7 do not | Refuted |
| No proof of the compiler written in BMB lost | 1 lost, and 2 of its spec fns are rejected | Refuted |
| Its resource within +5% | +0.22% | Met |

- Six of the seven are one shape: a spec fn that builds a value by recursion (a decimal reader, a position). "The inner result is in its type" is too weak an induction hypothesis for "ten times it plus a digit is in its type": what is needed is a fact about the size of the result, which is a contract on the result, not a precondition.
- A precondition spreads: seven more spec fns, callers of the 21, had to state one to keep their own results in type.
- Two of the 14 pass by writing the conclusion as the precondition.
- The standard library's resource rose by 19.6% with the fact switched on (not a line).

### B. Range facts for the field arrays of a struct element

- **The form.** An array, `Vec` or slice of structs is one array per field. For a parameter or a declared local, each integer field array gets "every element is in its type's range", quantified, as an array of integers has.
- **The reason.** A specification that passes an element straight to a spec fn (`p(c.items[i])`) does not prove where the same element read into a local first does: the element's range is assumed only where executable code reads it.

| Line | Measured | Verdict |
| --- | --- | --- |
| The reproduction proves | It does | Met |
| No proof of the compiler written in BMB lost | 3,409 of 3,409 | Met |
| Its resource: within +2% adopt, above +5% do not | +19.46% (931 definitions changed, nearly all upward) | Not adopted |

## Decision

1. **Neither form is adopted.** A spec fn takes no `requires`, and its application gives no fact about the range of its result; the field arrays of a struct element carry no quantified range fact.
2. **What a program does today stays**: a specification that needs an element's range reads the element into a local (`let e = c.items[i];`) and names the local, which proves in the reproduction.

## Rationale

- Both were judged by lines written before the measurement, and both failed one: A on what it was for, B on cost.
- A's failure is not a matter of which preconditions were chosen: the recursive shape fails for any precondition.

## Open

- A contract on a spec fn's result (`ensures`, proved where it is defined) covers the recursive shape A did not. It is the mechanism a result symbol's contract already uses (ADR-0177), and is measured after ghost values, if at all.
- A narrower form of B, the range of the one element a specification reads and no quantifier, was not measured.
- A was measured without an obligation at the application, without quantified applications and without generic spec fns; B on the compiler written in BMB alone. One prototype each, one author.
