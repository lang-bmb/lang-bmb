# ADR-0199: Many elements are appended to a `Vec` at once

- Status: Accepted
- Date: 2026-12-27
- Related: DESIGN.md §5, ADR-0031 (its update 6 left `resize` and `extend_from_slice` out until the stability of their encoding was measured), ADR-0024 (aliasing), ADR-0050 (`push_str`), ADR-0083 (`copy_within`), ADR-0124 (the length bound is a fact the run time keeps)

## Context

- The only way to lengthen a `Vec` is `push`, one element at a time. A program that copies or fills runs a loop with a capacity test per element.
- On a proved port of the decompressor of `miniz_oxide`, 73% of the instructions of one input are that loop. Written in Rust with the same loops the program takes 3.00 and 2.12 times the original on two inputs; with the loops replaced by `extend_from_slice`, `extend_from_within` and `resize` it takes 1.22 and 1.06 times. The code generator is not the cause: on the same program BMB is not slower than `rustc`.
- The compiler cannot recover the block copy: the capacity test and the possible reallocation in each `push` stop LLVM from seeing it.

## Decision

Three methods of `Vec<T>` for `T: Copy`, with the names and the meaning of Rust. `v` is a mutable place; `n` is its length before the call.

| Method | Obligation | Afterwards |
| --- | --- | --- |
| `v.extend_from_slice(s)`, `s: &[T]` | none | the length is `n + s.len()`; the first `n` elements are unchanged; element `n + i` is `s[i]` |
| `v.extend_from_within(lo..hi)` | `lo <= hi` and `hi <= n` (E0805) | the length is `n + (hi - lo)`; the first `n` elements are unchanged; element `n + i` is the old element `lo + i` |
| `v.resize(m, x)` | none | the length is `m`; the elements before both `n` and `m` are unchanged; the others are `x` |

1. **The length bound is a fact, not an obligation**, as for `push`: the growth ends the program when the new size does not fit (ADR-0124), so a call that returns left the length within the maximum.
2. **`v` may not be the slice's owner.** `v.extend_from_slice(&v[a..b])` is E0410, as in Rust: the buffer may move while it grows. The diagnostic names `extend_from_within`.
3. **The argument of `extend_from_within` is `lo..hi`**, the one form `copy_within` takes.
4. **Elements that move are refused** (E0404). A copy of such an element is a `clone`, which allocates, and the call would not show it.
5. **Effect:** `alloc`. None of the three is allowed in a specification (E0503).
6. **Encoding:** new element arrays with one quantified fact per leaf, read by the new array, as for `copy_within`. A part of a constant length of at most 16 is written as stores, which need no instantiation (for `resize`, where the old length is a constant too).
7. **Code:** one test of the capacity and one block copy; `resize` fills in a loop without a test.

## Rationale

| Option | Verdict |
| --- | --- |
| **Three methods (accepted)** | The operation is said in the program, so the compiler can emit it. The names are the ones a program written from habit tries first |
| `extend_from_slice` only | Leaves the copy from the `Vec` itself, which a slice argument cannot express, and the fill, which is the most frequent shape of the loops this replaces |
| Recognise the loop of `push`es in the compiler | Depends on the shape of the loop: one more statement in it makes the program slow again and nothing says so |
| Leave the loops | A program over bytes stays up to three times slower than it has to be |

The condition ADR-0031 set was measured with `extend_from_slice` before the other two were built. In the port of
`miniz_oxide` two loops became calls, one of them under a contract that speaks of a recursive list, with a lemma of 18
obligations that carries the elements over to the list. All 187 definitions have the same verdict under five solver
seeds, and the largest spread of the solver's work over the seeds is that of the program before the change. The proof of
the function whose contract is stated over elements takes 13,000 units of the solver's work where the loop took 69,000;
the other takes 153,000 where it took 180,000 or more, and its lemma 165,000.
