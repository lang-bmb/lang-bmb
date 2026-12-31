# ADR-0207: The memory limit of the solver is 256 MB

- Status: Accepted (approved by the maintainer, 2026-12-31)
- Date: 2026-12-31
- Related: ADR-0123 (the limit, and its value of 1,024 MB, which this record changes), ADR-0126 (the advisory limit), ADR-0129 (a query at the limit is asked again in a process of its own), `scripts/toolchain.env`

## Context

- A proof that does not go through takes much longer than one that does. While the package `httpdate` was written, one wrong function took 20 to 45 seconds to be refused; the proved program takes 6 seconds in all.
- The time is spent in one place. The last query about an obligation carries the definitions as quantifiers. When Z3 cannot decide it, its model finder builds sets of values to try, and definitions that call each other at a moved position (`i + 3`) make those sets grow without end. Z3 does not count this work in `rlimit`, so the query runs until its memory reaches the limit: about 16 seconds at 1,024 MB.

## Decision

`Z3_MEMORY_MB` is 256. The rest of ADR-0123 stands: a query that reaches the limit is undecided, and the limit is not raised for a proof that reaches it.

## Rationale

| Option | Verdict |
| --- | --- |
| **256 MB (chosen)** | The wrong versions are refused in 3 to 7 seconds. No proof is lost, and the heaviest proof known fits in half of it |
| 128 MB | 2 to 4 seconds, and no proof is lost, but the heaviest proof (`siphash`) needs more than 64 MB, so the room above it may be small |
| Turning the model finder off | Half a second, but proofs that rest on it are lost: 3 of 67 definitions of `glob` and 6 of 363 of `deflate` |
| 1,024 MB, as before | Every undecided query costs 16 seconds, and an author meets several for each function |

Grounds: the verdicts of 20 packages, the standard library, `gotgan` and the self-hosted compiler (3,677 definitions) were taken at 128 MB, and every definition proved at 1,024 MB is proved there.

## Consequences

- A refusal that ended at the limit names 256 MB instead of 1,024 MB. The diagnostic codes of the wrong versions are the same.
- A proof that needs between 256 MB and 1,024 MB is now undecided. None is known.
