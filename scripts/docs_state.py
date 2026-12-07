#!/usr/bin/env python3
"""The public documents agree with what they are derived from.

  scripts/docs_state.py check
  scripts/docs_state.py write

A state written by hand in two places goes stale in one of them. This check
holds the places where a document repeats something the repository already
says:

- the status table of README.md and the layer diagram and table of
  docs/ROADMAP.md are what docs/state.json says (`write` writes them between
  their markers; a state is changed in that file and nowhere else), and a
  layer the file marks done reads "Done" in its state and no other does;
- the units of the standard library named in README.md and docs/DESIGN.md
  are the files of lib/std;
- the summary table of docs/CLAIMS.md (count and names per state) is what
  the claim tables below it say;
- an item under "Now" in docs/ROADMAP.md stays a plan, not a change log: it
  is at most NOW_MAX characters (what was done goes to CHANGELOG.md).

Standard library only.
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STATES = ("Confirmed", "Refuted", "Deterministic evidence", "Measuring", "Pilot", "Not measured",
          "Closed without measurement")
NOW_MAX = 900


def std_units():
    return sorted(p.stem for p in (ROOT / "lib" / "std").glob("*.bmb"))


def check_std(out):
    want = std_units()
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    m = re.search(r"^\| Standard library \|(.*)\|$", readme, re.M)
    got = sorted(re.findall(r"`([a-z0-9_]+)`", m.group(1))) if m else None
    if got != want:
        out.append(f"README.md: the standard library row names {got}, lib/std has {want}")
    design = (ROOT / "docs" / "DESIGN.md").read_text(encoding="utf-8")
    m = re.search(r"^- \*\*The standard library\*\*.*$", design, re.M)
    got = sorted(re.findall(r"`std::([a-z0-9_]+)`", m.group(0))) if m else None
    if got != want:
        out.append(f"docs/DESIGN.md: the standard library line names {got}, lib/std has {want}")


def state():
    data = json.loads((ROOT / "docs" / "state.json").read_text(encoding="utf-8"))
    units = std_units()
    fill = {"{std_count}": str(len(units)), "{std_units}": ", ".join(f"`{u}`" for u in units)}

    def filled(text):
        for k, v in fill.items():
            text = text.replace(k, v)
        return text

    for row in data["status"]:
        row["state"] = filled(row["state"])
    for layer in data["layers"]:
        layer["state"] = filled(layer["state"])
    return data


def status_block(data):
    lines = ["| Area | State |", "| --- | --- |"]
    lines += [f"| {r['area']} | {r['state']} |" for r in data["status"]]
    return "\n".join(lines)


def layers_block(data):
    lines = ["```mermaid", "flowchart LR"]
    for layer in data["layers"]:
        label = "<br/>".join([f"{layer['n']} {layer['node'][0]}"] + layer["node"][1:] + (["done"] if layer["done"] else []))
        lines.append(f"    L{layer['n']}[\"{label}\"]")
    for layer in data["layers"]:
        for after in layer["then"]:
            lines.append(f"    L{layer['n']} --> L{after}")
    lines += ["```", "", "| Layer | Content | State |", "| --- | --- | --- |"]
    lines += [f"| {layer['n']} {layer['name']} | {layer['content']} | {layer['state']} |" for layer in data["layers"]]
    return "\n".join(lines)


# (file, marker name, the block's text)
def blocks():
    data = state()
    return [("README.md", "status", status_block(data)), ("docs/ROADMAP.md", "layers", layers_block(data))]


def marked(name):
    return (f"<!-- state:{name} begin (docs/state.json, scripts/docs_state.py write; do not edit by hand) -->",
            f"<!-- state:{name} end -->")


def with_block(text, name, block):
    """`text` with the block between the markers of `name` replaced, or None without the markers."""
    begin, end = marked(name)
    m = re.search(re.escape(begin) + r"\n.*?" + re.escape(end), text, re.S)
    if not m:
        return None
    return text[:m.start()] + begin + "\n" + block + "\n" + end + text[m.end():]


def check_state(out):
    data = state()
    for layer in data["layers"]:
        if layer["done"] != layer["state"].startswith("Done"):
            out.append(f"docs/state.json: layer {layer['n']} is marked done={layer['done']} and its state reads "
                       f"{layer['state'][:40]!r}")
    numbers = {layer["n"] for layer in data["layers"]}
    for layer in data["layers"]:
        for after in layer["then"]:
            if after not in numbers:
                out.append(f"docs/state.json: layer {layer['n']} leads to layer {after}, which is not listed")
    for path, name, block in blocks():
        text = (ROOT / path).read_text(encoding="utf-8")
        new = with_block(text, name, block)
        if new is None:
            out.append(f"{path}: no markers of the generated block state:{name}")
        elif new != text:
            out.append(f"{path}: the block state:{name} is not what docs/state.json says (scripts/docs_state.py write)")


def write():
    for path, name, block in blocks():
        p = ROOT / path
        text = p.read_text(encoding="utf-8")
        new = with_block(text, name, block)
        if new is None:
            raise SystemExit(f"docs_state: {path}: no markers of the generated block state:{name}")
        if new != text:
            p.write_text(new, encoding="utf-8")
            print(f"updated {path}")


def claim_states(text):
    """{state: [claim names]} from the claim tables, in the order written."""
    by = {s: [] for s in STATES}
    for line in text.splitlines():
        m = re.match(r"\| \*\*(H-[A-Z]+)\*\*[^|]*\| ([^|]*)\|", line)
        if not m:
            continue
        state = next((s for s in STATES if m.group(2).strip().startswith(s)), None)
        if state is None:
            raise SystemExit(f"docs_state: {m.group(1)}: a state that is none of {STATES}: {m.group(2).strip()!r}")
        by[state].append(m.group(1))
    return by


def check_claims(out):
    text = (ROOT / "docs" / "CLAIMS.md").read_text(encoding="utf-8")
    by = claim_states(text)
    for state in STATES:
        m = re.search(rf"^\| {re.escape(state)} \| (\d+) \|(.*)\|$", text, re.M)
        if not m:
            out.append(f"docs/CLAIMS.md: the summary has no row for {state}")
            continue
        if int(m.group(1)) != len(by[state]):
            out.append(f"docs/CLAIMS.md: summary says {m.group(1)} {state}, the tables have {len(by[state])}: "
                       + ", ".join(by[state]))
        named = re.findall(r"H-[A-Z]+", m.group(2))
        # A row may say "the rest" instead of naming its claims.
        if named and sorted(named) != sorted(by[state]):
            out.append(f"docs/CLAIMS.md: summary names {sorted(named)} as {state}, the tables have {sorted(by[state])}")


def check_now(out):
    text = (ROOT / "docs" / "ROADMAP.md").read_text(encoding="utf-8")
    m = re.search(r"^## Now\n(.*?)^## ", text, re.M | re.S)
    if not m:
        out.append("docs/ROADMAP.md: no section \"Now\"")
        return
    for line in m.group(1).splitlines():
        if re.match(r"\d+\. ", line) and len(line) > NOW_MAX:
            out.append(f"docs/ROADMAP.md: an item under \"Now\" is {len(line)} characters (at most {NOW_MAX}): "
                       f"{line[:60]}...")


def main(argv):
    if argv == ["write"]:
        write()
        return 0
    if argv != ["check"]:
        raise SystemExit(__doc__)
    out = []
    check_state(out)
    check_std(out)
    check_claims(out)
    check_now(out)
    for line in out:
        print("docs_state: " + line, file=sys.stderr)
    return 1 if out else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
