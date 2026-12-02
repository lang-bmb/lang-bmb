#!/usr/bin/env python3
"""The touch audit: what the proof encoder reads of types, against the keys.

  scripts/touch_audit.py [--jobs N] [--groups run,std,port] [--bmb BMB]
                         [--out DIR] [--port-cache DIR]

A prototype that only measures. `bmb verify` under `BMB_TOUCH_AUDIT=FILE`
(compiler/src/touch.rs) writes one JSON line per definition it encodes: the
properties of type declarations and hidden spec fns the encoder's helpers
read (`variants`, `recursive`, `invariants`, `spec-leaves`, `fields` with
the function that asked, and `datatype`: a query declares the type's
datatype), what the definition's full proof key holds of
each of them, the touches the key does not cover (`uncovered`), the fields
the encoder found by name that the key does not hold (`fields_unheld`), and
the types the key holds whole by its static rule of which the encoder asked
nothing but fields (`whole_untouched`). A row also says when the key holds
every struct whole because a type the proof read was not among the types it
reached by fields (`widened`), and a definition that has no key at all, so
that nothing is stored for it, has a row that says only that (`no_key`).

A key holds the type of every field its own texts name (ADR-0174), and the
encoder finds a field by name only in a text the key holds. So
`fields_unheld` must be empty: a field in it is one whose declared type
decided an obligation without being in the key.

The programs, each proved with the variable set:

  run    every file of tests/run, alone
  std    every file of lib/std, alone
  port   selfhost/*.bmb as one program. Its obligations are first proved
         into a proof cache as the gate does (scripts/port_proof.py), or
         taken from `--port-cache DIR` (a directory that holds such a
         `proofs` file). The audited runs read copies of that cache
         without its definition cache (`defs`): a definition the
         definition cache answers is not encoded, and has no row. The
         definitions are dealt out to the processes as port_proof.py deals
         them (`--def`), and a last run over the merged caches encodes
         what is left (the spec fns with obligations of their own).

The rows are kept under `--out DIR` (default target/touch-audit), one file
per program. Printed: the totals per group and overall (definitions,
touches by kind, `fields` touches by calling function), every `uncovered`
row, every `fields` touch of a type the key does not reach, and the
`whole_untouched` counts. The exit code is 1 when a run did not write its
rows or a row has a field in `fields_unheld`; an `uncovered` row is a
finding to read, not a failure.
BMB is the compiler under test (default target/release/bmb).
"""
import argparse
import collections
import concurrent.futures
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import port_proof  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
GROUPS = ["run", "std", "port"]
KINDS = ["variants", "datatype", "recursive", "invariants", "spec-leaves", "fields"]


def files(d):
    return sorted(str(p.relative_to(ROOT)) for p in (ROOT / d).glob("*.bmb"))


def programs(group):
    """(name, [files]) for each program of a group."""
    if group == "run":
        return [(f, [f]) for f in files("tests/run")]
    if group == "std":
        return [(f, [f]) for f in files("lib/std")]
    raise ValueError(group)


def audit(bmb, rows, flags, sources):
    """Proves `sources` with the audit on; the exit code of `bmb verify`."""
    rows.parent.mkdir(parents=True, exist_ok=True)
    rows.unlink(missing_ok=True)
    env = dict(os.environ, BMB_TOUCH_AUDIT=str(rows))
    r = subprocess.run([bmb, "verify", *flags, *sources], cwd=ROOT, env=env,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    return r.returncode, r.stdout


def port_runs(bmb, given, out, jobs):
    """The audited runs of the port: (name, cache directory, flags) for each
    process, every cache with the port's proofs and no definition cache."""
    sources = files("selfhost")
    if given:
        proofs = Path(given) / "proofs"
    else:
        full = out / "port-proof"
        r = subprocess.run([sys.executable, str(ROOT / "scripts/port_proof.py"), "--jobs", str(jobs),
                            "--bmb", bmb, str(full), *sources], cwd=ROOT)
        if r.returncode != 0:
            sys.exit("touch_audit: the port is not proved")
        proofs = full / "proofs"
    names = port_proof.definitions(bmb, [str(ROOT / f) for f in sources])
    jobs = max(1, min(jobs, len(names)))
    runs = []
    for i in range(jobs):
        cache = out / f"port-cache.part{i}"
        if cache.exists():
            shutil.rmtree(cache)
        cache.mkdir(parents=True)
        shutil.copy(proofs, cache / "proofs")
        runs.append((f"selfhost.part{i}", cache, [x for n in names[i::jobs] for x in ("--def", n)]))
    return runs, sources


class Totals:
    def __init__(self):
        self.rows = 0
        self.defs = set()
        self.statuses = 0
        self.kinds = collections.Counter()      # distinct (def, item) per kind
        self.calls = collections.Counter()      # helper calls per kind
        self.callers = collections.Counter()    # distinct (def, type) per calling function
        self.caller_calls = collections.Counter()
        self.uncovered = []
        self.fields_absent = []
        self.fields_unheld = 0                  # distinct (def, type, field)
        self.fields_unheld_defs = 0
        self.unheld_types = collections.Counter()
        self.unnamed_revealed = 0
        self.reasons = collections.Counter()    # touches covered for a reason, not by the item
        self.whole_untouched = collections.Counter()   # by type
        self.whole_untouched_defs = 0
        self.whole_held = 0                     # (def, type) pairs held whole by the rule
        self.whole_asked = collections.Counter()    # those pairs by the properties asked of the type
        self.no_key = []                        # definitions nothing is stored for
        self.widened = []                       # definitions whose key holds every struct whole

    def add(self, program, row):
        self.rows += 1
        self.defs.add((program, row["def"]))
        if row.get("no_key"):
            self.no_key.append((program, row["def"]))
            return
        if row.get("widened"):
            self.widened.append((program, row["def"]))
        for t in row["touches"]:
            self.kinds[t["kind"]] += 1
            self.calls[t["kind"]] += t["n"]
            if "by" in t:
                self.reasons[(t["kind"], t["by"].split(" of ")[0])] += 1
            if t["kind"] == "fields":
                self.callers[t["caller"]] += 1
                self.caller_calls[t["caller"]] += t["n"]
        for u in row["uncovered"]:
            self.uncovered.append((program, row["def"], u))
        for u in row["fields_absent"]:
            self.fields_absent.append((program, row["def"], u))
        self.fields_unheld += len(row["fields_unheld"])
        self.fields_unheld_defs += 1 if row["fields_unheld"] else 0
        for u in row["fields_unheld"]:
            self.unheld_types[u["type"]] += 1
        self.unnamed_revealed += row["unnamed_revealed"]
        self.whole_held += sum(1 for h in row["key"].values() if h.startswith("whole rule"))
        asked = collections.defaultdict(set)
        for t in row["touches"]:
            if "type" in t:
                asked[t["type"]].add(t["kind"])
        for ty, h in row["key"].items():
            if h.startswith("whole rule"):
                kind = "struct" if "(struct)" in h else "enum"
                self.whole_asked[(kind, " ".join(k for k in KINDS if k in asked[ty]) or "nothing")] += 1
        if row["whole_untouched"]:
            self.whole_untouched_defs += 1
        for w in row["whole_untouched"]:
            self.whole_untouched[(w["type"], w["key"])] += 1

    def merge(self, o):
        self.rows += o.rows
        self.defs |= o.defs
        self.statuses += o.statuses
        for a, b in ((self.kinds, o.kinds), (self.calls, o.calls), (self.callers, o.callers),
                     (self.caller_calls, o.caller_calls), (self.whole_untouched, o.whole_untouched),
                     (self.unheld_types, o.unheld_types), (self.reasons, o.reasons),
                     (self.whole_asked, o.whole_asked)):
            a.update(b)
        self.fields_unheld += o.fields_unheld
        self.fields_unheld_defs += o.fields_unheld_defs
        self.unnamed_revealed += o.unnamed_revealed
        self.uncovered += o.uncovered
        self.fields_absent += o.fields_absent
        self.no_key += o.no_key
        self.widened += o.widened
        self.whole_untouched_defs += o.whole_untouched_defs
        self.whole_held += o.whole_held


def report(name, t, verbose):
    print(f"== {name}")
    print(f"definitions encoded: {len(t.defs)} ({t.rows} rows)")
    print("touches by kind (distinct definition and type or spec fn; helper calls):")
    for k in KINDS:
        print(f"  {k:12} {t.kinds[k]:8} {t.calls[k]:10}")
    print(f"uncovered: {len(t.uncovered)}")
    for (kind, why), n in sorted(collections.Counter((u["kind"], u["why"].split(";")[0]) for _, _, u in t.uncovered).items()):
        print(f"  {n:8} {kind}: {why}")
    print("touches of an item the key does not reach, covered for a reason:")
    for (kind, by), n in sorted(t.reasons.items()):
        print(f"  {n:8} {kind}: {by}")
    print(f"fields touches of a type the key does not reach: {len(t.fields_absent)}")
    print(f"fields found by name that the key does not hold: {t.fields_unheld} (definition, struct, field)"
          f" in {t.fields_unheld_defs} definitions, {len(t.unheld_types)} structs")
    print(f"revealed definitions built that no query names (their touches are left out): {t.unnamed_revealed}")
    print(f"definitions whose key holds every struct whole (a type read was not reached by fields): {len(t.widened)}")
    print(f"definitions without a key (nothing is stored for them): {len(t.no_key)}")
    structs = sum(n for (_, h), n in t.whole_untouched.items() if "(struct)" in h)
    enums = sum(n for (_, h), n in t.whole_untouched.items() if "(enum)" in h)
    print(f"whole_untouched: {structs + enums} (definition, type) pairs of {t.whole_held} held whole by the rule"
          f" ({structs} structs, {enums} enums), in {t.whole_untouched_defs} definitions,"
          f" {len(t.whole_untouched)} distinct types")
    print("  held whole by the rule, by what the encoder asked of the type:")
    for (kind, asked), n in sorted(t.whole_asked.items(), key=lambda x: (x[0][0], -x[1])):
        print(f"  {n:8} {kind}: {asked}")
    if not verbose:
        return
    print("fields touches by calling function (distinct definition and type; calls):")
    for c, n in sorted(t.callers.items(), key=lambda x: (-x[1], x[0])):
        print(f"  {c:36} {n:8} {t.caller_calls[c]:10}")
    for what, defs in (("every struct whole", t.widened), ("no key", t.no_key)):
        for program, d in defs:
            print(f"  {what}: {program} {d}")
    print("uncovered rows:")
    # Every row is in the files under --out; here, each kind of row once
    # per item, with the definitions that have it.
    kinds = collections.defaultdict(list)
    for program, d, u in t.uncovered:
        item = u.get("type") or u.get("spec")
        kinds[(u["kind"], item, u["key"].split(" ")[0], u["why"])].append(f"{program} {d}")
    for (kind, item, key, why), where in sorted(kinds.items()):
        shown = ", ".join(where[:3]) + (f", .. ({len(where)} definitions)" if len(where) > 3 else "")
        print(f"  {kind} of {item}; key: {key} ({why}): {shown}")
    print("fields touches of a type the key does not reach:")
    seen = collections.defaultdict(set)
    for program, d, u in t.fields_absent:
        seen[(program, d, u["type"])].add(u["caller"])
    print(f"  {len(seen)} (definition, type) pairs; by calling function:")
    for c, n in sorted(collections.Counter(c for cs in seen.values() for c in cs).items(), key=lambda x: (-x[1], x[0])):
        print(f"    {c:36} {n:8}")
    print("whole_untouched by type (definitions whose key holds it whole and asked only fields):")
    for (ty, h), n in sorted(t.whole_untouched.items(), key=lambda x: (-x[1], x[0])):
        print(f"  {n:6} {ty} [{h}]")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    ap.add_argument("--groups", default=",".join(GROUPS))
    ap.add_argument("--bmb", default=str(ROOT / "target/release/bmb"))
    ap.add_argument("--out", default=str(ROOT / "target/touch-audit"))
    ap.add_argument("--port-cache", default=None)
    a = ap.parse_args()
    bmb, out = str(Path(a.bmb).resolve()), Path(a.out).resolve()
    groups = [g for g in a.groups.split(",") if g]
    all_totals, missing = Totals(), []
    for g in groups:
        if g == "port":
            runs, sources = port_runs(bmb, a.port_cache, out, a.jobs)
            progs = [(name, sources, ["--cache", str(cache), *defs]) for name, cache, defs in runs]
        else:
            progs = [(name, sources, []) for name, sources in programs(g)]

        def one(prog):
            name, sources, flags = prog
            rows = out / g / (Path(name).name + ".jsonl")
            code, text = audit(bmb, rows, flags, sources)
            return name, rows, code, text

        totals = Totals()
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, a.jobs)) as ex:
            results = list(ex.map(one, progs))
        if g == "port":
            # What no process was given: over the merged definition caches,
            # only those are encoded.
            merged = out / "port-cache"
            port_proof.merge([cache for _, cache, _ in runs], merged)
            results.append(one(("selfhost.rest", sources, ["--cache", str(merged)])))
        for name, rows, code, text in results:
            statuses = [json.loads(line) for line in text.splitlines() if line.startswith('{"def"')]
            totals.statuses += len(statuses)
            if not rows.exists():
                # A program with nothing to encode writes no file.
                if any(s.get("obligations") for s in statuses) or (code != 0 and not statuses):
                    missing.append(f"{name}: no rows (bmb verify ended with {code})")
                continue
            for line in rows.read_text(encoding="utf-8").splitlines():
                totals.add("selfhost" if g == "port" else name, json.loads(line))
        report(g, totals, False)
        all_totals.merge(totals)
    report("all", all_totals, True)
    for m in missing:
        print(f"touch_audit: {m}")
    if all_totals.fields_unheld:
        print(f"touch_audit: {all_totals.fields_unheld} fields the encoder found by name are in no key")
    return 1 if missing or all_totals.fields_unheld else 0


if __name__ == "__main__":
    sys.exit(main())
