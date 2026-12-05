# ADR-0177: A specification names the result of a pure executable function

- Status: Accepted
- Date: 2026-12-05
- Related: ADR-0161 (a spec fn seen only by name is an uninterpreted function), ADR-0095 (the default proof context), ADR-0094 (`nondet`), ADR-0091 (the execution environment is a closed list of builtins), ADR-0061 (`f64`: no bit reinterpretation), ADR-0029 (escape hatches carry `panic`), ADR-0163 (the steps read in the proof of reuse), ADR-0032 and ADR-0174 (what a proof key holds), ADR-0090 (the result of a spec fn is not held to its type), the reference chapters 06 and 08 (E0504)

## Context

- A specification cannot call an executable function (E0504). What a contract can say of an executable function's result is only what a `spec fn` defines, so a fact about a function whose definition is not to be modelled has no words. The case that raised it: the cache's proof of reuse reads the step "a key is the digest of the texts" (ADR-0163), and `cache::key_from` cannot state it, because the digest is an executable function (SHA-256) and the contract would have to repeat its definition as a `spec fn` to mention its result.
- The fact wanted there is weaker than the definition: two calls with the same input give the same result. Nothing of the body is needed for it.
- The verifier already has the form: a `spec fn` that a proof sees only by name is an uninterpreted function in the query (ADR-0161). Equal arguments give equal results, and nothing else is known.
- A function whose result is not decided by its arguments must not get that form. The effects say which those are: `io` reads the world, `nondet` is declared not to be a function of its arguments (ADR-0094). `pure` and `alloc` are left.

## Decision

1. **In a specification context, a call of an executable function is its result symbol**, when all of these hold; otherwise E0504 as before, with the reason in the message:
   - its declared effects are within `alloc` (no `io`, no `nondet`, no `panic`: a function with an escape hatch is not one whose facts are proved);
   - it takes no `&mut` parameter and no function value;
   - it has no type parameter and is not a trait's method (left for a later record: see Open);
   - the call is not in ghost code that E0257 already forbids (`proof { }` keeps its rule).
2. **The result symbol** is an uninterpreted function of the leaves of the argument values, one function for each leaf of the result type (`path!r`, `path!r.field`, an array's elements and its length). The body is not unfolded and the function's `ensures` is not assumed for the symbol.
3. **The symbol is in its type at every application.** The declaration of a leaf carries what an executable value of that leaf always holds: the range of an integer, the range of the elements of an integer array, the bound of a length. A struct's invariant and the facts of an enum's payloads are not among them.
4. **An executable call gives the equation.** Where executable code calls such a function, the verifier's facts for the call's result `r` with arguments `a` gain `r == f(a)` leaf by leaf, beside the `ensures` it already assumes. The equation is added only when a specification the proof sees names the symbol of that function: the definition's own specifications, the contracts of the functions it calls, and the contracts and bodies of the spec fns it reveals. A program that never names one has the queries it had.
5. **A specification call has no obligation.** The symbol is total: a specification may name `f(a)` for an `a` outside `requires`; nothing but decision 3 is known of that value. No `requires` is checked, no effect is added to the enclosing function, and no code is generated.
6. **Keys.** Nothing is added to a proof key's reads: an executable function named in a text the key reads is read through its caller text (signature, effects, contract), as an executable callee is, and what decides the equation of decision 4 are texts the key already reads. A query declares only the leaves of a result that it names.
7. **Both compilers in one commit** (ADR-0113 decision 2), with the reference chapters 06 and 08, `diagnostics.md` and DESIGN.md.

## Rationale

- **Why the equation is sound.** A `pure` or `alloc` function has no input but its arguments: no global mutable state exists, the builtins that read the world carry `io`, and `nondet` is excluded. Termination is proved (`decreases` is mandatory), so a call that returns has a result, and by determinism it is the same result for the same argument values. The interpretation "the function the program computes, extended arbitrarily where it is not called" satisfies every equation of decision 3 and every `ensures` assumed with them, so the facts have a model and add no contradiction.
- **What "the same argument values" rests on.** The equation is over the values as the verifier models them. If two arguments the model holds equal could make the executable code differ, the equation would be false. The model of a slice or an owned buffer is its sequence of elements, and code cannot observe an address or a capacity. The only functions a specification can name that are not written in the language are the built-in functions (the runtime's), and every one of them carries `io`; a test fails when one is added without it (`builtin_functions_carry_io` in `compiler/tests/effects_props.rs`), and its comment says what must be shown of such a function before it is listed there. If a function of effect `pure` or `alloc` is found to observe more than the model's values, that function is the defect.
- **Why not unfold the body or assume `ensures`.** Unfolding makes an executable body a definition in the logic: loops, mutation and runtime checks have no such reading, and the cost of a query would follow the callee's body. Assuming `ensures` for the symbol at every argument is sound only under `requires`, and it widens what a specification call brings into a query beyond what the case needs. Either can be a later record; the weaker form is enough for "a key is the digest of the texts" and is the one whose soundness is argued above.
- **Why no `&mut` parameter and no function value at first.** A function with `&mut` parameters has more results than its return value; naming one of them needs a form that this record does not design. A function value's effects are those of the receiving declaration, and the callee is not one path. Both are left as E0504 with that reason.
- **Why the equation is added only when a visible specification names the symbol.** A fact added at every call of every pure function changes every query's text, and with it every proof key and the solver's work, for programs that never use the feature. Adding it on use keeps the gate's proofs and their cost where they are.

- **Why the symbol may be held to its type (decision 3).** An executable value is always in its type, so the function the program computes satisfies the range facts where it is called, and an extension can be chosen in range elsewhere: every such type is inhabited. A spec fn's result is not held to its type (ADR-0090) because its body is a mathematical definition that can leave the type; an executable function's cannot. Without the facts a contract over `-> usize` meets counterexamples in which the result is negative. Invariants are left out because a type with an invariant need not be inhabited at every argument the logic can name.
- **What was checked for "the same argument values" (the first open question of the proposal).** No operation a function within `alloc` can reach observes what the model drops:
  - every built-in function carries `io` (a test fails when one without `io` is added: `builtin_functions_carry_io`);
  - the built-in methods are closed lists (reference chapter 03), each defined on the value the model holds: integers, `bool`, `char`, text as its bytes, arrays, slices and `Vec` as their elements and length, `Box` as its content, enums and structs as their parts. No method reads a capacity, an address or an allocation's identity;
  - `f64`: the model has one NaN and the machine has many, and bit reinterpretation (`to_bits`, `to_*_bytes`) is not in the language for that reason (ADR-0061 §4); `+0.0` and `-0.0` are different values in the model's equality, which is what the equation uses;
  - `#[external_body]` and `assume` carry `panic`, so a function whose body is not what the proof reads is excluded by its effect;
  - a result is never a reference (E0403), so the symbol's value is a value.
  A new built-in method must keep this: it is defined on the model's value or it carries `io` or `nondet`.

| Option | Verdict |
| --- | --- |
| **The result symbol, congruence only** | States "same input, same result" and nothing else; the form exists already (ADR-0161); no body in the logic |
| Write a `spec fn` twin of the executable function and prove them equal | Needs the definition in the logic, which is what the case wants to avoid; right when the definition matters |
| An attribute that admits an unproved fact about the function | A trusted statement with no check; the list of trusted steps is closed (ADR-0162) |
| Unfold pure bodies in specifications | Executable bodies are not definitions; cost follows the callee |

## Consequences

- E0504 remains for `io`, `nondet`, `panic`, `&mut` parameters, function values, type parameters and trait methods; its message names which.
- A contract can state determinism-dependent facts: `ensures k == digest(text)`, a cache's "the entry was stored under the key of this text".
- A specification that names an executable function by its own contract (`ensures r == f(x)` on `f`) states nothing: it is the equation of decision 4.
- A counterexample of a query that holds a result symbol says so ("counterexample with the result of `f` unknown") and its hint says what a proof knows of the result. The values the model gave the symbol are not shown.
- The equation is over the model's equality of the arguments. Two arrays that agree on their elements up to their length and differ beyond it are different arguments to the symbol: a proof that needs them equal states it of the values it passes.
- Cost, measured on the compiler's own port (3,643 definitions): with the same sources the proofs take the same solver resource before and after this record (rlimit 397,539,839 both, no definition differs), since a query without a result symbol has the text it had. With the first use (the contract of `cache::key_from`, which names four functions) the total is 397,538,707: the function with the contract and its new helper differ, no caller does. No key changed elsewhere.

## Open

- Type parameters and trait methods: a symbol for each instance needs the signature of an executable instance where the verifier has it only for spec fns today.
- The values a model gives a result symbol in a counterexample (ADR-0161's "assuming f(a) = v").
- The soundness fuzzers have no generator for result symbols yet beyond the corpus; the equation's soundness rests on the argument above and on the corpus programs.
