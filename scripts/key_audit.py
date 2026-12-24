#!/usr/bin/env python3
"""The proof keys against the queries, and the keys of the code against the
code, over edits of what a key reads of others.

  scripts/key_audit.py [--jobs N] [--groups a,b,..] [--bmb BMB] [--per-file N] [--rows FILE]
                       [--kinds a,b,..]

The per-definition cache reuses a definition's verdict when its proof key is
the same (DESIGN.md §8.1): the key must hold everything the definition's
queries read. A key that misses something reuses a proof the changed program
may not have, and no test of the programs themselves can tell: only an edit
of the thing the key missed does. `bmb verify --audit` proves each definition
the cache would reuse anyway and compares the script the solver receives,
the status and the proved obligations. `--recompute-keys` compares, for each
definition whose cache entry has unchanged rows (ADR-0175), the key written
now with the key of the entry: a key taken from such an entry must be the
key that would be written.

The code of a definition is reused by a key of its own (`I` entries), which
must hold what code generation reads: `bmb emit-llvm --audit` also lowers
each definition whose code the cache would reuse and compares the module
text, the runtime checks and the instances.

Here every program is proved and lowered into a cache (`emit-llvm`), then
edited one place at a time, and each edit is lowered with `--audit` over a
copy of that cache. The edits
are of what a definition reads of *other* items, where a key can fall
behind the encoder (an edit of a definition's own text changes its key by
construction):

  spec     inside a spec fn's body: a parameter becomes the next one, a
           field read another field of the same struct, an integer literal
           its successor, a comparison or a connective its neighbour (`<`
           and `<=`, `&&` and `||`)
  fields   a struct's first two fields change places in its declaration
  member   a struct gains a field at the end, and every literal of the
           struct a value for it
  retype   a field's integer type becomes another one
  rename   a field gets another name, in the declaration, the literals and
           the reads
  ensures  an integer literal in a function's `ensures` becomes its
           successor
  valid    a struct gains a field whose type holds an invariant
           (`Option<I>` of a struct `I` of the file with `#[invariant]`, and
           `Option<std::collections::BTreeMap<i64, i64>>`), `None` in its
           literals: every `&mut` boundary of the struct gets an obligation,
           read or not
  held     the same through elements and a `Box`: the field is `Vec<I>`
           (`Vec::new()` in the literals) or `Box<I>` (of a struct that has
           no literal), and `Vec<std::collections::BTreeMap<i64, i64>>`
  shape    a field's type changes where an obligation is decided from the
           type alone, with no leaf of the field in a query: an array gets
           half its length (an index against the length), a signed integer
           becomes `u64` and `i8` and an unsigned one `i8` (a shift against
           the width, a conversion against the range)
  elem     a field of a struct that is the element type of another struct's
           `Vec` field becomes `bool`: the element struct may be named only
           by the type of that field (a `Vec::new()` whose type is inferred)
  owner    in a function that writes a closure, an integer literal of its
           `requires` or of its body before the closure becomes its
           successor: the closure's proof starts from what the function
           knows there (ADR-0053 section 4)
  trigger  a new spec fn applies one of the file's inside a `#[trigger]`,
           at a bound variable for its first integer parameter: the SMT
           function of that spec fn then takes every parameter, read by its
           body or not (ADR-0189), in every query of the program. The spec
           fns with a parameter their body does not name come first

and the edits that change a row of a key and no text the key was written
from, or a text and not the key (ADR-0175 decision 5):

  cycle    the body of a function `c` comes to call a function `a` of its
           unit that calls `c`: `a` is now in a recursive component, by an
           edit of another body, and no text its key reads has changed (it
           reads `c` by its caller surface). A recursive function needs a
           measure to check, so the program edited, and proved into the
           cache, is the file with `decreases 0` on the two functions
  speccycle
           the same for spec fns: the body of a spec fn `g` comes to call
           a spec fn `f` that calls it. A proof that reveals `f` reads
           `g` by its declaration, and the definition of a recursive spec
           fn has no ground instance under a bound variable (ADR-0075)
  const    a `const` of an integer type, or of an array or `Option` of one,
           gets another integer type, and an integer `const` the next
           value: the program holds the value where the `const` is named,
           and its type nowhere in the text
  impl     a trait gets one more impl: a copy of a struct under another
           name, with a copy of the struct's impl of the trait (a key that
           reads a method of the trait reads the functions that define it,
           and `#[uses]` of the method reveals each of them)
  shadow   a definition is added that changes what a name means: the type
           of a trait impl gets the same functions as inherent ones, which
           a method call on a value of the type then names
  enum     an enum's first two variants change places in its declaration,
           and an integer payload gets another type
  rule     a type loses its `#[invariant(..)]`: what a `&mut` boundary, a
           parameter and a result of the type say of its values
  requires an integer literal of a precondition its successor: a caller
           proves it, and reads the callee by its caller surface
  defname  a definition gets another name, where it is declared and where
           it is named: the rows of its readers change and no key does, so
           every entry must still be found (the run is repeated without
           `--audit`, and encodes what the unedited program encodes over
           its own cache, under the new name)
  decl     the declaration of a spec fn: an integer type of a parameter
           becomes another one

and the edits of what code generation reads and the text does not name:

  result   a function whose result is an integer returns another integer
           type: a caller that calls it as a method (`x.f()`) shows neither
           the function nor the type
  capture  a local with a literal value, declared in a function that writes
           a closure, gets another integer type: the closure's own function
           reads the captured value at that type
  generics a struct's first two type parameters change places, its fields
           and its uses as they were
  own      an impl gets a function of its own where the trait has a default
           body: a method call then runs another function

An edit that does not check is left out (`bmb check`). The check fails when
an audited run reports a difference (`audit_mismatches` of `--stats`), when
a definition with unchanged rows gets another key than its entry's
(`key_mismatches`), or when a renamed definition's entry is not found. The
programs are the groups of the second-solver check (scripts/cross_solver.py:
corpus, seeds, lib), each of one file; `--per-file` bounds the edits of one
file (default 24: up to half of them edits of types and
contracts, the rest spread over the places inside spec fns), up to 12
more of the kinds `held`, `shape`, `elem`, `owner`, `trigger` and `const`, which are few in a file and
are not to be crowded out, and up to 2 of each kind of the second list and 4 of each of the third.
`--kinds` keeps the edits of the kinds named. Each group's line counts the
audited edits by kind, and over its runs the definitions with unchanged rows
(`keys_clean`) and the others whose entry was found under their own path by
the keys written (`keys_dirty_unchanged`: what the rows being wider than the
key costs, names). BMB is the compiler under test (default
target/release/bmb).
"""
import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cross_solver  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
GROUPS = ["corpus", "seeds", "lib"]

STRUCT = re.compile(r"^(\s*)struct (\w+)(<[^>]*>)? \{ (.*) \}$", re.M)
INVARIANT = re.compile(r"#\[invariant\(\w+\)\]\s*\n\s*struct (\w+) ", re.M)
SPEC = re.compile(r"^( +)spec fn \w+(?:<[^>\n]*>)?\(([^\n]*)\) -> [^\n]*\{\n(.*?)^\1\}$", re.M | re.S)
REQUIRES = re.compile(r"^ +requires [^\n]*(?:\n +(?!ensures|decreases)[^\n{]*)*", re.M)
ENUM = re.compile(r"^( *)enum (\w+)(<[^>]*>)? \{ (.*) \}$", re.M)
RULE = re.compile(r"^ *#\[invariant\((\w+)\)\]\n", re.M)
ENSURES = re.compile(r"^ +ensures [^\n]*(?:\n +[^\n{]*)*", re.M)
INT = re.compile(r"(?<![\w.])(\d+)(?![\w.])")
RETYPE = {"i64": "i32", "i32": "i64", "u8": "u16", "u16": "u32", "u32": "u64", "u64": "usize", "usize": "u64"}
# The other signedness: a shift's width and a conversion's range change.
RESHAPE = {"i8": "u64", "i16": "u64", "i32": "u64", "i64": "u64",
           "u8": "i8", "u16": "i8", "u32": "i8", "u64": "i8", "usize": "i8"}
ARRAY = re.compile(r"^\[(.+); (\d+)\]$")
# Kept beside the other edits of a file (`chosen`).
EXTRA = ("held", "shape", "elem", "owner", "trigger", "const")
# The edits of rows (ADR-0175 decision 5): up to ROWS_EACH of each in a file.
ROWS = ("cycle", "speccycle", "impl", "shadow", "enum", "rule", "requires", "defname", "decl")
ROWS_EACH = 2
# The edits of what code generation reads: up to CODE_EACH of each in a file.
CODE = ("result", "capture", "generics", "own")
CODE_EACH = 4
# A function with its contract lines: indent, name, parameters, result, body.
FN = re.compile(r"^( +)(?:spec )?fn (\w+)\(([^\n]*)\) -> ([^\n{]*?)(?: \{\n|\n(?:\1 +[^\n]*\n)*?\1\{\n)(.*?)^\1\}$", re.M | re.S)
CLOSURE = re.compile(r"\|\w+: [^|\n]*\| -> ")
SPEC_HEAD = re.compile(r"^( +)spec fn (\w+)(?:<[^>\n]*>)?\(([^\n]*?)\) -> ", re.M)
# A spec fn, on one line or more: indent, name, generics, parameters, body.
SPEC_WHOLE = re.compile(r"^( +)spec fn (\w+)(<[^>\n]*>)?\(([^\n]*?)\) -> [^\n{]*"
                        r"(?:\n[^\n{]*)*?\{( [^\n]* \}\n|\n.*?^\1\}\n)", re.M | re.S)
# A const on one line: name, type, value.
CONST = re.compile(r"^ +const (\w+): ([^=\n]+) = ([^;\n]+);$", re.M)
INT_TYPE = re.compile(r"\b(?:[iu](?:8|16|32|64)|usize)\b")
TRAIT = re.compile(r"^( +)trait (\w+) \{\n(.*?)^\1\}\n", re.M | re.S)
LOCAL = re.compile(r"\blet (?:mut )?(\w+): (\w+) = \d+;")
TRAIT_IMPL = re.compile(r"^( +)impl (\w+) for (\w+) \{\n(.*?)^\1\}\n", re.M | re.S)
SCALAR = {"i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "usize", "bool"}


def unit_of(text, at, indent):
    """Where the unit that declares the item at `at` (indented `indent`)
    starts, None when the block around it is no unit (an impl, a trait)."""
    for m in reversed(list(re.finditer(r"^( *)[^\n]*\{$", text[:at], re.M))):
        if len(m.group(1)) < len(indent):
            return m.start() if re.match(r" *mod \w+ \{$", m.group(0)) else None
    return None


def row_edits(text):
    """The edits of rows (ADR-0175 decision 5), in a fixed order."""
    out = []
    fns = []
    for m in FN.finditer(text):
        unit = unit_of(text, m.start(), m.group(1))
        if unit is not None:
            fns.append((m, unit))
    # A body edit that brings a definition into a recursive component. A
    # recursive definition without a measure does not check, so the edit
    # is of the program in which both functions have one (`decreases 0`
    # where none is written): only the body of `c` changes then, and the
    # cache is that program's.
    def head(m):
        return text[m.start():m.start(5)]

    def measured(m):
        """The replacement that gives `m` a measure: (from, to, text)."""
        ind = m.group(1)
        if "decreases " in head(m):
            return []
        open_at = m.start(5) - len(ind) - 2
        if text[open_at:m.start(5)] == f"{ind}{{\n":
            return [(open_at, open_at, f"{ind}    decreases 0,\n")]
        return [(m.start(5) - 3, m.start(5), f"\n{ind}    decreases 0,\n{ind}{{\n")]

    def applied(changes):
        t = text
        for lo, hi, new in sorted(changes, reverse=True):
            t = t[:lo] + new + t[hi:]
        return t

    execs = [(m, u) for m, u in fns if not head(m).lstrip().startswith("spec ")]
    for a, ua in execs:
        params = [q.split(":", 1) for q in fields(a.group(3))]
        ret = a.group(4).strip()
        if ret.startswith("(") and ":" in ret:
            ret = ret[1:-1].split(":", 1)[1].strip()
        if any(len(q) != 2 or q[1].strip() not in SCALAR for q in params) or ret not in SCALAR | {"()"}:
            continue
        args = ", ".join("false" if q[1].strip() == "bool" else "0" for q in params)
        call = f"{a.group(2)}({args})"
        for c, uc in execs:
            if uc != ua or c.group(2) == a.group(2):
                continue
            if not re.search(rf"(?<![\w:.]){re.escape(c.group(2))}\(", a.group(5)):
                continue
            if re.search(rf"(?<![\w:.]){re.escape(a.group(2))}\(", c.group(5)):
                continue
            ind = c.group(1) + "    "
            stmt = f"{call};" if ret == "()" else f"let zz_cycle: {ret} = {call};"
            base = measured(a) + measured(c)
            # The measure of `c` ends where its body starts: no overlap.
            more = (c.start(5), c.start(5), f"{ind}if false {{\n{ind}    {stmt}\n{ind}}}\n")
            edited = applied(base + [more])
            out.append(("cycle", f"{c.group(2)} calls {a.group(2)}", edited, applied(base)))
    out += spec_cycles(text) + const_edits(text)
    for m in ENUM.finditer(text):
        vs = fields(m.group(4))
        if len(vs) >= 2:
            out.append(("enum", f"{m.group(2)}: {vs[1].split('(')[0]} first",
                        text[:m.start(4)] + ", ".join([vs[1], vs[0]] + vs[2:]) + text[m.end(4):]))
        t = INT_TYPE.search(m.group(4))
        if t:
            at = m.start(4) + t.start()
            to = "i64" if t.group(0) != "i64" else "i32"
            out.append(("enum", f"{m.group(2)}: a payload is {to}", text[:at] + to + text[at + len(t.group(0)):]))
    for m in RULE.finditer(text):
        out.append(("rule", f"no {m.group(1)}", text[:m.start()] + text[m.end():]))
    for m in REQUIRES.finditer(text):
        for f in INT.finditer(m.group(0)):
            at = m.start() + f.start(1)
            out.append(("requires", f"literal {f.group(1)} at {at}",
                        text[:at] + str(int(f.group(1)) + 1) + text[at + len(f.group(1)):]))
    # One more impl of a trait, and inherent functions of the methods' names.
    structs = {m.group(2): m for m in STRUCT.finditer(text) if not m.group(3)}
    for m in TRAIT_IMPL.finditer(text):
        ind, trait, ty, inside = m.groups()
        if ty in structs:
            decl = structs[ty]
            copy = re.sub(rf"(?<![\w:]){re.escape(ty)}(?!\w)", "ZzAdded", inside)
            more = (f"\n{ind}struct ZzAdded {{ {decl.group(4)} }}\n\n"
                    f"{ind}impl {trait} for ZzAdded {{\n{copy}{ind}}}\n")
            out.append(("impl", f"{trait} for a copy of {ty}", text[:m.end()] + more + text[m.end():]))
        more = f"\n{ind}impl {ty} {{\n{inside}{ind}}}\n"
        out.append(("shadow", f"inherent functions of {trait} for {ty}", text[:m.end()] + more + text[m.end():]))
    # A definition under another name.
    # Not where a string holds the name: that would change a text.
    def named(n):
        if n != "main" and not re.search(rf'"[^"\n]*(?<!\w){re.escape(n)}(?!\w)[^"\n]*"', text):
            out.append(("defname", n, re.sub(rf"(?<![\w.]){re.escape(n)}(?!\w)", n + "_r", text)))
    for m, _ in fns:
        if not text[m.start():m.start(2)].lstrip().startswith("spec "):
            named(m.group(2))
    for m in SPEC_HEAD.finditer(text):
        n = m.group(2)
        if unit_of(text, m.start(), m.group(1)) is not None:
            named(n)
        ps = fields(m.group(3))
        for k, q in enumerate(ps):
            name, _, ty = (x.strip() for x in q.partition(":"))
            if ty in RETYPE:
                to = ", ".join(ps[:k] + [f"{name}: {RETYPE[ty]}"] + ps[k + 1:])
                out.append(("decl", f"{n}({name}: {RETYPE[ty]})", text[:m.start(3)] + to + text[m.end(3):]))
                break
    return out


def with_member(text, name, value="0"):
    """`text` with a field more in every literal of struct `name` (of value
    `value`): at each `name {` that is not the declaration, before the
    brace that closes it."""
    out, at = "", 0
    for m in re.finditer(rf"(?<![\w:])(?:\w+::)*{re.escape(name)}(?:::<[^>\n]*>)? \{{ ", text):
        if text[:m.start()].endswith("struct ") or m.start() < at:
            continue
        depth, k = 1, m.end()
        while k < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[k], 0)
            k += 1
        if depth:
            return None
        out += text[at:k - 2] + f", zz_added: {value} }}"
        at = k
    return out + text[at:]


def fields(decl):
    """The fields of a struct declaration's inside, split at top-level commas."""
    out, depth, cur = [], 0, ""
    for ch in decl:
        if ch in "<([":
            depth += 1
        elif ch in ">)]":
            depth -= 1
        if ch == "," and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        out.append(cur.strip())
    return out


def edits(text):
    """(kind, what, edited text) for every edit of `text`, in a fixed order."""
    out = []
    structs = {}
    for m in STRUCT.finditer(text):
        fs = fields(m.group(4))
        names = [f.split(":")[0].strip() for f in fs]
        structs[m.group(2)] = names
        if len(fs) >= 2:
            swapped = ", ".join([fs[1], fs[0]] + fs[2:])
            out.append(("fields", m.group(2), text[:m.start(4)] + swapped + text[m.end(4):]))
        more = with_member(text[:m.start(4)] + m.group(4) + ", zz_added: i64" + text[m.end(4):], m.group(2))
        if more:
            out.append(("member", m.group(2), more))
        for k, f in enumerate(fs):
            n, _, ty = (x.strip() for x in f.partition(":"))
            if ty in RETYPE:
                to = ", ".join(fs[:k] + [f"{n}: {RETYPE[ty]}"] + fs[k + 1:])
                out.append(("retype", f"{m.group(2)}.{n}", text[:m.start(4)] + to + text[m.end(4):]))
            out.append(("rename", f"{m.group(2)}.{n}",
                        re.sub(rf"(?<=\.){re.escape(n)}\b(?!\()|(?<![\w.]){re.escape(n)}(?=: )", n + "_r", text)))
            # Decided from the declared type alone (ADR-0174).
            arr = ARRAY.match(ty)
            to = None
            if arr and int(arr.group(2)) >= 2:
                to = f"[{arr.group(1)}; {int(arr.group(2)) // 2}]"
            elif ty in RESHAPE:
                to = RESHAPE[ty]
            # A signed integer also becomes the narrowest one.
            for to in [to] + (["i8"] if ty in ("i16", "i32", "i64") else []):
                if to:
                    decl = ", ".join(fs[:k] + [f"{n}: {to}"] + fs[k + 1:])
                    out.append(("shape", f"{m.group(2)}.{n}: {to}", text[:m.start(4)] + decl + text[m.end(4):]))
            # The element struct of another struct's `Vec` field.
            if ty in RETYPE and re.search(rf": Vec<{re.escape(m.group(2))}>", text):
                decl = ", ".join(fs[:k] + [f"{n}: bool"] + fs[k + 1:])
                out.append(("elem", f"{m.group(2)}.{n}: bool", text[:m.start(4)] + decl + text[m.end(4):]))
    # A field whose type holds an invariant: every `&mut` boundary of the
    # struct gets an obligation, read or not (ADR-0172). Of a struct of the
    # file with an invariant, and of one of the standard library.
    plain = [m for m in STRUCT.finditer(text) if not m.group(3)]
    held = [(i, f"Option<{i}>") for i in INVARIANT.findall(text)]
    held.append(("std", "Option<std::collections::BTreeMap<i64, i64>>"))
    for i, ty in held:
        for m in plain:
            if m.group(2) == i:
                continue
            more = with_member(text[:m.start(4)] + m.group(4) + f", zz_added: {ty}" + text[m.end(4):],
                               m.group(2), "None")
            if more:
                out.append(("valid", f"{m.group(2)} holds {i}", more))
                break
    # The same through a `Vec`'s elements and a `Box`'s content. A `Box`
    # has no value that fits every struct: only where no literal is written.
    through = [(i, f"Vec<{i}>", "Vec::new()") for i in INVARIANT.findall(text)]
    through += [(i, f"Box<{i}>", "zz_no_value") for i in INVARIANT.findall(text)]
    through.append(("std", "Vec<std::collections::BTreeMap<i64, i64>>", "Vec::new()"))
    for i, ty, value in through:
        for m in plain:
            if m.group(2) == i:
                continue
            more = with_member(text[:m.start(4)] + m.group(4) + f", zz_added: {ty}" + text[m.end(4):],
                               m.group(2), value)
            if more:
                out.append(("held", f"{m.group(2)} holds {ty}", more))
                break
    sibling = {}
    for names in structs.values():
        for k, n in enumerate(names):
            if len(names) >= 2:
                sibling.setdefault(n, names[(k + 1) % len(names)])
    for m in SPEC.finditer(text):
        lo, hi = m.start(3), m.end(3)
        body = text[lo:hi]
        params = [q.split(":")[0].strip() for q in fields(m.group(2))]
        for k, q in enumerate(params):
            if len(params) >= 2:
                other = params[(k + 1) % len(params)]
                for f in re.finditer(rf"(?<![\w.]){re.escape(q)}(?![\w(])", body):
                    at = lo + f.start()
                    out.append(("spec", f"parameter {q} -> {other} at {at}", text[:at] + other + text[at + len(q):]))
        for f in re.finditer(r"\.(\w+)\b(?!\()", body):
            other = sibling.get(f.group(1))
            if other:
                at = lo + f.start(1)
                out.append(("spec", f"field {f.group(1)} -> {other} at {at}",
                            text[:at] + other + text[at + len(f.group(1)):]))
        for f in INT.finditer(body):
            at = lo + f.start(1)
            out.append(("spec", f"literal {f.group(1)} at {at}",
                        text[:at] + str(int(f.group(1)) + 1) + text[at + len(f.group(1)):]))
        for a, b in ((" <= ", " < "), (" < ", " <= "), (" && ", " || "), (" || ", " && ")):
            for f in re.finditer(re.escape(a), body):
                at = lo + f.start()
                out.append(("spec", f"`{a.strip()}` -> `{b.strip()}` at {at}", text[:at] + b + text[at + len(a):]))
    for m in ENSURES.finditer(text):
        for f in INT.finditer(m.group(0)):
            at = m.start() + f.start(1)
            out.append(("ensures", f"literal {f.group(1)} at {at}",
                        text[:at] + str(int(f.group(1)) + 1) + text[at + len(f.group(1)):]))
    for m in FN.finditer(text):
        made = CLOSURE.search(m.group(5))
        for f in INT.finditer(text[m.end(4):m.start(5) + made.start()] if made else ""):
            at = m.end(4) + f.start(1)
            out.append(("owner", f"literal {f.group(1)} of {m.group(2)} at {at}",
                        text[:at] + str(int(f.group(1)) + 1) + text[at + len(f.group(1)):]))
    return out + trigger_edits(text) + row_edits(text) + code_edits(text)


def code_edits(text):
    """The edits of what code generation reads and the text does not name."""
    out = []

    def put(kind, what, lo, hi, new):
        out.append((kind, what, text[:lo] + new + text[hi:]))

    for m in FN.finditer(text):
        if text[m.start():m.start(2)].lstrip().startswith("spec "):
            continue
        if m.group(4) in RESHAPE:
            put("result", f"{m.group(2)} -> {RESHAPE[m.group(4)]}", m.start(4), m.end(4), RESHAPE[m.group(4)])
        made = CLOSURE.search(m.group(5))
        for f in LOCAL.finditer(m.group(5), 0, made.start() if made else 0):
            to = {"u8": "u64", "i8": "i64"}.get(f.group(2), "i8" if f.group(2).startswith("i") else "u8")
            if f.group(2) in RESHAPE:
                at = m.start(5)
                put("capture", f"{f.group(1)}: {to} in {m.group(2)}", at + f.start(2), at + f.end(2), to)
    for m in STRUCT.finditer(text):
        gs = fields(m.group(3)[1:-1]) if m.group(3) else []
        if len(gs) >= 2:
            put("generics", m.group(2), m.start(3), m.end(3), "<" + ", ".join([gs[1], gs[0]] + gs[2:]) + ">")
    # Each trait function with a body, attributes included, for each impl
    # that has none of its name.
    for t in TRAIT.finditer(text):
        ind = t.group(1) + "    "
        for f in re.finditer(rf"(?:^{ind}#\[[^\n]*\n)*^{ind}fn (\w+)\([^\n]*\{{\n.*?^{ind}\}}\n", t.group(3), re.M | re.S):
            for m in TRAIT_IMPL.finditer(text):
                if m.group(2) == t.group(2) and not re.search(rf"\bfn {f.group(1)}\(", m.group(4)):
                    own = re.sub(r"\bSelf\b", m.group(3), f.group(0))
                    put("own", f"{f.group(1)} of {m.group(3)}", m.start(4), m.start(4), own + "\n")
    return out


def const_edits(text):
    """The edits `const`: the types first, each to one it does not name."""
    types, values = [], []
    for m in CONST.finditer(text):
        t = INT_TYPE.search(m.group(2))
        if t:
            for to in ("u8", "i64", "u64"):
                if to != t.group(0):
                    at = m.start(2) + t.start()
                    types.append(("const", f"{m.group(1)}: {to}", text[:at] + to + text[at + len(t.group(0)):]))
        if re.fullmatch(r"\d+", m.group(3)):
            values.append(("const", f"{m.group(1)} = {int(m.group(3)) + 1}",
                           text[:m.start(3)] + str(int(m.group(3)) + 1) + text[m.end(3):]))
    return types + values


def spec_cycles(text):
    """The edits `speccycle`, each with the program its cache is made of."""
    out = []
    specs = [m for m in SPEC_WHOLE.finditer(text) if not m.group(3) and unit_of(text, m.start(), m.group(1)) is not None]

    def parts(m):
        """Its head without a brace, its result type, its measure and its body."""
        head, body = text[m.start():m.start(5) - 1].rstrip(), m.group(5).strip()[:-1].strip()
        ret = head[head.rindex(") -> ") + 5:].split("\n")[0].strip()
        return head, ret, "" if "decreases " in head else f"\n{m.group(1)}    decreases 0,", body

    def written(changes):
        t = text
        for m, body in sorted(changes, key=lambda c: -c[0].start()):
            head, _, measure, _ = parts(m)
            t = t[:m.start()] + f"{head}{measure}\n{m.group(1)}{{\n{m.group(1)}    {body}\n{m.group(1)}}}\n" + t[m.end():]
        return t

    def calls(m, name):
        return re.search(rf"(?<![\w:.]){re.escape(name)}\(", m.group(5))

    for f in specs:
        params = [q.split(":", 1) for q in fields(f.group(4))]
        if any(len(q) != 2 or q[1].strip() not in SCALAR for q in params):
            continue
        args = ", ".join("false" if q[1].strip() == "bool" else "0" for q in params)
        for g in specs:
            if g is f or not calls(f, g.group(2)) or calls(g, f.group(2)) or parts(f)[1] != parts(g)[1]:
                continue
            fb, gb = parts(f)[3], parts(g)[3]
            more = f"if false {{ {f.group(2)}({args}) }} else {{ {gb} }}"
            out.append(("speccycle", f"{g.group(2)} calls {f.group(2)}",
                        written([(f, fb), (g, more)]), written([(f, fb), (g, gb)])))
    return out


def trigger_edits(text):
    """The edits `trigger`: at most two of a file."""
    found = []
    for m in SPEC_WHOLE.finditer(text):
        ind, name, gen, inside, body = m.groups()
        if unit_of(text, m.start(), ind) is None:
            continue
        ps = [[x.strip() for x in q.split(":", 1)] for q in fields(inside)]
        at = next((k for k, q in enumerate(ps) if len(q) == 2 and q[1] in RESHAPE), None)
        if at is None:
            continue
        unread = any(not re.search(rf"(?<![\w.]){re.escape(q[0])}(?!\w)", body) for q in ps)
        generics = [g.split(":")[0].strip() for g in fields(gen[1:-1])] if gen else []
        call = name + (f"::<{', '.join(generics)}>" if generics else "")
        args = [q[0] for q in ps]
        bound = ", ".join(args[:at] + ["zz_j"] + args[at + 1:])
        more = (f"\n{ind}spec fn zz_trigger{gen or ''}({inside}) -> bool {{ "
                f"forall|zz_j: {ps[at][1]}| #[trigger] {call}({bound}) == {call}({', '.join(args)}) }}\n")
        found.append((not unread, ("trigger", name, text[:m.end()] + more + text[m.end():])))
    found.sort(key=lambda x: x[0])
    return [e for _, e in found[:2]]


def spread(xs, n):
    """At most n of xs, evenly over them, the first always."""
    if len(xs) <= n:
        return xs
    return [xs[(k * len(xs)) // n] for k in range(n)]


def chosen(es, n):
    """At most n edits of a file: half for the edits of types and contracts,
    which are few, and the rest for the edits inside spec fns."""
    few = spread([e for e in es if e[0] != "spec" and e[0] not in EXTRA + ROWS + CODE], n // 2)
    extra = spread([e for e in es if e[0] in EXTRA], 12)
    for kind in ROWS + CODE:
        extra += spread([e for e in es if e[0] == kind], ROWS_EACH if kind in ROWS else CODE_EACH)
    return few + spread([e for e in es if e[0] == "spec"], n - len(few)) + extra


def stats_of(bmb, d, name, cache, *flags):
    """The `--stats` of one `emit-llvm` of `name` in `d` over `cache`, and what the run left on standard error when there are none."""
    r = subprocess.run([bmb, "emit-llvm", *flags, "--cache", cache, "--stats", "stats.json", "-o", "out.ll", name],
                       cwd=d, capture_output=True, text=True)
    try:
        return json.loads((d / "stats.json").read_text()), None
    except (OSError, ValueError):
        return None, f"exit {r.returncode}: {r.stderr[:200]}"


def audit_file(bmb, f, per_file, work, kinds=None):
    """The rows of one file: its edits that check, audited over the cache of
    the file as it is; the audited edits by kind; and over the audited runs
    the definitions with unchanged rows and the dirty ones whose entry was
    found under their own path."""
    src = ROOT / f
    text = src.read_text()
    d = Path(tempfile.mkdtemp(dir=work))
    name = src.name
    (d / name).write_text(text)
    base = d / "base"
    r = subprocess.run([bmb, "emit-llvm", "--cache", str(base), "-o", "base.ll", name], cwd=d, capture_output=True, text=True)
    if r.returncode not in (0, 1) or not (base / "defs").exists():
        return [], {}, (0, 0)
    rows, ran, clean, unchanged = [], {}, 0, 0
    # What the unedited program encodes over its own cache: what is never stored.
    never = None
    for k, (kind, what, edited, *before) in enumerate(chosen(edits(text), per_file)):
        if kinds and kind not in kinds:
            continue
        e = d / f"e{k}"
        e.mkdir()
        (e / name).write_text(edited)
        if subprocess.run([bmb, "check", name], cwd=e, capture_output=True).returncode != 0:
            continue
        if before:
            # The edit is of another program than the file: that one's cache.
            (e / "b").mkdir()
            (e / "b" / name).write_text(before[0])
            r = subprocess.run([bmb, "emit-llvm", "--cache", str(e / "cache"), "-o", "b.ll", name], cwd=e / "b", capture_output=True)
            if r.returncode not in (0, 1) or not (e / "cache" / "defs").exists():
                continue
        else:
            shutil.copytree(base, e / "cache")
        stats, error = stats_of(bmb, e, name, "cache", "--audit", "--recompute-keys")
        ran[kind] = ran.get(kind, 0) + 1
        row = {"file": f, "kind": kind, "edit": what}
        if stats is None:
            rows.append(dict(row, error=error))
            continue
        clean += stats["keys_clean"]
        unchanged += stats["keys_dirty_unchanged"]
        if stats["audit_mismatches"] or stats["key_mismatches"]:
            rows.append(dict(row, audit_mismatches=stats["audit_mismatches"],
                             key_mismatches=stats["key_mismatches"], reused=len(stats["reused"])))
        if kind == "defname":
            # A rename changes rows and no key: every entry is still found.
            if never is None:
                shutil.copytree(base, d / "warm")
                (d / "w").mkdir()
                (d / "w" / name).write_text(text)
                warm, _ = stats_of(bmb, d / "w", name, str(d / "warm"))
                never = warm and warm["encoded"]
            shutil.copytree(base, e / "found")
            again, error = stats_of(bmb, e, name, "found")
            renamed = never and sorted(re.sub(rf"(?<!\w){re.escape(what)}(?!\w)", what + "_r", x) for x in never)
            if again is None or never is None:
                rows.append(dict(row, error=error or "the unedited program did not run"))
            elif sorted(again["encoded"]) != renamed:
                rows.append(dict(row, not_found=sorted(set(again["encoded"]) - set(renamed))))
    shutil.rmtree(d, ignore_errors=True)
    return rows, ran, (clean, unchanged)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    ap.add_argument("--groups", default=",".join(GROUPS))
    ap.add_argument("--bmb", default=str(ROOT / "target" / "release" / "bmb"))
    ap.add_argument("--per-file", type=int, default=24)
    ap.add_argument("--rows", help="write every difference found to FILE as JSONL")
    ap.add_argument("--kinds", help="only the edits of these kinds")
    a = ap.parse_args()
    kinds = set(a.kinds.split(",")) if a.kinds else None
    a.bmb = str(Path(a.bmb).resolve())
    bad = []
    with tempfile.TemporaryDirectory() as work:
        for g in a.groups.split(","):
            if g not in GROUPS:
                sys.exit(f"key_audit: no group `{g}` (groups: {', '.join(GROUPS)})")
            files = sorted({f for _, fs in cross_solver.programs(g) if len(fs) == 1 for f in fs})
            with concurrent.futures.ThreadPoolExecutor(a.jobs) as ex:
                got = list(ex.map(lambda f: audit_file(a.bmb, f, a.per_file, work, kinds), files))
            rows = [r for rs, _, _ in got for r in rs]
            by_kind = {}
            for _, ran, _ in got:
                for kind, n in ran.items():
                    by_kind[kind] = by_kind.get(kind, 0) + n
            print(json.dumps({"group": g, "files": len(files), "edits_audited": sum(by_kind.values()),
                              "by_kind": dict(sorted(by_kind.items())),
                              "keys_clean": sum(c for _, _, (c, _) in got),
                              "keys_dirty_unchanged": sum(u for _, _, (_, u) in got),
                              "differences": len(rows)}), flush=True)
            bad += rows
    for r in bad:
        print(json.dumps(r))
    if a.rows:
        with open(a.rows, "w") as f:
            for r in bad:
                f.write(json.dumps(r) + "\n")
    if bad:
        sys.exit(1)
    print("key_audit: every reused proof and every reused code is the one a run without the cache gives, "
          "and every definition with unchanged rows has the key of its entry")


if __name__ == "__main__":
    main()
