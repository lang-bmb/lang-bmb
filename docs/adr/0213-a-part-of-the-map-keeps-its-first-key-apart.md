# ADR-0213: A part of the sorted map keeps its first key apart

- Status: Accepted
- Date: 2027-01-02
- Related: ADR-0210 (the map in parts; this changes the fields and the sizes of its decision 1, the rest stays)

## Context

- The map finds the part of a key by bisection over the first keys of the parts. Each first key was item 0 of its part's own array, so every step of the bisection read the part's record and then another place in memory. With a million keys this was most of the time over Rust's `BTreeMap`: 1.6 times.

## Decision

1. **`Part { head, keys, vals }`**: `head` is the first key and `keys` are the others. `vals` has one item more than `keys`. A specification reads key `i` of a part as `std::collections::nth(&part, i)`.
2. **The size of a part grows with the number of parts**: 128 keys below 1,024 parts, 256 below 16,384, then 512.

## Consequences

- Against Rust's `BTreeMap`, as a ratio of time: 1,000,000 random keys from 1.6 to between 1.1 and 1.3, 4,000,000 keys 0.9, keys in order 0.4 to 0.5. Few keys stay as they were, 1.2.
- A part has at least one key by its type. The proof had to say so before.
- A specification that wrote `m.parts[c].keys[i]` writes `nth`. One that speaks by `has_key` and `maps` is the same. In the repository only `std::intern` changed.
- Two parts are compared up to their length (`alike`): equality of two arrays says nothing of the items by itself, and `nth` by name does not follow from it.

## Alternatives

- **A second array with the first keys of all parts.** The bisection would read one array only, but a key that moves (`String`) cannot stand in two places without a copy.
- **Larger parts for every size.** Fewer steps of bisection, and more keys to move for each new one.
