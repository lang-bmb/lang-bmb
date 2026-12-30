# ADR-0206: A program can remove an empty directory

- Status: Accepted
- Date: 2026-12-30
- Related: ADR-0091 §2 (the closed list of the system interface)

## Context

- The list has `create_dir_all` and `remove_file` and no way to take a directory away. The package manager replaces a package by a new edition file by file; a directory that the new edition does not have stayed behind, empty.

## Decision

1. **`std::fs::remove_dir(path: &str) -> Result<(), io::Error>` joins the list**, with Rust's name and meaning: it removes a directory that is empty. One that holds something, a missing path and a file are errors, with the number and the text that Rust gives.
2. **`remove_dir_all` does not.** One wrong path takes away what nobody can bring back, and a program that knows which files it wrote can remove them one by one.

## Consequences

- `remove_file` and `remove_dir` share one runtime function over `unlinkat`. The comparison with the program that rustc builds (`compiler/tests/system.rs`) covers the four cases.
