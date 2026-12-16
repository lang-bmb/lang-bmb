//! The bounded run (ADR-0194, proposed): `bmb verify --bounded-run` runs a
//! definition that has an undecided obligation on small inputs and reports
//! the input a check stops on. Experimental: the flag is not in the usage
//! text and nothing here is the language's surface.

mod common;

use common::cli;

const UNIT: &str = r#"
#[summary("definitions with an undecided obligation")]
mod c {
    spec fn cnt(xs: &[u8], n: usize) -> u64
        decreases n,
    {
        if n == 0 { 0 } else { cnt(xs, n - 1) + 100 }
    }

    #[effects(pure)]
    #[uses(cnt)]
    fn tally(xs: &[u8]) -> (r: u8)
        ensures r == cnt(xs, xs.len()),
    {
        let mut i: usize = 0;
        let mut s: u8 = 0;
        while i < xs.len()
            invariant i <= xs.len(),
            invariant s == cnt(xs, i),
            decreases xs.len() - i,
        {
            s = s + 100;
            i = i + 1;
        }
        s
    }

    #[effects(pure)]
    fn pick(xs: &[u8], k: usize) -> (r: u8)
        requires k < 4,
    {
        tally(xs) + xs[k]
    }

    #[effects(pure)]
    #[uses(cnt)]
    fn guarded(xs: &[u8]) -> (r: u8)
        requires cnt(xs, xs.len()) <= 200,
    {
        tally(xs) + 1
    }

    #[effects(io)]
    fn loud(xs: &[u8]) -> (r: u8) {
        print_i64(1);
        tally(xs) + 1
    }

    #[effects(pure)]
    fn wide<T>(x: T, xs: &[u8]) -> (r: u8) {
        tally(xs) + 1
    }

    #[effects(pure)]
    fn odd(f: f64, xs: &[u8]) -> (r: u8) {
        tally(xs) + 1
    }

    #[effects(pure)]
    fn drag(xs: &[u8], n: u64) -> (r: u8) {
        let mut i: u64 = 0;
        while i < n
            invariant i <= n,
            decreases n - i,
        {
            i = i + 1;
        }
        tally(xs) + 1
    }
}
"#;

fn unit() -> Vec<(String, String)> {
    vec![("c.bmb".to_string(), UNIT.to_string())]
}

fn row<'a>(out: &'a str, def: &str) -> &'a str {
    let key = format!("{{\"def\":\"{def}\"");
    out.lines()
        .find(|l| l.starts_with(&key))
        .unwrap_or_else(|| panic!("no row of {def} in\n{out}"))
}

/// The stop is reported on the undecided obligation it belongs to, with the
/// first input in the order of the enumeration; a stop inside a callee goes
/// to the row of the definition that was run.
#[test]
fn a_stop_is_reported_where_it_belongs() {
    let (ok, out) = cli::run(
        &[
            "verify",
            "--bounded-run",
            "--def",
            "c::tally",
            "--def",
            "c::pick",
        ],
        &unit(),
    );
    assert!(!ok);
    let own = out
        .lines()
        .find(|l| l.contains("\"code\":\"E0811\"") && l.contains("in `c::tally`"))
        .expect("the undecided overflow of tally");
    assert!(own.contains("\"obligation\":\"E0803\",\"run\":{\"input\":{\"xs\":[0,0,0]},\"check\":\"E0803\",\"complete\":true}"), "{own}");
    assert!(
        own.contains("; a run stops at this check on the input {\\\"xs\\\":[0,0,0]}"),
        "{own}"
    );
    assert!(
        row(&out, "c::tally").ends_with(",\"run\":{\"inputs\":585,\"complete\":true}}"),
        "{out}"
    );
    // pick: the index and the sum stop in pick itself, the overflow in tally.
    let pick = row(&out, "c::pick");
    assert!(
        pick.contains("\"run\":{\"inputs\":4096,\"complete\":false}"),
        "{pick}"
    );
    assert!(
        pick.contains("\"run_other\":[{\"def\":\"c::tally\",\"check\":\"E0803\""),
        "{pick}"
    );
    assert!(
        pick.contains("\"input\":{\"xs\":[0,0,0],\"k\":0}"),
        "{pick}"
    );
    let index = out
        .lines()
        .find(|l| l.contains("index may be out of bounds in `c::pick`"))
        .expect("the undecided index of pick");
    assert!(
        index.contains(
            "\"run\":{\"input\":{\"xs\":[],\"k\":0},\"check\":\"E0805\",\"complete\":false}"
        ),
        "{index}"
    );
    assert!(!out.contains("run_internal"), "{out}");
}

/// Without the flag nothing of a run is in the output, and the flag changes
/// nothing but what it adds: the same rows and diagnostics up to the added
/// keys and sentence.
#[test]
fn the_flag_only_adds() {
    let (_, plain) = cli::run(&["verify", "--def", "c::tally"], &unit());
    assert!(!plain.contains("run"), "{plain}");
    let (_, with) = cli::run(&["verify", "--bounded-run", "--def", "c::tally"], &unit());
    let stripped = with
        .replace(
            ",\"run\":{\"input\":{\"xs\":[0,0,0]},\"check\":\"E0803\",\"complete\":true}",
            "",
        )
        .replace(
            "; a run stops at this check on the input {\\\"xs\\\":[0,0,0]}",
            "",
        )
        .replace(",\"run\":{\"inputs\":585,\"complete\":true}", "");
    assert_eq!(stripped, plain);
    let (_, again) = cli::run(&["verify", "--bounded-run", "--def", "c::tally"], &unit());
    assert_eq!(with, again);
}

/// What is passed over says why, and a run that uses up its steps says so.
#[test]
fn what_is_not_run_says_why() {
    let defs = ["c::loud", "c::wide", "c::odd", "c::drag"];
    let mut args = vec!["verify", "--bounded-run"];
    for d in defs {
        args.extend(["--def", d]);
    }
    let (_, out) = cli::run(&args, &unit());
    assert!(
        row(&out, "c::loud").ends_with(",\"skipped\":\"effects\"}"),
        "{out}"
    );
    assert!(
        row(&out, "c::wide").ends_with(",\"skipped\":\"generic\"}"),
        "{out}"
    );
    assert!(
        row(&out, "c::odd").ends_with(",\"skipped\":\"type\"}"),
        "{out}"
    );
    let drag = row(&out, "c::drag");
    assert!(drag.contains("\"fuel\":1000000,\"fuel_inputs\":"), "{drag}");
    assert!(
        drag.contains("\"run_other\":[{\"def\":\"c::tally\""),
        "{drag}"
    );
}

/// `bmb dump run`: the plan of each executable definition, with no solver
/// and no build.
#[test]
fn the_plan_is_dumped() {
    let (ok, out) = cli::run(&["dump", "run"], &unit());
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "{\"def\":\"c::tally\",\"inputs\":585,\"complete\":true}\n\
         {\"def\":\"c::pick\",\"inputs\":4096,\"complete\":false}\n\
         {\"def\":\"c::guarded\",\"skipped\":\"requires\"}\n\
         {\"def\":\"c::loud\",\"skipped\":\"effects\"}\n\
         {\"def\":\"c::wide\",\"skipped\":\"generic\"}\n\
         {\"def\":\"c::odd\",\"skipped\":\"type\"}\n\
         {\"def\":\"c::drag\",\"inputs\":4096,\"complete\":false}\n"
    );
}

/// A program that holds a child process somewhere else still builds its
/// driver: the drop glue of a type the driver's code does not drop is not
/// in the build (it calls a part of the runtime that is only there with
/// `std::process::spawn`).
#[test]
fn a_program_with_a_child_process_elsewhere_is_run() {
    let more = r#"
    #[effects(alloc, io, nondet)]
    fn wait(c: std::process::Child) -> () {
        match c.wait() {
            Ok(s) => print_i64(i64::try_from(s).unwrap()),
            Err(e) => print_str(e.message.as_str()),
        }
    }

    #[effects(alloc, io, nondet)]
    fn start(prog: &str, args: &[String]) -> () {
        match std::process::spawn(prog, args, std::process::Stdio::Inherit) {
            Ok(child) => wait(child),
            Err(e) => print_str(e.message.as_str()),
        }
    }
}
"#;
    let at = UNIT.rfind('}').expect("the unit's closing brace");
    let text = format!("{}{more}", &UNIT[..at]);
    let files = vec![("c.bmb".to_string(), text)];
    let (_, out) = cli::run(&["verify", "--bounded-run", "--def", "c::tally"], &files);
    assert!(
        row(&out, "c::tally").ends_with(",\"run\":{\"inputs\":585,\"complete\":true}}"),
        "{out}"
    );
}

/// The elements of a byte sequence are chosen among sixteen values, the
/// constants of the body first: with sixteen there are more sequences of at
/// most three than a definition has inputs, and the plan says it was cut.
#[test]
fn sixteen_values_fill_a_byte() {
    let text = r#"
#[summary("a body with many byte constants")]
mod h {
    #[effects(pure)]
    fn digit(b: u8) -> (r: u8) {
        if b == 48 || b == 57 || b == 65 || b == 70 || b == 97 || b == 102 || b == 37 {
            1
        } else if b == 10 || b == 20 || b == 30 || b == 40 || b == 50 || b == 60 || b == 80 {
            2
        } else {
            0
        }
    }

    #[effects(pure)]
    fn first(xs: &[u8]) -> (r: u8) {
        if xs.len() == 0 { 0 } else { digit(xs[0]) }
    }
}
"#;
    let files = vec![("h.bmb".to_string(), text.to_string())];
    let (ok, out) = cli::run(&["dump", "run"], &files);
    assert!(ok, "{out}");
    // `digit`: eight values of its own parameter. `first`: 1 + 16 + 256 +
    // 4096 sequences, cut at 4096.
    assert_eq!(
        out,
        "{\"def\":\"h::digit\",\"inputs\":8,\"complete\":true}\n\
         {\"def\":\"h::first\",\"inputs\":4096,\"complete\":false}\n"
    );
}
