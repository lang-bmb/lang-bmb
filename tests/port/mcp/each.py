#!/usr/bin/env python3
"""One program through the tools of `bmb mcp` that only the server reaches.

    each.py BMB0 BMB ROOT FILE

The workspace `a` is the program imported by BMB0 (the Rust compiler on
both sides); a program it does not take is copied as `a/src/x.bmb`, a
workspace that does not check. The sessions, written as a script for
session.py (in this directory, whose head describes the lines):

  - `--stats` on `a`: `verify`;
  - `--bounded --write-tool --rename-ops` on `a`: the map in windows; the
    first function renamed with the identity it has.
"""
import json
import os
import shutil
import subprocess
import sys


def fns_of(doc, prefix=""):
    out = []
    for name, unit in doc.items():
        path = prefix + name
        for f, body in unit.get("fns", {}).items():
            out.append((f"{path}::{f}", f"/{path.replace('::', '/units/')}/fns/{f}", body))
        out += fns_of(unit.get("units", {}), path + "::")
    return out


def main():
    bmb0, bmb, root, file = sys.argv[1:5]
    here = os.path.dirname(os.path.abspath(__file__))
    quiet = dict(stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if subprocess.run([bmb0, "import", "a", file], **quiet).returncode != 0:
        os.makedirs("a/src", exist_ok=True)
        shutil.copy(file, "a/src/x.bmb")
    r = subprocess.run([bmb0, "ast", "a"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    doc = json.loads(r.stdout) if r.returncode == 0 else None
    fns = fns_of(doc) if doc else []
    n = [0]
    lines = []

    def call(tool, args):
        n[0] += 1
        lines.append("> " + json.dumps({"jsonrpc": "2.0", "id": n[0], "method": "tools/call",
                                        "params": {"name": tool, "arguments": args}}, separators=(",", ":")))

    lines.append("start a --stats")
    call("verify", {})
    lines.append("stop")
    lines.append("start a --bounded --write-tool --rename-ops")
    call("map", {})
    call("map", {"offset": 20, "limit": 10})
    lines.append("ids a")
    if fns:
        call("write", {"expect": [{"def": fns[0][0], "id": "@id{%s}" % fns[0][0]}],
                       "rename": [{"def": fns[0][0], "to": "renamed_by_the_test"}]})
    lines.append("stop")
    lines.append("tree")
    with open("each.txt", "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    code = subprocess.run([sys.executable, os.path.join(here, "session.py"), bmb0, bmb, root, "each.txt"]).returncode
    os.remove("each.txt")
    return code


if __name__ == "__main__":
    sys.exit(main())
