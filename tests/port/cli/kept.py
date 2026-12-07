#!/usr/bin/env python3
"""The Rust compiler's usage text as the port's: without the commands and
the `bmb mcp` flags of the candidate surfaces the port does not take (the
unified-diff and JSON syntax-tree edit tools, `bmb ast`, the invariant
probe, the tool descriptions of --tool-docs, the second window size).

    kept.py < TEXT

Everything else passes unchanged. A usage text that has none of the parts
this takes out fails the run: the filter would then hide nothing and the
case would compare by accident.
"""
import re
import sys

PARAGRAPHS = ["  bmb probe --def", "  bmb ast <file.bmb>"]
FLAGS = ("[--write-tool] [--compact] [--tool-docs] [--file-tools] [--ast-tools] [--item-docs] [--stats] "
         "[--bounded|--bounded-16k] [--rename-ops] DIR")
KEPT_FLAGS = "[--write-tool] [--compact] [--item-docs] [--stats] [--bounded] [--rename-ops] DIR"
PAD = " " * 28


def kept(text):
    if "usage:" not in text:
        return text
    lines = text.split("\n")
    out = []
    skipping = False
    cut = 0
    for line in lines:
        if any(line.startswith(p) for p in PARAGRAPHS):
            skipping = True
            cut += 1
            continue
        if skipping and (line.startswith(PAD) or line == ""):
            if line.startswith(PAD):
                continue
        skipping = False
        out.append(line)
    text = "\n".join(out)
    if FLAGS not in text or cut != text.count("usage:") * len(PARAGRAPHS):
        sys.exit("kept.py: the usage text is not the one this filter was written for")
    text = text.replace(FLAGS, KEPT_FLAGS)
    text, a = re.subn(r"(as a count\);) --tool-docs gives\n(?:%s.*\n)*?(%s--bounded gives)" % (PAD, PAD), r"\1\n\2", text)
    text, b = re.subn(r"\n%s--bounded-16k is the same at 16384 bytes \(the default is\n%smeasured\); " % (PAD, PAD), "\n" + PAD, text)
    if a == 0 or a != b:
        sys.exit("kept.py: the `bmb mcp` paragraph is not the one this filter was written for")
    return text


if __name__ == "__main__":
    sys.stdout.write(kept(sys.stdin.read()))
