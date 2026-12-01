# ADR-0172: A struct read by fields keeps the validity of its whole declaration

- Status: Accepted
- Date: 2026-12-01
- Related: ADR-0170 decision 4, ADR-0060 §2 (type invariants and where they are proved), ADR-0164 decision 3

## Context

- ADR-0170 keys a struct by the fields a definition's queries read. The encoder decides more than the fields over a struct's declaration. A value that crosses a boundary (a `&mut` parameter at every exit, a call's argument, the result) is proved valid (E0823), and its validity is the invariant of every type its fields hold, transitively (`verify::invariants`). A field that is not read still brings its validity to those obligations.
- Found by the audit over the compiler's own history, not by the audit of small edits. Between two consecutive versions of the port, the printer's struct gained a field whose type holds a map with an invariant (`std::collections::BTreeMap`). A definition that takes the printer by `&mut` and never reads the field had one obligation more (the printer's validity at the end of its body). Its key did not change, so its proof was reused with three obligations where a fresh proof has four (`--audit`: one mismatch). The compiler at the parent of ADR-0171 does the same. The edit audit had no edit that adds a field whose type holds an invariant.

## Decision

1. **The key of a struct read by fields ends with the validity of its whole declaration.** It lists the invariant predicates the declaration's fields hold, transitively and in the order first met, by the key's numbers. It also records whether a type parameter is among them. A struct whose values' validity is `true` writes nothing, so its key is as before.
2. **One traversal for the encoder and the key.** `verify::invariants_reached` gives that list. The encoder's `needs_valid` is "the list is not empty", and the key writes the list (`incremental::Keyer`). The port has the same function (`encode_decls::invariants_reached`), used by its `needs_valid` and its keyer.
3. No other whole-declaration property needs this. Structural `==` and an element taken out of a slice read every field (the struct is then whole). Recursive structs, structs with an invariant and enums are whole by ADR-0170 and ADR-0171.
4. `scripts/key_audit.py` gets the edit that would have found it (`valid`). A struct of the file gains a field `Option<I>` of a struct `I` with an invariant, and another gains a field `Option<std::collections::BTreeMap<i64, i64>>`; both take `None` in the literals.

## Rationale

- The key holds what the encoder reads. Here the encoder reads the declaration's validity, not a field, so a mask of fields could not hold it. Making every struct that holds an invariant whole would also have closed the gap, but it would re-prove the definitions that read a field of such a struct whenever another field is added that holds no invariant.
- Writing the predicates (not a flag) keeps a change of which invariants are held visible to the key. The predicates' own text is read through their numbers, as a type's invariant already is.

## Measured

- The pair where it was found: the audit reports 0 mismatches (1 before). 121 definitions are encoded again (115 with ADR-0171 alone): the six more read the printer by fields and not the new one (five take it by `&mut`, among them the one reused wrongly; the sixth takes it by `&`, and its key holds the struct's validity all the same); the solver is asked 788 obligations (787 before: the one that was missing).
- `scripts/key_audit.py` with the `valid` edits (1,448 edits audited: corpus 1,184, seeds 71, lib 193): the compiler before this record reports 3 differences, all from the field that holds the standard library's map (`tests/run/vecs.bmb`, `tests/verify/fail/slices.bmb`, `tests/verify/pass/slices.bmb`); with it, 0.
- The test `a_field_that_holds_an_invariant_reaches_every_boundary` (`compiler/tests/incremental.rs`) fails without the key's validity line and passes with it.
