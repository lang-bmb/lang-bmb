//! Code generation: built programs print what they
//! should, and runtime checks exist exactly where proofs are missing.

mod common;

use common::cli;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/run")
}

fn src(name: &str, text: &str) -> Vec<(String, String)> {
    vec![(name.to_string(), text.to_string())]
}

/// `bmb emit-llvm` on `files`.
fn emit(files: &[(String, String)]) -> cli::Emitted {
    cli::emit(files, false)
}

#[test]
fn run_corpus_prints_expected_output() {
    let dir = std::env::temp_dir().join(format!("bmb-run-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut files: Vec<PathBuf> = fs::read_dir(root())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    for p in files {
        let out = emit(&src("run.bmb", &fs::read_to_string(&p).unwrap()));
        assert!(
            out.ok,
            "{} must be fully proved:\n{}",
            p.display(),
            out.output
        );
        assert_eq!(out.checks, 0, "{}", p.display());
        let exe = dir.join(p.file_stem().unwrap());
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        assert!(
            run.status.success(),
            "{} exited with {}",
            p.display(),
            run.status
        );
        let expected = fs::read_to_string(p.with_extension("out")).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "{}",
            p.display()
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Every run program that owns heap memory (`Vec`, `Box`) frees each
/// allocation exactly once and touches no freed memory (ADR-0047 §4): built at -O0 (optimization may delete an allocation
/// that does not escape, and with it a missing free) and run under
/// valgrind memcheck, or AddressSanitizer where valgrind is missing.
#[test]
fn run_corpus_frees_every_allocation_once() {
    let dir = std::env::temp_dir().join(format!("bmb-free-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let ok = |c: &mut Command| c.output().is_ok_and(|o| o.status.success());
    let valgrind = ok(Command::new("valgrind").arg("--version"));
    let mut files: Vec<PathBuf> = fs::read_dir(root())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
        .collect();
    files.sort();
    let mut checked = 0;
    for p in files {
        let text = fs::read_to_string(&p).unwrap();
        if !text.contains("Box<") && !text.contains("Vec<") {
            continue;
        }
        let out = emit(&src("run.bmb", &text));
        let ll = dir.join(p.file_stem().unwrap()).with_extension("ll");
        fs::write(&ll, out.ir.unwrap()).unwrap();
        let exe = dir.join(p.file_stem().unwrap());
        let mut cc = Command::new("clang");
        cc.args(["-O0", "-Wno-override-module"]);
        if !valgrind {
            cc.arg("-fsanitize=address");
        }
        let built = cc.arg("-o").arg(&exe).arg(&ll).output().unwrap();
        assert!(
            built.status.success(),
            "{}: {}",
            p.display(),
            String::from_utf8_lossy(&built.stderr)
        );
        let run = if valgrind {
            Command::new("valgrind")
                .args([
                    "-q",
                    "--leak-check=full",
                    "--show-leak-kinds=definite,indirect,possible",
                    "--errors-for-leak-kinds=definite,indirect,possible",
                    "--error-exitcode=99",
                ])
                .arg(&exe)
                .output()
                .unwrap()
        } else {
            Command::new(&exe)
                .env("ASAN_OPTIONS", "detect_leaks=1:exitcode=99")
                .output()
                .unwrap()
        };
        assert!(
            run.status.success(),
            "{} reports a memory error:\n{}",
            p.display(),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            fs::read_to_string(p.with_extension("out")).unwrap(),
            "{}",
            p.display()
        );
        checked += 1;
    }
    assert!(checked > 0);
    let _ = fs::remove_dir_all(&dir);
}

const PROVED: &str = r#"
#[summary("index proved in range")]
mod m {
    spec fn idx_ok(a: &[i64], i: usize) -> bool { i < a.len() }

    #[effects(pure)]
    #[uses(idx_ok)]
    fn get(a: &[i64], i: usize) -> i64
        requires idx_ok(a, i),
    {
        a[i]
    }

    #[effects(pure)]
    fn inc(x: u64) -> u64 { x.wrapping_add(1) }
}
"#;

#[test]
fn proved_index_has_no_check_and_unproved_keeps_one() {
    let proved = emit(&src("p.bmb", PROVED));
    assert!(proved.ok, "{}", proved.output);
    let ir = proved.ir.unwrap();
    assert_eq!(proved.checks, 0);
    assert!(!ir.contains("unproved"));
    let gep = ir
        .lines()
        .find(|l| l.contains("getelementptr inbounds i64, ptr %\"a.ptr\""))
        .expect("indexing emitted");
    assert!(gep.ends_with("; proved E0805"), "{gep}");

    // The same function without its precondition: the proof fails, the check stays.
    let unproved_src = PROVED.replace("        requires idx_ok(a, i),\n", "");
    let unproved = emit(&src("u.bmb", &unproved_src));
    assert!(!unproved.ok);
    let ir = unproved.ir.unwrap();
    assert_eq!(unproved.checks, 1);
    assert!(
        ir.contains("; unproved: index may be out of bounds"),
        "{ir}"
    );
    assert!(ir.contains("call void @bmb_trap()"));
}

#[test]
fn a_bool_read_from_memory_is_said_to_be_0_or_1() {
    let text = r#"#[summary("Reads of bool: an element, and a field")]
mod p {
    struct S { b: bool, n: u64 }

    #[effects(pure)]
    fn element(a: &[bool], i: usize) -> bool
        requires i < a.len(),
    { a[i] }

    #[effects(pure)]
    fn byte(a: &[u8], i: usize) -> u8
        requires i < a.len(),
    { a[i] }

    #[effects(pure)]
    fn field(s: &S) -> bool { s.b }
}
"#;
    let ir = emit(&src("p.bmb", text)).ir.unwrap();
    let loads = |f: &str| -> Vec<String> {
        let body = ir.split(f).nth(1).unwrap().split("\n}").next().unwrap();
        let load = body.lines().filter(|l| l.contains("= load i8"));
        load.map(str::to_string).collect()
    };
    for (f, ranged) in [("p::element", true), ("p::byte", false), ("p::field", true)] {
        let l = loads(&format!("@\"{f}\""));
        assert_eq!(l.len(), 1, "{f}: {ir}");
        assert_eq!(l[0].ends_with(", !range !{i8 0, i8 2}"), ranged, "{}", l[0]);
    }
}

#[test]
fn output_before_a_trap_reaches_stdout() {
    // Rust's `stdout` is line-buffered, so the lines printed before a panic
    // reach a pipe; the trap flushes first to do the same.
    let dir = std::env::temp_dir().join(format!("bmb-flush-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let text = "#[summary(\"trap\")]\nmod m {\n    #[effects(pure)]\n    fn get(a: &[i64], i: usize) -> i64 {\n        a[i]\n    }\n\n    #[effects(io)]\n    fn main() -> () {\n        let a: [i64; 3] = [1, 2, 3];\n        print_i64(7);\n        print_bytes(b\"partial\");\n        print_i64(get(&a, 3));\n    }\n}\n";
    let out = emit(&src("t.bmb", text));
    assert!(!out.ok);
    let exe = dir.join("t");
    cli::build(&out.ir.unwrap(), &exe).unwrap();
    let run = Command::new(&exe).output().unwrap();
    assert!(!run.status.success(), "index 3 must trap");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "7\npartial");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_unproved_index_traps_exactly_from_the_length() {
    // `get` has no precondition: its bounds check stays. Index 2 of three
    // elements reads; index 3 (the length) must trap.
    let dir = std::env::temp_dir().join(format!("bmb-trap-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for (i, want) in [(2, Some("3\n")), (3, None)] {
        let text = format!(
            "#[summary(\"trap\")]\nmod m {{\n    #[effects(pure)]\n    fn get(a: &[i64], i: usize) -> i64 {{\n        a[i]\n    }}\n\n    #[effects(io)]\n    fn main() -> () {{\n        let a: [i64; 3] = [1, 2, 3];\n        print_i64(get(&a, {i}));\n    }}\n}}\n"
        );
        let out = emit(&src("t.bmb", &text));
        assert!(!out.ok);
        let exe = dir.join(format!("t{i}"));
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        match want {
            Some(o) => {
                assert!(run.status.success(), "index {i}: {}", run.status);
                assert_eq!(String::from_utf8_lossy(&run.stdout), o);
            }
            None => {
                assert!(!run.status.success(), "index {i} must trap");
                assert!(run.stdout.is_empty());
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_unproved_conversion_traps_exactly_outside_the_range() {
    // No precondition: the range checks of ADR-0028 §1 stay. Each pair is
    // the last value in range and the first one outside it.
    let dir = std::env::temp_dir().join(format!("bmb-conv-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let cases = [
        ("u64", "i64", "0", Some("0\n")),
        ("u64", "i64", "-1", None),
        (
            "i64",
            "u64",
            "9223372036854775807",
            Some("9223372036854775807\n"),
        ),
        ("i64", "u64", "9223372036854775808", None),
    ];
    for (k, (to, from, v, want)) in cases.into_iter().enumerate() {
        let print = if to == "u64" {
            "print_u64"
        } else {
            "print_i64"
        };
        let text = format!(
            "#[summary(\"trap\")]\nmod m {{\n    #[effects(pure)]\n    fn conv(x: {from}) -> {to} {{\n        {to}::try_from(x).unwrap()\n    }}\n\n    #[effects(io)]\n    fn main() -> () {{\n        {print}(conv({v}));\n    }}\n}}\n"
        );
        let out = emit(&src("t.bmb", &text));
        assert!(!out.ok);
        let exe = dir.join(format!("c{k}"));
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        match want {
            Some(o) => {
                assert!(run.status.success(), "{from} {v} -> {to}: {}", run.status);
                assert_eq!(String::from_utf8_lossy(&run.stdout), o);
            }
            None => {
                assert!(!run.status.success(), "{from} {v} -> {to} must trap");
                assert!(run.stdout.is_empty());
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// An unproved shift amount is checked against the width (ADR-0048 §2, as
/// Rust's debug build panics): the last amount below it shifts, the width
/// and a negative amount trap. A literal amount below the
/// width needs no check.
#[test]
fn an_unproved_shift_traps_exactly_from_the_width() {
    let dir = std::env::temp_dir().join(format!("bmb-shift-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let cases = [
        ("u8", "u32", "<<", "1", "7", Some("128\n")),
        ("u8", "u32", "<<", "1", "8", None),
        ("i32", "i64", ">>", "-8", "31", Some("-1\n")),
        ("i32", "i64", ">>", "-8", "32", None),
        ("i32", "i64", ">>", "-8", "-1", None),
        (
            "u64",
            "usize",
            "<<",
            "3",
            "63",
            Some("9223372036854775808\n"),
        ),
        ("u64", "usize", "<<", "3", "64", None),
    ];
    for (k, (t, a, op, x, s, want)) in cases.into_iter().enumerate() {
        let print = if t.starts_with('u') {
            "print_u64(u64::try_from(sh(x, s)).unwrap())"
        } else {
            "print_i64(i64::try_from(sh(x, s)).unwrap())"
        };
        let text = format!(
            "#[summary(\"trap\")]\nmod m {{\n    #[effects(pure)]\n    fn sh(x: {t}, s: {a}) -> {t} {{\n        x {op} s\n    }}\n\n    #[effects(io)]\n    fn main() -> () {{\n        let x: {t} = {x};\n        let s: {a} = {s};\n        {print};\n    }}\n}}\n"
        );
        let out = emit(&src("t.bmb", &text));
        assert!(!out.ok);
        let exe = dir.join(format!("s{k}"));
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        match want {
            Some(o) => {
                assert!(run.status.success(), "{x} {op} {s} on {t}: {}", run.status);
                assert_eq!(String::from_utf8_lossy(&run.stdout), o);
            }
            None => {
                assert!(!run.status.success(), "{x} {op} {s} on {t} must trap");
                assert!(run.stdout.is_empty());
            }
        }
    }
    let text = "#[summary(\"lit\")]\nmod m {\n    #[effects(pure)]\n    fn f(x: u16) -> u16 {\n        (x << 3) | (x >> 15)\n    }\n}\n";
    let out = emit(&src("t.bmb", text));
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.checks, 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn proved_arithmetic_carries_no_wrap_flags() {
    let text = r#"
#[summary("arithmetic")]
mod m {
    spec fn small(x: i64) -> bool { x < 100 && x > -100 }

    #[effects(pure)]
    #[uses(small)]
    fn f(x: i64) -> i64
        requires small(x),
    {
        x * 3 + 1
    }

    #[effects(pure)]
    fn g(x: i64) -> i64 { x + 1 }
}
"#;
    let out = emit(&src("a.bmb", text));
    let ir = out.ir.unwrap();
    let f = &ir[ir.find("@\"m::f\"").unwrap()..ir.find("@\"m::g\"").unwrap()];
    assert!(
        f.contains("mul nsw i64") && f.contains("add nsw i64"),
        "{f}"
    );
    let g = &ir[ir.find("@\"m::g\"").unwrap()..];
    assert!(g.contains("@llvm.sadd.with.overflow.i64"), "{g}");
    assert_eq!(out.checks, 1);
}

/// A narrow product is computed in 64 bits before its range check: the
/// flag must hold for every operand pair, or the check reads a poison
/// value. `u32` products reach `(2^32 - 1)^2 > i64::MAX`.
#[test]
fn narrow_products_claim_only_what_holds() {
    let text = r#"
#[summary("product")]
mod m {
    #[effects(pure)]
    fn a(x: u32, y: u32) -> u32 { x * y }

    #[effects(pure)]
    fn b(x: i32, y: i32) -> i32 { x * y }

    #[effects(pure)]
    fn c(x: u16, y: u16) -> u16 { x * y }
}
"#;
    let ir = emit(&src("p.bmb", text)).ir.unwrap();
    let body = |f: &str, next: Option<&str>| {
        let s = ir.find(&format!("@\"m::{f}\"(")).unwrap();
        let e = next.map_or(ir.len(), |n| ir.find(&format!("@\"m::{n}\"(")).unwrap());
        ir[s..e].to_string()
    };
    let (a, b, c) = (body("a", Some("b")), body("b", Some("c")), body("c", None));
    assert!(a.contains("mul nuw i64") && !a.contains("mul nsw"), "{a}");
    assert!(b.contains("mul nsw i64"), "{b}");
    assert!(c.contains("mul nuw i64"), "{c}");
}

#[test]
fn mut_slices_are_noalias_and_shared_ones_readonly() {
    let text = r#"
#[summary("aliases")]
mod m {
    #[effects(pure)]
    fn f(a: &mut [i64], b: &[i64]) -> () {}
}
"#;
    let ir = emit(&src("n.bmb", text)).ir.unwrap();
    assert!(ir.contains("ptr noalias %\"a.ptr\""), "{ir}");
    assert!(ir.contains("ptr readonly %\"b.ptr\""), "{ir}");
    assert!(
        !ir.contains("llvm.assume"),
        "assumes must come only from proofs"
    );
}

#[test]
fn bool_arrays_are_bytes_in_memory() {
    // `i1` in memory blocks LLVM's fill and vectorization idioms.
    let text = r#"
#[summary("bool array")]
mod m {
    #[effects(pure)]
    fn set_all(a: &mut [bool]) -> () {
        let mut i: usize = 0;
        while i < a.len()
            invariant i <= a.len(),
            decreases a.len() - i,
        {
            a[i] = !a[i];
            i = i + 1;
        }
    }
}
"#;
    let ir = emit(&src("b.bmb", text)).ir.unwrap();
    let body = &ir[ir.find("@\"m::set_all\"").unwrap()..];
    assert!(!body.contains("store i1 "), "{body}");
    assert!(
        ir.contains("getelementptr inbounds i8, ptr %\"a.ptr\""),
        "{ir}"
    );
    assert!(ir.contains("zext i1") && ir.contains("trunc i8"), "{ir}");
    assert!(
        body.contains("load i8, ptr") && body.contains(", align 1"),
        "{body}"
    );
}

#[test]
fn word_elements_are_eight_byte_aligned() {
    let ir = emit(&src("p.bmb", PROVED)).ir.unwrap();
    let body = &ir[ir.find("@\"m::get\"").unwrap()..];
    assert!(
        body.lines()
            .any(|l| l.contains("load i64") && l.ends_with("align 8")),
        "{body}"
    );
}

#[test]
fn proofs_resting_on_failed_ones_keep_their_checks() {
    // `caller` proves its index in bounds only through `pick`'s `ensures`,
    // which `pick` itself fails to prove: the check must stay.
    let text = r#"
#[summary("partial proof")]
mod m {
    spec fn below(r: usize, n: usize) -> bool { r < n }

    spec fn nonempty(a: &[i64]) -> bool { a.len() > 0 }

    #[effects(pure)]
    #[uses(below)]
    fn pick(n: usize) -> (r: usize)
        ensures below(r, n),
    {
        n
    }

    #[effects(pure)]
    #[uses(below, nonempty)]
    fn caller(a: &[i64]) -> i64
        requires nonempty(a),
    {
        a[pick(a.len())]
    }

    #[effects(pure)]
    #[uses(nonempty)]
    fn unrelated(a: &[i64]) -> i64
        requires nonempty(a),
    {
        a[0]
    }
}
"#;
    let out = emit(&src("p.bmb", text));
    assert!(!out.ok);
    let ir = out.ir.unwrap();
    let body = |name: &str| -> String {
        let start = ir.find(&format!("@\"m::{name}\"(")).unwrap();
        let rest = &ir[start..];
        rest[..rest.find("\n}").unwrap()].to_string()
    };
    assert!(
        body("caller").contains("; unproved: index may be out of bounds"),
        "{ir}"
    );
    assert!(!body("unrelated").contains("unproved"), "{ir}");
}

#[test]
fn only_the_entry_point_is_external() {
    // Closed world: LLVM may inline and drop every function.
    let text = r#"
#[summary("linking")]
mod m {
    #[effects(pure)]
    fn unused(x: i64) -> i64 { x }

    #[effects(pure)]
    fn one() -> i64 { 1 }

    #[effects(io)]
    fn main() -> () {
        print_i64(one());
    }
}
"#;
    let out = emit(&src("l.bmb", text));
    let ir = out.ir.unwrap();
    let defines: Vec<&str> = ir.lines().filter(|l| l.starts_with("define ")).collect();
    // The runtime's print_i64, print_u64, print_bytes, the closed-stdout
    // check and flush and trap; the unit's main, one and unused;
    // and the entry point.
    assert_eq!(defines.len(), 10, "{ir}");
    for d in &defines {
        assert!(
            d.starts_with("define internal ") || d.starts_with("define i32 @main()"),
            "{d}"
        );
    }
    assert_eq!(
        defines.iter().filter(|d| !d.contains(" internal ")).count(),
        1
    );
    for f in [
        "@\"m::unused\"",
        "@\"m::one\"",
        "@\"m::main\"",
        "@bmb_print_i64",
    ] {
        assert!(
            defines
                .iter()
                .any(|d| d.starts_with("define internal ") && d.contains(f)),
            "{f}: {ir}"
        );
    }
    // The built program still runs.
    let dir = std::env::temp_dir().join(format!("bmb-link-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("l");
    cli::build(&ir, &exe).unwrap();
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "1\n");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_push_has_no_length_check_and_a_capacity_keeps_its_own() {
    // ADR-0124: a `push` carries no length obligation (the growth ends the
    // program when the new size does not fit), so no check either way.
    // `Vec::with_capacity(n)` keeps E0816 like every obligation (ADR-0031 §4): proved for the literal, checked for the parameter.
    let text = "#[summary(\"g\")]\nmod m {\n    #[effects(alloc)]\n    fn grow(v: &mut Vec<i64>) -> () {\n        v.push(2);\n    }\n\n    #[effects(alloc)]\n    fn n() -> usize {\n        let mut v: Vec<i64> = Vec::with_capacity(8);\n        v.push(1);\n        v.len()\n    }\n\n    #[effects(alloc)]\n    fn sized(k: usize) -> usize {\n        let v: Vec<i64> = Vec::with_capacity(k);\n        v.len()\n    }\n}\n";
    let out = emit(&src("g.bmb", text));
    let ir = out.ir.unwrap();
    assert!(!ir.contains("`push` may exceed"), "{ir}");
    assert_eq!(ir.matches("; proved E0816").count(), 1, "{ir}");
    assert_eq!(
        ir.matches("unproved: the capacity may exceed").count(),
        1,
        "{ir}"
    );
}

#[test]
fn an_unproved_vec_index_traps_exactly_from_the_length() {
    // As for slices: index 2 of three elements reads, 3 traps.
    let dir = std::env::temp_dir().join(format!("bmb-vtrap-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for (i, want) in [(2, Some("3\n")), (3, None)] {
        let text = format!(
            "#[summary(\"trap\")]\nmod m {{\n    #[effects(pure)]\n    fn get(v: &Vec<i64>, i: usize) -> i64 {{\n        v[i]\n    }}\n\n    #[effects(alloc, io)]\n    fn main() -> () {{\n        let mut v: Vec<i64> = Vec::new();\n        v.push(1);\n        v.push(2);\n        v.push(3);\n        print_i64(get(&v, {i}));\n    }}\n}}\n"
        );
        let out = emit(&src("t.bmb", &text));
        assert!(!out.ok);
        let exe = dir.join(format!("v{i}"));
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        match want {
            Some(o) => {
                assert!(run.status.success(), "index {i}: {}", run.status);
                assert_eq!(String::from_utf8_lossy(&run.stdout), o);
            }
            None => {
                assert!(!run.status.success(), "index {i} must trap");
                assert!(run.stdout.is_empty());
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// `tests/lib_run`: programs that use the standard library's units moved
/// from `lib/` (`std::bytes`, ADR-0044 §4; `std::utf8`, `std::crc32`,
/// `std::sha256`, `std::base64`, T4; ADR-0092), which the
/// compiler adds, are built fully proved, without runtime checks, and print
/// their `.out`.
#[test]
fn library_programs_print_expected_output() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let dir = std::env::temp_dir().join(format!("bmb-lib-run-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut files: Vec<PathBuf> = fs::read_dir(repo.join("tests").join("lib_run"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    for p in files {
        let program = vec![("run.bmb".to_string(), fs::read_to_string(&p).unwrap())];
        let out = emit(&program);
        assert!(out.ok, "{}:\n{}", p.display(), out.output);
        assert_eq!(out.checks, 0, "{}", p.display());
        let exe = dir.join(p.file_stem().unwrap());
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        assert!(
            run.status.success(),
            "{} exited with {}",
            p.display(),
            run.status
        );
        let expected = fs::read_to_string(p.with_extension("out")).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "{}",
            p.display()
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The program without its ghost code: every `proof { .. }` block and
/// every `proof fn` item (with the attribute lines above it) removed.
fn strip_ghost(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut keep = vec![true; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        let indent = lines[i].len() - t.len();
        if t == "proof {" || t.starts_with("proof fn ") {
            let mut start = i;
            while t.starts_with("proof fn ")
                && start > 0
                && lines[start - 1].trim_start().starts_with("#[")
            {
                start -= 1;
            }
            let close = format!("{}}}", " ".repeat(indent));
            let mut end = i;
            while lines[end] != close {
                end += 1;
            }
            keep[start..=end].iter_mut().for_each(|k| *k = false);
            i = end;
        }
        i += 1;
    }
    let kept: Vec<&str> = lines
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(l, _)| *l)
        .collect();
    kept.join("\n") + "\n"
}

#[test]
fn ghost_code_leaves_no_trace_in_the_ir() {
    // ADR-0062 §2: code generation erases `proof fn`s and `proof` blocks.
    let text = fs::read_to_string(root().join("max_list.bmb")).unwrap();
    let stripped = strip_ghost(&text);
    assert!(text.contains("proof fn ") && text.contains("proof {"));
    assert!(
        !stripped.contains("proof fn ") && !stripped.contains("proof {"),
        "{stripped}"
    );
    // Unproved (every obligation a check), the IR is the same bytes as the
    // program's without its ghost code.
    let with = cli::emit(&src("m.bmb", &text), true);
    let without = cli::emit(&src("m.bmb", &stripped), true);
    assert_eq!(with.ir.unwrap(), without.ir.unwrap());
    // Proved, no lemma appears and no check is left: a lemma's facts reach
    // code generation only as proved obligations.
    let proved = emit(&src("m.bmb", &text));
    assert!(proved.ok, "{}", proved.output);
    assert_eq!(proved.checks, 0);
    let ir = proved.ir.unwrap();
    for name in [
        "contains_has_index",
        "sum_grows",
        "contains_prefix",
        "sum_to",
    ] {
        assert!(!ir.contains(name), "{name}: {ir}");
    }
    // Without the lemmas the running sum of `total` keeps its overflow check.
    let unproved = emit(&src("m.bmb", &stripped));
    assert!(!unproved.ok);
    assert!(unproved.checks > 0);
}

/// The bit methods (ADR-0048 §2) compute what Rust's do: for
/// every integer type, a program applies each method to edge and pattern
/// values (and amounts below, at and past the width) and its output is
/// compared with the same methods run by this test (compiled by rustc).
#[test]
fn bit_methods_compute_rusts_results() {
    // Each integer type: its name, width and signedness.
    const INTS: [(&str, u32, bool); 10] = [
        ("i8", 8, true),
        ("i16", 16, true),
        ("i32", 32, true),
        ("i64", 64, true),
        ("isize", 64, true),
        ("u8", 8, false),
        ("u16", 16, false),
        ("u32", 32, false),
        ("u64", 64, false),
        ("usize", 64, false),
    ];
    let dir = std::env::temp_dir().join(format!("bmb-bitm-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let amounts: [u32; 9] = [0, 1, 3, 7, 8, 31, 33, 64, u32::MAX];
    for (t, bits, signed) in INTS {
        let size = 1i128 << bits;
        let (lo, hi) = if signed {
            (-(size / 2), size / 2 - 1)
        } else {
            (0, size - 1)
        };
        let mut xs: Vec<i128> = vec![lo, lo + 1, -1, 0, 1, 2, 0x5a, 0x80, hi - 1, hi];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..6 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            xs.push(seed as i128);
        }
        // Into the type's range by its two's complement image.
        let mut xs: Vec<i128> = xs
            .into_iter()
            .map(|v| {
                let u = v.rem_euclid(size);
                if u > hi { u - size } else { u }
            })
            .collect();
        xs.dedup();
        let mut want = String::new();
        macro_rules! on {
            ($t:ty) => {{
                for &x in &xs {
                    let x = x as $t;
                    for &k in &amounts {
                        for v in [
                            x.rotate_left(k) as i128,
                            x.rotate_right(k) as i128,
                            x.wrapping_shl(k) as i128,
                            x.wrapping_shr(k) as i128,
                        ] {
                            want.push_str(&format!("{v}\n"));
                        }
                        // `None` prints 99.
                        for v in [x.checked_shl(k), x.checked_shr(k)] {
                            match v {
                                Some(v) => want.push_str(&format!("{}\n", v as i128)),
                                None => want.push_str("99\n"),
                            }
                        }
                    }
                    for v in [
                        x.count_ones() as i128,
                        x.count_zeros() as i128,
                        x.leading_zeros() as i128,
                        x.trailing_zeros() as i128,
                        x.swap_bytes() as i128,
                        x.leading_ones() as i128,
                        x.trailing_ones() as i128,
                        x.reverse_bits() as i128,
                    ] {
                        want.push_str(&format!("{v}\n"));
                    }
                    if !signed {
                        let p = (x as u128 & (u128::MAX >> (128 - bits))).is_power_of_two();
                        want.push_str(&format!("{}\n", u32::from(p)));
                    }
                    // The bytes both ways, and the integer back from the
                    // big-endian bytes read both ways.
                    let be = x.to_be_bytes();
                    for b in be.iter().chain(x.to_le_bytes().iter()) {
                        want.push_str(&format!("{b}\n"));
                    }
                    for v in [<$t>::from_be_bytes(be), <$t>::from_le_bytes(be)] {
                        want.push_str(&format!("{}\n", v as i128));
                    }
                }
            }};
        }
        match t {
            "i8" => on!(i8),
            "i16" => on!(i16),
            "i32" => on!(i32),
            "i64" => on!(i64),
            "isize" => on!(isize),
            "u8" => on!(u8),
            "u16" => on!(u16),
            "u32" => on!(u32),
            "u64" => on!(u64),
            "usize" => on!(usize),
            _ => unreachable!(),
        }
        let (print, conv) = if signed {
            ("print_i64", "i64")
        } else {
            ("print_u64", "u64")
        };
        let lits: Vec<String> = xs.iter().map(|v| v.to_string()).collect();
        let ks: Vec<String> = amounts.iter().map(|v| v.to_string()).collect();
        let text = format!(
            "#[summary(\"bit methods\")]
mod m {{
    #[effects(io)]
    fn show(v: {t}) -> () {{
        {print}({conv}::try_from(v).unwrap());
    }}

    #[effects(io)]
    fn count(v: u32) -> () {{
        print_u64(u64::try_from(v).unwrap());
    }}

    #[effects(io)]
    fn bytes(b: [u8; {nb}]) -> () {{
        for j in 0..b.len() {{
            print_u64(u64::try_from(b[j]).unwrap());
        }}
    }}

    #[effects(io)]
    fn main() -> () {{
        let xs: [{t}; {nx}] = [{xs}];
        let ks: [u32; {nk}] = [{ks}];
        for a in 0..xs.len() {{
            let x: {t} = xs[a];
            for b in 0..ks.len() {{
                let k: u32 = ks[b];
                show(x.rotate_left(k));
                show(x.rotate_right(k));
                show(x.wrapping_shl(k));
                show(x.wrapping_shr(k));
                match x.checked_shl(k) {{
                    None => count(99),
                    Some(l) => show(l),
                }}
                match x.checked_shr(k) {{
                    None => count(99),
                    Some(h) => show(h),
                }}
            }}
            count(x.count_ones());
            count(x.count_zeros());
            count(x.leading_zeros());
            count(x.trailing_zeros());
            show(x.swap_bytes());
            count(x.leading_ones());
            count(x.trailing_ones());
            show(x.reverse_bits());
            {pow}
            let be: [u8; {nb}] = x.to_be_bytes();
            bytes(be);
            bytes(x.to_le_bytes());
            show({t}::from_be_bytes(be));
            show({t}::from_le_bytes(be));
        }}
    }}
}}
",
            pow = if signed {
                ""
            } else {
                "if x.is_power_of_two() { count(1); } else { count(0); }"
            },
            nb = bits / 8,
            nx = xs.len(),
            xs = lits.join(", "),
            nk = amounts.len(),
            ks = ks.join(", "),
        );
        let out = emit(&src("t.bmb", &text));
        assert!(out.ok, "{t}: {}", out.output);
        assert_eq!(out.checks, 0, "{t}");
        let exe = dir.join(format!("m_{t}"));
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        assert!(run.status.success(), "{t}: {}", run.status);
        assert_eq!(String::from_utf8_lossy(&run.stdout), want, "{t}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A BMB `f64` literal (or constant) for `v` (ADR-0061 §2).
fn f64_lit(v: f64) -> String {
    if v.is_nan() {
        return "f64::NAN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 {
            "f64::INFINITY"
        } else {
            "f64::NEG_INFINITY"
        }
        .into();
    }
    let s = format!("{:?}", v.abs());
    let s = match s.split_once('e') {
        Some((m, e)) if !m.contains('.') => format!("{m}.0e{e}"),
        _ => s,
    };
    if v.is_sign_negative() {
        format!("-{s}")
    } else {
        s
    }
}

/// Builds a fully proved program, runs it and returns its output.
fn run_program(tag: &str, text: &str) -> String {
    let out = emit(&src("f.bmb", text));
    assert!(out.ok, "{tag}: {}", out.output);
    assert_eq!(out.checks, 0, "{tag}");
    let dir = std::env::temp_dir().join(format!("bmb-{tag}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("p");
    cli::build(&out.ir.unwrap(), &exe).unwrap();
    let run = Command::new(&exe).output().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(run.status.success(), "{tag}: {}", run.status);
    String::from_utf8_lossy(&run.stdout).into_owned()
}

/// The `f64` operations (ADR-0061 §6) compute what Rust's do over a table
/// of edge values: `+ - * /`, unary `-`, `sqrt` and `abs` bit for bit
/// (printed with 1074 decimals, which tell every `f64` apart and show the
/// sign of zero), the six comparisons (NaN, signed zeros, equal operands),
/// `min`, `max`, `is_nan`, `is_finite`, and `f64::from` of `i64`, `i32` and
/// `u16`. Catches an `fadd`/`fsub` or `olt`/`ole` mix-up in code generation
/// (gate-power mutants `c-fadd-as-fsub`, `c-olt-as-ole`).
#[test]
fn f64_operations_compute_rusts_results() {
    let xs: [f64; 14] = [
        0.0,
        -0.0,
        1.0,
        -1.5,
        0.1,
        1.0 / 3.0,
        1.0e308,
        -1.0e308,
        5.0e-324,
        2.2250738585072014e-308,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        123456789.125,
    ];
    let exact = |v: f64| format!("{v:.1074}\n");
    let flag = |b: bool| format!("{}\n", u64::from(b));
    let mut want = String::new();
    for &a in &xs {
        for &b in &xs {
            for v in [a + b, a - b, a * b, a / b] {
                want.push_str(&exact(v));
            }
            for c in [a < b, a <= b, a > b, a >= b, a == b, a != b] {
                want.push_str(&flag(c));
            }
            // Rust leaves the sign of `min`/`max` of two zeros open.
            if !(a == 0.0 && b == 0.0) {
                want.push_str(&exact(a.min(b)));
                want.push_str(&exact(a.max(b)));
            }
        }
        for v in [a.sqrt(), a.abs(), -a] {
            want.push_str(&exact(v));
        }
        want.push_str(&flag(a.is_nan()));
        want.push_str(&flag(a.is_finite()));
    }
    let ks: [i64; 6] = [
        0,
        -1,
        2147483647,
        -2147483648,
        9007199254740992,
        -9007199254740991,
    ];
    for &k in &ks {
        want.push_str(&exact(k as f64));
        want.push_str(&exact(f64::from(k as i32)));
        want.push_str(&exact(f64::from(k as u16)));
    }
    let lits: Vec<String> = xs.iter().map(|v| f64_lit(*v)).collect();
    let text = format!(
        "#[summary(\"f64 ops\")]
mod m {{
    spec fn exact(k: i64) -> bool {{ -9007199254740992 <= k && k <= 9007199254740992 }}

    #[effects(io)]
    fn show(x: f64) -> () {{
        print_f64(x, 1074);
    }}

    #[effects(io)]
    fn flag(b: bool) -> () {{
        if b {{
            print_u64(1);
        }} else {{
            print_u64(0);
        }}
    }}

    #[effects(io)]
    #[uses(exact)]
    fn conv(k: i64, w: i32, u: u16) -> ()
        requires exact(k),
    {{
        show(f64::from(k));
        show(f64::from(w));
        show(f64::from(u));
    }}

    #[effects(io)]
    #[uses(exact)]
    fn main() -> () {{
        let xs: [f64; {n}] = [{xs}];
        for i in 0..xs.len() {{
            let a: f64 = xs[i];
            for j in 0..xs.len() {{
                let b: f64 = xs[j];
                show(a + b);
                show(a - b);
                show(a * b);
                show(a / b);
                flag(a < b);
                flag(a <= b);
                flag(a > b);
                flag(a >= b);
                flag(a == b);
                flag(a != b);
                if !(a == 0.0 && b == 0.0) {{
                    show(a.min(b));
                    show(a.max(b));
                }}
            }}
            show(a.sqrt());
            show(a.abs());
            show(-a);
            flag(a.is_nan());
            flag(a.is_finite());
        }}
        {convs}
    }}
}}
",
        n = xs.len(),
        xs = lits.join(", "),
        convs = ks
            .iter()
            .map(|k| format!("conv({k}, {}, {});", *k as i32, *k as u16))
            .collect::<Vec<_>>()
            .join("\n        "),
    );
    assert_eq!(run_program("f64ops", &text), want);
}

/// `print_f64(x, n)` prints what Rust's `println!("{:.n}", x)` does
/// (ADR-0061 §6): exact ties round to even (`k / 16` at 0 to 3 decimals),
/// values that are not ties, large and tiny magnitudes, signed zero, NaN
/// and the infinities, at precisions up to 40.
#[test]
fn print_f64_formats_as_rust() {
    let mut xs: Vec<f64> = (-40..=40).map(|k| f64::from(k) / 16.0).collect();
    xs.extend([
        2.675,
        1.005,
        0.045,
        1.0e21,
        1.0e22,
        123456789012345680.0,
        1.0e23,
        1.0e-7,
        5.0e-324,
        f64::MAX,
        -f64::MIN_POSITIVE,
        -0.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.1 + 0.2,
    ]);
    let ds: [u32; 7] = [0, 1, 2, 3, 6, 17, 40];
    let mut want = String::new();
    for &x in &xs {
        for &d in &ds {
            want.push_str(&format!("{x:.*}\n", d as usize));
        }
    }
    let lits: Vec<String> = xs.iter().map(|v| f64_lit(*v)).collect();
    let text = format!(
        "#[summary(\"print_f64\")]
mod m {{
    #[effects(io)]
    fn main() -> () {{
        let xs: [f64; {n}] = [{xs}];
        let ds: [u32; {nd}] = [{ds}];
        for i in 0..xs.len() {{
            for j in 0..ds.len() {{
                if ds[j] <= 65535 {{
                    print_f64(xs[i], ds[j]);
                }}
            }}
        }}
    }}
}}
",
        n = xs.len(),
        xs = lits.join(", "),
        nd = ds.len(),
        ds = ds.map(|d| d.to_string()).join(", "),
    );
    assert_eq!(run_program("printf64", &text), want);
}

/// Floating point leaves no room for the optimizer (ADR-0061 §6, C2): no
/// fast-math flag and no `contract` on any `f64` instruction, and a
/// multiply-add stays two rounded operations (an FMA would round once).
#[test]
fn f64_code_has_no_fast_math_or_contraction() {
    let text = "#[summary(\"fma\")]
mod m {
    #[effects(pure)]
    fn madd(a: f64, b: f64, c: f64) -> f64 {
        a * b + c
    }

    #[effects(io)]
    fn main() -> () {
        let a: f64 = 0.1;
        print_f64(madd(a, 10.0, -1.0), 30);
    }
}
";
    let out = emit(&src("fma.bmb", text));
    let ir = out.ir.unwrap();
    for line in ir.lines().filter(|l| l.contains(" double ")) {
        for flag in [
            "fast", "contract", "reassoc", "nnan", "ninf", "nsz", "arcp", "afn",
        ] {
            assert!(!line.contains(&format!(" {flag} ")), "{line}");
        }
    }
    let a: f64 = std::hint::black_box(0.1);
    let want = format!("{:.30}\n", a * 10.0 - 1.0);
    assert_eq!(run_program("fma", text), want);
    assert_ne!(want, format!("{:.30}\n", a.mul_add(10.0, -1.0)));
}

/// The Benchmarks Game programs that have a Rust reference
/// (`tests/corpus/game/ref/*.rs`: n-body, spectral-norm) print the
/// benchmark's check output for its small argument (`tests/corpus/game/*.out`),
/// and so does the Rust reference built by rustc.
#[test]
fn game_programs_match_their_rust_references() {
    let game = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/corpus/game");
    let dir = std::env::temp_dir().join(format!("bmb-game-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut refs: Vec<PathBuf> = fs::read_dir(game.join("ref"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    refs.sort();
    assert!(refs.len() >= 2);
    for r in refs {
        let stem = r.file_stem().unwrap().to_str().unwrap().to_string();
        let want = fs::read_to_string(game.join(&stem).with_extension("out")).unwrap();
        let text = fs::read_to_string(game.join(&stem).with_extension("bmb")).unwrap();
        assert_eq!(run_program(&stem, &text), want, "{stem}");
        let exe = dir.join(format!("{stem}-rs"));
        let built = Command::new("rustc")
            .args(["-O", "--edition", "2021", "-o"])
            .arg(&exe)
            .arg(&r)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{stem}: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        let run = Command::new(&exe).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&run.stdout), want, "{stem} (Rust)");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Escapes (ADR-0029): `assume` and `#[external_body]` with a
/// rationale. A definition is proved without trusted facts first, and only
/// a failure is proved again with them (`assumed`); an `#[external_body]`
/// function has no obligations (`external`). Code generation keeps every
/// check of the definitions that are not `proved` and of those they reach,
/// so a false trusted fact ends in a trap, never in a wrong value.
mod escapes {
    use super::*;

    fn src(text: &str) -> Vec<(String, String)> {
        vec![("e.bmb".to_string(), text.to_string())]
    }

    /// The text `bmb fix` (with `--confirm` when `confirm`) makes of `text`.
    fn fix(text: &str, confirm: bool) -> String {
        let args: &[&str] = if confirm {
            &["fix", "--print", "--confirm"]
        } else {
            &["fix", "--print"]
        };
        cli::run(args, &src(text)).1
    }

    fn program() -> String {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/run/escapes.bmb"),
        )
        .unwrap()
    }

    /// `(def, trust)` of every status line; `proved` when the line has none.
    fn trust(output: &str) -> Vec<(String, String)> {
        output
            .lines()
            .filter(|l| l.starts_with("{\"def\""))
            .map(|l| {
                let def = l.split('"').nth(3).unwrap().to_string();
                let t = l
                    .split("\"trust\":\"")
                    .nth(1)
                    .map_or("proved", |r| r.split('"').next().unwrap());
                let t = if l.contains("\"status\":\"failed\"") {
                    "failed"
                } else {
                    t
                };
                (def, t.to_string())
            })
            .collect()
    }

    #[test]
    fn trust_levels_follow_what_each_proof_needs() {
        let (ok, output) = cli::run(&["verify"], &src(&program()));
        assert!(ok, "{output}");
        let t = trust(&output);
        let want = [
            // Needs `outside`'s `ensures` to rule out the overflow of `v + 1`.
            ("e::caller", "assumed"),
            // Does not need `square`'s `ensures`.
            ("e::ignores", "proved"),
            ("e::main", "proved"),
            // Proves without its `assume`.
            ("e::needless", "proved"),
            ("e::outside", "external"),
            // Needs its `assume` to bound `x * x`.
            ("e::square", "assumed"),
        ]
        .map(|(d, t)| (d.to_string(), t.to_string()));
        assert_eq!(t, want);
    }

    /// ADR-0029 §8 property 2: the `proved` set without any `assume` is the same.
    #[test]
    fn removing_every_assume_keeps_the_proved_set() {
        let text = program();
        let without: String = text
            .lines()
            .filter(|l| {
                !l.trim_start().starts_with("assume(")
                    && !l.trim_start().starts_with("#[rationale(kind = nonlinear")
                    && !l
                        .trim_start()
                        .starts_with("#[rationale(kind = solver_limit")
            })
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(!without.contains("assume("));
        let proved = |s: &str| -> Vec<String> {
            trust(&cli::run(&["verify"], &src(s)).1)
                .into_iter()
                .filter(|(_, t)| t == "proved")
                .map(|(d, _)| d)
                .collect()
        };
        assert_eq!(proved(&text), proved(&without));
    }

    /// ADR-0029 §4: the definitions that are not `proved`, and those they
    /// reach, keep their checks; the others drop what their proofs show.
    #[test]
    fn checks_stay_below_every_escape() {
        let out = emit(&src(&program()));
        assert!(out.ok, "{}", out.output);
        // Checks below an escape are not missing proofs: the build goes ahead.
        assert_eq!(out.checks, 0);
        let ir = out.ir.unwrap();
        let body = |name: &str| -> String {
            let from = ir
                .lines()
                .position(|l| l.starts_with("define") && l.contains(&format!("@\"e::{name}\"(")))
                .unwrap();
            ir.lines()
                .skip(from)
                .take_while(|l| *l != "}")
                .collect::<Vec<_>>()
                .join("\n")
        };
        for f in ["square", "caller", "outside"] {
            assert!(!body(f).contains("; proved"), "{f}: {}", body(f));
        }
        assert!(body("square").contains("@bmb_trap"), "{}", body("square"));
        assert!(
            body("needless").contains("; proved E0803"),
            "{}",
            body("needless")
        );
    }

    /// A call through a bound names the trait's method: what the caller
    /// reaches is the function of every impl, and it keeps its checks below
    /// a caller that is `assumed` or not proved.
    #[test]
    fn checks_stay_below_a_call_through_a_bound() {
        // Apart: in a program with an escape the checks below a definition
        // that is not proved are kept as those below an `assumed` one are.
        for (unit, file) in [
            ("assumed", "bound_checks"),
            ("failed", "bound_checks_failed"),
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../tests/port/prove/{file}.bmb"));
            let ir = emit(&src(&std::fs::read_to_string(path).unwrap()))
                .ir
                .unwrap();
            let proved = |name: &str| {
                let head = format!("@\"{unit}::{name}\"(");
                ir.lines()
                    .skip_while(|l| !(l.starts_with("define") && l.contains(&head)))
                    .take_while(|l| *l != "}")
                    .any(|l| l.contains("; proved"))
            };
            assert!(proved("alone"), "{ir}");
            for f in ["at", "up"] {
                assert!(!proved(f), "{unit}::{f}: {ir}");
            }
        }
    }

    /// A false `assume` ends in a trap, not in a wrong result (ADR-0029 §4).
    #[test]
    fn a_false_assumption_traps() {
        let text = program().replace("print_i64(square(3));", "print_i64(square(4000000000));");
        let out = emit(&src(&text));
        assert!(out.ok, "{}", out.output);
        let dir = std::env::temp_dir().join(format!("bmb-escapes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("e");
        cli::build(&out.ir.unwrap(), &exe).unwrap();
        let run = Command::new(&exe).output().unwrap();
        assert!(!run.status.success());
        // No wrong value: at most what ran before the trap (stdout is buffered,
        // so a trap may lose it).
        let printed = String::from_utf8_lossy(&run.stdout).to_string();
        assert!(printed.lines().all(|l| l == "8"), "{printed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// L1 and `status` rows carry the trust keys (ADR-0029 §5).
    #[test]
    fn maps_show_trust_and_escapes() {
        let f = src(&program());
        let (ok, st) = cli::run(&["query", "status", "--"], &f);
        assert!(ok, "{st}");
        let row = |d: &str| {
            st.lines()
                .find(|l| l.contains(&format!("\"path\":\"{d}\"")))
                .unwrap()
                .to_string()
        };
        let square = row("e::square");
        assert!(
            square.ends_with(r#""trust":"assumed","escapes":1,"assumed_obligations":2,"checked":true,"rationale":"confirmed","rationale_kinds":["nonlinear"]}"#),
            "{square}"
        );
        assert!(
            row("e::outside").contains(
                r#""trust":"external","escapes":1,"assumed_obligations":0,"checked":true"#
            )
        );
        assert!(row("e::needless").contains(r#""trust":"proved","escapes":1"#));
        assert!(
            row("e::ignores").contains(
                r#""trust":"proved","escapes":0,"assumed_obligations":0,"checked":false"#
            )
        );
        assert!(
            row("e::caller").contains(r#""test_reasons":["panic","trust"]"#),
            "{}",
            row("e::caller")
        );
        assert!(
            st.lines()
                .last()
                .unwrap()
                .ends_with(r#""proved":6,"assumed":2,"external":1,"escapes":3,"unconfirmed":0}"#),
            "{st}"
        );
    }

    /// A rationale is bound to the code it speaks for (ADR-0029 §3): editing
    /// that code, or a predicate it names, makes it unconfirmed (W1001); its
    /// own wording does not, and changes no identity or proof key. `bmb fix`
    /// writes a missing hash, `bmb fix --confirm` a stale one.
    #[test]
    fn rationales_go_unconfirmed_with_their_code() {
        let text = program();
        let lint = |s: &str, code: &str| -> usize {
            let (ok, out) = cli::run(&["lint"], &src(s));
            assert!(ok, "{out}");
            out.lines()
                .filter(|l| l.contains(&format!("\"code\":\"{code}\"")))
                .count()
        };
        assert_eq!(lint(&text, "W1001"), 0);
        let worded = text.replace("callers pass small values", "callers pass values up to ten");
        assert_eq!(lint(&worded, "W1001"), 0);
        assert_eq!(
            cli::run(&["reads"], &src(&text)),
            cli::run(&["reads"], &src(&worded)),
            "a rationale's wording is in no key"
        );
        let code = text.replace("        x * x\n", "        x * x + 0\n");
        assert_ne!(code, text);
        assert_eq!(lint(&code, "W1001"), 1);
        let predicate = text.replace(
            "spec fn small(x: i64) -> bool { 0 <= x && x <= 10 }",
            "spec fn small(x: i64) -> bool { 0 <= x && x <= 9 }",
        );
        assert_ne!(predicate, text);
        assert!(lint(&predicate, "W1001") >= 1);
        // `fix` keeps a stale hash, `--confirm` rewrites it.
        let kept = fix(&code, false);
        assert_eq!(lint(&kept, "W1001"), 1);
        let confirmed = fix(&code, true);
        assert_eq!(lint(&confirmed, "W1001"), 0);
        // A missing hash is written by `fix`.
        let bare = text.replace(", hash = \"fe3d7e87fda1e129\"", "");
        assert_eq!(lint(&bare, "W1001"), 1);
        assert_eq!(lint(&fix(&bare, false), "W1001"), 0);
    }

    /// W1002: an `assume` the proof does not need; its fix removes it.
    #[test]
    fn needless_assumes_are_reported() {
        let (ok, diagnostics) = cli::run(&["lint"], &src(&program()));
        assert!(ok, "{diagnostics}");
        let w: Vec<&str> = diagnostics
            .lines()
            .filter(|l| l.contains("\"W1002\""))
            .collect();
        assert_eq!(w.len(), 1, "{diagnostics}");
        assert!(w[0].contains("e::needless"), "{}", w[0]);
    }
}
