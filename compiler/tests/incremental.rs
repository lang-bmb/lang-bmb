//! Contract-firewall incremental build: with the cache,
//! outputs are byte-identical to an uncached run, cold or warm; an unchanged
//! definition is neither encoded nor lowered again; a body change touches only
//! that definition; a contract change re-encodes exactly the `impact` set;
//! damaged cache lines and another compiler identity cause rebuilds.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use common::cli;
use common::json::{self, Value};

/// What the incremental cache did in one run (`--stats`; paths sorted).
#[derive(Default, Debug)]
struct Stats {
    encoded: Vec<String>,
    reused: Vec<String>,
    lowered: Vec<String>,
    ir_reused: Vec<String>,
    audit_mismatches: Vec<String>,
    damaged: usize,
    runtime_checks: u32,
    /// `--recompute-keys`: the definitions looked up whose rows were those
    /// of their entry, and the others whose entry was found under their own
    /// path by the keys written.
    keys_clean: usize,
    keys_dirty_unchanged: usize,
}

fn read_stats(path: &Path) -> Stats {
    let text = fs::read_to_string(path).unwrap();
    let v = json::parse(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let list = |k: &str| match v.get(k) {
        Some(Value::Array(xs)) => xs.iter().map(|x| x.as_str().unwrap().to_string()).collect(),
        _ => panic!("{k}: {text}"),
    };
    let num = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    // `--recompute-keys` (every run of this file through the cache): a
    // definition whose rows are unchanged has the key of its entry
    // (ADR-0175 decision 5).
    if let Some(Value::Array(xs)) = v.get("key_mismatches") {
        assert!(xs.is_empty(), "unchanged rows and another key: {text}");
    }
    Stats {
        encoded: list("encoded"),
        reused: list("reused"),
        lowered: list("lowered"),
        ir_reused: list("ir_reused"),
        audit_mismatches: list("audit_mismatches"),
        damaged: usize::try_from(num("damaged")).unwrap(),
        runtime_checks: u32::try_from(num("runtime_checks")).unwrap(),
        keys_clean: usize::try_from(num("keys_clean")).unwrap(),
        keys_dirty_unchanged: usize::try_from(num("keys_dirty_unchanged")).unwrap(),
    }
}

/// `bmb ARGS NAMES..` in the new directory `src` holding `f`: its success
/// and stdout.
fn bmb_in(src: &Path, args: &[&str], f: &[(String, String)]) -> (bool, String) {
    for (name, text) in f {
        fs::write(src.join(name), text).unwrap();
    }
    let out = Command::new(common::bmb())
        .current_dir(src)
        .args(args)
        .args(f.iter().map(|(n, _)| n))
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

/// `bmb emit-llvm` of `f` through the caches in `cache` (and `--audit`):
/// its rows, its IR and the stats.
fn emit_cached(
    f: &[(String, String)],
    cache: &Path,
    audit: bool,
) -> (String, Option<String>, Stats) {
    let src = cli::fresh_dir();
    let (ll, st) = (src.join("out.ll"), src.join("stats.json"));
    let mut args = vec!["emit-llvm", "--cache", cache.to_str().unwrap()];
    args.extend(["--stats", st.to_str().unwrap(), "-o", ll.to_str().unwrap()]);
    args.push("--recompute-keys");
    if audit {
        args.push("--audit");
    }
    let (_, output) = bmb_in(&src, &args, f);
    let ir = fs::read_to_string(&ll).ok();
    let stats = read_stats(&st);
    let _ = fs::remove_dir_all(&src);
    (output, ir, stats)
}

/// `bmb verify` of `f` through the caches in `cache`.
struct Verified {
    ok: bool,
    output: String,
    incr: Stats,
}

fn verify_cached(f: &[(String, String)], cache: &Path) -> Verified {
    let src = cli::fresh_dir();
    let st = src.join("stats.json");
    let (ok, output) = bmb_in(
        &src,
        &[
            "verify",
            "--recompute-keys",
            "--cache",
            cache.to_str().unwrap(),
            "--stats",
            st.to_str().unwrap(),
        ],
        f,
    );
    let incr = read_stats(&st);
    let _ = fs::remove_dir_all(&src);
    Verified { ok, output, incr }
}

/// The rows of `bmb verify` of `f` with no cache.
fn verify_fresh(f: &[(String, String)]) -> String {
    let src = cli::fresh_dir();
    let (_, output) = bmb_in(&src, &["verify"], f);
    let _ = fs::remove_dir_all(&src);
    output
}

/// The script of each definition (`bmb verify --emit-smt`), by path.
fn scripts(f: &[(String, String)]) -> BTreeMap<String, String> {
    let src = cli::fresh_dir();
    bmb_in(&src, &["verify", "--emit-smt", "smt"], f);
    let mut out = BTreeMap::new();
    for e in fs::read_dir(src.join("smt")).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        if let Some(def) = name.strip_suffix(".smt2") {
            out.insert(def.replace('.', "::"), fs::read_to_string(&p).unwrap());
        }
    }
    let _ = fs::remove_dir_all(&src);
    out
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bmb-incr-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

/// A copy of a cache directory.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

fn files(text: &str) -> Vec<(String, String)> {
    vec![("g.bmb".to_string(), text.to_string())]
}

/// A generated program: per unit two spec fns used by every function, one
/// spare predicate, and five functions (straight line, a call, a loop, a
/// recursion, and a call into the previous unit).
fn generate(units: usize) -> String {
    let mut s = String::new();
    for k in 0..units {
        let (prev_uses, prev_call, combine) = if k == 0 {
            (String::new(), "0".to_string(), "a")
        } else {
            (
                format!(", m{}::small, m{}::pos", k - 1, k - 1),
                format!("m{}::f1(x)", k - 1),
                "if a > b { a } else { b }",
            )
        };
        s.push_str(&format!(
            r#"
#[summary("generated unit {k}")]
mod m{k} {{
    spec fn small(x: i64) -> bool {{ x >= 0 && x < 1000 }}

    spec fn pos(r: i64) -> bool {{ r >= 0 && r < 2000 }}

    spec fn pos2(r: i64) -> bool {{ r >= 0 && r < 2000 }}

    #[effects(pure)]
    #[uses(small, pos, pos2)]
    fn f0(x: i64) -> (r: i64)
        requires small(x),
        ensures pos(r),
    {{
        x + {k}
    }}

    #[effects(pure)]
    #[uses(small, pos, pos2)]
    fn f1(x: i64) -> (r: i64)
        requires small(x),
        ensures pos(r),
    {{
        let y: i64 = f0(x);
        if y > 5 {{ y - 5 }} else {{ y }}
    }}

    #[effects(pure)]
    #[uses(small)]
    fn f2(n: i64) -> i64
        requires small(n),
    {{
        let mut c: i64 = 0;
        let mut i: i64 = 0;
        while i < n
            invariant i <= n, c == i,
            decreases n - i,
        {{
            c = c + 1;
            i = i + 1;
        }}
        c
    }}

    #[effects(pure)]
    #[uses(small, pos)]
    fn rec(n: i64) -> (r: i64)
        requires small(n),
        ensures pos(r),
        decreases n,
    {{
        if n <= 0 {{ 0 }} else {{ rec(n - 1) }}
    }}

    #[effects(pure)]
    #[uses(small, pos{prev_uses})]
    fn g(x: i64) -> (r: i64)
        requires small(x),
        ensures pos(r),
    {{
        let a: i64 = f1(x);
        let b: i64 = {prev_call};
        {combine}
    }}
}}
"#
        ));
    }
    s
}

/// Everything a run outputs, uncached: the rows, the IR, its runtime
/// checks and the maps.
fn plain(f: &[(String, String)]) -> (String, Option<String>, u32, String) {
    let l = cli::emit(f, false);
    let (_, map) = cli::run(&["map", "all"], f);
    (l.output, l.ir, l.checks, map)
}

/// The same through the cache in `dir`; also returns the stats of the
/// `emit-llvm` run.
fn cached(f: &[(String, String)], dir: &Path) -> ((String, Option<String>, u32, String), Stats) {
    cached_with(f, dir, false)
}

/// [`cached`] with `emit-llvm --audit`: every reused proof and IR is
/// computed again and compared.
fn audited(f: &[(String, String)], dir: &Path) -> ((String, Option<String>, u32, String), Stats) {
    cached_with(f, dir, true)
}

fn cached_with(
    f: &[(String, String)],
    dir: &Path,
    audit: bool,
) -> ((String, Option<String>, u32, String), Stats) {
    let (output, ir, stats) = emit_cached(f, dir, audit);
    let (_, map) = cli::run(&["map", "--cache", dir.to_str().unwrap(), "all"], f);
    let v = verify_cached(f, dir);
    // `emit-llvm` adds only that it cannot lower data types yet.
    let emitted: String = output
        .lines()
        .filter(|x| !x.contains("not compiled yet"))
        .map(|x| format!("{x}\n"))
        .collect();
    assert_eq!(v.output, emitted, "verify and emit-llvm agree");
    let checks = stats.runtime_checks;
    ((output, ir, checks, map), stats)
}

fn set_of(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn set(v: &[String]) -> BTreeSet<String> {
    v.iter().cloned().collect()
}

/// The definitions of `generate(units)` that a run with an empty cache
/// encodes. Proof keys name nothing (ADR-0063 §4), so a
/// definition whose read set is another's up to names reuses its result:
/// units 2.. repeat unit 1 except `f0`'s constant, and unit 1 repeats unit 0
/// except `f0` and `g` (the call into the previous unit).
fn alpha_distinct(units: usize) -> BTreeSet<String> {
    let mut s: BTreeSet<String> = ["f0", "f1", "f2", "rec", "g"]
        .iter()
        .map(|f| format!("m0::{f}"))
        .collect();
    for k in 1..units {
        s.insert(format!("m{k}::f0"));
    }
    if units > 1 {
        s.insert("m1::g".into());
    }
    s
}

fn failed_defs(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .filter(|l| l.contains("\"status\":\"failed\""))
        .map(|l| l.split('"').nth(3).unwrap().to_string())
        .collect()
}

#[test]
fn outputs_are_identical_with_and_without_the_cache() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests");
    let mut inputs = vec![("generated".to_string(), generate(4))];
    for sub in ["verify/pass", "verify/fail", "run"] {
        let mut paths: Vec<PathBuf> = fs::read_dir(root.join(sub))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
            .collect();
        paths.sort();
        for p in paths {
            inputs.push((p.display().to_string(), fs::read_to_string(&p).unwrap()));
        }
    }
    for (name, text) in inputs {
        let dir = tmp("same");
        let f = files(&text);
        let expect = plain(&f);
        let (cold, _) = cached(&f, &dir);
        assert_eq!(expect, cold, "{name} (cold)");
        let (warm, stats) = audited(&f, &dir);
        assert_eq!(expect, warm, "{name} (warm, audited)");
        assert!(stats.audit_mismatches.is_empty(), "{name}: {stats:?}");
        let (warm, stats) = cached(&f, &dir);
        assert_eq!(expect, warm, "{name} (warm)");
        // Warm: only failed definitions are encoded again, and with an
        // escape (ADR-0029) those that may rest on trusted facts, which
        // are never stored: every one except the `#[external_body]` ones.
        if text.contains("assume(") || text.contains("#[external_body]") {
            let externals: BTreeSet<String> = expect
                .0
                .lines()
                .filter(|l| l.contains("\"trust\":\"external\""))
                .map(|l| l.split('"').nth(3).unwrap().to_string())
                .collect();
            assert!(set(&stats.encoded).is_disjoint(&externals), "{name}");
        } else {
            assert_eq!(set(&stats.encoded), failed_defs(&expect.0), "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_body_change_relowers_only_that_definition() {
    let dir = tmp("body");
    let base = generate(6);
    let (_, cold) = cached(&files(&base), &dir);
    assert_eq!(set(&cold.encoded), alpha_distinct(6));
    assert_eq!(cold.encoded.len() + cold.reused.len(), 30);
    assert!(cold.ir_reused.is_empty());
    assert_eq!(cold.lowered.len(), 30);
    let (_, warm) = cached(&files(&base), &dir);
    assert!(
        warm.encoded.is_empty() && warm.lowered.is_empty(),
        "{warm:?}"
    );
    assert_eq!(warm.reused.len(), 30);
    assert_eq!(warm.ir_reused.len(), 30);

    let changed = base.replacen("        x + 3\n", "        3 + x\n", 1);
    assert_ne!(changed, base);
    let f = files(&changed);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert_eq!(stats.encoded, vec!["m3::f0".to_string()]);
    assert_eq!(stats.lowered, vec!["m3::f0".to_string()]);
    let _ = fs::remove_dir_all(&dir);
}

/// The rows of an entry tell a clean definition from a dirty one (ADR-0175
/// decision 3, in its shadow stage: every key is still written, and
/// `--recompute-keys` compares). Nothing changed: every definition with an
/// entry is clean. A renamed definition: its readers are dirty and their
/// keys are the ones of their entries, which are found; the run after it
/// finds them clean again, their rows written from the renamed program. A
/// body that comes to call its caller: the caller is in a recursive
/// component now, by an edit of another body, with no text of its key
/// changed; it is dirty (the component is in its context row) and its key
/// is another one.
#[test]
fn rows_tell_a_clean_definition_from_a_dirty_one() {
    let dir = tmp("rows");
    // Both functions have a measure: a recursive one does not check
    // without, and only a body is to change.
    let base = generate(2)
        .replacen(
            "ensures pos(r),\n    {\n        x + 0\n",
            "ensures pos(r),\n        decreases 0,\n    {\n        x + 0\n",
            1,
        )
        .replacen(
            "ensures pos(r),\n    {\n        let y: i64 = f0(x);",
            "ensures pos(r),\n        decreases 0,\n    {\n        let y: i64 = f0(x);",
            1,
        );
    assert_eq!(base.matches("decreases 0,").count(), 2);
    let f = files(&base);
    let cold = verify_cached(&f, &dir);
    assert!(cold.ok, "{}", cold.output);
    assert_eq!(
        (cold.incr.keys_clean, cold.incr.keys_dirty_unchanged),
        (0, 0)
    );
    let warm = verify_cached(&f, &dir);
    assert!(warm.incr.encoded.is_empty(), "{:?}", warm.incr);
    // Every definition with an entry: the ones the cold run proved and
    // the ones it found under the key of a definition equal up to names.
    let stored = warm.incr.reused.len();
    assert!(stored >= cold.incr.encoded.len(), "{:?}", warm.incr);
    assert_eq!(
        (warm.incr.keys_clean, warm.incr.keys_dirty_unchanged),
        (stored, 0)
    );

    // `m0::f1` is read by `m0::g` and `m1::g`: their rows name it.
    let renamed = files(&base.replace("f1(", "second("));
    let run = verify_cached(&renamed, &dir);
    assert!(run.incr.encoded.is_empty(), "{:?}", run.incr);
    assert!(run.incr.keys_dirty_unchanged >= 2, "{:?}", run.incr);
    assert!(run.incr.keys_clean < stored, "{:?}", run.incr);
    let again = verify_cached(&renamed, &dir);
    assert_eq!(
        (again.incr.keys_clean, again.incr.keys_dirty_unchanged),
        (stored, 0)
    );

    verify_cached(&f, &dir);
    let cycle = base.replacen(
        "        x + 0\n",
        "        if false {\n            let z: i64 = f1(0);\n        }\n        x + 0\n",
        1,
    );
    assert_ne!(cycle, base);
    let run = verify_cached(&files(&cycle), &dir);
    let encoded = set(&run.incr.encoded);
    assert!(
        encoded.contains("m0::f0") && encoded.contains("m0::f1"),
        "{:?}",
        run.incr
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A rename re-encodes nothing (ADR-0063 §4): a spec fn, an
/// executable function and its callers' calls, a parameter and a local, in
/// one unit. Every stored result is reused, the audit (which proves each
/// definition again and compares the script as the solver receives it, the
/// status and the proved obligations) finds no difference, and the output is
/// the uncached one.
#[test]
fn a_rename_reencodes_nothing() {
    let dir = tmp("rename");
    let base = generate(6);
    cached(&files(&base), &dir);
    let unit = |text: &str, k: usize| -> (usize, usize) {
        let lo = text.find(&format!("mod m{k} {{")).unwrap();
        let hi = text[lo + 1..]
            .find("mod m")
            .map_or(text.len(), |h| lo + 1 + h);
        (lo, hi)
    };
    let (lo, hi) = unit(&base, 3);
    let renamed_unit = base[lo..hi]
        .replace("m2::pos", "M2_POS")
        .replace("pos(", "nonneg(")
        .replace("pos,", "nonneg,")
        .replace("pos)", "nonneg)")
        .replace("fn f0(", "fn first(")
        .replace("f0(x)", "first(x)")
        .replace("let y: i64", "let v: i64")
        .replace(
            "if y > 5 { y - 5 } else { y }",
            "if v > 5 { v - 5 } else { v }",
        )
        .replace("fn f2(n: i64)", "fn f2(m: i64)")
        .replace(
            "requires small(n),\n    {\n        let mut c",
            "requires small(m),\n    {\n        let mut c",
        )
        .replace(
            "while i < n\n            invariant i <= n,",
            "while i < m\n            invariant i <= m,",
        )
        .replace("decreases n - i,", "decreases m - i,")
        .replace("M2_POS", "m2::pos");
    // The next unit's `#[uses]` follows the renamed spec fn.
    let renamed =
        format!("{}{renamed_unit}{}", &base[..lo], &base[hi..]).replace("m3::pos", "m3::nonneg");
    assert!(
        renamed.contains("fn first(")
            && renamed.contains("spec fn nonneg(")
            && renamed.contains("let v: i64")
    );
    assert!(renamed.contains("while i < m"));
    let f = files(&renamed);
    let expect = plain(&f);
    assert!(
        failed_defs(&expect.0).is_empty() && !expect.0.contains("error"),
        "{}",
        expect.0
    );
    let (out, stats) = audited(&f, &dir);
    assert_eq!(out, expect);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, expect);
    assert!(stats.encoded.is_empty(), "{stats:?}");
    assert_eq!(stats.reused.len(), 30);
    let _ = fs::remove_dir_all(&dir);
}

fn impact(f: &[(String, String)], def: &str, change: &str) -> BTreeSet<String> {
    let (ok, rows) = cli::run(&["query", "impact", def, change, "--"], f);
    assert!(ok, "{rows}");
    rows.lines()
        .filter_map(|l| l.split("\"path\":\"").nth(1))
        .map(|r| r.split('"').next().unwrap().to_string())
        .collect()
}

#[test]
fn a_contract_change_reencodes_exactly_the_impact_set() {
    let dir = tmp("contract");
    let base = generate(6);
    cached(&files(&base), &dir);

    // Contract of an executable function: itself and its callers.
    let ensures = base.replacen(
        "    fn f0(x: i64) -> (r: i64)\n        requires small(x),\n        ensures pos(r),\n    {\n        x + 3\n",
        "    fn f0(x: i64) -> (r: i64)\n        requires small(x),\n        ensures pos2(r),\n    {\n        x + 3\n",
        1,
    );
    assert_ne!(ensures, base);
    let f = files(&ensures);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert!(failed_defs(&out.0).is_empty(), "{}", out.0);
    let expect = impact(&f, "m3::f0", "iface");
    assert_eq!(
        expect,
        ["m3::f0", "m3::f1"].map(String::from).into_iter().collect()
    );
    assert_eq!(set(&stats.encoded), expect);
    // IR: the function and the callers that call it (they read its signature).
    assert_eq!(set(&stats.lowered), expect);

    // Body of a spec fn: the definitions that reveal it.
    let spec = ensures.replacen(
        "spec fn pos(r: i64) -> bool { r >= 0 && r < 2000 }",
        "spec fn pos(r: i64) -> bool { r < 2000 && r >= 0 }",
        4,
    );
    let spec = spec.replacen(
        "spec fn pos(r: i64) -> bool { r < 2000 && r >= 0 }",
        "spec fn pos(r: i64) -> bool { r >= 0 && r < 2000 }",
        3,
    );
    let f = files(&spec);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    let expect = impact(&f, "m3::pos", "body");
    assert_eq!(expect.len(), 5, "{expect:?}");
    assert_eq!(set(&stats.encoded), expect);
    // No signature and no verification state changed: no IR is lowered.
    assert!(stats.lowered.is_empty(), "{stats:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// The proof of a closure starts in its function's (ADR-0053 §4): an edit
/// of what the function knows where the closure is made proves the closure
/// again, one after it does not change its verdict, and the map says so.
#[test]
fn an_edit_of_a_function_reaches_its_closures() {
    let base = "#[summary(\"c\")]
mod m {
    #[effects(pure)]
    fn app<F: Fn(i64) -> i64>(f: F, x: i64) -> (r: i64)
        requires f.requires(x),
        ensures f.ensures(x, r),
    {
        f(x)
    }

    #[effects(pure)]
    fn three() -> (r: i64)
        ensures r == 3,
    {
        3
    }

    #[effects(pure)]
    fn user(n: i64) -> i64
        requires n < 5,
    {
        let k: i64 = three();
        app::<_>(move |x: i64| -> (y: i64) ensures y <= 7, { let j: i64 = n; let h: i64 = k; app::<_>(move |z: i64| -> (w: i64) ensures w <= 7, { if j > 0 { j + h } else { 0 } }, 1) }, 1)
    }
}
";
    let dir = tmp("closures");
    let f = files(base);
    let (out, _) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert!(failed_defs(&out.0).is_empty(), "{}", out.0);
    let calls = |fns: &[&str]| -> BTreeSet<String> {
        let call = |k: usize| format!("<m::__closure${k} as m::__fn$0_0>::call");
        let made = (0..2).map(call);
        made.chain(fns.iter().map(|f| f.to_string())).collect()
    };
    for (from, to, def, change, reached, fails) in [
        (
            "n < 5",
            "n < 6",
            "m::user",
            "iface",
            calls(&["m::user"]),
            true,
        ),
        (
            "n < 5",
            "n < 4",
            "m::user",
            "iface",
            calls(&["m::user"]),
            false,
        ),
        (
            "three();",
            "three() + 1;",
            "m::user",
            "body",
            calls(&["m::user"]),
            true,
        ),
        (
            "r == 3",
            "r <= 3",
            "m::three",
            "iface",
            calls(&["m::three", "m::user"]),
            false,
        ),
        (
            "r == 3",
            "r >= 3",
            "m::three",
            "iface",
            calls(&["m::three", "m::user"]),
            true,
        ),
    ] {
        let text = base.replacen(from, to, 1);
        assert_ne!(text, base);
        let f = files(&text);
        assert_eq!(impact(&f, def, change), reached, "{from} -> {to}");
        cached(&files(base), &dir);
        let (out, stats) = audited(&f, &dir);
        assert_eq!(out, plain(&f), "{from} -> {to}");
        assert!(stats.audit_mismatches.is_empty(), "{to}: {stats:?}");
        assert!(
            calls(&[]).is_subset(&set(&stats.encoded)),
            "{to}: {stats:?}"
        );
        assert_eq!(!failed_defs(&out.0).is_empty(), fails, "{to}: {}", out.0);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_failure_in_a_component_relowers_it_with_checks() {
    let dir = tmp("component");
    let base = generate(3);
    cached(&files(&base), &dir);
    // `m1::f2` breaks its loop invariant: it fails, and its call component
    // (only itself: nothing calls f2) keeps runtime checks.
    let broken = base.replacen("            c = c + 1;\n", "            c = c + 2;\n", 2);
    let broken = broken.replacen("            c = c + 2;\n", "            c = c + 1;\n", 1);
    let f = files(&broken);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert_eq!(failed_defs(&out.0), ["m1::f2".to_string()].into());
    assert_eq!(stats.lowered, vec!["m1::f2".to_string()]);
    // `m1::f0` fails: the whole call component (m0, m1, m2 are connected
    // through `g`) loses its proof facts, so all of it is lowered again.
    let f0 = base.replacen("        x + 1\n", "        x + 1500\n", 1);
    let f = files(&f0);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert_eq!(failed_defs(&out.0), ["m1::f0".to_string()].into());
    // `m1::f2` is back to the text whose proof is stored.
    assert_eq!(stats.encoded, vec!["m1::f0".to_string()]);
    let component: BTreeSet<String> = ["m0", "m1", "m2"]
        .iter()
        .flat_map(|u| ["f0", "f1", "g"].map(|d| format!("{u}::{d}")))
        .collect();
    let mut expect = component.clone();
    expect.insert("m1::f2".into());
    assert_eq!(set(&stats.lowered), expect);
    // And back: the component is proved again and lowered without checks.
    let (out, _) = cached(&files(&base), &dir);
    assert_eq!(out, plain(&files(&base)));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn edits_that_shift_spans_or_change_context_keep_outputs_exact() {
    let dir = tmp("edits");
    let base = generate(4);
    let edits = [
        // A comment shifts every span after it.
        base.replacen("mod m1 {", "mod m1 {\n    // moved\n", 1),
        // A new spec fn that a definition of the unit names.
        base.replacen(
            "mod m2 {",
            "mod m2 {\n    spec fn extra(x: i64) -> bool { x > 7 }\n",
            1,
        )
        .replacen("ensures pos(r),\n    {\n        x + 2\n", "ensures pos(r) || extra(r),\n    {\n        x + 2\n", 1),
        // An unrelated new spec fn (no query mentions it).
        base.replacen(
            "mod m2 {",
            "mod m2 {\n    spec fn extra(x: i64) -> bool { x > 7 }\n",
            1,
        ),
        // A new local definition changes what a short name resolves to.
        base.replacen(
            "mod m0 {",
            "mod m0 {\n    #[summary(\"inner\")]\n    mod inner {\n        spec fn unused(x: i64) -> bool { x > 1 }\n    }\n",
            1,
        ),
        // Recursion measure changes.
        base.replacen("        decreases n,\n", "        decreases n + 1,\n", 1),
        // A callee's `#[uses]` loses an entry it does not need, then the ones
        // its proof needs: its callers keep their keys.
        base.replacen("#[uses(small, pos, pos2)]", "#[uses(small, pos)]", 1),
        base.replacen("#[uses(small, pos, pos2)]", "#[uses(pos2)]", 1),
        // Layout and comments inside a definition: its proof is reused,
        // its obligations relocated by node position (ADR-0059 §4).
        base.replacen(
            "        let mut c: i64 = 0;\n",
            "        // counter\n        let   mut c :i64=0;\n\n",
            1,
        ),
        // Renames: a definition (and its callers' references), a
        // parameter, a local.
        base.replace("f0(", "first("),
        base.replacen("fn f2(n: i64) -> i64\n        requires small(n),", "fn f2(count: i64) -> i64\n        requires small(count),", 1)
            .replacen("        while i < n\n            invariant i <= n, c == i,\n            decreases n - i,", "        while i < count\n            invariant i <= count, c == i,\n            decreases count - i,", 1),
        base.replace("let y: i64 = f0(x);\n        if y > 5 { y - 5 } else { y }", "let yy: i64 = f0(x);\n        if yy > 5 { yy - 5 } else { yy }"),
        base.clone(),
    ];
    cached(&files(&base), &dir);
    for (i, text) in edits.iter().enumerate() {
        let f = files(text);
        let (out, stats) = audited(&f, &dir);
        assert_eq!(out, plain(&f), "edit {i}");
        assert!(stats.audit_mismatches.is_empty(), "edit {i}: {stats:?}");
        let (again, _) = cached(&f, &dir);
        assert_eq!(again, out, "edit {i} (warm)");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Layout and comments inside a definition do not encode it again: the
/// proof key holds its qualified normal form, and the stored obligations
/// are node positions relocated to the new text (ADR-0059 §4). Its IR is lowered again (the IR key keeps the source).
#[test]
fn layout_inside_a_definition_reencodes_nothing() {
    let dir = tmp("layout");
    let base = generate(3);
    cached(&files(&base), &dir);
    let changed = base
        .replacen(
            "        let mut c: i64 = 0;\n",
            "        // counter\n        let   mut c :i64=0;\n\n",
            1,
        )
        .replacen(
            "            c = c + 1;\n",
            "            c = c\n                + 1; // next\n",
            1,
        );
    assert_ne!(changed, base);
    let f = files(&changed);
    let (out, stats) = audited(&f, &dir);
    assert_eq!(out, plain(&f));
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    let (again, stats) = cached(&f, &dir);
    assert_eq!(again, out);
    assert!(stats.encoded.is_empty(), "{stats:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// A compound assignment and its normal form have one proof key: what is
/// proved of `a[i] += 1` is found again when `bmb fmt` has written it out,
/// where the place read and the sum have spans of their own, and the other
/// way round. No check comes back into the code.
#[test]
fn writing_out_a_compound_assignment_keeps_its_proofs() {
    let short = include_str!("../../tests/port/incr/compound1.txt");
    let long = short
        .replace("i += 1;", "i = i + 1;")
        .replace("a[i] += 1;", "a[i] = a[i] + 1;");
    for (from, to) in [(short, long.as_str()), (long.as_str(), short)] {
        let dir = tmp("compound");
        cached(&files(from), &dir);
        let f = files(to);
        let (out, stats) = cached(&f, &dir);
        assert_eq!(out, plain(&f));
        assert_eq!(out.2, 0, "{}", out.0);
        assert_eq!(set(&stats.reused), set_of(&["m::f"]), "{}", out.0);
        let (_, stats) = audited(&f, &dir);
        assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}

/// A query declares only the spec fns it mentions, so an
/// unrelated spec fn changes no query: nothing is encoded or lowered again,
/// and every definition's script is byte-identical.
#[test]
fn adding_an_unrelated_spec_fn_reencodes_nothing() {
    let dir = tmp("unrelated");
    let base = generate(4);
    cached(&files(&base), &dir);
    let added = base.replacen(
        "mod m2 {",
        "mod m2 {\n    spec fn extra(x: i64, y: bool) -> bool { y && x > 7 }\n",
        1,
    );
    let f = files(&added);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert!(
        stats.encoded.is_empty() && stats.lowered.is_empty(),
        "{stats:?}"
    );
    assert_eq!(stats.reused.len(), 20);
    let before = scripts(&files(&base));
    let after = scripts(&f);
    assert!(!before.is_empty());
    assert_eq!(before, after);
    // The definitions that mention a spec fn declare it (and define it,
    // when they reveal it: a macro); the others do not. The
    // scripts name nothing (canonical symbols, ADR-0063): `m1::f0` mentions
    // `small` and `pos`, so no query of it declares a third predicate
    // (`pos2`, which it reveals but does not mention, or `m0::small`), and
    // the one of its postcondition declares both.
    let s = &after["m1::f0"];
    let mut queries: Vec<usize> = Vec::new();
    for line in s.lines() {
        if line.starts_with("; ") {
            queries.push(0);
        } else if line.starts_with("(declare-fun |$") && line.ends_with(" (Int) Bool)") {
            *queries.last_mut().unwrap() += 1;
        }
    }
    assert_eq!(queries.iter().max(), Some(&2), "{s}");
    assert!(s.contains("(< |$") && s.contains(" 2000)"), "{s}");
    let _ = fs::remove_dir_all(&dir);
}

/// A spec fn's SMT function takes the parameter leaves its value reads
/// (ADR-0164), also where a caller sees it only by name: the caller's
/// queries pass those leaves, so its key holds which ones they are. Here
/// `same` reveals `f` (its callee's contract names it) and sees `inner`
/// only by name; `inner` changes from one field to the other and nothing
/// `same` reveals changes its text. The stored proof of `same` must not
/// be reused: the changed program does not prove.
#[test]
fn a_hidden_spec_fn_that_reads_another_leaf_reencodes_its_callers() {
    let program = |inner: &str, field: &str| {
        format!(
            "#[summary(\"A spec fn two levels down\")]\nmod h {{\n    struct S {{ a: i64, b: i64 }}\n\n{inner}\n    #[effects(pure)]\n    #[uses(inner)]\n    fn g(s: &S) -> (r: i64)\n        ensures r == f(*s),\n    {{\n        s.{field}\n    }}\n}}\n\n#[summary(\"The caller\")]\nmod k {{\n    #[effects(pure)]\n    fn same(x: &h::S, y: &h::S) -> (r: bool)\n        requires x.a == y.a,\n        ensures r,\n    {{\n        h::g(x) == h::g(y)\n    }}\n}}\n"
        )
    };
    let plain_spec = |field: &str| {
        format!(
            "    spec fn inner(s: S) -> i64 {{\n        s.{field}\n    }}\n\n    spec fn f(s: S) -> i64 {{\n        inner(s)\n    }}\n"
        )
    };
    // A generic one has a row of leaves per instance: its body is read.
    let generic_spec = |which: &str| {
        format!(
            "    spec fn inner<T>(x: T, y: T) -> T {{\n        {which}\n    }}\n\n    spec fn f(s: S) -> i64 {{\n        inner::<i64>(s.a, s.b)\n    }}\n"
        )
    };
    let cases = [
        ("plain", plain_spec("a"), plain_spec("b")),
        ("generic", generic_spec("x"), generic_spec("y")),
    ];
    for (name, first, second) in cases {
        let dir = tmp(&format!("leaves-{name}"));
        let before = files(&program(&first, "a"));
        let v = verify_cached(&before, &dir);
        assert!(v.ok, "{name}: {}", v.output);
        let after = files(&program(&second, "b"));
        let v = verify_cached(&after, &dir);
        assert!(
            v.incr.encoded.contains(&"k::same".to_string()),
            "{name}: {:?}",
            v.incr
        );
        assert!(!v.ok, "{name}: {}", v.output);
        assert_eq!(failed_defs(&v.output), set(&["k::same".to_string()]));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn damaged_cache_lines_are_ignored() {
    let dir = tmp("damaged");
    let base = generate(3);
    let f = files(&base);
    let expect = plain(&f);
    cached(&f, &dir);
    // The store (`incremental::FILE`).
    let path = dir.join("defs");
    let text = fs::read_to_string(&path).unwrap();
    // Flip one byte of every third entry's payload: its digest no longer matches.
    let mut damaged = 0;
    let lines: Vec<String> = text
        .lines()
        .enumerate()
        .map(|(i, l)| {
            if i >= 2 && i % 3 == 0 {
                damaged += 1;
                let mut b = l.as_bytes().to_vec();
                let k = b.len() - 1;
                b[k] = if b[k] == b'0' { b'1' } else { b'0' };
                String::from_utf8(b).unwrap()
            } else {
                l.to_string()
            }
        })
        .collect();
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let ((out, ir, checks, map), stats) = cached(&f, &dir);
    assert_eq!((out, ir, checks, map), expect);
    assert_eq!(stats.damaged, damaged);
    assert!(!stats.encoded.is_empty() || !stats.lowered.is_empty());
    // Truncated file, garbage, and another format version.
    for junk in [
        text[..text.len() / 2].to_string(),
        "garbage\n\u{0}\u{1}".to_string(),
        text.replace("cache v1", "cache v0"),
    ] {
        fs::write(&path, junk).unwrap();
        let (out, _) = cached(&f, &dir);
        assert_eq!(out, expect);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn another_compiler_identity_invalidates_everything() {
    let dir = tmp("identity");
    let f = files(&generate(2));
    let expect = plain(&f);
    cached(&f, &dir);
    // The store as another compiler build wrote it: its second line names
    // the build (`id VERSION+DIGEST`).
    let path = dir.join("defs");
    let text = fs::read_to_string(&path).unwrap();
    let (magic, rest) = text.split_once('\n').unwrap();
    let (id, entries) = rest.split_once('\n').unwrap();
    assert!(id.starts_with("id "), "{id}");
    fs::write(&path, format!("{magic}\nid other\n{entries}")).unwrap();
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, expect);
    // As a run with an empty cache: only the run's own results are reused.
    assert!(stats.ir_reused.is_empty());
    assert_eq!(set(&stats.encoded), alpha_distinct(2));
    assert_eq!(stats.encoded.len() + stats.reused.len(), 10);
    // That run stored its results under this build's identity.
    let (_, stats) = cached(&f, &dir);
    assert_eq!(stats.reused.len(), 10);
    let _ = fs::remove_dir_all(&dir);
}

/// Measurement: `cargo test --release --test incremental
/// -- --ignored --nocapture`. `BMB_INCR_UNITS` sets the size (7 definitions
/// per unit).
#[test]
#[ignore]
fn measure_large_program() {
    let units: usize = std::env::var("BMB_INCR_UNITS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(45);
    let base = generate(units);
    let f = files(&base);
    let dir = tmp("measure");
    // Each run is a `bmb` process: the times include starting it.
    let time = |label: &str, f: &dyn Fn() -> (String, Option<String>, Stats)| {
        let t = Instant::now();
        let out = f();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let s = &out.2;
        println!(
            "{label:<34} {ms:>9.1} ms  encoded {:>4} reused {:>4} lowered {:>4} ir_reused {:>4}",
            s.encoded.len(),
            s.reused.len(),
            s.lowered.len(),
            s.ir_reused.len(),
        );
        out
    };
    println!(
        "{units} units, {} definitions ({} executable)",
        units * 8,
        units * 5
    );
    let t = Instant::now();
    assert!(cli::run(&["check"], &f).0);
    println!(
        "{:<34} {:>9.1} ms  (parse and check only: the floor)",
        "front end",
        t.elapsed().as_secs_f64() * 1000.0
    );
    let t = Instant::now();
    let p = cli::emit(&f, false);
    println!(
        "{:<34} {:>9.1} ms",
        "no cache",
        t.elapsed().as_secs_f64() * 1000.0
    );
    let c = time("cold cache", &|| emit_cached(&f, &dir, false));
    assert_eq!(p.ir, c.1);
    let w = time("warm", &|| emit_cached(&f, &dir, false));
    assert_eq!(p.ir, w.1);
    let t = Instant::now();
    let v = verify_cached(&f, &dir);
    println!(
        "{:<34} {:>9.1} ms  (verify only)",
        "warm, incremental",
        t.elapsed().as_secs_f64() * 1000.0,
    );
    assert!(v.ok);
    let k = units / 2;
    let changed = base.replacen(
        &format!("        x + {k}\n"),
        &format!("        {k} + x\n"),
        1,
    );
    let f2 = files(&changed);
    let b = time("one body changed", &|| emit_cached(&f2, &dir, false));
    assert_eq!(b.1, cli::emit(&f2, false).ir);
    let changed = changed.replacen(
        &format!("ensures pos(r),\n    {{\n        {k} + x\n"),
        &format!("ensures pos2(r),\n    {{\n        {k} + x\n"),
        1,
    );
    let f3 = files(&changed);
    let c = time("one contract changed", &|| emit_cached(&f3, &dir, false));
    assert!(c.1.is_some() && c.2.runtime_checks == 0);
    let size = fs::metadata(dir.join("defs")).unwrap().len();
    println!("cache file {size} bytes");
    let _ = fs::remove_dir_all(&dir);
}

/// `bmb verify --stats FILE` (BCB) names the definitions that
/// were encoded and reused; stdout is the same as without it.
#[test]
fn verify_stats_name_the_reencoded_definitions() {
    let dir = tmp("stats");
    fs::create_dir_all(&dir).unwrap();
    let src = dir.join("g.bmb");
    let cache = dir.join("cache");
    let stats = dir.join("stats.json");
    let run = |with_stats: bool| {
        let mut cmd = std::process::Command::new(common::bmb());
        cmd.arg("verify").arg("--cache").arg(&cache);
        if with_stats {
            cmd.arg("--stats").arg(&stats);
        }
        let out = cmd.arg(&src).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let field = |name: &str| -> Vec<String> {
        let v = json::parse(&fs::read_to_string(&stats).unwrap()).unwrap();
        match v.get(name) {
            Some(Value::Array(xs)) => xs.iter().map(|x| x.as_str().unwrap().to_string()).collect(),
            other => panic!("{name}: {other:?}"),
        }
    };
    let base = generate(6);
    fs::write(&src, &base).unwrap();
    run(true);
    assert_eq!(set(&field("encoded")), alpha_distinct(6));
    assert_eq!(field("encoded").len() + field("reused").len(), 30);
    assert_eq!(run(true), run(false));
    assert!(field("encoded").is_empty());
    assert_eq!(field("reused").len(), 30);

    let body = base.replacen("        x + 3\n", "        3 + x\n", 1);
    fs::write(&src, &body).unwrap();
    run(true);
    assert_eq!(field("encoded"), vec!["m3::f0".to_string()]);

    // `#[uses]` reveals bodies only in the function's own queries, so
    // dropping an entry it does not need re-encodes it alone, not its
    // callers (before, `#[uses]` was in the callers' keys).
    let f0 = "    #[effects(pure)]\n    #[uses(small, pos, pos2)]\n    fn f0(x: i64) -> (r: i64)\n        requires small(x),\n        ensures pos(r),\n    {\n        x + 4\n";
    assert!(body.contains(f0));
    fs::write(
        &src,
        body.replacen(f0, &f0.replace("small, pos, pos2", "small, pos"), 1),
    )
    .unwrap();
    run(true);
    assert_eq!(field("encoded"), vec!["m4::f0".to_string()]);

    // `emit-llvm` (and `build`) take it too: the first run lowers, the next reuses.
    let emit = || {
        let out = std::process::Command::new(common::bmb())
            .arg("emit-llvm")
            .arg("--cache")
            .arg(&cache)
            .arg("--stats")
            .arg(&stats)
            .arg(&src)
            .arg("-o")
            .arg(dir.join("out.ll"))
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    emit();
    assert_eq!(field("lowered").len(), 30);
    emit();
    assert!(field("lowered").is_empty() && field("encoded").is_empty());
    assert_eq!(field("ir_reused").len(), 30);
    let _ = fs::remove_dir_all(&dir);
}

/// What a proof reads of data types: the contract of a
/// `T::f` callee and the types of the fields it reads of the structs it
/// names. Changing either re-encodes the reader; an unrelated type, or a
/// field the proof does not read, does not.
#[test]
fn data_type_changes_reencode_their_readers() {
    const BASE: &str = r#"#[summary("types")]
mod geo {
    struct Point { x: i64, y: i64 }

    struct Other { z: i64 }

    spec fn kept(p: Point, q: Point) -> bool { p.y == q.y }

    impl Point {
        #[effects(pure)]
        #[uses(kept)]
        fn reset(self: &mut Point) -> ()
            ensures kept(*old(self), *self),
        {
            self.x = 0;
        }
    }

    #[effects(pure)]
    #[uses(kept)]
    fn caller(p: Point) -> (r: Point)
        ensures kept(p, r),
    {
        let mut q: Point = p;
        Point::reset(&mut q);
        q
    }

    #[effects(pure)]
    fn reader(p: Point) -> i64 {
        p.x
    }

    #[effects(pure)]
    fn other(o: Other) -> i64 {
        o.z
    }
}
"#;
    // `Point::reset` is a call edge of `caller` (map and impact).
    assert!(impact(&files(BASE), "geo::Point::reset", "iface").contains("geo::caller"));
    let dir = tmp("types");
    let run = |text: &str| verify_cached(&files(text), &dir);
    let first = run(BASE);
    assert!(first.ok, "{}", first.output);
    assert!(run(BASE).incr.encoded.is_empty());
    // The callee's contract: `caller` reads it through `Point::reset`.
    let weaker = BASE.replace("            ensures kept(*old(self), *self),\n", "");
    let out = run(&weaker);
    assert!(!out.ok, "the caller no longer proves:\n{}", out.output);
    assert!(
        set(&out.incr.encoded).contains("geo::caller"),
        "{:?}",
        out.incr.encoded
    );
    run(BASE);
    // A field type: `caller` reads both fields of `Point`, `reader` only
    // `x` (ADR-0164 decision 3), and `other` does not name the type. The
    // range of `y` is a fact of the whole declaration, so `reader` is
    // proved again too (ADR-0176).
    let retyped = BASE.replace(
        "struct Point { x: i64, y: i64 }",
        "struct Point { x: i64, y: u64 }",
    );
    let out = run(&retyped);
    assert!(out.ok, "{}", out.output);
    let enc = set(&out.incr.encoded);
    assert!(enc.contains("geo::caller"), "{enc:?}");
    assert!(enc.contains("geo::reader"), "{enc:?}");
    assert!(!enc.contains("geo::other"), "{enc:?}");
    // A field more, of a type with no fact: `reader` is reused.
    run(BASE);
    let more = BASE.replace(
        "struct Point { x: i64, y: i64 }",
        "struct Point { x: i64, y: i64, z: bool }",
    );
    let enc = set(&run(&more).incr.encoded);
    assert!(
        !enc.contains("geo::reader") && !enc.contains("geo::other"),
        "{enc:?}"
    );
    run(BASE);
    let retyped = BASE.replace(
        "struct Point { x: i64, y: i64 }",
        "struct Point { x: i64, y: u64 }",
    );
    let enc = set(&run(&retyped).incr.encoded);
    // What was re-proved lies inside the type's impact set (H-MAINT).
    let hit = impact(&files(BASE), "geo::Point", "iface");
    assert!(enc.is_subset(&hit), "{enc:?} not in {hit:?}");
    assert!(!hit.contains("geo::other"), "{hit:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// A struct is read by its fields (ADR-0164 decision 3): a proof is reused
/// when a field it does not read changes, and never when one it reads
/// does. The claim holds of a `u8` and not of a `u16`: a reused proof would
/// say it still does.
#[test]
fn a_proof_follows_the_fields_it_reads() {
    const BASE: &str = r#"#[summary("fields")]
mod fr {
    struct Cell { tag: u8, weight: u16, name: u32 }

    #[effects(pure)]
    fn small(c: &Cell) -> (r: bool)
        ensures r,
    {
        c.tag < 200 || c.tag >= 200 && c.tag <= 255
    }

    #[effects(pure)]
    fn whole(a: &[Cell], i: usize) -> (r: u8)
        requires i < a.len(),
        ensures r <= 255,
    {
        let c: Cell = a[i];
        c.tag
    }

    #[effects(pure)]
    fn inside(o: Option<Cell>) -> (r: bool)
        ensures r,
    {
        match o {
            None => true,
            Some(c) => c.tag <= 255,
        }
    }
}
"#;
    let dir = tmp("fields");
    let run = |text: &str| verify_cached(&files(text), &dir);
    assert!(run(BASE).ok);
    // A field `small` does not read: a field more, of a type with no
    // fact, is not in its key; a type of another range is, with the
    // facts of the whole declaration (ADR-0176).
    for (edit, again) in [
        (BASE.replace("weight: u16", "weight: u64"), true),
        (
            BASE.replace("name: u32 }", "name: u32, more: bool }"),
            false,
        ),
    ] {
        let out = run(&edit);
        assert!(out.ok, "{}", out.output);
        let enc = set(&out.incr.encoded);
        assert_eq!(enc.contains("fr::small"), again, "{enc:?}");
        // An element taken out whole brings every field, and a datatype
        // is declared with every leaf of a struct inside it.
        assert!(enc.contains("fr::whole"), "{enc:?}");
        assert!(enc.contains("fr::inside"), "{enc:?}");
        assert!(run(BASE).ok);
    }
    // The field it reads: the claim is false of a `u16`.
    let out = run(&BASE
        .replace("tag: u8", "tag: u16")
        .replace("(r: u8)", "(r: u16)"));
    assert!(!out.ok, "{}", out.output);
    assert!(
        set(&out.incr.encoded).contains("fr::small"),
        "{:?}",
        out.incr.encoded
    );
    // An enum added elsewhere that holds the struct: the definitions that
    // do not use it keep their proofs (ADR-0171), the one that does reads
    // every field.
    assert!(run(BASE).ok);
    let wrapped = BASE.replace(
        "    #[effects(pure)]\n    fn small(",
        "    enum Wrap { Held(Cell), Empty }\n\n    #[effects(pure)]\n    fn held(w: Wrap) -> (r: bool)\n        ensures r,\n    {\n        match w {\n            Wrap::Held(c) => c.tag <= 255,\n            Wrap::Empty => true,\n        }\n    }\n\n    #[effects(pure)]\n    fn small(",
    );
    assert_ne!(wrapped, BASE);
    let out = run(&wrapped);
    assert!(out.ok, "{}", out.output);
    let enc = set(&out.incr.encoded);
    assert!(
        !enc.contains("fr::small") && !enc.contains("fr::whole"),
        "{enc:?}"
    );
    // A field more, of a type with no fact: `small` keeps its proof.
    let out = run(&wrapped.replace("name: u32 }", "name: u32, more: bool }"));
    let enc = set(&out.incr.encoded);
    assert!(
        enc.contains("fr::held") && !enc.contains("fr::small"),
        "{enc:?}"
    );
    // Names do not matter, and the audit agrees with every reuse.
    let renamed = BASE
        .replace("Cell", "Slot")
        .replace("tag", "kind")
        .replace("weight", "mass");
    assert!(run(BASE).ok);
    let out = run(&renamed);
    assert!(
        out.ok && out.incr.encoded.is_empty(),
        "{:?}",
        out.incr.encoded
    );
    let (_, stats) = audited(&files(&renamed.replace("mass: u16", "mass: u8")), &dir);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// The first `#[trigger]` over a spec fn, anywhere in the program, gives
/// its SMT function every parameter (ADR-0189): a proof that took two
/// applications for one, as they differ in a parameter the body does not
/// read, is not reused. Each spec fn is read by its body: a revealed one,
/// and a generic one no proof reveals, where the verdict changes too (what
/// `hides` claims is true, and provable only while the two applications are
/// one term: no program for the corpus, scripts/query_equiv.py).
#[test]
fn a_trigger_elsewhere_reaches_the_readers_of_a_body() {
    const BASE: &str = r##"#[summary("Spec fns with a parameter their bodies do not read, read by a proof through their bodies: a trigger over one, anywhere, makes its applications take that parameter (ADR-0189), and the proof key says so")]
mod kt {
    struct A { x: i64 }

    spec fn other(k: i64, n: i64) -> bool { k >= 0 }

    spec fn shown(k: i64, n: i64) -> bool { k >= 0 }

    spec fn generic<T>(x: &T, k: i64, n: i64) -> bool { k >= 0 }

    spec fn each_shown(n: i64) -> bool {
        forall|j: i64| j > n ==> (#[trigger] other(j, n) || shown(j, n))
    }

    spec fn each_generic(a: &A, n: i64) -> bool {
        forall|j: i64| j > n ==> (#[trigger] other(n, j) || generic::<A>(a, j, n))
    }

    spec fn three(a: &A, k: i64) -> bool { generic::<A>(a, k, 3) }

    spec fn four(a: &A, k: i64) -> bool { generic::<A>(a, k, 4) }

    #[effects(pure)]
    #[uses(shown)]
    fn reveals(n: i64) -> (r: i64)
        ensures shown(r, n),
    {
        1
    }

    // `generic` is not revealed: its two applications are one term.
    #[effects(pure)]
    fn hides(a: &A, k: i64) -> (r: i64)
        requires three(a, k),
        ensures four(a, r),
    {
        k
    }
}
"##;
    let dir = tmp("trigger");
    let run = |text: &str| verify_cached(&files(text), &dir);
    for (trigger, on, def, ok) in [
        (
            "#[trigger] other(j, n)",
            "shown(j, n))",
            "kt::reveals",
            true,
        ),
        (
            "#[trigger] other(n, j)",
            "generic::<A>(a, j, n))",
            "kt::hides",
            false,
        ),
    ] {
        assert!(BASE.contains(trigger) && BASE.contains(on), "{on}");
        let edited = BASE
            .replace(trigger, trigger.trim_start_matches("#[trigger] "))
            .replace(on, &format!("#[trigger] {on}"));
        assert!(run(BASE).ok);
        let (_, stats) = audited(&files(&edited), &dir);
        assert!(stats.audit_mismatches.is_empty(), "{on}: {stats:?}");
        assert!(run(BASE).ok);
        let out = run(&edited);
        assert_eq!(out.ok, ok, "{on}: {}", out.output);
        assert!(set(&out.incr.encoded).contains(def), "{on}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The body of a spec fn `g` comes to call `f`, which calls `g`: `f` is
/// recursive by an edit of another body, and its definition has no ground
/// instance under a bound variable any more (ADR-0075). A proof that reveals
/// `f` is not reused; one that reads neither is.
#[test]
fn a_spec_fn_made_recursive_elsewhere_reaches_its_readers() {
    let base = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/verify/pass/key_recursion.bmb"),
    )
    .unwrap();
    let dir = tmp("recursion");
    let (from, to) = ("{ n + k }", "{ if n <= 0 { n + k } else { f(n - 1, k) } }");
    assert_eq!(base.matches(from).count(), 1);
    let edited = base.replace(from, to);
    let run = |text: &str| verify_cached(&files(text), &dir);
    assert!(run(&base).ok);
    let (_, stats) = audited(&files(&edited), &dir);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    assert!(run(&base).ok);
    let out = run(&edited);
    assert!(out.ok, "{}", out.output);
    assert!(set(&out.incr.encoded).contains("kr::reveals"));
    assert!(!set(&out.incr.encoded).contains("kr::apart"));
    let _ = fs::remove_dir_all(&dir);
}

/// The type of a `const` that a body names, in one definition each: a sum
/// stops fitting (`first`, whose index is then past the array, and `sum`),
/// the type is of a value that does not show it (`none`), a sum wraps at
/// another width (`wraps`, whose proof holds either way and whose code does
/// not). With the cache the answer and the code are those without it, and
/// what does not name the `const` is reused.
#[test]
fn the_type_of_a_const_reaches_its_readers() {
    let base = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/verify/pass/key_const.bmb"),
    )
    .unwrap();
    let dir = tmp("const-type");
    for (from, to, def, ok) in [
        ("BIG: u64", "BIG: i64", "kc::first", false),
        ("FEW: [u64; 2]", "FEW: [u8; 2]", "kc::sum", false),
        ("NONE: Option<u64>", "NONE: Option<u8>", "kc::none", true),
        ("STEP: u64", "STEP: u8", "kc::wraps", true),
    ] {
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(base.matches(from).count(), 1, "{from}");
        let edited = files(&base.replace(from, to));
        let (_, before, _) = emit_cached(&files(&base), &dir, false);
        assert!(before.is_some());
        let (_, ir, stats) = emit_cached(&edited, &dir, false);
        assert_eq!(set(&stats.encoded), set_of(&[def]), "{to}");
        let (_, cold, _) = emit_cached(&edited, &tmp("const-type-cold"), false);
        assert_eq!(ir, cold, "{to}");
        assert_eq!(verify_cached(&edited, &dir).ok, ok, "{to}");
    }
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(tmp("const-type-cold"));
}

/// What code generation reads of others and a definition's text does not
/// name reaches the key of its code: a called method's result type, the
/// function a method call runs (an impl gets its own where the trait's
/// default body ran, a type gets an inherent one where the trait's ran), the
/// type of what a closure captured, a generic type's parameters in order.
/// Each edit leaves the text of `def` as it was; over the cache its code is
/// lowered again, and the module is the one of a run without a cache.
#[test]
fn what_code_reads_of_others_reaches_its_key() {
    let base = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/run/code_keys.bmb"),
    )
    .unwrap();
    let own = "    impl Shown for S {\n";
    let plain = "        #[effects(pure)]\n        fn plain(self: &S) -> i64 {\n            6\n        }\n\n";
    let inherent = "    impl S {\n";
    let shown = "        #[effects(pure)]\n        fn shown(self: &S) -> i64 {\n            5\n        }\n\n";
    let dir = tmp("code-keys");
    let _ = fs::remove_dir_all(&dir);
    let (_, before, _) = emit_cached(&files(&base), &dir, false);
    assert!(before.is_some());
    for (from, to, def) in [
        (
            "fn count(self: &S) -> i64",
            "fn count(self: &S) -> u64".to_string(),
            "ck::many",
        ),
        (own, format!("{own}{plain}"), "ck::ran"),
        (inherent, format!("{inherent}{shown}"), "ck::named"),
        (
            "let k: u64",
            "let k: u8".to_string(),
            "<ck::__closure$0 as ck::__fn$0_0>::call",
        ),
        ("struct P<A, B>", "struct P<B, A>".to_string(), "ck::first"),
    ] {
        assert_eq!(base.matches(from).count(), 1, "{from}");
        let edited = files(&base.replace(from, &to));
        let warm = tmp("code-keys-warm");
        let _ = fs::remove_dir_all(&warm);
        copy_dir(&dir, &warm);
        let (_, ir, stats) = emit_cached(&edited, &warm, false);
        assert!(
            set(&stats.lowered).contains(def),
            "{to}: {:?}",
            stats.lowered
        );
        assert!(
            def == "ck::named" || set(&stats.ir_reused).contains("ck::named"),
            "{to}"
        );
        let (_, cold, _) = emit_cached(&edited, &tmp("code-keys-cold"), false);
        assert!(ir.is_some() && ir == cold, "{to}");
        let _ = fs::remove_dir_all(tmp("code-keys-cold"));
        let _ = fs::remove_dir_all(&warm);
    }
    // Another name of a closure's parameter changes no key, and no script
    // but in its comments (`self.requires(y)` in a message): no difference.
    assert_eq!(base.matches("|y: i64|").count(), 1);
    let edited = files(&base.replace("|y: i64|", "|y_r: i64|"));
    let (_, _, stats) = emit_cached(&edited, &dir, true);
    assert_eq!(stats.audit_mismatches, Vec::<String>::new());
    let _ = fs::remove_dir_all(&dir);
}

/// Over the cache of the same program nothing is lowered again: what is
/// stored beside a piece of code (the instances it calls, the types it
/// uses) is read back whatever the types are. A closure's struct has a `$`
/// in its name, and an instance with a loop has places without a type.
#[test]
fn an_unchanged_program_lowers_nothing_again() {
    for name in ["code_keys", "fn_nested", "generics", "std_text_keys"] {
        let path = format!("../tests/run/{name}.bmb");
        let text =
            fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap();
        let dir = tmp("same-code");
        let _ = fs::remove_dir_all(&dir);
        let (_, first, cold) = emit_cached(&files(&text), &dir, false);
        let (_, second, warm) = emit_cached(&files(&text), &dir, false);
        assert!(first.is_some() && first == second, "{name}");
        assert_eq!(warm.lowered, Vec::<String>::new(), "{name}");
        assert_eq!(set(&warm.ir_reused), set(&cold.lowered), "{name}");
        let _ = fs::remove_dir_all(&dir);
    }
}

/// A field added whose type holds an invariant gives every `&mut`
/// boundary of the struct an obligation (E0823), also in a definition that
/// does not read the field: its proof is not reused (ADR-0172). Found on
/// the compiler's own history (a printer gained a field holding a map).
#[test]
fn a_field_that_holds_an_invariant_reaches_every_boundary() {
    const BASE: &str = r#"#[summary("validity")]
mod iv {
    #[invariant(even)]
    struct Even { n: u32 }

    spec fn even(e: &Even) -> bool {
        e.n % 2 == 0
    }

    struct Names { seen: Even, next: u32 }

    struct Printer { out: u32, lens: u32 }

    #[effects(pure)]
    fn bump(p: &mut Printer) -> () {
        if p.out < 100 {
            p.out = p.out + 1;
        }
    }
}
"#;
    let dir = tmp("valid");
    let run = |text: &str| verify_cached(&files(text), &dir);
    assert!(run(BASE).ok);
    // A field `bump` does not read, without an invariant: reused.
    let out = run(&BASE.replace("lens: u32 }", "lens: u32, more: bool }"));
    assert!(out.ok, "{}", out.output);
    assert!(
        !set(&out.incr.encoded).contains("iv::bump"),
        "{:?}",
        out.incr.encoded
    );
    assert!(run(BASE).ok);
    // A field whose type holds one, two levels down: proved again.
    let held = BASE.replace("lens: u32 }", "lens: u32, names: Names }");
    let out = run(&held);
    assert!(out.ok, "{}", out.output);
    assert!(
        set(&out.incr.encoded).contains("iv::bump"),
        "{:?}",
        out.incr.encoded
    );
    // And the audit agrees with every reuse of that edit.
    assert!(run(BASE).ok);
    let (_, stats) = audited(&files(&held), &dir);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// The encoder decides an obligation from a field's declared type with no
/// constant of the field in the script: an index against an array's
/// length, a shift against a width, a conversion against a range. The key
/// holds the type of every field its texts name (ADR-0174), also of a
/// struct the definition's text does not name and of a literal's field;
/// before, the three functions were reused as verified after the edit.
#[test]
fn a_field_type_that_decides_an_obligation_is_in_the_key() {
    const BASE: &str = r#"#[summary("field types")]
mod u {
    struct L { n: i64, m: i64 }

    struct S { w: [i64; 4], n: i64, k: i32, z: bool }

    struct T { a: i64, s: S }

    #[effects(pure)]
    fn convert(s: &S) -> i64 {
        s.k as i64
    }

    #[effects(pure)]
    fn convert_in(t: &T) -> i64 {
        t.s.k as i64
    }

    #[effects(pure)]
    fn index(s: &S) -> i64 {
        s.w[3]
    }

    #[effects(pure)]
    fn index_in(t: &T) -> i64 {
        t.s.w[3]
    }

    #[effects(pure)]
    fn literal() -> L {
        L { n: 1 << 40, m: 0 }
    }

    #[effects(pure)]
    fn shift(s: &S) -> bool {
        s.n << 40 == 0
    }

    #[effects(pure)]
    fn shift_in(t: &T) -> bool {
        t.s.n << 40 == 0
    }
}
"#;
    let dir = tmp("field-types");
    let run = |text: &str| verify_cached(&files(text), &dir);
    assert!(run(BASE).ok);
    // A field no text names, of types with no fact: its type changes no
    // key.
    let out = run(&BASE.replace("z: bool }", "z: f64 }"));
    assert!(out.ok, "{}", out.output);
    assert!(out.incr.encoded.is_empty(), "{:?}", out.incr.encoded);
    // The three types the obligations are decided from.
    let edits = [
        (
            "w: [i64; 4]",
            "w: [i64; 2]",
            vec!["u::index", "u::index_in"],
        ),
        ("n: i64, k", "n: i32, k", vec!["u::shift", "u::shift_in"]),
        ("k: i32", "k: u64", vec!["u::convert", "u::convert_in"]),
        ("L { n: i64", "L { n: i32", vec!["u::literal"]),
    ];
    for (from, to, defs) in edits {
        assert!(run(BASE).ok);
        let edited = BASE.replace(from, to);
        assert_ne!(edited, BASE, "{from}");
        let out = run(&edited);
        let fresh = verify_fresh(&files(&edited));
        assert_eq!(out.output, fresh, "{to}");
        assert_eq!(failed_defs(&out.output), set_of(&defs), "{to}");
        // The definitions that name the field are proved again; so are
        // the other readers of the struct, whose values' facts changed
        // with the type (ADR-0176), and they hold.
        assert!(set(&out.incr.encoded).is_superset(&set_of(&defs)), "{to}");
        assert!(run(BASE).ok);
        let (_, stats) = audited(&files(&edited), &dir);
        assert!(stats.audit_mismatches.is_empty(), "{to}: {stats:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The validity of a struct's whole declaration goes through the elements
/// of a `Vec` and the content of a `Box` as the encoder's view of the
/// types does (a `Vec` is a slice, a `Box` its value): the key's walk over
/// the declarations as written stopped at both, and a caller of `bump`
/// was reused with no obligation where a fresh proof has one (ADR-0174).
#[test]
fn validity_reaches_the_elements_of_a_vec_and_a_box() {
    const BASE: &str = r#"#[summary("validity")]
mod iv {
    #[invariant(even)]
    struct Even { n: u32 }

    spec fn even(e: &Even) -> bool {
        e.n % 2 == 0
    }

    struct Printer { out: u32, lens: u32 }

    #[effects(pure)]
    fn bump(p: &mut Printer) -> () {
        if p.out < 100 {
            p.out = p.out + 1;
        }
    }

    #[effects(pure)]
    fn maybe(p: &mut Printer, b: bool) -> () {
        if b {
            bump(p);
        }
    }
}
"#;
    let dir = tmp("valid-elements");
    let run = |text: &str| verify_cached(&files(text), &dir);
    for ty in ["Vec<Even>", "Box<Even>", "Vec<Box<Even>>"] {
        assert!(run(BASE).ok);
        let held = BASE.replace("lens: u32 }", &format!("lens: u32, names: {ty} }}"));
        let out = run(&held);
        let fresh = verify_fresh(&files(&held));
        assert_eq!(out.output, fresh, "{ty}");
        assert!(
            set(&out.incr.encoded).contains("iv::maybe"),
            "{ty}: {:?}",
            out.incr.encoded
        );
        assert!(run(BASE).ok);
        let (_, stats) = audited(&files(&held), &dir);
        assert!(stats.audit_mismatches.is_empty(), "{ty}: {stats:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The element struct of a `Vec::new()` whose type comes from a literal's
/// field: its leaves are in the script (constants rooted at `vec`) though
/// the definition's text does not name the struct. The key reaches it
/// through the field the literal names (ADR-0174).
#[test]
fn the_element_struct_of_an_inferred_vec_is_in_the_key() {
    const BASE: &str = r#"#[summary("elements")]
mod u {
    struct Job { a: i64, b: bool }

    struct Opts { jobs: Vec<Job>, n: i64 }

    #[effects(alloc)]
    fn mk(n: i64) -> (r: i64)
        ensures r == n,
    {
        let o: Opts = Opts { jobs: Vec::new(), n: n };
        assert(forall|i: usize| i < o.jobs.len() ==> #[trigger] o.jobs[i].a == o.jobs[i].a);
        o.n
    }
}
"#;
    let dir = tmp("inferred-elements");
    let run = |text: &str| verify_cached(&files(text), &dir);
    assert!(run(BASE).ok);
    let edited = BASE.replace("a: i64", "a: bool");
    let out = run(&edited);
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.incr.encoded, ["u::mk"]);
    assert!(run(BASE).ok);
    let (_, stats) = audited(&files(&edited), &dir);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    // A field of the element no text names, of types with no fact:
    // reused.
    assert!(run(BASE).ok);
    let out = run(&BASE.replace("b: bool }", "b: f64 }"));
    assert!(out.ok, "{}", out.output);
    assert!(out.incr.encoded.is_empty(), "{:?}", out.incr.encoded);
    let _ = fs::remove_dir_all(&dir);
}

/// The keys of a definition whose rows are unchanged are taken from its
/// entry (ADR-0175 decision 7, step 4). The other tests of this file run
/// with `--recompute-keys`, which writes every key; here the same versions
/// of a program go through two caches, one with the flag and one without:
/// at every step the output, the definitions encoded again and the cache
/// file are the same, so a key taken is the key that would be written.
#[test]
fn the_keys_of_a_clean_definition_are_taken_from_its_entry() {
    let base = generate(3);
    let versions = [
        base.clone(),
        base.clone(),
        // A rename: rows change, no key does.
        base.replace("fn f0(", "fn g0(").replace("f0(x)", "g0(x)"),
        base.clone(),
        // A body.
        base.replacen("        x + 0\n", "        x + 0 + 0\n", 1),
        // A contract its callers read.
        base.replacen(
            "spec fn pos(r: i64) -> bool { r >= 0 && r < 2000 }",
            "spec fn pos(r: i64) -> bool { r >= 0 && r < 2001 }",
            1,
        ),
        base.clone(),
    ];
    let (taking, writing) = (tmp("taken"), tmp("taken-recompute"));
    for (n, text) in versions.iter().enumerate() {
        assert!(n < 2 || *text != versions[n - 1], "version {n} is no edit");
        let f = files(text);
        let src = cli::fresh_dir();
        let st = src.join("stats.json");
        let args = [
            "verify",
            "--cache",
            taking.to_str().unwrap(),
            "--stats",
            st.to_str().unwrap(),
        ];
        let (ok, output) = bmb_in(&src, &args, &f);
        let taken = read_stats(&st);
        let _ = fs::remove_dir_all(&src);
        let written = verify_cached(&f, &writing);
        assert_eq!(ok, written.ok, "version {n}");
        assert_eq!(output, written.output, "version {n}");
        assert_eq!(output, verify_fresh(&f), "version {n}");
        assert_eq!(taken.encoded, written.incr.encoded, "version {n}");
        assert_eq!(taken.reused, written.incr.reused, "version {n}");
        assert_eq!(
            fs::read_to_string(taking.join("defs")).unwrap(),
            fs::read_to_string(writing.join("defs")).unwrap(),
            "version {n}"
        );
        if n == 1 {
            assert!(taken.encoded.is_empty(), "{:?}", taken.encoded);
            assert!(written.incr.keys_clean > 0, "{:?}", written.incr);
        }
    }
    let _ = fs::remove_dir_all(&taking);
    let _ = fs::remove_dir_all(&writing);
}

/// A read of one leaf of a slice element brings the facts of every leaf of
/// the element into the query: the range of an integer, the bound of a
/// length. A key written with the field masks of another definition's
/// entry held the one field read, so the proof of the same loop over a
/// struct with other facts was reused for a script it was not made for
/// (ADR-0176).
#[test]
fn the_facts_of_an_unread_field_are_in_the_key() {
    const BASE: &str = r#"#[summary("element facts")]
mod u {
    struct Item { name: String, flag: bool }

    #[effects(alloc)]
    fn names(v: &[Item]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in 0..v.len()
            invariant 0 <= i && i <= v.len(),
        {
            out.push(v[i].name.clone());
        }
        out
    }
}
"#;
    const OTHER: &str = r#"
    struct Other { name: String, xs: Vec<i64>, n: i64 }

    #[effects(alloc)]
    fn others(v: &[Other]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in 0..v.len()
            invariant 0 <= i && i <= v.len(),
        {
            out.push(v[i].name.clone());
        }
        out
    }
}
"#;
    let dir = tmp("element-facts");
    let run = |text: &str| verify_cached(&files(text), &dir);
    assert!(run(BASE).ok);
    // The field not read becomes an integer: its range is in the queries.
    let edited = BASE.replace("flag: bool", "flag: i64");
    let out = run(&edited);
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.incr.encoded, ["u::names"]);
    assert!(run(BASE).ok);
    let (_, stats) = audited(&files(&edited), &dir);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    // A type with no fact: reused.
    assert!(run(BASE).ok);
    let out = run(&BASE.replace("flag: bool", "flag: f64"));
    assert!(out.ok, "{}", out.output);
    assert!(out.incr.encoded.is_empty(), "{:?}", out.incr.encoded);
    // The same loop over a struct whose other fields have facts finds the
    // entry of the first by its text and does not take it.
    assert!(run(BASE).ok);
    let both = format!(
        "{}{OTHER}",
        BASE.trim_end().strip_suffix('}').expect("unit")
    );
    let out = run(&both);
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.incr.encoded, ["u::others"]);
    assert!(run(BASE).ok);
    let (_, stats) = audited(&files(&both), &dir);
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// A definition proved only by the ground-instance retry:
/// its stored verdict must match the recomputed one.
#[test]
fn retried_proofs_are_reused_exactly() {
    let text = include_str!("data/retry.bmb");
    let dir = tmp("retry");
    let f = files(text);
    let expect = plain(&f);
    let (cold, _) = cached(&f, &dir);
    assert_eq!(expect, cold, "cold");
    let (warm, stats) = audited(&f, &dir);
    assert_eq!(expect, warm, "warm, audited");
    assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
}

/// Instances are stored under their own keys: a warm build
/// lowers none of them, a hit still brings the instances it calls, and a
/// change to a type argument's declaration relowers only the instances it
/// names.
#[test]
fn instances_are_reused_and_follow_their_type_arguments() {
    const BASE: &str = r#"#[summary("instances")]
mod g {
    struct Pt { x: i64, y: i64 }

    struct Cell<T: Copy> { v: T }

    #[effects(pure)]
    fn id<T: Copy>(x: T) -> T {
        x
    }

    #[effects(pure)]
    fn wrap<T: Copy>(x: T) -> Cell<T> {
        Cell { v: id::<T>(x) }
    }

    #[effects(io)]
    fn main() -> () {
        let p: Pt = Pt { x: 1, y: 2 };
        let c: Cell<Pt> = wrap::<Pt>(p);
        print_i64(c.v.y);
        print_i64(id::<i64>(7));
    }
}
"#;
    let dir = tmp("instances");
    let f = files(BASE);
    let (out, cold) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    let lowered = set(&cold.lowered);
    for k in ["g::wrap<g::Pt>", "g::id<g::Pt>", "g::id<i64>", "g::main"] {
        assert!(lowered.contains(k), "{lowered:?}");
    }
    let (out, warm) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    assert!(warm.lowered.is_empty(), "{warm:?}");
    assert!(set(&warm.ir_reused).contains("g::id<g::Pt>"), "{warm:?}");
    // A field type of `Pt`: the instances that take it, and the function
    // that reads it, are lowered again; `id<i64>` is not.
    let retyped = BASE.replace(
        "struct Pt { x: i64, y: i64 }",
        "struct Pt { x: u64, y: i64 }",
    );
    let f = files(&retyped);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(out, plain(&f));
    let lowered = set(&stats.lowered);
    assert!(
        lowered.contains("g::wrap<g::Pt>") && lowered.contains("g::id<g::Pt>"),
        "{lowered:?}"
    );
    assert!(!lowered.contains("g::id<i64>"), "{lowered:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// A lemma is behind the contract firewall like an executable callee
/// (ADR-0062 §3): a change to its proof re-encodes it alone, a change to
/// its contract re-encodes it and every definition that calls it. Outputs
/// stay exact, and the audit finds no stale entry.
#[test]
fn lemma_edits_follow_the_contract_firewall() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/run");
    let base = fs::read_to_string(root.join("max_list.bmb")).unwrap();
    let body = base.replacen(
        "        if a[n - 1] != r {\n",
        "        if r != a[n - 1] {\n",
        1,
    );
    assert_ne!(body, base);
    let contract = base.replacen(
        "        ensures sum_le(a, i, j),\n",
        "        ensures sum_le(a, i, j), sum_le(a, i, j),\n",
        1,
    );
    assert_ne!(contract, base);
    let dir = tmp("lemmas");
    cached(&files(&base), &dir);
    for text in [&body, &base, &contract, &base] {
        let f = files(text);
        let (out, stats) = audited(&f, &dir);
        assert_eq!(out, plain(&f));
        assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    }
    let _ = fs::remove_dir_all(&dir);
    // From a warm cache of `base`, exactly what each edit reaches.
    for (i, (text, want)) in [
        (&body, vec!["ml::contains_has_index"]),
        (&contract, vec!["ml::sum_grows", "ml::total"]),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = tmp(&format!("lemmas{i}"));
        cached(&files(&base), &dir);
        let (_, stats) = cached(&files(text), &dir);
        let want: BTreeSet<String> = want.iter().map(|s| s.to_string()).collect();
        assert_eq!(set(&stats.encoded), want, "edit {i}");
        let _ = fs::remove_dir_all(&dir);
    }
}

/// A type invariant (ADR-0060 §3) is assumed and proved
/// wherever a value of the type passes, also where no text names the type
/// (`relay` sees it only through its callees' signatures). Changing the
/// predicate or the attribute re-encodes inside the type's `impact` set,
/// outputs stay exact (audited), an unrelated definition is not touched,
/// and the type's identity follows the predicate, not its name.
#[test]
fn invariant_edits_reencode_where_values_pass() {
    const BASE: &str = r#"#[summary("invariants")]
mod iv {
    #[invariant(ordered)]
    struct Span { lo: i64, hi: i64 }

    spec fn ordered(s: &Span) -> bool { s.lo <= s.hi }

    spec fn small(x: i64) -> bool { 0 <= x && x <= 1000 }

    #[effects(pure)]
    #[uses(ordered, small)]
    fn make(a: i64) -> Span
        requires small(a),
    {
        Span { lo: a, hi: a + 1 }
    }

    #[effects(pure)]
    #[uses(ordered)]
    fn width(s: Span) -> i64 {
        if s.hi - s.lo > 100 { 100 } else { s.hi - s.lo }
    }

    #[effects(pure)]
    #[uses(small)]
    fn relay(a: i64) -> i64
        requires small(a),
    {
        width(make(a))
    }

    #[effects(pure)]
    fn other(x: i64) -> i64 {
        x / 2
    }
}
"#;
    let stronger = BASE.replace("{ s.lo <= s.hi }", "{ s.lo < s.hi }");
    let without = BASE.replace("    #[invariant(ordered)]\n", "");
    for t in [&stronger, &without] {
        assert_ne!(t, BASE);
    }
    let dir = tmp("invariants");
    cached(&files(BASE), &dir);
    for text in [&stronger, BASE, &without, BASE] {
        let f = files(text);
        let (out, stats) = audited(&f, &dir);
        assert_eq!(out, plain(&f));
        assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
    }
    let _ = fs::remove_dir_all(&dir);
    let hit = impact(&files(BASE), "iv::Span", "iface");
    assert!(
        hit.contains("iv::relay") && !hit.contains("iv::other"),
        "{hit:?}"
    );
    for (i, text) in [&stronger, &without].into_iter().enumerate() {
        let dir = tmp(&format!("invariants{i}"));
        cached(&files(BASE), &dir);
        let (_, stats) = cached(&files(text), &dir);
        let enc = set(&stats.encoded);
        assert!(enc.contains("iv::relay"), "edit {i}: {enc:?}");
        assert!(!enc.contains("iv::other"), "edit {i}: {enc:?}");
        assert!(enc.is_subset(&hit), "edit {i}: {enc:?} not in {hit:?}");
        let _ = fs::remove_dir_all(&dir);
    }
    // The type's identity holds its invariant (ADR-0059 §1): it changes
    // with the predicate and the attribute, not with the predicate's name.
    let id = |text: &str| -> String {
        let (ok, h) = cli::run(&["hash"], &files(text));
        assert!(ok, "{h}");
        h.lines()
            .find(|l| l.contains("\"def\":\"iv::Span\""))
            .and_then(|l| l.split("\"id\":\"").nth(1))
            .map(|r| r.split('"').next().unwrap().to_string())
            .unwrap()
    };
    let base_id = id(BASE);
    assert_ne!(id(&stronger), base_id);
    assert_ne!(id(&without), base_id);
    assert_eq!(id(&BASE.replace("ordered", "sorted_pair")), base_id);
}

/// The proof key of `def` (`bmb reads`).
fn proof_key(src: &str, def: &str) -> String {
    let (ok, rows) = cli::run(&["reads"], &files(src));
    assert!(ok, "{rows}");
    let line = rows
        .lines()
        .find(|l| l.starts_with(&format!("{{\"def\":\"{def}\"")))
        .unwrap_or_else(|| panic!("{def}: {rows}"));
    line.split("\"key\":\"").nth(1).unwrap()[..64].to_string()
}

/// Nameless proof keys (ADR-0063 §4) keep apart what the
/// queries read: a key names nothing, but a renaming is the only change
/// that keeps it. Each pair below has the same shape up to names; the first
/// differs only by names (same key), the others in what a query reads
/// (different keys).
#[test]
fn nameless_keys_tell_apart_what_queries_read() {
    const BASE: &str = r#"#[summary("k")]
mod u {
    struct S { a: i64, b: i64, c: i64 }

    spec fn p(x: i64) -> bool { x >= 0 }

    spec fn q(x: i64) -> bool { x >= 1 }

    spec fn small(x: i64) -> bool { 0 <= x && x < 100 }

    spec fn both(s: S) -> bool { small(s.a) && small(s.b) }

    #[effects(pure)]
    #[uses(small, p)]
    fn f(x: i64) -> (r: i64)
        requires small(x),
        ensures p(r),
    { x }

    #[effects(pure)]
    #[uses(small, p)]
    fn g(x: i64) -> (r: i64)
        requires small(x),
        ensures p(r),
    { x }

    #[effects(pure)]
    #[uses(both, small, p)]
    fn d(s: S) -> (r: i64)
        requires both(s),
        ensures p(r),
    {
        let y: i64 = f(s.a);
        let z: i64 = g(s.b);
        y + z
    }
}
"#;
    let key = |src: &str| proof_key(src, "u::d");
    let base = key(BASE);
    // Names only: a spec fn, a callee, the type, a field, a local.
    let renamed = BASE
        .replace("spec fn p(", "spec fn nonneg(")
        .replace("p(r)", "nonneg(r)")
        .replace(", p)]", ", nonneg)]")
        .replace("fn f(", "fn first(")
        .replace("f(s.a)", "first(s.a)")
        .replace("struct S { a: i64", "struct Pair { left: i64")
        .replace("(s: S)", "(s: Pair)")
        .replace("s.a", "s.left")
        .replace("let y: i64", "let w: i64")
        .replace("y + z", "w + z");
    assert!(!renamed.contains("fn p(") && !renamed.contains("s.a") && !renamed.contains("let y"));
    assert_eq!(key(&renamed), base, "a rename keeps the key");
    for (what, changed) in [
        // A callee's contract names an unrevealed spec fn of the same
        // signature instead of the revealed one.
        (
            "callee contract",
            BASE.replacen("ensures p(r),\n    { x }", "ensures q(r),\n    { x }", 1),
        ),
        // The same callee twice instead of two alike.
        ("same callee twice", BASE.replace("g(s.b)", "f(s.b)")),
        // The other field.
        ("field", BASE.replace("f(s.a)", "f(s.b)")),
        // The revealed spec fn's body.
        ("revealed body", BASE.replace("{ x >= 0 }", "{ x >= 2 }")),
        // A field's type.
        ("field type", BASE.replace("c: i64 }", "c: i32 }")),
    ] {
        assert_ne!(changed, BASE, "{what}");
        assert!(cli::run(&["reads"], &files(&changed)).0, "{what}");
        assert_ne!(key(&changed), base, "{what}");
    }
    assert_eq!(key(&BASE.replace("{ x >= 1 }", "{ x >= 3 }")), base);
}

/// A definition that reuses another's result by key (equal up to names)
/// keeps it under its own path: editing the other one later re-encodes
/// only that one (the build-cache benchmark found the loss).
#[test]
fn a_result_reused_by_key_stays_when_its_source_changes() {
    let dir = tmp("twin");
    let base = generate(3);
    let (_, cold) = cached(&files(&base), &dir);
    // `m1::f1` and `m2::f1` are `m0::f1` up to names: reused in the cold run.
    for d in ["m1::f1", "m2::f1"] {
        assert!(cold.reused.contains(&d.to_string()), "{cold:?}");
    }
    // Edit `m0::f1`, the definition they took the result from.
    let edited = base.replacen(
        "        if y > 5 { y - 5 } else { y }",
        "        if y > 6 { y - 6 } else { y }",
        1,
    );
    assert!(edited.find("y > 6").unwrap() < edited.find("mod m1 {").unwrap());
    let (_, stats) = cached(&files(&edited), &dir);
    assert_eq!(stats.encoded, vec!["m0::f1".to_string()], "{stats:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// Two definitions with the same proof key, one calling by bare name inside
/// its unit and one by path from another unit: the second reuses the first's
/// entry, and its proved obligations land on its own nodes, so the IR keeps
/// no check an uncached run drops (a path was one node per segment, and the
/// proved `f - 1` of `far` landed two nodes early, on `i`).
#[test]
fn a_twin_with_paths_of_another_length_keeps_its_proofs() {
    let dir = tmp("twin-paths");
    let body = |name: &str, q: &str| {
        format!(
            "    #[effects(alloc)]\n    fn {name}(t: &{q}K, f: usize) -> bool\n        decreases f,\n    {{\n        if f == 0 {{\n            return false;\n        }}\n        match {q}inner(t) {{\n            None => {q}leaf(t),\n            Some(i) => {name}(&i, f - 1),\n        }}\n    }}\n"
        )
    };
    let text = format!(
        "#[summary(\"a\")]\nmod a {{\n    enum K {{ A, R(Box<K>) }}\n\n    #[effects(alloc)]\n    fn inner(t: &K) -> Option<K> {{\n        match t {{\n            K::A => None,\n            K::R(b) => Some(K::A),\n        }}\n    }}\n\n    #[effects(alloc)]\n    fn leaf(t: &K) -> bool {{\n        true\n    }}\n\n{}}}\n\n#[summary(\"b\")]\nmod b {{\n{}}}\n",
        body("near", ""),
        body("far", "a::")
    );
    let f = files(&text);
    let expect = plain(&f);
    assert!(failed_defs(&expect.0).is_empty(), "{}", expect.0);
    assert_eq!(expect.2, 0, "{}", expect.0);
    let (out, stats) = cached(&f, &dir);
    assert_eq!(stats.reused, ["b::far"], "{stats:?}");
    assert_eq!(out, expect);
    let (out, _) = cached(&f, &dir);
    assert_eq!(out, expect);
    let _ = fs::remove_dir_all(&dir);
}

/// A result symbol in a proof key (ADR-0177): a definition whose
/// specification names an executable function reads it by its caller text,
/// so a change of its body alone reuses the proof; the equation a call
/// gains depends on texts the key reads (the definition's own, a callee's
/// contract, a revealed spec fn), so a text that stops naming the symbol
/// gives another key; and every reuse is what a run without the cache gives.
#[test]
fn a_result_symbol_is_read_by_its_caller_text() {
    const BASE: &str = r#"#[summary("result symbols")]
mod u {
    #[effects(pure)]
    fn twice(x: i32) -> i32
        requires -1000 <= x && x <= 1000,
    {
        x + x
    }

    #[effects(pure)]
    fn key(x: i32) -> (r: i32)
        requires -1000 <= x && x <= 1000,
        ensures r == twice(x),
    {
        twice(x)
    }

    #[effects(pure)]
    fn same(x: i32) -> (r: bool)
        requires -1000 <= x && x <= 1000,
        ensures r,
    {
        key(x) == twice(x)
    }

    spec fn keyed(x: i32, k: i32) -> bool { k == twice(x) }

    #[effects(pure)]
    #[uses(keyed)]
    fn through(x: i32) -> (r: i32)
        requires -1000 <= x && x <= 1000,
        ensures keyed(x, r),
    {
        twice(x)
    }
}
"#;
    let dir = tmp("result-symbols");
    let run = |text: &str| verify_cached(&files(text), &dir);
    let check = |edited: &str| {
        assert!(run(BASE).ok);
        let (_, stats) = audited(&files(edited), &dir);
        assert!(stats.audit_mismatches.is_empty(), "{stats:?}");
        assert!(run(BASE).ok);
    };
    assert!(run(BASE).ok);
    // The body of the function named: only it is proved again.
    let body = BASE.replace("        x + x\n", "        2 * x\n");
    let out = run(&body);
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.incr.encoded, ["u::twice"]);
    check(&body);
    // `same` proves its claim from the equation at its call of `twice`,
    // which it has because the contract of its callee `key` names the
    // symbol. Without that clause the claim fails.
    let lost = BASE.replace("        ensures r == twice(x),\n", "");
    let out = run(&lost);
    assert!(!out.ok, "{}", out.output);
    assert!(out.output.contains("u::same"), "{}", out.output);
    assert!(
        out.incr.encoded.contains(&"u::same".to_string()),
        "{:?}",
        out.incr.encoded
    );
    check(&lost);
    // The revealed spec fn stops naming the symbol: `through` has another
    // key (its call loses the equation).
    let unnamed = BASE.replace("{ k == twice(x) }", "{ k == k }");
    let out = run(&unnamed);
    assert!(out.ok, "{}", out.output);
    assert!(
        out.incr.encoded.contains(&"u::through".to_string()),
        "{:?}",
        out.incr.encoded
    );
    check(&unnamed);
    // The function gains `io`: its result is not decided by its arguments
    // and no proof of a reader is found.
    assert!(run(BASE).ok);
    let io = BASE.replace(
        "    #[effects(pure)]\n    fn twice(x: i32) -> i32\n        requires -1000 <= x && x <= 1000,\n    {\n        x + x\n",
        "    #[effects(io)]\n    fn twice(x: i32) -> i32\n        requires -1000 <= x && x <= 1000,\n    {\n        print_i64(1);\n        x + x\n",
    );
    assert_ne!(io, BASE);
    let out = run(&io);
    assert!(!out.ok && out.output.contains("E0504"), "{}", out.output);
}
