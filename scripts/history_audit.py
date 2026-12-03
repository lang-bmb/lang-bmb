#!/usr/bin/env python3
"""The proof keys against the queries, over the compiler's own history.

  scripts/history_audit.py [--pairs N] [--jobs N] [--bmb BMB] [--dir selfhost]

`scripts/key_audit.py` makes its own edits of small programs. Here the edits
are the ones that were made: for each of the last N pairs of consecutive
commits that changed DIR (first parent), the older version is proved into
an empty cache, and the newer one is proved with `--audit --recompute-keys`
over that cache: every definition the cache would reuse is encoded anyway,
and the script the solver receives, the status and the proved obligations
are compared (ADR-0164 decision 5, ADR-0170); and for every definition whose
cache entry has unchanged rows, the key written for the newer version is
compared with the key of the entry (ADR-0175 decision 5). A difference of
either kind fails the check. Each pair's line counts the definitions with
unchanged rows (`keys_clean`) and the others whose entry was found under
their own path by the keys written (`keys_dirty_unchanged`: the rows are
wider than the key by the names). A version the compiler under test does
not check is left out with its pairs.

BMB is the compiler under test (default target/release/bmb).
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def version(commit, d, work):
    out = Path(work) / commit
    if out.exists():  # the newer version of one pair is the older of the next
        return out, sorted(str(p.relative_to(out)) for p in (out / d).glob("*.bmb"))
    out.mkdir()
    tar = subprocess.run(["git", "archive", commit, d], cwd=ROOT, capture_output=True, check=True).stdout
    subprocess.run(["tar", "-x", "-C", str(out)], input=tar, check=True)
    return out, sorted(str(p.relative_to(out)) for p in (out / d).glob("*.bmb"))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--pairs", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    ap.add_argument("--bmb", default=str(ROOT / "target" / "release" / "bmb"))
    ap.add_argument("--dir", default="selfhost")
    a = ap.parse_args()
    bmb = str(Path(a.bmb).resolve())
    log = subprocess.run(["git", "log", "--first-parent", "--format=%H", f"-{a.pairs + 1}", "--", a.dir],
                         cwd=ROOT, capture_output=True, text=True, check=True).stdout.split()
    commits = log[::-1]
    bad = 0
    with tempfile.TemporaryDirectory() as work:
        for old, new in zip(commits, commits[1:]):
            od, ofiles = version(old, a.dir, work)
            nd, nfiles = version(new, a.dir, work)
            row = {"old": old[:8], "new": new[:8]}
            if any(subprocess.run([bmb, "check", *fs], cwd=d, capture_output=True).returncode != 0
                   for d, fs in ((od, ofiles), (nd, nfiles))):
                print(json.dumps(dict(row, left_out="a version does not check")), flush=True)
                continue
            cache = Path(work) / f"cache-{old[:8]}"
            subprocess.run([sys.executable, str(ROOT / "scripts" / "port_proof.py"), "--jobs", str(a.jobs),
                            "--bmb", bmb, str(cache), *ofiles], cwd=od, capture_output=True)
            stats = nd / "stats.json"
            r = subprocess.run([bmb, "verify", "--audit", "--recompute-keys", "--cache", str(cache),
                                "--stats", str(stats), *nfiles],
                               cwd=nd, capture_output=True, text=True)
            try:
                s = json.loads(stats.read_text())
            except (OSError, ValueError):
                print(json.dumps(dict(row, error=f"exit {r.returncode}: {r.stderr[:200]}")), flush=True)
                bad += 1
                continue
            row.update(definitions=len(s["encoded"]), differences=s["audit_mismatches"],
                       keys_clean=s["keys_clean"], keys_dirty_unchanged=s["keys_dirty_unchanged"],
                       key_mismatches=s["key_mismatches"])
            print(json.dumps(row), flush=True)
            bad += len(s["audit_mismatches"]) + len(s["key_mismatches"])
    if bad:
        sys.exit(1)
    print("history_audit: every reused proof is the one a run without the cache gives, "
          "and every definition with unchanged rows has the key of its entry")


if __name__ == "__main__":
    main()
