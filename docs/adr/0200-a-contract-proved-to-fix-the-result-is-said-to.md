# ADR-0200: A contract proved to fix the result is said to

- Status: Accepted
- Date: 2026-12-27
- Related: ADR-0096 (what a proof sees of a definition's callees), ADR-0126 and ADR-0131 (the limits of the advisory queries), W0918

## Context

- `bmb verify` says that every body satisfies its contract. It does not say how much the contract asks. On ported packages, single changes to a body that change what it does were all rejected where the contract fixes the result, and were accepted in large part (70%) where there is no `ensures`. Both read as "verified".
- W0918 already asks whether two results can satisfy one contract for one input, on request. It looked only at functions that return a scalar or a struct and take no `&mut`, and reported only the answer "two".

## Decision

1. **The question covers everything a call gives back**: the value returned and the new value behind each `&mut` parameter. Two arrays differ in their length or in an element within it.
2. **The summary row of `bmb lint --select W0918` lists the functions that give something back** in the member `det`: `fixed` (two different results were refuted), `open` (not refuted: two were found, or the solver did not decide) and `none` (no `ensures`).
3. **A spec fn seen by name only does not stop the question.** If no two results are possible whatever it means, the contract fixes the result. If two are possible, the answer stays undecided, since they may be only that symbol's.
4. **No verdict changes.** The answer is information; W0918 still runs only when `--select` names it.

## Rationale

| Option | Verdict |
| --- | --- |
| **One claim, "proved to fix the result", and the rest left open (accepted)** | It is sound: the solver refuted every second result. On seven packages it holds of 124 of 224 functions, and all of the 833 changes counted in the functions it holds of (three packages) were rejected by the proof |
| Four classes, with "says only part" told apart from "undecided" | Measured first, with a bound set in advance: "undecided" had to stay below one third. It was 36%. Contracts that speak of a buffer through a view need an induction, or do leave its representation free |
| Count the clauses, or read their form | A clause can be long and say little; the form does not tell |

- **"Fixed" is not "right".** A contract that fixes a wrong answer is fixed. **"Open" is not "weak"**: in a package whose readers are all specified, the functions left open let no counted change through either.

## Consequences

- W0918 reports more: functions with a `&mut` parameter, arrays and vectors.
- The queries cost what the other advisory queries cost, and only on request.
- How to revert: drop `det` and the two cases of `differ`; nothing else reads them in the compiler.
