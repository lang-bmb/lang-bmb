# ADR-0164: A proof reads the fields it names, not the whole struct

- Status: Proposed
- Date: 2026-11-29
- Related: ADR-0032 (incremental build key: "everything the encoding reads"), ADR-0063 (canonical query symbols), ADR-0150 (compiler identity in the header), ADR-0027 (structs as leaves), ADR-0060 (type invariants), ADR-0154 (gate D: cumulative verification cost)

## Context

- A definition's proof key holds one row per data type its texts name, and the row is the digest of the whole declaration. Adding a field to a struct therefore changes the key of every definition that names the struct, whether or not it reads the field.
- Measured on the history of the compiler written in BMB (85 versions): 4,319 definitions were proved again although their own text had not changed. For 2,396 of them only type rows had changed; 76 of the 84 type edits added a member. Counting by name, 2,335 of the 4,319 (54.1%) named none of the changed members. That is an upper bound: a definition that handles a whole value without naming a member is counted as not reading it.
- The key is not the only place the whole struct appears. The encoder writes a struct value as one constant per field (ADR-0027) and declares all of them, each with its range fact, read or not. A spec fn that takes a struct takes every field as a parameter. So the query text, which is the proof cache's key, changes with an unread field too. Narrowing the key alone would make a reused result differ from what a cold run asks the solver.
- Both layers cost. With every query answered by the proof cache and no definition reused, the same program took 20 min 41 s (3,453 definitions encoded, 31,883 proof cache hits, no solver call); with the definitions reused it took 51 s. A miss of the definition key is expensive even when no query changes.

## Decision

1. **A query holds only the fields it reads.**
   - A field's constant is declared, and its range fact assumed, only in a query that mentions the constant elsewhere.
   - A spec fn's SMT function takes, of a struct parameter, the fields its definition reads: the ones its body names, and the ones read by the spec fns it passes the value to (the least set closed under that, over a recursive component). The twin a hidden spec fn is declared by takes the same parameters. The set is a property of the spec fn's text and the texts it reaches, revealed or not.
2. **Some places read the whole value**, and stay as they are: equality of two struct values, a value stored into or read out of an array as a whole, a recursive struct (a handle with one selector per field), and every enum (its datatype is declared with all variants). Enums are not narrowed by this record: adding a variant changes the text of nearly every definition that matches on it.
3. **The proof key's type row follows the query.** For a struct read by fields, the key holds one row per field read (its name and resolved type) in place of the declaration's digest; where decision 2 applies, the whole declaration as now. The fields are computed by the function the encoder projects with, not by a second rule. A type invariant's row is unchanged: its predicate is a spec fn, and its text is in the key.
4. **The key of the generated code is not narrowed.** A value's layout depends on every field.
5. **The existing audit is the check.** `--audit` proves each definition the cache would reuse and compares the script the solver receives; the gate runs it over the compiler's own history of type edits (each version against the cache of the one before), and any difference fails.
6. **Order.** Decision 1 first, alone: it changes every query that has an unread field, so the proof cache starts empty once and the resource baselines move once. Its effect is measured (queries unchanged across the recorded type edits) before decision 3 is built on it. If fewer than a fifth of the 4,319 are spared, decision 3 is not built and this record is rejected with the measurement.

## Rationale

- **Cause and layer.** The key was meant to hold what the encoding reads (ADR-0032). For a struct it holds more, because the encoding itself writes more than the proof uses. The layer is the encoder; the key follows.
- **Soundness.** Leaving out a constant no assertion mentions, and the fact about it, removes an assumption and nothing else. A spec fn that does not read a field has the same value whatever the field holds, so dropping the parameter does not change what the function means. After decision 1 the proof cache is right by construction (its key is the query text); decision 3 is checked against it by decision 5.
- **Alternatives.**

| Candidate | Spares the solver | Spares the encoding | Sound | Note |
| --- | --- | --- | --- | --- |
| (a) Narrow the key, leave the queries | Yes | Yes | **No** | a reused result is not the cold run's |
| (b) Narrow the queries, leave the key | Yes | No | Yes | still 20 min of encoding where 51 s would do |
| **(c) Both, queries first (this record)** | Yes | Yes | Yes, checked by the audit | every query changes once |
| (d) Neither; report the cost as it is | No | No | Yes | the cumulative-cost measurement of gate D would carry a cost the design does not need |

- **What is given up.** One invalidation of every cached proof, and a shift of the resource baselines of unknown size (fewer assumptions can cost the solver more or less). The rule for whole-value places has to be kept in step with the encoder; decision 3 ties the two to one function for that reason.

## Open

- How many of the 2,335 survive decision 2 is not known; decision 6 measures it.
- Whether a callee's contract instantiated at a call mentions only the fields the contract names is assumed from the encoder's shape and has to be confirmed in the prototype.
