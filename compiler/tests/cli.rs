//! Command-line behaviour that no other test covers.

use std::process::{Command, Stdio};

mod common;

/// Output into a closed pipe (`bmb codes | head -1` once `head` has exited)
/// ends quietly with status 141, as a process killed by SIGPIPE, instead of
/// panicking with a backtrace.
#[test]
fn a_closed_stdout_ends_quietly() {
    let bmb = common::bmb();
    for args in [&["codes"][..], &["codes", "--md"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(bmb)
            .args(args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(141), "{args:?}: {err}");
        assert!(err.is_empty(), "{args:?}: {err}");
    }
}

/// Output that cannot be written for another reason (`bmb codes >
/// /dev/full`) ends with one line on standard error and status 101, the
/// status of the panic Rust's `print!` would be, without a panic: the line
/// is the one the runtime of a built program writes (`tests/system.rs`),
/// libc's reason without Rust's ` (os error N)`. The same when the output
/// is that of the MCP server.
#[cfg(target_os = "linux")]
#[test]
fn an_unwritable_stdout_ends_with_one_line() {
    let bmb = common::bmb();
    let dir = std::env::temp_dir().join(format!("bmb-cli-full-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_str().unwrap();
    for (args, input) in [
        (&["codes"][..], ""),
        (&["codes", "--md"], ""),
        (&["dump", "runtime"], ""),
        (
            &["mcp", ws],
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
        ),
    ] {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let mut child = Command::new(bmb)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(full)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(101), "{args:?}: {err}");
        assert_eq!(
            err, "failed printing to stdout: No space left on device\n",
            "{args:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An unknown local name suggests the one visible local within edit
/// distance 2, as a replacement `bmb fix` can apply; two
/// equally near names suggest nothing.
#[test]
fn an_unknown_local_suggests_the_nearest_one() {
    let dir = std::env::temp_dir().join(format!("bmb-cli-near-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let check = |body: &str| {
        let f = dir.join("a.bmb");
        std::fs::write(
            &f,
            format!("#[summary(\"t\")]\nmod a {{\n    #[effects(pure)]\n    fn f(count: i64, other: i64) -> i64 {{\n        {body}\n    }}\n}}\n"),
        )
        .unwrap();
        let out = Command::new(common::bmb())
            .arg("check")
            .arg(&f)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let out = check("cuont");
    assert!(out.contains("\"code\":\"E0301\""), "{out}");
    assert!(
        out.contains("\"fix\":{\"message\":\"did you mean `count`?\",\"replacement\":\"count\"}"),
        "{out}"
    );
    let out = check("zzzzzz");
    assert!(
        out.contains("\"code\":\"E0301\"") && !out.contains("did you mean"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Data types in signatures, impl functions and type-qualified calls pass the
/// checker, are proved and compiled.
#[test]
fn data_types_in_signatures_prove_and_compile() {
    const SRC: &str = r#"#[summary("data types in signatures (ADR-0026)")]
mod geo {
    enum Shape { Dot, Square(i64), Rect(Point, Point) }

    struct Point { x: i64, y: i64 }

    impl Point {
        #[effects(pure)]
        fn origin_dist(self: &Point, other: &Point) -> i64 {
            0
        }

        #[effects(pure)]
        fn keep(self: Point) -> Point {
            self
        }
    }

    #[effects(pure)]
    fn pass(s: Shape, o: Option<i64>, r: Result<Point, Shape>) -> Option<i64> {
        o
    }

    #[effects(pure)]
    fn call(p: Point, q: &Point) -> i64 {
        Point::origin_dist(&p, q)
    }
}

#[summary("another unit names the types by full path")]
mod user {
    #[effects(pure)]
    fn far(p: geo::Point) -> geo::Point {
        geo::Point::keep(p)
    }
}
"#;
    let dir = std::env::temp_dir().join(format!("bmb-cli-types-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("t.bmb");
    std::fs::write(&f, SRC).unwrap();
    let bmb = common::bmb();
    let check = Command::new(bmb).arg("check").arg(&f).output().unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    assert!(
        check.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    let verify = Command::new(bmb).arg("verify").arg(&f).output().unwrap();
    let out = String::from_utf8_lossy(&verify.stdout);
    assert!(verify.status.success(), "{out}");
    // Code generation lowers them.
    let ll = dir.join("t.ll");
    let emit = Command::new(bmb)
        .arg("emit-llvm")
        .arg(&f)
        .arg("-o")
        .arg(&ll)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&emit.stdout);
    assert!(emit.status.success(), "{out}");
    assert!(
        std::fs::read_to_string(&ll)
            .unwrap()
            .contains("%\"geo::Point\" = type { i64, i64 }")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_spec_reaching_a_struct_result_proves() {
    // Integer signatures, and the revealed spec fn reaches one returning a
    // struct: one SMT function per field; before that this
    // was E0814 (and, earlier still, a solver error E0812).
    const SRC: &str = r#"#[summary("a spec reaching a struct result")]
mod p {
    struct Point { x: i64, y: i64 }

    spec fn mid(a: i64) -> Point { Point { x: a, y: a } }

    spec fn same(a: i64, b: i64) -> bool { mid(a).x == b }

    spec fn also(a: i64, b: i64) -> bool { same(a, b) }

    #[effects(pure)]
    #[uses(also, same, mid)]
    fn id(a: i64) -> (r: i64)
        ensures also(a, r),
    {
        a
    }
}
"#;
    let dir = std::env::temp_dir().join(format!("bmb-cli-spec-variants-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("t.bmb");
    std::fs::write(&f, SRC).unwrap();
    let bmb = common::bmb();
    let check = Command::new(bmb).arg("check").arg(&f).output().unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    let verify = Command::new(bmb).arg("verify").arg(&f).output().unwrap();
    let out = String::from_utf8_lossy(&verify.stdout);
    assert!(verify.status.success(), "{out}");
    assert!(!out.contains("E0812"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_values_fields_and_variants_check() {
    const SRC: &str = r#"#[summary("data type values (ADR-0026)")]
mod geo {
    enum Shape { Dot, Square(i64), Rect(Point, Point) }

    struct Point { x: i64, y: i64 }

    spec fn same(a: Point, b: Point) -> bool { a == b && a.x == b.x }

    #[effects(pure)]
    fn make(x: i64) -> Point {
        Point { x: x, y: 0 }
    }

    #[effects(pure)]
    fn sum(p: &Point) -> i64 {
        p.x + p.y
    }

    #[effects(pure)]
    fn shapes(p: Point, q: Point) -> Shape {
        let d: Shape = Shape::Dot;
        let s: Shape = Shape::Square(p.x);
        Shape::Rect(p, q)
    }

    #[effects(pure)]
    fn first(a: i64) -> Option<i64> {
        let n: Option<i64> = None;
        Some(a)
    }

    #[effects(pure)]
    fn checked(a: i64) -> Result<Point, Shape> {
        let e: Result<Point, Shape> = Err(Shape::Dot);
        Ok(Point { x: a, y: a })
    }

    #[effects(pure)]
    fn shift(p: &mut Point, d: i64) -> () {
        p.x = d;
        p.y = d;
    }

    #[effects(pure)]
    fn local() -> i64 {
        let mut p: Point = make(1);
        p.y = 2;
        p.y
    }

    spec fn is_some(o: Option<i64>) -> bool { match o { None => false, Some(_) => true } }

    #[effects(pure)]
    fn area(s: &Shape) -> i64 {
        match *s {
            Shape::Dot => 0,
            Shape::Square(n) => n,
            Shape::Rect(a, b) => {
                let w: i64 = b.x;
                w
            }
        }
    }

    #[effects(pure)]
    fn literal_first(o: Option<u64>) -> bool {
        match o {
            None => 0,
            Some(v) => v,
        } == 3
    }

    #[effects(io)]
    fn report(r: Result<i64, Shape>) -> () {
        match r {
            Ok(v) => print_i64(v),
            Err(e) => {
                match e {
                    Shape::Dot => print_i64(0),
                    Shape::Square(_) => print_i64(1),
                    Shape::Rect(_, _) => print_i64(2),
                }
            }
        }
        print_i64(9);
    }
}
"#;
    let dir = std::env::temp_dir().join(format!("bmb-cli-values-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("t.bmb");
    std::fs::write(&f, SRC).unwrap();
    let check = Command::new(common::bmb())
        .arg("check")
        .arg(&f)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    assert!(
        check.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `verify --def` proves only the named definitions (ADR-0065
/// §4: the overlapping reads of two edits, re-proved in their merge). Each
/// named definition gets the status line of a whole-program run, with and
/// without the caches; the exit code follows the named ones alone; a name
/// that is not a definition is a usage error.
#[test]
fn verify_def_proves_only_the_named_definitions() {
    let dir = std::env::temp_dir().join(format!("bmb-cli-def-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("a.bmb");
    std::fs::write(
        &f,
        "#[summary(\"t\")]\nmod a {\n    spec fn small(x: i64) -> bool { x < 100 }\n\n    spec fn tiny(x: i64) -> bool { x < 10 }\n\n    spec fn above(r: i64, x: i64) -> bool { r > x }\n\n    #[effects(pure)]\n    #[uses(small, above)]\n    fn inc(x: i64) -> (r: i64)\n        requires small(x),\n        ensures above(r, x),\n    {\n        x + 1\n    }\n\n    #[effects(pure)]\n    #[uses(small, tiny)]\n    fn good(x: i64) -> i64\n        requires tiny(x),\n    {\n        inc(x)\n    }\n\n    #[effects(pure)]\n    fn bad(x: i64) -> i64 {\n        inc(x)\n    }\n}\n",
    )
    .unwrap();
    let f = f.to_str().unwrap();
    let cache = dir.join("cache");
    let cache = cache.to_str().unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(common::bmb())
            .arg("verify")
            .args(args)
            .arg(f)
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let rows: Vec<String> = text
            .lines()
            .filter(|l| l.starts_with("{\"def\":"))
            .map(String::from)
            .collect();
        (out.status.code(), rows, text)
    };
    let (code, all, text) = run(&[]);
    assert_eq!(code, Some(1), "{text}");
    let row = |d: &str| {
        all.iter()
            .find(|l| l.contains(&format!("\"{d}\"")))
            .unwrap()
    };
    for pre in [&[][..], &["--cache", cache], &["--cache", cache]] {
        let (code, rows, text) = run(&[pre, &["--def", "a::good", "--def", "a::inc"]].concat());
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(
            rows,
            vec![row("a::good").clone(), row("a::inc").clone()],
            "{text}"
        );
        let (code, rows, text) = run(&[pre, &["--def", "a::bad"]].concat());
        assert_eq!(code, Some(1), "{text}");
        assert_eq!(rows, vec![row("a::bad").clone()], "{text}");
        assert!(text.contains("\"code\":\"E0801\""), "{text}");
    }
    let (code, rows, _) = run(&["--def", "a::nope"]);
    assert_eq!((code, rows.len()), (Some(2), 0));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `bmb lint --select` runs only the listed checks, each reporting what it
/// reports in a full run, and the summary gives what the two
/// satisfiability checks cost: W0901's and W0905's `rlimit`
/// and undecided count, the same in both runs, `null` for a check that did
/// not run. `health.py` reads them (V11, V12).
#[test]
fn lint_select_runs_only_the_listed_checks_and_reports_their_cost() {
    const SRC: &str = r#"#[summary("selected lint checks")]
mod s {
    spec fn pos(x: i64) -> bool { x > 0 }

    spec fn neg(x: i64) -> bool { x < 0 }

    spec fn small(x: i64) -> bool { x < 100 }

    spec fn cubes(x: i64, y: i64, z: i64) -> bool { x * x * x + y * y * y + z * z * z == 42 }

    // `pos` and `neg` cannot hold together (W0901).
    #[effects(pure)]
    #[uses(pos, neg)]
    fn never(x: i64) -> i64
        requires pos(x), neg(x),
    {
        x
    }

    // `pos` is not needed (W0902).
    #[effects(pure)]
    #[uses(small)]
    fn inc(x: i64) -> i64
        requires small(x), pos(x),
    {
        x + 1
    }

    // The solver decides neither the clauses nor the end of the body
    // (nonlinear integer arithmetic; a recursive definition was the case
    // until the checks wrote it as a recursive function, ADR-0133).
    #[effects(pure)]
    #[uses(cubes)]
    fn total(x: i64, y: i64, z: i64) -> i64
        requires cubes(x, y, z),
    {
        x
    }
}
"#;
    let dir = std::env::temp_dir().join(format!("bmb-cli-select-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("s.bmb");
    std::fs::write(&f, SRC).unwrap();
    let lint = |select: &[&str]| {
        let out = Command::new(common::bmb())
            .arg("lint")
            .args(select)
            .arg(&f)
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    // A summary field's text.
    let field = |text: &str, key: &str| -> String {
        let line = text.lines().last().unwrap();
        let at = line.find(&format!("\"{key}\":")).expect(line) + key.len() + 3;
        line[at..].split([',', '}']).next().unwrap().to_string()
    };
    let costs = [
        "pre_rlimit",
        "pre_undecided",
        "reach_rlimit",
        "reach_undecided",
    ];
    let (code, full) = lint(&[]);
    assert_eq!(code, Some(0), "{full}");
    let (code, sel) = lint(&["--select", "W0901,W0905"]);
    assert_eq!(code, Some(0), "{sel}");
    let kept: Vec<&str> = full
        .lines()
        .filter(|l| l.contains("\"code\":\"W0901\"") || l.contains("\"code\":\"W0905\""))
        .collect();
    assert_eq!(kept.len(), 1, "{full}");
    assert_eq!(
        sel.lines()
            .filter(|l| l.contains("\"code\""))
            .collect::<Vec<_>>(),
        kept
    );
    assert!(full.contains("\"code\":\"W0902\""), "{full}");
    for key in costs {
        assert_eq!(field(&full, key), field(&sel, key), "{key}");
    }
    // `total`'s clauses and the end of its body are undecided; every
    // query counts, the probes too.
    assert_eq!(field(&sel, "pre_undecided"), "1", "{sel}");
    assert_eq!(field(&sel, "reach_undecided"), "1", "{sel}");
    // The precondition check's full query ends at the advisory `rlimit`
    // (ADR-0131), not at the gate's.
    let pinned = |key: &str| -> u64 {
        let env = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/toolchain.env");
        let text = std::fs::read_to_string(env).unwrap();
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")));
        line.unwrap().parse().unwrap()
    };
    let rlimit: u64 = field(&sel, "pre_rlimit").parse().unwrap();
    assert!(rlimit > pinned("Z3_ADVISORY_RLIMIT"), "{sel}");
    assert!(rlimit < pinned("Z3_RLIMIT"), "{sel}");
    let rlimit: u64 = field(&sel, "reach_rlimit").parse().unwrap();
    assert!(rlimit > 1_000_000, "{sel}");
    assert_eq!(field(&sel, "verifications"), "0");
    assert_eq!(field(&sel, "mutants"), "0");
    // W0902 skips W0901's functions, so the precondition check runs for it.
    let (_, w0902) = lint(&["--select", "W0902"]);
    assert_eq!(w0902.matches("\"code\":\"W0902\"").count(), 2, "{w0902}");
    assert!(!w0902.contains("W0901"), "{w0902}");
    assert_eq!(field(&w0902, "pre_rlimit"), field(&full, "pre_rlimit"));
    assert_eq!(field(&w0902, "reach_rlimit"), "null");
    let (_, syntactic) = lint(&["--select", "W0906,W0907"]);
    for key in costs {
        assert_eq!(field(&syntactic, key), "null", "{syntactic}");
    }
    let (code, unknown) = lint(&["--select", "W0901,W0999"]);
    assert_eq!(code, Some(2), "{unknown}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The ground-instance retry at the probe's share is a
/// stage of the emitted script, and a proof from the proof cache prints the
/// same script and status as the run that stored it.
#[test]
fn an_early_retry_prints_the_same_script_from_the_proof_cache() {
    let dir = std::env::temp_dir().join(format!("bmb-cli-early-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tests/verify/pass/const_division.bmb"
    );
    let run = |smt: &str| {
        let out = Command::new(common::bmb())
            .args(["verify", "--emit-smt"])
            .arg(dir.join(smt))
            .arg("--cache")
            .arg(dir.join("cache"))
            .arg(file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let script =
            std::fs::read_to_string(dir.join(smt).join("const_division.implies.smt2")).unwrap();
        (String::from_utf8_lossy(&out.stdout).into_owned(), script)
    };
    let cold = run("cold");
    assert!(
        cold.1
            .contains("with ground instances at the probe's share"),
        "{}",
        cold.1
    );
    let stored = std::fs::read_to_string(dir.join("cache").join("proofs")).unwrap();
    // The stage bits: the early retry ran; here the retry after the full
    // query ran too (the full query stopped at its share, the retry did not
    // decide, and the full query proved under the whole limit).
    assert!(stored.lines().any(|l| l.ends_with(" 3")), "{stored}");
    assert!(
        cold.1
            .contains("; retry of obligation 0 with ground instances\n")
            || cold.1.contains("with ground instances\n(reset)"),
        "{}",
        cold.1
    );
    let warm = run("warm");
    assert_eq!(cold, warm);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `bmb dump smt-queries` writes, with no solver, what `bmb verify
/// --emit-smt` writes of each definition before the solver's first answer:
/// over the passing proof corpus, the script and the legend of every
/// definition are the same bytes when no retry ran (the ground-instance
/// retries follow an answer, and their queries come after), and the script
/// with the retries' queries left out otherwise. A program with escapes is
/// left out: its trusted pass follows the answers of the first.
#[test]
fn the_query_dump_is_what_emit_smt_writes_before_the_first_answer() {
    let bmb = common::bmb();
    let dir = std::env::temp_dir().join(format!("bmb-cli-queries-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let corpus = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/verify/pass");
    let mut files: Vec<_> = std::fs::read_dir(corpus)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
        .collect();
    files.sort();
    // The queries of a script that are sent before any answer: not a
    // retry, nor the whole query asked where a narrowed one had a model
    // (ADR-0191).
    let later = |line: &str| {
        line.starts_with("; retry of obligation ")
            || line.starts_with("; whole query of obligation ")
    };
    let first = |script: &str| -> String {
        let mut out = String::new();
        let mut keep = true;
        for line in script.split_inclusive('\n') {
            if line.starts_with("; ") && script.contains(&format!("{line}(reset)\n")) {
                keep = !later(line);
            }
            if keep {
                out.push_str(line);
            }
        }
        out
    };
    let (mut same, mut retried) = (0, 0);
    for file in &files {
        let out = Command::new(bmb)
            .args(["verify", "--emit-smt"])
            .arg(&dir)
            .arg(file)
            .output()
            .unwrap();
        let rows = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{file:?}: {rows}");
        if rows.contains("\"trust\":") {
            continue;
        }
        let dump = Command::new(bmb)
            .args(["dump", "smt-queries"])
            .arg(file)
            .output()
            .unwrap();
        assert!(dump.status.success(), "{file:?}");
        let dump = String::from_utf8_lossy(&dump.stdout).into_owned();
        for row in dump.lines().filter(|l| l.starts_with("{\"queries\":")) {
            let row = common::json::parse(row).unwrap();
            let field = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap().to_string();
            let def = field("queries");
            let path = dir.join(format!("{}.smt2", def.replace("::", ".")));
            let script = std::fs::read_to_string(&path).unwrap();
            let legend = std::fs::read_to_string(path.with_extension("smt2.legend")).unwrap();
            if script.lines().any(later) {
                assert_eq!(field("script"), first(&script), "{def} of {file:?}");
                retried += 1;
            } else {
                assert_eq!(field("script"), script, "{def} of {file:?}");
                assert_eq!(field("legend"), legend, "{def} of {file:?}");
                same += 1;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    // Both kinds are there: the comparison is not empty.
    assert!(same >= 300 && retried >= 1, "{same} {retried}");
}
