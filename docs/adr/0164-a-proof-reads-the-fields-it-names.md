# ADR-0164: A proof reads the fields it names, not the whole struct

- Status: Accepted
- Date: 2026-11-30
- Related: ADR-0032 (incremental build key: "everything the encoding reads"), ADR-0063 (canonical query symbols), ADR-0150 (compiler identity in the header), ADR-0027 (structs as leaves), ADR-0060 (type invariants), ADR-0154 (gate D: cumulative verification cost)

## Context

- A definition's proof key holds one row per data type its texts name, and the row is the digest of the whole declaration. Adding a field to a struct therefore changes the key of every definition that names the struct, whether or not it reads the field.
- Measured on the history of the compiler written in BMB (85 versions): 4,319 definitions were proved again although their own text had not changed. For 2,396 of them only type rows had changed; 76 of the 84 type edits added a member. Counting by name, 2,335 of the 4,319 (54.1%) named none of the changed members. That is an upper bound: a definition that handles a whole value without naming a member is counted as not reading it.
- The key is not the only place the whole struct appears. The encoder writes a struct value as one constant per field (ADR-0027) and declares all of them, each with its range fact, read or not. A spec fn that takes a struct takes every field as a parameter. So the query text, which is the proof cache's key, changes with an unread field too. Narrowing the key alone would make a reused result differ from what a cold run asks the solver.
- Both layers cost. With every query answered by the proof cache and no definition reused, the same program took 20 min 41 s (3,453 definitions encoded, 31,883 proof cache hits, no solver call); with the definitions reused it took 51 s. A miss of the definition key is expensive even when no query changes.

## Decision

1. **A query holds only the constants it reads.**
   - Every obligation is asked over its own declarations. A local constant is declared in a query only when the query reads it: the goal names it, or an assumption that is not a fact of its own does, or a kept fact of its own does.
   - A constant's facts of its own are the ones it has by its type or its validity: an integer's range, the bounds of a length, the ranges of an enum's payload, an element array's range, a type invariant. Such a fact is kept when one of the constants it names is read, and left out with its constants otherwise. So a struct's unread field, an unread parameter and the unread length of a slice are left out alike.
   - A spec fn's SMT function takes, of its parameters' leaves, the ones its definition reads: the ones its value names, and the ones read by the spec fns it passes them to (the least sets closed under that). The function a hidden spec fn is declared by takes the same parameters. The set is a property of the spec fn's text and the texts it reaches, revealed or not.
   - This holds only for a spec fn whose body gives its value. A trait's own spec method, and each instance of one, takes every leaf: its value comes from an impl the proof may not know (a type parameter's), or from none.
   - A failed obligation's model is completed before its counterexample is read: the constants left out are declared after the answer with their facts and what those name, so the counterexample shows whole inputs within their types. When those facts cannot be added, the constants are declared without them; the obligation fails either way, since it does not read them. A bounded search bounds the constants its query declares, and the others when the model is completed.
2. **Some places read the whole value**, and stay as they are: equality of two struct values, a value stored into or read out of an array as a whole, a recursive struct (a handle with one selector per field), and every enum (its datatype is declared with all variants). Enums are not narrowed by this record: adding a variant changes the text of nearly every definition that matches on it.
3. **The proof key's type row follows the query.** For a struct read by fields, the key holds one row per field read (its name and resolved type) in place of the declaration's digest; where decision 2 applies, the whole declaration as now. The fields are computed by the function the encoder projects with, not by a second rule. A type invariant's row is unchanged: its predicate is a spec fn, and its text is in the key.
4. **The key of the generated code is not narrowed.** A value's layout depends on every field.
5. **The existing audit is the check.** `--audit` proves each definition the cache would reuse and compares the script the solver receives; the gate runs it over the compiler's own history of type edits (each version against the cache of the one before), and any difference fails.
6. **Order.** Decision 1 first, alone: it changes every query that has an unread field, so the proof cache starts empty once and the resource baselines move once. Its effect is measured (queries unchanged across the recorded type edits) before decision 3 is built on it. If fewer than a fifth of the 4,319 are spared, decision 3 is not built and this record is rejected with the measurement.

## Rationale

- **Cause and layer.** The key was meant to hold what the encoding reads (ADR-0032). For a struct it holds more, because the encoding itself writes more than the proof uses. The layer is the encoder; the key follows.
- **Soundness.** Leaving out a constant no assertion mentions, and the facts about it alone, removes assumptions and nothing else: what was proved with fewer assumptions holds with more. The converse differs in one case: an obligation that held only because the facts of an input it does not read cannot hold together now fails. A spec fn that does not read a field has the same value whatever the field holds, so dropping the parameter does not change what the function means. After decision 1 the proof cache is right by construction (its key is the query text); decision 3 is checked against it by decision 5.
- **Alternatives.**

| Candidate | Spares the solver | Spares the encoding | Sound | Note |
| --- | --- | --- | --- | --- |
| (a) Narrow the key, leave the queries | Yes | Yes | **No** | a reused result is not the cold run's |
| (b) Narrow the queries, leave the key | Yes | No | Yes | still 20 min of encoding where 51 s would do |
| **(c) Both, queries first (this record)** | Yes | Yes | Yes, checked by the audit | every query changes once |
| (d) Neither; report the cost as it is | No | No | Yes | the cumulative-cost measurement of gate D would carry a cost the design does not need |

- **What is given up.** One invalidation of every cached proof, and a shift of the resource baselines of unknown size (fewer assumptions can cost the solver more or less). The rule for whole-value places has to be kept in step with the encoder; decision 3 ties the two to one function for that reason.

## Measured

- Decision 6, on nine recorded type edits of the compiler written in BMB (each version against the one before). Of the 1,633 definitions whose own text was the same and whose key changed, 1,397 keep every query byte for byte; before, 271 did, all of them without an obligation. Of their 21,812 obligations, 16,550 keep their query; before, none. The threshold (a fifth of the 4,319, 864 definitions) is passed on these nine edits alone, so decision 3 is built.
- The whole compiler written in BMB proved from an empty cache with the first form of decision 1: 788 s and a resource total of 374,189,772, against 3,603 s and 965,778,145 before; the largest single query is the same. Every definition is proved in both. The resource baselines move once, downwards.
- What the first form got wrong, found by the soundness fuzzers before it was kept: a trait's spec method on a type parameter was computed to read nothing, which made it a constant and proved a false postcondition. The fourth clause of decision 1 is that correction, with a case in the failing corpus (`tests/verify/fail/trait_contracts.bmb`).

## Open

- Decisions 3 and 5 are not built yet: the proof key still holds the whole declaration's digest, so a definition that does not read a changed field is encoded again and finds every query in the proof cache.
- The satisfiability checks of a definition (reachability, the determinacy and vacuity warnings) still ask over every declaration; their queries change with an unread field.
- The times above are one run each on one machine.
