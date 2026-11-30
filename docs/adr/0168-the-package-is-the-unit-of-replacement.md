# ADR-0168: The package is the unit of replacement

- Status: Proposed
- Date: 2026-11-30
- Related: DESIGN.md §8.1 (closed-world optimization), §8.3 and §9 R5 (replacement of definitions), ADR-0041 (the trade-off ledger), ADR-0145 (H-LIVE), ADR-0159 (a package calls a package through the package manager)

## Context

- Two things the design wants pull against each other. Closed-world optimization reads the whole program and may inline, specialise and remove across any boundary. Replacing part of a running program (H-LIVE) needs a boundary that the optimizer has not erased.
- DESIGN.md keeps replacement per definition as "one build mode" and leaves the boundary open. Until it is named, each optimization added to the compiler is free to assume there is none.
- The package manager already has a unit with a declared interface: a package, its units named apart from every other package's, its dependencies declared, its compatibility judged by contracts (ADR-0159).

## Decision

1. **The boundary that replacement may rely on is the package.** In a build that asks for replaceable packages, the compiler does not carry facts across a package boundary other than the contracts of the definitions the other side calls.
2. **The default build stays closed-world.** Without that request nothing changes: the whole set of units is one program and every optimization may cross every boundary.
3. **Inside a package there is no boundary.** Replacement per definition inside a package is not promised.
4. **Nothing is built by this record.** It constrains what is added: an optimization that could not be switched off at package boundaries is not added without a record that reopens this.

## Rationale

- The contract is already what the other side may know: a caller's proof reads only the contract of what it calls, and `bmb weaken` decides whether a new edition keeps the old promise. A replacement that is a refinement at the package's interface is then sound for every caller by the argument that makes the incremental proof sound.
- A coarser unit costs less speed than a finer one: the optimizer loses only the calls that cross packages.
- Alternatives: the definition as the unit (what H-LIVE first named; it forbids all inlining in that mode, and 83% of changed definitions keeping their contract says how often replacement would apply, not that the unit must be that small); the unit file (no declared interface, no compatibility verdict); no boundary (replacement is given up).
- Not measured: the speed lost at package boundaries, and how many real edits stay inside one package. Both are measured before anything is built.

## Consequences

- DESIGN.md §9 R5: "replacement per definition" becomes "replacement per package" when this is accepted. The H-LIVE row of the hypothesis table is restated at the package's interface.
