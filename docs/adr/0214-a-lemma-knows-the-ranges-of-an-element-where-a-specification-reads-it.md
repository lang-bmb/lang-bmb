# ADR-0214: A lemma knows the ranges of an element where a specification reads it

- Status: Accepted
- Date: 2027-01-02
- Related: ADR-0204 (its point 1 is carried to what a specification reads), ADR-0208

## Context

- In a `proof fn` over `v: &[E]`, with `E` a struct of `usize` fields, `ensures v[k].a < v[k].b` was refused although the lemma required a predicate that says so: `0 <= v[k].a` was not known, and the predicate says nothing outside the types of its parameters (ADR-0096). The refusal showed a counterexample that can not be, with `a: -39`.
- The same lemma over `&[u8]` was proved: the elements of an array of integers carry their range. ADR-0204 gives an element its ranges only where it is passed to another lemma as a whole. So the way around was a second lemma over one element, called with `&v[k]`.
- Packages wrote `0 <= v[k].x` into the contracts of their lemmas, and into the predicates these take.

## Decision

1. **Where a specification reads an element of a typed place (ADR-0204), outside of a quantifier, the ranges of the integers and lengths in what it reads are facts**, for an index inside of the array. Of `v[k].a` that is the range of `a`, and not of the other fields of the element.
2. Under a quantifier nothing is added. The index is bound there, and the fact would need a quantifier of its own.
3. In the body of a revealed `spec fn` nothing is added for its parameters: they are names of their own, and hold what the call gave them.

What a call owes does not change: a lemma takes from its parameters what every call has proved of an argument that a proof built (ADR-0204, point 3).

## Alternatives

- A quantified range for every array of structs, as arrays of integers have it. ADR-0204 measured it: the proofs of the standard library cost 9.9% more.
- The ranges of the whole element wherever one of its fields is read. It proves the same lemmas, and the proofs of six packages cost 1.6% more: one function of a JSON reader, whose elements have many fields, took twice the work.
- The detour through a second lemma, said in the help of the diagnostic. It names the trouble and leaves the work.

## Consequences

- The proofs of six packages (`regex-lite`, `similar`, `diffy`, `indexmap`, `toml` and `glob`, each with the packages below it) take 0.4% more of the solver's work, and every one of them stands.
- The tests are `tests/verify/pass/lemma_element_reads.bmb` and `tests/verify/fail/lemma_element_reads.bmb`, where a struct, an array and an array of arrays built in a proof hold a negative number, and each call that passes one is refused.
