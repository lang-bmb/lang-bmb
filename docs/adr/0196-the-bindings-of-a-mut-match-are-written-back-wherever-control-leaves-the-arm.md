# ADR-0196: The bindings of a `&mut` match are written back wherever control leaves the arm

- Status: Accepted
- Date: 2026-12-18
- Related: ADR-0055 (`match` on references: "the proof rebuilds the variant value from the values of the bindings at the end of the arm"), ADR-0015 (a reference is its value in the proof), ADR-0195

## Context

- The bindings of a `match` on `&mut E` are `&mut P` and `*n = v` writes the payload (ADR-0055). The proof keeps each binding as a local value and rebuilds the variant at the end of the arm; the program keeps a scalar binding in a slot of its own and stores it to the payload at the end of the arm.
- An arm can end elsewhere: `return`, `?`, and a `break` or `continue` of a loop around the `match`. On those paths neither the rebuild nor the store ran.
- For a scalar payload the program lost the write (`*n = 5; return 1;` left the payload as it was). For every payload the proof lost it: a function with a proved `ensures` about the old payload returned the new one, where the payload was a struct that the program writes in place.
- Found by building a program for every refusal of the port's code generator and running both compilers on it.

## Decision

1. **A write through a binding of a `&mut` match is a write to the payload on every path.** The meaning is Rust's; nothing is rejected.
2. **The proof** keeps the arms of `&mut` matches the path is inside, and rebuilds the matched places from the bindings, innermost first, at the end of the arm and before each `return`, `?` that leaves, `break` and `continue`. A `break` or `continue` rebuilds the arms entered since its loop began; a `return` or `?` rebuilds all of them.
3. **The program** stores the scalar bindings of the same arms at the same points, before the drops of that exit. Payloads kept in memory (structs, enums, arrays, `Vec`) were already written in place.
4. **Both compilers** give the same proof obligations and the same code.

## Rationale

- **Write back at the exit, not write through at the assignment.** Writing the payload at each `*n = v` would also be right for the program, but the proof would need the binding to be an alias of a part of another variable, which ADR-0015 rules out. One list of open arms serves both the proof and the code generator.
- **Not a rejection.** Leaving an arm early after a write is ordinary code (`*n = v; return ..`), and Rust accepts it.
- **A loop around the match is unchanged.** What the loop may change already includes the scrutinee of a `&mut` match, so an invariant is needed to keep facts about it, as before.

## Evidence

- `tests/run/mut_match_leaves.bmb`: a scalar and a struct payload written before `return`, `?`, `break` and `continue`, with proved results, run under the address checker. Before this record four of its definitions did not verify with the right `ensures` and verified with the wrong one.
