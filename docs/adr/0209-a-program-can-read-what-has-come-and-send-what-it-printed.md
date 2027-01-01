# ADR-0209: A program can read what has come, and send what it printed

- Status: Accepted
- Date: 2027-01-01
- Related: ADR-0091 §2 (the closed list of the system interface, which names `flush` and did not have it)

## Context

- Standard input is read by the line (`read_line`) or to its end (`read_to_end`). Both wait until they have all they ask for, and what is printed is kept until the program ends or the buffer is full.
- A program that answers over a connection cannot be written so. An HTTP request over a connection that stays open has no end of input behind it, and its body is not made of lines: the program waits for bytes that the other side will send only after the answer.

## Decision

1. **`std::io::read(buf: &mut Vec<u8>, max: usize) -> Result<usize, io::Error>` joins the list.** It appends at most `max` bytes of what has come, waits only when nothing has, and gives how many it appended; `Ok(0)` is the end of the input, or `max == 0`. This is Rust's `Stdin::read`, with an appended `Vec` in place of a slice, as `read_to_end` has.
2. **`std::io::flush()` joins it too.** What was printed goes out now. It gives no result: a standard output that is closed ends the program as a failed `print_str` does (ADR-0091, what was confirmed during its implementation).
3. **The three functions that read may be mixed.** They share one buffer, and each takes up where the one before stopped. So libc's `stdin`, which does not say how much it holds, is not used any more.

## Consequences

- The proof knows of a `read` what it knows of `read_to_end`: `buf` is some `Vec<u8>` afterwards, and nothing of what was in it before. A program that needs its old contents reads into a new `Vec`.
- A server of one connection at a time can be run behind a program that takes the connections (`inetd`, `socat`). Sockets are not part of this decision.
- `compiler/tests/system.rs` sends a program one piece after another and waits for each answer before it sends the next; the comparison with the program that rustc builds covers the other two functions as before.
