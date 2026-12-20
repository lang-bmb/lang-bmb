//! Proof cache: the same output with or without it, warm runs
//! skip the solver for proved obligations, and a change to anything a proof
//! read invalidates that proof. Through the CLI: the cache's
//! hits and misses come from `--stats`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

mod common;

use common::jsonl::num_field;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("bmb-cache-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

/// What `bmb verify` reported: whether it succeeded, its stdout, and the
/// proof cache's (hits, misses) when it ran with one.
struct Run {
    ok: bool,
    output: String,
    cache: (usize, usize),
}

/// `bmb verify [--cache DIR] c.bmb` on `text`, written into a directory of
/// its own so the rows name `c.bmb`.
fn verify(text: &str, cache: Option<&Path>) -> Run {
    // Tests run in parallel: each run its own directory.
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let work = tmp(&format!("work{}", RUNS.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("c.bmb"), text).unwrap();
    let stats = work.join("stats.json");
    let mut cmd = Command::new(common::bmb());
    cmd.current_dir(&work).arg("verify");
    if let Some(c) = cache {
        cmd.arg("--cache").arg(c).arg("--stats").arg(&stats);
    }
    let out = cmd.arg("c.bmb").output().unwrap();
    let st = fs::read_to_string(&stats).unwrap_or_default();
    // With a cache the counts must come from `--stats`, or the assertions
    // on them would hold vacuously.
    assert!(
        cache.is_none() || st.contains("\"proof_cache_misses\":"),
        "no stats: {st:?}"
    );
    let n = |k: &str| num_field(&st, k).unwrap_or(0) as usize;
    let run = Run {
        ok: out.status.success(),
        output: String::from_utf8_lossy(&out.stdout).into_owned(),
        cache: (n("proof_cache_hits"), n("proof_cache_misses")),
    };
    let _ = fs::remove_dir_all(&work);
    run
}

/// Runs `bmb args..` in `dir` and returns (status, stdout).
fn bmb_in(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(common::bmb())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn cached_output_is_identical_and_warm_runs_skip_proved_obligations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests");
    let dir = tmp("corpus");
    for sub in ["verify/pass", "verify/fail", "run"] {
        let mut paths: Vec<PathBuf> = fs::read_dir(root.join(sub))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
            .collect();
        paths.sort();
        for p in paths {
            let f = fs::read_to_string(&p).unwrap();
            let plain = verify(&f, None);
            let cold = verify(&f, Some(&dir));
            let warm = verify(&f, Some(&dir));
            for (name, run) in [("cold", &cold), ("warm", &warm)] {
                assert_eq!(plain.output, run.output, "{} ({name})", p.display());
                assert_eq!(plain.ok, run.ok, "{} ({name})", p.display());
            }
            // Warm: only obligations that were not proved go to the solver.
            // With an escape (ADR-0029 §2) also those proved only with
            // trusted facts: they fail first, without them, and a failure
            // is not cached. One per `assumed` definition at least.
            let failed: usize = plain
                .output
                .lines()
                .filter(|l| l.contains("\"def\""))
                .map(|l| {
                    let i = l.find("\"failed\":").unwrap() + 9;
                    l[i..]
                        .split(|c: char| !c.is_ascii_digit())
                        .next()
                        .unwrap()
                        .parse::<usize>()
                        .unwrap()
                })
                .sum();
            assert_eq!(cold.cache.0 + cold.cache.1, warm.cache.0 + warm.cache.1);
            // A definition with escapes that fails has no `trust` key: it
            // too was asked without its trusted facts first.
            let trusted = |l: &str| {
                l.contains("\"trust\":\"assumed\"")
                    || (l.contains("\"status\":\"failed\"") && l.contains("\"escapes\":"))
            };
            let without_trust: usize = if plain.output.lines().any(trusted) {
                // Each obligation of such a definition at most.
                plain
                    .output
                    .lines()
                    .filter(|l| trusted(l))
                    .map(|l| {
                        let i = l.find("\"obligations\":").unwrap() + 14;
                        l[i..]
                            .split(|c: char| !c.is_ascii_digit())
                            .next()
                            .unwrap()
                            .parse::<usize>()
                            .unwrap()
                    })
                    .sum()
            } else {
                0
            };
            assert!(
                warm.cache.1 <= failed + without_trust,
                "{}: {:?} misses, {failed} failed",
                p.display(),
                warm.cache
            );
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

const BASE: &str = r#"
#[summary("u")]
mod u {
    spec fn small(x: i64) -> bool { x < 100 }

    #[effects(pure)]
    #[uses(small)]
    fn inc(x: i64) -> i64
        requires small(x),
    {
        x + 1
    }

    spec fn big(r: i64) -> bool { r > 0 }

    #[effects(pure)]
    #[uses(big)]
    fn one() -> (r: i64)
        ensures big(r),
    {
        1
    }

    #[effects(pure)]
    fn user() -> i64 {
        inc(one())
    }
}
"#;

#[test]
fn a_change_a_proof_read_invalidates_it() {
    let dir = tmp("invalidate");
    let first = verify(BASE, Some(&dir));
    assert!(
        !first.ok,
        "user cannot see small(one()): `small` is opaque to it"
    );
    // Reveal `small` and give `one` a stronger contract: `user` is proved.
    let strong = BASE
        .replace(
            "spec fn big(r: i64) -> bool { r > 0 }",
            "spec fn big(r: i64) -> bool { r > 0 && r < 10 }",
        )
        .replace(
            "    #[effects(pure)]\n    fn user()",
            "    #[effects(pure)]\n    #[uses(small, big)]\n    fn user()",
        );
    let proved = verify(&strong, Some(&dir));
    assert!(proved.ok, "{}", proved.output);
    // Weaken the revealed definition again: the cached proof of `user` must not
    // be reused, because the query text it was keyed on changed.
    let weak = strong.replace("r > 0 && r < 10", "r > 0");
    let again = verify(&weak, Some(&dir));
    assert!(!again.ok, "a stale proof was reused:\n{}", again.output);
    assert_eq!(again.output, verify(&weak, None).output);
    let _ = fs::remove_dir_all(&dir);
}

/// Field types reached through a type argument: `H { n: TY }` inside `W<H>`,
/// an enum and a `&mut` argument of generic callees.
const THROUGH_FIELD: &str = r#"#[summary("a proof that rests on a field's type reached through a type argument")]
mod k1 {
    struct H { n: TY }
    struct W<T> { w: T }
    enum E<T> { A(T), B }

    #[effects(pure)]
    fn mk() -> H {
        H { n: 7 }
    }

    #[effects(pure)]
    fn mkw() -> W<H> {
        W { w: H { n: 7 } }
    }

    #[effects(pure)]
    fn id<T>(x: T) -> (r: T)
        ensures r == x,
    {
        x
    }

    #[effects(pure)]
    fn any<T>(x: T, y: T, c: bool) -> T {
        if c { x } else { y }
    }

    #[effects(pure)]
    fn set<T>(x: &mut T, v: T) -> () {
        *x = v;
    }

    #[effects(pure)]
    fn direct() -> i64 {
        let k: H = mk();
        assert(k.n <= 255);
        0
    }

    #[effects(pure)]
    fn through_id() -> i64 {
        let k: H = id::<H>(mk());
        assert(k.n <= 255);
        0
    }

    #[effects(pure)]
    fn through_any(c: bool) -> i64 {
        let k: H = any::<H>(mk(), mk(), c);
        assert(k.n <= 255);
        0
    }

    #[effects(pure)]
    fn through_w(c: bool) -> i64 {
        let k: W<H> = any::<W<H>>(mkw(), mkw(), c);
        assert(k.w.n <= 255);
        0
    }

    #[effects(pure)]
    fn through_set() -> i64 {
        let mut k: W<H> = mkw();
        set::<W<H>>(&mut k, mkw());
        assert(k.w.n <= 255);
        0
    }

    #[effects(pure)]
    fn through_enum(c: bool) -> i64 {
        let k: E<H> = any::<E<H>>(E::A(mk()), E::B, c);
        match k {
            E::A(h) => {
                assert(h.n <= 255);
                0
            }
            E::B => 1,
        }
    }
}"#;

/// The contract of the `impl` a type argument selects: the predicate both
/// impls promise is `PRED`.
const THROUGH_IMPL: &str = r#"#[summary("a caller's proof rests on the contract of the impl its type argument selects")]
mod k2 {
    trait Area {
        #[effects(pure)]
        fn area(self: &Self) -> i64;

        #[effects(pure)]
        fn pick<U: Copy>(self: &Self, a: U, b: U) -> U;
    }

    struct Sq { s: i64 }

    struct Wrap<T: Copy> { inner: T, k: i64 }

    spec fn small(r: i64) -> bool { 0 <= r && r <= 100 }

    spec fn big(r: i64) -> bool { 0 <= r && r <= 1000 }

    impl Area for Sq {
        #[effects(pure)]
        fn area(self: &Sq) -> (r: i64)
            ensures PRED(r),
        {
            if self.s >= 0 && self.s <= 10 { self.s * self.s } else { 0 }
        }

        #[effects(pure)]
        fn pick<V: Copy>(self: &Sq, a: V, b: V) -> V {
            a
        }
    }

    impl<T: Copy + Area> Area for Wrap<T> {
        #[effects(pure)]
        fn area(self: &Wrap<T>) -> (r: i64)
            ensures PRED(r),
        {
            if self.k >= 0 && self.k <= 100 { self.k } else { 0 }
        }

        #[effects(pure)]
        fn pick<V: Copy>(self: &Wrap<T>, a: V, b: V) -> V {
            b
        }
    }

    #[effects(pure)]
    fn known(q: Sq) -> (r: i64)
        ensures small(r),
    {
        q.area()
    }

    #[effects(pure)]
    fn by_path(q: Sq) -> (r: i64)
        ensures small(r),
    {
        Area::area(&q)
    }

    #[effects(pure)]
    fn inner_of(w: Wrap<Sq>) -> i64 {
        let n: i64 = w.inner.area();
        assert(small(n));
        n
    }

    #[effects(pure)]
    fn generic_impl(w: Wrap<Sq>) -> i64 {
        let n: i64 = w.area();
        assert(small(n));
        n
    }

    #[effects(pure)]
    fn generic_impl_twice(w: Wrap<Wrap<Sq>>) -> i64 {
        let n: i64 = Area::area(&w);
        assert(small(n));
        n
    }
}"#;

/// The type argument of a generic callee in the caller's own text.
const THROUGH_TYPE_ARGUMENT: &str = r#"#[summary("two programs that differ only in the type argument given to generic callees")]
mod k3 {
    #[effects(pure)]
    fn any<T>(x: T, y: T, c: bool) -> T {
        if c { x } else { y }
    }

    #[effects(pure)]
    fn id<T>(x: T) -> (r: T)
        ensures r == x,
    {
        x
    }

    #[effects(pure)]
    fn through_any(c: bool) -> i64 {
        let k: TY = any::<TY>(200, 100, c);
        assert(k <= 255);
        0
    }

    #[effects(pure)]
    fn through_id() -> i64 {
        let k: TY = id::<TY>(200);
        assert(k == 200);
        0
    }
}"#;

/// A proof keyed on a definition's text must also be keyed on what it
/// reaches only through a type argument: a field type behind it, the
/// contract of the `impl` it selects, the argument itself. Each program
/// is proved into a cache, then changed in that one place and proved again
/// with the same cache: the stale proofs are not reused, and the output is
/// the uncached one.
#[test]
fn a_change_reached_through_a_type_argument_invalidates_the_proofs() {
    for (name, text, from, to, failed) in [
        ("field", THROUGH_FIELD, "TY", ("u8", "u16"), 6),
        ("impl", THROUGH_IMPL, "PRED", ("small", "big"), 5),
        ("targ", THROUGH_TYPE_ARGUMENT, "TY", ("u8", "u16"), 1),
    ] {
        let dir = tmp(&format!("targ-{name}"));
        let before = verify(&text.replace(from, to.0), Some(&dir));
        assert!(before.ok, "{name}: {}", before.output);
        let changed = text.replace(from, to.1);
        let after = verify(&changed, Some(&dir));
        assert_eq!(
            after.output.matches("\"status\":\"failed\"").count(),
            failed,
            "{name}: a stale proof was reused:\n{}",
            after.output
        );
        assert_eq!(after.output, verify(&changed, None).output, "{name}");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn foreign_or_damaged_cache_files_are_ignored() {
    let dir = tmp("foreign");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("proofs"), "not a cache\nsha256:00 1 1\n").unwrap();
    let out = verify(BASE, Some(&dir));
    assert_eq!(out.cache.0, 0);
    assert_eq!(out.output, verify(BASE, None).output);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn builds_and_maps_through_the_cache_match_the_uncached_ones() {
    let run = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/run");
    let dir = tmp("paths");
    let cache = dir.join("cache");
    let cache = cache.to_str().unwrap();
    fs::create_dir_all(&dir).unwrap();
    let ir = |args: &[&str], out: &str| {
        let ll = dir.join(out);
        let mut a = args.to_vec();
        a.extend(["search.bmb", "-o", ll.to_str().unwrap()]);
        let r = bmb_in(&run, &a);
        (r, fs::read_to_string(&ll).unwrap())
    };
    let plain = ir(&["emit-llvm"], "plain.ll");
    for k in 0..2 {
        let cached = ir(&["emit-llvm", "--cache", cache], &format!("cached{k}.ll"));
        assert_eq!(plain.0, cached.0);
        // Same proofs, same checks removed.
        assert_eq!(plain.1, cached.1);
    }
    assert_eq!(
        bmb_in(&run, &["query", "status", "--", "search.bmb"]),
        bmb_in(
            &run,
            &["query", "--cache", cache, "status", "--", "search.bmb"]
        )
    );
    let _ = fs::remove_dir_all(&dir);
}

/// `bmb query --cache DIR` and `bmb map --cache DIR` (the
/// benchmark harnesses judge through the session's cache) print the uncached bytes
/// and fill the cache, so a warm `verify` skips the solver.
#[test]
fn query_and_map_cli_take_the_cache() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests");
    let dir = tmp("cli");
    let src = root.join("run/search.bmb");
    let src = src.to_str().unwrap();
    let cache = dir.to_str().unwrap();
    let bmb = |args: &[&str]| {
        let out = std::process::Command::new(common::bmb())
            .args(args)
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    for _ in 0..2 {
        for q in [&["status"][..], &["surface", "alg::digit_sum"], &["units"]] {
            let plain: Vec<&str> = ["query"]
                .iter()
                .chain(q)
                .chain(&["--", src])
                .copied()
                .collect();
            let cached: Vec<&str> = ["query", "--cache", cache]
                .iter()
                .chain(q)
                .chain(&["--", src])
                .copied()
                .collect();
            let (a, b) = (bmb(&plain), bmb(&cached));
            assert_eq!(a, b, "{q:?}");
            assert!(
                a.1.contains("\"path\":") || a.1.contains("\"def\":"),
                "{}",
                a.1
            );
        }
        for level in ["L1", "all"] {
            assert_eq!(
                bmb(&["map", level, src]),
                bmb(&["map", "--cache", cache, level, src])
            );
        }
        assert_eq!(bmb(&["map", src]), bmb(&["map", "--cache", cache, src]));
    }
    assert!(dir.join("proofs").exists(), "the queries filled the cache");
    let _ = fs::remove_dir_all(&dir);
}
