# ADR-0176: A proof key holds the facts of a struct's whole declaration

- Status: Accepted
- Date: 2026-12-04
- Related: ADR-0170 (a proof key finds the fields it reads in the entry), ADR-0172 (the validity of a struct's whole declaration), ADR-0174 (the type of every field a key's texts name), ADR-0175 (a key is taken from its entry while its rows are unchanged), ADR-0164 decision 5 (the audit of reused proofs), ADR-0166 decision 4 (a change adds its edit to the audit), DESIGN.md §8.1

## Context

The audit of reused proofs over the whole history of the compiler written in BMB (`scripts/history_audit.py`, every pair of neighbouring commits that changed it) found, in nine of the first twenty-four pairs, definitions whose cached proof was made for another script than the one a run without the cache sends: 34 definitions in all. The check ADR-0175 added (the key of an entry with unchanged rows) found nothing in the same pairs. The defect is in the key of ADR-0170 and ADR-0174.

1. **What the query reads.** A read of one leaf of an array element, as in `out.push(v[i].name.clone())` over `v: &[Item]`, asserts at the index the facts of every leaf of the element: the range of each integer leaf, the bound of each length (which follows the element type of that `Vec`). A leaf the definition never names is in the script when it has such a fact, and is not when it has none.
2. **What the key held.** The fields of a full key are those the script names (ADR-0170) and those the key's texts name (ADR-0174). For `struct Item { name: String, flag: bool }` the script of the loop names `name` alone.
3. **How the proof was reused.** A definition with no entry of its own looks for an entry of the same text under its bucket (the key with every struct as a mark), and writes its full key with the field positions that entry holds (ADR-0170 decision 2). The same loop over `struct Other { name: String, xs: Vec<i64>, n: i64 }` found the first loop's entry, wrote its key with field 0 alone, and got the same key: the proof was reused, though its own script also declares the lengths of `xs` and the values of `n` with their facts. The same happens to one definition when its struct gains a field with a fact, or when the type of a field it does not name changes to one with other facts: the entry's positions are those of the script before the edit.
4. **What was not shown.** No reused proof was shown to be false: the facts are true of every value, and a proof made without them holds with them. A proof made *with* a fact and reused where the fact is weaker (a length bound of `isize::MAX / 8` reused for a `Vec` whose bound is `isize::MAX`) is the direction that could be false; no program whose obligation rests on such a bound of a field it does not name was found. The cache's rule is that a reused proof is the proof of the same script, and that rule was broken.

## Decision

1. **The key text of a struct read by fields ends with the facts of its whole declaration.** After the fields held and the line of its validity (ADR-0172), one line: `facts` and, for every field of the declaration in order, the facts its values bring whether the field is read or not. No line for a struct with no such fact.
2. **The facts are those the encoder states of a leaf by its type**, found by one traversal (`verify::fact_leaves`; in the port `encode_terms::fact_leaves`) over the encoder's view of the field's type: through a struct held as leaves, the elements of an array or a slice, and a reference;
   - an integer leaf gives its range: `int<min>..<max>`;
   - a slice gives the bound of its length, which follows its element type (`verify::len_max`): `len<=<bound>`; a fixed-size array gives `len=<n>`;
   - each is written with the number of arrays it is under, since a fact of an element is stated at an index and a fact of an element's element under two.
   The text names nothing: a field's name and its position are not in it, so a rename changes no key (ADR-0063 §4).
3. **For every struct that can be read by fields**, not only where a definition is seen to read an element. A struct read whole has its declaration in the key and gets no line.
4. **Both compilers write the same line**, byte for byte (ADR-0113 decision 2): the cache files of the two are compared by the differential cases.
5. **The audits get the program and the edits** (ADR-0166 decision 4).
   - `tests/verify/pass/key_element_facts.bmb`: the loop over a struct with a field that has no fact and one that has. The key audit's `member` edit (a struct gains `zz_added: i64`) on it reports the difference with the compiler before this record, and none after.
   - The incremental tests of both compilers (`compiler/tests/incremental.rs`, `tests/port/incr/edits.sh` with `facts1` to `facts4`): the field not read becomes an integer (proved again), becomes an `f64` (reused), and the same loop over another struct beside the first (not taken from the first's entry).
   - The history audit over every pair is run again with this key; it closes this record's defect at no difference.

This amends ADR-0170 decision 2 and ADR-0174 decision 1: the full key of a struct read by fields is the fields found, the fields named, the validity of the whole declaration and the facts of the whole declaration.

## Rationale

- **Cause and layer.** The key must hold what the query reads (ADR-0032). The query reads the type facts of leaves the definition does not name. The trace of ADR-0170 does see them in the script of the definition that was encoded, and records their fields; what it cannot see is what the script of *another* program would name, and the positions of one entry are used for exactly that. So the dependence has to be in the key text itself, written from the declaration, as the validity of ADR-0172 is.
- **Why the whole declaration, and not only where an element is read.** The facts enter at an index into an array of the struct, and at other places where the encoder states the facts of a whole value (the result of a call, a value after a loop). Holding the line only for definitions that have such a place needs the key to know where the encoder has one, without encoding. That knowledge would be a second copy of the encoder's decisions, and each of the last four defects of the key was a place where such a copy fell behind. The line for every struct read by fields needs no such knowledge: it holds every fact any read could bring.
- **What it costs.** A definition that reads a struct by fields is encoded again when a field it does not read is added with a fact or changes to a type with other facts (an integer of another range, a `Vec` of another element class, an array of another length). A field with no fact (`bool`, `f64`, an enum, a recursive struct) changes no key, as before. On the three pairs of the history where the defect was seen, the proofs found in the cache of queries were not fewer (7,865, 8,143 and 8,785 against 7,865, 8,143 and 8,781 before): a definition encoded again sends scripts that are mostly the ones proved, and the solver's answers are found by the script. What is paid is the encoding. In the key audit over the corpus the definitions whose entry is found unchanged went from 684 to 530 over the same 156 edits, which are edits of exactly this kind (a field added, a field retyped).
- **Alternatives.**

| Candidate | Sound | Cost |
| --- | --- | --- |
| The encoder states no fact of a leaf a query does not read | Yes, if every place is found | every script that indexes a struct element changes: the proofs and their costs are to be judged again; the key stays |
| A struct indexed as an element is whole | Only for that one place | a field of any type added proves the readers again; the other places stay open |
| The line only in keys of definitions the encoder stated whole-value facts for | Yes, with a record written by the encoder into the entry | the entry's format and both encoders change; the argument that another definition of the same text reaches the same places is one more thing to keep true |
| **The facts of the whole declaration in every key that reads the struct by fields (this record)** | Yes, by construction | encodings as measured above |

## Consequences

- Cache files written before this record are not read (the compiler's build identity is in the file).
- Five incremental tests asserted a reuse this record takes away (an unread integer field retyped, an unread integer field added). They now assert it for types without a fact and assert the new encoding for types with one.
- Definitions of the same text over structs with different facts now have different keys in one bucket. A definition with no entry of its own takes the first entry of its bucket (ADR-0170 decision 2) and is proved again when that one's key is another, as it already was for definitions whose read fields differ in type: a rename of one of such a group can be proved again. The corpus program has one loop for that reason; the group is a case of the incremental tests.
- ADR-0175's next step (a key taken from a clean entry without being written) waits for the history audit of decision 5.
- Open: a record of the places where the encoder states the facts of a whole value, written by the encoder itself, would give the narrower key of the third alternative. It belongs with the log of field lookups left open by ADR-0174.
