#!/usr/bin/env python3
"""The bootstrap chains of the port: the early one, in all-checks mode, and
the full one, through the proof gate.

stage1 is the compiler written in BMB (`selfhost/*.bmb`) built by stage0
(`bmb emit-llvm --all-checks` and clang), stage2 the same source built by
stage1, stage3 by stage2 (ADR-0037). The early fixed point holds when the IR
stage2 writes for the source is the IR stage1 wrote (stage2 IR = stage3 IR):
the compiler reproduces itself.

    bootstrap.py run [--keep DIR] [--difftest] [--json]
        builds the chain and compares the IR of the three stages. Exit 1
        when stage2's IR differs from stage1's (no fixed point). With
        `--difftest`, stage2 then stands in for stage1 in the port's
        differential cases (`tests/port/cases.json`): exit 1 when a case
        differs. `--json` prints the measurements as one JSON object.

    bootstrap.py full [--bmb BMB] [--proof DIR] [--stage1 EXE] [--keep DIR] [--json]
        the chain through the whole compiler: every stage is made by
        `bmb build`, which proves the program, drops the runtime checks
        whose proofs are usable, lowers through the incremental cache and
        runs clang itself. stage1 is EXE when given (the gate's
        `target/port-build/stage1`, which stage0 built this way), otherwise
        stage0 builds it here; stage1 builds stage2 and stage2 builds
        stage3. Each build starts from a cache directory that holds the
        proof file of DIR alone (default `target/port-proof`, the gate's
        proof of the port; proved here by BMB when DIR does not exist), so
        every proof is found and every definition is lowered. The IR of a
        stage is the module its builder hands to clang, kept by a `clang`
        placed first on PATH that copies it and runs the real one. Exit 1
        unless stage2 and stage3 are the same bytes, IR and executable, and
        stage1's executable is stage2's: what a check ran through stage1
        it then ran through stage2. Each stage is written as
        `N/stage1` under its own directory, since clang records the name of
        the module's file in the executable.

Standard library only.
"""
import argparse
import glob
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CASES = os.path.join(ROOT, "tests", "port", "cases.json")


def sources():
    return sorted(glob.glob(os.path.join(ROOT, "selfhost", "*.bmb")))


def timed(cmd):
    """Runs `cmd`: (seconds, error text or None)."""
    t = time.monotonic()
    r = subprocess.run(cmd, capture_output=True)
    dt = time.monotonic() - t
    if r.returncode != 0:
        text = (r.stdout + r.stderr).decode("utf-8", "replace")
        return dt, f"{' '.join(cmd[:3])} ..: exit {r.returncode}\n{text[-2000:]}"
    return dt, None


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def chain(bmb, out):
    """Builds stage1, stage2 and stage3's IR under `out`: the measurements,
    or an error text."""
    files = sources()
    m = {"sources": len(files), "source_bytes": sum(os.path.getsize(f) for f in files)}
    compiler = bmb
    for n in (1, 2, 3):
        ll = os.path.join(out, f"stage{n}.ll")
        dt, err = timed([compiler, "emit-llvm", "--all-checks", *files, "-o", ll])
        if err:
            return None, err
        m[f"stage{n - 1}_emit_s"] = round(dt, 2)
        m[f"stage{n}_ir_bytes"] = os.path.getsize(ll)
        m[f"stage{n}_ir_sha256"] = sha(ll)
        if n == 3:
            break
        exe = os.path.join(out, f"stage{n}")
        # The flags of `bmb build` (compiler/src/toolchain.rs).
        dt, err = timed(["clang", "-O2", "-Wno-override-module", "-o", exe, ll])
        if err:
            return None, err
        m[f"stage{n}_clang_s"] = round(dt, 2)
        m[f"stage{n}_bytes"] = os.path.getsize(exe)
        compiler = exe
    m["stage1_ir_is_stage2_ir"] = m["stage1_ir_sha256"] == m["stage2_ir_sha256"]
    m["fixed_point"] = m["stage2_ir_sha256"] == m["stage3_ir_sha256"]
    return m, None


CLANG_SHIM = """#!/bin/sh
# Keeps the module `bmb build` hands to clang, then runs the real clang.
for a in "$@"; do
  case "$a" in *.ll) cp "$a" "$BMB_BOOTSTRAP_IR" ;; esac
done
exec "$BMB_BOOTSTRAP_CLANG" "$@"
"""


def measured(cmd, env, cwd):
    """Runs `cmd`: (seconds, peak resident MB of the largest process under
    it, error text or None)."""
    with tempfile.TemporaryFile() as log:
        t = time.monotonic()
        p = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT, env=env, cwd=cwd)
        _, status, usage = os.wait4(p.pid, 0)
        dt = time.monotonic() - t
        code = os.waitstatus_to_exitcode(status)
        p.returncode = code
        peak = usage.ru_maxrss // 1024
        if code != 0:
            log.seek(0)
            text = log.read().decode("utf-8", "replace")
            rows = [l for l in text.splitlines() if '"status":"verified"' not in l]
            return dt, peak, f"{' '.join(cmd[:2])} ..: exit {code}\n" + "\n".join(rows[-20:])
    return dt, peak, None


def full_chain(bmb, out, proof, stage1):
    """Builds the stages of the full chain under `out`: the measurements, or
    an error text."""
    files = sources()
    m = {"sources": len(files), "source_bytes": sum(os.path.getsize(f) for f in files)}
    real = shutil.which("clang")
    if not real:
        return None, "no clang on PATH"
    shim = os.path.join(out, "bin")
    os.makedirs(shim, exist_ok=True)
    with open(os.path.join(shim, "clang"), "w", encoding="utf-8") as f:
        f.write(CLANG_SHIM)
    os.chmod(os.path.join(shim, "clang"), 0o755)
    if not os.path.isfile(os.path.join(proof, "proofs")):
        proof = os.path.join(out, "proof")
        cmd = [sys.executable, os.path.join(ROOT, "scripts", "port_proof.py"), "--bmb", bmb, proof, *files]
        dt, _, err = measured(cmd, None, ROOT)
        if err:
            return None, err
        m["proof_s"] = round(dt, 2)
    compiler = bmb
    for n in (1, 2, 3):
        where = os.path.join(out, str(n))
        shutil.rmtree(where, ignore_errors=True)
        os.makedirs(where)
        exe = os.path.join(where, "stage1")
        ll = os.path.join(out, f"stage{n}.ll")
        if n == 1 and stage1:
            shutil.copy2(stage1, exe)
        else:
            cache = os.path.join(out, f"cache{n}")
            shutil.rmtree(cache, ignore_errors=True)
            os.makedirs(cache)
            shutil.copy2(os.path.join(proof, "proofs"), cache)
            env = dict(os.environ, BMB_BOOTSTRAP_IR=ll, BMB_BOOTSTRAP_CLANG=real)
            env["PATH"] = shim + os.pathsep + env.get("PATH", "")
            # The relative name: clang records the module's file as given.
            dt, peak, err = measured([compiler, "build", "--cache", cache, *files, "-o", "stage1"], env, where)
            shutil.rmtree(cache, ignore_errors=True)
            if err:
                return None, f"stage{n}: {err}"
            if not os.path.isfile(exe) or not os.path.isfile(ll):
                return None, f"stage{n}: the build left no executable or no module"
            m[f"stage{n}_build_s"] = round(dt, 2)
            m[f"stage{n}_build_peak_mb"] = peak
            m[f"stage{n}_ir_bytes"] = os.path.getsize(ll)
            m[f"stage{n}_ir_sha256"] = sha(ll)
        m[f"stage{n}_bytes"] = os.path.getsize(exe)
        m[f"stage{n}_sha256"] = sha(exe)
        compiler = exe
    m["stage1_is_stage2"] = m["stage1_sha256"] == m["stage2_sha256"]
    m["ir_fixed_point"] = m["stage2_ir_sha256"] == m["stage3_ir_sha256"]
    m["fixed_point"] = m["ir_fixed_point"] and m["stage2_sha256"] == m["stage3_sha256"]
    return m, None


def full(args):
    bmb = os.path.abspath(args.bmb)
    out = os.path.abspath(args.keep) if args.keep else tempfile.mkdtemp(prefix="bootstrap-")
    os.makedirs(out, exist_ok=True)
    try:
        m, err = full_chain(bmb, out, os.path.abspath(args.proof), args.stage1 and os.path.abspath(args.stage1))
        if err:
            print(f"bootstrap: {err}", file=sys.stderr)
            return 1
        if args.json:
            print(json.dumps(m, ensure_ascii=False, indent=2))
        else:
            print(
                f"bootstrap: full chain: stage1 {'=' if m['stage1_is_stage2'] else '!='} stage2 "
                f"{'=' if m['stage2_sha256'] == m['stage3_sha256'] else '!='} stage3 ({m['stage2_bytes']} bytes), "
                f"stage2 IR {'=' if m['ir_fixed_point'] else '!='} stage3 IR ({m['stage2_ir_bytes']} bytes)"
            )
        if not m["ir_fixed_point"]:
            print("bootstrap: no fixed point: stage2 and stage3 hand clang different IR", file=sys.stderr)
        elif not m["fixed_point"]:
            print("bootstrap: stage2 and stage3 have the same IR and differ as executables", file=sys.stderr)
        if not m["stage1_is_stage2"]:
            print("bootstrap: stage1 and stage2 differ as executables", file=sys.stderr)
        return 0 if m["fixed_point"] and m["stage1_is_stage2"] else 1
    finally:
        if not args.keep:
            shutil.rmtree(out, ignore_errors=True)


def run(args):
    bmb = os.path.abspath(args.bmb)
    out = args.keep or tempfile.mkdtemp(prefix="bootstrap-")
    os.makedirs(out, exist_ok=True)
    try:
        m, err = chain(bmb, out)
        if err:
            print(f"bootstrap: {err}", file=sys.stderr)
            return 1
        ok = m["fixed_point"]
        if ok and args.difftest:
            cmd = [sys.executable, os.path.join(ROOT, "scripts", "difftest.py"), "run", CASES]
            cmd += ["--bmb", bmb, "--prebuilt", f"stage1={os.path.join(out, 'stage2')}"]
            t = time.monotonic()
            r = subprocess.run(cmd, capture_output=True, text=True)
            m["difftest_s"] = round(time.monotonic() - t, 2)
            rows = [json.loads(l) for l in r.stdout.splitlines() if l.startswith("{")]
            m["difftest_cases"] = len(rows)
            m["difftest_differing"] = [x.get("case", x.get("build")) for x in rows if not x.get("same")]
            if r.returncode != 0:
                ok = False
                sys.stderr.write(r.stdout[-4000:] + r.stderr[-2000:])
        if args.json:
            print(json.dumps(m, ensure_ascii=False, indent=2))
        else:
            print(
                f"bootstrap: stage1 IR {'=' if m['stage1_ir_is_stage2_ir'] else '!='} stage2 IR "
                f"{'=' if m['fixed_point'] else '!='} stage3 IR ({m['stage2_ir_bytes']} bytes)"
            )
        if not m["fixed_point"]:
            print("bootstrap: no fixed point: stage2 and stage3 write different IR", file=sys.stderr)
        return 0 if ok else 1
    finally:
        if not args.keep:
            shutil.rmtree(out, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--bmb", default=os.path.join(ROOT, "target", "debug", "bmb"))
    r.add_argument("--keep", help="keep the stages in DIR")
    r.add_argument("--difftest", action="store_true")
    r.add_argument("--json", action="store_true")
    f = sub.add_parser("full")
    f.add_argument("--bmb", default=os.path.join(ROOT, "target", "debug", "bmb"))
    f.add_argument("--proof", default=os.path.join(ROOT, "target", "port-proof"))
    f.add_argument("--stage1", help="stage1 as stage0 built it with `bmb build`")
    f.add_argument("--keep", help="keep the stages in DIR")
    f.add_argument("--json", action="store_true")
    args = ap.parse_args()
    return full(args) if args.cmd == "full" else run(args)


if __name__ == "__main__":
    sys.exit(main())
