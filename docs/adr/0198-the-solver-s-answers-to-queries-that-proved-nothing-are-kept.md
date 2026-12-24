# ADR-0198: The solver's answers to queries that proved nothing are kept

- Status: Accepted
- Date: 2026-12-24
- Related: ADR-0032 (the caches; its decision 2, a failed definition is not stored, stays), ADR-0063 (canonical symbols), ADR-0129 (when the memory limit is a verdict), ADR-0152 (the wall-clock backstop is the machine's), ADR-0162 and ADR-0163 (the reuse of a cached proof), `docs/threat-model.md`

## Context

- The proof cache holds proved obligations only. An obligation that is not proved is decided again by every run, with every retry and every question about its counterexample, although nothing it reads has changed.
- While a program is being written that is the common run: some definitions fail, and the edit is elsewhere. Measured over edits of programs with one definition that does not prove, between 35% and 74% of the median time of a run over the cache was spent on queries the run before had already asked with the same text. In a program where everything else is proved it is nearly all of the time.
- The answers are the same: of 889 repeated queries none was answered differently, and 89 programs printed the same bytes on every run.
- Failed definitions are not stored because their diagnostics hold positions and names of the program as it is now. That reason holds for the diagnostics, and not for what the solver said: the text it receives has no name of the program in it (ADR-0063).

## Decision

1. **What is kept is the conversation, not the verdict.** For a query that proved nothing, the commands that follow its text, from `(check-sat)` on, are kept in order, each with its answer as the solver wrote it. The solver connection repeats it. Everything above the connection (the retries, the counterexample, the diagnostics) works as if the solver had been asked, on the program as it is now.
2. **What stands for a later query:** `sat`; `unknown` with the solver's reason; the end of the process at the memory limit where that is the query's verdict (ADR-0129).
3. **What is never kept, returned or read from the file:**
   - `unsat`. A proof is stored by the proof cache alone, under the rules of ADR-0162. No file of answers can make an obligation proved.
   - a query the wall-clock backstop ended. Its answer is the machine's.
4. **The key** is made as the proof cache's: the solver's version, the memory limit that decides the query, and its text with the options and the resource limit in it.
5. **The text of a query is always sent.** An error in it is seen at its command, as without a cache; only the commands that make the solver work are answered from the record. When a command is asked that the record does not hold, or the query goes on, the solver is first asked everything it was spared.
6. **The file is `DIR/answers`.** It holds the 1,024 queries asked last, the least recent first. A run over a part of the program (`--def`) therefore leaves the answers of the rest in place, and answers nobody asks for go out as others come in. A file that would not change is not written, and none is made when there is nothing to keep.
7. **When an obligation is proved, what its queries were answered on the way is dropped.** The proof cache answers for it from then on.

## Rationale

| Option | Verdict |
| --- | --- |
| **Keep the solver's answers at the connection (accepted)** | One place, below everything that reads an answer. The diagnostics are made anew, so they fit the program as it is |
| Store the failed definition with its diagnostics | Positions, names and hints would have to be kept apart from the rest and put in again. This is what ADR-0032 decided against |
| Store that an obligation failed, and why | The counterexample is read from the model by questions that depend on the program's names and types; a verdict without them prints something else |
| Send the text only when the solver is needed | An error in the text would be seen later, or not at all, and sending is not where the time goes |
| Keep every answer | The file grows with every edit. The bound costs nothing until 1,024 failing queries are in play, and then only time |

- **The rule of decision 3 is one function in each compiler**, asked when an answer is looked up, when the file is read and when it is written. In the port its contract is proved: what stands does not say `unsat`, and the answer to `(check-sat)` that comes from the record is never `unsat`.

## Consequences

- The output of a run is the same with the record, without it, and with one another build wrote. The two compilers write the same file, byte for byte.
- A damaged or altered file can make an obligation that would prove fail, or give a wrong counterexample. It cannot make one proved. It is trusted no more than the caches are (`docs/threat-model.md`).
- The closed list of trusted steps (ADR-0163) does not grow.
- How to revert: remove `Answers` from the two caches and let the connections ask their process; the file is then ignored.
