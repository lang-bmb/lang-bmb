#!/usr/bin/env python3
"""The gate's own scripts: scripts/fresh.sh fails on
a stale generated document within seconds and names it, the gate lock lets
one holder run at a time, scripts/tree_state.py sees what a run left, and
the nightly workflow runs every case of the port's nightly set."""
import fcntl
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import difftest  # noqa: E402
import key_audit  # noqa: E402
import tree_state  # noqa: E402


def copy_of_tree(dst):
    """The files of the tree as they are now (not the ignored ones), with this tree's build."""
    files = subprocess.run(["git", "ls-files", "-z", "-co", "--exclude-standard"], cwd=ROOT, capture_output=True, text=True,
                           check=True).stdout.split("\0")
    for rel in filter(None, files):
        src = ROOT / rel
        if not src.is_file():  # deleted and not yet committed
            continue
        out = dst / rel
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(src.read_bytes())
        out.chmod(src.stat().st_mode)
    (dst / "target").symlink_to(ROOT / "target")
    # The port's inputs are the tracked files.
    subprocess.run(["git", "init", "-q"], cwd=dst, check=True)
    subprocess.run(["git", "add", "-A"], cwd=dst, check=True)


def fresh(root):
    env = dict(os.environ, BMB_FRESH_NO_BUILD="1")
    start = time.monotonic()
    r = subprocess.run([str(root / "scripts" / "fresh.sh")], capture_output=True, text=True, env=env)
    return r, time.monotonic() - start


def test_fresh_names_each_stale_document():
    with tempfile.TemporaryDirectory() as t:
        root = Path(t)
        copy_of_tree(root)
        r, _ = fresh(root)
        assert r.returncode == 0, r.stderr
        # one stale document
        with open(root / "docs" / "diagnostics.md", "a") as f:
            f.write("\nstale\n")
        # a port file out of the normal form, an input missing in the allow-list
        with open(root / "selfhost" / "types.bmb", "a") as f:
            f.write("\n\n")
        ported = root / "tests" / "port" / "emit" / "ported.txt"
        ported.write_text(ported.read_text().replace("tests/lib_run/utf8.bmb\n", ""))
        r, took = fresh(root)
        assert r.returncode == 1, r.stdout + r.stderr
        assert "fresh: diagnostic codes document" in r.stderr, r.stderr
        assert "fresh: the port in normal form" in r.stderr, r.stderr
        assert "fresh: the port's emit allow-list" in r.stderr, r.stderr
        assert "tests/lib_run/utf8.bmb: stage0 lowers it" in r.stderr, r.stderr
        assert "fresh: language reference index" not in r.stderr, r.stderr
        assert took < 120, took


def test_one_gate_at_a_time():
    with tempfile.TemporaryDirectory() as t:
        lock, out = os.path.join(t, "gate.lock"), os.path.join(t, "ran")
        env = dict(os.environ, BMB_GATE_LOCK=lock)
        env.pop("BMB_GATE_LOCK_HELD", None)
        cmd = [str(ROOT / "scripts" / "with_gate_lock.sh"), "sh", "-c", f'echo "$BMB_GATE_LOCK_HELD" > {out}']
        with open(lock, "w") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            waiting = subprocess.Popen(cmd, env=env, stderr=subprocess.PIPE, text=True)
            time.sleep(1.0)
            assert waiting.poll() is None and not os.path.exists(out), "ran under a held lock"
            # a gate started by the holder (gate_power.py) does not wait for itself
            inner = os.path.join(t, "inner")
            subprocess.run([cmd[0], "sh", "-c", f"echo in > {inner}"], env=dict(env, BMB_GATE_LOCK_HELD="1"),
                           check=True, timeout=10)
            assert os.path.exists(inner)
        assert waiting.wait(timeout=10) == 0
        assert "waiting" in waiting.stderr.read()
        assert open(out).read().strip() == "1"


def test_one_job_can_have_its_own_time_limit():
    """--timeout stops every job; --limit gives one job more, and names a job that exists."""
    run = lambda *a: subprocess.run([sys.executable, str(ROOT / "scripts" / "gate_jobs.py"), "--prefix", "limit test ",
                                     "--timeout", "1", *a], capture_output=True, text=True, timeout=60)
    r = run("--job", "long=sleep 3", "--job", "other=sleep 3", "--limit", "long=30")
    assert r.returncode != 0, r.stdout
    assert re.search(r"(?m)^ +ok .* limit test long$", r.stdout), r.stdout
    assert re.search(r"(?m)^ +FAILED \(timeout\) .* limit test other$", r.stdout), r.stdout
    r = run("--job", "long=true", "--limit", "lnog=30")
    assert r.returncode != 0 and "no such job" in r.stderr, r.stdout + r.stderr


def test_a_run_that_leaves_a_file_shows():
    with tempfile.TemporaryDirectory() as t:
        root = Path(t)
        git = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *a], cwd=root,
                                        check=True, capture_output=True)
        git("init", "-q")
        (root / ".gitignore").write_text("target/\n")
        (root / "kept.txt").write_text("a\n")
        (root / "edited.txt").write_text("a\n")
        git("add", ".")
        git("commit", "-qm", "c")
        (root / "edited.txt").write_text("already uncommitted\n")
        (root / "mine.txt").write_text("already there\n")
        before = tree_state.snapshot(root)
        assert tree_state.left(before, root) == []
        (root / "target").mkdir()
        (root / "target" / "x").write_text("ignored\n")
        assert tree_state.left(before, root) == []
        (root / "x.bmb").write_text("fn main() {}\n")
        (root / "kept.txt").write_text("changed by a test\n")
        assert tree_state.left(before, root) == [" M kept.txt", "?? x.bmb"]


def test_the_key_audit_asks_for_every_table_of_the_checker():
    """A table no edit changed is named, unless it is said who reads it; and
    saying so of a table the prover reads does not pass."""
    said = [re.search(r"the table `(\w+)`", g).group(1) for g in key_audit.table_gaps({})]
    assert {"types", "calls", "may_untrusted", "text"} <= set(said) and not set(said) & set(key_audit.UNREAD), said
    every = {t: {"spec": 1} for t in said}
    assert key_audit.table_gaps(every) == []
    del every["targs"]
    assert len(key_audit.table_gaps(every)) == 1
    key_audit.UNREAD["targs"] = "a wrong reason"
    try:
        assert any("reads it" in g for g in key_audit.table_gaps(every)), key_audit.table_gaps(every)
    finally:
        del key_audit.UNREAD["targs"]


def test_the_parts_of_the_key_audit_are_the_whole():
    """Every file is in one part; a table that one part changes is asked of
    the parts together, and a part that is not there does not pass."""
    files = [str(i) for i in range(7)]
    parts = [key_audit.part_of(files, f"{i}/3") for i in (1, 2, 3)]
    assert sorted(sum(parts, [])) == files and all(parts), parts
    said = [re.search(r"the table `(\w+)`", g).group(1) for g in key_audit.table_gaps({})]
    with tempfile.TemporaryDirectory() as d:
        one, two = Path(d) / "1.json", Path(d) / "2.json"
        one.write_text(json.dumps({"shard": "1/2", "tables": {t: {"spec": 1} for t in said[1:]}}))
        two.write_text(json.dumps({"shard": "2/2", "tables": {said[0]: {"rename": 1}}}))
        assert key_audit.joined([one, two]) == []
        two.write_text(json.dumps({"shard": "2/2", "tables": {}}))
        assert len(key_audit.joined([one, two])) == 1
        assert "the parts are not" in key_audit.joined([one])[0]
        assert "the parts are not" in key_audit.joined([one, one])[0]


def test_the_key_audit_names_a_key_that_stayed():
    """A definition reused under the key it had, of which a row it reads
    changed: of the proof not for a rename, of the code for one too."""
    before = {("I", "m::f"): "a", ("P", "m::f"): "b", ("P", "m::g"): "c", ("I", "m::g"): "d"}
    after = dict(before) | {("P", "m::g"): "e"}
    changed = {"types": ["m::f", "m::g"], "unfolds": ["m::f"], "const_reads": ["m::f"], "adts": []}
    both = {"code of m::f": ["types"], "proof of m::f": ["types", "unfolds"], "code of m::g": ["types"]}
    assert key_audit.missed("spec", before, after, changed) == both
    del both["proof of m::f"]
    assert key_audit.missed("spec", before, after, changed, ["m::f"]) == both
    assert key_audit.missed("rename", before, after, changed) == both
    assert key_audit.missed("trust", before, after, changed | {"may_untrusted": ["m::f"]}) == both
    assert key_audit.missed("spec", before, after, {"const_reads": ["m::f"]}) == {}
    tables = (key_audit.ROOT / "tests" / "tools" / "check_tables.rs").read_text()
    assert all(f'"{x}"' in tables for x in key_audit.CODE_READS + key_audit.PROOF_READS)


def test_the_rows_of_a_definition_hold_the_spec_fns_its_uses_names():
    """A spec fn that only `#[uses(..)]` reveals: its body is a row of the
    proof that names it (`unfolds`), and of no other."""
    text = """#[summary("A spec fn revealed by a list alone")]
mod m {
    spec fn low(x: i64) -> bool { x < 5 }
    spec fn both(x: i64) -> bool { low(x) }
    #[uses(low)]
    proof fn named(x: i64) requires both(x), ensures both(x), {}
    proof fn plain(x: i64) requires both(x), ensures both(x), {}
}
"""
    with tempfile.TemporaryDirectory() as d:
        before, after = Path(d) / "a.bmb", Path(d) / "b.bmb"
        before.write_text(text)
        after.write_text(text.replace("x < 5", "x < 6"))
        r = subprocess.run([key_audit.table_tool()], input=f"{before}\t{after}\n", capture_output=True, text=True, check=True)
    assert json.loads(r.stdout) == {"unfolds": ["m::named"]}, r.stdout


def test_the_nightly_workflow_runs_every_nightly_case():
    """.github/workflows/nightly.yml runs tests/port/nightly/cases.json every
    night as one job per part, and the parts hold every case once: the set
    cannot drop out of CI by an edit of the workflow or of the cases."""
    text = (ROOT / ".github" / "workflows" / "nightly.yml").read_text()
    assert re.search(r"(?m)^on:\n(?:  .*\n)*  schedule:\n    - cron: \"[^\"]+\"$", text), "nightly.yml runs on a schedule"
    jobs = re.split(r"(?m)^  (?=[a-z][a-z-]*:\n)", text.split("\njobs:\n", 1)[1])
    port = [j for j in jobs if re.search(r"(?m)^        run: scripts/port_nightly\.sh ", j)]
    assert len(port) == 1, "one job runs the nightly cases"
    job = port[0]
    parts = re.findall(r"(?m)^        part: \[([0-9, ]+)\]$", job)
    assert len(parts) == 1, "the job has one matrix of parts"
    numbers = [int(x) for x in parts[0].split(",")]
    runs = re.findall(r"(?m)^        run: scripts/port_nightly\.sh (.*)$", job)
    assert runs == [f"--shard ${{{{ matrix.part }}}}/{len(numbers)}"], runs
    assert numbers == list(range(1, len(numbers) + 1)), numbers
    n = len(numbers)
    assert re.search(r"(?m)^    timeout-minutes: \d+$", job), "the job has a time limit"
    assert "if: failure()" in job and "upload-artifact" in job, "a failing part keeps its differences"
    # The script runs the whole set, narrowed only by its arguments.
    sh = (ROOT / "scripts" / "port_nightly.sh").read_text().replace("\\\n", " ")
    runs = re.findall(r"(?m)^python3 scripts/difftest\.py run (\S+) .*$", sh)
    assert runs == ["tests/port/nightly/cases.json"], runs
    assert '"$@"' in re.search(r"(?m)^python3 scripts/difftest\.py run .*$", sh).group(0)
    assert "difftest.py build tests/port/nightly/cases.json target/nightly-build" in sh
    path = ROOT / "tests" / "port" / "nightly" / "cases.json"
    cases = json.loads(path.read_text())["cases"]
    names = [c["name"] for c in cases]
    assert len(set(names)) == len(names), "case names are unique"
    parts, _ = difftest.shards(cases, difftest.load_costs(str(path)), n)
    held = sorted(cases[i]["name"] for p in parts for i in p)
    assert held == sorted(names), "every case is in exactly one part"
    assert all(parts), "every part has a case"
    stale = sorted(set(difftest.load_costs(str(path))) - set(names))
    assert stale == [], f"costs.json names cases that are gone: {stale}"
    # The per-push gate does not run the nightly set.
    assert "nightly" not in (ROOT / "scripts" / "check.sh").read_text()


def test_the_full_chain_is_a_gate_job_and_stage2_runs_the_gate_every_night():
    """scripts/check.sh runs the full chain from the stage1 its cases run,
    and the nightly workflow runs scripts/stage2_gate.sh, which builds the
    chain and gives stage2 to every job of the gate that asks a compiler:
    neither can drop out by an edit of one file."""
    sh = (ROOT / "scripts" / "check.sh").read_text().replace("\\\n", " ")
    job = re.search(r'--job "full fixed point=([^"]*)"', sh)
    assert job, "check.sh has the job"
    assert "scripts/bootstrap.py full " in job.group(1)
    assert "--stage1 target/port-build/stage1" in job.group(1), "the chain starts from the stage1 the cases run"
    text = (ROOT / ".github" / "workflows" / "nightly.yml").read_text()
    assert len(re.findall(r"(?m)^        run: scripts/stage2_gate\.sh$", text)) == 1
    s2 = (ROOT / "scripts" / "stage2_gate.sh").read_text().replace("\\\n", " ")
    assert "scripts/bootstrap.py full " in s2
    assert 'export BMB_UNDER_TEST="$stage2" BMB="$stage2"' in s2
    # Every job of the gate that names a compiler has its twin there.
    gate = set(re.findall(r'--job "([^"=]*)=[^"]*(?:\$BMB_PROOF_BMB|target/debug/bmb|bootstrap\.py|conformance\.py run|std_units\.py)', sh))
    twins = set(re.findall(r'--job "([^"=]*)=', s2))
    # The touch audit reads rows only the Rust compiler writes
    # (BMB_TOUCH_AUDIT); the full chain is that script's own step, and so
    # is the check of the tests it leaves out.
    renamed = {"bootstrap fixed point": "early fixed point", "touch audit": None, "full fixed point": None,
               "stage2 skips": None}
    assert 'scripts/stage2_skips.py check --rust "$rust" --port "$stage2" --cargo-json "$built"' in s2
    assert "--skips tests/port/stage2_skips.json" in s2, "the tests run without the ones the list names"
    missing = sorted(g for g in gate if renamed.get(g, g) is not None and renamed.get(g, g) not in twins)
    assert missing == [], f"stage2_gate.sh has no job for: {missing}"
    assert "--cargo-json" in s2 and "port difftest $i/$port_shards" in s2
    assert "key audit $i/$audit_shards" in s2 and '--joined "${audit_parts[@]}"' in s2
    assert re.search(r'--job "port proof=[^"]*port_proof\.py --bmb \$stage2 ', s2), "stage2 proves the port"


if __name__ == "__main__":
    for name, fn in list(globals().items()):
        if name.startswith("test_"):
            fn()
    print("ok")
