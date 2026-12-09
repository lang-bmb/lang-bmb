# ADR-0192: `query slice` answers for a type declaration

- Status: Accepted (the maintainer adopted the recommended shape on 2026-12-09)
- Date: 2026-12-09
- Related: ADR-0020 (the standard maps and read queries), ADR-0127 (a response is read in windows), ADR-0060 (a struct's invariant is a predicate), ADR-0182 (what a slice shows of an `impl` function)

## Context

- `query slice DEF` is the packet an agent reads to change one definition: its normal form, and what its text depends on, each with the text a change must respect (ADR-0020). It answered for functions only. For a struct, an enum, a trait or a constant it said `unknown definition`.
- A change to a type declaration is the costliest kind of edit: every definition that names the type is proved again, and an edit of the fields must be followed at each place that builds a value. It was the one kind of definition with no packet. On the compiler's own port 506 of the definitions `query units` lists are types, constants and traits.
- What a change to a type must respect is not what the type depends on but who depends on it: the definitions that name it. `query edges T in` already lists them, as L2 rows.
- A window bounds the rows of a response and never splits a row (ADR-0127). A function's slice is one row, so a slice larger than the window is not read in parts.

## Decision

1. **`query slice T` answers for a type, a trait and a constant.** The first row has the shape of a function's slice: `path`, `code` (the declaration in normal form), `deps`, `bytes`, `approx_tokens`. `deps` holds the predicate of the type's invariant with its definition, when it has one (the invariant's meaning is its predicate, ADR-0060), and is empty otherwise.
2. **The rows after it are the definitions that name the type**: the L2 rows of `query edges T in`, in that query's order. No new kind of row.
3. **No new kind of edge for the places that build a value.** The users are listed with the kinds of edge the map has.
4. A function's slice is unchanged, byte for byte. A path that names nothing is `unknown definition`, as before.
5. Both compilers give the same bytes.

## Rationale

- **Cause and layer.** The tool: one query answered for one kind of definition. "What to read to change this definition" is asked of every kind.
- **Why the users are rows and not a field.** A type that most of a program names has hundreds of users (857 for the port's `ast::TypeKind`). As rows they are read through a window like any list; inside the first row they would make a row no window can bound. The rows are the ones `edges` gives, so the compact view and every reader of the map already know them.
- **Why the users and not their text.** The text of every user is the sum of their slices. Measured on the port before this record: the declaration with the list of its users has a median of 790 bytes over the 505 declarations and five exceed a window of 32,768 bytes; the declaration with its users' slices has a median of 46,702 bytes and 302 exceed the window. A user's own slice is one more question.
- **Why no edge kind for building.** After an edit of a struct's fields the checker names each place that builds the struct out of order or without a field, with the replacement where it is mechanical (`bmb fix`). The set is computed when it is needed, from the program as edited; a second way to ask for it before the edit was not shown to be needed. It is left open (below).
- **Alternatives.**

| Candidate | Note |
| --- | --- |
| (a) Leave `slice` as it is; ask `units T` and `edges T in` | two questions where every other definition needs one, and the declaration's text is in neither answer |
| (b) One row with the users' slices | not a packet: most exceed the window |
| **(c) The declaration and its invariant in one row, then the users as edge rows (this record)** | one question, bounded by the window |

## Measured

On the compiler's own port, after the change (the rows are in the `bmb-bench` repository, `bench/m3/results/2026-12-09-type-slices.md`):

- Every definition has a slice: 3,917 of 3,917. Before, 506 declarations had none (447 structs, 47 enums, 7 constants, 5 traits).
- The slice of a declaration has a median of 694 bytes (p90 6,953, maximum 70,136); a function's has a median of 1,868. Five declarations exceed a window of 32,768 bytes (`ast::TypeKind`, `table::Table`, `source::Span`, `ast::Expr`, `ast::Ident`) and are read in two or three pages with `--budget 32768`, the pages holding the rows of the whole answer. The window bounds the rows before the `truncated` row, so a page with that row is 150 to 200 bytes over.
- A function's slice is unchanged: on the source of before, the 3,410 function slices have the same bytes.
- The port built by itself gives the same bytes for all 3,917.
- The proof resource of the port grows by 0.026% (the changed `query::answer` and the new `query::type_slice`).

## Open

- Whether an agent that edits a type's fields needs the places that build its values before the edit (an edge kind `builds`), or the checker's diagnostics after it are enough, is not measured.
- A function's slice larger than the window is still one row.
- The tool descriptions of the MCP server are frozen for the measurement editions (their bytes are tested), so they do not say that `slice` answers for a type. They say `slice DEF`, and a type is a definition the unit listing names.
