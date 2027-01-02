# ADR-0215: A large stack without a second thread

- Status: Accepted
- Date: 2027-01-02
- Related: ADR-0091 §5 (the stack of a program with recursion), whose way of getting the stack this replaces; its size stays

## Context

- A program with recursion ran its `main` on a thread with 256 MiB of stack, and the first thread only waited for it. The C library sees two threads. From then on `malloc` and `free` take a lock for every block that does not come from the small cache of the thread, and the memory comes from the thread's own arena, which grows one page at a time.
- Copying 100,000 short texts took 1.4 times the time of the same program in Rust with that stack, and 0.9 to 1.0 times with the same stack and one thread.

## Decision

1. **`main` runs as a second context of the one thread.** The runtime maps 256 MiB (`STACK_BYTES`), reserved until touched, and enters `main` there with `makecontext` and `swapcontext`. When `main` returns, the program goes on where it was.
2. **The lowest 64 KiB of the stack cannot be touched.** Recursion deeper than the stack ends the program with a signal, as before.
3. **Without the memory, `main` runs on the stack of the process**, as before when the thread did not start.

## Consequences

- A program with recursion allocates at the cost of a program without it.
- The runtime counts on where `ucontext_t` of glibc keeps `uc_link`, `ss_sp` and `ss_size`. They are at the same places on x86-64 and AArch64. A C library without `makecontext` (musl) does not link such a program.
- Should the language get threads, a program that starts one pays for the locks, and no other does.

## Alternatives

- **Keep the thread and allow one arena (`mallopt`).** The memory then grows in larger steps, but the locks stay: no gain was measured.
- **Raise the limit of the process's stack (`setrlimit`).** The space below the stack is fixed when the program starts, so 256 MiB cannot be promised without starting the program again.
- **Change the stack pointer with assembly.** It needs a version for each processor, and the C library offers the same.
- **An allocator of our own.** It would be faster still for some programs, and is a much larger trusted part.
