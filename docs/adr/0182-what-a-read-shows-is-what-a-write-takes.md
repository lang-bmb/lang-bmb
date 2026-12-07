# ADR-0182: What a read shows is what a write takes, and `overview` shows the head of a summary

- Status: Accepted
- Date: 2026-12-07
- Related: ADR-0020 (the maps and queries), ADR-0026 §3 (the receiver), ADR-0068 (the compact view), ADR-0127 (bounded responses), ADR-0181 (gate D)

## Context

- After gate D (ADR-0181), six of its tasks where BMB cost the most were run once more in both arms with a record of every tool call and every request. Nothing in those sessions judges a claim. The records are in the [`bmb-bench`](https://github.com/lang-bmb/bmb-bench) repository, `bench/twin/results/gate-d-diagnosis/`.
- In those sessions BMB spent 2.8 times the tokens of Rust: 1.76 times the requests at 1.57 times the input per request. The length of what is written explains about 2% of it.
- Three things the tools do account for a visible part:
  1. `slice` showed an `impl` function as a bare function (`fn get(self: &Acc) -> u32 { .. }`). `write` takes an `impl` function inside `impl Acc { .. }` and refused the shown text with E0310, whose fix was "choose another name". 11 of the 17 refused writes were this one, and the request each added cost about 8% of the BMB arm's tokens.
  2. `overview` returned 32 KB for the 68 units of the compiler: the summaries of its units are 480 bytes on average. It stayed in the context of every later request (5 calls made up 464,550 of the attributed input tokens).
  3. `status` without a path returned a 27 KB window.

## Decision

1. **The `code` of a `slice` row for an `impl` function is the function inside the head of its block**: `impl<..> T<..> {`, the function one level in, `}`. That text is what `write` and `put` take, and they add it to or replace it in T's block, leaving the other functions. A function of a trait or of a trait impl is shown as before: writing a trait or a trait impl replaces the whole item, so a block with one function would drop the others.
2. **E0310 on a `self` outside any `impl` names the block**: when the first parameter is `self` and its type is `T`, `&T` or `&mut T` for a type `T` of the same unit, the fix is "write the function inside `impl T { .. }`". Other cases keep "choose another name".
3. **An `overview` row carries a summary of at most 120 bytes**: a longer one is cut to whole characters within 117 bytes and ends with `...`. `units PATH` gives the whole summary, as before.
4. `status` is left as it is: a path already scopes it, and its window is bounded.
5. Whether these lower the cost is measured, not assumed: the BMB arm of a fixed subset of gate D's tasks is run again with the changed compiler, and the line for "lower" is registered in `bmb-bench` before the run. The result is recorded there and does not judge E3: ADR-0181 stands whatever it shows.

## Consequences

- The `code` and `bytes` of a `slice` row change for `impl` functions, and the `summary` of an `overview` row for long summaries. Both compilers change together and stay byte-identical.
- A test writes back what `slice` shows of each `impl` function, with and without type parameters, and requires the workspace to be unchanged.
- Decisions 1 to 3 change only tool output and a fix text; the language and the proof gate are untouched.
