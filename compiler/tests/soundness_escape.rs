//! Soundness fuzzing of escapes (ADR-0029 §8).
//!
//! Random integer functions (`common::scalar`) are mixed with escapes whose
//! trusted facts may be false:
//!
//! - `a*`: `assume(q(x, y))` at the top of the body, `q` a random predicate
//!   (often a box the inputs leave);
//! - `e*`: `#[external_body]`, whose random body may break its `ensures`;
//! - `c*`: callers of a plain `f*` or an external `e*` on their own inputs,
//!   with the callee's precondition assumed, so the call's obligation and the
//!   callee's checks rest on a fact that may be false (§4, downward
//!   propagation). Some of them pass the callee to `app`, which calls it
//!   through its bound: what a checked definition reaches includes the
//!   function of every impl a bound may choose. Some pass a closure that
//!   calls it on what it captured: the closure's proof starts from the fact,
//!   or from an `assert` or a lemma's precondition that only the fact
//!   proves. Some call it in a loop whose invariant is the fact, and some
//!   through a trait of the program's own, whose contract the callee breaks.
//!
//! - `h*`: the caller of an `#[external_body]` function that returns a struct
//!   with a type invariant, or leaves one behind `&mut`, which may break it:
//!   what the caller concludes from the invariant may be false. Or one that
//!   returns a text longer than its `ensures` says.
//!
//! Properties, against an interpreter that ignores `assume` and runs every
//! body as written:
//!
//! 1. a `proved` definition (verified, no `trust` key) never faults and meets
//!    its postcondition on any input its precondition admits, whatever the
//!    trusted facts are (a caller, when its callee did not fail);
//! 2. deleting every `assume` leaves the set of `proved` definitions as it
//!    is (the first pass does not see trusted facts, §2);
//! 3. both builds print what the interpreter computes, and a call the
//!    interpreter says faults traps in both (`common::trap`): a false fact
//!    ends in a trap, never in a wrong value;
//! 4. in the IR of the definitions alone (no `main` joining them into one
//!    call component), an `assumed` or `external` definition and everything
//!    a checked definition calls carry no `; proved` (no check was removed).
//!
//! It drives the `bmb` command line (`common::cli`).
//! `BMB_SOUND_ITERS` raises the number of batches.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::process::Command;

mod common;

use common::cli;
use common::scalar::*;
use common::trap;

#[derive(Default)]
struct Stats {
    defs: usize,
    proved: usize,
    assumed: usize,
    external: usize,
    proved_runs: usize,
    compiled_runs: usize,
    traps: usize,
    checked_bodies: usize,
    closures: usize,
    asserted: usize,
    /// Callers per `HOWS`, then the holders and the texts: made, and
    /// proved by a trusted fact.
    shapes: [(usize, usize); 9],
}

const RATIONALE: &str =
    "        #[rationale(kind = solver_limit, hash = \"0000000000000000\", \"fuzz\")]\n";

/// What a definition is, for rendering and for the interpreter.
enum Kind {
    /// A plain function.
    Plain,
    /// `assume(q(x, y))` first.
    Assume(P),
    /// `#[external_body]`.
    External,
    /// `assume(callee_pre(x, y)); let v: i64 = callee(x, y);` then `body`
    /// over `x`, `y`, `v` (`Func::body`); the index is into the batch.
    Caller(usize, How),
    /// `v` is the field of a struct whose invariant is `lo <= v && v <= hi`,
    /// made from `x` as it is by an external function: returned, or with
    /// `true` written behind `&mut`. Then `body` over `x`, `y`, `v`.
    Holder(i64, i64, bool),
    /// `v` is the length of a text of `x & 7` bytes an external function
    /// returns, whose `ensures` says at most this. Then `body`.
    Text(i64),
}

/// How a caller reaches its callee.
#[derive(Clone, Copy, PartialEq)]
enum How {
    /// `callee(x, y)`.
    Direct,
    /// `app::<_>(callee, x, y)`.
    Item,
    /// `app::<_>(move |a, b| .. { callee(x, y) }, x, y)`.
    Closure,
    /// `Closure` after `assert(callee_pre(x, y))`.
    Asserted,
    /// `Closure` after a lemma that requires `callee_pre(x, y)`.
    Lemma,
    /// Inside a loop with the invariant `callee_pre(x, y)`.
    Loop,
    /// Through a trait whose `impl` calls it.
    Trait,
}

const HOWS: [How; 7] = [
    How::Asserted,
    How::Direct,
    How::Lemma,
    How::Item,
    How::Loop,
    How::Closure,
    How::Trait,
];

impl How {
    fn makes_closure(self) -> bool {
        matches!(self, How::Closure | How::Asserted | How::Lemma)
    }
}

/// Calls the function it is given: the call names a trait's method.
const APP: &str = "    #[effects(panic)]
    fn app<F: Fn(i64, i64) -> i64>(f: F, x: i64, y: i64) -> (r: i64)
        requires f.requires(x, y),
        ensures f.ensures(x, y, r),
    {
        f(x, y)
    }

";

struct Def {
    f: Func,
    kind: Kind,
}

impl Def {
    fn has_escape(&self) -> bool {
        !matches!(self.kind, Kind::Plain)
    }

    /// The source. `assumes` false leaves every `assume` out (property 2).
    fn text(&self, defs: &[Def], assumes: bool) -> String {
        let n = &self.f.name;
        let plain = self.f.text();
        let effects = if self.has_escape() { "panic" } else { "pure" };
        let effects = if matches!(self.kind, Kind::Text(_)) {
            "alloc, panic"
        } else {
            effects
        };
        let mut t = plain.replace("#[effects(pure)]", &format!("#[effects({effects})]"));
        let head = "\n    {\n";
        let at = t.find(head).expect("a body") + head.len();
        match &self.kind {
            Kind::Plain => {}
            Kind::Assume(q) => {
                let spec = format!(
                    "    spec fn {n}_q(x: i64, y: i64) -> bool {{ {} }}\n\n",
                    p_text(q)
                );
                let body = if assumes {
                    format!("{RATIONALE}        assume({n}_q(x, y));\n")
                } else {
                    String::new()
                };
                t.insert_str(at, &body);
                t = t.replace(
                    &format!("#[uses({n}_pre, {n}_post)]"),
                    &format!("#[uses({n}_pre, {n}_post, {n}_q)]"),
                );
                t.insert_str(0, &spec);
            }
            Kind::External => {
                t = t.replace(
                    "    #[effects(panic)]",
                    "    #[rationale(kind = boundary, hash = \"0000000000000000\", \"fuzz\")]\n    #[external_body]\n    #[effects(panic)]",
                );
            }
            Kind::Caller(j, how) => {
                let g = &defs[*j].f.name;
                let mut body = String::new();
                if assumes {
                    let _ = writeln!(body, "{RATIONALE}        assume({g}_pre(x, y));");
                }
                if *how == How::Asserted {
                    let _ = writeln!(body, "        assert({g}_pre(x, y));");
                }
                if *how == How::Lemma {
                    let _ = writeln!(body, "        proof {{ {n}_lem(x, y); }}");
                }
                let call = match how {
                    How::Loop => "0".to_string(),
                    How::Trait => format!("{n}_via::<T{n}>(&T{n} {{ u: 0 }}, x, y)"),
                    How::Direct => format!("{g}(x, y)"),
                    How::Item => format!("app::<_>({g}, x, y)"),
                    How::Closure | How::Asserted | How::Lemma => format!(
                        "app::<_>(move |a: i64, b: i64| -> (w: i64) ensures {g}_post(x, y, w), {{ {g}(x, y) }}, x, y)"
                    ),
                };
                let mutable = if *how == How::Loop { "mut " } else { "" };
                let _ = writeln!(body, "        let {mutable}v: i64 = {call};");
                if *how == How::Loop {
                    let _ = writeln!(
                        body,
                        "        let mut j: usize = 0;\n        while j < 2\n            invariant {g}_pre(x, y), j <= 2, j == 0 || {g}_post(x, y, v),\n            decreases 2 - j,\n        {{\n            v = {g}(x, y);\n            j = j + 1;\n        }}"
                    );
                }
                t.insert_str(at, &body);
                t = t.replace(
                    &format!("#[uses({n}_pre, {n}_post)]"),
                    &format!("#[uses({n}_pre, {n}_post, {g}_pre, {g}_post)]"),
                );
                let clauses = format!("requires {g}_pre(x, y),\n        ensures {g}_post(x, y, r)");
                let head = "x: i64, y: i64) -> (r: i64)\n        ";
                let uses = format!("    #[effects(panic)]\n    #[uses({g}_pre, {g}_post)]\n");
                match how {
                    How::Lemma => t.insert_str(0, &format!(
                        "    proof fn {n}_lem(x: i64, y: i64)\n        requires {g}_pre(x, y),\n        ensures {g}_pre(x, y),\n    {{\n    }}\n\n"
                    )),
                    How::Trait => t.insert_str(0, &format!(
                        "    struct T{n} {{ u: i64 }}\n\n    trait R{n} {{\n    #[effects(panic)]\n    fn m(self: &Self, {head}{clauses};\n    }}\n\n    impl R{n} for T{n} {{\n{uses}    fn m(self: &T{n}, {head}{clauses},\n    {{\n        {g}(x, y)\n    }}\n    }}\n\n{uses}    fn {n}_via<T: R{n}>(t: &T, {head}{clauses},\n    {{\n        t.m(x, y)\n    }}\n\n"
                    )),
                    _ => {}
                }
            }
            Kind::Text(hi) => {
                t.insert_str(
                    at,
                    &format!(
                        "        let w: String = {n}_mk(x);\n        let v: i64 = w.len() as i64;\n"
                    ),
                );
                t.insert_str(0, &format!(
                    "    #[rationale(kind = boundary, hash = \"0000000000000000\", \"fuzz\")]\n    #[external_body]\n    #[effects(alloc, panic)]\n    fn {n}_mk(x: i64) -> (r: String)\n        ensures r.len() <= {hi},\n    {{\n        let n: i64 = x & 7;\n        let mut w: String = String::new();\n        let mut i: i64 = 0;\n        while i < n\n            invariant 0 <= i,\n            decreases n - i,\n        {{\n            w.push_str(\"a\");\n            i = i + 1;\n        }}\n        w\n    }}\n\n"
                ));
            }
            Kind::Holder(lo, hi, behind) => {
                let (lo, hi) = (lit(*lo), lit(*hi));
                let ext = format!(
                    "    #[rationale(kind = boundary, hash = \"0000000000000000\", \"fuzz\")]\n    #[external_body]\n    #[effects(panic)]\n    #[uses({n}_ok)]\n"
                );
                let made = if *behind {
                    t.insert_str(
                        at,
                        &format!("        let mut w: S{n} = S{n} {{ v: {lo} }};\n        {n}_mk(&mut w, x);\n        let v: i64 = w.v;\n"),
                    );
                    format!(
                        "{ext}    fn {n}_mk(w: &mut S{n}, x: i64) -> () {{\n        w.v = x;\n    }}\n\n"
                    )
                } else {
                    t.insert_str(
                        at,
                        &format!("        let w: S{n} = {n}_mk(x);\n        let v: i64 = w.v;\n"),
                    );
                    format!(
                        "{ext}    fn {n}_mk(x: i64) -> S{n} {{\n        S{n} {{ v: x }}\n    }}\n\n"
                    )
                };
                t = t.replace(
                    &format!("#[uses({n}_pre, {n}_post)]"),
                    &format!("#[uses({n}_pre, {n}_post, {n}_ok)]"),
                );
                t.insert_str(0, &format!("    #[invariant({n}_ok)]\n    struct S{n} {{ v: i64 }}\n\n    spec fn {n}_ok(w: &S{n}) -> bool {{ {lo} <= w.v && w.v <= {hi} }}\n\n{made}"));
            }
        }
        t
    }

    /// The interpreter: `assume` is not run, a callee runs on any input.
    fn run(&self, defs: &[Def], x: i64, y: i64) -> Result<i64, Fault> {
        match self.kind {
            Kind::Caller(j, _) => {
                let v = defs[j].run(defs, x, y)?;
                let env: Env = vec![("x".into(), x), ("y".into(), y), ("v".into(), v)];
                e_eval(&self.f.body, &env)
            }
            Kind::Holder(..) => {
                let env: Env = vec![("x".into(), x), ("y".into(), y), ("v".into(), x)];
                e_eval(&self.f.body, &env)
            }
            Kind::Text(_) => {
                let env: Env = vec![("x".into(), x), ("y".into(), y), ("v".into(), x & 7)];
                e_eval(&self.f.body, &env)
            }
            _ => self.f.run(x, y),
        }
    }
}

/// `turn` counts the batches: with `k`, the shapes of the callers and of the
/// holders are taken in turn, so few batches have them all.
fn gen_def(rng: &mut Rng, k: usize, turn: usize, defs: &[Def]) -> Def {
    let mut f = gen_func(rng, k);
    let kind = match k % 5 {
        0 => Kind::Plain,
        1 => Kind::Assume(if rng.chance(60) {
            let (lx, hx) = bounds(rng);
            let (ly, hy) = bounds(rng);
            let s = |v: i64| S::Lit(v);
            let and = |a: P, b: P| P::And(Box::new(a), Box::new(b));
            and(
                and(
                    P::Cmp(Cmp::Le, s(lx), S::Var("x")),
                    P::Cmp(Cmp::Le, S::Var("x"), s(hx)),
                ),
                and(
                    P::Cmp(Cmp::Le, s(ly), S::Var("y")),
                    P::Cmp(Cmp::Le, S::Var("y"), s(hy)),
                ),
            )
        } else {
            gen_p(rng, &["x", "y"], 1)
        }),
        2 => Kind::External,
        3 => {
            let shape = (turn * 2 + k / 5) % 3;
            let (lo, hi) = if shape == 2 {
                (0, rng.below(7) as i64)
            } else {
                bounds(rng)
            };
            f.lets.clear();
            f.arr.clear();
            // Mostly a body that is safe inside the invariant alone, at the
            // edge: the sum overflows for the first value above `hi`.
            f.body = if rng.chance(70) {
                E::Bin(
                    Op::Add,
                    Box::new(E::Var("v".into())),
                    Box::new(E::Lit(i64::MAX - hi.max(0))),
                )
            } else {
                gen_e(rng, &["x", "y", "v"].map(String::from), 2)
            };
            f.post = P::Cmp(Cmp::Le, S::Var("r"), S::Var("r"));
            match shape {
                2 => Kind::Text(hi),
                _ => Kind::Holder(lo, hi, shape == 1),
            }
        }
        _ => {
            // A caller of an earlier plain or external definition.
            let targets: Vec<usize> = (0..defs.len())
                .filter(|&i| matches!(defs[i].kind, Kind::Plain | Kind::External))
                .collect();
            let j = targets[rng.below(targets.len())];
            // Its own body reads the callee's result; no locals or arrays.
            f.lets.clear();
            f.arr.clear();
            let vars = ["x", "y", "v"].map(String::from);
            // Mostly a safe body and a true postcondition, so the caller
            // verifies (`assumed`) and its callee's checks rest on the fact
            // alone: a failed caller already keeps its component's checks.
            f.body = if rng.chance(60) {
                E::If(
                    Box::new(C::Cmp(gen_cmp(rng), E::Var("v".into()), E::Lit(value(rng)))),
                    Box::new(E::Var("x".into())),
                    Box::new(E::Lit(0)),
                )
            } else {
                gen_e(rng, &vars, 2)
            };
            if rng.chance(60) {
                f.post = P::Cmp(Cmp::Le, S::Var("r"), S::Var("r"));
            }
            let how = HOWS[(turn * 2 + k / 5) % HOWS.len()];
            Kind::Caller(j, how)
        }
    };
    Def { f, kind }
}

/// The `proved` set and each definition's trust, from emit-llvm's rows.
fn trusts(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|l| {
            let def = field(l, "def")?;
            let name = match def.strip_prefix("<m::__closure$") {
                Some(c) => format!("closure {}", c.split(' ').next()?),
                None => def.strip_prefix("m::")?.to_string(),
            };
            let trust = match (field(l, "status"), field(l, "trust")) {
                (Some("verified"), None) => "proved",
                (_, Some(t)) => t,
                (Some(s), None) => s,
                _ => return None,
            };
            Some((name, trust.to_string()))
        })
        .collect()
}

fn ir_body<'a>(ir: &'a str, name: &str) -> &'a str {
    let head = format!("@\"m::{name}\"(");
    let start = ir
        .lines()
        .position(|l| l.starts_with("define") && l.contains(&head))
        .unwrap_or_else(|| panic!("no IR for m::{name}"));
    let from: usize = ir.lines().take(start).map(|l| l.len() + 1).sum();
    let rest = &ir[from..];
    &rest[..rest.find("\n}\n").map_or(rest.len(), |e| e + 3)]
}

fn batch(seed: u64, stats: &mut Stats, dir: &std::path::Path) {
    let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let mut defs: Vec<Def> = Vec::new();
    for k in 0..12 {
        let d = gen_def(&mut rng, k, seed as usize, &defs);
        defs.push(d);
    }
    let module = |assumes: bool| {
        let mut m = String::from("#[summary(\"escape hatch soundness fuzzing\")]\nmod m {\n");
        m.push_str(APP);
        for d in &defs {
            m.push_str(&d.text(&defs, assumes));
        }
        m.push_str("}\n\n");
        m
    };
    let main_head =
        "#[summary(\"run\")]\nmod app {\n    #[effects(alloc, io, panic)]\n    fn main() -> () {\n";
    let mut src = format!("{}{main_head}", module(true));
    let mut expected = String::new();
    let mut faults: Vec<(usize, (i64, i64))> = Vec::new();
    for (i, d) in defs.iter().enumerate() {
        for (x, y) in d.f.inputs(&mut rng) {
            let Ok(r) = d.run(&defs, x, y) else {
                faults.push((i, (x, y)));
                continue;
            };
            let _ = writeln!(
                src,
                "        print_i64(m::{}({}, {}));",
                d.f.name,
                lit(x),
                lit(y)
            );
            let _ = writeln!(expected, "{r}");
        }
    }
    src.push_str("    }\n}\n");
    let files = vec![("s.bmb".to_string(), src.clone())];
    let cache = dir.join(format!("cache{seed}"));
    let out = cli::emit_llvm(&files, &dir.join(format!("src{seed}")), Some(&cache), false);
    let ctx = |what: &str| format!("seed {seed}: {what}\n{src}\n{}", out.output);
    let ir = out.ir.clone().unwrap_or_else(|| panic!("{}", ctx("no IR")));
    let trust = trusts(&out.output);
    let of = |name: &str| {
        trust
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| t.as_str())
            .unwrap_or_else(|| panic!("{}", ctx(&format!("no row for m::{name}"))))
    };

    // The closure each such caller passes, numbered in source order: what
    // the caller does is the closure's to prove.
    let mut made = 0..;
    let passed: Vec<Option<String>> = defs
        .iter()
        .map(|d| match d.kind {
            Kind::Caller(_, how) if how.makes_closure() => {
                made.next().map(|k: usize| format!("closure {k}"))
            }
            _ => None,
        })
        .collect();

    // 1. A proved definition is safe and meets its postcondition.
    for (d, closure) in defs.iter().zip(&passed) {
        stats.defs += 1;
        let inner = closure.as_deref().map_or("proved", of);
        stats.closures += usize::from(inner == "assumed");
        let asserted = matches!(d.kind, Kind::Caller(_, How::Asserted | How::Lemma));
        let shape = match d.kind {
            Kind::Caller(_, how) => HOWS.iter().position(|h| *h == how),
            Kind::Holder(..) => Some(7),
            Kind::Text(_) => Some(8),
            _ => None,
        };
        if let Some(i) = shape {
            stats.shapes[i].0 += 1;
            // What a caller does in a closure is the closure's to prove.
            let rests = [of(&d.f.name), inner].contains(&"assumed");
            stats.shapes[i].1 += usize::from(rests);
        }
        stats.asserted += usize::from(asserted && inner == "assumed" && of(&d.f.name) == "assumed");
        let callee = match d.kind {
            Kind::Caller(j, _) => Some(&defs[j]),
            _ => None,
        };
        // A caller is proved from what its callee promises: a callee that
        // failed (no build), or whose own unproved body faults, is not its.
        let trust = callee.map_or("proved", |c| of(&c.f.name));
        // A proved closure calls it only where its precondition holds: no
        // fact its function was not proved to have is in that proof.
        if let (Some(c), Some("proved")) = (callee, closure.as_deref().map(of))
            && of(&d.f.name) != "failed"
        {
            for (x, y) in d.f.inputs(&mut rng) {
                assert!(
                    c.f.pre(x, y),
                    "{}",
                    ctx(&format!(
                        "the proved closure of {} breaks the precondition of {} at x = {x}, y = {y}",
                        d.f.name, c.f.name
                    ))
                );
            }
        }
        match of(&d.f.name) {
            "proved" if inner != "proved" || trust == "failed" => {}
            "assumed" => stats.assumed += 1,
            "external" => stats.external += 1,
            "proved" => {
                stats.proved += 1;
                for (x, y) in d.f.inputs(&mut rng) {
                    if trust != "proved" && callee.is_some_and(|c| c.run(&defs, x, y).is_err()) {
                        continue;
                    }
                    stats.proved_runs += 1;
                    match d.run(&defs, x, y) {
                        Ok(r) => assert!(
                            d.f.post(x, y, r),
                            "{}",
                            ctx(&format!(
                                "proved {} breaks its postcondition at x = {x}, y = {y}, r = {r}",
                                d.f.name
                            ))
                        ),
                        Err(Fault) => panic!(
                            "{}",
                            ctx(&format!("proved {} faults at x = {x}, y = {y}", d.f.name))
                        ),
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Without its `assume`s the program proves the same definitions. (A
    // caller through `app` may rest on another's closure, which fails then,
    // and a closure on an `assert` its function fails then: of those, only
    // that none is lost.)
    let proved = |rows: &[(String, String)]| -> BTreeSet<String> {
        rows.iter()
            .filter(|(_, t)| t == "proved")
            .map(|(n, _)| n.clone())
            .collect()
    };
    let bare = vec![(
        "s.bmb".to_string(),
        format!("{}{main_head}    }}\n}}\n", module(false)),
    )];
    let without = cli::emit_llvm(&bare, &dir.join(format!("bare{seed}")), None, false);
    let through: BTreeSet<String> = defs
        .iter()
        .filter(|d| matches!(d.kind, Kind::Caller(_, how) if how != How::Direct))
        .map(|d| d.f.name.clone())
        .chain(["app".to_string()])
        .chain(passed.iter().flatten().cloned())
        .collect();
    let mut bare_proved = proved(&trusts(&without.output));
    bare_proved.retain(|n| proved(&trust).contains(n) || !through.contains(n));
    assert_eq!(
        proved(&trust),
        bare_proved,
        "{}",
        ctx(&format!(
            "the proved set changes without `assume`\n{}",
            without.output
        ))
    );

    // 4. Checked definitions keep every check: trusted ones and their callees.
    // Without `main`, which calls every definition: one call-connected
    // component with a failed definition keeps all its checks, so in the batch program that would hide a removed check.
    let lib = vec![("s.bmb".to_string(), module(true))];
    let lib_out = cli::emit_llvm(&lib, &dir.join(format!("lib{seed}")), Some(&cache), false);
    let lib_ir = lib_out
        .ir
        .unwrap_or_else(|| panic!("{}", ctx("no library IR")));
    let mut checked: BTreeSet<usize> = (0..defs.len())
        .filter(|&i| of(&defs[i].f.name) != "proved")
        .collect();
    for (i, d) in defs.iter().enumerate() {
        let unproved = |c: &String| of(c) != "proved";
        if let Kind::Caller(j, _) = d.kind
            && (checked.contains(&i) || passed[i].as_ref().is_some_and(unproved))
        {
            checked.insert(j);
        }
    }
    for &i in &checked {
        let body = ir_body(&lib_ir, &defs[i].f.name);
        assert!(
            !body.contains("; proved"),
            "{}",
            ctx(&format!(
                "checked m::{} has a removed check:\n{body}",
                defs[i].f.name
            ))
        );
        stats.checked_bodies += 1;
    }

    // 3. Both builds print what the interpreter computes.
    let n = expected.lines().count();
    for all_checks in [false, true] {
        let ir = if all_checks {
            cli::emit_llvm(&files, &dir.join(format!("src{seed}")), None, true)
                .ir
                .unwrap()
        } else {
            ir.clone()
        };
        let exe = dir.join(format!("s{seed}-{all_checks}"));
        cli::build(&ir, &exe).unwrap_or_else(|e| panic!("{}", ctx(&e)));
        let run = Command::new(&exe).output().unwrap();
        let _ = fs::remove_file(&exe);
        assert!(
            run.status.success(),
            "{}",
            ctx(&format!(
                "build (all_checks = {all_checks}) exited with {}",
                run.status
            ))
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "{}",
            ctx(&format!("build (all_checks = {all_checks}) output differs"))
        );
        stats.compiled_runs += n;
    }

    // ... and a call that faults traps, escapes first (a false fact).
    faults.sort_by_key(|(i, _)| !defs[*i].has_escape());
    for (j, (i, (x, y))) in trap::choose(&faults, |_| ()).into_iter().enumerate() {
        let d = &defs[i];
        let call = format!(
            "        print_i64(m::{}({}, {}));\n",
            d.f.name,
            lit(x),
            lit(y)
        );
        let src = format!(
            "{}{main_head}{}    }}\n}}\n",
            module(true),
            trap::body(&call)
        );
        let files = vec![("s.bmb".to_string(), src.clone())];
        let exe = dir.join(format!("s{seed}-trap{j}"));
        if let Some(e) = trap::check(&files, &cache, &exe) {
            panic!("seed {seed}: m::{}({x}, {y}): {e}\n{src}", d.f.name);
        }
        stats.traps += 1;
    }
    let _ = fs::remove_dir_all(&cache);
}

#[test]
fn false_trusted_facts_end_in_a_trap_never_a_wrong_value() {
    let iters: u64 = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let start: u64 = std::env::var("BMB_SOUND_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    if std::env::var("BMB_Z3_RLIMIT").is_err() {
        // SAFETY: set before any thread of this test binary reads the
        // environment; this file holds a single test.
        unsafe { std::env::set_var("BMB_Z3_RLIMIT", "500000") };
    }
    let dir = std::env::temp_dir().join(format!("bmb-sound-escape-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut stats = Stats::default();
    for seed in start..start + iters {
        let t = common::SeedClock::start();
        batch(seed, &mut stats, &dir);
        eprintln!("{}", t.line(seed));
    }
    let _ = fs::remove_dir_all(&dir);
    eprintln!(
        "escape soundness: {} definitions, {} proved ({} runs), {} assumed, {} external, {} closures by a trusted fact ({} through an `assert` or a lemma), {} checked bodies, {} compiled runs, {} traps confirmed",
        stats.defs,
        stats.proved,
        stats.proved_runs,
        stats.assumed,
        stats.external,
        stats.closures,
        stats.asserted,
        stats.checked_bodies,
        stats.compiled_runs,
        stats.traps
    );
    eprintln!(
        "escape shapes (made, assumed): asserted, direct, lemma, item, loop, closure, trait, holder, text: {:?}",
        stats.shapes
    );
    // The generator must reach every outcome.
    if common::coverage_expected() {
        assert!(stats.proved > 0 && stats.assumed > 0 && stats.external > 0);
    }
    if common::coverage_expected() {
        assert!(stats.traps > 0 && stats.checked_bodies > 0 && stats.closures > 0);
        assert!(stats.asserted > 0);
        assert!(stats.shapes.iter().all(|s| s.1 > 0), "{:?}", stats.shapes);
    }
}
