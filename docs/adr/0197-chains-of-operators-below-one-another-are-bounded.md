# ADR-0197: Chains of operators below one another are bounded

- Status: Accepted
- Date: 2026-12-18
- Related: ADR-0140 (walks of the syntax tree in the port take the remaining depth; its context records that the nesting limit does not bound the depth of the tree), ADR-0100 (freeze: a change that narrows the accepted programs), the nesting limit (E0107, `parser::MAX_NESTING`)

## Context

- Syntactic nesting is limited to 256 levels (E0107) so that no pass overflows its stack. A chain of binary or postfix operators (`a + b + c`, `x[i][j]`, `e as T as U`) is read in a loop: each link takes one level while the chain is read, and the level is given back at the end of the chain.
- The tree of a chain is as deep as the chain is long, and the first operand lies at the bottom of it although it was read at the chain's own level. A chain in the first operand of a chain starts again from that level. Within the nesting limit a tree about 43,000 deep can be written (`((x + 1 + ..) * 1 * ..) + ..`, 255 levels of parentheses).
- A chain of conversions (`e as T as U ..`) took no level at all: one of any length was accepted, and its tree is two levels a conversion (`T::try_from(e).unwrap()`).
- Every pass after the parser walks the tree by recursion. On such a program the compiler written in Rust ended with a stack overflow in a debug build (code generation and the linter; with 12,000 conversions in a row already in `check`) and passed in an optimized build; the port refused the program as "not ported yet, nesting too deep" (its walks count the remaining depth, ADR-0140). The two compilers disagreed, and the comment on the compiler's stack size ("every recursive pass is bounded by the parser's nesting limit") was not true.

## Decision

1. **The parser bounds how deep chains go below one another: 512 levels (`parser::MAX_DEPTH`), E0107 beyond.**
2. **The count.** The height of a chain is its number of links plus the greatest height among its operands, where an operand's height is that of the chains in it plus the nesting levels between. A chain is rejected when its level plus its height is above 512. The count is never below the depth the chains give the tree; it is above it by the nesting levels between chains (parentheses, which the tree does not keep) and, for a chain in a later operand, by at most the links before that operand.
3. **A conversion is a link.** `e as T` takes one level like a link of any other chain, so a chain of conversions is within the nesting limit (255 in a row) and counts toward the 512.
4. **The nesting limit stays 256**, with its text. The new rejection has the same code and fix text, and names 512.
5. **Both compilers** reject the same programs at the same position.

## Rationale

| Option | Verdict |
| --- | --- |
| **Bound the chains in the parser (accepted)** | The cause is in the parser: its limit was meant to bound the tree and did not. One place, and every later pass is bounded by it |
| Count the depth in every pass of the Rust compiler too, as the port does | Many places instead of one, in the compiler that is being replaced, and the answer would stay "not ported", which is not a diagnostic of the language |
| A larger stack | Moves the depth at which it fails; the debug build fails first |
| Limit the length of one chain only | Does not bound the tree: 255 levels of short chains still add up |

- **512.** Nesting alone reaches 256, so the limit cannot be lower without rejecting programs that only nest. Counted more strictly than decision 2 (a chain's links twice), the deepest expression of the port's own sources reaches 96, of the standard library 65, of the official packages 20; the test programs reach 256 where they test the nesting limit. Nothing that is not a test of depth comes near.
- **With the limit no tree is deeper than 1,280** (512 links, two levels each where they are conversions and one otherwise, plus the 256 nesting levels that may hold no chain), where 43,000 was possible, and any depth with conversions. A debug build walks that on the stack the compiler runs on (`tests/nesting.rs`).

## Consequences

- Programs with chains more than 512 deep below one another are rejected (E0107), and so is a chain of more than 255 conversions. Of the inputs in the repository two change, both written to be deep: an operator tree of depth 10,000 and one of about 43,000. They now test the rejection.
- The remaining depth the port's walks count (ADR-0140) is no longer reached by a program the parser accepts. It stays as the measure of their termination.
- How to revert: remove the count from the two parsers; the limit of the port's walks then answers again.
