# ADR-0167: Threads are not values

- Status: Accepted
- Date: 2026-11-30
- Related: DESIGN.md §2 (no global mutable state), §4.1 (effects), §9 R5, ADR-0091 (the execution environment is a closed list of builtins), ADR-0094 (`nondet`), ADR-0145 (practices as targets of payback)

## Context

- The language has no concurrency: the builtins are files, standard streams, arguments, environment, exit, clock and pipe processes. Nothing is built here by this record.
- The far picture has many agents working on one system and programs that use many cores. A choice made now for other reasons (a builtin, a library type, a proof rule) can close the way to the form of concurrency the language can prove.
- What the language already has decides most of it: no global mutable state, ownership, effects declared and checked, frame conditions closed over the arguments. A pure function applied to disjoint parts of its input cannot race, and its result does not depend on the schedule.

## Decision

1. **The first form of concurrency is the parallel application of a pure function.** A function with no effects, applied to the parts of a value that ownership already shows to be disjoint. The result is the result of the sequential application; the proof is the sequential proof.
2. **A thread is not a value.** No type stands for a running computation: no handle, no join, no channel end, no lock, no shared mutable cell. The library and the builtins do not add one.
3. **A schedule that can be observed is `nondet`.** If a later form lets the order of events reach a result, the definition carries the `nondet` effect, as for outside input (ADR-0094). No new effect is added for it.
4. **This is a constraint on other decisions, not a feature.** A change to the builtins, the standard library or the proof rules is checked against 1 to 3. The form itself is built after the gates, by its own record, with a measurement first.

## Rationale

- Proof stays sequential. Shared state and locks need a logic of interference (ownership of locks, invariants over interleavings); that cost falls on every proof that touches them, and the properties the language pays for (frames closed over arguments, proofs that read only contracts) would no longer hold as stated.
- Nothing is lost that exists: no program today can express a thread.
- Alternatives: threads and channels as in Rust (what models know best; rejected for the proof cost above, and because a handle that can be stored is a road that cannot be taken back); deciding nothing (rejected: a pipe-process builtin or a library cell could decide it by accident).
- Given up: programs whose structure is concurrent by nature (servers with shared caches, actors). They stay outside, in the `io` shell and in separate processes, until a record reopens this with evidence.

## Consequences

- DESIGN.md §9 R5 gains one sentence when this is accepted. No code changes.
