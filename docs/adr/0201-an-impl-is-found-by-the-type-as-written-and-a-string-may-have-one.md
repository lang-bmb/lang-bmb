# ADR-0201: An impl is found by the type as written, and a `String` may have one with a specification function

- Status: Accepted
- Date: 2026-12-29
- Related: ADR-0046 (traits), ADR-0050 (text is bytes to the prover and the code generator), ADR-0177 (the result of an executable function in a specification)

## Context

- The prover and the code generator see a `char` as a `u32` and a `String` as a `Vec<u8>` (ADR-0050). They found the impl of a trait by that lowered type, and made the name of its function from it too.
- With an impl for `u32` and one for `char`, a call on a `char` ran the one that came first in the source. The proof used the same impl, so it agreed with the program; both were wrong. With an impl for `char` alone, or for `Wrap<char>`, the compiler stopped with an internal error.
- An impl for `String` or a `Vec` was refused as "not `Copy`", although `Self` has no such bound (ADR-0046, its note on `Self`). A structure holding a `String` was accepted.
- A map keyed by text needs a hash that a specification can name: equal keys have one hash because the hash is a function of the key. That is a specification function of a trait whose receiver is a `&String`, and a specification function took no `String`.

## Decision

1. **The function of an impl is named by the type as written.** `<char as T>::f` is found where the lowered type is `u32`.
2. **Two impls of one trait for types with one lowered form are an overlap (E0311):** `char` and `u32`, `String` and `Vec<u8>`, and types built from them. One instance of a generic function stands for both types, so nothing after the checker could tell them apart.
3. **`Self` has no `Copy` bound in an impl**, whatever the type.
4. **The receiver of a trait's specification function may be `&String`.** Any other parameter of a specification function takes `&str`, as before: there the caller can pass `s.as_str()`, while the type of the receiver is the impl's.

## Alternatives

- Keeping `char` and `String` apart in the prover and the code generator. Both impls could then stand side by side. It would double the instances of every generic function over text and bytes, for a pair of impls no program has needed.
- A trait whose hash is a function without a specification counterpart. A search that ends at a free slot then proves nothing: the prover does not know that the key looked for has the hash of the equal key stored.
