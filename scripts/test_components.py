#!/usr/bin/env python3
"""Rules of scripts/components.py (ADR-0113)."""
import json
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import components  # noqa: E402


def comp(cid, stage0, port=()):
    return {"id": cid, "name": cid, "phase": "P0", "stage0": list(stage0), "port": list(port), "pin": None,
            "ledger": {"session_tokens": None, "gate_runs": None, "undecided_runs": None, "friction": []}}


def setup(t, comps):
    root = Path(t)
    (root / "compiler" / "src" / "sub").mkdir(parents=True)
    (root / "selfhost").mkdir()
    (root / "tests" / "port").mkdir(parents=True)
    (root / "compiler" / "src" / "a.rs").write_text("fn a() {}\n// note\n#[cfg(test)]\nmod tests {}\n")
    (root / "compiler" / "src" / "sub" / "b.rs").write_text("fn b() {}\n")
    components.save({"components": comps}, root)
    return root


def expect_exit(f):
    try:
        f()
    except SystemExit as e:
        return str(e)
    raise AssertionError("no error")


def main():
    # A change of whole-line comments alone is nothing to port.
    assert components.code_lines("// a\nfn f() {}\n    /// d\n") == ["fn f() {}"]
    with tempfile.TemporaryDirectory() as t:
        root = setup(t, [comp("C0", ["a.rs"])])
        # a file in a subdirectory that no component lists
        assert any("sub/b.rs is in no component" in p for p in components.problems(root))
        components.save({"components": [comp("C0", ["a.rs"]), comp("C1", ["sub/b.rs", "a.rs"])]}, root)
        assert any("a.rs is in C0 and C1" in p for p in components.problems(root))
        components.save({"components": [comp("C0", ["a.rs", "gone.rs"]), comp("C1", ["sub/b.rs"])]}, root)
        assert any("gone.rs does not exist" in p for p in components.problems(root))
        components.save({"components": [comp("C0", ["a.rs"], ["src/x.bmb"]), comp("C1", ["sub/b.rs"])]}, root)
        assert any("not a file under selfhost/" in p for p in components.problems(root))

        # lines before the tests
        assert components.stage0_lines(root / "compiler" / "src" / "a.rs") == 2

        # the pin: only with a port; a pinned component's stage0 change needs a port change
        (root / "selfhost" / "a.bmb").write_text("mod a {\n}\n")
        components.save({"components": [comp("C0", ["a.rs"], ["selfhost/a.bmb"]), comp("C1", ["sub/b.rs"])]}, root)
        assert components.problems(root) == []
        assert "no port files" in expect_exit(lambda: components.pin("C1", False, root))
        assert "not pinned" in expect_exit(lambda: components.pin("C0", True, root))
        components.pin("C0", False, root)
        assert "already pinned" in expect_exit(lambda: components.pin("C0", False, root))
        assert components.problems(root) == []
        # an unpinned component changes freely
        (root / "compiler" / "src" / "sub" / "b.rs").write_text("fn b() { }\n")
        assert components.problems(root) == []
        # the pinned one does not
        (root / "compiler" / "src" / "a.rs").write_text("fn a() { 1; }\n")
        assert any("C0 is pinned" in p for p in components.problems(root))
        assert "the port did not" in expect_exit(lambda: components.pin("C0", True, root))
        # a stage0 change the port already matches: only with a reason, recorded (ADR-0173)
        assert "needs a reason" in expect_exit(lambda: components.pin("C0", True, root, port_unchanged=" "))
        assert "is a repin" in expect_exit(lambda: components.pin("C0", False, root, port_unchanged="why"))
        before = components.load(root)["components"][0]["pin"]
        components.pin("C0", True, root, port_unchanged="the port already has this shape")
        assert components.problems(root) == []
        rec = components.load(root)["components"][0]["stage0_only"]
        assert len(rec) == 1 and rec[0]["reason"] == "the port already has this shape"
        assert rec[0]["stage0_before"] == before["stage0"] and rec[0]["port_after"] == before["port"]
        (root / "compiler" / "src" / "a.rs").write_text("fn a() { 2; }\n")
        (root / "selfhost" / "a.bmb").write_text("mod a {\n    // changed\n}\n")
        # the port changed (and this root is no repository, so HEAD cannot vouch): the flag is refused
        assert "the port files changed" in expect_exit(lambda: components.pin("C0", True, root, port_unchanged="why"))
        components.pin("C0", True, root)
        assert components.problems(root) == []
        # a port-only change (a proof added) is free
        (root / "selfhost" / "a.bmb").write_text("mod a {\n}\n")
        assert components.problems(root) == []
        # a file renamed inside the component counts as a change
        doc = components.load(root)
        assert json.dumps(doc["components"][0]["pin"]) != json.dumps(components.state(comp("C0", ["sub/b.rs"], ["selfhost/a.bmb"]), root))

    # gate B0 reads the repository's port: C0's ported files so far
    assert "C0" in components.b0()["ported"]
    real = components.port_facts
    try:
        with tempfile.TemporaryDirectory() as t:
            root = setup(t, [comp("C2", ["a.rs"], ["selfhost/a.bmb"]), comp("C4", ["sub/b.rs"])])
            (root / "selfhost" / "a.bmb").write_text("mod a {\n}\n")
            facts = {"lines": 12, "spec": 4, "defs": 4, "proved": 1, "obligations": 24, "rlimit": 1200, "escapes": 0}
            components.port_facts = lambda c, r: facts if c["port"] else None
            doc = components.load(root)
            doc["components"][0]["ledger"].update(gate_runs=10, undecided_runs=6)
            components.save(doc, root)
            r = components.b0(root)
            # stage0: a.rs 2 lines, b.rs 1 line; the port is 6 times C2
            assert (r["ratio_whole"], r["ratio_exec"], r["estimate_lines"]) == (6.0, 4.0, 18), r
            assert (r["estimate_obligations"], r["estimate_rlimit"]) == (36, 1800), r
            assert r["missing"] == ["C0", "C1"] and len(r["stop"]) == 3, r
    finally:
        components.port_facts = real

    # lines only the proof reads (ADR-0122)
    src = """mod m {
    spec fn small(x: i64) -> bool { x < 10 }

    spec fn big(x: i64) -> bool
        decreases x,
    {
        if x > 0 { big(x - 1) } else { true }
    }

    #[uses(small)]
    #[effects(pure)]
    fn f(x: i64) -> (r: i64)
        requires small(x),
        ensures small(r),
    {
        let mut i: i64 = 0;
        while i < x
            invariant i <= x,
            decreases x - i,
        {
            assert(i < x);
            proof {
                lemma(i);
            }
            i = i + 1;
        }
        i
    }
}
"""
    assert components.spec_lines(src) == 1 + 5 + 3 + 2 + 1 + 3, components.spec_lines(src)

    assert components.replace(f"a\n{components.BEGIN}\nold\n{components.END}\nb", "NEW") == "a\nNEW\nb"
    assert "no ledger markers" in expect_exit(lambda: components.replace("none", "x"))
    # the repository's components and ledger are current
    assert components.problems() == []
    assert not components.stale(), "the port ledger is stale: run `scripts/components.py ledger --write`"
    # `quick` blanks the proof's columns of the component rows and nothing else
    row = "| C1 | 렉서 | P1 | 862 | 2,004 | 139 | 2.2 | 2.3 | 78 | 78/78 | 617 | 18,381,582 | 0 | — | — | — | 고정 |"
    assert components.without_proof(row) == "| C1 | 렉서 | P1 | 862 | 2,004 | 139 | 2.2 | 2.3 | · | · | · | · | 0 | — | — | — | 고정 |"
    assert components.without_proof("| ID | 구성 요소 |\n마찰:") == "| ID | 구성 요소 |\n마찰:"
    print("ok")


if __name__ == "__main__":
    main()
