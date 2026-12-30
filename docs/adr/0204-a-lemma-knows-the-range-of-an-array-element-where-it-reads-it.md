# ADR-0204: A lemma knows the range of an array element where it reads it

- Status: Accepted (approved by the maintainer 2026-12-30)
- Date: 2026-12-30
- Related: ADR-0062 §2 (ghost arithmetic is mathematical, E0819), ADR-0202 and ADR-0203 (what a proof assumes)

## Context

- An argument of a `proof fn` call must be in the parameter's type (E0819). In a lemma over `v: &[Item]`, passing `v[k].size` to another lemma asked for the range of `size`, and nothing in the lemma could say it. In code the same read is a fact.
- The way around was to pass the array and the place instead of the element, all the way down.

## Decision

1. **A typed place is a value of code, a parameter of the `proof fn` being proved, or a part of one**: a field, an element, `as_slice()`, `old(..)`. When a typed place is passed to a lemma at its own type, its ranges are facts and are not asked.
2. **A subslice (`&v[i..j]`) is not a typed place.** Its length is computed, and a proof can compute a negative one. It is asked.
3. **Any other argument proves the range of every integer it holds, at every depth.** That is an array or a struct built in a proof. So what a lemma takes from its parameters is what each call has proved.
4. Nothing is known of the payload of an enum that lies in an element (ADR-0202).

## Alternatives

- The lemma assumes a quantified range of all elements of each parameter. It is sound with point 3, and it was measured: lemmas that never read an element carried the quantifier too, and the proofs of the standard library cost 9.9% more. As decided they cost 0.6% less, and those of the packages 0.3% less.
- Asking the caller for one level of nesting only. An array of structs that hold arrays of structs then proved `x - 1 >= 0` for a `u32`.

## Consequences

- A lemma takes an element or its fields as arguments, with no detour through the array.
- A call that passes an array of structs built in a proof has a new obligation. No definition of the standard library, the self-hosted compiler or the packages has such a call.
- The tests are `tests/verify/fail/lemma_elements.bmb` (thirteen false claims) and `tests/verify/pass/lemma_elements.bmb`.
