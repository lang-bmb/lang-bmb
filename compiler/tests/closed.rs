//! The closed run (experimental, on this branch only): `bmb dump closed`
//! runs a definition on the inputs of a bounded run and prints, for each
//! input that came to its end, the result and the value each `&mut`
//! parameter is left with as literals of the language. No solver runs, and
//! nothing here is the language's surface.

mod common;

use common::cli;

const UNIT: &str = r#"
#[summary("definitions a closed run prints the outputs of")]
mod c {
    enum Kind { Small, Big(u8, bool) }

    struct Pair { a: u8, k: Kind, o: Option<i8>, xs: [u8; 2] }

    spec fn twice(x: u8) -> u64 {
        x as u64 * 2
    }

    #[effects(pure)]
    #[uses(twice)]
    fn bump(p: &mut Pair, d: u8) -> (r: Result<u8, Kind>)
        requires twice(d) < 600,
        ensures r == Ok(p.a),
    {
        p.xs = [d, p.a];
        if d == 255 {
            p.k = Kind::Big(d, true);
            Err(Kind::Small)
        } else {
            p.a = d + 1;
            p.o = Some(-1);
            Ok(d)
        }
    }

    #[effects(pure)]
    fn low(x: u8) -> (r: bool)
        requires x < 2,
    {
        x == 0
    }

    #[effects(alloc)]
    fn grown(x: u8) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::new();
        v.push(x);
        v
    }
}
"#;

fn rows(defs: &[&str]) -> Vec<String> {
    let mut args = vec!["dump", "closed"];
    for d in defs {
        args.extend(["--def", d]);
    }
    let (ok, out) = cli::run(&args, &[("c.bmb".to_string(), UNIT.to_string())]);
    assert!(ok, "{out}");
    out.lines().map(str::to_string).collect()
}

/// The head of the definition as written, and each ended input with the
/// literals of its values and of what the run gave.
#[test]
fn the_outputs_are_literals_of_the_language() {
    let out = rows(&["c::bump"]);
    assert!(
        out[0].starts_with(
            "{\"def\":\"c::bump\",\"params\":[[\"p\",\"&mut Pair\"],[\"d\",\"u8\"]],\"ret\":[\"r\",\"Result<u8, Kind>\"],\"requires\":[\"twice(d) < 600\"],\"ensures\":[\"r == Ok(p.a)\"],\"uses\":\"#[uses(twice)]\",\"filtered\":false,"
        ),
        "{}",
        out[0]
    );
    // The first input: every value the least of its type.
    assert_eq!(
        out[1],
        "{\"def\":\"c::bump\",\"n\":0,\"input\":{\"p\":{\"a\":0,\"k\":{\"Small\":[]},\"o\":null,\"xs\":[0,0]},\"d\":0},\"lits\":[\"Pair { a: 0, k: Kind::Small, o: None, xs: [0, 0] }\",\"0\"],\"out\":\"ran;Ok(0);Pair { a: 1, k: Kind::Small, o: Some(-1), xs: [0, 0] };\"}"
    );
    // An input on which the other branch runs.
    assert!(
        out.iter().any(|l| l.contains("\"d\":255}")
            && l.contains("\"out\":\"ran;Err(Kind::Small);Pair { a: 0, k: Kind::Big(255, true), ")),
        "{out:?}"
    );
}

/// An executable precondition leaves inputs out by running it; a result
/// with no literal passes the definition over.
#[test]
fn a_precondition_that_runs_filters_and_a_vec_is_passed_over() {
    let out = rows(&["c::low", "c::grown"]);
    assert!(
        out[0].contains("\"filtered\":true,\"inputs\":4,"),
        "{}",
        out[0]
    );
    let ended: Vec<&String> = out.iter().filter(|l| l.contains("\"n\":")).collect();
    assert_eq!(ended.len(), 2, "{out:?}");
    assert!(ended[0].ends_with("\"input\":{\"x\":0},\"lits\":[\"0\"],\"out\":\"ran;true;\"}"));
    assert!(ended[1].ends_with("\"input\":{\"x\":1},\"lits\":[\"1\"],\"out\":\"ran;false;\"}"));
    assert_eq!(
        out.last().unwrap(),
        "{\"def\":\"c::grown\",\"skipped\":\"out\"}"
    );
}
