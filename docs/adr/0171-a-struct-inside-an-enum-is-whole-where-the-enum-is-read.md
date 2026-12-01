# ADR-0171: A struct inside an enum is whole where the enum is read

- Status: Accepted
- Date: 2026-12-01
- Related: ADR-0170 decision 4 (where the answer is not known, the struct is whole), decision 2 (a selector of a datatype is followed from the payload's type), ADR-0164 decision 2

## Context

- ADR-0170 decision 4 makes some structs whole for every key of a program: an enum, a recursive struct, a struct with an invariant, and every type one of those names. A datatype is declared with all of its parts, so a struct inside an enum is read whole by a query that declares the enum.
- Measured over the compiler's own history (88 pairs of versions, one cache carried along), that rule re-encoded definitions whose text and whole-type key had not changed: 169 of them at one version, 211 in all. That version added an enum holding the syntax tree's structs and the port's table type. Every definition that reached those structs got another bucket key, whatever it read.
- Decision 2 of the same record already follows a datatype's selectors to the payload's type. A query that declares an enum's datatype has every selector in it, so the struct inside is read whole there by decision 4's second item (every field read).

## Decision

1. **An enum no longer makes the types it names whole for every key.** A struct inside an enum is whole for a definition whose queries declare the enum's datatype, through its selectors, as any other struct all of whose fields are read.
2. **Recursive structs and structs with an invariant stay whole for every key, with the types they name.** A recursive struct's own fields appear only as the base of its selectors (`T::T.k`), which the fields of decision 2 of ADR-0170 do not record, and an invariant is assumed wherever a value crosses a boundary.
3. This replaces the first item of the third bullet of ADR-0170 decision 4 ("an enum ... and every type one of those names"). The rest of that record stands.

## Rationale

- The rule decided by the query is the one ADR-0164 asks for: the key follows what the queries read, not a second rule over the program. The static rule was a safe stand-in written before selectors were followed.
- What is given up: nothing a query reads. A definition that does not declare the enum does not read the struct through it.
- The check is the same two audits (edits of small programs in the gate, the compiler's own history nightly), and a test that adds an enum holding a struct beside definitions that do not use it.

## Measured

- The pair where it was seen (the port at the parent of the version that added the enum, proved into an empty cache; then that version over the cache, `bmb verify --cache --stats`): 284 definitions encoded again before this record, 115 after. The 169 left out are exactly the ones whose own text and whole-type key had not changed; no definition is encoded that was not before, and the solver is asked the same 787 obligations.
- The audit of that pair (`--audit` over a copy of the cache) found one mismatch, with and without this record: a defect of ADR-0170 that this record neither causes nor fixes (ADR-0172). With ADR-0172, 0 mismatches.
- `scripts/key_audit.py`: 0 differences (1,396 edits audited: corpus 1,140, seeds 71, lib 185). `scripts/history_audit.py --pairs 2`: 0 differences.
