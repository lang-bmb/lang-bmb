//! The standard library as the tools see it (ADR-0092 §1):
//! added to a program that names it and only then, proved and run with it,
//! shown apart in the map, and never written by a tool. Each unit is proved
//! on its own by `tests/verify.rs` `libraries_are_proved`.

mod common;

use std::fs;
use std::process::Command;

use common::cli;

fn files(text: &str) -> Vec<(String, String)> {
    vec![("app.bmb".to_string(), text.to_string())]
}

const USES: &str = r#"#[summary("uses std")]
mod app {
    #[effects(pure)]
    fn begins(s: &str) -> bool {
        std::str::starts_with(s, "ab")
    }
}
"#;

const PLAIN: &str = r#"#[summary("no std")]
mod app {
    #[effects(pure)]
    fn one() -> i64 {
        1
    }
}
"#;

/// A program that names `std::str` gets it, proved with the program; one
/// that does not, does not.
#[test]
fn the_library_is_added_where_it_is_named() {
    let (ok, out) = cli::run(&["verify"], &files(USES));
    assert!(ok, "{out}");
    assert!(
        out.contains("\"def\":\"std::str::starts_with\",\"status\":\"verified\""),
        "{out}"
    );
    let (ok, out) = cli::run(&["verify"], &files(PLAIN));
    assert!(ok, "{out}");
    assert!(!out.contains("std::"), "{out}");
}

/// The normal form and `fix --write` hold the program's units only.
#[test]
fn fmt_and_fix_leave_the_library_out() {
    let (ok, out) = cli::run(&["fmt"], &files(USES));
    assert!(ok, "{out}");
    assert!(
        !out.contains("mod std") && !out.contains("mod str"),
        "{out}"
    );
    let dir = cli::fresh_dir();
    let app = dir.join("app.bmb");
    // A fixable habit in the program: `u64::from(x)` is E0212 with a
    // replacement (written `x as u64` in the end, ADR-0095 A4); the library
    // has none to apply.
    fs::write(
        &app,
        USES.replace(
            "std::str::starts_with(s, \"ab\")",
            "std::str::starts_with(s, \"ab\") && u64::from(s.len()) > 0",
        ),
    )
    .unwrap();
    let out = Command::new(common::bmb())
        .args(["fix", "--write"])
        .arg(&app)
        .output()
        .unwrap();
    let text = fs::read_to_string(&app).unwrap();
    assert!(text.contains("s.len() as u64 > 0"), "{text}\n{out:?}");
    let written: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(written, vec!["app.bmb".to_string()]);
    assert!(!dir.join("std").exists());
    let _ = fs::remove_dir_all(&dir);
}

/// The map shows the library's units and definitions apart.
#[test]
fn the_map_marks_the_library() {
    let (ok, out) = cli::run(&["map", "L0"], &files(USES));
    assert!(ok, "{out}");
    let lib: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("\"library\":\"std\""))
        .collect();
    assert!(
        lib.iter()
            .any(|l| l.contains("\"path\":\"std::str::starts_with\"")),
        "{out}"
    );
    assert!(
        out.lines()
            .filter(|l| l.contains("\"path\":\"app"))
            .all(|l| !l.contains("\"library\"")),
        "{out}"
    );
}

/// A transaction writes the program's units, reports its own changes, and
/// does not change the library.
#[test]
fn transactions_do_not_touch_the_library() {
    let root = cli::fresh_dir();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/app.bmb"), PLAIN).unwrap();
    let apply = |ops: &str| {
        let f = root.join("ops.json");
        fs::write(&f, ops).unwrap();
        let out = Command::new(common::bmb())
            .arg("apply")
            .arg(&root)
            .arg(&f)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let out = apply(concat!(
        r#"[{"op":"put","unit":"app","code":""#,
        "#[effects(pure)] fn begins(s: &str) -> bool { std::str::starts_with(s, \\\"ab\\\") }",
        r#""}]"#
    ));
    assert!(out.contains("\"committed\":true"), "{out}");
    assert!(out.contains("\"changed\":[\"app::begins\"]"), "{out}");
    let names: Vec<_> = fs::read_dir(root.join("src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, vec!["app.bmb".to_string()]);
    for op in [
        r#"[{"op":"remove","def":"std::str::starts_with"}]"#,
        r#"[{"op":"rename","def":"std::str::starts_with","to":"begins"}]"#,
        concat!(
            r#"[{"op":"put","unit":"std::str","code":""#,
            "#[effects(pure)] fn f() -> i64 { 0 }",
            r#""}]"#
        ),
        r#"[{"op":"unit","path":"std","summary":"x"}]"#,
    ] {
        let out = apply(op);
        assert!(out.contains("\"committed\":false"), "{op}: {out}");
        assert!(out.contains("standard library"), "{op}: {out}");
    }
    let _ = fs::remove_dir_all(&root);
}

/// What `tests/data/std_str_diff.bmb` prints for one line `s\tp`, by Rust's
/// own `str` methods (the positions BMB returns where Rust returns slices).
fn rust_str(s: &str, p: &str) -> String {
    let opt = |r: Option<usize>| r.map_or("-".to_string(), |i| i.to_string());
    let mut out = vec![
        u8::from(s.starts_with(p)).to_string(),
        u8::from(s.ends_with(p)).to_string(),
        opt(s.find(p)),
        opt(s.strip_prefix(p).map(|_| p.len())),
        opt(s.strip_suffix(p).map(|r| r.len())),
        (s.len() - s.trim_ascii_start().len()).to_string(),
        s.trim_ascii_end().len().to_string(),
    ];
    for i in 0..=s.len() {
        match s.get(i..).and_then(|t| t.chars().next()) {
            Some(c) => {
                out.push((c as u32).to_string());
                out.push((i + c.len_utf8()).to_string());
            }
            None => out.push("-".to_string()),
        }
    }
    out.join("\n") + "\n"
}

/// `std::str` against Rust's `str` on random text (ADR-0092: each unit has
/// a Rust differential test and a fuzzer target): ASCII letters and
/// whitespace and characters of two, three and four bytes; patterns cut
/// from the text (whole characters) or made the same way. The BMB program
/// is fully proved (its slices at the tab and before the line feed too)
/// and built once; `BMB_SOUND_ITERS` sets the lines (default 3,000).
#[test]
fn std_str_agrees_with_rust_str() {
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(3000, |k: usize| k * 750);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/std_str_diff.bmb");
    let dir = cli::fresh_dir();
    let exe = dir.join("diff");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    const PARTS: &[&str] = &[
        "a", "b", "ab", " ", "\r", "\u{c}", "\u{b}", "é", "€", "😀", "ß", "x", "\u{7f}",
    ];
    let mut rng = common::scalar::Rng(0x9E37_79B9_7F4A_7C15);
    let text = |rng: &mut common::scalar::Rng, len: usize| -> String {
        (0..len).map(|_| PARTS[rng.below(PARTS.len())]).collect()
    };
    let mut input = String::new();
    let mut expected = String::new();
    for _ in 0..n {
        let len = rng.below(9);
        let s = text(&mut rng, len);
        let p = if rng.chance(60) && !s.is_empty() {
            // A run of whole characters of `s`.
            let cuts: Vec<usize> = (0..=s.len()).filter(|&i| s.is_char_boundary(i)).collect();
            let a = cuts[rng.below(cuts.len())];
            let b = cuts[rng.below(cuts.len())];
            s[a.min(b)..a.max(b)].to_string()
        } else {
            let len = rng.below(3);
            text(&mut rng, len)
        };
        input.push_str(&format!("{s}\t{p}\n"));
        expected.push_str(&rust_str(&s, &p));
    }
    let mut child = Command::new(&exe)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let run = child.wait_with_output().unwrap();
    assert!(run.status.success());
    let got = String::from_utf8(run.stdout).unwrap();
    let _ = fs::remove_dir_all(&dir);
    if got != expected {
        let (g, e): (Vec<&str>, Vec<&str>) = (got.lines().collect(), expected.lines().collect());
        let k = g
            .iter()
            .zip(&e)
            .position(|(a, b)| a != b)
            .unwrap_or(g.len().min(e.len()));
        panic!(
            "std::str differs from Rust's str at output line {k}: {:?} vs {:?}",
            g.get(k),
            e.get(k)
        );
    }
}

/// The hint of an unknown text method lists every function of `std::str`.
#[test]
fn the_text_method_hint_names_every_std_str_function() {
    let lib = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/std/str.bmb"),
    )
    .unwrap();
    let fns: Vec<&str> = lib
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("fn "))
        .map(|l| &l[..l.find('(').unwrap()])
        .filter(|f| *f != "ascii_space")
        .collect();
    assert!(fns.len() >= 8, "{fns:?}");
    let prog = "#[summary(\"x\")]\nmod t {\n    #[effects(pure)]\n    fn f(s: &str) -> usize {\n        s.trim().len()\n    }\n}\n";
    let (_, out) = cli::run(&["check"], &files(prog));
    for f in fns {
        assert!(out.contains(&format!("`{f}`")), "`{f}` missing: {out}");
    }
}

/// What `tests/data/std_num_diff.bmb` prints for line `t`, by Rust's
/// `parse`, `from_str_radix` and `Display`/`{:x}`.
fn rust_num(t: &str) -> String {
    let u = t.parse::<u64>().map_or("-".to_string(), |v| v.to_string());
    let i = t.parse::<i64>().map_or("-".to_string(), |v| v.to_string());
    let h = u64::from_str_radix(t, 16).map_or("-".to_string(), |v| format!("{v:x}"));
    format!("{u} {i} {h}\n")
}

/// `std::num` against Rust (ADR-0092: Rust differential test and fuzzer
/// target): decimal and hexadecimal texts near the limits of `u64` and
/// `i64`, signs, leading zeros, empty and stray bytes; each value read is
/// written back, so the round trip is in the comparison too.
/// `BMB_SOUND_ITERS` sets the lines (default 3,000).
#[test]
fn std_num_agrees_with_rust() {
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(3000, |k: usize| k * 750);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/std_num_diff.bmb");
    let dir = cli::fresh_dir();
    let exe = dir.join("diff");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut rng = common::scalar::Rng(0xD1B5_4A32_D192_ED03);
    let edges: Vec<String> = [
        "0",
        "1",
        "9",
        "10",
        "+0",
        "-0",
        "+",
        "-",
        "",
        "00",
        "007",
        "18446744073709551615",
        "18446744073709551616",
        "99999999999999999999",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775808",
        "-9223372036854775809",
        "ffffffffffffffff",
        "10000000000000000",
        "FfFf",
        "0x1f",
        " 1",
        "1 ",
        "+-1",
        "--1",
        "1_000",
        "１",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut input = String::new();
    let mut expected = String::new();
    for k in 0..n {
        let t = if k < edges.len() {
            edges[k].clone()
        } else {
            let value = match rng.below(4) {
                0 => rng.next(),
                1 => rng.next() >> rng.below(64),
                2 => u64::MAX - rng.below(1000) as u64,
                _ => rng.below(100) as u64,
            };
            let body = if rng.chance(30) {
                format!("{value:x}")
            } else {
                value.to_string()
            };
            let sign = ["", "", "", "+", "-"][rng.below(5)];
            let zeros = "0".repeat(if rng.chance(10) { rng.below(3) } else { 0 });
            let mut t = format!("{sign}{zeros}{body}");
            if rng.chance(10) {
                let at = rng.below(t.len() + 1);
                t.insert(at, ['x', ' ', 'g', 'G', '9', '+'][rng.below(6)]);
            }
            t
        };
        input.push_str(&t);
        input.push('\n');
        expected.push_str(&rust_num(&t));
    }
    let mut child = Command::new(&exe)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let run = child.wait_with_output().unwrap();
    assert!(run.status.success());
    let got = String::from_utf8(run.stdout).unwrap();
    let _ = fs::remove_dir_all(&dir);
    let lines: Vec<&str> = input.lines().collect();
    for (k, (g, e)) in got.lines().zip(expected.lines()).enumerate() {
        assert_eq!(g, e, "std::num differs from Rust on {:?}", lines[k]);
    }
    assert_eq!(got.lines().count(), expected.lines().count());
}

/// What `tests/data/std_slice_diff.bmb` prints for keys `v`: Rust's stable
/// `sort_by_key` as positions, then `binary_search` of 0..=10 in the
/// sorted keys (`y` for any match, as Rust may return any; the insertion
/// point otherwise, which is unique).
fn rust_slice(v: &[u64]) -> String {
    let mut r: Vec<usize> = (0..v.len()).collect();
    r.sort_by_key(|&i| v[i]);
    let mut out: String = r.iter().map(|i| format!("{i} ")).collect();
    out.push_str("|\n");
    let sorted: Vec<u64> = r.iter().map(|&i| v[i]).collect();
    for x in 0..=10u64 {
        match sorted.binary_search(&x) {
            Ok(_) => out.push_str("y\n"),
            Err(i) => out.push_str(&format!("{i}\n")),
        }
    }
    out
}

/// `std::slice` against Rust: random keys with many repeats (so stability
/// shows), sorted by position, and searched. `BMB_SOUND_ITERS` sets the
/// lines (default 1,500).
#[test]
fn std_slice_agrees_with_rust() {
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(1500, |k: usize| k * 375);
    let src =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/std_slice_diff.bmb");
    let dir = cli::fresh_dir();
    let exe = dir.join("diff");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut rng = common::scalar::Rng(0x2545_F491_4F6C_DD1D);
    let mut input = String::new();
    let mut expected = String::new();
    for i in 0..n {
        // Up to sixteen keys are sorted by insertion: one line in eight is
        // longer, so that it is sorted by parts.
        let len = if i % 8 == 0 {
            rng.below(400)
        } else {
            rng.below(12)
        };
        let range = [3, 6, 11, 1000][rng.below(4)];
        let mut v: Vec<u64> = (0..len).map(|_| rng.below(range) as u64).collect();
        if i % 16 == 0 {
            // A few runs, up and down in turn: these are merged.
            for (k, run) in v.chunks_mut(1 + len / 3).enumerate() {
                run.sort();
                if k % 2 == 1 {
                    run.reverse();
                }
            }
        }
        let text: Vec<String> = v.iter().map(|k| k.to_string()).collect();
        input.push_str(&text.join(" "));
        input.push('\n');
        expected.push_str(&rust_slice(&v));
    }
    let mut child = Command::new(&exe)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let run = child.wait_with_output().unwrap();
    assert!(run.status.success());
    let got = String::from_utf8(run.stdout).unwrap();
    let _ = fs::remove_dir_all(&dir);
    if got != expected {
        let (g, e): (Vec<&str>, Vec<&str>) = (got.lines().collect(), expected.lines().collect());
        let k = g
            .iter()
            .zip(&e)
            .position(|(a, b)| a != b)
            .unwrap_or(g.len().min(e.len()));
        panic!(
            "std::slice differs from Rust at output line {k}: {:?} vs {:?}",
            g.get(k),
            e.get(k)
        );
    }
}

/// `std::collections` against Rust's `BTreeMap` and `BTreeSet`: random
/// inserts (new keys and replaced values), removes and lookups over a small
/// key range, so keys repeat, then the values and the keys in order. The BMB
/// program (`tests/data/std_collections_diff.bmb`) is fully proved.
/// `BMB_SOUND_ITERS` sets the operations (default 2,000).
#[test]
fn std_collections_agree_with_rust() {
    let keys: Vec<u64> = (0..40).collect();
    collections_diff(
        "std_collections_diff.bmb",
        &keys,
        2000,
        0x5DEE_CE66_D1B5_4A32,
    );
}

/// The same over many keys, so that the map has many parts: a part is cut
/// when it is full, and goes when its last key does.
#[test]
fn std_collections_in_many_parts_agree_with_rust() {
    let keys: Vec<u64> = (0..6000).collect();
    collections_diff(
        "std_collections_diff.bmb",
        &keys,
        30_000,
        0x4A32_D1B5_CE66_5DEE,
    );
}

/// The same with text keys (`BTreeMap<String, u64>`): the
/// keys are prefixes of each other, differ in case, hold characters of two
/// to four bytes and include the empty text, so the order is Rust's
/// byte-lexicographic one (`"B" < "a" < "ab" < "é"`), not a numeric or
/// character-class one (`tests/data/std_text_keys_diff.bmb`).
#[test]
fn std_collections_text_keys_agree_with_rust() {
    let keys: Vec<String> = [
        "", "a", "aa", "ab", "aB", "b", "B", "ba", "é", "éa", "e", "€", "😀", "a😀", "z", "Z",
        "10", "9", "a\u{7f}", "ü",
    ]
    .iter()
    .map(|k| k.to_string())
    .collect();
    collections_diff("std_text_keys_diff.bmb", &keys, 2000, 0x1B5_4A32_5DEE_CE66);
}

/// `std::intern` against an interner over Rust's `BTreeMap` (rustc's
/// shape: a map from text to number and the names by number): random
/// interns and lookups of words that are prefixes of each other, differ in
/// case, hold characters of two to four bytes or are empty, then the names
/// by number (`tests/data/std_intern_diff.bmb`, fully proved).
#[test]
fn std_intern_agrees_with_rust() {
    use std::collections::BTreeMap;
    let words = [
        "", "a", "aa", "ab", "B", "fn", "let", "é", "€", "😀", "a😀", "10", "9",
    ];
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(2000, |k: usize| k * 500);
    let src =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/std_intern_diff.bmb");
    let dir = cli::fresh_dir();
    let exe = dir.join("diff");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut rng = common::scalar::Rng(0x4A32_1B5D_EECE_665D);
    let mut ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut names: Vec<String> = Vec::new();
    let mut input = String::new();
    let mut expected = String::new();
    for _ in 0..n {
        let w = words[rng.below(words.len())];
        if rng.below(4) == 0 {
            input.push_str(&format!("g {w}\n"));
            expected.push_str(&ids.get(w).map_or("-\n".to_string(), |v| format!("{v}\n")));
        } else {
            input.push_str(&format!("i {w}\n"));
            let id = *ids.entry(w.to_string()).or_insert_with(|| {
                names.push(w.to_string());
                names.len() - 1
            });
            expected.push_str(&format!("{id}\n"));
        }
    }
    for w in &names {
        expected.push_str(&format!("{w}\n"));
    }
    let mut child = Command::new(&exe)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let run = child.wait_with_output().unwrap();
    assert!(run.status.success());
    let got = String::from_utf8(run.stdout).unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(got == expected, "std::intern differs from Rust");
}

/// Builds `tests/data/{file}`, feeds it random operations on `keys` and
/// compares its output with Rust's `BTreeMap` and `BTreeSet` doing the same.
fn collections_diff<K: Ord + Clone + std::fmt::Display>(
    file: &str,
    keys: &[K],
    ops: usize,
    seed: u64,
) {
    use std::collections::{BTreeMap, BTreeSet};
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(ops, |k: usize| k * ops / 4);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(file);
    let dir = cli::fresh_dir();
    let exe = dir.join("diff");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut rng = common::scalar::Rng(seed);
    let mut m: BTreeMap<K, u64> = BTreeMap::new();
    let mut s: BTreeSet<K> = BTreeSet::new();
    let mut input = String::new();
    let mut expected = String::new();
    let opt = |r: Option<u64>| r.map_or("-\n".to_string(), |v| format!("{v}\n"));
    let flag = |b: bool| if b { "1\n" } else { "0\n" };
    for _ in 0..n {
        let k = keys[rng.below(keys.len())].clone();
        match rng.below(10) {
            0..=4 => {
                let v = rng.next() % 1000;
                input.push_str(&format!("i {k} {v}\n"));
                expected.push_str(&opt(m.insert(k.clone(), v)));
                expected.push_str(flag(s.insert(k)));
            }
            5..=7 => {
                input.push_str(&format!("r {k}\n"));
                expected.push_str(&opt(m.remove(&k)));
                expected.push_str(flag(s.remove(&k)));
            }
            _ => {
                input.push_str(&format!("g {k}\n"));
                expected.push_str(&opt(m.get(&k).copied()));
                expected.push_str(flag(s.contains(&k)));
            }
        }
    }
    // Most of the keys go, in ascending order, so whole parts of a large
    // map go with their last key.
    for k in &keys[..keys.len() * 9 / 10] {
        input.push_str(&format!("r {k}\n"));
        expected.push_str(&opt(m.remove(k)));
        expected.push_str(flag(s.remove(k)));
    }
    for v in m.values() {
        expected.push_str(&format!("{v}\n"));
    }
    for k in m.keys() {
        expected.push_str(&format!("{k}\n"));
    }
    for k in &s {
        expected.push_str(&format!("{k}\n"));
    }
    // From a file: a program that writes as it reads would wait on a full
    // pipe while this process still writes the other one.
    fs::write(dir.join("in"), &input).unwrap();
    let run = Command::new(&exe)
        .stdin(fs::File::open(dir.join("in")).unwrap())
        .output()
        .unwrap();
    assert!(run.status.success());
    let got = String::from_utf8(run.stdout).unwrap();
    let _ = fs::remove_dir_all(&dir);
    if got != expected {
        let (g, e): (Vec<&str>, Vec<&str>) = (got.lines().collect(), expected.lines().collect());
        let k = g
            .iter()
            .zip(&e)
            .position(|(a, b)| a != b)
            .unwrap_or(g.len().min(e.len()));
        panic!(
            "{file} differs from Rust at output line {k}: {:?} vs {:?}",
            g.get(k),
            e.get(k)
        );
    }
}

/// A JSON value of the differential test below.
enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

/// `s` as `std::json::push_string` writes it (`serde_json`'s escapes).
fn json_quoted(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 32 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn json_gen(rng: &mut common::scalar::Rng, depth: usize) -> Json {
    const CHARS: &[char] = &[
        'a',
        'Z',
        '0',
        ' ',
        '"',
        '\\',
        '/',
        '\n',
        '\t',
        '\u{1}',
        '\u{1f}',
        '\u{7f}',
        'é',
        '€',
        '😀',
        '\u{ffff}',
        '\u{10000}',
    ];
    let text = |rng: &mut common::scalar::Rng| -> String {
        (0..rng.below(5))
            .map(|_| CHARS[rng.below(CHARS.len())])
            .collect()
    };
    match rng.below(if depth < 3 { 8 } else { 5 }) {
        0 => Json::Null,
        1 => Json::Bool(rng.chance(50)),
        2 => {
            let mut n = String::new();
            if rng.chance(30) {
                n.push('-');
            }
            if rng.chance(30) {
                n.push('0');
            } else {
                n.push_str(&(1 + rng.below(99_999)).to_string());
            }
            if rng.chance(30) {
                n.push('.');
                n.push_str(&rng.below(1000).to_string());
            }
            if rng.chance(20) {
                n.push(['e', 'E'][rng.below(2)]);
                n.push_str(["", "+", "-"][rng.below(3)]);
                n.push_str(&rng.below(30).to_string());
            }
            Json::Num(n)
        }
        3 | 4 => Json::Str(text(rng)),
        5 | 6 => Json::Arr(
            (0..rng.below(4))
                .map(|_| json_gen(rng, depth + 1))
                .collect(),
        ),
        _ => Json::Obj(
            (0..rng.below(4))
                .map(|_| (text(rng), json_gen(rng, depth + 1)))
                .collect(),
        ),
    }
}

/// `s` as a JSON string with escapes chosen at random: `\\uXXXX` (a
/// surrogate pair past the BMP), the short escapes, or the character.
fn json_write_str(rng: &mut common::scalar::Rng, s: &str, o: &mut String) {
    o.push('"');
    for c in s.chars() {
        let must = c == '"' || c == '\\' || (c as u32) < 32;
        if must || rng.chance(25) {
            match c {
                '"' if rng.chance(50) => o.push_str("\\\""),
                '\\' if rng.chance(50) => o.push_str("\\\\"),
                '/' if rng.chance(50) => o.push_str("\\/"),
                '\n' if rng.chance(50) => o.push_str("\\n"),
                '\t' if rng.chance(50) => o.push_str("\\t"),
                c => {
                    let mut b = [0u16; 2];
                    for u in c.encode_utf16(&mut b) {
                        if rng.chance(50) {
                            o.push_str(&format!("\\u{u:04x}"));
                        } else {
                            o.push_str(&format!("\\u{u:04X}"));
                        }
                    }
                }
            }
        } else {
            o.push(c);
        }
    }
    o.push('"');
}

fn json_write(rng: &mut common::scalar::Rng, v: &Json, o: &mut String) {
    let ws = |rng: &mut common::scalar::Rng, o: &mut String| {
        for _ in 0..rng.below(3) {
            o.push([' ', '\n', '\t', '\r'][rng.below(4)]);
        }
    };
    ws(rng, o);
    match v {
        Json::Null => o.push_str("null"),
        Json::Bool(b) => o.push_str(if *b { "true" } else { "false" }),
        Json::Num(n) => o.push_str(n),
        Json::Str(s) => json_write_str(rng, s, o),
        Json::Arr(xs) => {
            o.push('[');
            ws(rng, o);
            for (i, x) in xs.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                json_write(rng, x, o);
            }
            o.push(']');
        }
        Json::Obj(ms) => {
            o.push('{');
            ws(rng, o);
            for (i, (k, x)) in ms.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                ws(rng, o);
                json_write_str(rng, k, o);
                ws(rng, o);
                o.push(':');
                json_write(rng, x, o);
            }
            o.push('}');
        }
    }
    ws(rng, o);
}

/// The lines `tests/data/json_canon.bmb` prints for `v`.
fn json_tokens(v: &Json, o: &mut String) {
    match v {
        Json::Null => o.push_str("null\n"),
        Json::Bool(b) => o.push_str(if *b { "true\n" } else { "false\n" }),
        Json::Num(n) => o.push_str(&format!("n{n}\n")),
        Json::Str(s) => o.push_str(&format!("s{}\n", json_quoted(s))),
        Json::Arr(xs) => {
            o.push_str("[\n");
            xs.iter().for_each(|x| json_tokens(x, o));
            o.push_str("]\n");
        }
        Json::Obj(ms) => {
            o.push_str("{\n");
            for (k, x) in ms {
                o.push_str(&format!("k{}\n", json_quoted(k)));
                json_tokens(x, o);
            }
            o.push_str("}\n");
        }
    }
}

/// `std::json` against values generated in Rust: each random value (nested
/// arrays and objects, duplicate keys, numbers with fractions and
/// exponents, strings with quotes, backslashes, control characters and
/// characters of two to four bytes) is written with random whitespace and
/// random escapes (short ones, `\\u` in either case, surrogate pairs), and
/// `tests/data/json_canon.bmb` (fully proved) must print its tokens: the
/// structure, the numbers as written, the strings decoded and written again
/// by `std::json::push_string` as `serde_json` would. `BMB_SOUND_ITERS` sets
/// the documents (default 200).
#[test]
fn std_json_agrees_with_rust() {
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(200, |k: usize| k * 50);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/json_canon.bmb");
    let dir = cli::fresh_dir();
    let exe = dir.join("canon");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut rng = common::scalar::Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..n {
        let v = json_gen(&mut rng, 0);
        let mut text = String::new();
        json_write(&mut rng, &v, &mut text);
        let mut want = String::new();
        json_tokens(&v, &mut want);
        let mut child = Command::new(&exe)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        let run = child.wait_with_output().unwrap();
        assert!(run.status.success());
        let got = String::from_utf8(run.stdout).unwrap();
        assert!(
            got == want,
            "std::json differs on {text:?}:\n{got}\nwant\n{want}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// `std::sha256` by the processor's SHA instructions and by the proved
/// body, which code generation chooses between when a program runs: both
/// against Python's `hashlib`, over messages of every length up to
/// 300 bytes and random ones up to four kilobytes. The second program is the
/// first told that the processor has no such instructions. On a processor
/// without them both are the proved body. `BMB_SOUND_ITERS` sets the random
/// messages (default 300).
#[test]
fn std_sha256_instructions_agree() {
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(300, |k: usize| k * 75);
    let src =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/std_sha256_diff.bmb");
    let dir = cli::fresh_dir();
    let ll = dir.join("diff.ll");
    let out = Command::new(common::bmb())
        .arg("emit-llvm")
        .arg(&src)
        .arg("-o")
        .arg(&ll)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let ir = fs::read_to_string(&ll).unwrap();
    let asked = "@bmb.sha = internal global i8 0";
    assert!(ir.contains(asked), "the instructions are not offered");
    fs::write(
        dir.join("slow.ll"),
        ir.replace(asked, "@bmb.sha = internal global i8 2"),
    )
    .unwrap();
    let mut rng = common::scalar::Rng(0x6A09_E667_BB67_AE85);
    let mut input = String::new();
    for k in 0..300 + n {
        let len = if k < 300 { k } else { rng.below(4096) };
        let v: Vec<u8> = (0..len).map(|_| b' ' + rng.below(95) as u8).collect();
        input.push_str(std::str::from_utf8(&v).unwrap());
        input.push('\n');
    }
    fs::write(dir.join("in"), &input).unwrap();
    let hashed = "import hashlib,sys\nfor m in open(sys.argv[1],'rb').read().split(b'\\n')[:-1]: print(*hashlib.sha256(m).digest(), '')";
    let reference = Command::new("python3")
        .args(["-c", hashed])
        .arg(dir.join("in"))
        .output()
        .unwrap();
    assert!(reference.status.success());
    let expected = String::from_utf8(reference.stdout).unwrap();
    assert_eq!(expected.lines().count(), 300 + n);
    for name in ["diff", "slow"] {
        let exe = dir.join(name);
        let built = Command::new("clang")
            .args(["-O2", "-Wno-override-module", "-o"])
            .arg(&exe)
            .arg(dir.join(format!("{name}.ll")))
            .status()
            .unwrap();
        assert!(built.success());
        let run = Command::new(&exe)
            .stdin(fs::File::open(dir.join("in")).unwrap())
            .output()
            .unwrap();
        assert!(run.status.success());
        let got = String::from_utf8(run.stdout).unwrap();
        assert_eq!(got.lines().count(), expected.lines().count(), "{name}");
        for (k, (g, e)) in got.lines().zip(expected.lines()).enumerate() {
            assert_eq!(g, e, "{name}: std::sha256 differs on message {k}");
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// `std::utf8::valid_up_to` against Rust's `Utf8Error::valid_up_to`, on
/// runs of sequences of one length with ASCII between them (each length has
/// a loop of its own), half of them with a byte changed or cut off.
/// `BMB_SOUND_ITERS` sets the number (default 4000).
#[test]
fn std_utf8_agrees_with_rust() {
    let n: usize = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(4000, |k: usize| k * 1000);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/std_utf8_diff.bmb");
    let dir = cli::fresh_dir();
    let exe = dir.join("diff");
    let out = Command::new(common::bmb())
        .arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let mut rng = common::scalar::Rng(0x1F83_D9AB_FB41_BD6B);
    let mut input: Vec<u8> = Vec::new();
    let mut cases: Vec<Vec<u8>> = Vec::new();
    for _ in 0..n {
        let mut text = String::new();
        for _ in 0..rng.below(5) {
            let (low, size) = [
                (0x20, 0x5f),
                (0x80, 0x780),
                (0x800, 0xd000),
                (0xac00, 0x2ba4),
                (0xe000, 0x2000),
                (0x1_0000, 0x10_0000),
            ][rng.below(6)];
            let spaced = rng.below(3);
            for _ in 0..rng.below(40) {
                text.extend(char::from_u32(low + rng.below(size) as u32));
                if spaced > 0 && rng.below(4) < spaced {
                    text.push(' ');
                }
            }
        }
        let mut v = text.into_bytes();
        // Texts that share a beginning with the one before, or are it.
        if let (0, Some(w)) = (rng.below(4), cases.last()) {
            v = w.clone();
        }
        if !v.is_empty() {
            let at = rng.below(v.len());
            match rng.below(4) {
                0 => v[at] = rng.below(256) as u8,
                1 => v.truncate(at),
                _ => {}
            }
        }
        v.retain(|b| *b != b'\n');
        input.extend(&v);
        input.push(b'\n');
        cases.push(v);
    }
    fs::write(dir.join("in"), &input).unwrap();
    let run = Command::new(&exe)
        .stdin(fs::File::open(dir.join("in")).unwrap())
        .output()
        .unwrap();
    assert!(run.status.success());
    let got = String::from_utf8(run.stdout).unwrap();
    assert_eq!(got.lines().count(), 2 * n);
    let mut bad = 0;
    let got: Vec<&str> = got.lines().collect();
    let mut last = "";
    for (g, v) in got.chunks(2).zip(&cases) {
        let want = match std::str::from_utf8(v) {
            Ok(_) => v.len(),
            Err(e) => {
                bad += 1;
                e.valid_up_to()
            }
        };
        assert_eq!(g[0], want.to_string(), "std::utf8 differs on {v:?}");
        let order = match std::str::from_utf8(v) {
            Ok(t) => std::mem::replace(&mut last, t).cmp(t).reverse() as i8 + 1,
            Err(_) => 9,
        };
        assert_eq!(g[1], order.to_string(), "text differs on {v:?}");
    }
    assert!(bad > n / 10, "only {bad} texts of {n} are ill-formed");
    let _ = fs::remove_dir_all(&dir);
}
