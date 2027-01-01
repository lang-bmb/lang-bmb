# ADR-0210: The sorted map keeps its keys in parts, and its contracts speak of keys and values

- Status: Accepted
- Date: 2027-01-01
- Related: ADR-0092 §2 (`std::collections` over a sorted `Vec`, which this replaces), ADR-0097 (values that move), ADR-0015

## Context

- `BTreeMap` was two sorted arrays, `keys` and `vals`, and its contracts named them: an insertion said that each array is the old one with an item at `p`. To insert, every later item moved one place. 20,000 random keys took 8.4 times the time of Rust's `BTreeMap`, 100,000 took 28 times, and 10,000 text keys about 100 times.
- The contract fixed the layout. No other structure could stand behind it.

## Decision

1. **The keys lie in parts.** `BTreeMap { parts: Vec<Part>, size }`, each `Part` two arrays of the same length, keys ascending within a part and from part to part. A key is found by bisection over the first keys of the parts, then within one part. A new key moves only the later keys of its part; a full part is cut in the middle, or, when the key goes after all of it, a new part begins. A part takes 128 keys, 512 when there are 1,024 parts or more. A part goes with its last key; parts are not joined.
2. **The contracts speak of the map.** `insert`: the map has `k` with `x`, every other key keeps its value, and there is no other key (`put`). `remove`: the same without `k` (`took`). `get`: the value, or no such key. Order is said where it is asked for: `into_keys` and `into_values` give the key and the value at place `total(parts, c) + j` for item `j` of part `c`, and `value_at(i)` the one at place `i`.
3. **`BTreeSet<K>` is the keys of a map** to `bool`.
4. **`size` is the number of keys** (`total`), or the largest `usize` if there were more: the proof does not know how much memory there is, and the sum over parts has no smaller bound.

## Consequences

- A program that named `m.keys` or `m.vals` in a specification names `m.size`, `has_key` or `maps` now. In the repository that was `std::intern` and the tests.
- `value_at(i)` steps over the parts before the item. To read every value, take `into_values`.
- `insert` and `remove` do not say any more at which place the key went in or out.
- Measured against Rust's `BTreeMap` on one machine, as a ratio of time: inserting and finding 1,000 to 1,000,000 random keys 0.9 to 1.6, keys in order 0.6, with removal 1.5 to 1.8, text keys 2.0. Rust moves items with one block copy and this moves them one by one.

## Alternatives

- **A balanced tree of nodes.** Each step is a load from another place in memory, and the invariant is recursive. Parts of a few hundred keys give most of the speed with one level.
- **A view as one sequence, with the old contracts over it.** The language has no mathematical sequences, and callers asked for keys and values, not for places.
