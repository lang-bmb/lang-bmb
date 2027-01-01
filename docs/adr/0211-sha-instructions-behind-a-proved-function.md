# ADR-0211: The processor's SHA instructions stand in for a proved function

- Status: Accepted
- Date: 2027-01-01
- Related: ADR-0092 (the standard library is proved BMB), ADR-0113 (the port), `docs/threat-model.md`

## Context

- `std::sha256` took 6.4 times the time of Rust's `sha2`, and what stands on it (HMAC) as much. Rust's crate uses the SHA instructions of x86-64. By count of ordinary instructions the two were within 1.35.

## Decision

1. **A call of `std::sha256::compress` goes to `@bmb_sha256_compress`.** It asks the processor once (`cpuid`) whether it has the SHA instructions. If it has, a function written in LLVM IR (`SHA256` in `compiler/src/codegen/text.rs`) compresses the block; if not, the proved body runs. Language, contract and proof are as before.
2. **That the two agree is tested, not proved.** `std_sha256_instructions_agree` (`compiler/tests/stdlib.rs`) runs one program twice, once told that the processor has no such instructions, and compares both with a third SHA-256, over every length up to 300 bytes and random longer messages. On a machine without the instructions it compares only the proved body.
3. **This is one named exception, not a mechanism.** No attribute lets a program or a package replace a proved body. A second case is a second decision.

## Consequences

- `std::sha256` takes 1.3 times the time of Rust's on a processor with the instructions.
- The trusted part of the code generator grows by this function (`docs/threat-model.md`).

## Alternatives

- **The instructions as built-in functions, with `compress` proved on top of them.** Less is trusted, and other instructions could follow. It needs functions marked with the processor features they use, a rule that such a function is called only after the processor was asked, and vector values: three additions to the language for one caller. Callers of `std::sha256` would not notice a later change to it.
- **Leave it.** The library stays proved without exception, at 6.4 times the time.
