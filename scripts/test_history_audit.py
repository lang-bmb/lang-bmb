#!/usr/bin/env python3
"""Self-test of scripts/history_audit.py on a history made here: the lines of
a run that carries the solver's answers from pair to pair are the lines of a
run whose caches start empty, and a pair whose line is on disk is not run
again. Needs target/debug/bmb."""
import json
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import history_audit

ROOT = Path(__file__).resolve().parent.parent
BASE = (ROOT / "tests" / "verify" / "pass" / "key_element_facts.bmb").read_text(encoding="utf-8")


def git(repo, *args):
    subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
                   cwd=repo, check=True, capture_output=True)


def main() -> int:
    bmb = str(ROOT / "target" / "debug" / "bmb")
    # Four edits of one program: a rename (the proof is reused), a field's
    # type (a fact of the key changes), a body, and a comment after it all
    # (the code is reused too).
    versions = [BASE, BASE.replace("fn items(", "fn names("),
                BASE.replace("fn items(", "fn names(").replace("n: i32", "n: i64"),
                BASE.replace("fn items(", "fn names(").replace("n: i32", "n: i64")
                    .replace("0 <= i && i <= v.len()", "i <= v.len()")]
    versions.append(versions[-1] + "// The end.\n")
    assert len(set(versions)) == 5
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d) / "repo"
        (repo / "p").mkdir(parents=True)
        git(repo, "init", "-q")
        for k, text in enumerate(versions):
            (repo / "p" / "a.bmb").write_text(text, encoding="utf-8")
            git(repo, "add", "-A")
            git(repo, "commit", "-q", "-m", f"v{k}")
        pairs = history_audit.commits(repo, "p", 4)
        assert len(pairs) == 4

        def run(**kw):
            lines = []
            bad = history_audit.audit(repo, "p", pairs, kw.pop("bmb", bmb), 1, out=lines.append, **kw)
            return bad, [json.loads(x) for x in lines]

        bad, plain = run()
        assert bad == 0 and len(plain) == 4, plain
        assert all(r["definitions"] > 0 and r["differences"] == [] and r["key_mismatches"] == [] for r in plain), plain
        # The code is compared too, and there is code to compare.
        assert all(r["code"] > 0 for r in plain) and plain[-1]["code_reused"] > 0, plain
        rows = Path(d) / "rows"
        rows.mkdir()
        bad, carried = run(carry=True, rows=rows)
        assert bad == 0 and carried == plain, (carried, plain)
        assert len(list(rows.glob("*.json"))) == 4
        # Every line is on disk: nothing runs (this compiler does not exist).
        bad, again = run(rows=rows, bmb=str(Path(d) / "no-such-compiler"))
        assert bad == 0 and again == plain
        # A difference on disk still fails the run.
        f = sorted(rows.glob("*.json"))[0]
        f.write_text(json.dumps(dict(json.loads(f.read_text()), differences=["p::kf::names"])))
        bad, _ = run(rows=rows, bmb=str(Path(d) / "no-such-compiler"))
        assert bad == 1
    print("history_audit: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
