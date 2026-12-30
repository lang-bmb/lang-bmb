# ADR-0203: A `spec fn` is proved to end by what is asked before it is unfolded

- Status: Accepted (approved by the maintainer 2026-12-30)
- Date: 2026-12-30
- Related: ADR-0017 §4 (definitions are opaque by default), ADR-0062 §2 (ghost arithmetic is mathematical), ADR-0202 (ranges of a payload)

## Context

- A recursive `spec fn` becomes an equation, `f(a) == body`, that a proof may use at any arguments that pass a guard: the integers and the lengths among the arguments are in their types. The equation is sound only if the recursion ends at all of those arguments (E0813).
- The proof that it ends assumed more than the guard asks: that the elements of an array and the payloads of an enum are in their types too. A branch such as `if a[0] < 0` was dead for that proof and alive for the equation. With `1 + f(a)` in it the equation says `f(a) == 1 + f(a)`, and from that everything follows: `1 == 2` was proved, and a function that returns 3 was proved to return 7. Naming such a function in `#[uses(..)]` was enough.
- The equation leaves out the parameters that the body does not read, so that values of them do not split a proof. In `f(a, d)` with the body `1 + f(a, d + 1)` and `decreases 4294967296 - d`, that is `d`. Its range, on which the recursion ends, was then not asked, and the equation was again `f(a) == 1 + f(a)`.

## Decision

1. **The proof that a `spec fn` ends assumes of its parameters exactly what the guard asks**: the ranges of integers and lengths that are parameters or their fields. It assumes nothing of the elements of an array or of the payload of an enum.
2. **A parameter that `decreases` reads is one that the function reads.** The equation keeps it, and the guard asks for its range.

## Alternatives

- Asking in the guard for the ranges of elements and payloads. The elements need a quantifier in the premise of every unfolding, and a payload of a recursive type needs a predicate over its whole depth. Every proof that unfolds a function would pay for a branch that no program reaches.
- Refusing a measure that names a parameter the body does not read. It refuses true definitions, and a generic function would need the check once more for each instance.

## Consequences

- A definition that ends only because an element or a payload is in its type is refused (E0813). The range is written as the condition of the branch, or the measure is made not to need it.
- No definition of the standard library, the self-hosted compiler or the packages needed a change, and the proofs of the packages cost the same.
- The tests are `tests/verify/fail/spec_unfolding.bmb` (seven definitions and lemmas, each proved before) and `tests/verify/pass/spec_unfolding.bmb`.
