//! Bounded runs (ADR-0194): for a definition the solver did not decide, the
//! inputs on which a check of an executable obligation stops.
//!
//! This module plans a run from the checked program: whether the definition
//! is run at all (`skipped`), the inputs enumerated from the types of its
//! parameters, and the text of a driver added to the definition's unit. The
//! driver is built by the product's code generation with every check kept
//! (`codegen::emit_run`); `execute` runs it and reads which check stopped on
//! which input. Nothing here goes to the solver, and no verdict changes.
//!
//! The order is fixed and there is no seed: the same program gives the same
//! report.

use crate::ast::*;
use crate::check::{AdtKind, Effects, ty_str_in};
use crate::codegen::RUN_PREFIX;
use crate::source::SourceMap;
use crate::verify::Tables;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Values of an integer type.
pub const K: usize = 8;
/// Values of the `u8` elements of a slice, a `Vec` or an array, and of the
/// characters of a text.
pub const K_ELEM: usize = 16;
/// The length of a slice, a `Vec` or a text.
pub const L: usize = 3;
/// Inputs of a definition.
pub const M: usize = 4096;

static ON: AtomicBool = AtomicBool::new(false);

/// `bmb verify --bounded-run`.
pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// One value of a parameter: the statements that build it, the expression
/// that passes it, and how a report shows it (JSON).
#[derive(Clone)]
struct Value {
    pre: String,
    arg: String,
    show: String,
}

impl Value {
    fn of(arg: impl Into<String>, show: impl Into<String>) -> Value {
        Value {
            pre: String::new(),
            arg: arg.into(),
            show: show.into(),
        }
    }
}

/// A planned run of one definition.
pub struct Plan {
    /// Why the definition is passed over (ADR-0194 decisions 4 and 5).
    pub skipped: Option<&'static str>,
    /// The file the driver is added to, where, and its text.
    pub file: u32,
    pub at: usize,
    pub driver: String,
    /// Each input as the report shows it, in the order it runs.
    pub inputs: Vec<String>,
    /// Every input within the sizes is among `inputs`.
    pub complete: bool,
}

fn skip(why: &'static str) -> Plan {
    Plan {
        skipped: Some(why),
        file: 0,
        at: 0,
        driver: String::new(),
        inputs: Vec::new(),
        complete: false,
    }
}

/// The index tuples over lists of the given lengths: by the sum of the
/// indexes, then in order, at most `cap` of them. The second result says
/// whether that is all of them.
fn tuples(lens: &[usize], cap: usize) -> (Vec<Vec<usize>>, bool) {
    fn fill(
        lens: &[usize],
        left: usize,
        cur: &mut Vec<usize>,
        out: &mut Vec<Vec<usize>>,
        cap: usize,
    ) {
        if out.len() >= cap {
            return;
        }
        let k = cur.len();
        if k == lens.len() {
            if left == 0 {
                out.push(cur.clone());
            }
            return;
        }
        for i in 0..lens[k].min(left + 1) {
            cur.push(i);
            fill(lens, left - i, cur, out, cap);
            cur.pop();
        }
    }
    let mut out = Vec::new();
    if lens.contains(&0) {
        return (out, true);
    }
    let top: usize = lens.iter().map(|n| n - 1).sum();
    for sum in 0..=top {
        fill(lens, sum, &mut Vec::new(), &mut out, cap);
        if out.len() >= cap {
            break;
        }
    }
    let all = lens.iter().fold(1usize, |a, n| a.saturating_mul(*n));
    let complete = out.len() == all;
    (out, complete)
}

/// The values of an integer type, at most `k` (decision 5): its bounds, the
/// constants in the order they were collected, the values next to each
/// constant, the values next to the bounds.
fn ints(consts: &[i128], i: IntTy, k: usize) -> Vec<i128> {
    let (lo, hi) = (i.min_value(), i.max_value());
    let mut all = vec![lo, hi];
    all.extend(consts.iter().copied());
    all.extend(consts.iter().flat_map(|c| [c - 1, c + 1]));
    all.extend([lo + 1, hi - 1]);
    let mut out: Vec<i128> = Vec::new();
    for v in all {
        if lo <= v && v <= hi && !out.contains(&v) && out.len() < k {
            out.push(v);
        }
    }
    out
}

struct Planner<'a> {
    t: &'a Tables,
    /// The unit the driver is written in: types are named as its text
    /// names them.
    unit: &'a str,
    /// The integer constants of the bodies the definition reaches, in the
    /// order they are collected.
    consts: Vec<i128>,
    /// Some list of values was cut at `M`.
    cut: bool,
}

impl Planner<'_> {
    fn ints(&self, i: IntTy, k: usize) -> Vec<i128> {
        ints(&self.consts, i, k)
    }

    /// The products of the lists, in the order of `tuples`, at most `M`.
    fn product(&mut self, lists: &[Vec<Value>]) -> Vec<Vec<Value>> {
        let lens: Vec<usize> = lists.iter().map(Vec::len).collect();
        let (ix, complete) = tuples(&lens, M);
        self.cut |= !complete;
        ix.into_iter()
            .map(|t| t.iter().zip(lists).map(|(i, l)| l[*i].clone()).collect())
            .collect()
    }

    /// Sequences of at most `L` of the items, shorter first.
    fn sequences(&mut self, items: usize) -> Vec<Vec<usize>> {
        let mut out = vec![Vec::new()];
        let mut last = vec![Vec::new()];
        for _ in 0..L {
            let mut next = Vec::new();
            for s in &last {
                for i in 0..items {
                    let mut s: Vec<usize> = s.clone();
                    s.push(i);
                    next.push(s);
                }
            }
            out.extend(next.iter().cloned());
            last = next;
        }
        if out.len() > M {
            out.truncate(M);
            self.cut = true;
        }
        out
    }

    /// The values of type `ty`, built in locals whose names start with
    /// `name`; `None` for a type that is not enumerated. `open` holds the
    /// data types being enumerated (a recursive type is not).
    fn values(&mut self, ty: &TypeKind, name: &str, open: &mut Vec<String>) -> Option<Vec<Value>> {
        let u8s = |p: &Planner| p.ints(IntTy::U8, K_ELEM);
        Some(match ty {
            TypeKind::Bool => vec![Value::of("false", "false"), Value::of("true", "true")],
            TypeKind::Int(i) => self
                .ints(*i, K)
                .into_iter()
                .map(|v| Value::of(v.to_string(), v.to_string()))
                .collect(),
            TypeKind::Vec(e) if e.kind == TypeKind::Int(IntTy::U8) => {
                let bytes = u8s(self);
                self.sequences(bytes.len())
                    .into_iter()
                    .map(|s| {
                        let mut pre = format!("        let mut {name}: Vec<u8> = Vec::new();\n");
                        for i in &s {
                            pre.push_str(&format!("        {name}.push({});\n", bytes[*i]));
                        }
                        let show: Vec<String> = s.iter().map(|i| bytes[*i].to_string()).collect();
                        Value {
                            pre,
                            arg: name.to_string(),
                            show: format!("[{}]", show.join(",")),
                        }
                    })
                    .collect()
            }
            TypeKind::String => {
                let mut chars: Vec<u32> = u8s(self)
                    .into_iter()
                    .filter(|b| *b < 128)
                    .map(|b| b as u32)
                    .collect();
                chars.push(0xE9);
                self.sequences(chars.len())
                    .into_iter()
                    .map(|s| {
                        let mut pre = format!("        let mut {name}: String = String::new();\n");
                        let mut text = String::new();
                        for i in &s {
                            pre.push_str(&format!(
                                "        {name}.push('\\u{{{:X}}}');\n",
                                chars[*i]
                            ));
                            text.push(char::from_u32(chars[*i]).expect("a scalar value"));
                        }
                        Value {
                            pre,
                            arg: name.to_string(),
                            show: crate::diag::json_str(&text),
                        }
                    })
                    .collect()
            }
            TypeKind::Array(e, n) if e.kind == TypeKind::Int(IntTy::U8) => {
                let bytes = u8s(self);
                let n = *n as usize;
                let seqs: Vec<Vec<usize>> = if n <= L {
                    self.sequences(bytes.len())
                        .into_iter()
                        .filter(|s| s.len() == n)
                        .collect()
                } else {
                    (0..bytes.len()).map(|i| vec![i; n]).collect()
                };
                seqs.into_iter()
                    .map(|s| {
                        let items: Vec<String> = s.iter().map(|i| bytes[*i].to_string()).collect();
                        Value::of(
                            format!("[{}]", items.join(", ")),
                            format!("[{}]", items.join(",")),
                        )
                    })
                    .collect()
            }
            TypeKind::Ref { mutable, inner } => match &inner.kind {
                TypeKind::Slice(e) if e.kind == TypeKind::Int(IntTy::U8) && !mutable => self
                    .values(&TypeKind::Vec(e.clone()), name, open)?
                    .into_iter()
                    .map(|v| Value {
                        arg: format!("{}.as_slice()", v.arg),
                        ..v
                    })
                    .collect(),
                TypeKind::Str if !mutable => self
                    .values(&TypeKind::String, name, open)?
                    .into_iter()
                    .map(|v| Value {
                        arg: format!("{}.as_str()", v.arg),
                        ..v
                    })
                    .collect(),
                TypeKind::Slice(_) | TypeKind::Str => return None,
                other => {
                    let inner_name = format!("{name}_v");
                    let text = ty_str_in(other, self.unit);
                    let amp = if *mutable { "&mut " } else { "&" };
                    self.values(other, &inner_name, open)?
                        .into_iter()
                        .map(|v| Value {
                            pre: format!("{}        let mut {name}: {text} = {};\n", v.pre, v.arg),
                            arg: format!("{amp}{name}"),
                            show: v.show,
                        })
                        .collect()
                }
            },
            TypeKind::Named { path, args } => {
                let full = path.join("::");
                let written = ty_str_in(
                    &TypeKind::Named {
                        path: path.clone(),
                        args: Vec::new(),
                    },
                    self.unit,
                );
                if full == "Option" && args.len() == 1 {
                    let mut out = vec![Value::of("None", "null")];
                    for v in self.values(&args[0].kind, &format!("{name}_0"), open)? {
                        out.push(Value {
                            pre: v.pre,
                            arg: format!("Some({})", v.arg),
                            show: format!("{{\"Some\":{}}}", v.show),
                        });
                    }
                    return Some(out);
                }
                let adt = self.t.adts.get(&full)?;
                if adt.inv.is_some()
                    || !adt.generics.is_empty()
                    || !args.is_empty()
                    || open.contains(&full)
                {
                    return None;
                }
                open.push(full.clone());
                let kind = adt.kind.clone();
                let out = match kind {
                    AdtKind::Struct(fields) => {
                        let mut lists = Vec::new();
                        for (k, (_, ft)) in fields.iter().enumerate() {
                            lists.push(self.values(ft, &format!("{name}_{k}"), open));
                        }
                        let lists: Option<Vec<Vec<Value>>> = lists.into_iter().collect();
                        lists.map(|lists| {
                            self.product(&lists)
                                .into_iter()
                                .map(|vs| {
                                    let names = fields.iter().map(|(n, _)| n);
                                    let lit: Vec<String> = names
                                        .clone()
                                        .zip(&vs)
                                        .map(|(n, v)| format!("{n}: {}", v.arg))
                                        .collect();
                                    let show: Vec<String> = names
                                        .zip(&vs)
                                        .map(|(n, v)| {
                                            format!("{}:{}", crate::diag::json_str(n), v.show)
                                        })
                                        .collect();
                                    Value {
                                        pre: vs.iter().map(|v| v.pre.as_str()).collect(),
                                        arg: format!("{written} {{ {} }}", lit.join(", ")),
                                        show: format!("{{{}}}", show.join(",")),
                                    }
                                })
                                .collect::<Vec<Value>>()
                        })
                    }
                    AdtKind::Enum(variants) => {
                        let mut out = Some(Vec::new());
                        for (vn, payload) in &variants {
                            let mut lists = Vec::new();
                            for (k, pt) in payload.iter().enumerate() {
                                lists.push(self.values(pt, &format!("{name}_{k}"), open));
                            }
                            let lists: Option<Vec<Vec<Value>>> = lists.into_iter().collect();
                            let (Some(lists), Some(acc)) = (lists, out.as_mut()) else {
                                out = None;
                                break;
                            };
                            for vs in self.product(&lists) {
                                let args: Vec<&str> = vs.iter().map(|v| v.arg.as_str()).collect();
                                let show: Vec<&str> = vs.iter().map(|v| v.show.as_str()).collect();
                                let call = if args.is_empty() {
                                    String::new()
                                } else {
                                    format!("({})", args.join(", "))
                                };
                                acc.push(Value {
                                    pre: vs.iter().map(|v| v.pre.as_str()).collect(),
                                    arg: format!("{written}::{vn}{call}"),
                                    show: format!(
                                        "{{{}:[{}]}}",
                                        crate::diag::json_str(vn),
                                        show.join(",")
                                    ),
                                });
                            }
                        }
                        out
                    }
                };
                open.pop();
                let mut out = out?;
                if out.len() > M {
                    out.truncate(M);
                    self.cut = true;
                }
                out
            }
            _ => return None,
        })
    }
}

/// Whether a precondition is in the executable fragment (decision 4):
/// parameters, literals, integer and boolean operations, lengths, indexes,
/// fields.
fn runnable(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(..)
        | ExprKind::ByteLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::Bool(_)
        | ExprKind::Var(_) => true,
        ExprKind::Unary(_, a) | ExprKind::Deref(a) => runnable(a),
        ExprKind::Binary(op, a, b) => *op != BinOp::Implies && runnable(a) && runnable(b),
        ExprKind::Index { base, index } => runnable(base) && runnable(index),
        ExprKind::Field { base, .. } => runnable(base),
        ExprKind::Method { recv, name, args } => {
            name.name == "len" && args.is_empty() && runnable(recv)
        }
        _ => false,
    }
}

/// The unit at `path` and the position of its closing brace.
fn unit_end<'p>(mods: &'p [Mod], path: &str) -> Option<&'p Mod> {
    let (head, rest) = path
        .split_once("::")
        .map_or((path, None), |(h, r)| (h, Some(r)));
    let m = mods.iter().find(|m| m.name.name == head)?;
    match rest {
        None => Some(m),
        Some(r) => unit_end(&m.mods, r),
    }
}

/// The plan of a bounded run of the executable definition `def`.
pub fn plan(p: &Program, t: &Tables, sm: &SourceMap, def: &str) -> Plan {
    let defs = crate::check::defs_of(p, &t.fns);
    let by_path: BTreeMap<&str, (&str, &FnDef)> = defs
        .iter()
        .map(|(p, m, f)| (p.as_str(), (m.as_str(), *f)))
        .collect();
    let (Some(&(unit, f)), Some(sig)) = (by_path.get(def), t.fns.get(def)) else {
        return skip("method");
    };
    if sig.in_impl || sig.trait_of.is_some() || def != format!("{unit}::{}", f.name.name) {
        return skip("method");
    }
    if !sig.generics.is_empty() {
        return skip("generic");
    }
    if !Effects::ALLOC.contains(sig.effect) {
        return skip("effects");
    }
    // What the definition reaches, itself first, then its callees by path.
    let mut reached: Vec<&str> = Vec::new();
    let mut todo = vec![def];
    while let Some(d) = todo.pop() {
        if !reached.contains(&d) {
            reached.push(d);
            todo.extend(
                t.calls
                    .get(d)
                    .into_iter()
                    .flatten()
                    .rev()
                    .map(String::as_str),
            );
        }
    }
    if reached
        .iter()
        .any(|d| t.external.contains(*d) || t.may_untrusted.contains(*d))
    {
        return skip("external");
    }
    if !f.requires.iter().all(runnable) {
        return skip("requires");
    }
    let text = |s: crate::source::Span| &sm.file(s.file).text[s.lo as usize..s.hi as usize];
    let mut consts = Vec::new();
    for d in &reached {
        let Some((_, g)) = by_path.get(d) else {
            continue;
        };
        let mut none = crate::diag::Diags::default();
        for tok in crate::lexer::lex(g.body.span.file, text(g.body.span), &mut none) {
            let c = match tok.tok {
                crate::lexer::Tok::Int(v, _) => i128::try_from(v).ok(),
                crate::lexer::Tok::Byte(b) => Some(b as i128),
                crate::lexer::Tok::Char(c) => Some(c as i128),
                _ => None,
            };
            if let Some(c) = c
                && !consts.contains(&c)
            {
                consts.push(c);
            }
        }
    }
    let mut pl = Planner {
        t,
        unit,
        consts,
        cut: false,
    };
    let mut lists = Vec::new();
    for (prm, ty) in f.params.iter().zip(&sig.params) {
        let name = format!("{RUN_PREFIX}{}", prm.name.name);
        match pl.values(ty, &name, &mut Vec::new()) {
            Some(vs) => lists.push(vs),
            None => return skip("type"),
        }
    }
    let inputs = pl.product(&lists);
    let Some(m) = unit_end(&p.mods, unit) else {
        return skip("method");
    };
    let file = &sm.file(m.span.file).text;
    let Some(at) = file[..m.span.hi as usize].rfind('}') else {
        return skip("method");
    };
    // The driver: `go` has the definition's own parameters, so its
    // precondition is the text as written; `case_N` builds input `N`.
    let params: Vec<String> = f
        .params
        .iter()
        .map(|q| format!("{}: {}", q.name.name, text(q.ty.span)))
        .collect();
    let names: Vec<&str> = f.params.iter().map(|q| q.name.name.as_str()).collect();
    let call = format!("{}({})", f.name.name, names.join(", "));
    let call = if sig.ret == TypeKind::Unit {
        format!("{call};")
    } else {
        format!("let {RUN_PREFIX}r: {} = {call};", ty_str_in(&sig.ret, unit))
    };
    let pre: Vec<String> = f
        .requires
        .iter()
        .map(|e| format!("({})", text(e.span)))
        .collect();
    let body = if pre.is_empty() {
        format!("        {call}\n")
    } else {
        format!(
            "        if {} {{\n            {call}\n        }}\n",
            pre.join(" && ")
        )
    };
    let mut driver = format!(
        "\n    #[effects(alloc)]\n    fn {RUN_PREFIX}go({}) -> () {{\n{body}    }}\n",
        params.join(", ")
    );
    let mut main = String::new();
    let mut shown = Vec::new();
    for (n, vs) in inputs.iter().enumerate() {
        let pre: String = vs.iter().map(|v| v.pre.as_str()).collect();
        let args: Vec<&str> = vs.iter().map(|v| v.arg.as_str()).collect();
        driver.push_str(&format!(
            "\n    #[effects(alloc)]\n    fn {RUN_PREFIX}case_{n}() -> () {{\n{pre}        {RUN_PREFIX}go({});\n    }}\n",
            args.join(", ")
        ));
        main.push_str(&format!("        {RUN_PREFIX}case_{n}();\n"));
        let show: Vec<String> = names
            .iter()
            .zip(vs)
            .map(|(n, v)| format!("{}:{}", crate::diag::json_str(n), v.show))
            .collect();
        shown.push(format!("{{{}}}", show.join(",")));
    }
    driver.push_str(&format!(
        "\n    #[effects(alloc)]\n    fn {RUN_PREFIX}main() -> () {{\n{main}    }}\n"
    ));
    Plan {
        skipped: None,
        file: m.span.file,
        at,
        driver,
        inputs: shown,
        complete: !pl.cut,
    }
}

/// What running the driver gave: per input that ended in a check, the
/// input and the number the check left, in the order of the inputs; the
/// inputs that used up their steps; and an error when a run ended any other
/// way.
#[derive(Default)]
pub struct Ran {
    pub stops: Vec<(usize, usize)>,
    pub fuel: Vec<usize>,
    pub error: Option<String>,
}

/// Runs the driver `exe` over its `inputs` inputs: each run starts after the
/// input the last one ended on.
pub fn execute(exe: &str, inputs: usize) -> Ran {
    let mut ran = Ran::default();
    let mut start = 0usize;
    // Checks already seen stop again on later inputs: a definition is not
    // run more often than it has inputs.
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    while start < inputs {
        let out = match std::process::Command::new(exe)
            .arg(start.to_string())
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                ran.error = Some(format!("cannot run the driver: {e}"));
                break;
            }
        };
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err.lines().last().unwrap_or("");
        let mut words = line.split(' ');
        let (kind, case, check) = (
            words.next(),
            words.next().and_then(|w| w.parse::<usize>().ok()),
            words.next().and_then(|w| w.parse::<usize>().ok()),
        );
        match (out.status.code(), kind, case, check) {
            (Some(0), ..) => break,
            (Some(86), Some("stop"), Some(case), Some(check)) if case >= start => {
                if seen.insert(check) {
                    ran.stops.push((case, check));
                }
                start = case + 1;
            }
            (Some(87), Some("fuel"), Some(case), _) if case >= start => {
                ran.fuel.push(case);
                start = case + 1;
            }
            (code, ..) => {
                ran.error = Some(format!(
                    "the driver ended with {code:?} after input {start}"
                ));
                break;
            }
        }
    }
    ran
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuples_come_by_the_sum_of_their_indexes() {
        let (all, complete) = tuples(&[2, 3], 100);
        assert!(complete);
        assert_eq!(
            all,
            vec![
                vec![0, 0],
                vec![0, 1],
                vec![1, 0],
                vec![0, 2],
                vec![1, 1],
                vec![1, 2]
            ]
        );
        let (cut, complete) = tuples(&[2, 3], 4);
        assert!(!complete);
        assert_eq!(cut.len(), 4);
        assert_eq!(tuples(&[], 10), (vec![Vec::new()], true));
        assert_eq!(tuples(&[0, 3], 10), (Vec::new(), true));
    }

    #[test]
    fn integer_values_come_bounds_constants_their_neighbours_then_the_bounds_neighbours() {
        let consts = [37, 48, 0, 200];
        assert_eq!(
            ints(&consts, IntTy::U8, K_ELEM),
            vec![0, 255, 37, 48, 200, 36, 38, 47, 49, 1, 199, 201, 254]
        );
        // Cut at `k`, the constants before any neighbour.
        assert_eq!(
            ints(&consts, IntTy::U8, K),
            vec![0, 255, 37, 48, 200, 36, 38, 47]
        );
        assert_eq!(ints(&[], IntTy::I8, K), vec![-128, 127, -127, 126]);
    }
}
