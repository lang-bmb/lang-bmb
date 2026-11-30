# ADR-0165: A proof key holds the leaves a spec fn takes, also where it is seen only by name

- Status: Accepted
- Date: 2026-11-30
- Related: ADR-0164 (a query holds what it reads), ADR-0032 (the key holds what the encoding reads), ADR-0095 and ADR-0096 (definitions are opaque by default), DESIGN.md §8.1

## Context

- Since ADR-0164 a spec fn's SMT function takes, of its parameters' leaves, the ones its value reads, and this also holds where the proof sees the spec fn only by name. A caller's query passes exactly those leaves.
- The proof key of a definition held, for a spec fn seen only by name, its declaration and nothing of its body (ADR-0032, ADR-0063 §4). So when such a spec fn came to read another field, the caller's key stayed the same while its query changed.
- The per-definition cache then reused a proof the changed program does not have. With `h::inner(s)` reading `s.a`, a caller proved `g(x) == g(y)` from `x.a == y.a`; after `inner` was changed to read `s.b`, `bmb verify --cache` still reported the caller as verified, and a run without the cache failed it. The proof cache was not at fault (its key is the query text); the stored verdict of the definition was.
- `--audit` reports the difference. No test made that edit.

## Decision

1. **The key reads the leaves.** Where a definition's key reads a spec fn by its declaration, it also reads which parameter leaves the spec fn's SMT function takes: one mark per leaf, in the order of the leaves. The row `decl` of `bmb reads` holds the same.
2. **A generic spec fn is read by its body.** It has one row of leaves per instance, and which instances a definition's queries name is not in the definition's text alone. The key of a definition that reaches a generic spec fn holds that spec fn's nameless text with the body, revealed to the proof or not. What the proof is given does not change.
3. **What a proof may use of a spec fn it sees only by name** is its declaration and that its value does not depend on the leaves it does not take. This was so since ADR-0164 and is stated here because it is what the key now follows: changing a hidden body without changing the leaves it reads leaves every caller's key the same; changing them proves the callers again.

## Rationale

- **Cause and layer.** The key (ADR-0032 says it holds what the encoding reads). ADR-0164 changed what the encoding reads of a hidden spec fn and its rationale named only the proof cache as right by construction; the key of the per-definition cache was not brought along.
- **Alternatives.**

| Candidate | Sound | Cost |
| --- | --- | --- |
| A spec fn seen only by name takes every leaf again | Yes | a field added to a struct changes every query that names such a spec fn over it: what ADR-0164 measured is lost for them |
| The key reads the body of every spec fn a definition reaches | Yes | a hidden body's edit proves every caller again: the firewall of ADR-0032 is lost for spec fns |
| **The key reads the leaves taken; for a generic one, the body (this record)** | Yes | callers are proved again only when the set of leaves changes; for generic spec fns, at any edit of the body |
| Leave it to `--audit` | No | a build that reuses is wrong until someone audits |

- **What is given up.** For generic spec fns, the firewall: an edit of a hidden generic body proves the definitions that reach it again. A row per instance would keep it, at the price of naming instances in a key that names nothing (ADR-0063 §4); it can replace decision 2 when a measurement shows the cost.
- **Kept in step.** The marks are the table the encoder projects with (`Prog::spec_reads`), not a second computation.

## Measured

- The two programs above, plain and generic, are cases of the incremental tests of both compilers: before this record the caller was reused as verified; now it is encoded again and fails as a run without the cache does.
