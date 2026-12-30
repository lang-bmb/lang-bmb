# ADR-0205: A proof knows which character the bytes of a push spell

- Status: Accepted
- Date: 2026-12-30
- Related: ADR-0050 §2 (text in proofs), ADR-0092 (`std::str`)

## Context

- `s.push(c)` with a `c` that is not a constant told the proof how many bytes were added and that they are a lead byte and continuation bytes. Outside ASCII it did not say which. So no proof could state that a text built from characters reads back as those characters.
- The exact encoding had been tried: each byte as a quotient and a remainder of `c`. The solver then gave up on queries that also hold the quantified facts of text.

## Decision

1. **The bytes are fresh and their sum is `c`**, as a reader puts it (`std::str::is_code`): for two bytes `c = 64 * (b0 - 192) + (b1 - 128)`, and so on for three and four. With the ranges of the continuation bytes this fixes every byte, and it holds no `div` and no `mod`.
2. The range of the lead byte for its number of bytes is not stated: it follows.

## Consequences

- That a pushed character is read back, and that the characters before it stay, is proved (`tests/verify/pass/pushed_char.bmb`). `tests/verify/fail/pushed_char.bmb` holds nineteen false claims, one at each border of the number of bytes and of the surrogates.
- The program that made the solver give up on the exact encoding (`tests/run/escape.bmb`) is proved at 0.93 times its former cost. `std::json`, which pushes characters most, costs 0.1% more; the rest of the standard library is unchanged.
