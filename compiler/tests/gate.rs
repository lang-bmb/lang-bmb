//! The proof gate fails closed. Through the CLI: each case runs `bmb verify` with its own environment.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// `bmb verify` on `file` (relative to the repository root) with `env`:
/// whether it succeeded, and its stdout. With `smt`, the scripts are
/// written there (`--emit-smt`).
fn verify(file: &str, env: &[(&str, &str)], smt: Option<&Path>) -> (bool, String) {
    let mut cmd = Command::new(common::bmb());
    cmd.current_dir(root()).arg("verify");
    if let Some(d) = smt {
        cmd.arg("--emit-smt").arg(d);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.arg(file).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// The scripts `--emit-smt` wrote into `dir`.
fn scripts(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "smt2"))
        .map(|p| fs::read_to_string(p).unwrap())
        .collect()
}

/// A line of `scripts/toolchain.env` (`KEY=value`).
fn pinned(key: &str) -> String {
    fs::read_to_string(root().join("scripts/toolchain.env"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")).map(str::to_string))
        .unwrap()
}

const SEARCH: &str = "tests/check/ok/search.bmb";

#[test]
fn gate_fails_without_solver_or_resources() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    assert!(verify(SEARCH, &[], None).0, "baseline must verify");

    // A starved solver proves nothing: `unknown` is a failure.
    let (ok, out) = verify(SEARCH, &[("BMB_Z3_RLIMIT", "1")], None);
    assert!(!ok);
    assert!(out.contains("E0811"), "{out}");

    // A raised limit is ignored: the pinned value stays in the queries.
    let smt = tmp.join("raised");
    let (ok, out) = verify(SEARCH, &[("BMB_Z3_RLIMIT", "999999999999")], Some(&smt));
    assert!(ok, "{out}");
    let texts = scripts(&smt);
    let limit = format!("(set-option :rlimit {})", pinned("Z3_RLIMIT"));
    // Definitions without obligations send nothing.
    assert!(texts.iter().any(|s| !s.is_empty()));
    assert!(
        texts
            .iter()
            .filter(|s| !s.is_empty())
            .all(|s| s.contains(&limit)),
        "{limit}"
    );
    assert!(!texts.iter().any(|s| s.contains("999999999999")));

    // A limit of 0 is the smallest limit, not none: Z3 reads `:rlimit 0` as
    // no limit, and so did the shares of a limit lowered below them (the
    // probe's hundredth of 1 or of 99).
    for low in ["0", "1", "99"] {
        let smt = tmp.join(format!("low{low}"));
        assert!(!verify(SEARCH, &[("BMB_Z3_RLIMIT", low)], Some(&smt)).0);
        let texts = scripts(&smt);
        assert!(texts.iter().any(|s| s.contains("(set-option :rlimit 1)")));
        assert!(!texts.iter().any(|s| s.contains(":rlimit 0)")), "{low}");
    }

    // A query the wall-clock backstop ends, before its rlimit, is marked:
    // that verdict depends on the machine. `pff::tri_le`
    // spends the whole rlimit (about a second); 50 ms ends it.
    let fail = "tests/verify/fail/proofs.bmb";
    let line = |out: &str| {
        out.lines()
            .find(|l| l.starts_with("{\"def\":\"pff::tri_le\""))
            .unwrap()
            .to_string()
    };
    assert!(!line(&verify(fail, &[], None).1).contains("backstop"));
    let out = verify(fail, &[("BMB_Z3_BACKSTOP_MS", "50")], None).1;
    assert!(line(&out).contains("\"backstop\":"), "{out}");

    // No solver on PATH: no proof, no success.
    let (ok, out) = verify(SEARCH, &[("PATH", "/nonexistent")], None);
    assert!(!ok);
    assert!(out.contains("E0812"), "{out}");

    // A solver that starts and then dies mid-run (one process now serves many
    // definitions): a solver error, no hang, no success, and a
    // new process for the next definition. The fake records each start.
    let bin = tmp.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = tmp.join("starts");
    let fake = bin.join("z3");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then echo 'Z3 version {} - 64 bit'; exit 0; fi\n\
             echo start >> {}\n\
             n=0\n\
             while read -r line; do\n\
             n=$((n+1)); if [ $n -gt 3 ]; then exit 0; fi\n\
             echo success\n\
             done\n",
            pinned("Z3_VERSION"),
            log.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let (ok, out) = verify(SEARCH, &[("PATH", &path)], None);
    let started = fs::read_to_string(&log).unwrap_or_default().lines().count();
    assert!(!ok);
    assert!(out.contains("solver error"), "{out}");
    // Only definitions without obligations count as verified.
    assert!(
        out.lines()
            .filter(|l| l.contains("\"status\":\"verified\""))
            .all(|l| l.contains("\"obligations\":0,")),
        "{out}"
    );
    let failed_defs = out.matches("\"status\":\"failed\"").count();
    assert!(failed_defs > 1, "{out}");
    assert_eq!(
        started, failed_defs,
        "one start per definition after a crash"
    );
    let _ = fs::remove_dir_all(&tmp);

    // The real solver again: proofs succeed.
    assert!(verify(SEARCH, &[], None).0);
}

/// A query that reaches the solver's memory limit is undecided, and only
/// that query: the process ends there and the next query starts a new one. Before, the process grew until the system killed it
/// and every later obligation of the definition counted as failed.
#[test]
fn a_query_at_the_memory_limit_is_undecided_and_the_rest_go_on() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-mem-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // The mechanism, with a solver that ends as Z3 does at `-memory` (exit
    // code 101) on its fourth command, every time it is started.
    let bin = tmp.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = tmp.join("starts");
    fs::write(
        bin.join("z3"),
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then echo 'Z3 version {} - 64 bit'; exit 0; fi\n\
             echo \"$@\" >> {}\n\
             n=0\n\
             while read -r line; do\n\
             n=$((n+1)); if [ $n -gt 3 ]; then exit 101; fi\n\
             echo success\n\
             done\n",
            pinned("Z3_VERSION"),
            log.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(bin.join("z3"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let (ok, out) = verify(SEARCH, &[("PATH", &path)], None);
    assert!(!ok);
    let limit = pinned("Z3_MEMORY_MB");
    assert!(
        out.contains(&format!(
            "solver could not decide (memory limit reached, {limit} MB)"
        )),
        "{out}"
    );
    assert!(!out.contains("E0812"), "{out}");
    // The first process serves queries under the working limit (half); the
    // query that ends there is asked again alone under the deciding limit,
    // and so is each query after one that ended there (ADR-0129): each
    // undecided obligation ended a process of its own at the deciding limit.
    let starts = fs::read_to_string(&log).unwrap();
    let limit: u64 = limit.parse().unwrap();
    let (working, deciding) = (format!("-memory:{}", limit / 2), format!("-memory:{limit}"));
    let starts: Vec<&str> = starts.lines().collect();
    assert!(starts[0].contains(&working), "{starts:?}");
    assert!(
        starts
            .iter()
            .all(|l| l.contains(&working) || l.contains(&deciding)),
        "{starts:?}"
    );
    let undecided = out.matches("\"code\":\"E0811\"").count();
    assert!(
        undecided > 1 && starts.iter().filter(|l| l.contains(&deciding)).count() >= undecided,
        "{out}\n{starts:?}"
    );

    // Zero is the smallest limit here too: Z3 reads `-memory:0` and `-t:0`
    // as no limit, so a variable set to 0 raised what it was to lower.
    fs::remove_file(&log).unwrap();
    let zero = [
        ("PATH", path.as_str()),
        ("BMB_Z3_MEMORY_MB", "0"),
        ("BMB_Z3_BACKSTOP_MS", "0"),
    ];
    assert!(!verify(SEARCH, &zero, None).0);
    let starts = fs::read_to_string(&log).unwrap();
    assert!(
        starts
            .lines()
            .all(|l| l.contains(" -t:1 ") && l.ends_with(" -memory:1")),
        "{starts}"
    );

    // The real solver, with a limit every query reaches: Z3 ends with the
    // code the gate reads as its memory limit, at each obligation anew.
    let (ok, out) = verify(SEARCH, &[("BMB_Z3_MEMORY_MB", "1")], None);
    assert!(!ok);
    assert!(
        out.contains("solver could not decide (memory limit reached, 1 MB)"),
        "{out}"
    );
    assert!(!out.contains("E0812"), "{out}");
    // A raised limit is ignored, as a raised rlimit is.
    assert!(verify(SEARCH, &[("BMB_Z3_MEMORY_MB", "999999")], None).0);
    let _ = fs::remove_dir_all(&tmp);
}

/// The pinned solver's path, and a `PATH` on which `z3` is the script `body`
/// (after a line that hands `--version` to the pinned solver; `$Z3` is its
/// path, `$LOG` a file in `dir` for the script's notes).
fn fake_solver(dir: &Path, shell: &str, body: &str) -> (String, PathBuf) {
    let path = std::env::var("PATH").unwrap();
    let z3 = std::env::split_paths(&path)
        .map(|d| d.join("z3"))
        .find(|p| p.is_file())
        .expect("z3 must be installed");
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = dir.join("log");
    fs::write(
        bin.join("z3"),
        format!(
            "#!{shell}\nZ3={}\nLOG={}\nif [ \"$1\" = --version ]; then exec $Z3 \"$@\"; fi\n{body}",
            z3.display(),
            log.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(bin.join("z3"), fs::Permissions::from_mode(0o755)).unwrap();
    (format!("{}:{path}", bin.display()), log)
}

/// A script that hands its input to the pinned solver line by line and ends
/// as Z3 does at `-memory` (exit code 101, no answer) where `cases` (arms
/// of a `case "$line"`) say `exit 101`. `$q` is 1 from a line with a
/// quantifier to the next `(reset)`.
fn ending_solver(cases: &str) -> String {
    format!(
        "set -o pipefail\nq=0\nwhile IFS= read -r line; do\n  case \"$line\" in\n    \"(exit)\") exit 0;;\n    \"(reset)\") q=0;;\n{cases}\n  esac\n  case \"$line\" in *\"(forall \"*) q=1;; esac\n  printf '%s\\n' \"$line\"\ndone | $Z3 \"$@\"\n"
    )
}

/// The probe's `rlimit` option (a hundredth of the pinned limit, ADR-0067).
fn probe_limit() -> String {
    let rlimit: u64 = pinned("Z3_RLIMIT").parse().unwrap();
    format!("(set-option :rlimit {})", rlimit / 100)
}

/// A process that has answered other queries, or runs under the working
/// limit, does not decide that a query is out of memory (ADR-0129):
/// Z3 counts what its process allocated, and a process keeps a
/// little of every query, so the same query fit or did not fit depending on
/// what was asked before it. Here every process under the working limit
/// ends at its first query; each query is asked again alone under the
/// deciding limit, and the output is byte for byte that of a run where no
/// process ended.
#[test]
fn a_memory_end_in_a_working_process_is_asked_again_alone() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-alone-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let limit: u64 = pinned("Z3_MEMORY_MB").parse().unwrap();
    let (path, log) = fake_solver(
        &tmp,
        "/bin/sh",
        &format!(
            "echo \"$@\" >> $LOG\n\
             case \" $* \" in *\" -memory:{} \"*) exec $Z3 -in -smt2 -memory:1;; esac\n\
             exec $Z3 \"$@\"\n",
            limit / 2
        ),
    );
    let (plain_ok, plain) = verify(SEARCH, &[], None);
    let (ok, out) = verify(SEARCH, &[("PATH", &path)], None);
    assert!(plain_ok && ok, "{out}");
    assert_eq!(out, plain);
    // Each query: a working process that ended, then a process of its own.
    let starts = fs::read_to_string(&log).unwrap();
    let starts: Vec<&str> = starts.lines().collect();
    let count = |limit: u64| {
        starts
            .iter()
            .filter(|l| l.contains(&format!("-memory:{limit}")))
            .count()
    };
    assert!(count(limit) > 10, "{starts:?}");
    assert_eq!(count(limit / 2), count(limit), "{starts:?}");
    let _ = fs::remove_dir_all(&tmp);
}

/// A query asked again alone is the first query of its process: when a
/// later command of it ends that process at the deciding limit, the query
/// is undecided there. Before, the process counted no query, so the query
/// was asked a third time, in another process under the same limit, and
/// paid its way to the limit twice. Here a process under the working limit
/// ends at its first query's first command and a process under the
/// deciding limit at `(check-sat)`: no process is sent what the process
/// before it was sent.
#[test]
fn a_query_asked_alone_is_not_asked_a_third_time() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-third-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let limit: u64 = pinned("Z3_MEMORY_MB").parse().unwrap();
    let (path, log) = fake_solver(
        &tmp,
        "/bin/sh",
        &format!(
            "echo \"start $*\" >> $LOG\n\
             n=0\n\
             while IFS= read -r line; do\n\
             n=$((n+1)); echo \"$line\" >> $LOG\n\
             case \" $* \" in\n\
             *\" -memory:{} \"*) if [ $n -gt 2 ]; then exit 101; fi;;\n\
             *) if [ \"$line\" = \"(check-sat)\" ]; then exit 101; fi;;\n\
             esac\n\
             echo success\n\
             done\n",
            limit / 2
        ),
    );
    let (ok, out) = verify(SEARCH, &[("PATH", &path)], None);
    assert!(!ok);
    assert!(out.contains("memory limit reached"), "{out}");
    let text = fs::read_to_string(&log).unwrap();
    let sent: Vec<&str> = text.split("start ").skip(1).collect();
    let deciding = format!("-memory:{limit}\n");
    assert!(sent.iter().filter(|p| p.contains(&deciding)).count() > 2);
    for pair in sent.windows(2) {
        assert!(pair[0] != pair[1], "asked twice:\n{}", pair[0]);
    }
    let _ = fs::remove_dir_all(&tmp);
}

/// A probe that ends at the memory limit leaves its query to be asked:
/// before this, the full query went to the process that had ended and
/// was reported undecided for memory without having been asked. Here every
/// query under the probe's `rlimit` ends its process; the full queries
/// prove every obligation.
#[test]
fn after_a_probe_at_the_memory_limit_the_query_is_asked() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-probe-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let (path, log) = fake_solver(
        &tmp,
        "/bin/bash",
        &ending_solver(&format!(
            "    \"{}\") echo probe >> $LOG; exit 101;;",
            probe_limit()
        )),
    );
    let (ok, out) = verify(SEARCH, &[("PATH", &path)], None);
    assert!(ok, "{out}");
    assert!(!out.contains("E0811") && !out.contains("E0812"), "{out}");
    assert!(fs::read_to_string(&log).unwrap().lines().count() > 2);
    let _ = fs::remove_dir_all(&tmp);
}

/// A query that ends at the memory limit gets the ground-instance retry
/// that a query the `rlimit` ends gets. Here every query
/// under the probe's `rlimit` and every query with a quantifier ends its
/// process; the retry, which has the instances of the recursive definition
/// in place of its quantified axiom, proves the obligation.
#[test]
fn a_query_at_the_memory_limit_gets_the_ground_instance_retry() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-retry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let file = tmp.join("tri.bmb");
    fs::write(
        &file,
        r#"#[summary("triangular numbers")]
mod series {
    spec fn tri_spec(n: u64) -> u64
        decreases n,
    {
        if n == 0 { 0 } else { n + tri_spec(n - 1) }
    }

    #[effects(pure)]
    #[uses(tri_spec)]
    fn three() -> (r: u64)
        ensures r == tri_spec(2),
    {
        3
    }
}
"#,
    )
    .unwrap();
    let (path, log) = fake_solver(
        &tmp,
        "/bin/bash",
        &ending_solver(&format!(
            "    \"{}\") exit 101;;\n    \"(check-sat)\") if [ $q = 1 ]; then echo full >> $LOG; exit 101; fi;;",
            probe_limit()
        )),
    );
    let smt = tmp.join("smt");
    let (ok, out) = verify(file.to_str().unwrap(), &[("PATH", &path)], Some(&smt));
    assert!(ok, "{out}");
    assert!(!out.contains("E0811"), "{out}");
    // The full query was asked and ended (under the working limit, then
    // alone); the script shows the retry that proved it.
    assert!(fs::read_to_string(&log).unwrap().lines().count() >= 1);
    assert!(
        scripts(&smt)
            .iter()
            .any(|s| s.contains("; retry of obligation 0 with ground instances")),
    );
    let _ = fs::remove_dir_all(&tmp);
}

/// The units a query spent before the wall-clock backstop ended it are the
/// clock's: they enter no `rlimit` or `rlimit_max`, and a proof with such
/// a query is not stored in the proof cache, so the rows are the same with
/// and without it. The stand-in answers `unknown` to every probe, with the
/// reason of the backstop or of the rlimit, `unsat` to every other query,
/// and 7 units to each `(get-info :rlimit)`.
#[test]
fn units_of_a_query_the_backstop_ended_are_not_counted() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-ended-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let stand_in = |why: &str| {
        let dir = tmp.join(why);
        let body = format!(
            "probe=0\nwhile IFS= read -r line; do\n  case \"$line\" in\n    \"(exit)\") exit 0;;\n    \"(reset)\") probe=0; echo success;;\n    \"{}\") probe=1; echo success;;\n    \"(check-sat)\") if [ $probe = 1 ]; then echo unknown; else echo unsat; fi;;\n    \"(get-info :reason-unknown)\") echo '(:reason-unknown \"{why}\")';;\n    \"(get-info :rlimit)\") echo '(:rlimit 7)';;\n    *) echo success;;\n  esac\ndone\n",
            probe_limit()
        );
        fake_solver(&dir, "/bin/sh", &body).0
    };
    let rows = |out: &str| -> Vec<String> {
        out.lines()
            .filter(|l| l.starts_with("{\"def\""))
            .map(str::to_string)
            .collect()
    };
    let cached = |path: &str, cache: &Path| {
        let out = Command::new(common::bmb())
            .current_dir(root())
            .env("PATH", path)
            .arg("verify")
            .arg("--cache")
            .arg(cache)
            .arg(SEARCH)
            .output()
            .unwrap();
        rows(&String::from_utf8_lossy(&out.stdout))
    };
    let canceled = rows(&verify(SEARCH, &[("PATH", &stand_in("canceled"))], None).1);
    let timeout = stand_in("timeout");
    let ended = rows(&verify(SEARCH, &[("PATH", &timeout)], None).1);
    assert_eq!(canceled.len(), ended.len());
    let num = |row: &str, key: &str| -> u64 {
        row.split(&format!("\"{key}\":"))
            .nth(1)
            .map_or(0, |r| r.split([',', '}']).next().unwrap().parse().unwrap())
    };
    assert!(ended.iter().any(|r| num(r, "backstop") > 0), "{ended:?}");
    for (c, e) in canceled.iter().zip(&ended) {
        // The same queries were asked; only the ended ones spent nothing.
        assert_eq!(
            num(e, "rlimit"),
            num(c, "rlimit") - 7 * num(e, "backstop"),
            "{e}"
        );
        assert!(num(e, "rlimit_max") <= 7);
    }
    let cache = tmp.join("cache");
    assert_eq!(cached(&timeout, &cache), ended);
    assert_eq!(cached(&timeout, &cache), ended);
    let _ = fs::remove_dir_all(&tmp);
}

/// A counterexample shows whole inputs, with values their types allow for
/// the ones the failed obligation's query left out. Those facts are asked
/// at the limit of a full query: after an answer of the probe they were
/// asked at the probe's share, did not fit in it here, and the field `q.b`
/// was shown as 0 against its invariant (`43 <= p.b`).
#[test]
fn a_field_the_query_left_out_keeps_its_invariant_in_the_counterexample() {
    let (ok, out) = verify(
        "compiler/tests/data/left_out_invariant.bmb",
        &[("BMB_Z3_RLIMIT", "500000")],
        None,
    );
    assert!(!ok);
    let line = out
        .lines()
        .find(|l| l.contains("negation may overflow"))
        .unwrap_or_else(|| panic!("{out}"));
    let b: i64 = line
        .split("b: ")
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert!(b >= 43, "{line}");
}

/// The same when the solver does not decide the answered query and the
/// facts left out together (here it runs to the limit): those facts are
/// then decided alone and their values pinned. The field `q.b` was shown
/// as 0 against its invariant (`7 < p.b`).
#[test]
fn a_field_left_out_keeps_its_invariant_when_the_whole_query_is_undecided() {
    let (ok, out) = verify(
        "compiler/tests/data/left_out_alone.bmb",
        &[("BMB_Z3_RLIMIT", "500000")],
        None,
    );
    assert!(!ok);
    let line = out
        .lines()
        .find(|l| l.contains("`f2_post` may not hold"))
        .unwrap_or_else(|| panic!("{out}"));
    let b: i64 = line
        .split("b: ")
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert!(b > 7, "{line}");
}

/// A spec fn applied in a `#[trigger]` term keeps the parameter its body
/// does not read: without it the pattern of the quantifier named a constant
/// and bound nothing (`spec fn at(k: usize) -> bool { true }` under
/// `forall |k| #[trigger] at(k) && ..`). Every pattern of a quantifier in
/// the scripts names a variable the quantifier binds.
#[test]
fn a_trigger_keeps_the_argument_its_function_does_not_read() {
    let tmp = std::env::temp_dir().join(format!("bmb-trigger-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let (ok, out) = verify("tests/verify/pass/trigger_index_alone.bmb", &[], Some(&tmp));
    assert!(ok, "{out}");
    let mut patterns = 0;
    for text in scripts(&tmp) {
        for (at, _) in text.match_indices(":pattern (") {
            let pattern = &text[at + ":pattern ".len()..];
            let mut depth = 0;
            let end = pattern
                .char_indices()
                .find(|(_, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .map(|(i, _)| i)
                .unwrap();
            let terms = &pattern[1..end];
            assert!(
                terms.starts_with('(') && terms.contains(' '),
                "a pattern that binds nothing: `{terms}`"
            );
            patterns += 1;
        }
    }
    assert!(patterns > 0);
    let _ = fs::remove_dir_all(&tmp);
}

/// The answers to queries that proved nothing are kept (ADR-0198): a run
/// over the cache of the one before sends the queries again and decides
/// none of them, and prints what a run without a cache prints. A query
/// that ended at the memory limit is kept too; one the backstop ended is
/// not, and an answer that would be a proof is never read from the file.
#[test]
fn a_query_that_proved_nothing_is_decided_once() {
    let tmp = std::env::temp_dir().join(format!("bmb-gate-answers-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let fail = "tests/verify/fail/proofs.bmb";
    // The solver, with a line in the log for every `(check-sat)` it is sent.
    let counted = ending_solver("    \"(check-sat)\") echo asked >> $LOG;;");
    let (path, log) = fake_solver(&tmp, "/bin/bash", &counted);
    let over = |cache: &str, env: &[(&str, &str)]| -> (String, usize) {
        let _ = fs::remove_file(&log);
        let dir = tmp.join(cache);
        let mut cmd = Command::new(common::bmb());
        cmd.current_dir(root()).envs(env.iter().copied());
        cmd.arg("verify").arg("--cache").arg(&dir).arg(fail);
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        let sent = fs::read_to_string(&log).unwrap_or_default();
        (String::from_utf8(out.stdout).unwrap(), sent.lines().count())
    };
    let logged = [("PATH", path.as_str())];
    let plain = verify(fail, &[], None).1;
    let (cold, first) = over("a", &logged);
    let (warm, second) = over("a", &logged);
    assert_eq!((&cold, &warm), (&plain, &plain));
    assert!(first > 10 && second == 0, "{first} {second}");
    let file = tmp.join("a/answers");
    let kept = fs::read_to_string(&file).unwrap();
    assert!(kept.contains(" sat ") && kept.contains(" unknown "));
    assert!(!kept.contains(" unsat"), "{kept}");

    // A file that claims proofs proves nothing.
    fs::write(&file, kept.replace(" sat ", " unsat ")).unwrap();
    let (claimed, asked) = over("a", &logged);
    assert_eq!(claimed, plain);
    assert!(asked > 0);

    // The backstop's verdict is the machine's: asked again without it.
    let (ended, _) = over("b", &[("BMB_Z3_BACKSTOP_MS", "50")]);
    assert!(ended.contains("\"backstop\":"), "{ended}");
    let kept = fs::read_to_string(tmp.join("b/answers")).unwrap();
    assert!(!kept.contains("timeout"), "{kept}");
    assert_eq!(over("b", &[]).0, plain);

    // The memory limit's is the query's, under that limit: here every
    // query ends there, in a working process and then alone.
    let ends = ending_solver("    \"(check-sat)\") echo asked >> $LOG; exit 101;;");
    let (path, _) = fake_solver(&tmp, "/bin/bash", &ends);
    let logged = [("PATH", path.as_str())];
    let (cold, first) = over("c", &logged);
    let (warm, second) = over("c", &logged);
    assert!(cold.contains("memory limit reached"), "{cold}");
    assert_eq!(cold, warm);
    assert!(first > 10 && second == 0, "{first} {second}");
    let _ = fs::remove_dir_all(&tmp);
}
