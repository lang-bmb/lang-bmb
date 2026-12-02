#!/usr/bin/env python3
"""The proof keys against the queries, over edits of what a key reads of others.

  scripts/key_audit.py [--jobs N] [--groups a,b,..] [--bmb BMB] [--per-file N] [--rows FILE]

The per-definition cache reuses a definition's verdict when its proof key is
the same (DESIGN.md §8.1): the key must hold everything the definition's
queries read. A key that misses something reuses a proof the changed program
may not have, and no test of the programs themselves can tell: only an edit
of the thing the key missed does. `bmb verify --audit` proves each definition
the cache would reuse anyway and compares the script the solver receives,
the status and the proved obligations.

Here every program is proved into a cache, then edited one place at a time,
and each edit is proved with `--audit` over a copy of that cache. The edits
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

An edit that does not check is left out (`bmb check`). The check fails when
an audited run reports a difference (`audit_mismatches` of `--stats`). The
programs are the groups of the second-solver check (scripts/cross_solver.py:
corpus, seeds, lib), each of one file; `--per-file` bounds the edits of one
file (default 24: up to half of them edits of types and
contracts, the rest spread over the places inside spec fns), and up to 12
more of the kinds `held`, `shape` and `elem`, which are few in a file and
are not to be crowded out. BMB is the compiler under test
(default target/release/bmb).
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
ENSURES = re.compile(r"^ +ensures [^\n]*(?:\n +[^\n{]*)*", re.M)
INT = re.compile(r"(?<![\w.])(\d+)(?![\w.])")
RETYPE = {"i64": "i32", "i32": "i64", "u8": "u16", "u16": "u32", "u32": "u64", "u64": "usize", "usize": "u64"}
# The other signedness: a shift's width and a conversion's range change.
RESHAPE = {"i8": "u64", "i16": "u64", "i32": "u64", "i64": "u64",
           "u8": "i8", "u16": "i8", "u32": "i8", "u64": "i8", "usize": "i8"}
ARRAY = re.compile(r"^\[(.+); (\d+)\]$")
# Kept beside the other edits of a file (`chosen`).
EXTRA = ("held", "shape", "elem")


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
    return out


def spread(xs, n):
    """At most n of xs, evenly over them, the first always."""
    if len(xs) <= n:
        return xs
    return [xs[(k * len(xs)) // n] for k in range(n)]


def chosen(es, n):
    """At most n edits of a file: half for the edits of types and contracts,
    which are few, and the rest for the edits inside spec fns."""
    few = spread([e for e in es if e[0] != "spec" and e[0] not in EXTRA], n // 2)
    extra = spread([e for e in es if e[0] in EXTRA], 12)
    return few + spread([e for e in es if e[0] == "spec"], n - len(few)) + extra


def audit_file(bmb, f, per_file, work):
    """The rows of one file: its edits that check, audited over the cache of the file as it is."""
    src = ROOT / f
    text = src.read_text()
    d = Path(tempfile.mkdtemp(dir=work))
    name = src.name
    (d / name).write_text(text)
    base = d / "base"
    r = subprocess.run([bmb, "verify", "--cache", str(base), name], cwd=d, capture_output=True, text=True)
    if r.returncode not in (0, 1) or not (base / "defs").exists():
        return [], 0
    rows, ran = [], 0
    for k, (kind, what, edited) in enumerate(chosen(edits(text), per_file)):
        e = d / f"e{k}"
        e.mkdir()
        (e / name).write_text(edited)
        if subprocess.run([bmb, "check", name], cwd=e, capture_output=True).returncode != 0:
            continue
        shutil.copytree(base, e / "cache")
        r = subprocess.run([bmb, "verify", "--audit", "--cache", "cache", "--stats", "stats.json", name],
                           cwd=e, capture_output=True, text=True)
        ran += 1
        try:
            stats = json.loads((e / "stats.json").read_text())
        except (OSError, ValueError):
            rows.append({"file": f, "kind": kind, "edit": what, "error": f"exit {r.returncode}: {r.stderr[:200]}"})
            continue
        if stats["audit_mismatches"]:
            rows.append({"file": f, "kind": kind, "edit": what, "audit_mismatches": stats["audit_mismatches"],
                         "reused": len(stats["reused"])})
    shutil.rmtree(d, ignore_errors=True)
    return rows, ran


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    ap.add_argument("--groups", default=",".join(GROUPS))
    ap.add_argument("--bmb", default=str(ROOT / "target" / "release" / "bmb"))
    ap.add_argument("--per-file", type=int, default=24)
    ap.add_argument("--rows", help="write every difference found to FILE as JSONL")
    a = ap.parse_args()
    a.bmb = str(Path(a.bmb).resolve())
    bad = []
    with tempfile.TemporaryDirectory() as work:
        for g in a.groups.split(","):
            if g not in GROUPS:
                sys.exit(f"key_audit: no group `{g}` (groups: {', '.join(GROUPS)})")
            files = sorted({f for _, fs in cross_solver.programs(g) if len(fs) == 1 for f in fs})
            with concurrent.futures.ThreadPoolExecutor(a.jobs) as ex:
                got = list(ex.map(lambda f: audit_file(a.bmb, f, a.per_file, work), files))
            rows = [r for rs, _ in got for r in rs]
            print(json.dumps({"group": g, "files": len(files), "edits_audited": sum(n for _, n in got),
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
    print("key_audit: every reused proof is the one a run without the cache gives")


if __name__ == "__main__":
    main()
