# ADR-0181: Gate D: the economic premise was not shown, and the claims are narrowed

- Status: Accepted (the verdict confirmed by the maintainer on 2026-12-07)
- Date: 2026-12-07
- Related: DESIGN.md §2 (premise E3), ADR-0102 (the E3 criterion), ADR-0112 (judgement rule), ADR-0149 (gate B carried over), ADR-0154 (the outcomes of gate D; this record applies its decisions 3 and 4), [`../CLAIMS.md`](../CLAIMS.md), [`../ROADMAP.md`](../ROADMAP.md)

## Context

- Gate D judges premise E3 by the life-cycle token ratio G5-L and the defects that escape (ADR-0102 decision 2): E3 holds when the ratio is at most 1, or within 2 with the escaped defects of BMB at most half of Rust's. The outcomes and their actions were registered before the measurement (ADR-0154 decision 3), and ADR-0149 made this the last carry-over.
- The measure: 72 tasks on the compiler twins at full size (40 comprehension, 12 rename, 8 argument swap, 4 replay, 8 histories of five changes), the reference model, each task once without retry, the BMB side with text search, bounded responses and the rename operation. Three runs; the histories of run 1 had incomplete statements and are not part of the comparison, so the histories are judged on runs 2 and 3. The rule for reading the result was written before the last 13 history rows of the BMB side were seen.
- Histories, BMB against Rust, runs 2 and 3:

  | Reading | Tasks | API tokens, median of per-task ratios | 95% interval | Histories not passing their last step |
  | --- | --- | --- | --- | --- |
  | As registered | 8 | 1.65 | 1.58 to 2.58 | 12 of 16 against 12 of 16 |
  | Without the three histories judged on wording no statement shows (after the fact) | 5 | 2.03 | none with five tasks | 6 of 10 against 6 of 10 |

  BMB spent more on each of the eight histories (1.58 to 2.58 times).
- The other kinds, reported and judging nothing: comprehension 36/40 and 36/40 against 33/40 and 32/40 at 0.29 times the tokens (0.24 to 0.38); rename 12/12 in both at 0.71 times (0.57 to 0.77); argument swap 8/8 in both at 7.85 times (3.31 to 18.04); replay 1/4 and 1/4 against 3/4 and 3/4 at 2.86 times.
- The other two measures of ADR-0154 decision 1 were judged before and are not refuted: the cumulative verification cost over replayed histories (0.49 to 0.68 times Rust's CPU at 10,000 definitions, on generated histories) and concurrent work on one trunk (no failing commit let in, on generated histories). By ADR-0102 they do not make E3 hold without G5-L.
- The rows and the tables are in the [`bmb-bench`](https://github.com/lang-bmb/bmb-bench) repository, `bench/twin/results/gate-d/`.

## Decision

1. **The verdict at gate D is "refuted" as registered.** The interval's lower end is above 1 and the defect clause does not hold: the two sides let the same number of histories end unfinished. The reading after the fact cannot be judged (five tasks give no interval) and its median is higher. Both are the second outcome of ADR-0154 decision 3.
2. **E3 was not shown, and it is not carried over again.** On the compiler twins an agent did not reach the same result in BMB at no more total tokens than in Rust with tests.
3. **The claims are narrowed to what was shown** (ADR-0154 decision 3): a first-attempt success rate at the level of a verified language, a gate that is not gamed, and changes and merges decided by proof (re-proof inside the impact set, compatibility and conflicts decided, the cumulative verification cost). Statements that BMB costs an agent no more in total are taken down from the public documents.
4. **Gate E is judged on the third narrowed claim** (ADR-0154 decision 4): the measurement of changes and merges decided by proof, on real material.
5. **The plan after gate D is unchanged where it does not rest on E3:** self-proof and the retirement of the Rust compiler, the revision window of the surface, the packages as working material.
6. **Whether the sentence of identity in DESIGN.md §1 changes is not decided here.** The premise keeps its text in §2 with its state beside it.

## Rationale

- The criterion, the statistic and the actions were fixed before the rows were seen; reading them otherwise now would be choosing the verdict.
- The three histories no arm can pass were found before the verdict and are shown as a second reading. They do not move the verdict: without them the ratio is higher.
- The writing cost is accepted by design: the language asks for more at writing time to pay less elsewhere. What this gate says is how much was recovered on this task set, in tokens: comprehension and rename pay back, changes cost 1.6 to 2.6 times, and with one history weighing as much as some 27 comprehension questions the task set as composed does not balance. The composition is the measurement's design and not a distribution of real use.
- What remains unmeasured and could change the balance is named, not claimed: writing less as the codebase grows (reuse found by contract), and the cumulative verification cost and the concurrent trunk on real histories.
- Alternative: narrow the verdict to "cannot be judged" because three of eight histories have a flaw. Rejected: the registered reading has an interval, and the action is the same.
