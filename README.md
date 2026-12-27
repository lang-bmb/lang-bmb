# BMB

BMB is a programming language written by AI agents and handled with deterministic tools. Its shape follows how an agent works: an agent reads code through a map and definition-sized queries instead of files, writes one definition at a time, and gets a proof or a counterexample back instead of a test run.

- **Contracts are proved, not tested.** `requires` and `ensures` go to a proof gate (Z3). A build succeeds only when every obligation is proved: contracts, arithmetic overflow, bounds, termination. An undecided obligation or a timeout is a failure.
- **Tools instead of files.** The compiler serves a map of the program (units, definitions, call edges, effects) and reads and writes at the level of a definition, over a command line and an MCP server.
- **One compiler, written from scratch.** Parsing, checking, proof encoding and LLVM IR generation are its own code. The only external programs it runs are Z3 and clang.
- **The surface inherits from Rust and Verus.** Models have not been trained on BMB, and a familiar surface makes up for that. The semantics are stricter than either.

## Status

BMB is at version 0.x and is not ready for use outside its own development. This is version 2, restarted from nothing; the earlier line (v0.100, where verification was optional) is archived at [`lang-bmb-legacy-v0`](https://github.com/lang-bmb/lang-bmb-legacy-v0) and what is written about it does not apply here.

<!-- state:status begin (docs/state.json, scripts/docs_state.py write; do not edit by hand) -->
| Area | State |
| --- | --- |
| Language surface | Frozen at `0.1.0`. One exception since the freeze: `clone` for values that own memory |
| Proof gate | No unproved definition in the corpus, the standard library or the port |
| Standard library | 11 units, all proved: `base64`, `bytes`, `collections`, `crc32`, `intern`, `json`, `num`, `sha256`, `slice`, `str`, `utf8` |
| Self-hosting | Every command of the compiler is ported to BMB (`selfhost/`), every definition proved, output byte-identical to the Rust compiler. Built by itself through its own proof gate, the whole compiler reaches a fixed point: stage 1, stage 2 and stage 3 are the same executable byte for byte, checked on every commit. The jobs of the gate that ask a compiler pass through stage 2, run every night (one job, the touch audit, needs an instrument only the Rust compiler has) |
| Performance | 7 baseline benchmarks (small loops) at 0.94 to 1.05 times safe Rust; 7 ported packages at 0.5 to 1.8 times the Rust originals, and 6 times where the original uses the SHA instructions of the CPU; stripped binaries about 1/20 the size |
| Claims about agents | Measured, with what was refuted: see [`docs/CLAIMS.md`](docs/CLAIMS.md) |
| Ecosystem | Not open. A package manager ([`gotgan`](https://github.com/lang-bmb/gotgan)) and official packages ([`bmb-packages`](https://github.com/lang-bmb/bmb-packages)) are built as working material for development and measurement, and are not declared usable by others until the claims they rest on are measured |
<!-- state:status end -->

The plan and where the work stands on it are in [`docs/ROADMAP.md`](docs/ROADMAP.md).

## Documents

| Document | Content |
| --- | --- |
| [`docs/DESIGN.md`](docs/DESIGN.md) | The settled design: definitions, premises, principles, language surface |
| [`docs/reference/`](docs/reference/) | Language reference and the conformance tests that follow it |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | Stages, decision gates, current position, plan |
| [`docs/CLAIMS.md`](docs/CLAIMS.md) | Each claim, its state, the evidence |
| [`docs/adr/`](docs/adr/) | Decision records (ADRs) |
| [`docs/diagnostics.md`](docs/diagnostics.md) | Diagnostic codes |
| [`docs/rust-habits.md`](docs/rust-habits.md) | Rust habits BMB rejects or runs differently, with the code and the fix |
| [`docs/threat-model.md`](docs/threat-model.md) | What a verdict states, what it trusts, and how to check the solver's input and the proof caches |
| [`compiler/README.md`](compiler/README.md) | Using the compiler; surface rules |

Benchmarks, their harnesses, frozen task sets, result rows and measurement reports are in [`bmb-bench`](https://github.com/lang-bmb/bmb-bench).

## Build

Requires a Rust toolchain, Z3 and LLVM (clang). The versions are pinned in `scripts/toolchain.env`; `scripts/setup.sh` installs them.

```sh
scripts/setup.sh
cargo build --release
target/release/bmb doctor
target/release/bmb verify tests/run/fn_values.bmb
```

`bmb` with no arguments lists the commands.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
