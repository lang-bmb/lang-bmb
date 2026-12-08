# ADR-0180: Functional theorems are not a closing criterion of layer 9 until the specification side can carry them

- Status: Accepted (adopted by the maintainer on 2026-12-06)
- Date: 2026-12-06
- Related: ADR-0153 decision 6 (what layer 9 closes on), ADR-0162 and ADR-0163 (the named properties and the steps read), ADR-0177 (a specification names the result of a pure executable function), ROADMAP.md layer 9

## Context

- The compiler written in BMB is proved for safety (ranges, overflow, termination) and for three named properties of the proof gate. Almost nothing in it says what a function computes. Whether layer 9 should also close on functional theorems was to be decided after one theorem's cost was measured.
- The theorem measured: the escape of a cache line reads back (`incremental::escape`, `escape_path`, `unescape`). It is proved and is in the compiler.
- Measured: the specification and proof aid are 3.2 times the lines of the two bodies; the two loops stand by 36 assertions (13 after minimization, see [ADR-0185](0185-the-round-trip-theorem-stands-by-13-assertions.md)); the proof takes 61 times the solver resource of the safety proof of the same bodies, and 8.1% more for the whole compiler; of 54 mutants of the two bodies, the safety specification rejects 38 and the theorem all 54.
- The two conditions written before the measurement for "the cost is large in today's language" (more than 3 times the body, or standing only by a chain of assertions) both hold.
- Where the cost came from, in order of weight: the composition `unescape(escape(s)) == Some(s)` cannot be written as one sentence (a result symbol has no contract in a proof function, and no code calls both); there is no ghost value, so the reader's contract cannot speak of the text that was written and each direction needs a model of its own with induction lemmas between them; facts about a buffer are not kept across an append without being asserted again.

## Decision

1. **Layer 9 does not close on functional theorems.** Its conditions stay those of ADR-0153 as ADR-0162, ADR-0163 and ADR-0178 read them.
2. **The theorem that is proved stays**, as the one measured instance, and its cost is what a second measurement is compared with.
3. **The measurement is repeated when the specification side changes**: when a proof function can use what an `ensures` says of a result symbol, or when a ghost value can be passed. The same theorem is written again, and if it then costs less than twice its bodies without a chain of assertions, a record proposes the round trips of serialization (the cache line, the cache entry, the table of reads) as a criterion. (What was tried before such a change, without changing the language, and what it gave: [ADR-0187](0187-prover-automation-did-not-bring-the-round-trip-theorem-under-its-line.md).)
4. **The candidates that need a model of the printer or the encoder** (`fmt` idempotent, `parse ∘ fmt = id`, the soundness of the keys) stay measured by tests, fuzzers and audits.

## Rationale

- The theorem is worth having: it rejects 16 mutants that safety accepts. The question is what it costs to require many of them now.
- At 3.2 times the body and 61 times the solver resource, requiring the three serialization round trips would add a proof burden to every change of those functions that the language is about to make smaller. Requiring it first would fix today's detours in the compiler.
- The two gaps that carry most of the cost are gaps of the specification-side surface (no ghost variable, no specification function with a premise, no contract of a result symbol inside a proof function), so the next measurement has a date: after that surface is revised.

## Open

- One theorem, written once. A second author or a second theorem may give other numbers.
- Whether "less than twice the body" is the right line for decision 3.
