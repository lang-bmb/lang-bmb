# ADR-0174: A proof key holds the type of every field its texts name

- Status: Accepted
- Date: 2026-12-02
- Related: ADR-0170 (a proof key finds the fields it reads in the entry), ADR-0172 (the validity of a struct's whole declaration), ADR-0164 decision 3, ADR-0063 §4 (a key's texts name fields by position), ADR-0166 decision 4 (a change adds its edit to the audit), DESIGN.md §8.1

## Context

ADR-0170 keys a struct by the fields a definition's queries read, found by following the symbols of the script the solver received back through the types. Three reuses of a proof the changed program does not have were found, by an audit that records what the encoder asks of type declarations (`BMB_TOUCH_AUDIT`, `scripts/touch_audit.py`) and by reading. Each is a read the script does not show.

1. **A field's declared type decides an obligation, and no constant of the field is in a query.** The encoder takes the type of an expression from the checker's expression types. For `s.w[3]` with `w: [i64; 4]` the index is within the length and nothing is asked of the solver; for `s.n << 40` with `n: i64` the shift is within the width; for `s.k as i64` with `k: i32` the value fits. The key held struct `S` with no field, so `w: [i64; 2]`, `n: i32` and `k: u64` changed no key: a run without the cache fails all three (E0805, E0803, E0815), and a run over the cache reported them verified. The same held through a struct the definition's text does not name (`t.s.n`) and for a literal's field (`L { n: 1 << 40 }`).
2. **The validity of a declaration stopped at `Vec<_>` and `Box<_>` in the key.** ADR-0172 gives the encoder and the key one traversal (`verify::invariants_reached`), but the Rust compiler's key ran it on the declarations as written and the encoder on its own view of the types, where a `Vec` is a slice and a `Box` its value. A struct that gained a field `Vec<I>` or `Box<I>` of a type `I` with an invariant kept its key, and a caller that passes the struct by `&mut` was reused with no obligation where a proof without the cache has one. The compiler written in BMB computed the key's validity on the encoder's view and did not have the defect: the two compilers gave such a program different keys, and no test had one.
3. **A struct in the script and not in the key.** In `Opts { jobs: Vec::new(), n: n }` the type of the new `Vec` is inferred from the field. Its element struct `Job` has element arrays in the script (constants rooted at `vec`), and the key did not reach `Job`: its text names `Opts`, which it held with no field. The fields found for `Job` were then written nowhere, and `a: i64` could become `a: bool` under a reused proof (the audit reports the script's difference).

## Decision

1. **The key holds the type of every field its texts name.** The texts of a key (the definition's own, its callees' contracts, the bodies of the spec fns revealed to it, the methods it reaches) name a field by its declaration position. The printer that writes the position reports the struct and the position (`fmt::Resolve::field`; in the port `fmt::Printer::note_field`), and the full key holds those fields, position and type, with the fields found from the script. It takes the struct from the checker's expression types, the table the encoder reads an expression's type from. A struct expression with a rest (`S { a: 1, ..s }`) names every field.
2. **Until nothing new is named.** A field's type brings its text into the key, which may reach further types, invariants and their predicates, whose texts name fields. The key is written again until a writing names no new field.
3. **Every field held: the declaration whole.** As where the script reads every field (ADR-0170 decision 4), now over the fields of both kinds.
4. **A type that was read and is not reached makes every struct whole; if it is still not reached, nothing is stored.** After the last writing, each type a constant of the script starts from (the types of the bases in `Enc::roots` that the script names a constant from) and each struct with a named field must be among the types the key reaches, when it is a type of the program. If one is not, the key is written with every struct whole. If one is still not reached, or if a text names a field of a struct the expression types do not give, the definition has no key that holds what its proof read: its result is not stored, and it is proved again every time.
5. **The validity walk goes through `Vec` and `Box`.** `invariants_reached` gives the same answer for a type as written and in the encoder's view. This restores ADR-0172 decision 2 for the Rust compiler; the port's key already asked of the encoder's view and is unchanged.
6. **The audits get the edits and one hard check.**
   - `scripts/key_audit.py`: `shape` (a field's array gets half its length; a signed integer becomes `u64` and `i8`, an unsigned one `i8`), `held` (a struct gains a field `Vec<I>` or `Box<I>` of a struct with an invariant, and a `Vec` of the standard library's map), `elem` (a field of a struct that is the element type of another struct's `Vec` field becomes `bool`). They are kept beside the other edits of a file, up to 12.
   - Three programs in the passing corpus, which the key audit edits: `tests/verify/pass/key_field_types.bmb`, `key_valid_elements.bmb`, `key_inferred_elements.bmb`. The same programs and edits are cases of the incremental tests of both compilers (`compiler/tests/incremental.rs`, `tests/port/incr/edits.sh`).
   - `scripts/touch_audit.py` fails when the encoder found a field by name (`verify::field_index`) that the definition's key does not hold. Decision 1 says there is none. It is a job of the gate, over `tests/run`, `lib/std` and the port. A system type (`std::io::Error`) is left out of the comparison: the compiler declares it, no program changes it, and a cache file is read only by the build that wrote it.

This amends ADR-0170 decisions 2 to 4 (the fields of a full key are the fields found from the script and the fields its texts name) and ADR-0172 decision 2 (the traversal is one for a type in either form). Nothing a key held before is left out.

## Rationale

- **Cause and layer.** The key is meant to hold what the encoding reads (ADR-0032). The trace of ADR-0170 sees a read only where it leaves a constant in the script. A decision taken from a type leaves none, and the texts that the decision is taken over are already in the key with the field written as a position: a position without the type it stands for was half of what the text says.
- **Why from the printer and not from a log inside the encoder.** The encoder finds a field by name in one function (`field_index`: a read, a write, a literal's field), always for an expression of a text the key holds. So the fields the texts name are at least the fields the encoder looks up, and the touch audit checks exactly that on every definition it sees (decision 6). A log written by the encoder itself would need no such argument. It was not built here: the encoder of the port has no shared state its helpers and the encoders of revealed definitions could write to, and the two compilers must store the same entries byte for byte. It is the better form when the port's encoder is next reshaped (Open).
- **Alternatives.**

| Candidate | Sound | Cost |
| --- | --- | --- |
| Every struct whole again (before ADR-0170) | Yes | the reuse ADR-0170 measured is lost |
| A struct with a named field is whole | Yes | a field added to a struct proves again every definition that names any field of it |
| **The named fields with the traced ones (this record)** | Yes, with the argument above and the hard check | definitions are proved again when the type of a field they name changes, read by the solver or not |
| A log of the fields the encoder looks up | Yes, by construction | both encoders change; not built (Open) |

- **What is given up.** A definition that names a field and whose queries do not read it was reused when that field's type changed, or when a field was inserted before it. It is now proved again. A definition whose literal writes every field holds the struct whole.

## Measured

- **The three programs and their variants.** Each is a case of the incremental tests of both compilers. The compiler before this record reuses the proof after the edit in all of them (the port in all but the second, which it never had); with it the definitions that name the changed field are encoded again and a run over the cache prints what a run without it prints. A field the definition does not name still changes no key (`z: i64` to `i32` in `tests/port/incr/fields3.txt`).
- **Key audit** (`scripts/key_audit.py`, 228 files, 1,595 edits audited: corpus 1,328, seeds 71, lib 196). The compiler before this record: 11 differences, 8 in the three new programs (`retype` 1, `shape` 4, `elem` 1, `held` 2) and 3 from the edit that gives a struct a `Vec` of the standard library's map (`tests/run/vecs.bmb`, `tests/verify/fail/slices.bmb`, `tests/verify/pass/slices.bmb`). With it: 0.
- **Touch audit** (`scripts/touch_audit.py` over `tests/run`, `lib/std` and the port; 4,443 and 4,470 definitions encoded). Before: 188 touches the key does not cover, and 4,149 fields the encoder found by name that the key did not hold, in 1,188 definitions. With it: 0 and 0. No definition's key was widened to every struct whole, and none is without a key (decision 4 did not apply once).
  - Of the 188: 72 validity rows that held less than the encoder's validity (65 in the port: its source map, a `Vec` of files with an invariant, and three structs that hold one; 7 of generic structs whose type parameter is the element of a `Vec`: the second defect in the port's own source and in `tests/run`), 56 touches of that invariant's predicate, which the key did not reach, 21 questions of whether a struct is a datatype, and 39 touches of system types, which no key holds (decision 6).
  - The 21, read one by one from their scripts: 19 are the third defect in the port's own source (each definition writes `SourceMap { files: Vec::new() }`, and its script holds the six element arrays of the file struct, which its key did not reach), one more of the same kind (a `Vec::new()` of jobs), and one is not a read: bound leaves `a!p.lo` and `a!p.hi` of a spec fn over 128-bit values were tried from every parameter named `a` in the program, among them a span. The trace of ADR-0170 keeps that wider answer for the key (it only adds fields); the audit now tries a bound leaf from the parameters of the spec fns the script names.
- **What the keys hold more**, from the rows of the two touch audits: of the port's 3,553 definitions, 1,111 have a key that holds more. Of 7,833 pairs of a definition and a struct read by fields before, 6,056 are the same, 915 hold more fields, 829 are whole, and 33 have the validity row they lacked.
- **Reuse over the compiler's own history** (the older version proved into an empty cache, the newer one over it, `bmb verify --cache --stats`; definitions encoded again of all):

| Pair | Before | With this record |
| --- | --- | --- |
| `39891bce` to `f03ae656` (the pair of ADR-0170) | 261 of 3,185 | 261 of 3,185 |
| `1e0721b` to `7d1ce6b` | 19 of 3,597 | 19 of 3,597 |
| `7d1ce6b` to `a7b483f` | 22 of 3,598 | 22 of 3,598 |

  No edit of these three pairs changes the type of a field that a definition names and its queries do not read. The cost of the rule is there to be paid on an edit that does; these pairs do not measure it.
- **The two compilers.** The cases `incr`, `incr-edits`, `build-edits`, `verify-cache`, `incr-lint`, `incr-cross`, `lint-all-cache`, `map-cache` and `reads` give the same bytes on both sides, cache files included. Before this record the two differed on the second program's edit (the Rust compiler reused, the port proved again), and no case had it.

## Open

- The fields come from the key's texts, not from a record the encoder writes where it looks a field up. The two agree on every definition the touch audit has seen; a helper of the encoder that came to read a field's type outside a text of the key would be reported by that audit and not prevented by construction.
- The encoder's helpers that list the fields of a struct (to make a value's constants, to merge two values, to state a validity) are not recorded per field. What they decide over a whole declaration is its validity (ADR-0172) and whether it is a datatype (a struct on a cycle is whole by ADR-0170); the touch audit lists these touches by calling function and reports a kind the key does not cover.
