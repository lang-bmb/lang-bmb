#!/usr/bin/env python3
"""The proof keys against the queries, and the keys of the code against the
code, over the compiler's own history.

  scripts/history_audit.py [--pairs N] [--jobs N] [--bmb BMB] [--dir selfhost]
                           [--rows DIR] [--carry]

`scripts/key_audit.py` makes its own edits of small programs. Here the edits
are the ones that were made: for each of the last N pairs of consecutive
commits that changed DIR (first parent), the older version is proved into
an empty cache and lowered, and the newer one is proved and lowered with
`emit-llvm --audit --recompute-keys` over that cache: every definition the
cache would reuse is encoded anyway, and the script the solver receives,
the status and the proved obligations are compared (ADR-0164 decision 5,
ADR-0170); every definition and instance whose code it would reuse is
lowered anyway, and the module text, the runtime checks and the instances
are compared; and for every definition whose
cache entry has unchanged rows, the key written for the newer version is
compared with the key of the entry (ADR-0175 decision 5). A difference of
any kind fails the check. Each pair's line says how much was compared: the
proofs and the pieces of code a run over the same cache reuses
(`proofs_reused` of `definitions`, `code_reused` of `code`). It counts the definitions with
unchanged rows (`keys_clean`) and the others whose entry was found under
their own path by the keys written (`keys_dirty_unchanged`: the rows are
wider than the key by the names). A version the compiler under test does
not check is left out with its pairs.

The whole history of the port is a run of many hours. Two options are for
that run:

  --rows DIR  each pair's line is also written to DIR/<old>-<new>.json, and
              a pair whose file is there is not run again (the line is
              printed from the file). A run that died is started again with
              the same DIR. The files belong to one compiler: use a new DIR
              for another.
  --carry     N pairs at a time (`--jobs`), each older version proved by one
              process into a cache that holds no entry of a definition and
              the solver's answers of the pairs its worker finished before
              (the file `proofs`: an answer is found by the text of the
              query, ADR-0055). What is compared is the same; what is
              trusted in addition is that the same query text has the same
              answer, which is what every warm run trusts. Without --carry
              a pair's cache starts empty and its older version is proved
              by N processes (`scripts/port_proof.py`) and then by one
              over their cache, as the gate proves the port.

BMB is the compiler under test (default target/release/bmb).
"""
import argparse
import json
import os
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DONE = ("history_audit: every reused proof and every reused code is the one a run without the cache gives, "
        "and every definition with unchanged rows has the key of its entry")


def version(root, commit, d, out):
    out.mkdir(parents=True)
    tar = subprocess.run(["git", "archive", commit, d], cwd=root, capture_output=True, check=True).stdout
    subprocess.run(["tar", "-x", "-C", str(out)], input=tar, check=True)
    return sorted(str(p.relative_to(out)) for p in (out / d).glob("*.bmb"))


def union(files, out):
    """The lines of the solver-answer files under their header, each once.
    A file with another header (another cache format) is left out."""
    head, seen, lines = None, set(), []
    for f in files:
        if not os.path.exists(f):
            continue
        t = Path(f).read_text(encoding="utf-8").splitlines()
        if not t or (head is not None and t[0] != head):
            continue
        head = t[0]
        for line in t[1:]:
            if line not in seen:
                seen.add(line)
                lines.append(line)
    if head is not None:
        Path(out).write_text("\n".join([head] + lines) + "\n", encoding="utf-8")


def pair(root, d, old, new, bmb, work, jobs, answers):
    """One pair's line. `answers` is the worker's file of solver answers
    (--carry) or None."""
    od, nd = work / "old", work / "new"
    ofiles, nfiles = version(root, old, d, od), version(root, new, d, nd)
    row = {"old": old[:8], "new": new[:8]}
    if any(subprocess.run([bmb, "check", *fs], cwd=v, capture_output=True).returncode != 0
           for v, fs in ((od, ofiles), (nd, nfiles))):
        return dict(row, left_out="a version does not check")
    cache = work / "cache"
    if answers is None:
        subprocess.run([sys.executable, str(ROOT / "scripts" / "port_proof.py"), "--jobs", str(jobs),
                        "--bmb", bmb, str(cache), *ofiles], cwd=od, capture_output=True)
    else:
        cache.mkdir()
        if answers.exists():
            shutil.copy(answers, cache / "proofs")
    # The single run writes the entries of every definition (after the
    # processes above, those their parts left out) and of its code.
    subprocess.run([bmb, "emit-llvm", "--cache", str(cache), "-o", str(work / "old.ll"), *ofiles],
                   cwd=od, capture_output=True)
    shutil.copytree(cache, work / "warm")
    got = []
    for over, flags in ((cache, ["--audit", "--recompute-keys"]), (work / "warm", [])):
        stats = work / f"{over.name}.json"
        r = subprocess.run([bmb, "emit-llvm", *flags, "--cache", str(over), "--stats", str(stats),
                            "-o", str(work / "new.ll"), *nfiles], cwd=nd, capture_output=True, text=True)
        try:
            got.append(json.loads(stats.read_text()))
        except (OSError, ValueError):
            return dict(row, error=f"exit {r.returncode}: {r.stderr[:200]}")
    s, warm = got
    if answers is not None:
        union([answers, cache / "proofs"], answers)
    row.update(definitions=len(s["encoded"]), proofs_reused=len(warm["reused"]),
               code=len(s["lowered"]), code_reused=len(warm["ir_reused"]), differences=s["audit_mismatches"],
               keys_clean=s["keys_clean"], keys_dirty_unchanged=s["keys_dirty_unchanged"],
               key_mismatches=s["key_mismatches"])
    return row


def audit(root, d, pairs, bmb, jobs, rows=None, carry=False, out=print):
    """The lines of the pairs, in order, given to `out` as each is known in
    order. Returns the number of differences and errors."""
    lines = [None] * len(pairs)
    todo = queue.Queue()
    for k, (old, new) in enumerate(pairs):
        f = rows / f"{old[:8]}-{new[:8]}.json" if rows else None
        if f is not None and f.exists():
            lines[k] = json.loads(f.read_text())
        else:
            todo.put(k)
    lock = threading.Lock()
    shown = [0]

    def show():
        with lock:
            while shown[0] < len(lines) and lines[shown[0]] is not None:
                out(json.dumps(lines[shown[0]]))
                shown[0] += 1

    show()
    with tempfile.TemporaryDirectory() as tmp:
        def worker(n):
            answers = Path(tmp) / f"answers-{n}" if carry else None
            while True:
                try:
                    k = todo.get_nowait()
                except queue.Empty:
                    return
                old, new = pairs[k]
                work = Path(tmp) / str(k)
                row = pair(root, d, old, new, bmb, work, jobs, answers)
                shutil.rmtree(work, ignore_errors=True)
                if rows:
                    f = rows / f"{old[:8]}-{new[:8]}.json"
                    f.with_suffix(".tmp").write_text(json.dumps(row))
                    f.with_suffix(".tmp").rename(f)
                lines[k] = row
                show()

        ts = [threading.Thread(target=worker, args=(n,)) for n in range(jobs if carry else 1)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()
    return sum(1 if "error" in r else len(r.get("differences", [])) + len(r.get("key_mismatches", []))
               for r in lines)


def commits(root, d, n):
    log = subprocess.run(["git", "log", "--first-parent", "--format=%H", f"-{n + 1}", "--", d],
                         cwd=root, capture_output=True, text=True, check=True).stdout.split()
    log = log[::-1]
    return list(zip(log, log[1:]))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--pairs", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    ap.add_argument("--bmb", default=str(ROOT / "target" / "release" / "bmb"))
    ap.add_argument("--dir", default="selfhost")
    ap.add_argument("--rows")
    ap.add_argument("--carry", action="store_true")
    a = ap.parse_args()
    rows = Path(a.rows).resolve() if a.rows else None
    if rows:
        rows.mkdir(parents=True, exist_ok=True)
    bad = audit(ROOT, a.dir, commits(ROOT, a.dir, a.pairs), str(Path(a.bmb).resolve()), a.jobs, rows, a.carry,
                lambda line: print(line, flush=True))
    if bad:
        sys.exit(1)
    print(DONE)


if __name__ == "__main__":
    main()
