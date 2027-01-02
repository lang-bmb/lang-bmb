//! Every place of an expression that can hold a write, run and proved.
//!
//! The random functions of the other soundness tests hold only what their
//! generators spell: a write on the right of `&&` was in none of them, and a
//! false proof of it stayed unseen. Here each place has one small function of
//! `a: bool` whose writes the value shows. What the program prints is what the
//! proof must say, for `a` true and false: the value as a promise is proved,
//! and the promise that the value is another one is refused.
//!
//! `KINDS` names the places of each kind of expression. A new kind in
//! `ast.rs` that it does not name fails the test.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::Command;

mod common;

use common::cli;
use common::scalar::Rng;
use common::scalar::field;

/// What the functions of `PLACES` call.
const HELPERS: &str = r#" struct P { l: u32, r: u32 }
 struct H { v: Vec<u32>, n: u32 }
 #[effects(pure)]
 fn small(x: u32) -> (r: u32)
 requires x <= 2,
 ensures r == x + 1,
 { let q: u32 = 2 - x; x + 1 }
 #[effects(pure)]
 fn add(x: u32, y: u32) -> (r: u32)
 requires x <= 100, y <= 100,
 ensures r == x + y,
 { x + y }
 #[effects(pure)]
 fn bump(x: &mut u32) -> (r: u32)
 requires *x <= 10,
 ensures *x == *old(x) + 1, r == *old(x) + 1,
 { *x = *x + 1; *x }
 #[effects(pure)]
 fn pick(a: bool) -> (r: Option<u32>)
 ensures match r { None => !a, Some(y) => a && y == 3 },
 { if a { Some(3) } else { None } }
 #[effects(pure)]
 fn opt(a: bool) -> (r: Option<u32>)
 ensures match r { None => !a, Some(y) => a && y == 4 },
 { let mut x: u32 = 1; let y: u32 = add({ x = 2; x }, pick(a)?); let z: u32 = y; Some(z - 1) }
 #[effects(pure)]
 fn put(x: &mut u32, a: bool) -> ()
 requires *x <= 10,
 ensures a ==> *x == 7, !a ==> *x == *old(x),
 { if a && ({ *x = 7; true }) {} }
 #[effects(pure)]
 fn opt2(a: bool) -> (r: Option<u32>)
 ensures match r { None => !a, Some(y) => a && y == 7 }
 { let mut x: u32 = 1; let y: u32 = add(x, { x = 3; x + pick(a)? }); Some(y) }
"#;

/// A place and a body that writes there.
const PLACES: &[(&str, &str)] = &[
    ("args", "let mut x: u32 = 1; add(x, { x = 5; x })"),
    ("args2", "let mut x: u32 = 1; add({ x = 5; x }, x)"),
    ("args3", "let mut x: u32 = 1; add(x, { x = 5; 0 }) + x"),
    ("bin", "let mut x: u32 = 1; x + { x = 5; x }"),
    ("bin2", "let mut x: u32 = 1; { x = 5; 1 } + x"),
    (
        "cmp",
        "let mut x: u32 = 1; if x < { x = 5; x } { x } else { 7 }",
    ),
    (
        "cmpeq",
        "let mut x: u32 = 1; if { x = 5; x } == x { 9 } else { x }",
    ),
    (
        "notif",
        "let mut x: u32 = 1; if !(a && ({ x = 5; true })) { x } else { x + 1 }",
    ),
    (
        "nest",
        "let mut x: u32 = 1; if a && (a || ({ x = 5; true })) { x } else { 3 }",
    ),
    (
        "nest2",
        "let mut x: u32 = 1; if (a && ({ x = 5; false })) || ({ x = x + 1; true }) { x } else { 3 }",
    ),
    (
        "both",
        "let mut x: u32 = 1; let b: bool = ({ x = 2; a }) && ({ x = x + 2; true }); if b { x } else { x + 10 }",
    ),
    ("assign", "let mut x: u32 = 1; x = { x = 5; 2 } + x; x"),
    (
        "index",
        "let mut x: u32 = 1; let t: [u32; 3] = [4, 6, 8]; let mut i: usize = 0; t[{ i = 2; 1 }] + (i as u32)",
    ),
    (
        "store",
        "let mut x: u32 = 1; let mut t: [u32; 3] = [4, 6, 8]; t[{ x = 2; 1 }] = { x = x + 3; x }; t[1] * 10 + x",
    ),
    (
        "store2",
        "let mut x: u32 = 1; let mut t: [u32; 3] = [4, 6, 8]; let mut i: usize = 0; t[i] = { i = 2; 1 }; t[0] * 10 + t[2]",
    ),
    (
        "strct",
        "let mut x: u32 = 1; let p: P = P { l: { x = 5; x }, r: x }; p.l * 10 + p.r",
    ),
    (
        "strct2",
        "let mut x: u32 = 1; let p: P = P { l: { x = x + 1; x }, r: { x = x * 3; x } }; p.l * 10 + p.r",
    ),
    (
        "scrut",
        "let mut x: u32 = 1; match { x = 5; pick(a) } { None => x, Some(y) => x + y }",
    ),
    (
        "arm",
        "let mut x: u32 = 1; let z: u32 = match pick(a) { None => { x = 5; 1 }, Some(y) => { x = y; 2 } }; z * 10 + x",
    ),
    (
        "some",
        "let mut x: u32 = 1; let o: Option<u32> = Some({ x = 5; 3 }); match o { None => 0, Some(y) => y * 10 + x }",
    ),
    (
        "ret",
        "let mut x: u32 = 1; let z: u32 = add({ x = 5; x }, { if a { return x; } x = 6; x }); z",
    ),
    (
        "retand",
        "let mut x: u32 = 1; if a && ({ x = 5; if x > 2 { return 8; } true }) { x } else { x }",
    ),
    (
        "loopbrk",
        "let mut x: u32 = 1; let mut n: u32 = 3; while n > 0 invariant n <= 3, x == 1, a ==> n == 3, decreases n, { n = n - 1; if a && ({ x = 5; true }) { break; } } x",
    ),
    (
        "whilec",
        "let mut x: u32 = 1; let mut n: u32 = 3; while ({ x = 2; n > 0 }) decreases n, { n = n - 1; x = 9; } x",
    ),
    (
        "cast",
        "let mut x: u32 = 1; let y: u32 = ({ x = 5; 20 } as u8) as u32; y + x",
    ),
    (
        "neg",
        "let mut x: u32 = 1; let b: bool = !({ x = 5; a }); if b { x } else { x + 1 }",
    ),
    (
        "swap",
        "let mut x: u32 = 1; let y: u32 = std::mem::replace(&mut x, { 7 }); y * 10 + x",
    ),
    (
        "mutarg",
        "let mut x: u32 = 1; let y: u32 = add(bump(&mut x), x); y * 10 + x",
    ),
    (
        "mutarg2",
        "let mut x: u32 = 1; let y: u32 = add(x, bump(&mut x)); y * 10 + x",
    ),
    ("mutbin", "let mut x: u32 = 1; x + bump(&mut x) * 10"),
    (
        "popbin",
        "let mut v: Vec<u32> = Vec::new(); v.push(3); v.push(4); let n: usize = v.len() + { if a { v.push(1); } v.len() }; n as u32",
    ),
    (
        "popif",
        "let mut v: Vec<u32> = Vec::new(); v.push(3); match (if a { v.pop() } else { None }) { None => v.len() as u32, Some(y) => y * 10 + (v.len() as u32) }",
    ),
    (
        "quest",
        "let mut x: u32 = 1; let o: Option<u32> = opt(a); match o { None => 0, Some(y) => y }",
    ),
    (
        "shadowif",
        "let mut x: u32 = 1; if a { x = 2; } else if ({ x = 5; true }) { x = x + 1; } x",
    ),
    (
        "field",
        "let mut p: P = P { l: 1, r: 2 }; p.l = p.r + { p.r = 7; 1 }; p.l * 10 + p.r",
    ),
    (
        "fieldand",
        "let mut p: P = P { l: 1, r: 2 }; if a && ({ p.r = 7; true }) {} p.l * 10 + p.r",
    ),
    (
        "elemand",
        "let mut t: [u32; 3] = [4, 6, 8]; if a && ({ t[1] = 7; true }) {} t[1]",
    ),
    (
        "vecand",
        "let mut v: Vec<u32> = Vec::new(); v.push(3); if a || ({ v[0] = 9; true }) {} v[0]",
    ),
    (
        "arr",
        "let mut x: u32 = 1; let t: [u32; 3] = [x, { x = 5; x }, x]; t[0] * 10 + t[2]",
    ),
    (
        "repeat",
        "let mut x: u32 = 1; let t: [u32; 3] = [{ x = 5; x }; 3]; t[2] * 10 + x",
    ),
    ("recv", "let mut x: u32 = 1; ({ x = 5; x }).wrapping_add(x)"),
    ("deref", "let mut x: u32 = 1; put(&mut x, a); x"),
    (
        "brk",
        "let mut x: u32 = 1; let y: u32 = loop decreases 0, { break ({ x = 5; 2 }); }; y * 10 + x",
    ),
    (
        "forhi",
        "let mut x: u32 = 1; let z: u32 = 0; let mut s: u32 = 0; for i in { x = 2; z }..x invariant s == i, { s = s + 1; } s * 10 + x",
    ),
    (
        "unary",
        "let mut x: u32 = 1; let b: bool = !(a && ({ x = 5; true })); if b { x } else { x + 1 }",
    ),
    (
        "ibase",
        "let mut x: u32 = 1; let t: [u32; 3] = [4, 6, 8]; ({ x = 5; t })[1] * 10 + x",
    ),
    (
        "retval",
        "let mut x: u32 = 1; if a { return ({ x = 5; x }) + x; } x",
    ),
    (
        "ifblock",
        "let mut x: u32 = 1; let y: u32 = if ({ x = 5; a }) { x = x + 1; x } else { x }; y * 10 + x",
    ),
    (
        "letsame",
        "let mut x: u32 = 1; let y: u32 = x + ({ let z: u32 = x; x = z + 3; z }); y * 10 + x",
    ),
    (
        "pushlen",
        "let mut v: Vec<u32> = Vec::new(); v.push(3); v.push(v.len() as u32); v[1] * 10 + v[0]",
    ),
    (
        "vset",
        "let mut v: Vec<u32> = Vec::new(); v.push(3); v[0] = { v.push(5); v.len() as u32 }; v[0] * 10 + v[1]",
    ),
    (
        "andor",
        "let mut x: u32 = 1; let b: bool = a && ({ x = 5; true }) || ({ x = x + 2; false }); if b { x } else { x + 20 }",
    ),
    (
        "while2",
        "let mut x: u32 = 1; let mut n: u32 = 2; while n > 0 && ({ x = x + 1; a }) invariant n <= 2, x + n == 3, a || n == 2, decreases n, { n = n - 1; } x * 10 + n",
    ),
    (
        "early",
        "let mut x: u32 = 1; let y: u32 = x + { if a { x = 5; return x; } 2 }; y * 10 + x",
    ),
    (
        "qarg",
        "let mut x: u32 = 1; let o: Option<u32> = opt2(a); match o { None => 0, Some(y) => y }",
    ),
];

/// The kinds of expression that hold another one, and the places that write in it.
const KINDS: &[(&str, &[&str])] = &[
    ("Call", &["args", "mutarg"]),
    ("Method", &["recv", "pushlen", "popbin"]),
    ("Index", &["index", "ibase", "store2"]),
    ("Unary", &["neg", "unary"]),
    ("Binary", &["bin", "bin2", "cmp", "nest", "both", "vecand"]),
    ("Ref", &["swap", "mutbin"]),
    ("If", &["ifblock", "shadowif", "popif"]),
    ("Block", &["letsame", "early"]),
    ("Array", &["arr"]),
    ("Repeat", &["repeat"]),
    ("StructLit", &["strct", "strct2"]),
    ("Deref", &["deref"]),
    ("Field", &["field", "fieldand"]),
    ("Match", &["scrut", "arm"]),
    ("Return", &["ret", "retval"]),
    ("Try", &["quest", "qarg"]),
    ("Loop", &["loopbrk", "whilec", "while2"]),
    ("Break", &["brk"]),
    ("Range", &["forhi"]),
];

/// The kinds that hold no expression that runs: names and literals, what only
/// a specification has, and the closure, which is lowered to a function.
const NO_PLACE: &[&str] = &[
    "Int", "Float", "ByteLit", "ByteStr", "StrLit", "CharLit", "Bool", "Unit", "Var", "Path",
    "Continue", "Error", "Old", "Quant", "Trigger", "Closure",
];

#[test]
fn every_kind_has_a_place() {
    let ast = include_str!("../src/ast.rs");
    let body = ast.split("pub enum ExprKind {\n").nth(1).unwrap();
    let body = body.split("\n}\n").next().unwrap();
    let mut kinds = 0;
    for line in body.lines() {
        let Some(name) = line
            .strip_prefix("    ")
            .filter(|l| l.starts_with(char::is_uppercase))
        else {
            continue;
        };
        let name: String = name.chars().take_while(|c| c.is_alphanumeric()).collect();
        kinds += 1;
        assert!(
            NO_PLACE.contains(&name.as_str()) || KINDS.iter().any(|(k, _)| *k == name),
            "ExprKind::{name} has no place here: add a function to PLACES that writes in it"
        );
    }
    assert_eq!(kinds, KINDS.len() + NO_PLACE.len());
    for (kind, places) in KINDS {
        for p in *places {
            assert!(PLACES.iter().any(|(n, _)| n == p), "{kind}: no place `{p}`");
        }
    }
}

fn function(name: &str, body: &str, clause: &str) -> String {
    let effect = if body.contains("Vec") {
        "alloc"
    } else {
        "pure"
    };
    format!(
        "    #[effects({effect})]\n    fn {name}(a: bool) -> (r: u32)\n{clause}    {{ {body} }}\n"
    )
}

fn module(functions: &str) -> String {
    format!("#[summary(\"places\")]\nmod m {{\n{HELPERS}{functions}}}\n")
}

/// What `verify` says of each function of `src`.
fn statuses(src: &str) -> BTreeMap<String, String> {
    let (_, out) = cli::run(&["verify"], &[("p.bmb".to_string(), src.to_string())]);
    out.lines()
        .filter_map(|l| {
            let def = field(l, "def")?.strip_prefix("m::")?;
            Some((def.to_string(), field(l, "status")?.to_string()))
        })
        .collect()
}

/// Runs each function for `a` true and false and asks the proof about what
/// was printed. The names of those whose value is not proved.
fn judge(places: &[(String, String)]) -> Vec<String> {
    let mut src = String::new();
    let mut calls = String::new();
    for (name, body) in places {
        src.push_str(&function(name, body, ""));
        for a in [true, false] {
            let _ = writeln!(calls, "        print_i64(m::{name}({a}) as i64);");
        }
    }
    let src = format!(
        "{}\n#[summary(\"run\")]\nmod app {{\n    #[effects(alloc, io)]\n    fn main() -> () {{\n{calls}    }}\n}}\n",
        module(&src)
    );
    let dir = cli::fresh_dir();
    let files = [("p.bmb".to_string(), src)];
    let out = cli::emit_llvm(&files, &dir, None, true);
    let ir = out.ir.unwrap_or_else(|| panic!("{}", out.output));
    let exe = dir.join("p");
    cli::build(&ir, &exe).unwrap();
    let run = Command::new(&exe).output().unwrap();
    assert!(run.status.success());
    let printed = String::from_utf8(run.stdout).unwrap();
    let values: Vec<&str> = printed.lines().collect();
    assert_eq!(values.len(), 2 * places.len());

    let (mut right, mut wrong) = (String::new(), String::new());
    for ((name, body), v) in places.iter().zip(values.chunks(2)) {
        let (t, f) = (v[0], v[1]);
        let says = format!("        ensures a ==> r == {t}, !a ==> r == {f},\n");
        right.push_str(&function(name, body, &says));
        let not = format!("        ensures a ==> r != {t},\n");
        wrong.push_str(&function(&format!("{name}_if"), body, &not));
        let not = format!("        ensures !a ==> r != {f},\n");
        wrong.push_str(&function(&format!("{name}_not"), body, &not));
    }
    let right = statuses(&module(&right));
    let wrong = statuses(&module(&wrong));
    for (name, body) in places {
        for end in ["if", "not"] {
            let status = &wrong[&format!("{name}_{end}")];
            assert_ne!(
                status, "verified",
                "a false promise of `{name}` is proved: {body}"
            );
        }
    }
    let proved = |n: &String| right[n] == "verified";
    places
        .iter()
        .map(|(n, _)| n.clone())
        .filter(|n| !proved(n))
        .collect()
}

#[test]
fn the_proof_says_what_the_program_prints() {
    let places: Vec<(String, String)> = PLACES
        .iter()
        .map(|(n, b)| (n.to_string(), b.to_string()))
        .collect();
    assert_eq!(
        judge(&places),
        Vec::<String>::new(),
        "what these return is not proved"
    );
}

/// Places with a hole `%` for a `u32`; `#` is a number that no other name has.
const NUMBER: &[&str] = &[
    "add(%, x)",
    "add(x, %)",
    "(% + x)",
    "(x + %)",
    "{ x = %; x + 1 }",
    "{ x = x + %; x }",
    "{ let q#: u32 = %; q# + x }",
    "(if % < 4 { x } else { x + 1 })",
    "(if a { % } else { x })",
    "(if a { x } else { % })",
    "{ let t#: [u32; 3] = [x, %, x]; t#[0] + t#[1] * 2 + t#[2] }",
    "{ let t#: [u32; 2] = [4, 6]; let i#: u32 = %; t#[({ x = x + 1; i# } & 1) as usize] + x }",
    "{ let mut t#: [u32; 2] = [4, 6]; t#[({ x = x + 1; x } & 1) as usize] = %; t#[0] + t#[1] * 2 }",
    "{ let p#: P = P { l: %, r: x }; p#.l * 2 + p#.r }",
    "{ let p#: P = P { l: x, r: % }; p#.l * 2 + p#.r }",
    "(match Some(%) { None => 0, Some(y#) => y# + x })",
    "(match pick(a) { None => %, Some(y#) => y# + x })",
    "(match pick(a) { None => x, Some(y#) => y# + % })",
    "{ let q#: u32 = %; add(add(x, 0), bump(&mut x)) + q# }",
    "{ if a { return %; } x }",
    "{ let z#: u32 = %; if z# > 5 { x = z#; } x }",
    "((% as u64) as u32)",
    "(loop decreases 0, { break (%); })",
    "(x + loop decreases 0, { x = %; break x; })",
];

/// Places with a hole for a `bool`.
const TRUTH: &[&str] = &[
    "(if % { x } else { x + 7 })",
    "(if a && % { x } else { x + 7 })",
    "(if % && a { x } else { x + 7 })",
    "(if a || % { x } else { x + 7 })",
    "(if % || a { x } else { x + 7 })",
    "(if !(a && %) { x } else { x + 7 })",
    "(if !(!a || %) { x } else { x + 7 })",
    "(if % == a { x } else { x + 7 })",
    "(if a != % { x } else { x + 7 })",
    "(if a && % && x > 2 { x } else { x + 7 })",
    "(if (a || %) && x < 6 { x } else { x + 7 })",
    "(if a { x + 3 } else if % { x } else { x + 7 })",
    "{ let b#: bool = a && %; if b# { x } else { x + 7 } }",
];

/// What stands in the innermost hole: it writes, and may leave the function.
const LEAVES: &[&str] = &[
    "{ x = x + 2; x }",
    "{ if a { return x + 40; } x = 6; x }",
    "{ if !a { return x + 30; } x = x + 3; x - 1 }",
    "{ x = 3; if a { return x; } x - 2 }",
    "{ let g#: u32 = match pick(a) { None => { return x + 9; }, Some(y#) => y# }; x = g# + 1; g# }",
];

/// A place in a place in a place, by chance: what the fixed list above holds
/// one at a time. Of 219 functions of this kind the compiler that took the
/// right side of `&&` for evaluated proved 53 false promises.
fn nested(rng: &mut Rng, leaves: &[&str]) -> String {
    let mut names = 0;
    let mut fill = |shape: &str, hole: &str| {
        names += 1;
        shape.replace('%', hole).replace('#', &names.to_string())
    };
    let mut e = fill(leaves[rng.below(leaves.len())], "");
    for _ in 0..1 + rng.below(3) {
        let k = rng.below(NUMBER.len() + TRUTH.len());
        e = if k < NUMBER.len() {
            fill(NUMBER[k], &e)
        } else if rng.chance(50) {
            fill(TRUTH[k - NUMBER.len()], &format!("({e} < 6)"))
        } else {
            fill(
                TRUTH[k - NUMBER.len()],
                &format!("({{ x = x + 1; {e} > 3 }})"),
            )
        };
    }
    format!("let mut x: u32 = 1; let w: u32 = {e}; w * 10 + x")
}

#[test]
fn a_place_in_a_place() {
    let read = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let rounds = read("BMB_SOUND_ITERS").unwrap_or(1).div_ceil(50);
    let start = read("BMB_SOUND_SEED").unwrap_or(1);
    for seed in start..start + rounds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let places: Vec<(String, String)> = (0..120)
            .map(|k| (format!("f{k}"), nested(&mut rng, LEAVES)))
            .collect();
        // A loop forgets what it writes: nothing is asked of its proof.
        for name in judge(&places) {
            let (_, body) = places.iter().find(|(n, _)| *n == name).unwrap();
            assert!(
                body.contains("loop"),
                "seed {seed}: `{name}` is not proved: {body}"
            );
        }
    }
}

/// What may stop the program: a difference below zero, an element that is not
/// there, a division by zero, a sum too large, a call that asks for more.
const STOPS: &[&str] = &[
    "(x - 2)",
    "{ x = 0; x - 1 }",
    "{ let u#: [u32; 3] = [1, 2, 3]; u#[x as usize] }",
    "(12 / (x - 1))",
    "(if a { x - 3 } else { x })",
    "{ x = x + 2; let u#: [u32; 3] = [1, 2, 3]; u#[x as usize] }",
    "small(x)",
    "{ x = x * 3; small(x) }",
    "{ if a { return small(x); } x = 2; small(x) }",
    "{ if a { x = 5; } x - 4 }",
    "{ x = 3; if a { return x; } x - 4 }",
    "(u32::MAX - x + 1)",
];

/// What moves, takes out and puts back: `v` is a vector that the function
/// holds, `{ x }` the value of the place.
const OWNERS: &[&str] = &[
    "{ v.push(x); x = x + 1; v.len() as u32 }",
    "{ let o#: Vec<u32> = std::mem::replace(&mut v, Vec::new()); x = x + (o#.len() as u32); v.len() as u32 }",
    "(match v.pop() { None => x, Some(y#) => { x = x + 2; y# } })",
    "{ let o#: Vec<u32> = v; v = Vec::new(); v.push(7); (o#.len() as u32) + x }",
    "{ if a { v = Vec::new(); } v.push(2); v[0] }",
    "{ let h#: H = H { v: v, n: x }; x = h#.n + 1; v = h#.v; x }",
    "{ let b#: Box<u32> = Box::new(x); x = *b# + 1; *b# }",
    "{ let o#: Vec<u32> = v.clone(); v.push(5); o#.len() as u32 }",
    "{ let o#: Option<Vec<u32>> = if a { Some(v) } else { None }; v = match o# { None => Vec::new(), Some(w#) => w# }; v.len() as u32 }",
    "{ let o#: Vec<u32> = v; if a { v = o#; return x + 50; } v = o#; v.push(3); x }",
];

#[test]
fn a_place_that_owns() {
    let start = std::env::var("BMB_SOUND_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1);
    let mut rng = Rng(start.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let places: Vec<(String, String)> = (0..120)
        .map(|k| {
            let body = nested(&mut rng, OWNERS).replace(
                "let w: u32",
                "let mut v: Vec<u32> = Vec::new(); v.push(4); let w: u32",
            );
            let body = format!(
                "{body} + (v.len() as u32) * 1000 + (if v.len() > 0 {{ v[0] * 100 }} else {{ 0 }})"
            );
            (format!("f{k}"), body)
        })
        .collect();
    for name in judge(&places) {
        let (_, body) = places.iter().find(|(n, _)| *n == name).unwrap();
        assert!(body.contains("loop"), "`{name}` is not proved: {body}");
    }
}

/// What is moved away in a place and not put back is gone behind it, also
/// when only one way through the function moves it.
#[test]
fn a_place_that_takes() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 | 1);
    let takers = [
        "{ let o#: Vec<u32> = v; o#.len() as u32 }",
        "{ if a { let o#: Vec<u32> = v; x = o#.len() as u32; } x }",
        "{ let h#: H = H { v: v, n: x }; h#.n }",
        "(match Some(v) { None => 0, Some(o#) => o#.len() as u32 })",
    ];
    let bodies: Vec<String> = (0..120)
        .map(|_| {
            let body = nested(&mut rng, &takers).replace(
                "let w: u32",
                "let mut v: Vec<u32> = Vec::new(); v.push(4); let w: u32",
            );
            format!("{body} + (v.len() as u32)")
        })
        .collect();
    let functions: String = (bodies.iter().enumerate())
        .map(|(k, body)| function(&format!("f{k}"), body, ""))
        .collect();
    let src = module(&functions);
    let (_, out) = cli::run(&["check"], &[("p.bmb".to_string(), src.clone())]);
    let refused: Vec<usize> = (out.lines())
        .filter(|l| field(l, "code") == Some("E0413"))
        .filter_map(|l| l.split("\"line\":").nth(1)?.split(',').next()?.parse().ok())
        .collect();
    for body in &bodies {
        let at = 1 + src.lines().position(|l| l.contains(body.as_str())).unwrap();
        // A way that moves and then returns does not come to the reading.
        assert!(
            refused.contains(&at) || body.contains("return"),
            "the moved `v` is read: {body}"
        );
    }
}

/// A function is proved exactly when it stops for neither value of `a`: a
/// proof says that the program does not stop, and the checks say when it does.
#[test]
fn a_place_that_may_stop() {
    let start = std::env::var("BMB_SOUND_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1);
    let mut rng = Rng(start.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let places: Vec<(String, String)> = (0..120)
        .map(|k| (format!("f{k}"), nested(&mut rng, STOPS)))
        .collect();
    let (mut src, mut calls) = (String::new(), String::new());
    for (k, (name, body)) in places.iter().enumerate() {
        src.push_str(&function(name, body, ""));
        for (j, a) in [true, false].into_iter().enumerate() {
            let n = 2 * k + j + 2;
            let _ = writeln!(
                calls,
                "        if n == {n} {{ print_i64(m::{name}({a}) as i64); }}"
            );
        }
    }
    let proved = statuses(&module(&src));
    let src = format!(
        "{}\n#[summary(\"run\")]\nmod app {{\n    #[effects(alloc, io, nondet)]\n    fn main() -> () {{\n        let n: usize = std::env::args().len();\n{calls}    }}\n}}\n",
        module(&src)
    );
    let dir = cli::fresh_dir();
    let out = cli::emit_llvm(&[("p.bmb".to_string(), src)], &dir, None, true);
    let ir = out.ir.unwrap_or_else(|| panic!("{}", out.output));
    let exe = dir.join("p");
    cli::build(&ir, &exe).unwrap();
    let mut stopped = 0;
    for (k, (name, body)) in places.iter().enumerate() {
        let stops = [0, 1].into_iter().any(|j| {
            let args = vec!["x"; 2 * k + j + 1];
            !Command::new(&exe)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        });
        stopped += usize::from(stops);
        let verified = proved[name] == "verified";
        assert!(!(stops && verified), "`{name}` is proved and stops: {body}");
        // A loop forgets what it writes: its refusal says nothing.
        assert!(
            stops || verified || body.contains("loop"),
            "`{name}` never stops and is not proved: {body}"
        );
    }
    assert!(stopped > 20 && stopped < 100, "{stopped} of 120 stop");
}
