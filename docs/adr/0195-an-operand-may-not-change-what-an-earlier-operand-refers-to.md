# ADR-0195: An operand may not change what an earlier operand refers to

- Status: Accepted
- Date: 2026-12-18
- Related: ADR-0024 (checker relaxations: a value argument that only reads), ADR-0026 (references are second-class), ADR-0031 (`Vec` and ownership), ADR-0055 (`match` on references)

## Context

- The operands of one expression are evaluated in order, and the proof takes them in that order. An operand that is an address (`&p`, `v.as_slice()`, the receiver of a method, the base of an index) is read later than it is evaluated: by the callee, or when the element is loaded.
- E0410 rejected only a variable passed directly as `&mut` next to another argument that names it. A change one level down was accepted: `read(&p, bump(&mut p))`, `first(v.as_slice(), grow(&mut v))`, `v[grow(&mut v)]`, `std::mem::replace(&mut v[0], grow(&mut v))`.
- For those programs the proof and the program disagreed. The proof read `p` before `bump` ran and the program after it: a function with a proved `ensures r == 1` returned 5. Where the changed variable was a `Vec` or a `String` that grew, the earlier operand held the buffer that was freed: a verified program read or wrote freed memory.
- An assignment to a scalar element, `a[i] = v`, computed the element's address before the value, while every other assignment (and the proof) took the value first. `a[i] = { i = 2; 9 }` wrote `a[0]` in the program and `a[2]` in the proof, and `v[0] = grow(&mut v)` wrote into the buffer `grow` freed.
- Found by building a program for every refusal of the port's code generator and running both compilers on it.

## Decision

1. **The rule.** In a call, a method call, an index and a binary operation, an operand may not change a variable that an earlier operand of the same expression still refers to. It is E0410, reported at the later operand, with the fix "compute this operand into a `let` before the expression".
2. **What refers.** An operand `&place` or `&mut place`; a view of a place (`as_slice`, `as_mut_slice`, `as_str`, `as_bytes`); the receiver of a method call and the base of an index, which are places. A reference chosen by an `if`, `match`, `loop` or block in such a position refers to every variable it names. A value of its own (the result of a call, a literal, a scalar read) refers to nothing.
3. **What changes.** The same set the proof uses to decide what a loop may change: an assignment, a `&mut` borrow passed to a call, a method that changes its receiver, a `match` on `&mut`, and a `&mut` parameter passed on, anywhere inside the later operand. The two ends of a range are now part of that set (they were skipped).
4. **Per variable.** As for the rest of E0410, different fields or elements of one variable are taken to overlap.
5. **An assignment evaluates its value, then its place**, for every kind of target. The scalar-element case is brought in line; nothing is rejected for it.
6. **Both compilers** give the same diagnostics and the same code.

## Rationale

- **The checker, not the code generator, for operands.** A view passed to a callee cannot be made right by evaluating in another order: the callee holds it while nothing else may change the variable. Rust rejects each of these shapes for the same reason. The index and the method receiver could be reloaded after the other operands, but the proof would then have to follow two orders; one rule for all four kinds of expression is what a writer can remember.
- **The code generator for assignment.** Value-then-place is what Rust does, what the proof already assumed and what the other targets already did.
- **Why the set of changes is the proof's.** One definition of "may change" cannot drift from the other.
- **What is rejected that Rust accepts.** `&p` next to a later operand that changes a different field of `p`, and a scalar reference (`&a[0]`, which is copied) next to a later change of `a`. Both are rare and the fix is a `let`.
- **Alternatives not taken.** Copying every shared operand before the call (a cost on every call, and a `Vec` cannot be copied for free); making the proof read operands late (two orders of evaluation in one language).

## Evidence

- `tests/conformance/05/alias_changed_while_held.bmb`: four rejected shapes and the accepted `let` form.
- `tests/run/assign_order.bmb`: `a[i] = { i = 2; 9 }` and `v[0] = grow(&mut v)` with proved results, run under the address checker.
- The compiler's own port needed one `let` (a `push` whose argument called a method of the same `&mut` value).
