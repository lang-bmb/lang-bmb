# ADR-0212: The SHA stand-in takes a run of blocks

- Status: Accepted
- Date: 2027-01-01
- Related: ADR-0211 (the stand-in; its decisions 2 and 3 stay as they are), `docs/threat-model.md`

## Context

- ADR-0211 replaced `std::sha256::compress`, one block a call, and `digest` copied the whole message to pad it. What was left over Rust's `sha2` was 1.32 times the time. Without the copy it was 1.48: the hash value went through memory between blocks, and each block waited for it.

## Decision

1. **The function replaced is `std::sha256::compress_run`**, the compression of one block or more; its body is a loop over the proved `compress`. `@bmb_sha256_run` asks the processor and calls `@bmb_sha256_blocks`, which keeps the hash value in registers from block to block.
2. **`digest` reads the whole blocks of the message in place** and pads only what is after them.

## Consequences

- 1.06 times the time of Rust's on a message of one megabyte. `digest` allocates at most 128 bytes instead of the length of the message.
- The stand-in now also holds a loop: the test that compares it with the proved body and a third SHA-256 (`std_sha256_instructions_agree`) runs over messages of many blocks, as before.

## Alternatives

- **Keep the copy and the single block.** Simpler by eight lines of the code generator, at 1.32.
