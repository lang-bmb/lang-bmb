# ADR-0185: The round-trip theorem stands by 13 assertions, not 36

- Status: Accepted (adopted by the maintainer on 2026-12-07)
- Date: 2026-12-07
- Related: ADR-0180 (functional theorems are not a closing criterion of layer 9), ADR-0177

## Context

- ADR-0180 records the cost of one functional theorem, the escape of a cache line reading back. One of its measured values is "the two loops stand by 36 assertions".
- That count was taken from the text as it was when it first proved. Nobody had removed assertions after that.
- The same text has since been minimized: one assertion is removed at a time, the whole is proved again, and this repeats until none can be removed. 13 assertions remain in the two executable functions (11 in the writer, 2 in the reader), and the theorem still proves with this compiler. The result depends on the order of removal, so 13 is an upper bound of the least number.
- The lines of specification and proof aid stay above 3 times the bodies after minimization (3.1 times).

## Decision

1. **The measured value of ADR-0180 is read as 13 assertions.** The sentence "the two loops stand by 36 assertions" describes the text before minimization.
2. **The decisions of ADR-0180 do not change.** Both conditions written before that measurement still hold: the specification is more than 3 times the body, and the loops stand only by a chain of assertions.
3. **A count of assertions that enters a record is taken after minimization**, and the record says so.

## Rationale

- A record that a later decision is compared with should carry the number that the comparison needs. ADR-0180 decision 3 repeats the measurement when the specification side changes; comparing a minimized second text with an unminimized first one would credit the language with a change that is only tidying.
- The reading of where the cost comes from stays: facts about a buffer are not kept across an append without being asserted again. It is the weight of that item that was overstated, by about a factor of three.

## Consequences

- No code changes. The text of the theorem in the compiler keeps the assertions it has; they are redundant, not wrong.

## Open

- Whether the redundant assertions are removed from the compiler's text. They cost solver resource in one direction and save it in the other: the minimized text took more resource than the original in the measurement (assertions also guide the proof).
