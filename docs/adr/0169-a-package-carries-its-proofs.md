# ADR-0169: A package carries its proofs

- Status: Proposed
- Date: 2026-11-30
- Related: DESIGN.md §8.1 (the proof key), ADR-0032 (incremental proof), ADR-0059 (identity by content), ADR-0159 decision 4 (proof covers the whole set), ADR-0164 and ADR-0165 (what a key reads), ADR-0166 (the key audit)

## Context

- A program that depends on a package proves the package's definitions again with its own (ADR-0159 decision 4). At the present sizes this is seconds, and the package manager proves a package once alone and once more under each caller.
- The per-definition cache already holds what would make that unnecessary: a verdict stored under a key that holds everything the definition's queries read, the solver and the limits included.
- The format a package is published in is not decided. If it is decided without the proofs, adding them later changes the format and everything that reads it.

## Decision

1. **What a package publishes may include its proof results**: for each definition, the proof key and the verdict with its resource figures, in the form the per-definition cache stores.
2. **The receiver trusts a result only by recomputing the key.** The receiving compiler computes the key of the definition as it stands in the receiver's program; a carried result is used when the keys are equal, and the definition is proved otherwise. A carried result is never used on the strength of the package's name or version.
3. **The compiler's identity is part of the key.** A result made by another compiler, solver or limit does not match and is proved again.
4. **Trust in who made the result is a separate decision.** Equal keys say that the same query was asked, not that the stored verdict is the solver's. Until a record decides how a carried verdict is authenticated, carried results are used only from sources the user's own tools wrote (a local or shared cache), and a published package's results are checked by proving.
5. **Nothing is built by this record** beyond what the cache already is. The format work belongs to the package manager and comes after the gates.

## Rationale

- The key is the right carrier because its soundness is already the thing the gate checks (ADR-0166): a result is as portable as its key is complete.
- Decision 4 keeps the claim honest: the proof gate that is "not gamed" must not become "trusts a file". Reproving is always available and is the default for anything fetched.
- Alternatives: carry nothing and always reprove (sound and simple; the cost grows with the dependency tree and is paid by every user); carry certificates the receiver checks (the principled end, and solver proof objects are not usable for these queries today); trust by version (rejected: ADR-0159 already says the version is a label).

## Consequences

- When accepted: the package manager's verification stops proving a dependency twice once it reads the cache of the package's own run. The published format reserves a place for results.
