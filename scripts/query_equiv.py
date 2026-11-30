#!/usr/bin/env python3
"""The verdicts of narrowed queries against the verdicts of whole ones.

  scripts/query_equiv.py [--jobs N] [--groups a,b,..] [--bmb BMB] [--record] [--rows FILE]

A query holds only the constants it reads, and a spec fn only the parameters
it reads (ADR-0164). What is left out must not change a verdict: leaving an
assumption out can only lose a proof, but a spec fn with fewer parameters is
another function, and one that leaves out a parameter its value depends on
proves what is false. `bmb verify --whole-queries` writes the queries with
nothing left out. Here every program is proved both ways and the diagnostics
are compared place by place (file, line, column, end, and the obligation an
undecided one names):

  refuted   the whole query has a counterexample where the narrowed one
            proves. Never allowed: the check fails, recorded or not.
  other     any other difference: one way decides what the other does not,
            or the whole query is proved from facts of an input the
            obligation does not read (ADR-0164: such facts cannot hold
            together). These are compared with the recorded list
            (tests/verify/query_equiv.json); the check fails when they
            differ. `--record` writes the list.

The groups are those of the second-solver check (scripts/cross_solver.py:
corpus, seeds, lib), and

  port     selfhost/*.bmb as one program, its definitions dealt out to the
           jobs (`--def`), as scripts/port_proof.py deals them
  fuzz     the programs the soundness fuzzers proved: each directory under
           the one BMB_KEEP_PROGRAMS named when the tests ran
           (`BMB_KEEP_PROGRAMS=DIR cargo test --test 'soundness*'`), and
           names here. Not recorded (the programs are not part of the
           tree): any difference is printed, and only `refuted` fails.

  mutants  every body mutation `bmb mutate` makes of the functions of
           lib/std and tests/verify/pass (the mutants of the contract
           lint, W0904), each proved alone (`--def`) in a copy of its file
           with the mutated unit. A program that proves says little here:
           both ways prove it. The power of the check is in the false
           claims, and these are false claims in real code. Not recorded,
           as for fuzz.

The default is corpus, seeds and lib. No proof cache is used. BMB is the
compiler under test (default target/release/bmb).
"""
import argparse
import concurrent.futures
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cross_solver  # noqa: E402
import port_proof  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
RECORD = ROOT / "tests" / "verify" / "query_equiv.json"
GROUPS = ["corpus", "seeds", "lib", "port", "fuzz", "mutants"]
DEFAULT = GROUPS[:3]
RECORDED = GROUPS[:4]
# Not a verdict about the program: undecided, and the solver not running.
OPEN = ("E0811", "E0812")


def fuzz_dir():
    d = os.environ.get("BMB_KEEP_PROGRAMS")
    if not d or not Path(d).is_dir():
        sys.exit("query_equiv: the `fuzz` group reads the programs the soundness fuzzers kept: "
                 "set BMB_KEEP_PROGRAMS to the directory the tests ran with")
    return Path(d)


def mutants(bmb, work):
    """One program per body mutation of a function of lib/std or the passing
    corpus: under `work`, the file with the mutated unit in place of its
    own, to be proved for that function alone. Files of several units are
    left (a row holds one unit's text)."""
    out, k = [], 0
    for f in cross_solver.files("lib/std") + cross_solver.files("tests/verify/pass"):
        if len(re.findall(r"^mod \w+ \{", (ROOT / f).read_text(), re.M)) != 1:
            continue
        r = subprocess.run([bmb, "reads", f], cwd=ROOT, capture_output=True, text=True)
        rows = [json.loads(line) for line in r.stdout.splitlines() if line.startswith('{"def"')]
        for name in [row["def"] for row in rows if row["kind"] == "fn"]:
            # `mutate` takes the functions it can name (not a method).
            r = subprocess.run([bmb, "mutate", "--def", name, f], cwd=ROOT, capture_output=True, text=True)
            if r.returncode != 0:
                continue
            for line in r.stdout.splitlines():
                row = json.loads(line)
                if "text" not in row:
                    continue
                d = Path(work) / f"{k:05d}"
                d.mkdir()
                (d / Path(f).name).write_text(row["text"])
                out.append((f"{f}#{name}#{row['site']}:{row['after']}"[:200], d, ["--def", name], [Path(f).name]))
                k += 1
    return out


def programs(group, bmb, jobs, work):
    """(name, cwd, extra arguments, files) for each run of a group."""
    if group == "mutants":
        return mutants(bmb, work)
    if group == "port":
        files = cross_solver.files("selfhost")
        defs = port_proof.definitions(bmb, [str(ROOT / f) for f in files])
        parts = max(jobs, 1) * 4
        out = []
        for k in range(parts):
            mine = defs[k::parts]
            if mine:
                args = [a for d in mine for a in ("--def", d)]
                out.append((f"selfhost#{k}", ROOT, args, files))
        return out
    if group == "fuzz":
        out = []
        for d in sorted(p for p in fuzz_dir().iterdir() if p.is_dir()):
            files = sorted(str(p.relative_to(d)) for p in d.rglob("*.bmb"))
            out.append((d.name, d, [], files))
        return out
    return [(name, ROOT, [], fs) for name, fs in cross_solver.programs(group)]


def place(row):
    return (row["file"], row["line"], row["col"], row["end_line"], row["end_col"])


def verdicts(bmb, cwd, args, files, whole):
    """place -> sorted codes of the diagnostics there; the status rows; and
    whether the run gave rows at all."""
    cmd = [bmb, "verify", *(["--whole-queries"] if whole else []), *args, *files]
    r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    diags, status = {}, {}
    for line in r.stdout.splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            return None, None, f"not JSONL: {line[:200]}"
        if "code" in row:
            code = row["code"]
            if code in OPEN and "obligation" in row:
                code = f"{code}:{row['obligation']}"
            diags.setdefault(place(row), []).append(code)
        elif "def" in row:
            status[row["def"]] = row["status"]
    if r.returncode not in (0, 1):
        return None, None, f"exit {r.returncode}: {r.stderr[:200]}"
    return {k: sorted(v) for k, v in diags.items()}, status, None


def definite(codes):
    return [c for c in codes if c.split(":")[0] not in OPEN]


def compare(name, narrow, whole):
    """The differences of one run, as rows."""
    out = []
    for p in sorted(set(narrow) | set(whole)):
        n, w = narrow.get(p, []), whole.get(p, [])
        if n == w:
            continue
        kind = "refuted" if definite(w) and not n else "other"
        out.append({"program": name, "file": p[0], "line": p[1], "col": p[2], "end_line": p[3], "end_col": p[4],
                    "narrowed": n, "whole": w, "kind": kind})
    return out


def run_group(group, bmb, jobs, work):
    progs = programs(group, bmb, jobs, work)

    def one(k):
        name, cwd, args, files = progs[k]
        n, ns, err = verdicts(bmb, cwd, args, files, False)
        if err is None:
            w, ws, err = verdicts(bmb, cwd, args, files, True)
        if err is not None:
            return [{"program": name, "kind": "error", "error": err}], 0
        rows = compare(name, n, w)
        # A status that differs with no diagnostic that does would be a
        # difference this comparison does not see.
        places = {r["file"] for r in rows}
        for d in sorted(set(ns) | set(ws)):
            if ns.get(d) != ws.get(d) and not places:
                rows.append({"program": name, "kind": "error",
                             "error": f"`{d}` is {ns.get(d)} narrowed and {ws.get(d)} whole with no diagnostic that differs"})
        return rows, len(ns)

    rows, defs = [], 0
    with concurrent.futures.ThreadPoolExecutor(jobs) as ex:
        for r, n in ex.map(one, range(len(progs))):
            rows += r
            defs += n
    return len(progs), defs, rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    ap.add_argument("--groups", default=",".join(DEFAULT))
    ap.add_argument("--bmb", default=str(ROOT / "target" / "release" / "bmb"))
    ap.add_argument("--record", action="store_true")
    ap.add_argument("--rows", help="write every difference found to FILE as JSONL")
    a = ap.parse_args()
    a.bmb = str(Path(a.bmb).resolve())
    groups = a.groups.split(",")
    for g in groups:
        if g not in GROUPS:
            sys.exit(f"query_equiv: no group `{g}` (groups: {', '.join(GROUPS)})")
    recorded = json.loads(RECORD.read_text()) if RECORD.exists() else {}
    found, bad = {}, False
    for g in groups:
        with tempfile.TemporaryDirectory() as work:
            n, defs, rows = run_group(g, a.bmb, a.jobs, work)
        kinds = {}
        for r in rows:
            kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
        print(json.dumps({"group": g, "programs": n, "definitions": defs, "differences": kinds}), flush=True)
        if a.rows:
            with open(a.rows, "a") as f:
                for r in rows:
                    f.write(json.dumps(dict(r, group=g)) + "\n")
        for r in rows:
            if r["kind"] in ("refuted", "error"):
                bad = True
                print(json.dumps(r))
        rest = [r for r in rows if r["kind"] == "other"]
        for r in rest:
            del r["kind"]
        if g in RECORDED:
            found[g] = rest
        else:
            for r in rest:
                print(json.dumps(r))
    if a.record:
        RECORD.write_text(json.dumps(dict(recorded, **found), indent=1, sort_keys=True) + "\n")
    else:
        for g, rest in found.items():
            if rest != recorded.get(g, []):
                bad = True
                was = {json.dumps(r, sort_keys=True) for r in recorded.get(g, [])}
                now = {json.dumps(r, sort_keys=True) for r in rest}
                for r in sorted(now - was):
                    print(f"not recorded: {r}")
                for r in sorted(was - now):
                    print(f"recorded, not found: {r}")
    if bad:
        sys.exit(1)
    print("query_equiv: the verdicts agree" + (" (recorded)" if a.record else ""))


if __name__ == "__main__":
    main()
