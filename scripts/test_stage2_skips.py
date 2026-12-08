#!/usr/bin/env python3
"""scripts/stage2_skips.py: the list of tests the stage 2 gate leaves out is
refused when the port has a surface it names, when a probe asks for nothing
the Rust compiler knows, and when a test is named twice; the arguments of a
test executable skip exactly its listed tests."""
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import stage2_skips  # noqa: E402


def compiler(d, name, known):
    """A stand-in compiler: usage and exit 2 unless its first two arguments are in `known`."""
    p = Path(d) / name
    tests = " || ".join(f'[ "$1 $2" = "{k}" ]' for k in known) or "false"
    p.write_text(f'#!/bin/sh\nif {tests}; then exit 0; fi\necho "usage:"; exit 2\n')
    p.chmod(0o755)
    return str(p)


def listed(d, surfaces):
    p = Path(d) / "skips.json"
    p.write_text(json.dumps({"file": "x.bmb", "surfaces": surfaces}))
    return str(p)


def main():
    with tempfile.TemporaryDirectory() as d:
        rust = compiler(d, "rust", ["mcp --old", "mcp --both"])
        port = compiler(d, "port", ["mcp --both"])
        old = {"surface": "old", "probe": ["mcp", "--old", "{dir}"], "tests": {"mcp": ["a", "b"]}}
        both = {"surface": "both", "probe": ["mcp", "--both", "{dir}"], "tests": {"mcp": ["c"]}}
        typo = {"surface": "typo", "probe": ["mcp", "--odl", "{dir}"], "tests": {"mcp": ["d"]}}
        twice = {"surface": "old again", "probe": ["mcp", "--old", "{dir}"], "tests": {"mcp": ["a"]}}
        err = sys.stderr
        sys.stderr = open(os.devnull, "w")
        try:
            assert stage2_skips.check(listed(d, [old]), rust, port, None) == 0
            # The port has the surface: its test belongs in the gate.
            assert stage2_skips.check(listed(d, [old, both]), rust, port, None) == 1
            # A probe neither compiler knows says nothing about the port.
            assert stage2_skips.check(listed(d, [typo]), rust, port, None) == 1
            assert stage2_skips.check(listed(d, [old, twice]), rust, port, None) == 1
        finally:
            sys.stderr = err
        path = listed(d, [old])
        assert stage2_skips.skip_args(path, "mcp") == ["--exact", "--skip", "a", "--skip", "b"]
        assert stage2_skips.skip_args(path, "verify") == []
    # The list of the tree: every surface has a probe and names a test.
    data = stage2_skips.load(stage2_skips.LIST)
    assert (ROOT / data["file"]).is_file()
    for s in data["surfaces"]:
        assert s["probe"] and any(s["tests"].values()), s["surface"]
    print("stage2 skips: ok")


if __name__ == "__main__":
    main()
