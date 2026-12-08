#!/usr/bin/env python3
"""The tests the stage 2 gate leaves out, and the check that each may be.

  stage2_skips.py check --rust RUST --port PORT [--cargo-json FILE] [--list FILE]
  stage2_skips.py args TEST [--list FILE]

The stage 2 gate (scripts/stage2_gate.sh) runs every test executable with
the port built by itself in the Rust compiler's place. A test that drives a
surface the port does not have (ADR-0183 took the candidate surfaces without
a verdict out of the port; the Rust compiler keeps them until it retires)
can only fail there. tests/port/stage2_skips.json is the one list of those
tests: per surface, a command line that asks a compiler for it (the probe)
and the tests, by test executable, that need it.

`check` refuses the list unless, for every surface,

  - the port answers the probe with its usage text and exit code 2: it does
    not have the surface. A test of a surface the port has belongs in the
    gate, so an entry the port answers is an error;
  - the Rust compiler does not answer it that way: the probe asks for
    something that exists, not for a misspelt flag;
  - with --cargo-json (the output of `cargo test --no-run
    --message-format=json`), every test named is a test of its executable:
    a renamed or removed test does not leave a row behind.

In a probe `{file}` is the program the list names and `{dir}` an empty
directory. `args TEST` prints the arguments that make the test executable
TEST skip its listed tests (`--exact --skip NAME ..`, nothing for an
executable with none); scripts/gate_jobs.py --skips reads the same list.

Standard library only.
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LIST = os.path.join(ROOT, "tests", "port", "stage2_skips.json")


def load(path):
    return json.load(open(path))


def skipped(path):
    """{test executable: [test names]} of the list."""
    out = {}
    for s in load(path)["surfaces"]:
        for test, names in s["tests"].items():
            out.setdefault(test, []).extend(names)
    return out


def skip_args(path, test):
    names = skipped(path).get(test, [])
    args = ["--exact"] if names else []
    for n in names:
        args += ["--skip", n]
    return args


def lacks(bmb, probe, file, cwd):
    """True when `bmb` answers the probe as a command line it does not know."""
    with tempfile.TemporaryDirectory() as d:
        argv = [bmb] + [a.replace("{file}", file).replace("{dir}", d) for a in probe]
        p = subprocess.run(argv, cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True,
                           text=True, timeout=120)
    first = (p.stdout + p.stderr).lstrip().split("\n", 1)[0]
    return p.returncode == 2 and first.startswith("usage:")


def tests_of(cargo_json):
    """{test executable name: set of its test names}."""
    out = {}
    for line in open(cargo_json):
        line = line.strip()
        if not line.startswith("{"):
            continue
        m = json.loads(line)
        if m.get("reason") != "compiler-artifact" or not m.get("executable"):
            continue
        if not m["profile"]["test"] or m["target"]["kind"][0] != "test":
            continue
        p = subprocess.run([m["executable"], "--list"], capture_output=True, text=True,
                           cwd=os.path.dirname(m["manifest_path"]))
        out[m["target"]["name"]] = {
            l[: -len(": test")] for l in p.stdout.splitlines() if l.endswith(": test")
        }
    return out


def check(path, rust, port, cargo_json):
    data = load(path)
    file = data["file"]
    bad = []
    have = tests_of(cargo_json) if cargo_json else None
    seen = set()
    for s in data["surfaces"]:
        name = s["surface"]
        if not lacks(port, s["probe"], file, ROOT):
            bad.append(f"`{name}`: the port has it, so its tests run through the port")
        if lacks(rust, s["probe"], file, ROOT):
            bad.append(f"`{name}`: the Rust compiler does not know the probe either")
        for test, names in s["tests"].items():
            for n in names:
                if (test, n) in seen:
                    bad.append(f"{test}::{n}: listed twice")
                seen.add((test, n))
                if have is not None and n not in have.get(test, set()):
                    bad.append(f"{test}::{n}: no such test")
    for b in bad:
        print(f"stage2 skips: {b}", file=sys.stderr)
    if not bad:
        print(f"stage2 skips: {len(seen)} tests of {len(data['surfaces'])} surfaces the port lacks")
    return 1 if bad else 0


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("check")
    c.add_argument("--rust", required=True)
    c.add_argument("--port", required=True)
    c.add_argument("--cargo-json")
    c.add_argument("--list", default=LIST)
    a = sub.add_parser("args")
    a.add_argument("test")
    a.add_argument("--list", default=LIST)
    args = ap.parse_args()
    if args.cmd == "check":
        sys.exit(check(args.list, os.path.abspath(args.rust), os.path.abspath(args.port),
                       args.cargo_json))
    print(" ".join(skip_args(args.list, args.test)))


if __name__ == "__main__":
    main()
