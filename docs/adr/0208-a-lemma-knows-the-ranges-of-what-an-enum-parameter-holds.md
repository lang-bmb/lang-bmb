# ADR-0208: A lemma knows the ranges of what an enum parameter holds

- Status: Accepted (approved by the maintainer 2026-12-31)
- Date: 2026-12-31
- Related: ADR-0062 §2 (ghost arithmetic is mathematical, E0819), ADR-0202 (its point 2 is replaced for the parameters of a lemma), ADR-0204 (its point 4 is replaced)

## Context

- A lemma over `a: &Option<Vec<u8>>` that matched on `a` and passed `v.as_slice()` to another lemma was refused (E0819). A proof can build a payload outside its type (ADR-0202), and no call had been asked for the payload.
- The way around was to pass the payload as a parameter of its own, or to write its range into a predicate. Five packages did so, one of them four times. A lemma over every answer of a parser had to be split into one lemma for each kind of answer.
- For the elements of an array ADR-0204 had given the answer: known where they are read, and asked of the call that built them.

## Decision

1. **In a `proof fn`, a `match` on a parameter, a field of one, or a name that such a `match` bound knows the ranges of the payload**: of its integers, its lengths, and what its structs, arrays and enums hold.
2. **A call proves the same of an argument that a proof built** (E0819): for each variant, if the value is that variant, what it holds is in its type. This goes through structs, enums and the elements of arrays.
3. **Nothing is known, and nothing is asked, of the payload of a recursive type.** One level would ask for the next without end.
4. **Nothing is known of the payload of an enum that lies in an element, when that payload holds an array.** Asking for it would need a quantifier for the elements inside the one for the array.
5. The rule for code does not change: a value of code is in its type at every depth.

## Alternatives

- Knowing it where the lemma matches, and asking only of an enum passed by itself. It was tried first and accepted a false claim: an array of enums built in a proof was not asked.
- Treating no element that holds an enum as typed. It refused all the false claims, and 14 definitions of two packages that are true.
- Keeping the way around, and saying it in the help of the diagnostic. The splitting it asks for grows with the number of variants.

## Consequences

- The lemmas that pass a payload on are written over the whole value.
- A call that passes an enum built in a proof has a new obligation. The proofs of the standard library, the self-hosted compiler and 28 packages went through without a change, and the library's cost did not change.
- The tests are `tests/verify/pass/lemma_payloads.bmb`, `tests/verify/fail/lemma_payloads.bmb`, `lemma_payload_elements.bmb` and `lemma_payload_parts.bmb` (false claims through every way a payload can lie in a value), and `ghost_payloads.bmb`, where the lemma `through` is now proved and the call that hands it a value built in a proof is refused.
