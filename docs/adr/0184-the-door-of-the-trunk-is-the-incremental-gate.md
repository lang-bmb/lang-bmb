# ADR-0184: The door of the trunk is the incremental gate on the merged edition

- Status: Accepted (adopted by the maintainer on 2026-12-07)
- Date: 2026-12-07
- Related: DESIGN.md §8.1 and §8.3, ADR-0065 (the commutation relation), ADR-0145 (the practice level), ADR-0166, [`../CLAIMS.md`](../CLAIMS.md) (H-COMMUTE, H-PAR, H-TRUNK)

## Context

- DESIGN §8.1 listed the commutation verdict as the way two edits are merged: when the write set of each does not overlap the read set of the other, the edits commute; when they overlap, the overlapping definitions are proved again in the merged edition. §8.3 said that this removes branches and merge queues, and gave its evidence as "the way of operating is not measured".
- The way of operating has since been measured on generated histories (H-TRUNK): two frozen histories of 1,000 commits, 1 to 16 concurrent writers, the conditions registered before the run. Deciding by the verdict let in no failing commit in 10 cells and none of 46 semantically conflicting pairs, where a text merge with build and tests let in 45. The cheapest BMB arm was not the verdict: the incremental gate run on the merged edition, batched as a merge queue, cost 0.34 to 0.37 of the cheapest Rust arm in 10 of 10 cells, and the verdict used as the gate cost 3.1 to 3.6 times that incremental gate in 10 of 10 cells. The clause "the verdict is cheaper than the whole incremental gate" is refuted.
- The relation itself stands: it is sound on 192 pairs with semantic conflicts and 113 history pairs (H-COMMUTE), and with the re-proof of overlapped definitions it gives no false conflict (H-PAR).
- So the documents named the wrong mechanism for the door. What decides whether a commit enters the trunk, at the lowest measured cost, is the gate that already exists: the incremental proof of the merged edition.

## Decision

1. **The door of the trunk is the incremental gate on the merged edition.** A commit, or a batch of commits, enters when the merged edition passes the gate; the proof keys make that gate prove only what the batch changed or what reads it. The commutation verdict is not run as a gate.
2. **The read and write sets answer a question before the merge.** Whether two pieces of work are independent can be asked from their write sets and the proof keys without merging them (ADR-0065). This is information for dividing work and for ordering a queue. It does not admit a commit.
3. **ADR-0065 stays as the definition of the relation.** Its sentences on operating a trunk by the verdict are superseded by this record. Its soundness evidence is unchanged.
4. **DESIGN §8.1 and §8.3 say this.** In §8.1 the row "Commutation verdict for edits" becomes "Independence of edits". In §8.3 the row of branches, PRs and merge queues names the incremental gate as the door and cites H-TRUNK as measured on generated histories, with the refuted clause and what is not measured. The last row of §8.3 keeps "there is no claiming": marking the definitions a piece of work has taken is not built.

## Rationale

- A claim follows its measurement. The documents described the mechanism that was designed; the measurement shows a cheaper one doing the same job with the same safety.
- Nothing is lost in safety: in the measured cells both the verdict and the incremental gate let in no failing commit. The difference is cost.
- The relation is still worth keeping. It answers "can these two be done apart" without building the merged edition, which the gate cannot.

## Consequences

- No code changes. `bmb weaken --readers` and `bmb reads` stay as they are.
- CLAIMS.md does not change for this record: H-TRUNK already records the refuted clause.
- The identity sentence of DESIGN §1 is not part of this record.
- When the compiler itself is developed on a trunk, the record of that operation (commits sent back, integration failures) is the first evidence that is not from generated histories.

## Alternatives

- Keep the text and add a footnote with the measurement: the tables would still name a mechanism that is not the one to use.
- Remove the relation from the documents: it is sound and answers a question the gate does not.
