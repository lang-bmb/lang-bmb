# ADR-0193: The official packages are headed for callers in the languages models already write

- Status: Accepted (adopted by the maintainer on 2026-12-11)
- Date: 2026-12-11
- Related: ROADMAP.md (the rule "The ecosystem comes last", gate E), ADR-0142, ADR-0143, ADR-0155, ADR-0156, ADR-0181

## Context

- Gate D judged the economic premise and did not show it ([ADR-0181](0181-gate-d-the-economic-premise-was-not-shown.md)): histories of changes on the compiler twins cost 1.65 times Rust's tokens. The cost of writing is accepted by design, and the question since is where it is recovered.
- Whoever writes BMB pays that cost each time, and part of it is the cost of a language no model was trained on. Nothing measured so far says the cost falls with use.
- What is shown does not pass through a model's writing: the gate was not gamed (0 of 13 impossible tasks, 0 of 38 contract changes), the call sites a contract change breaks are named exactly, and a large codebase is understood at a fraction of the tokens.
- Packages are already built as working material ([ADR-0156](0156-packages-as-working-material-before-gate-e.md)): five small libraries ported from existing ones, every definition proved, each judged by its origin's tests. That record says what they are built from and how they are judged. It does not say whom they are for.
- A library is written once and called many times. A program that calls it is written in whatever language its author, or its author's model, writes best.

## Decision

1. **The destination.** The official packages are built to be called from programs in the languages models already write, Rust first. The picture the package work is held against is: the essential small libraries, proved here, called from there. The writer of a package pays the cost of BMB once; a caller does not write BMB.
2. **What this asks of a package now.** Its public definitions carry functional contracts, since the contract is what a caller outside the language is given in place of the proof. Which library is built next is chosen by what callers in those languages need, not only by what the compiler's development needs.
3. **Nothing is built by this record.** No binding, no calling convention, no generated wrapper and no registry. The shape of the layer between a proved library and its caller is a later decision, with a minimal experiment before it.
4. **Gate E is unchanged.** Declaring a package usable by others still waits for the measurements gate E names. Until then the repositories say that they are working material.
5. **The first horizon is unchanged.** Programs written whole in BMB under the proof gate, and the compiler that builds and proves itself, stay the present roadmap (ADR-0155). This record adds where the packages are headed; it takes nothing from that.

## What is not claimed

- That a proved library keeps what was proved when it is called from another language. A precondition is the caller's duty, and a caller outside the proof gate is not checked by it: the boundary is a trust boundary, where tests and checks remain (DESIGN.md, the scope of what proof replaces). Whether the layer checks preconditions at run time, and what that costs, is not measured.
- That a model calls such a library correctly from its contract. Not measured.
- That the cost of writing a package in BMB is recovered by its calls. The count of calls that would recover it is not known.

## Rationale

- The measured cost sits with the writer and the shown results sit with the gate. A library separates the two: the writer is one, the callers are many, and what the callers receive is the result of the gate.
- It needs no claim that has been refuted. It does not need an agent to write BMB at the cost of Rust.
- It gives the package work a criterion it lacked: a package is worth building when it is worth calling.
- Alternative: leave the packages as working material with no destination. Rejected: the choice of the next package and of how much contract its interface carries then has nothing to be held against.
- Alternative: wait for models to learn the language from a growing body of code. Not chosen as the destination: it depends on what others do, and no measurement supports it yet.
- Alternative: decide the shape of the binding now. Rejected: nothing about it is measured, and gate E's rule holds.

## Consequences

- ROADMAP.md says where the package work is headed.
- Before anything is built on this, a claim is registered with its line of refutation, as for any claim that distinguishes BMB. Candidates: the run-time cost of checking a public definition's preconditions at the boundary, against the origin library; and whether a caller written by a model in Rust uses the library within its contract.
- A record that decides the shape of the layer supersedes decision 3.
