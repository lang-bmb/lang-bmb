# ADR-0175: A key is taken from its entry while the rows it was written from are unchanged

- Status: Accepted
- Date: 2026-12-03
- Related: ADR-0032 (the per-definition cache and its keys), ADR-0063 §4 (no names in a key), ADR-0170 and ADR-0174 (the bucket, the full key and the fields an entry holds), ADR-0166 (the key audit), ADR-0163 (the steps read in the proof of reuse), ADR-0113 decision 2 (both compilers in one commit), ADR-0173 (a change the port already matches), ADR-0150, DESIGN.md §8.1

## Context

- A run over a warm cache writes the proof key and the IR key of every definition again before it looks anything up. The work follows the size of the program, not the edit (Measured): with nothing changed, computing keys is 57% of the instructions of `bmb verify --cache` on a generated program of 7,940 definitions and 75% on the compiler written in BMB, where that command takes 65.6 s and `bmb check` 2.65 s. With ten times the definitions the generated program costs eleven to twelve times as much.
- Most of that work is not the writing of keys as such. On the compiler written in BMB, 42% of the run writes the same texts of recursive-component members again for every key, and 42% computes one table of the program's types four times; on the generated program a third of `verify --cache` computes IR keys it does not read. These are repeats, removable with every key unchanged (one was removed in an experiment: 66.6 s to 32.7 s). What is left for this record is the writing of the keys of definitions that did not change: an estimated quarter to a third of a warm run once the repeats are gone.
- A key is a digest of texts: the definition's own, and what its queries read of each item it reaches (ADR-0032, ADR-0063 §4). A text is written again for every key that reaches its item. When no text a key was written from has changed, writing it again gives the key the entry already holds.
- Every defect of the keys so far was a read the key did not hold (ADR-0165, ADR-0170 as first built, ADR-0172, ADR-0174). A scheme that does not write a key trusts the list of its reads once more. Where that list comes from is the decision.

## Decision

1. **A row is a by-product of writing a key.** The function that writes the reads of a key (`incremental::nameless_reads` in both compilers) gives, for each text it writes, a *row*:
   - the item: its kind and full path (a definition, a type, or a trait method by its trait's path and its name);
   - the branch taken for it: `body`, `caller`, `decl`, `decl reads`, `whole rule`, `whole enum`, `whole read`, `fields` with the positions, `method`, or `member` (a member of the recursive component that nothing reaches, written with references erased). Most are the names the touch audit already reports;
   - a digest: SHA-256 over the branch, the text as that same call writes it with each reference as kind and full path where the key has its number, and the references and fields the printer asked for, in the order asked. Writing references by path is a third way beside the key's numbers and the erased form (`fmt::Resolve` in the Rust compiler, a mode of `fmt::Printer` in the port); fields and variants stay positions.

   Before them comes the *context row*: a digest of the key's head (solver version, memory limit, query header), the paths the definition's context reveals, and the member paths of its recursive component.

   No rule of its own computes a row. The rows of `bmb reads` are not these rows: a separate loop writes them from qualified texts, with every type whole.
2. **The entry holds the rows.** A line of kind `R`, under the definition's path and its bucket like the `P` line, holds the *rows digest* (SHA-256 over the row digests in order) and, in the key's order, each row's item and branch. The rows are those of the last writing of the full key (ADR-0174 decision 2), with the masks the entry stores. Row digests themselves are not stored: the comparison is all or nothing.
3. **Lookup.**
   - A row's digest in the current program is computed on first use and kept for the run, by item, branch and mask.
   - For a definition with an `R` line: the context row is computed; then, for each stored row in order, the function of decision 1 is asked for that item in this definition's context with the entry's masks. If each branch is the stored one and the digests give the stored rows digest, the definition is *clean*: its bucket is the key of the line and its full key the one in the `P` line, and neither is written.
   - Otherwise the definition is *dirty*: its keys are written as before this record, the entry is looked up by them (so a renamed definition still finds the entry of its old name, ADR-0063 §4), and the `R` line is written again with the result that is used or stored.
   - A definition without an `R` line is dirty.
4. **The IR key the same way.** Its rows are named already: the definition's source text and qualified text, the caller text of each callee, the text of each definition its search for types reads, the line of each type, and the path-like words it looked up and found no definition or type for (so that a definition added later under such a path changes a row). A line of kind `S` holds them. The Rust compiler computes IR keys only in a run that lowers, as the port does.
5. **The comparison is in the gate from the first commit.** `--recompute-keys` (on `verify`, `emit-llvm` and `build`, in both compilers) writes every key as before this record and compares it with the key taken from the entry; a difference is listed in `--stats` (`key_mismatches`) and fails the command.
   - The key audit and the audit over the compiler's history (ADR-0166, ADR-0170 decision 6) run with `--audit --recompute-keys`. They report, per run, the clean definitions (a recomputed key that differs: the check fails) and the dirty ones whose key did not change (the cost of the rows being wider than the key: names).
   - The key audit gets an edit for every branch and for the context row (ADR-0166 decision 4): a callee's contract; the body of a revealed spec fn; the declaration and the leaves of a hidden one; a field read, not read, and one that brings an invariant; an impl added to a trait; **a body edit that brings a definition into another's recursive component**; a definition added that changes what a name means; a rename (rows change, the key does not: the entry must still be found).
   - A power rule of the gate drops one row (the component from the context row) and must see the audit fail.
   - The cache files of the two compilers stay byte-identical; the cases that compare them cover the new lines.
6. **The cache format becomes v5.** A file of another version is not read and is rebuilt once (ADR-0032). The proof cache is unchanged.
7. **Order.**
   1. First, what needs no new format (keys byte-identical; see Measured): the erased text of a component member written once per run; the table of the program's enum instances computed once per run (it is computed for each `Keyer` and twice more for the encoder), and one `Keyer`; IR keys, and the digests of the rows of `bmb reads`, only in a run that reads them; the search of an entry by key through an index. Then the shares are measured again.
   2. **The condition.** Steps 3 and 4 are taken only if, after step 1, writing the keys of unchanged definitions is still 30% or more of the instructions of a warm `verify --cache` with nothing changed, over the compiler written in BMB. That is the line this record was written under, applied to what this record removes. Below it, the record is rejected with the measurement, and the cost that is left is taken up where it is.
   3. Rows in *shadow*: both compilers write the `R` and `S` lines and compare under `--recompute-keys`, and no key is taken from an entry yet. The audits of decision 5 run over the corpus, the library, the port and its history.
   4. With no difference there, keys are taken from clean entries: both compilers in one commit (ADR-0113 decision 2).

This amends ADR-0032 (what an entry holds, and that every key is computed in every run) and ADR-0170 decision 3 (a lookup computes the full key of the current program only for a dirty definition). What a key holds does not change: no key of this record differs from the key of ADR-0174.

## Rationale

- **Why equal rows give the equal key.** A key's text is its head, the texts of its reads in order of first reference, and the line of its component. Take a stored entry whose rows all compare equal now. The first read is the definition itself. A text written with references by path and one written with the key's numbers come from one call of one printer, which asks the same references in the same order whatever it is answered; so equal rows so far give the same next references, the same numbers, and the same text. The branch for an item is recomputed now by the function that chose it then, and is in the row. The members of the component that nothing reaches are ordered by their erased text and path, both in rows. Head and component are the context row. So the key written now would be the stored one.
- **Where this can be wrong.**
  - *The printer is not blind to the answer.* If a text depended on what a reference was written as (not only on which reference it is), the path form and the numbered form could differ in more than the references. Nothing does so today; nothing prevents it.
  - *A fact that moves the key through no text.* One was found while this record was written: an executable member of a recursive component is read by its caller surface, so a body edit elsewhere can enlarge a definition's component while no text its key reads changes. The component is therefore in the context row. Another such fact would be reused wrongly; the comparison of decision 5 is the check for it, and the edit above is in the audit because the argument first missed it.
  - *The function is asked in another setting.* At lookup the function of decision 1 is called for one item, not inside a whole writing. It must be the one function, taking the definition's context and the masks as the writing does; a copy of its branch logic would be the second rule.
  - *Names the IR key looked for and did not find* are a row (decision 4) because the argument for the proof key does not carry over: the IR key's reads are found by words of a text, and a word resolves by what the program holds.
- **The proof of reuse.** The port proves that a hit is given only under a key the session holds and the store keeps (ADR-0163). A clean definition's key is the entry's own, so that contract would hold of it by construction and say nothing. The port states the clean arm as a contract of its own: the key of an entry is taken only where the rows digest computed now equals the stored one. The read step "the per-definition key covers everything the encoding reads" of the closed list (ADR-0162 decision 3, ADR-0163 decision 2) gains "and equal rows give the key the entry holds", measured by the comparison of decision 5. The list stays at ten steps.
- **Repeats first, then shadow.** A repeat is removed with every key and every byte of output unchanged; taking a key from an entry adds a relation that is argued and audited, not proved. So the first is done before the second is weighed (decision 7, steps 1 and 2), and the measurement of the second is then not mixed with the first. The rule that a narrowing is not kept before its check holds its edit (ADR-0166 decision 4) is applied before the saving exists: step 3 costs time on every run and saves none, and it is where a missing row shows without a wrong reuse.
- **Alternatives.**

| Candidate | Sound | Cost follows | Why not |
| --- | --- | --- | --- |
| Only step 1 of the order | as today | the program | removes the larger part of today's cost (Measured) and leaves every key written on every run. It is what remains if the condition of step 2 is not met |
| Rows from `bmb reads` | by a second rule | the program, once | what a key reads would be written twice, by two loops; each defect of the keys was that |
| **Rows from the function that writes the key (this record)** | by the argument above and the comparison | the program, once: reading, checking, one text per item and branch, the rows compared | |
| Stored row digests and a reverse index (item to the definitions that read it) | the same | the same, and the comparing follows the edit | more bytes per entry; taken up when comparing rows shows in a profile |
| One fingerprint per source file or unit | yes | every definition of an edited unit, and of the units that name it | coarse: a body edit dirties what only reads the contract |
| A resident process that keeps the keys in memory | needs the same rows to know what an edit changes | the edit | a larger change, and the answer of a resident process must equal a fresh one's; this record is what it would be built on |

- **What is given up.** The entry grows by the items and branches of each key. A rename makes its readers dirty: their keys are written, and are found unchanged. Step 3 of the order makes every run slower until step 4.
- **What this does not do.** Reading and checking the program stay in every run and follow its size: `bmb check` alone is a quarter of a warm `verify --cache` on the generated program (Measured). A cost that follows only the edit needs the checked program kept between runs, which is not decided here.

## Measured

The Rust compiler at `0cc69013`, release build, one machine. Programs: two generated ones (795 and 7,940 definitions with a status; the larger has 10,500 definitions and no struct) and the compiler written in BMB (3,810 definitions, 3,611 with a status). Every run is over a warm cache; CPU seconds are user and system time of the command, medians with the range; instructions are callgrind's, one run each, on the same sources built with line tables.

- **Cost against size** (generated programs, ten commits of a recorded history, five runs each):

| Command | 795 definitions | 7,940 definitions | Ratio |
| --- | --- | --- | --- |
| `check`, nothing changed | 0.083 s (0.075 to 0.116) | 0.879 s (0.809 to 1.010) | 10.6 |
| `verify --cache`, nothing changed | 0.282 s (0.261 to 0.374) | 3.537 s (3.362 to 3.832) | 12.5 |
| `emit-llvm --cache`, nothing changed | 0.321 s (0.290 to 0.403) | 3.962 s (3.753 to 4.243) | 12.3 |
| `verify --cache`, after a commit's edit | 0.336 s (0.264 to 0.430) | 3.666 s (3.471 to 4.091) | 10.9 |
| `emit-llvm --cache`, after a commit's edit | 0.375 s (0.289 to 0.490) | 4.173 s (3.842 to 4.459) | 11.1 |

  A commit's edit encodes 0 to 5 definitions again and adds 0.13 s to `verify` at the larger size. The rest does not depend on the edit.
- **The share of the keys, generated program of 7,940** (`verify --cache`, nothing changed, 21.57 G instructions): `Session::keys` 11.25 G (52.2%), the second `Keyer::new` that `verify_pass` builds 1.01 G (4.7%). Of the 11.25 G: writing the proof keys 2.88 G, `Keyer::new` 1.01 G, and 7.36 G for the IR keys and the rows of `bmb reads`, neither of which `verify` reads. `emit-llvm --cache` (24.17 G): `Session::keys` 46.6%.
- **What is left without any key work, same run:** 9.30 G (43%): reading, parsing and checking 4.65 G, loading the cache file and checking its line digests 1.29 G, lookups 2.07 G, the encoder's preparation 1.10 G, the rest 0.20 G. Of the lookups, about 1.7 G is the search of the whole store by key for each of the 2,560 definitions that have no entry (a spec fn without obligations): 38.6 times the 795-definition figure for ten times the definitions.
- **The compiler written in BMB:** `check` 2.65 s (2.62 to 2.78), `verify --cache` with nothing changed 65.6 s (64.6 to 71.1), every definition reused. A key of this program reads 34.0 rows on average (the generated program: 6.6), and one writing of a key costs about 30 M instructions (the generated program: 0.27 M).
- **The share of the keys, the compiler written in BMB** (`verify --cache`, nothing changed, 452.3 G instructions): `Session::keys` 179.5 G (39.7%), the lookups' second writing of the full key for the 2,075 entries that hold fields 111.5 G (24.6%), the second `Keyer::new` 50.0 G (11.1%): 75.4% together. By cause:

| Cause | Instructions | Share |
| --- | --- | --- |
| The erased texts of the members of a recursive component that a key has not reached, written again for every key and every turn of its loop (589,242 texts) | 190.2 G | 42.1% |
| `verify::enum_dts`, four times in a run (once per `Keyer`, once for the encoder's program, once for its datatypes) | 189.3 G | 41.9% |
| The rest of writing keys | 34.6 G | 7.6% |
| IR keys and the rows of `bmb reads`, which `verify` does not read | 16.0 G | 3.5% |
| Reading, parsing and checking | 12.2 G | 2.7% |
| Everything else | 9.9 G | 2.2% |

- **One repeat removed, as an experiment** (the erased text of a member kept by its path for the run; a patch of one function, not part of any commit): `verify --cache` over the compiler written in BMB, nothing changed, 66.6 s (66.4 to 67.5) before and 32.7 s (31.9 to 32.8) with it, five runs each in turn. The output of `bmb reads` is byte-identical on both programs, and the cache the unpatched compiler wrote is reused whole (3,611 of 3,611) once its header names the patched build.
- **What this record would then remove** (an estimate by subtraction, not a measurement): with the four repeats of step 1 gone, writing keys is about 35 G of about 104 G on the compiler written in BMB (a third) and 2.9 G of about 11.5 G on the generated program (a quarter). `Keyer::new` stays in every run (Open): on the compiler written in BMB that is one `enum_dts`, 47 G.
- **The fact outside the texts** (Rationale): in a unit where `a` calls `b` and `b` calls `c`, making the body of `c` call `a` changes the key of `a` (`bmb reads`), and of its rows only the component's; the rows of its own text and of `b`'s caller surface keep their digests.
- **ADR-0174 and the fixed cost.** The compiler before it (`fe3871df`) and with it, each over its own warm cache of the same program, nothing changed: 21.55 G against 21.57 G instructions on the generated program (+0.11%), 66.5 s against 65.6 s on the compiler written in BMB (inside the spread of five runs). The repeated writing of ADR-0174 decision 2 runs when a result is stored, not at a lookup.
- **Not measured:** the cost of the rows themselves (one text per item, branch and mask in a run, and the comparison). Step 3 of the order measures it before any key is taken from an entry.

- **The condition of decision 7, measured after step 1** (the compiler with the repeats removed, `verify --cache` over the compiler written in BMB, nothing changed): the command takes 3.9 to 4.2 s (47.0 to 48.3 s before), 31.28 G instructions (455.55 G before). Writing keys, all of it in lookups, is 9.95 G: 31.8% over a cache that also holds IR lines and 35.8% (9.94 G of 27.80 G) over one that holds proof lines only. Both are above 30%, so steps 3 and 4 are taken. In absolute terms what this record can remove is about a third of four seconds on this program; reading and checking are now the largest part of the run (12.2 G).

## Open

- The rows of the IR key (decision 4) are stated, not designed to the byte; the port's IR keys are computed by a loop of their own, and the two loops must first be one function per side.
- The saving of step 4 is an estimate until step 3 has run: a clean definition costs its rows compared, a row costs its text written once per run.
- Only the Rust compiler was profiled. The port had two of the repeats of step 1 (the erased texts and the search by key) and they were removed with it; it computes IR keys only in a run that lowers.
- `Keyer::new` reads the whole program for what it gives every key (the leaves of hidden spec fns, the structs read whole, the validity rows). It stays in every run.
