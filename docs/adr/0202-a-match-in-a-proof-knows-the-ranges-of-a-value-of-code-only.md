# ADR-0202: A `match` in a proof knows the ranges of a payload only for a value of code

- Status: Accepted (approved by the maintainer 2026-12-29)
- Date: 2026-12-29
- Related: ADR-0027 §5 (range facts of a payload), ADR-0048 §4 (`by (bit_vector)`), ADR-0062 §2 (ghost arithmetic is mathematical, E0819)

## Context

- An arm of a `match` assumed that the integers of the payload are in their types (ADR-0027 §5). For a value of code that is a fact: code cannot build another value.
- Ghost arithmetic is mathematical (ADR-0062 §2), so a proof can build `O::A(x - 1)` with `x: u32` at 0. The `match` on it then assumed that -1 is a `u32`, and a lemma that is true of every `u32` gave `-1 >= 0`. A function that returns 3 was proved to return 7.
- The same came through a specification function that returns such a value, a parameter or an element of a lemma, and a `by (bit_vector)` assertion on the payload.
- A lemma already assumed nothing of the payload of an enum parameter, because its callers are not asked for it. Only the `match` did.

## Decision

1. **In ghost code a `match` states the ranges of the payload only when the value matched is a value of code**: a variable of the function around the `proof` block, a field of one, or a name that an arm of such a `match` bound. This holds at every depth.
2. **For any other value the arm states nothing.** That is every `match` in a `proof fn`, and in a `proof` block one on a name that the block bound with `let` or on an element of an array. What a lemma called on the payload needs is then asked (E0819), and a lemma that needs a range of a parameter's payload says so in its `requires`.

## Alternatives

- Asking for the ranges where a proof builds the value. A specification function can build one too, at any depth of a recursive type, so each would need a proof that its result is in its type. No proof met so far needs it.
- Stating nothing in any ghost `match`. It is simpler, but it forgets facts of code: the proved round trip of a hex decoder rests on one.

## Consequences

- Proofs that rested on the assumption are refused. In the standard library, this repository and the packages there was one, a lemma of the DEFLATE decoder that passed a payload to another lemma. Its statement was true, and it is proved with the `match` moved inside the lemma called.
- The tests are `tests/verify/fail/ghost_payloads.bmb` (six false claims, each proved before) and `tests/verify/pass/ghost_payloads.bmb`.
