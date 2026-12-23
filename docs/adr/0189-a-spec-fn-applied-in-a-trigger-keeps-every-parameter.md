# ADR-0189: A spec fn applied in a trigger keeps every parameter

- Status: Accepted (the maintainer adopted the correction on 2026-12-08: the compiler is corrected, the surface stays)
- Date: 2026-12-08
- Related: ADR-0164 (a spec fn's SMT function takes the parameter leaves its definition reads), ADR-0188 (Open: a trigger whose function drops the bound variable), ADR-0017 §4 (spec fns in a proof)

## Context

- A spec fn's SMT function takes, of its parameters' leaves, the ones its definition reads (ADR-0164, decision 1). The reason given there is about values: a spec fn that does not read a parameter has the same value whatever the parameter holds.
- A trigger is not read for its value. The solver matches the pattern against the applications in the query and instantiates the quantifier with what the pattern's variables match. `spec fn at(k: usize) -> bool { true }` under `forall |k| #[trigger] at(k) && k < n ==> ..` reached the solver as the pattern `(at)`: a constant that binds nothing. The quantifier was then instantiated, if at all, by what the solver chose on its own.
- The checker did not see it: E0512 requires every bound variable in some trigger and reads the text, where `at(k)` names `k`. No diagnostic, and the verdict of a proof that needed the instantiation was "not decided".
- The marker predicate that does not read its argument is the usual way to give a quantifier a trigger of one's own choosing (ADR-0188 needed one and wrote `k == k` to keep the parameter).

## Decision

1. **A spec fn that some `#[trigger]` term of the program applies takes every parameter leaf, as written.** The checker records the spec fns called inside a `#[trigger]` term (a generic one by its own path); the encoder leaves those, and their instances, out of the projection of ADR-0164. Every other spec fn is projected as before.
2. **Both compilers follow the one rule**, and the checker's table of those spec fns is among the tables the two are compared by (`dump types`, a `trigger` row per spec fn).
3. **The surface does not change**: no new diagnostic, and a program that proved before is the same program.
4. `esc_at` of ADR-0188 is written `true` again.

## Rationale

- **Cause and layer.** The program is right: the predicate means what it says and the trigger names the bound variable. The encoder dropped what the pattern needs. The correction is the encoder's.
- **Alternatives.**

| Candidate | Complete | Note |
| --- | --- | --- |
| (a) The checker reports a trigger whose function does not read the bound variable | Yes | rejects a right program and asks its author for a body such as `k == k`; what "reads" means is the encoder's fact, so the checker would hold a second rule |
| (b) Every parameter keeps at least one leaf | No | needs no look at the rest of the program, but the leaf kept of a struct argument need not be the one that holds the bound variable |
| **(c) A spec fn applied in a trigger keeps every parameter (this record)** | Yes | the pattern holds every leaf of every argument |

- **What is given up.** The parameters of a spec fn's SMT function were a property of its text and the texts it reaches (ADR-0164). They now depend also on whether any trigger in the program applies it: adding the first trigger over a spec fn that does not read a parameter changes that function's declaration, and so the queries and proof keys of every definition that names it. A key that reads such a spec fn by its declaration holds the declaration's text. One that reads it by its body (a revealed one, and a generic one always) did not say so, and a proof was reused after an edit elsewhere added the first trigger: with the cache a definition was `proved` that fails without it. Corrected on 2026-12-23: the row of a spec fn read by its body ends with a mark when a trigger of the program applies it. Such spec fns are few (below).

## Measured

The port, before and after, proved by the same solver with the same limit (one run each; resource is the solver's deterministic count, summed over definitions):

| | Before | After |
| --- | --- | --- |
| Definitions, all proved | 3,409 | 3,410 |
| Resource | 382,946,526 | 385,212,078 (+0.59%) |
| Definitions under five solver seeds, unstable | 0 (with the body `k == k`) | 0 (with the body `true`) |

- The regression test (`a_trigger_keeps_the_argument_its_function_does_not_read`, over `tests/verify/pass/trigger_index_alone.bmb`) fails before the correction, on the pattern `(at)`, and passes after: every pattern of every query is an application with arguments. The program itself was proved before as well: the solver chose its own instances for a quantifier whose pattern bound nothing, which is the chance the correction removes.
- Seven spec fns are applied in a trigger and so keep parameters they would have dropped or keep as before: `incremental::esc_at`, `esc_bad_at`, `esc_pos`, `esc_same_at`, `esc_tok`, `incremental::under` and `std::bytes::at`.
- The resource of 51 definitions changed. The largest: `incremental::lookup` 2,170,570 to 3,316,813 and `incremental::escape_with` 1,519,456 to 1,812,730. The largest spread between seeds is a factor of 7.37.
- `incremental::esc_at` has the body `true` again: the workaround of ADR-0188 is removed.
- The two compilers write the same tables (`dump types`, with the new `trigger` rows) and the same queries for the port, byte for byte.

## Open

- The rule is by function, not by application: a spec fn applied in one trigger keeps its parameters at every application, in a trigger or not. An application outside any trigger has to be the same term for the pattern to match it.
- A struct value under a trigger offers each of its leaves as an alternative of the pattern; nothing was changed there.
