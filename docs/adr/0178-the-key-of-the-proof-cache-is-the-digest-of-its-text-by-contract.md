# ADR-0178: The key of the proof cache is the digest of its text by contract

- Status: Accepted (approved by the maintainer on 2026-12-05)
- Date: 2026-12-05
- Related: ADR-0163 decisions 2 to 4 (the steps read after the reuse of a cached proof was proved; this record amends them), ADR-0162 decision 3 (the closed list), ADR-0177 (a specification names the result of a pure executable function), ROADMAP.md layer 9

## Context

- ADR-0163 put ten steps on the closed list of what the self-proof trusts by reading. The second of its five was: "the key of the proof cache is the SHA-256 of the framed text, and two texts do not share a digest". Its decision 4 said this step falls to a contract once a specification can name the result of a pure executable function.
- ADR-0177 gave that. The contract of `cache::key_from` in the compiler written in BMB now says what the key is: `k == sha256::hex(material(version, memory_text(memory_mb).as_str(), encode_query::canonical(query).as_str()).as_bytes())`. It is proved with the port, and it cost nothing measurable (ADR-0177, Consequences).
- The step had two halves. The first is about the program: which function of which text the key is. The second is about the digest: that two texts do not share one. Only the first is something a contract can say.

## Decision

1. **The first half of the step is proved and leaves the list.** That the key is `sha256::hex` of the text `material` frames of the solver's version, the text of the memory limit and the canonical query is the postcondition of `cache::key_from`. With the two proof functions of ADR-0163 (the framed text holds those three and no byte more, and reads back one way), the chain from "what was read" to "the bytes that are hashed" has no step that is read.
2. **The second half is an assumption, named apart from the steps.** "No two texts that are keyed share a digest of `sha256::hex`" is not a step of the program that a reader checks in its text, and it is not a statement a contract could make: as a statement about all texts it is false (there are more texts than digests). It is the assumption every content-addressed store makes of its hash. It stands in this record as the one assumption of the proof of reuse, and is not counted among the steps.
3. **The closed list is nine steps.** The five of ADR-0162 decision 3 and four of ADR-0163 decision 2 (its first, third, fourth and fifth). Layer 9 closes with these or fewer, and with the assumption of decision 2.
4. **The gate holds the contract in place.** `scripts/trusted_steps.py steps` fails when `cache::key_from` no longer carries that postcondition, or when `cache::key` (which reads the version and the limit from the world and so cannot be named in a specification) is anything but the one call of `key_from`. As the script's other checks, this is a check of the text that keeps the list from growing without a record.

This amends ADR-0163 decision 2 (its second step), decision 3 (ten becomes nine) and decision 4 (one of the two steps to be shortened is done; the other, the hit arm, stays as written there).

## Rationale

- **Why split the step.** Left whole, the step would hide that its program half is now proved, and removing it whole would hide an assumption. A list that bounds the unproved area should say each as what it is.
- **Why the assumption is not on the list.** The list is of places in the program where a reader must check that the text does what the chain needs; the gate can find most of them by a check of the text. Collision resistance has no place in the program to read. Counting it as a step would mix unlike things, which is why ADR-0162 chose a list over a number.
- **What "equal inputs give equal keys" rests on now.** The result of `key_from` is a function of its arguments (its effects are within `alloc`, ADR-0177), and the contract says which one. Before, that sentence was the step.
- **That `sha256::hex` computes SHA-256** is not claimed by the contract and is not needed by it: the chain needs a function of the text without collisions among the texts keyed, whatever its name. That the function is SHA-256 is tested (the standard vectors in `tests/lib_run`, and the cache files of the two compilers are byte-identical).

## Consequences

- The roadmap's layer 9 sentence says nine steps and names the assumption.
- A change of the key's material (another part, another framing) changes the contract of `key_from`, and the gate's check of the text fails until this record's successor says what the key is.
- The first step of ADR-0163 (an obligation counts as proved without an answer only in the hit arm) is the remaining one of the two that its decision 4 marks to be shortened.
