//! Soundness fuzzing of owned data (ADR-0047).
//!
//! Random functions of `x`, `y` run a sequence of operations on an owned
//! linked list `l: Option<Box<Node>>` (`struct Node { v: i64, next:
//! Option<Box<Node>> }`), a second list `m`, a boxed number `b: Box<i64>`
//! and a struct with a `Vec` field `s: Bag`: prepend a node (moving the
//! list into it), pop the head (`std::mem::replace` of the list and of the
//! popped node's `next`), write and read the head through a `&mut` and a
//! shared reference `match`, swap the two lists, replace the box, a
//! partial move of the bag's `Vec` and its reassignment, and the sum of a
//! list by structural recursion. A rose tree `t: Rose` (`struct Rose { v:
//! i64, kids: Vec<Rose> }`, a struct holding itself) gets
//! children and grandchildren, a write two levels down and reads of its
//! first child; a tree `tr: Tree` (`enum Tree { Leaf(i64), Many(Vec<Tree>)
//! }`) is wrapped in a new node with a leaf beside it; both
//! are summed by structural recursion through their `Vec`s. The generator
//! knows every list's length,
//! so the head reads it writes are those an interpreter (a Rust `VecDeque`)
//! can replay. As in the other fuzzers it checks every claim:
//!
//! A cell `cell: Option<i64>` and a point `pt: Option<Pt>` are written
//! through the bindings of a `match` on `&mut` in an arm that then leaves
//! by `return`, `?`, `break` or `continue` (helpers with proved
//! postconditions; the value is read back), and the first item of a `Vec`
//! is assigned the result of a call that grows the same `Vec`. An array
//! (of structs, integers, arrays or `bool`s) is written whole through a
//! generic `&mut T` and read back.
//!
//! The helpers' contracts give their results exactly, so a counterexample
//! past them is replayed like any other.
//!
//! - a verified function never faults (overflow) on an input its
//!   precondition admits, and meets its postcondition;
//! - every counterexample satisfies the precondition, and one from a
//!   function without a `sum` call really breaks it (`sum` has no contract:
//!   past it the solver picks any value);
//! - the program built with proved checks removed, and with every check
//!   kept, prints what the interpreter computes;
//! - a call the interpreter says faults runs as a program of its own
//!   (`common::trap`): both builds print the line before it
//!   and end by the trap;
//! - a third run under an address checker (valgrind memcheck with leak
//!   checking, else AddressSanitizer) finds no invalid access, double free
//!   or leak: every owned value is freed exactly once at the point the
//!   move check fixes.
//!
//! It drives the `bmb` command line. `BMB_SOUND_ITERS` and
//! `BMB_SOUND_SEED` as in the other fuzzers.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::process::Command;

mod common;

use common::scalar::*;
use common::trap;

/// One statement.
enum Op {
    /// `l = Some(Box::new(Node { v: e, next: l }));`
    Prepend(E),
    /// Pops the head of `l` into `acc` (`acc = acc + v`).
    Pop,
    /// `match &mut l { None => {}, Some(n) => { n.v = e; } }`
    SetHead(E),
    /// `let h: i64 = match &l { None => d, Some(n) => n.v };`
    ReadHead(E),
    /// `std::mem::swap(&mut l, &mut m);`
    Swap,
    /// `let o: Box<i64> = std::mem::replace(&mut b, Box::new(e)); acc = acc + *o;`
    ReplaceBox(E),
    /// `let t: Vec<i64> = s.items; s.items = t; s.items.push(e);` (a partial
    /// move and its reassignment)
    BagPush(E),
    /// `let c: i64 = sum(&l);` (no contract)
    Sum,
    /// `if t.kids.len() < 50 { t.kids.push(Rose { v: e, kids: Vec::new() }); }`
    RoseAdopt(E),
    /// The same under the first child, if any.
    RoseNest(E),
    /// `if t.kids.len() > 0 { t.kids[0].v = e; }`
    RoseSetKid(E),
    /// `let k: i64 = if t.kids.len() > 0 { t.kids[0].v } else { d };`
    RoseRead(E),
    /// `let c: i64 = rose_either(x < y, &t, &t);` (no contract): the total
    /// of a reference that is the value of an `if`.
    RoseTotal,
    /// `tr = Tree::Many([tr, Tree::Leaf(e)])`, through a `Vec`
    TreeWrap(E),
    /// `let f: i64 = match &tr { Tree::Leaf(v) => *v, Tree::Many(_) => d };`
    TreeFirst(E),
    /// `let c: i64 = tree_total(&tr);` (no contract)
    TreeTotal,
    /// `let u: i64 = cell_ret(&mut cell, e);` (0), `cell_try0` (1),
    /// `cell_jump(.., true)` (2: `break`) or `cell_jump(.., false)` (3:
    /// `continue`), then the cell read back into `cv`: a write through a
    /// binding of a `&mut` match in an arm that leaves early.
    CellLeave(E, usize),
    /// The same for the struct payload: `pt_ret(&mut pt, e)`.
    PtLeave(E),
    /// `g[0] = vec_grow(&mut g, e);` on a fresh one-item `Vec`, then the
    /// first item read back into `cv`: the value of an assignment grows the
    /// `Vec` its place is in (forty pushes, so the buffer moves).
    VecSetGrow(E),
    /// `gen_set::<[Pt; 2]>(&mut ga, [Pt { x: e }, Pt { x: 3 }]);` on a
    /// fresh array, then the item read back into `cv`: a generic `&mut T`
    /// at an array type, whose value after the call the proof makes anew.
    /// The elements are structs (0), integers (1), arrays (2) or `bool`s
    /// (3: the value is read under what the array holds). The same at a
    /// `Vec` (4) and a `String` (5), whose length the call changes: the
    /// value is read under the new length.
    GenSet(E, usize),
    /// The neighbours of what E0410 refuses (an operand that changes what
    /// an earlier operand of the same expression refers to): a reference
    /// held while a later operand changes another variable (0), the change
    /// made first in a `let` and the reference taken after it (1), and a
    /// view of one `Vec` while a later operand grows another (2).
    Held(E, usize),
}

/// The interpreter's rose tree.
struct Rose {
    v: i64,
    kids: Vec<Rose>,
}

fn rose_total(t: &Rose) -> i64 {
    t.kids
        .iter()
        .fold(t.v, |a, k| a.wrapping_add(rose_total(k)))
}

/// The interpreter's tree.
enum Tree {
    Leaf(i64),
    Many(Vec<Tree>),
}

fn tree_total(t: &Tree) -> i64 {
    match t {
        Tree::Leaf(v) => *v,
        Tree::Many(ks) => ks.iter().fold(0, |a, k| a.wrapping_add(tree_total(k))),
    }
}

struct OFunc {
    base: Func,
    ops: Vec<Op>,
    tail: E,
    post: P,
}

fn gen_ofunc(rng: &mut Rng, k: usize) -> OFunc {
    let base = gen_func(rng, k);
    let mut vars: Vec<String> = vec!["x".into(), "y".into(), "acc".into()];
    let mut ops = Vec::new();
    for j in 0..2 + rng.below(7) {
        let op = match rng.below(27) {
            0..=2 => Op::Prepend(gen_e(rng, &vars, 2)),
            3 => Op::Pop,
            4 => Op::SetHead(gen_e(rng, &vars, 1)),
            5 => {
                let d = gen_e(rng, &vars, 1);
                vars.push(format!("h{j}"));
                Op::ReadHead(d)
            }
            6 => Op::Swap,
            7 => Op::ReplaceBox(gen_e(rng, &vars, 1)),
            8 => Op::BagPush(gen_e(rng, &vars, 1)),
            9 => {
                vars.push(format!("c{j}"));
                Op::Sum
            }
            10 | 11 => Op::RoseAdopt(gen_e(rng, &vars, 1)),
            12 => Op::RoseNest(gen_e(rng, &vars, 1)),
            13 => Op::RoseSetKid(gen_e(rng, &vars, 1)),
            14 => {
                let d = gen_e(rng, &vars, 1);
                vars.push(format!("k{j}"));
                Op::RoseRead(d)
            }
            15 => Op::TreeWrap(gen_e(rng, &vars, 1)),
            16 => {
                let d = gen_e(rng, &vars, 1);
                vars.push(format!("f{j}"));
                Op::TreeFirst(d)
            }
            17..=19 => {
                let e = gen_e(rng, &vars, 1);
                vars.push(format!("u{j}"));
                vars.push(format!("cv{j}"));
                match rng.below(5) {
                    4 => Op::PtLeave(e),
                    k => Op::CellLeave(e, k),
                }
            }
            20 | 21 => {
                let e = gen_e(rng, &vars, 1);
                vars.push(format!("cv{j}"));
                Op::VecSetGrow(e)
            }
            22 | 23 => {
                let e = gen_e(rng, &vars, 1);
                vars.push(format!("cv{j}"));
                Op::GenSet(e, rng.below(6))
            }
            24 | 25 => {
                let e = gen_e(rng, &vars, 1);
                vars.push(format!("cv{j}"));
                Op::Held(e, rng.below(3))
            }
            _ => {
                vars.push(format!("c{j}"));
                if rng.below(2) == 0 {
                    Op::RoseTotal
                } else {
                    Op::TreeTotal
                }
            }
        };
        ops.push(op);
    }
    OFunc {
        tail: gen_e(rng, &vars, 2),
        post: gen_p(rng, &["x", "y", "r"], 1),
        ops,
        base,
    }
}

impl OFunc {
    fn name(&self) -> &str {
        &self.base.name
    }

    fn replayable(&self) -> bool {
        !self
            .ops
            .iter()
            .any(|o| matches!(o, Op::Sum | Op::RoseTotal | Op::TreeTotal))
    }

    fn text(&self) -> String {
        let n = self.name();
        let mut t = format!(
            "    spec fn {n}_pre(x: i64, y: i64) -> bool {{ {} }}\n\n    spec fn {n}_post(x: i64, y: i64, r: i64) -> bool {{ {} }}\n\n",
            self.base.pre_text(),
            p_text(&self.post)
        );
        let _ = writeln!(
            t,
            "    #[effects(alloc)]\n    #[uses({n}_pre, {n}_post)]\n    fn {n}(x: i64, y: i64) -> (r: i64)\n        requires {n}_pre(x, y),\n        ensures {n}_post(x, y, r),\n    {{"
        );
        let _ = writeln!(t, "        let mut l: Option<Box<Node>> = None;");
        let _ = writeln!(t, "        let mut m: Option<Box<Node>> = None;");
        let _ = writeln!(t, "        let mut b: Box<i64> = Box::new(0);");
        let _ = writeln!(
            t,
            "        let mut s: Bag = Bag {{ items: Vec::new(), n: 0 }};"
        );
        let _ = writeln!(t, "        let mut acc: i64 = 0;");
        let _ = writeln!(
            t,
            "        let mut t: Rose = Rose {{ v: 0, kids: Vec::new() }};"
        );
        let _ = writeln!(t, "        let mut tr: Tree = Tree::Leaf(0);");
        let _ = writeln!(t, "        let mut cell: Option<i64> = Some(0);");
        let _ = writeln!(t, "        let mut pt: Option<Pt> = Some(Pt {{ x: 0 }});");
        for (j, op) in self.ops.iter().enumerate() {
            let line = match op {
                Op::Prepend(e) => {
                    format!("l = Some(Box::new(Node {{ v: {}, next: l }}));", e_text(e))
                }
                Op::Pop => format!(
                    "match std::mem::replace(&mut l, None) {{\n            None => {{}}\n            Some(p{j}) => {{\n                let mut q{j}: Box<Node> = p{j};\n                acc = acc + q{j}.v;\n                l = std::mem::replace(&mut q{j}.next, None);\n            }}\n        }}"
                ),
                Op::SetHead(e) => format!(
                    "match &mut l {{\n            None => {{}}\n            Some(w{j}) => {{\n                w{j}.v = {};\n            }}\n        }}",
                    e_text(e)
                ),
                Op::ReadHead(d) => format!(
                    "let h{j}: i64 = match &l {{\n            None => {},\n            Some(g{j}) => g{j}.v,\n        }};",
                    e_text(d)
                ),
                Op::Swap => "std::mem::swap(&mut l, &mut m);".into(),
                Op::ReplaceBox(e) => format!(
                    "let o{j}: Box<i64> = std::mem::replace(&mut b, Box::new({}));\n        acc = acc + *o{j};",
                    e_text(e)
                ),
                Op::BagPush(e) => format!(
                    "let t{j}: Vec<i64> = s.items;\n        s.items = t{j};\n        if s.items.len() < 100 {{\n            s.items.push({});\n        }}",
                    e_text(e)
                ),
                Op::Sum => format!("let c{j}: i64 = sum(&l);"),
                Op::RoseAdopt(e) => format!(
                    "if t.kids.len() < 50 {{\n            t.kids.push(Rose {{ v: {}, kids: Vec::new() }});\n        }}",
                    e_text(e)
                ),
                Op::RoseNest(e) => format!(
                    "if t.kids.len() > 0 {{\n            if t.kids[0].kids.len() < 50 {{\n                t.kids[0].kids.push(Rose {{ v: {}, kids: Vec::new() }});\n            }}\n        }}",
                    e_text(e)
                ),
                Op::RoseSetKid(e) => format!(
                    "if t.kids.len() > 0 {{\n            t.kids[0].v = {};\n        }}",
                    e_text(e)
                ),
                Op::RoseRead(d) => format!(
                    "let k{j}: i64 = if t.kids.len() > 0 {{ t.kids[0].v }} else {{ {} }};",
                    e_text(d)
                ),
                Op::RoseTotal => format!("let c{j}: i64 = rose_either(x < y, &t, &t);"),
                Op::TreeWrap(e) => format!(
                    "let mut ks{j}: Vec<Tree> = Vec::new();\n        ks{j}.push(tr);\n        ks{j}.push(Tree::Leaf({}));\n        tr = Tree::Many(ks{j});",
                    e_text(e)
                ),
                Op::TreeFirst(d) => format!(
                    "let f{j}: i64 = match &tr {{\n            Tree::Leaf(lv{j}) => *lv{j},\n            Tree::Many(_) => {},\n        }};",
                    e_text(d)
                ),
                Op::TreeTotal => format!("let c{j}: i64 = tree_total(&tr);"),
                Op::CellLeave(e, k) => format!(
                    "let u{j}: i64 = {};\n        let cv{j}: i64 = match &cell {{\n            None => 0,\n            Some(z{j}) => *z{j},\n        }};",
                    match k {
                        0 => format!("cell_ret(&mut cell, {})", e_text(e)),
                        1 => format!("cell_try0(&mut cell, {})", e_text(e)),
                        _ => format!("cell_jump(&mut cell, {}, {})", e_text(e), *k == 2),
                    }
                ),
                Op::PtLeave(e) => format!(
                    "let u{j}: i64 = pt_ret(&mut pt, {});\n        let cv{j}: i64 = match &pt {{\n            None => 0,\n            Some(z{j}) => z{j}.x,\n        }};",
                    e_text(e)
                ),
                Op::VecSetGrow(e) => format!(
                    "let mut g{j}: Vec<i64> = Vec::new();\n        g{j}.push(0);\n        g{j}[0] = vec_grow(&mut g{j}, {});\n        let cv{j}: i64 = g{j}[0];",
                    e_text(e)
                ),
                Op::GenSet(e, 4) => format!(
                    "let gw{j}: i64 = {};\n        let mut ga{j}: Vec<i64> = Vec::new();\n        ga{j}.push(0);\n        let mut gn{j}: Vec<i64> = Vec::new();\n        gn{j}.push(1);\n        gn{j}.push(gw{j});\n        gen_set::<Vec<i64>>(&mut ga{j}, gn{j});\n        let cv{j}: i64 = if ga{j}.len() == 2 {{ ga{j}[1] }} else {{ 0 }};",
                    e_text(e)
                ),
                Op::GenSet(e, 5) => format!(
                    "let gw{j}: i64 = {};\n        let mut ga{j}: String = String::from(\"a\");\n        gen_set::<String>(&mut ga{j}, String::from(\"xyz\"));\n        let cv{j}: i64 = if ga{j}.len() == 3 {{ gw{j} }} else {{ 0 }};",
                    e_text(e)
                ),
                Op::Held(e, 0) => format!(
                    "let hw{j}: i64 = {};\n        let ha{j}: Pt = Pt {{ x: hw{j} }};\n        let mut hb{j}: Pt = Pt {{ x: 2 }};\n        let cv{j}: i64 = pt_read(&ha{j}, pt_bump(&mut hb{j}, 7));",
                    e_text(e)
                ),
                Op::Held(e, 1) => format!(
                    "let hw{j}: i64 = {};\n        let mut ha{j}: Pt = Pt {{ x: 0 }};\n        let hk{j}: i64 = pt_bump(&mut ha{j}, hw{j});\n        let cv{j}: i64 = pt_read(&ha{j}, hk{j});",
                    e_text(e)
                ),
                Op::Held(e, _) => format!(
                    "let hw{j}: i64 = {};\n        let mut ha{j}: Vec<i64> = Vec::new();\n        ha{j}.push(hw{j});\n        let mut hb{j}: Vec<i64> = Vec::new();\n        let cv{j}: i64 = first_of(ha{j}.as_slice(), vec_grow(&mut hb{j}, 3));",
                    e_text(e)
                ),
                Op::GenSet(e, k) => {
                    let e = e_text(e);
                    let (ty, old, new, read) = match k {
                        0 => (
                            "[Pt; 2]",
                            "[Pt { x: 0 }, Pt { x: 1 }]".to_string(),
                            format!("[Pt {{ x: gw{j} }}, Pt {{ x: 3 }}]"),
                            format!("ga{j}[0].x"),
                        ),
                        1 => (
                            "[i64; 2]",
                            "[0, 1]".to_string(),
                            format!("[gw{j}, 3]"),
                            format!("ga{j}[0]"),
                        ),
                        2 => (
                            "[[i64; 2]; 2]",
                            "[[0, 1], [2, 3]]".to_string(),
                            format!("[[4, 5], [gw{j}, 3]]"),
                            format!("ga{j}[1][0]"),
                        ),
                        _ => (
                            "[bool; 2]",
                            "[false, false]".to_string(),
                            "[true, false]".to_string(),
                            format!("if ga{j}[0] && !ga{j}[1] {{ gw{j} }} else {{ 0 }}"),
                        ),
                    };
                    format!(
                        "let gw{j}: i64 = {e};\n        let mut ga{j}: {ty} = {old};\n        gen_set::<{ty}>(&mut ga{j}, {new});\n        let cv{j}: i64 = {read};"
                    )
                }
            };
            let _ = writeln!(t, "        {line}");
        }
        // What the new operations read back is part of the result, so a
        // lost write shows in every run.
        let mut tail = e_text(&self.tail);
        for (j, op) in self.ops.iter().enumerate() {
            if matches!(
                op,
                Op::CellLeave(..)
                    | Op::PtLeave(_)
                    | Op::VecSetGrow(_)
                    | Op::GenSet(..)
                    | Op::Held(..)
            ) {
                tail = format!("({tail}).wrapping_add(cv{j})");
            }
        }
        let _ = writeln!(t, "        {tail}\n    }}\n");
        t
    }

    fn run(&self, x: i64, y: i64) -> Result<i64, Fault> {
        let mut env: Env = vec![("x".into(), x), ("y".into(), y), ("acc".into(), 0)];
        let mut l: VecDeque<i64> = VecDeque::new();
        let mut m: VecDeque<i64> = VecDeque::new();
        let mut b: i64 = 0;
        let mut t = Rose {
            v: 0,
            kids: Vec::new(),
        };
        let mut tr = Tree::Leaf(0);
        let mut bag: Vec<i64> = Vec::new();
        let add = |env: &mut Env, t: i64| -> Result<(), Fault> {
            let acc = lookup(env, "acc").checked_add(t).ok_or(Fault)?;
            env.push(("acc".into(), acc));
            Ok(())
        };
        for (j, op) in self.ops.iter().enumerate() {
            match op {
                Op::Prepend(e) => l.push_front(e_eval(e, &env)?),
                Op::Pop => {
                    if let Some(v) = l.pop_front() {
                        add(&mut env, v)?;
                    }
                }
                // The value is computed in the `Some` arm only.
                Op::SetHead(e) => {
                    if !l.is_empty() {
                        let v = e_eval(e, &env)?;
                        l[0] = v;
                    }
                }
                Op::ReadHead(d) => {
                    let v = match l.front() {
                        None => e_eval(d, &env)?,
                        Some(h) => *h,
                    };
                    env.push((format!("h{j}"), v));
                }
                Op::Swap => std::mem::swap(&mut l, &mut m),
                Op::ReplaceBox(e) => {
                    let v = e_eval(e, &env)?;
                    let old = std::mem::replace(&mut b, v);
                    add(&mut env, old)?;
                }
                Op::BagPush(e) => {
                    let v = e_eval(e, &env)?;
                    if bag.len() < 100 {
                        bag.push(v);
                    }
                }
                Op::Sum => {
                    let s = l.iter().fold(0i64, |a, v| a.wrapping_add(*v));
                    env.push((format!("c{j}"), s));
                }
                // The value is computed in the guarded branch only.
                Op::RoseAdopt(e) => {
                    if t.kids.len() < 50 {
                        let v = e_eval(e, &env)?;
                        t.kids.push(Rose {
                            v,
                            kids: Vec::new(),
                        });
                    }
                }
                Op::RoseNest(e) => {
                    if !t.kids.is_empty() && t.kids[0].kids.len() < 50 {
                        let v = e_eval(e, &env)?;
                        t.kids[0].kids.push(Rose {
                            v,
                            kids: Vec::new(),
                        });
                    }
                }
                Op::RoseSetKid(e) => {
                    if !t.kids.is_empty() {
                        t.kids[0].v = e_eval(e, &env)?;
                    }
                }
                Op::RoseRead(d) => {
                    let v = match t.kids.first() {
                        Some(k) => k.v,
                        None => e_eval(d, &env)?,
                    };
                    env.push((format!("k{j}"), v));
                }
                Op::RoseTotal => env.push((format!("c{j}"), rose_total(&t))),
                Op::TreeWrap(e) => {
                    let v = e_eval(e, &env)?;
                    let old = std::mem::replace(&mut tr, Tree::Leaf(0));
                    tr = Tree::Many(vec![old, Tree::Leaf(v)]);
                }
                Op::TreeFirst(d) => {
                    let v = match &tr {
                        Tree::Leaf(v) => *v,
                        Tree::Many(_) => e_eval(d, &env)?,
                    };
                    env.push((format!("f{j}"), v));
                }
                Op::TreeTotal => env.push((format!("c{j}"), tree_total(&tr))),
                // The helper's result: 1 by `return` and by `break` in the
                // first turn, 0 by `?` on `None`, 2 by `continue`.
                Op::CellLeave(e, k) => {
                    let v = e_eval(e, &env)?;
                    env.push((format!("u{j}"), [1, 0, 1, 2][*k]));
                    env.push((format!("cv{j}"), v));
                }
                Op::PtLeave(e) => {
                    let v = e_eval(e, &env)?;
                    env.push((format!("u{j}"), 1));
                    env.push((format!("cv{j}"), v));
                }
                // The pushes come first, then the write of the first item.
                Op::VecSetGrow(e) | Op::GenSet(e, _) | Op::Held(e, _) => {
                    let v = e_eval(e, &env)?;
                    env.push((format!("cv{j}"), v));
                }
            }
        }
        let mut r = e_eval(&self.tail, &env)?;
        for (j, op) in self.ops.iter().enumerate() {
            if matches!(
                op,
                Op::CellLeave(..)
                    | Op::PtLeave(_)
                    | Op::VecSetGrow(_)
                    | Op::GenSet(..)
                    | Op::Held(..)
            ) {
                r = r.wrapping_add(lookup(&env, &format!("cv{j}")));
            }
        }
        Ok(r)
    }

    fn post(&self, x: i64, y: i64, r: i64) -> bool {
        p_eval(
            &self.post,
            &[("x", x as i128), ("y", y as i128), ("r", r as i128)],
        )
    }
}

const HELPERS: &str = "    struct Node { v: i64, next: Option<Box<Node>> }

    struct Bag { items: Vec<i64>, n: i64 }

    struct Rose { v: i64, kids: Vec<Rose> }

    enum Tree { Leaf(i64), Many(Vec<Tree>) }

    struct Pt { x: i64 }

    spec fn cell_is(o: Option<i64>, k: i64) -> bool {
        match o {
            None => false,
            Some(v) => v == k,
        }
    }

    spec fn cell_some(o: Option<i64>) -> bool {
        match o {
            None => false,
            Some(v) => true,
        }
    }

    spec fn pt_some(o: Option<Pt>) -> bool {
        match o {
            None => false,
            Some(v) => true,
        }
    }

    spec fn pt_is(o: Option<Pt>, k: i64) -> bool {
        match o {
            None => false,
            Some(v) => v.x == k,
        }
    }

    #[effects(pure)]
    fn cell_ret(o: &mut Option<i64>, e: i64) -> (r: i64)
        requires cell_some(*o),
        ensures cell_is(*o, e) && r == 1,
    {
        match o {
            None => 0,
            Some(w) => {
                *w = e;
                return 1;
            }
        }
    }

    #[effects(pure)]
    fn cell_try(o: &mut Option<i64>, e: i64, z: Option<i64>) -> (r: Option<i64>)
        requires cell_some(*o),
        ensures cell_is(*o, e) && (cell_some(z) || !cell_some(r)),
    {
        match o {
            None => None,
            Some(w) => {
                *w = e;
                let y: i64 = z?;
                Some(y)
            }
        }
    }

    #[effects(pure)]
    fn cell_try0(o: &mut Option<i64>, e: i64) -> (r: i64)
        requires cell_some(*o),
        ensures cell_is(*o, e) && r == 0,
    {
        match cell_try(o, e, None) {
            None => 0,
            Some(v) => v,
        }
    }

    #[effects(pure)]
    fn cell_jump(o: &mut Option<i64>, e: i64, brk: bool) -> (r: i64)
        requires cell_some(*o),
        ensures cell_is(*o, e) && (!brk || r == 1) && (brk || r == 2),
    {
        let mut i: i64 = 0;
        while i < 2
            invariant 0 <= i && i <= 2 && cell_some(*o) && (i == 0 || cell_is(*o, e)) && (!brk || i == 0),
            decreases 2 - i,
        {
            i = i + 1;
            match o {
                None => {}
                Some(w) => {
                    *w = e;
                    if brk {
                        break;
                    }
                    continue;
                }
            }
        }
        i
    }

    #[effects(pure)]
    fn pt_ret(o: &mut Option<Pt>, e: i64) -> (r: i64)
        requires pt_some(*o),
        ensures pt_is(*o, e) && r == 1,
    {
        match o {
            None => 0,
            Some(w) => {
                w.x = e;
                return 1;
            }
        }
    }

    #[effects(pure)]
    fn pt_bump(p: &mut Pt, e: i64) -> (r: i64)
        ensures p.x == e && r == e,
    {
        p.x = e;
        e
    }

    #[effects(pure)]
    fn pt_read(a: &Pt, b: i64) -> (r: i64)
        ensures r == a.x,
    {
        a.x
    }

    #[effects(pure)]
    fn first_of(a: &[i64], b: i64) -> (r: i64)
        requires a.len() > 0,
        ensures r == a[0],
    {
        a[0]
    }

    #[effects(pure)]
    fn gen_set<T>(x: &mut T, v: T) -> ()
        ensures *x == v,
    {
        *x = v;
    }

    #[effects(alloc)]
    fn vec_grow(v: &mut Vec<i64>, e: i64) -> (r: i64)
        ensures r == e && v.len() > 0,
    {
        let mut i: i64 = 0;
        while i < 40
            invariant 0 <= i && i <= 40 && (i == 0 || v.len() > 0),
            decreases 40 - i,
        {
            v.push(e);
            i = i + 1;
        }
        e
    }

    #[effects(alloc)]
    fn rose_total(t: &Rose) -> i64
        decreases t,
    {
        let mut s: i64 = t.v;
        let mut i: usize = 0;
        while i < t.kids.len()
            invariant i <= t.kids.len(),
            decreases t.kids.len() - i,
        {
            s = s.wrapping_add(rose_total(&t.kids[i]));
            i = i + 1;
        }
        s
    }

    #[effects(alloc)]
    fn rose_either(c: bool, a: &Rose, b: &Rose) -> i64 {
        if (if c { a } else { b }).kids.len() < 51 { rose_total(a) } else { rose_total(b) }
    }

    #[effects(alloc)]
    fn tree_total(t: &Tree) -> i64
        decreases t,
    {
        match t {
            Tree::Leaf(v) => *v,
            Tree::Many(ks) => {
                let mut s: i64 = 0;
                let mut i: usize = 0;
                while i < ks.len()
                    invariant i <= ks.len(),
                    decreases ks.len() - i,
                {
                    s = s.wrapping_add(tree_total(&ks[i]));
                    i = i + 1;
                }
                s
            }
        }
    }

    #[effects(alloc)]
    fn sum(l: &Option<Box<Node>>) -> i64
        decreases l,
    {
        match l {
            None => 0,
            Some(n) => n.v.wrapping_add(sum(&n.next)),
        }
    }

";
const LEAVE_HELPERS: [&str; 10] = [
    "cell_ret",
    "cell_try",
    "cell_try0",
    "cell_jump",
    "pt_ret",
    "vec_grow",
    "gen_set",
    "pt_bump",
    "pt_read",
    "first_of",
];

#[derive(Clone, Copy, Debug)]
enum AddrCheck {
    Valgrind,
    Asan,
}

/// The address checker this machine has: valgrind memcheck (checks every
/// access), else AddressSanitizer (clang's runtime); neither fails the test.
fn addr_check(dir: &std::path::Path) -> AddrCheck {
    let ok = |c: &mut Command| c.output().is_ok_and(|o| o.status.success());
    if ok(Command::new("valgrind").arg("--version")) {
        return AddrCheck::Valgrind;
    }
    let c = dir.join("probe.c");
    let exe = dir.join("probe");
    fs::write(&c, "int main(void) { return 0; }\n").unwrap();
    if ok(Command::new("clang")
        .arg("-fsanitize=address")
        .arg("-o")
        .arg(&exe)
        .arg(&c))
        && ok(&mut Command::new(&exe))
    {
        return AddrCheck::Asan;
    }
    panic!(
        "the owned-data fuzzer needs an address checker: install valgrind or clang's AddressSanitizer runtime (scripts/setup.sh)"
    );
}

#[derive(Default)]
struct Stats {
    funcs: usize,
    verified: usize,
    verified_runs: usize,
    cexes: usize,
    replayed: usize,
    compiled_runs: usize,
    checked_runs: usize,
    /// Calls that fault in the interpreter, run as trap programs.
    traps: usize,
}

fn batch(seed: u64, stats: &mut Stats, dir: &std::path::Path, checker: AddrCheck) {
    let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let funcs: Vec<OFunc> = (0..6).map(|k| gen_ofunc(&mut rng, k)).collect();
    let mut src = String::from("#[summary(\"owned data soundness fuzzing\")]\nmod m {\n");
    src.push_str(HELPERS);
    for f in &funcs {
        src.push_str(&f.text());
    }
    src.push_str("}\n\n");
    let module = src.clone();
    let main_head =
        "#[summary(\"run\")]\nmod app {\n    #[effects(alloc, io)]\n    fn main() -> () {\n";
    src.push_str(main_head);
    let mut expected = String::new();
    // Calls that fault in the interpreter, as `main` lines.
    let mut faults: Vec<(usize, String)> = Vec::new();
    for (fi, f) in funcs.iter().enumerate() {
        for (x, y) in f.base.inputs(&mut rng) {
            let line = format!(
                "        print_i64(m::{}({}, {}));\n",
                f.name(),
                lit(x),
                lit(y)
            );
            match f.run(x, y) {
                Ok(r) => {
                    src.push_str(&line);
                    let _ = writeln!(expected, "{r}");
                }
                Err(Fault) => faults.push((fi, line)),
            }
        }
    }
    src.push_str("    }\n}\n");
    let file = dir.join(format!("v{seed}.bmb"));
    fs::write(&file, &src).unwrap();
    let cache = dir.join(format!("cache{seed}"));
    let emit = |all_checks: bool| -> (String, Option<String>) {
        let ll = dir.join(format!("v{seed}-{all_checks}.ll"));
        let _ = fs::remove_file(&ll);
        let mut cmd = Command::new(common::bmb());
        cmd.arg("emit-llvm");
        if all_checks {
            cmd.arg("--all-checks");
        } else {
            cmd.arg("--cache").arg(&cache);
        }
        let out = cmd.arg(&file).arg("-o").arg(&ll).output().unwrap();
        let ir = fs::read_to_string(&ll).ok();
        let _ = fs::remove_file(&ll);
        (String::from_utf8_lossy(&out.stdout).into_owned(), ir)
    };
    let (output, ir) = emit(false);
    let ctx = |what: &str| format!("seed {seed}: {what}\n{src}\n{output}");
    assert!(ir.is_some(), "{}", ctx("generated program must check"));
    // The helpers that leave a `&mut` match early state what they wrote:
    // a proof that loses the write does not prove them.
    for h in LEAVE_HELPERS {
        let line = output
            .lines()
            .find(|l| field(l, "def") == Some(&format!("m::{h}")));
        assert!(
            line.is_some_and(|l| field(l, "status") == Some("verified")),
            "{}",
            ctx(&format!("the helper {h} must be proved"))
        );
    }

    for line in output.lines() {
        let Some(name) = field(line, "def").and_then(|d| d.strip_prefix("m::")) else {
            continue;
        };
        let Some(f) = funcs.iter().find(|f| f.name() == name) else {
            continue;
        };
        stats.funcs += 1;
        if field(line, "status") != Some("verified") {
            continue;
        }
        stats.verified += 1;
        for (x, y) in f.base.inputs(&mut rng) {
            stats.verified_runs += 1;
            match f.run(x, y) {
                Ok(r) => assert!(
                    f.post(x, y, r),
                    "{}",
                    ctx(&format!(
                        "verified {name} breaks its postcondition at x = {x}, y = {y}, r = {r}"
                    ))
                ),
                Err(Fault) => panic!(
                    "{}",
                    ctx(&format!("verified {name} faults at x = {x}, y = {y}"))
                ),
            }
        }
    }

    for line in output.lines() {
        let Some(msg) = field(line, "message") else {
            continue;
        };
        let Some(cex) = parse_cex(msg) else {
            continue;
        };
        let Some(f) = funcs
            .iter()
            .find(|f| msg.contains(&format!("in `m::{}`", f.name())))
        else {
            continue;
        };
        let get = |v: &str| cex.iter().find(|(k, _)| k == v).map(|(_, n)| *n);
        let (Some(x), Some(y)) = (get("x"), get("y")) else {
            panic!("{}", ctx(&format!("counterexample without inputs: {msg}")));
        };
        stats.cexes += 1;
        assert!(
            f.base.pre(x, y),
            "{}",
            ctx(&format!("counterexample breaks the precondition: {msg}"))
        );
        if !f.replayable() {
            continue;
        }
        stats.replayed += 1;
        let broken = match f.run(x, y) {
            Err(Fault) => true,
            Ok(r) => !f.post(x, y, r),
        };
        assert!(
            broken,
            "{}",
            ctx(&format!(
                "counterexample does not break {}: {msg}",
                f.name()
            ))
        );
    }

    let n = expected.lines().count();
    for all_checks in [false, true] {
        let ir = if all_checks {
            emit(true).1.unwrap()
        } else {
            ir.clone().unwrap()
        };
        let ll = dir.join(format!("v{seed}-{all_checks}.build.ll"));
        fs::write(&ll, &ir).unwrap();
        // The address check builds at -O0: optimization may delete an
        // allocation that does not escape, and with it a missing free.
        let build = |exe: &std::path::Path, addr: bool| {
            let mut cc = Command::new("clang");
            cc.args([if addr { "-O0" } else { "-O2" }, "-Wno-override-module"]);
            if addr && matches!(checker, AddrCheck::Asan) {
                cc.arg("-fsanitize=address");
            }
            let out = cc.arg("-o").arg(exe).arg(&ll).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                ctx(&String::from_utf8_lossy(&out.stderr))
            );
        };
        let exe = dir.join(format!("v{seed}-{all_checks}"));
        build(&exe, false);
        let run = Command::new(&exe).output().unwrap();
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
        // The address check, on the proved IR (its frees are the same in
        // both; the proved one has no checks to stop a bad access early).
        if !all_checks {
            let a = dir.join(format!("v{seed}-addr"));
            build(&a, true);
            let checked = match checker {
                AddrCheck::Valgrind => Command::new("valgrind")
                    .args([
                        "-q",
                        "--leak-check=full",
                        "--show-leak-kinds=definite,indirect,possible",
                        "--errors-for-leak-kinds=definite,indirect,possible",
                        "--error-exitcode=99",
                    ])
                    .arg(&a)
                    .output()
                    .unwrap(),
                AddrCheck::Asan => Command::new(&a)
                    .env("ASAN_OPTIONS", "detect_leaks=1:exitcode=99")
                    .output()
                    .unwrap(),
            };
            let _ = fs::remove_file(&a);
            assert!(
                checked.status.success(),
                "{}",
                ctx(&format!(
                    "{checker:?} reports a memory error:\n{}",
                    String::from_utf8_lossy(&checked.stderr)
                ))
            );
            assert_eq!(String::from_utf8_lossy(&checked.stdout), expected);
            stats.checked_runs += n;
        }
        let _ = fs::remove_file(&exe);
        let _ = fs::remove_file(&ll);
    }

    // Calls that fault in the interpreter trap in both builds.
    for (j, (fi, call)) in trap::choose(&faults, |_| ()).into_iter().enumerate() {
        let src = format!("{module}{main_head}{}    }}\n}}\n", trap::body(&call));
        let files = vec![(format!("v{seed}.bmb"), src.clone())];
        let exe = dir.join(format!("v{seed}-trap{j}"));
        if let Some(e) = trap::check(&files, &cache, &exe) {
            panic!("seed {seed}: {}: {e}\n{src}", funcs[fi].name());
        }
        stats.traps += 1;
    }
    let _ = fs::remove_dir_all(&cache);
}

#[test]
fn owned_proofs_counterexamples_builds_and_frees_agree_with_the_interpreter() {
    let iters: u64 = std::env::var("BMB_SOUND_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let start: u64 = std::env::var("BMB_SOUND_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    if std::env::var("BMB_Z3_RLIMIT").is_err() {
        // SAFETY: set before any thread of this test binary reads the
        // environment; this file holds a single test.
        unsafe { std::env::set_var("BMB_Z3_RLIMIT", "500000") };
    }
    let dir = std::env::temp_dir().join(format!("bmb-sound-owned-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let checker = addr_check(&dir);
    let mut stats = Stats::default();
    for seed in start..start + iters {
        let t = common::SeedClock::start();
        batch(seed, &mut stats, &dir, checker);
        eprintln!("{}", t.line(seed));
    }
    let _ = fs::remove_dir_all(&dir);
    eprintln!(
        "soundness (owned, {checker:?}): {} functions, {} verified ({} runs), {} counterexamples ({} replayed), {} compiled runs, {} address-checked runs, {} traps confirmed",
        stats.funcs,
        stats.verified,
        stats.verified_runs,
        stats.cexes,
        stats.replayed,
        stats.compiled_runs,
        stats.checked_runs,
        stats.traps
    );
    if common::coverage_expected() {
        assert!(stats.verified > 0 && stats.replayed > 0 && stats.traps > 0);
    }
}
