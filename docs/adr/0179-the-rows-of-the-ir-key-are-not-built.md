# ADR-0179: The rows of the IR key are not built

- Status: Accepted (decided by the maintainer on 2026-12-05)
- Date: 2026-12-05
- Related: ADR-0175 (a key is taken from its entry while its rows are unchanged; this record closes its order at step 4 and withdraws its decision 4), ADR-0176, ADR-0032

## Context

- ADR-0175 took the proof key from the cache entry of a definition whose rows are unchanged (its steps 3 and 4, both done). Its decision 4 said the IR key is taken the same way, by a line of kind `S`; that was stated and not designed to the byte, and nothing of it is built.
- ADR-0175 set a line for its own steps: they are taken only if writing the keys of unchanged definitions is 30% or more of the instructions of a warm run with nothing changed, over the compiler written in BMB (decision 7.2).
- Measured after step 4, same program (3,644 definitions), warm cache, nothing changed:
  - `bmb verify --cache` (22.1 G instructions): the front end 55.7%, the proof path 37.7% (lookup 17.8%), all hashing 9.5%. It computes no IR key.
  - `bmb emit-llvm --cache` (43.9 G instructions): writing the IR keys again (`Session::with_ir`) 26.6%; the front end 28.2%, the proof path 19.3%, code generation 10.6%.

## Decision

1. **Decision 4 of ADR-0175 is withdrawn: the IR key keeps being written from the texts in every run that lowers.** No line of kind `S` is added and the cache format does not change for it.
2. **ADR-0175 is complete at its step 4.** What it leaves is the cost of reading and checking the whole program in every run, which no row removes.
3. **That cost is input to the design of a resident index** (a process that holds the checked program between commands), which is taken up after the measurements that decide the language's direction, not before.

## Rationale

- 26.6% is below the line ADR-0175 set for itself, and it is the share of one command; the most it could save is about a quarter of a warm `emit-llvm`. The commands the health baseline tracks (`verify` over a warm cache, at two sizes and over the port) hold no IR key and would not move.
- The rows of the proof key cost a format version, a shadow stage, an audit over the compiler's history, and that audit found a defect of the key (ADR-0176). A second kind of row is the same surface again for a smaller return.
- After step 4 the largest share of both commands is the front end. A row cannot remove it; a process that keeps the checked program can.

## Consequences

- `--recompute-keys` on `emit-llvm` and `build` compares proof keys only, as it does today.
- The profile is of the Rust compiler and of one program. A generated program without structs has cheaper keys, so its share is expected to be lower; it was not profiled.
