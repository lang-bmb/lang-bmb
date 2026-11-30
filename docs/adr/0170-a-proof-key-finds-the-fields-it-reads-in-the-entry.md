# ADR-0170: A proof key finds the fields it reads in the entry

- Status: Accepted
- Date: 2026-11-30
- Related: ADR-0164 decisions 2, 3 and 5 (the key's type row follows the query), ADR-0032 (the proof key), ADR-0063 (no names in the key), ADR-0165, ADR-0166 (the key audit), DESIGN.md §8.1

## Context

- ADR-0164 decision 3 says the key holds, of a struct read by fields, one row per field read, "computed by the function the encoder projects with, not by a second rule". Which fields a definition's queries read is known only after the definition is encoded: each obligation drops the constants it does not read. The key is needed before encoding, to find the stored proof.
- A rule that predicts the fields from the text would be the second rule the record forbids, and a prediction that misses a read reuses a proof the program does not have.

## Decision

1. **Two keys.** The *bucket* of a definition is its proof key with every struct that can be read by fields left as a mark. The *full* key has, in place of the mark, the positions and types of the fields read.
2. **The fields are found from the encoding.** After a definition is encoded, the symbols of the script the solver received are followed back through the types: a constant from the base it was named from, a bound leaf from the parameters of that name, a leaf of a spec fn's struct result from the result type, a selector of a datatype from the payload's type. Each field gone through is read.
3. **The entry holds what was found.** It is stored under the bucket, with the fields read of each struct the key reaches (by the key's own number of the struct, so names stay out of it) and the full key. A lookup finds the entry by the bucket, computes the full key of the current program from the entry's fields, and reuses the proof only when it equals the stored one.
4. **Where the answer is not known, the struct is whole.**
   - A symbol that cannot be followed: every struct, for that definition.
   - A struct all of whose fields are read: a value taken out of a slice as a whole brings the facts of every leaf, so a field added later would be read too.
   - Always: an enum, a recursive struct, a struct with an invariant, and every type one of those names (a datatype is declared with all of its parts).
5. **Narrower than ADR-0164 decision 2 allowed.** The element arrays of a slice of structs are one per leaf, and a query declares only the ones it reads; they are followed like any other leaf.
6. **The check is the audit.** `scripts/key_audit.py` edits types (a field added with its literals, a field retyped, renamed, the first two exchanged) and audits every reuse. The audit over the compiler's own history of type edits (ADR-0164 decision 5) is run when this is measured, and goes into the nightly run.

## Rationale

- This is the dependency file of a build tool: what a step read is written down by the step, and the next run compares that with the present inputs. The step is deterministic, so a run that finds the same inputs where the last one read them reads nothing else.
- The argument has one soft place: the encoder could take a branch on a field it then does not mention. The implementation did exactly that twice before it was kept: for slices, which the key audit found, and for datatypes holding a struct, which only the audit over the real history found (Measured). That is the reason the audits, not the argument, are the check, and the reason there are two.
- Alternatives: predicting the fields from the texts (the second rule); narrowing only the key and not looking at the query (rejected in the design session: a reused figure could differ from a recomputed one); leaving the type rows whole (88% of the re-proofs in the compiler's history came from them).
- Given up: a field inserted before one that is read moves its position, and the definitions that read it are proved again (their own text names fields by position). `bmb reads` cannot know the fields before an encoding and reports each type whole.

## Measured

- **Key audit.** 225 files, 1,396 edits that check, type edits among them: 7 differences with the first form (a field added to a struct whose elements a slice gives out whole), none after decision 4's second item.
- **One pair of the compiler's history** (`39891bce` to `f03ae656`, a type edit, 2,952 and 3,185 definitions): after the older version is proved into the cache, the newer one encodes 581 definitions again with the whole-declaration key and 261 with this one. The measurement of ADR-0164 decision 1 on this pair found 320 of 349 re-proved definitions with unchanged queries, which puts the least possible at about 261.
- **The audit over that pair** found what the key audit did not: one definition reused with another query. A built-in generic enum instantiated with a struct (`Option<S>`) declares every leaf of the struct, and the struct was read by fields. Selectors are now followed like other leaves (decision 2), which makes such a struct whole by decision 4. After that: no difference in 3,185 definitions.
