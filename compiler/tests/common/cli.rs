//! The fuzzers' builds through the `bmb` command line: the
//! same tests then test whichever compiler is built, and no test depends on
//! the library API for it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `bmb ARGS NAMES..` in a new directory holding `files` (name, text): its
/// success and stdout.
pub fn run(args: &[&str], files: &[(String, String)]) -> (bool, String) {
    let dir = fresh_dir();
    for (name, text) in files {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    if args.first() == Some(&"verify") {
        keep(files);
    }
    let out = Command::new(env!("CARGO_BIN_EXE_bmb"))
        .current_dir(&dir)
        .args(args)
        .args(files.iter().map(|(n, _)| n))
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

/// With `BMB_KEEP_PROGRAMS` naming a directory, the programs the tests
/// prove are also left there, each in a directory of its own:
/// scripts/query_equiv.py proves them again, both ways of writing a query.
fn keep(files: &[(String, String)]) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let Some(root) = std::env::var_os("BMB_KEEP_PROGRAMS") else {
        return;
    };
    let dir = Path::new(&root).join(format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    for (name, text) in files {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
}

/// A new empty directory, distinct in this process.
pub fn fresh_dir() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "bmb-cli-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The normal form `bmb fmt` printed, back into its units (name, text): each
/// unit ends at its unindented `}` and the next follows a blank line.
pub fn units(formatted: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let (mut name, mut text) = (String::new(), String::new());
    for line in formatted.lines() {
        if text.is_empty() && line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("mod ") {
            name = rest.trim_end_matches(" {").to_string();
        }
        text.push_str(line);
        text.push('\n');
        if line == "}" {
            out.push((std::mem::take(&mut name), std::mem::take(&mut text)));
        }
    }
    assert!(text.is_empty(), "a unit does not end: {text}");
    out
}

/// What `bmb emit-llvm` printed (the verification rows) and the IR it
/// wrote, when the program checks; whether it succeeded (checks and is
/// fully proved) and the runtime checks the IR keeps (`--stats`).
pub struct Emitted {
    pub ok: bool,
    pub output: String,
    pub ir: Option<String>,
    pub checks: u32,
}

/// `bmb emit-llvm` on `files`, written into `dir` under their names (so the
/// rows name them as given), proving through the proof cache `cache` when
/// given, or keeping every check (`--all-checks`).
pub fn emit_llvm(
    files: &[(String, String)],
    dir: &Path,
    cache: Option<&Path>,
    all_checks: bool,
) -> Emitted {
    fs::create_dir_all(dir).unwrap();
    for (name, text) in files {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    if !all_checks {
        keep(files);
    }
    let ll = dir.join("out.ll");
    let stats = dir.join("stats.json");
    let _ = fs::remove_file(&ll);
    let _ = fs::remove_file(&stats);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bmb"));
    cmd.current_dir(dir)
        .arg("emit-llvm")
        .arg("--stats")
        .arg(&stats);
    if all_checks {
        cmd.arg("--all-checks");
    }
    if let Some(c) = cache {
        cmd.arg("--cache").arg(c);
    }
    let out = cmd
        .args(files.iter().map(|(name, _)| name))
        .arg("-o")
        .arg(&ll)
        .output()
        .unwrap();
    let ir = fs::read_to_string(&ll).ok();
    let checks = fs::read_to_string(&stats).ok().map_or(0, |s| {
        let n = s
            .split("\"runtime_checks\":")
            .nth(1)
            .expect("runtime_checks");
        n.trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .unwrap()
    });
    let _ = fs::remove_file(&ll);
    let _ = fs::remove_file(&stats);
    Emitted {
        ok: out.status.success(),
        output: String::from_utf8_lossy(&out.stdout).into_owned(),
        ir,
        checks,
    }
}

/// [`emit_llvm`] in a new directory, removed afterwards.
pub fn emit(files: &[(String, String)], all_checks: bool) -> Emitted {
    let dir = fresh_dir();
    let out = emit_llvm(files, &dir, None, all_checks);
    let _ = fs::remove_dir_all(&dir);
    out
}

/// Builds `ir` into `exe` as `bmb build` does (clang `-O2`).
pub fn build(ir: &str, exe: &Path) -> Result<(), String> {
    let ll = exe.with_extension("build.ll");
    fs::write(&ll, ir).unwrap();
    let cc = Command::new("clang")
        .args(["-O2", "-Wno-override-module", "-o"])
        .arg(exe)
        .arg(&ll)
        .output()
        .map_err(|e| format!("cannot run clang: {e}"))?;
    let _ = fs::remove_file(&ll);
    if cc.status.success() {
        Ok(())
    } else {
        Err(format!(
            "clang failed: {}",
            String::from_utf8_lossy(&cc.stderr)
        ))
    }
}
