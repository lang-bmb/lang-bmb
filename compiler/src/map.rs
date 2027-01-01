//! Standard maps L0-L2 and read queries (ADR-0020).

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use crate::ast::*;
use crate::diag::json_str;
use crate::source::{SourceMap, Span};
use crate::verify::{Outcome, Tables};

pub const HEADER: &str = "{\"schema\":\"bmb.map\",\"version\":1}";

/// A JSON value with keys kept in insertion order.
/// `"library":"std"` on a row of the standard library (ADR-0092 §1: the
/// map shows its units apart from the program's; a key added only where it
/// applies, ADR-0020 §1).
/// `display` of a lowered definition, when it has one.
fn display_key(display: &Option<String>) -> Vec<(&'static str, J)> {
    display
        .iter()
        .map(|d| ("display", J::S(d.clone())))
        .collect()
}

fn library_key(path: &str) -> Vec<(&'static str, J)> {
    if crate::stdlib::in_std(path) {
        vec![("library", J::S("std".into()))]
    } else {
        Vec::new()
    }
}

pub enum J {
    S(String),
    N(u64),
    B(bool),
    Null,
    A(Vec<J>),
    O(Vec<(&'static str, J)>),
}

impl J {
    pub fn render(&self) -> String {
        match self {
            J::S(s) => json_str(s),
            J::N(n) => n.to_string(),
            J::B(b) => b.to_string(),
            J::Null => "null".into(),
            J::A(xs) => format!(
                "[{}]",
                xs.iter().map(J::render).collect::<Vec<_>>().join(",")
            ),
            J::O(kv) => format!(
                "{{{}}}",
                kv.iter()
                    .map(|(k, v)| format!("{}:{}", json_str(k), v.render()))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }
    }
}

fn strs<I: IntoIterator<Item = String>>(xs: I) -> J {
    J::A(xs.into_iter().map(J::S).collect())
}

/// One definition of an `Index`: what the maps know of it without proof
/// results.
#[derive(Clone)]
pub struct Entry {
    pub path: String,
    pub unit: String,
    /// Position of the definition in program walk order (`fn_order`).
    idx: usize,
    pub file: String,
    pub line: u32,
    /// What a reader calls a definition the function-value lowering made
    /// (`Tables::shown`), when that differs from `path`.
    pub display: Option<String>,
    /// Identity, body and interface hashes (ADR-0059 §1), computed on
    /// first use: most queries never read them.
    hashes: OnceCell<crate::identity::Hashes>,
}

/// A definition as a query sees it: its index entry, its syntax and its
/// proof status.
pub struct Def<'m> {
    e: &'m Entry,
    pub f: &'m FnDef,
    pub status: &'static str,
    pub obligations: usize,
    pub failed: usize,
    pub rlimit_max: u64,
}

impl std::ops::Deref for Def<'_> {
    type Target = Entry;
    fn deref(&self) -> &Entry {
        self.e
    }
}

/// A type declaration of an `Index` (ADR-0026 §6).
#[derive(Clone)]
pub struct TypeEntry {
    pub path: String,
    pub unit: String,
    /// `"struct"`, `"enum"`, `"trait"` or `"const"` (ADR-0052 §7).
    pub kind: &'static str,
    /// The declaration in normal form on one line.
    pub text: String,
    /// Its identity (ADR-0059 §1) and the hash of its nameless text.
    pub id: String,
    pub hash: String,
    pub file: String,
    pub line: u32,
    /// As `Entry::display`.
    pub display: Option<String>,
    /// Types its fields or payloads name.
    pub names: BTreeSet<String>,
    /// The predicate of its `#[invariant(p)]` (ADR-0060 §1), by full path.
    pub inv: Option<String>,
    /// Its `#[summary("..")]` (ADR-0117).
    pub summary: Option<String>,
}

/// The text of a definition's `#[summary("..")]` (ADR-0117).
pub fn summary_of(attrs: &[Attr]) -> Option<String> {
    attrs
        .iter()
        .find(|a| a.name.name == "summary")
        .and_then(|a| match a.args.first() {
            Some(AttrArg::Str(s, _)) => Some(s.clone()),
            _ => None,
        })
}

/// The `summary` key of an L1 row, when the definition has one.
fn summary_key(s: &Option<String>) -> Option<(&'static str, J)> {
    s.as_ref().map(|s| ("summary", J::S(s.clone())))
}

#[derive(Clone)]
pub struct Unit {
    pub path: String,
    pub summary: String,
    pub units: Vec<String>,
    pub defs: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: &'static str,
    pub arg: Option<usize>,
    /// The type arguments of a call of a generic definition (ADR-0046 §3).
    pub targs: Option<String>,
}

/// Everything the maps need from a checked program except proof results.
/// It holds no reference into the program, so a long-lived MCP server keeps
/// it between calls while the program is unchanged and
/// answers each query through `Model::view`.
#[derive(Clone)]
pub struct Index {
    pub units: BTreeMap<String, Unit>,
    pub defs: BTreeMap<String, Entry>,
    /// Struct and enum declarations by path.
    pub types: BTreeMap<String, TypeEntry>,
    pub edges: BTreeSet<Edge>,
    /// Executable definitions with effect `io`, built-ins (`print_i64`)
    /// included.
    pub io: BTreeSet<String>,
    /// Per executable definition with a body (ADR-0030 §3, §5).
    pub effects: BTreeMap<String, DefEffects>,
    /// Executable definitions whose termination is not proved (ADR-0094):
    /// a `loop` without `decreases` in their body (allowed in a `nondet`
    /// function), or a call of such a definition.
    pub nonterminating: BTreeSet<String>,
    /// `edges` by target, each list in edge order.
    incoming: BTreeMap<String, Vec<Edge>>,
}

/// The effects of one executable definition (ADR-0030): what it declares,
/// what its own operations have (`alloc`: `Vec::new`, `push`, `Box::new`
/// ..; `io`: a call of a built-in `io` operation such as `print_i64`), and
/// its transitive effects `eff*`: its own and those of every executable
/// callee (a built-in or a trait method without a body by its
/// declaration). The effect check makes `eff* ⊆ declared` hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefEffects {
    pub declared: crate::check::Effects,
    pub own: crate::check::Effects,
    pub all: crate::check::Effects,
}

/// The maps of one program with one proof outcome.
/// The longest summary `overview` shows whole, in bytes (ADR-0182 §3).
const OVERVIEW_SUMMARY: usize = 120;

/// A unit's summary as `overview` shows it: whole up to `OVERVIEW_SUMMARY`
/// bytes, otherwise its longest prefix of whole characters that leaves room
/// for the `...` that marks the cut. `units` gives the whole summary.
fn unit_summary_head(s: &str) -> String {
    if s.len() <= OVERVIEW_SUMMARY {
        return s.to_string();
    }
    let mut k = OVERVIEW_SUMMARY - 3;
    while !s.is_char_boundary(k) {
        k -= 1;
    }
    format!("{}...", &s[..k])
}

pub struct Model<'p> {
    ix: Cow<'p, Index>,
    /// The program's definitions in walk order (`Entry::idx`).
    fns: Vec<&'p FnDef>,
    p: &'p Program,
    t: &'p Tables,
    /// The identities (ADR-0059), made on first use.
    ids: OnceCell<crate::identity::Ids<'p>>,
    /// Proof results by path: (obligations, failed, rlimit_max).
    status: BTreeMap<String, (usize, usize, u64)>,
    /// Trust levels other than `proved` (ADR-0029 §2), the definitions
    /// compiled with every check (§4), and the obligations only trusted
    /// facts prove, by path.
    trust: BTreeMap<String, crate::verify::Trust>,
    checked: BTreeSet<String>,
    assumed_obligations: BTreeMap<String, usize>,
    /// Rationale hashes (ADR-0029 §3), made on first use.
    rationale_hashes: OnceCell<crate::escape::Hashes<'p>>,
}

impl std::ops::Deref for Model<'_> {
    type Target = Index;
    fn deref(&self) -> &Index {
        &self.ix
    }
}

fn status_map(outcome: &Outcome) -> BTreeMap<String, (usize, usize, u64)> {
    outcome
        .statuses
        .iter()
        .map(|s| (s.path.clone(), (s.obligations, s.failed, s.rlimit_max)))
        .collect()
}

fn resolve(path: &[Ident], unit: &str, t: &Tables) -> String {
    let plain = path
        .iter()
        .map(|i| i.name.as_str())
        .collect::<Vec<_>>()
        .join("::");
    // `f`, `T::f` (an `impl` function of the unit's type) and `Trait::f` (a
    // method of the unit's trait) are local, as the checker resolves them.
    let local = format!("{unit}::{plain}");
    match t.fns.get(&local) {
        Some(sig)
            if path.len() == 1 || (path.len() == 2 && (sig.in_impl || sig.trait_of.is_some())) =>
        {
            local
        }
        _ => plain,
    }
}

/// Calls in an expression, with whether they occur in specification context.
fn calls_in_expr<'e>(
    e: &'e Expr,
    spec: bool,
    out: &mut Vec<(&'e [Ident], &'e [Expr], bool, Span)>,
) {
    match &e.kind {
        ExprKind::Closure(_) => {}
        ExprKind::Call { path, args, .. } => {
            out.push((path, args, spec, e.span));
            args.iter().for_each(|a| calls_in_expr(a, spec, out));
        }
        ExprKind::Method { recv, args, .. } => {
            calls_in_expr(recv, spec, out);
            args.iter().for_each(|a| calls_in_expr(a, spec, out));
        }
        ExprKind::Index { base, index } => {
            calls_in_expr(base, spec, out);
            calls_in_expr(index, spec, out);
        }
        ExprKind::Unary(_, x)
        | ExprKind::Ref { expr: x, .. }
        | ExprKind::Old(x)
        | ExprKind::Trigger(x) => calls_in_expr(x, spec, out),
        ExprKind::Range { lo: l, hi: r, .. } => {
            calls_in_expr(l, spec, out);
            calls_in_expr(r, spec, out);
        }
        ExprKind::Binary(_, l, r) => {
            calls_in_expr(l, spec, out);
            calls_in_expr(r, spec, out);
        }
        ExprKind::If { cond, then, els } => {
            calls_in_expr(cond, spec, out);
            calls_in_block(then, spec, out);
            if let Some(x) = els {
                calls_in_expr(x, spec, out);
            }
        }
        ExprKind::Block(b) => calls_in_block(b, spec, out),
        ExprKind::Array(xs) => xs.iter().for_each(|x| calls_in_expr(x, spec, out)),
        ExprKind::Repeat { value, .. } => calls_in_expr(value, spec, out),
        ExprKind::Quant { body, .. } => calls_in_expr(body, true, out),
        ExprKind::Field { base, .. } | ExprKind::Deref(base) | ExprKind::Try(base) => {
            calls_in_expr(base, spec, out)
        }
        ExprKind::StructLit { fields, .. } => {
            fields.iter().for_each(|(_, x)| calls_in_expr(x, spec, out))
        }
        ExprKind::Match { scrut, arms } => {
            calls_in_expr(scrut, spec, out);
            arms.iter().for_each(|a| calls_in_expr(&a.body, spec, out));
        }
        ExprKind::Return(x) | ExprKind::Break { value: x, .. } => {
            x.iter().for_each(|x| calls_in_expr(x, spec, out))
        }
        ExprKind::Loop {
            invariants,
            decreases,
            body,
            ..
        } => {
            invariants
                .iter()
                .chain(decreases.as_deref())
                .for_each(|x| calls_in_expr(x, true, out));
            calls_in_block(body, spec, out);
        }
        ExprKind::Continue { .. } => {}
        ExprKind::Int(..)
        | ExprKind::ByteLit(_)
        | ExprKind::Float(_)
        | ExprKind::ByteStr(_)
        | ExprKind::StrLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::Bool(_)
        | ExprKind::Unit
        | ExprKind::Var(_)
        | ExprKind::Path(_)
        | ExprKind::Error => {}
    }
}

fn calls_in_block<'e>(
    b: &'e Block,
    spec: bool,
    out: &mut Vec<(&'e [Ident], &'e [Expr], bool, Span)>,
) {
    for s in &b.stmts {
        match s {
            Stmt::Let { init, .. } | Stmt::LetFields { init, .. } => calls_in_expr(init, spec, out),
            Stmt::Assign { target, value, .. } => {
                calls_in_expr(target, spec, out);
                calls_in_expr(value, spec, out);
            }
            Stmt::While {
                cond,
                invariants,
                decreases,
                body,
                ..
            } => {
                calls_in_expr(cond, spec, out);
                invariants.iter().for_each(|i| calls_in_expr(i, true, out));
                if let Some(d) = decreases {
                    calls_in_expr(d, true, out);
                }
                calls_in_block(body, spec, out);
            }
            Stmt::For {
                lo,
                hi,
                invariants,
                body,
                ..
            } => {
                calls_in_expr(lo, spec, out);
                calls_in_expr(hi, spec, out);
                invariants.iter().for_each(|i| calls_in_expr(i, true, out));
                calls_in_block(body, spec, out);
            }
            Stmt::Assert { cond, .. } | Stmt::Assume { cond, .. } => calls_in_expr(cond, true, out),
            Stmt::Expr(e) => calls_in_expr(e, spec, out),
            Stmt::Proof { body, .. } => calls_in_block(body, true, out),
        }
    }
    if let Some(t) = &b.tail {
        calls_in_expr(t, spec, out);
    }
}

fn walk(m: &Mod, prefix: &str, t: &Tables, units: &mut BTreeMap<String, Unit>) {
    let mp = format!("{prefix}{}", m.name.name);
    let summary = m
        .attrs
        .iter()
        .find_map(|a| match a.args.first() {
            Some(AttrArg::Str(s, _)) if a.name.name == "summary" => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let mut sub: Vec<String> = m
        .mods
        .iter()
        .map(|s| format!("{mp}::{}", s.name.name))
        .collect();
    sub.sort();
    // Functions, `impl` functions (`unit::T::f`) and types (ADR-0026 §6).
    let mut defs: Vec<String> = m
        .fns
        .iter()
        .map(|f| format!("{mp}::{}", f.name.name))
        .chain(
            m.impls
                .iter()
                .flat_map(|i| i.fns.iter().map(move |f| (i, f)))
                .map(|(i, f)| format!("{mp}::{}::{}", i.ty.name, f.name.name)),
        )
        .chain(m.types.iter().map(|t| format!("{mp}::{}", t.name.name)))
        .chain(m.consts.iter().map(|c| format!("{mp}::{}", c.name.name)))
        .chain(m.traits.iter().map(|t| format!("{mp}::{}", t.name.name)))
        .chain(m.traits.iter().flat_map(|t| {
            let mp = &mp;
            t.fns
                .iter()
                .filter(|tf| tf.has_body)
                .map(move |tf| format!("{mp}::{}::{}", t.name.name, tf.f.name.name))
        }))
        .chain(
            m.trait_impls
                .iter()
                .flat_map(|i| i.fns.iter())
                .filter_map(|f| {
                    t.fns
                        .values()
                        .find(|s| s.in_impl && s.span == f.span && s.path.starts_with('<'))
                        .map(|s| s.path.clone())
                }),
        )
        .collect();
    defs.sort();
    units.insert(
        mp.clone(),
        Unit {
            path: mp.clone(),
            summary,
            units: sub,
            defs,
        },
    );
    for s in &m.mods {
        walk(s, &format!("{mp}::"), t, units);
    }
}

/// The type declarations of a unit and its sub-units: (path, unit, decl).
fn walk_types<'p>(m: &'p Mod, prefix: &str, out: &mut Vec<(String, String, &'p TypeDef)>) {
    let mp = format!("{prefix}{}", m.name.name);
    for s in &m.mods {
        walk_types(s, &format!("{mp}::"), out);
    }
    for t in &m.types {
        out.push((format!("{mp}::{}", t.name.name), mp.clone(), t));
    }
}

/// The trait declarations of a program: (path, unit, decl).
fn walk_traits(p: &Program) -> Vec<(String, String, &TraitDef)> {
    fn walk<'p>(m: &'p Mod, prefix: &str, out: &mut Vec<(String, String, &'p TraitDef)>) {
        let mp = format!("{prefix}{}", m.name.name);
        for s in &m.mods {
            walk(s, &format!("{mp}::"), out);
        }
        for t in &m.traits {
            out.push((format!("{mp}::{}", t.name.name), mp.clone(), t));
        }
    }
    let mut out = Vec::new();
    for m in &p.mods {
        walk(m, "", &mut out);
    }
    out
}

/// The data types a type names (full paths, declared ones only).
fn named_types(t: &TypeKind, tb: &Tables, out: &mut BTreeSet<String>) {
    match t {
        TypeKind::Named { path, args } => {
            let p = path.join("::");
            if tb.adts.contains_key(&p) {
                out.insert(p);
            }
            args.iter().for_each(|a| named_types(&a.kind, tb, out));
        }
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            named_types(&e.kind, tb, out)
        }
        TypeKind::Ref { inner, .. } => named_types(&inner.kind, tb, out),
        _ => {}
    }
}

/// Every expression of a definition (contracts and body), for the types
/// their values have.
fn exprs_of(f: &FnDef) -> Vec<&Expr> {
    fn block<'e>(b: &'e Block, out: &mut Vec<&'e Expr>) {
        for s in &b.stmts {
            match s {
                Stmt::Let { init, .. } | Stmt::LetFields { init, .. } => expr(init, out),
                Stmt::Assign { target, value, .. } => {
                    expr(target, out);
                    expr(value, out);
                }
                Stmt::While {
                    cond,
                    invariants,
                    decreases,
                    body,
                    ..
                } => {
                    expr(cond, out);
                    invariants.iter().for_each(|x| expr(x, out));
                    decreases.iter().for_each(|x| expr(x, out));
                    block(body, out);
                }
                Stmt::For {
                    lo,
                    hi,
                    invariants,
                    body,
                    ..
                } => {
                    expr(lo, out);
                    expr(hi, out);
                    invariants.iter().for_each(|x| expr(x, out));
                    block(body, out);
                }
                Stmt::Assert { cond, .. } | Stmt::Assume { cond, .. } => expr(cond, out),
                Stmt::Expr(e) => expr(e, out),
                Stmt::Proof { body, .. } => block(body, out),
            }
        }
        if let Some(t) = &b.tail {
            expr(t, out);
        }
    }
    fn expr<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
        out.push(e);
        match &e.kind {
            ExprKind::Closure(_) => {}
            ExprKind::Call { args, .. } | ExprKind::Array(args) => {
                args.iter().for_each(|a| expr(a, out))
            }
            ExprKind::Method { recv, args, .. } => {
                expr(recv, out);
                args.iter().for_each(|a| expr(a, out));
            }
            ExprKind::Index { base, index } => {
                expr(base, out);
                expr(index, out);
            }
            ExprKind::Unary(_, x)
            | ExprKind::Ref { expr: x, .. }
            | ExprKind::Old(x)
            | ExprKind::Trigger(x)
            | ExprKind::Deref(x)
            | ExprKind::Try(x)
            | ExprKind::Field { base: x, .. }
            | ExprKind::Repeat { value: x, .. }
            | ExprKind::Quant { body: x, .. } => expr(x, out),
            ExprKind::Range { lo: l, hi: r, .. } => {
                expr(l, out);
                expr(r, out);
            }
            ExprKind::Binary(_, l, r) => {
                expr(l, out);
                expr(r, out);
            }
            ExprKind::If { cond, then, els } => {
                expr(cond, out);
                block(then, out);
                els.iter().for_each(|x| expr(x, out));
            }
            ExprKind::Block(b) => block(b, out),
            ExprKind::StructLit { fields, rest, .. } => {
                fields.iter().for_each(|(_, x)| expr(x, out));
                rest.iter().for_each(|x| expr(x, out));
            }
            ExprKind::Match { scrut, arms } => {
                expr(scrut, out);
                arms.iter().for_each(|a| expr(&a.body, out));
            }
            ExprKind::Return(x) | ExprKind::Break { value: x, .. } => {
                x.iter().for_each(|x| expr(x, out))
            }
            ExprKind::Loop {
                invariants,
                decreases,
                body,
                ..
            } => {
                invariants
                    .iter()
                    .chain(decreases.as_deref())
                    .for_each(|x| expr(x, out));
                block(body, out);
            }
            ExprKind::Continue { .. } => {}
            ExprKind::Path(_)
            | ExprKind::Int(..)
            | ExprKind::ByteLit(_)
            | ExprKind::Float(_)
            | ExprKind::ByteStr(_)
            | ExprKind::StrLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::Bool(_)
            | ExprKind::Unit
            | ExprKind::Var(_)
            | ExprKind::Error => {}
        }
    }
    let mut out = Vec::new();
    for c in f
        .requires
        .iter()
        .chain(&f.ensures)
        .chain(f.decreases.iter())
    {
        expr(c, &mut out);
    }
    block(&f.body, &mut out);
    out
}

/// The scope of a query: the paths its arguments name. A
/// path selects what it names and everything under it: `u` the unit, its
/// definitions, types and inner units; `u::f` the definition; `u::T` the
/// type and its `impl` functions.
pub struct Scope(Vec<String>);

impl Scope {
    /// Whether the definition or type at `path` in unit `unit` (a unit: its
    /// own path twice) is in the scope: the path or the unit is one of the
    /// scope's paths or under one. The unit counts because the paths of
    /// the definitions the function-value lowering makes do not start with
    /// their unit's (`<u::__closure$0 as ..>::call`).
    pub fn has(&self, path: &str, unit: &str) -> bool {
        self.0.iter().any(|p| under(path, p) || under(unit, p))
    }
}

/// The rows of the built-ins `shown` takes, by path: `surface` shows what a
/// caller needs of one (L1), `find` that it is there (L0).
fn builtin_rows(level: &str, shown: impl Fn(&str) -> bool) -> Vec<(String, J)> {
    let all = crate::check::builtin_rows().into_iter();
    all.filter(|b| shown(&b.0))
        .map(|(path, kind, text, effects)| {
            let mut row = vec![("level", J::S(level.into()))];
            row.extend((level == "L0").then(|| ("kind", J::S("def".into()))));
            row.push(("path", J::S(path.clone())));
            row.push(("def_kind", J::S(kind.into())));
            if level == "L1" {
                row.push(("signature", J::S(text)));
                row.extend((kind == "fn").then_some(("effects", J::S(effects))));
            }
            row.push(("status", J::S("built-in".into())));
            (path, J::O(row))
        })
        .collect()
}

/// Whether `path` is `prefix` or under it (`prefix::..`).
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

/// What `query text` shows of a line that holds the pattern at byte `at`
/// (`len` bytes): the line without the blanks around it when that is at
/// most `TEXT_SHOWN` bytes, else `TEXT_BEFORE` bytes before the occurrence
/// to `TEXT_SHOWN` bytes in all (cut at character boundaries), with `..`
/// where the line goes on. A row's size does not grow with the line.
fn around(line: &str, at: usize, len: usize) -> String {
    const TEXT_SHOWN: usize = 200;
    const TEXT_BEFORE: usize = 60;
    let trimmed = line.trim();
    if trimmed.len() <= TEXT_SHOWN {
        return trimmed.to_string();
    }
    let mut lo = at.saturating_sub(TEXT_BEFORE);
    while !line.is_char_boundary(lo) {
        lo -= 1;
    }
    let mut hi = (lo + TEXT_SHOWN).max(at + len).min(line.len());
    while !line.is_char_boundary(hi) {
        hi += 1;
    }
    let mut out = String::new();
    if !line[..lo].trim().is_empty() {
        out.push_str("..");
    }
    out.push_str(line[lo..hi].trim());
    if !line[hi..].trim().is_empty() {
        out.push_str("..");
    }
    out
}

/// Whether `path` in `unit` is in `scope`; no scope is the whole program.
fn within(scope: Option<&Scope>, path: &str, unit: &str) -> bool {
    scope.is_none_or(|s| s.has(path, unit))
}

/// The head of a summary row: `"summary":true`, and the scope's paths
/// when the query was given one (its counts are then those of the scope).
fn summary_head(scope: Option<&Scope>) -> Vec<(&'static str, J)> {
    let mut kv = vec![("summary", J::B(true))];
    if let Some(s) = scope {
        kv.push(("scope", strs(s.0.clone())));
    }
    kv
}

/// The byte budget of a bounded response (ADR-0127).
pub const RESPONSE_BUDGET: usize = 32 * 1024;

/// A window on a JSONL response (ADR-0127): the rows from `offset`, as many
/// whole rows as fit `budget` bytes (the first of them always, so every
/// offset makes progress) and at most `limit`. When that is not every row
/// of `text`, a last row says so: the offset, the rows shown, the rows and
/// bytes of the whole response and, while rows remain, the offset to go on
/// from. A response shown whole is returned as it is.
pub fn bound(text: &str, budget: usize, offset: usize, limit: Option<usize>) -> String {
    let rows: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    let mut shown = 0;
    for r in rows.iter().skip(offset) {
        if limit.is_some_and(|l| shown >= l) || (shown > 0 && out.len() + r.len() + 1 > budget) {
            break;
        }
        out.push_str(r);
        out.push('\n');
        shown += 1;
    }
    if shown == rows.len() {
        return text.to_string();
    }
    let mut kv = vec![
        ("truncated", J::B(true)),
        ("offset", J::N(offset as u64)),
        ("shown", J::N(shown as u64)),
        ("rows", J::N(rows.len() as u64)),
        ("bytes", J::N(text.len() as u64)),
    ];
    if offset + shown < rows.len() {
        kv.push(("next", J::N((offset + shown) as u64)));
        kv.push((
            "hint",
            J::S("continue from `next` with `offset`, or ask for less: scope paths, `overview`, a smaller depth or edge kinds".into()),
        ));
    }
    out.push_str(&J::O(kv).render());
    out.push('\n');
    out
}

/// The edge kinds of the L2 map, as `edges` filters them.
pub const EDGE_KINDS: [&str; 11] = [
    "calls",
    "const",
    "contract",
    "passes",
    "proof_calls",
    "reads",
    "spec_calls",
    "trait",
    "types",
    "uses",
    "writes",
];

impl Index {
    /// The scope the paths `paths` name (sorted, each once), `None` for
    /// none. A path that names no unit, definition or type and has nothing
    /// under it is an error.
    pub fn scope(&self, paths: &[String]) -> Result<Option<Scope>, String> {
        if paths.is_empty() {
            return Ok(None);
        }
        for p in paths {
            let known = self
                .units
                .keys()
                .chain(self.defs.keys())
                .chain(self.types.keys())
                .any(|k| under(k, p));
            if !known {
                return Err(format!("unknown definition or unit `{p}`"));
            }
        }
        let paths: BTreeSet<String> = paths.iter().cloned().collect();
        Ok(Some(Scope(paths.into_iter().collect())))
    }

    /// Builds the index of a checked program.
    pub fn build(p: &Program, t: &Tables, sm: &SourceMap) -> Index {
        let mut units = BTreeMap::new();
        for m in &p.mods {
            walk(m, "", t, &mut units);
        }
        let list = crate::check::defs_of(p, &t.fns);
        let mut defs = BTreeMap::new();
        let mut edges = BTreeSet::new();
        let shown = |path: &str| Some(t.shown(path)).filter(|s| s != path);
        // A generated definition is where the closure, function item or
        // bound it stands for is written.
        let at = |path: &str, sp: Span| t.at.get(path).copied().unwrap_or(sp);
        // Each executable body, for the `passes` edges below.
        let mut bodies: Vec<(String, Span)> = Vec::new();
        for (idx, (path, unit, f)) in list.into_iter().enumerate() {
            let here = at(&path, f.name.span);
            let (line, _) = sm.line_col(here.file, here.lo);
            bodies.push((path.clone(), f.body.span));

            // Edges.
            let mut calls = Vec::new();
            let mut contract = Vec::new();
            for c in f
                .requires
                .iter()
                .chain(&f.ensures)
                .chain(f.decreases.iter())
            {
                calls_in_expr(c, true, &mut contract);
            }
            calls_in_block(&f.body, f.kind != FnKind::Exec, &mut calls);
            let targs_of = |sp: &Span| {
                t.targs.get(&(sp.file, sp.lo, sp.hi)).map(|ts| {
                    ts.iter()
                        .map(crate::check::ty_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
            };
            for (cp, _, _, sp) in &contract {
                edges.insert(Edge {
                    from: path.clone(),
                    to: resolve(cp, &unit, t),
                    kind: "contract",
                    arg: None,
                    targs: targs_of(sp),
                });
            }
            for (cp, args, spec, sp) in &calls {
                let mut to = resolve(cp, &unit, t);
                // A trait call with a known `Self` names its impl's
                // function (ADR-0051: the resolved target).
                if let Some(ts) = t.targs.get(&(sp.file, sp.lo, sp.hi))
                    && let Some((imp, _)) = crate::check::dispatch(&t.fns, &t.trait_impls, &to, ts)
                {
                    to = imp;
                }
                // A variant constructor (`Some(x)`, `E::V(..)`) is no call.
                if !t.fns.contains_key(&to) {
                    continue;
                }
                // A lemma call (ADR-0062 §3): who relies on its `ensures`.
                let kind = if t.fns.get(&to).is_some_and(|s| s.kind == FnKind::Proof) {
                    "proof_calls"
                } else if f.kind == FnKind::Spec {
                    "spec_calls"
                } else if *spec {
                    "contract"
                } else {
                    "calls"
                };
                if kind == "calls"
                    && let Some(sig) = t.fns.get(&to)
                {
                    for (k, pt) in sig.params.iter().enumerate() {
                        if matches!(pt, TypeKind::Ref { mutable: true, .. }) && k < args.len() {
                            edges.insert(Edge {
                                from: path.clone(),
                                to: to.clone(),
                                kind: "writes",
                                arg: Some(k),
                                targs: None,
                            });
                        }
                    }
                }
                edges.insert(Edge {
                    from: path.clone(),
                    to,
                    kind,
                    arg: None,
                    targs: targs_of(sp),
                });
            }
            // The data types the definition names: its signature, locals
            // and the values of its expressions (ADR-0026 §6).
            let mut named = BTreeSet::new();
            if let Some(sig) = t.fns.get(&path) {
                sig.params
                    .iter()
                    .chain([&sig.ret])
                    .for_each(|x| named_types(x, t, &mut named));
                // The traits its type parameters are bounded by (ADR-0046):
                // a slice holds their declarations (principle 5).
                for g in &sig.generics {
                    named.extend(g.bounds.iter().filter(|b| b.contains("::")).cloned());
                }
            }
            for (cp, _, _, _) in calls.iter().chain(&contract) {
                if let Some(tr) = t
                    .fns
                    .get(&resolve(cp, &unit, t))
                    .and_then(|s| s.trait_of.clone())
                {
                    named.insert(tr);
                }
            }
            if let Some(ls) = t.locals.get(&path) {
                ls.values().for_each(|x| named_types(x, t, &mut named));
            }
            for e in exprs_of(f) {
                if let Some(x) = t.types.get(&(e.span.file, e.span.lo, e.span.hi)) {
                    named_types(x, t, &mut named);
                }
            }
            for ty in named {
                edges.insert(Edge {
                    from: path.clone(),
                    to: ty,
                    kind: "types",
                    arg: None,
                    targs: None,
                });
            }
            for a in f.attrs.iter().filter(|a| a.name.name == "uses") {
                for x in &a.args {
                    if let AttrArg::Ident(i) = x {
                        let to = crate::check::uses_target(&i.name, &unit, &t.fns)
                            .unwrap_or_else(|| i.name.clone());
                        edges.insert(Edge {
                            from: path.clone(),
                            to,
                            kind: "uses",
                            arg: None,
                            targs: None,
                        });
                    }
                }
            }
            // The default context reveals as `#[uses]` does (ADR-0095 A1):
            // a `uses` edge too, so `impact` and `query contracts` see it.
            for to in t.context.get(&path).into_iter().flatten() {
                edges.insert(Edge {
                    from: path.clone(),
                    to: to.clone(),
                    kind: "uses",
                    arg: None,
                    targs: None,
                });
            }
            // The `const`s it reads (ADR-0052 §7): its meaning changes with
            // their values.
            for to in t.const_reads.get(&path).into_iter().flatten() {
                edges.insert(Edge {
                    from: path.clone(),
                    to: to.clone(),
                    kind: "reads",
                    arg: None,
                    targs: None,
                });
            }
            defs.insert(
                path.clone(),
                Entry {
                    display: shown(&path),
                    path,
                    unit,
                    idx,
                    file: sm.name(here.file).to_string(),
                    line,
                    hashes: OnceCell::new(),
                },
            );
        }
        // A function value passed: from the definition
        // whose body holds the argument (the innermost, a closure inside a
        // closure is passed by the outer one) to the closure's `call` or the
        // function item.
        for (sp, to) in &t.passes {
            let holds = |b: &Span| b.file == sp.file && b.lo <= sp.lo && sp.hi <= b.hi;
            if let Some((from, _)) = bodies
                .iter()
                .filter(|(_, b)| holds(b))
                .min_by_key(|(_, b)| b.hi - b.lo)
            {
                edges.insert(Edge {
                    from: from.clone(),
                    to: to.clone(),
                    kind: "passes",
                    arg: None,
                    targs: None,
                });
            }
        }
        // Type and trait identities (ADR-0059 §1): they reach only types,
        // traits and the spec fns trait contracts name.
        let ids = crate::identity::Ids::new(p, t);
        let ident =
            |k: crate::identity::Key| ids.get(&k).map(|h| (h.id, h.body)).unwrap_or_default();
        let mut list = Vec::new();
        for m in &p.mods {
            walk_types(m, "", &mut list);
        }
        let mut types = BTreeMap::new();
        for (path, unit, tr) in walk_traits(p) {
            let here = at(&path, tr.name.span);
            let (line, _) = sm.line_col(here.file, here.lo);
            let text = crate::fmt::trait_text(tr);
            let (id, hash) = ident(crate::identity::Key::Trait(path.clone()));
            types.insert(
                path.clone(),
                TypeEntry {
                    kind: "trait",
                    id,
                    hash,
                    text,
                    file: sm.name(here.file).to_string(),
                    line,
                    display: shown(&path),
                    names: BTreeSet::new(),
                    inv: None,
                    summary: summary_of(&tr.attrs),
                    unit,
                    path,
                },
            );
        }
        for (path, unit, td) in list {
            let here = at(&path, td.name.span);
            let (line, _) = sm.line_col(here.file, here.lo);
            let mut names = BTreeSet::new();
            if let Some(a) = t.adts.get(&path) {
                match &a.kind {
                    crate::check::AdtKind::Struct(fs) => {
                        fs.iter().for_each(|(_, x)| named_types(x, t, &mut names))
                    }
                    crate::check::AdtKind::Enum(vs) => vs
                        .iter()
                        .flat_map(|(_, ps)| ps.iter())
                        .for_each(|x| named_types(x, t, &mut names)),
                }
            }
            let (id, hash) = ident(crate::identity::Key::Type(path.clone()));
            types.insert(
                path.clone(),
                TypeEntry {
                    kind: match td.kind {
                        TypeDefKind::Struct(_) => "struct",
                        TypeDefKind::Enum(_) => "enum",
                    },
                    text: crate::fmt::type_text(td),
                    id,
                    hash,
                    file: sm.name(here.file).to_string(),
                    line,
                    display: shown(&path),
                    names,
                    inv: t.adts.get(&path).and_then(|a| a.inv.clone()),
                    summary: summary_of(&td.attrs),
                    unit,
                    path,
                },
            );
        }
        // `const`s (ADR-0052 §7): the declaration with its evaluated value
        // is the surface; one reading another is an edge.
        fn walk_consts<'p>(
            m: &'p Mod,
            prefix: &str,
            out: &mut Vec<(String, String, &'p ConstDef)>,
        ) {
            let mp = format!("{prefix}{}", m.name.name);
            for c in &m.consts {
                out.push((format!("{mp}::{}", c.name.name), mp.clone(), c));
            }
            for s in &m.mods {
                walk_consts(s, &format!("{mp}::"), out);
            }
        }
        let mut cl = Vec::new();
        for m in &p.mods {
            walk_consts(m, "", &mut cl);
        }
        for (path, unit, c) in cl {
            let Some(k) = t.consts.get(&path) else {
                continue;
            };
            let (line, _) = sm.line_col(c.name.span.file, c.name.span.lo);
            let value = k
                .value
                .as_ref()
                .map_or_else(|| "?".to_string(), crate::consts::value_text);
            let text = format!(
                "const {}: {} = {value}",
                c.name.name,
                crate::check::ty_str(&k.ty)
            );
            let hash = crate::sha256::hex(text.as_bytes());
            for to in t.const_reads.get(&path).into_iter().flatten() {
                edges.insert(Edge {
                    from: path.clone(),
                    to: to.clone(),
                    kind: "reads",
                    arg: None,
                    targs: None,
                });
            }
            let mut names = BTreeSet::new();
            named_types(&k.ty, t, &mut names);
            types.insert(
                path.clone(),
                TypeEntry {
                    kind: "const",
                    text,
                    id: hash.clone(),
                    hash,
                    file: sm.name(c.name.span.file).to_string(),
                    line,
                    display: None,
                    names,
                    inv: None,
                    summary: summary_of(&c.attrs),
                    unit,
                    path,
                },
            );
        }
        let io = t
            .fns
            .iter()
            .filter(|(_, s)| s.kind == FnKind::Exec && s.effect.contains(crate::check::Effects::IO))
            .map(|(p, _)| p.clone())
            .collect();
        let mut incoming: BTreeMap<String, Vec<Edge>> = BTreeMap::new();
        for e in &edges {
            incoming.entry(e.to.clone()).or_default().push(e.clone());
        }
        let effects = def_effects(t, &edges);
        let nonterminating = nonterminating(p, t);
        Index {
            units,
            defs,
            types,
            edges,
            io,
            effects,
            nonterminating,
            incoming,
        }
    }
}

/// `Index::nonterminating`: the executable definitions with a `loop`
/// without `decreases` (ADR-0094), and every definition that calls one,
/// transitively over the checker's call graph. The rows of `bmb verify`
/// carry the same mark (ADR-0160).
pub fn nonterminating(p: &Program, t: &Tables) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for (path, _, f) in crate::check::defs_of(p, &t.fns) {
        if f.kind != FnKind::Exec {
            continue;
        }
        let mut found = false;
        for e in crate::lint::block_exprs(&f.body) {
            crate::lint::each_expr(e, &mut |x| {
                if matches!(
                    &x.kind,
                    ExprKind::Loop {
                        decreases: None,
                        ..
                    }
                ) {
                    found = true;
                }
            });
        }
        if found {
            out.insert(path);
        }
    }
    loop {
        let add: Vec<String> = t
            .calls
            .iter()
            .filter(|(from, to)| !out.contains(*from) && to.iter().any(|c| out.contains(c)))
            .map(|(from, _)| from.clone())
            .collect();
        if add.is_empty() {
            return out;
        }
        out.extend(add);
    }
}

/// `Index::effects`: each executable definition's declared, own and
/// transitive effects, the last a fixed point over the `calls` edges.
fn def_effects(t: &Tables, edges: &BTreeSet<Edge>) -> BTreeMap<String, DefEffects> {
    use crate::check::Effects;
    let mut calls: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for e in edges.iter().filter(|e| e.kind == "calls") {
        calls
            .entry(e.from.as_str())
            .or_default()
            .push(e.to.as_str());
    }
    let declared = |p: &str| t.fns.get(p).map_or(Effects::PURE, |s| s.effect);
    let builtin = |p: &str| t.fns.get(p).is_some_and(|s| s.builtin);
    let mut out: BTreeMap<String, DefEffects> = t
        .effect_needs
        .iter()
        .map(|(p, (own_ops, _))| {
            let io_ops = calls
                .get(p.as_str())
                .into_iter()
                .flatten()
                .filter(|c| builtin(c))
                .fold(Effects::PURE, |acc, c| acc.union(declared(c)));
            let own = own_ops.union(io_ops);
            let e = DefEffects {
                declared: declared(p),
                own,
                all: own,
            };
            (p.clone(), e)
        })
        .collect();
    loop {
        let mut changed = false;
        let paths: Vec<String> = out.keys().cloned().collect();
        for p in &paths {
            let mut all = out[p].all;
            for c in calls.get(p.as_str()).into_iter().flatten() {
                all = all.union(match out.get(*c) {
                    Some(d) => d.all,
                    None => declared(c),
                });
            }
            if all != out[p].all {
                out.get_mut(p).unwrap().all = all;
                changed = true;
            }
        }
        if !changed {
            break out;
        }
    }
}

impl<'p> Model<'p> {
    /// Builds the index of a checked program and its maps with `outcome`.
    pub fn build(p: &'p Program, t: &'p Tables, sm: &SourceMap, outcome: &Outcome) -> Model<'p> {
        let ix = Index::build(p, t, sm);
        Model::with(Cow::Owned(ix), p, t, outcome)
    }

    /// The maps of `p` with `outcome` over an index built before from the
    /// same program (`Index::build(p, t, ..)`). Costs one walk over the
    /// definitions; nothing is recomputed.
    pub fn view(ix: &'p Index, p: &'p Program, t: &'p Tables, outcome: &Outcome) -> Model<'p> {
        Model::with(Cow::Borrowed(ix), p, t, outcome)
    }

    fn with(ix: Cow<'p, Index>, p: &'p Program, t: &'p Tables, outcome: &Outcome) -> Model<'p> {
        // Walk order, as `Index::build`'s entries count it.
        let fns = crate::check::defs_of(p, &t.fns)
            .into_iter()
            .map(|(_, _, f)| f)
            .collect();
        Model {
            ix,
            fns,
            p,
            t,
            ids: OnceCell::new(),
            status: status_map(outcome),
            trust: outcome
                .statuses
                .iter()
                .filter(|s| s.trust != crate::verify::Trust::Proved)
                .map(|s| (s.path.clone(), s.trust))
                .collect(),
            checked: outcome.checked.clone(),
            assumed_obligations: outcome.assumed_obligations.clone(),
            rationale_hashes: OnceCell::new(),
        }
    }

    /// The escape keys of a definition's L1 and `status` rows (ADR-0029 §5): `trust` (`proved`, `assumed`, `external`, `failed`),
    /// `escapes` (its `assume` statements, one more for `#[external_body]`),
    /// `assumed_obligations`, `checked` (compiled with every check),
    /// `rationale` (`none`, `confirmed`, `unconfirmed`: every rationale
    /// carries the hash it is bound to, §3) and `rationale_kinds`.
    fn escape_keys(&self, d: &Def) -> Vec<(&'static str, J)> {
        let trust = if d.failed > 0 {
            "failed"
        } else {
            self.trust.get(&d.path).map_or("proved", |t| t.name())
        };
        let e = crate::escape::of(d.f);
        let rationale = match e.rationales.is_empty() {
            true => "none",
            false => {
                let h = self
                    .rationale_hashes
                    .get_or_init(|| crate::escape::Hashes::new(self.p, self.t));
                match h.of(&d.path).and_then(|h| crate::escape::confirmed(&e, &h)) {
                    Some(true) => "confirmed",
                    _ => "unconfirmed",
                }
            }
        };
        let kinds: BTreeSet<String> = e.rationales.iter().filter_map(|r| r.kind.clone()).collect();
        vec![
            ("trust", J::S(trust.into())),
            ("escapes", J::N(e.count() as u64)),
            (
                "assumed_obligations",
                J::N(self.assumed_obligations.get(&d.path).copied().unwrap_or(0) as u64),
            ),
            (
                "checked",
                J::B(d.f.kind == FnKind::Exec && self.checked.contains(&d.path)),
            ),
            ("rationale", J::S(rationale.into())),
            (
                "rationale_kinds",
                strs(kinds.into_iter().collect::<Vec<_>>()),
            ),
        ]
    }

    /// The `status` summary's escape keys (ADR-0029 §5): definitions by
    /// trust level, escapes, and definitions with an unconfirmed rationale.
    fn escape_summary(&self, scope: Option<&Scope>) -> Vec<(&'static str, J)> {
        let (mut proved, mut assumed, mut external, mut escapes, mut unconfirmed) = (0, 0, 0, 0, 0);
        for d in self.defs_in(scope) {
            let keys = self.escape_keys(&d);
            let get = |k: &str| keys.iter().find(|(n, _)| *n == k).map(|(_, v)| v);
            match get("trust") {
                Some(J::S(t)) if t == "proved" => proved += 1,
                Some(J::S(t)) if t == "assumed" => assumed += 1,
                Some(J::S(t)) if t == "external" => external += 1,
                _ => {}
            }
            if let Some(J::N(n)) = get("escapes") {
                escapes += n;
            }
            if matches!(get("rationale"), Some(J::S(r)) if r == "unconfirmed") {
                unconfirmed += 1;
            }
        }
        vec![
            ("proved", J::N(proved)),
            ("assumed", J::N(assumed)),
            ("external", J::N(external)),
            ("escapes", J::N(escapes)),
            ("unconfirmed", J::N(unconfirmed)),
        ]
    }

    /// `e` as a query sees it.
    pub fn view_def<'m>(&'m self, e: &'m Entry) -> Def<'m> {
        let (obligations, failed, rlimit_max) =
            self.status.get(&e.path).copied().unwrap_or((0, 0, 0));
        let status = if failed > 0 {
            "failed"
        } else if obligations > 0 {
            "verified"
        } else {
            "none"
        };
        Def {
            e,
            f: self.fns[e.idx],
            status,
            obligations,
            failed,
            rlimit_max,
        }
    }

    /// The definition at `path`.
    pub fn def(&self, path: &str) -> Option<Def<'_>> {
        self.ix.defs.get(path).map(|e| self.view_def(e))
    }

    /// Every definition, by path.
    pub fn all_defs(&self) -> impl Iterator<Item = Def<'_>> {
        self.ix.defs.values().map(|e| self.view_def(e))
    }

    /// The definitions in `scope`, by path.
    fn defs_in<'m>(&'m self, scope: Option<&'m Scope>) -> impl Iterator<Item = Def<'m>> {
        self.all_defs()
            .filter(move |d| within(scope, &d.path, &d.unit))
    }

    /// Whether the definition at `path` is in `scope` (its unit is the
    /// index's); no scope is the whole program.
    fn path_in(&self, scope: Option<&Scope>, path: &str) -> bool {
        scope.is_none_or(|s| self.defs.get(path).is_some_and(|d| s.has(&d.path, &d.unit)))
    }

    /// Identity, body and interface hashes of `d` (ADR-0059 §1).
    fn hashes<'m>(&'m self, d: &Def<'m>) -> &'m crate::identity::Hashes {
        let e: &'m Entry = d.e;
        e.hashes.get_or_init(|| {
            self.ids
                .get_or_init(|| crate::identity::Ids::new(self.p, self.t))
                .def(&e.path)
                .expect("an indexed definition has an identity")
        })
    }

    // ---------- rows ----------

    fn l0_unit(&self, u: &Unit) -> J {
        J::O(
            vec![
                ("level", J::S("L0".into())),
                ("kind", J::S("unit".into())),
                ("path", J::S(u.path.clone())),
                ("summary", J::S(u.summary.clone())),
                ("units", strs(u.units.clone())),
                ("defs", strs(u.defs.clone())),
            ]
            .into_iter()
            .chain(library_key(&u.path))
            .collect(),
        )
    }

    /// A unit's row in `overview` (ADR-0127): what the L0 row says with the
    /// lists as counts, so the row's size does not grow with the unit.
    fn overview_unit(&self, u: &Unit) -> J {
        let types = self.types.values().filter(|t| t.unit == u.path).count();
        J::O(
            vec![
                ("kind", J::S("unit".into())),
                ("path", J::S(u.path.clone())),
                ("summary", J::S(unit_summary_head(&u.summary))),
                ("units", J::N(u.units.len() as u64)),
                ("defs", J::N(u.defs.len() as u64)),
                ("types", J::N(types as u64)),
            ]
            .into_iter()
            .chain(library_key(&u.path))
            .collect(),
        )
    }

    fn def_kind(d: &Def) -> &'static str {
        match d.f.kind {
            FnKind::Exec => "fn",
            FnKind::Spec => "spec fn",
            FnKind::Proof => "proof fn",
        }
    }

    fn l0_def(&self, d: &Def) -> J {
        J::O(
            vec![
                ("level", J::S("L0".into())),
                ("kind", J::S("def".into())),
                ("path", J::S(d.path.clone())),
                ("def_kind", J::S(Self::def_kind(d).into())),
                (
                    "hash",
                    J::S(self.hashes(d).body.chars().take(7 + 12).collect()),
                ),
            ]
            .into_iter()
            .chain(display_key(&d.display))
            .chain(library_key(&d.path))
            .collect(),
        )
    }

    fn l0_type(ty: &TypeEntry) -> J {
        J::O(
            vec![
                ("level", J::S("L0".into())),
                ("kind", J::S("def".into())),
                ("path", J::S(ty.path.clone())),
                ("def_kind", J::S(ty.kind.into())),
                ("hash", J::S(ty.hash.chars().take(7 + 12).collect())),
            ]
            .into_iter()
            .chain(display_key(&ty.display))
            .chain(library_key(&ty.path))
            .collect(),
        )
    }

    /// A type's L1 row: its declaration is its surface (ADR-0026 §6).
    fn l1_type(ty: &TypeEntry) -> J {
        J::O(
            vec![
                ("level", J::S("L1".into())),
                ("path", J::S(ty.path.clone())),
                ("def_kind", J::S(ty.kind.into())),
                ("signature", J::S(ty.text.clone())),
                ("body", J::S(ty.hash.clone())),
                ("iface", J::S(ty.hash.clone())),
                ("id", J::S(ty.id.clone())),
                ("file", J::S(ty.file.clone())),
                ("line", J::N(ty.line as u64)),
            ]
            .into_iter()
            .chain(summary_key(&ty.summary))
            .chain(display_key(&ty.display))
            .chain(library_key(&ty.path))
            .collect(),
        )
    }

    fn effects(d: &Def) -> String {
        match d.f.kind {
            FnKind::Spec => return "spec".into(),
            FnKind::Proof => return "proof".into(),
            FnKind::Exec => {}
        }
        // The declared set as the normal form writes it (ADR-0030 §5):
        // `pure`, `io`, `alloc, io`.
        let mut names: Vec<String> =
            d.f.attrs
                .iter()
                .find(|a| a.name.name == "effects")
                .map(|a| {
                    a.args
                        .iter()
                        .filter_map(|x| match x {
                            AttrArg::Ident(i) => Some(i.name.clone()),
                            AttrArg::Str(..) | AttrArg::Pair(..) => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
        names.sort();
        names.join(", ")
    }

    /// The declared effects include `io`.
    fn declares_io(d: &Def) -> bool {
        Self::effects(d).split(", ").any(|e| e == "io")
    }

    fn l1(&self, d: &Def) -> J {
        let (sig, req, ens, dec) = crate::fmt::surface_parts(d.f);
        let uses: Vec<String> = self
            .out_edges(&d.path)
            .filter(|e| e.kind == "uses")
            .map(|e| e.to.clone())
            .collect();
        let h = self.hashes(d);
        J::O(
            vec![
                ("level", J::S("L1".into())),
                ("path", J::S(d.path.clone())),
                ("def_kind", J::S(Self::def_kind(d).into())),
                ("signature", J::S(sig)),
                ("requires", strs(req)),
                ("ensures", strs(ens)),
                ("decreases", dec.map_or(J::Null, J::S)),
                ("effects", J::S(Self::effects(d))),
                ("uses", strs(uses)),
                ("status", J::S(d.status.into())),
                ("obligations", J::N(d.obligations as u64)),
                ("failed", J::N(d.failed as u64)),
                ("body", J::S(h.body.clone())),
                ("iface", J::S(h.iface.clone())),
                ("id", J::S(h.id.clone())),
                ("file", J::S(d.file.clone())),
                ("line", J::N(d.line as u64)),
                // Added after version 1 (backward compatible, ADR-0020 §1).
                ("rlimit_max", J::N(d.rlimit_max)),
                ("effects_required", strs(self.effects_required(d))),
                ("test_reasons", strs(self.test_reasons(d))),
            ]
            .into_iter()
            .chain(self.escape_keys(d))
            .chain(self.termination_key(d))
            .chain(summary_key(&summary_of(&d.f.attrs)))
            .chain(display_key(&d.display))
            .chain(library_key(&d.path))
            .collect(),
        )
    }

    /// `"termination":"unproved"` for a definition whose termination is not
    /// proved (ADR-0094), nothing otherwise (a key added only where it
    /// applies, as `trust`, ADR-0020 §1).
    fn termination_key(&self, d: &Def) -> Vec<(&'static str, J)> {
        if self.nonterminating.contains(&d.path) {
            vec![("termination", J::S("unproved".into()))]
        } else {
            Vec::new()
        }
    }

    /// `eff*` of an executable definition by name (ADR-0030 §5); empty for
    /// spec and proof functions.
    fn effects_required(&self, d: &Def) -> Vec<String> {
        self.effects.get(&d.path).map_or(Vec::new(), |e| {
            e.all.names().into_iter().map(String::from).collect()
        })
    }

    /// Why an executable definition still needs tests (ADR-0030 §4,
    /// ADR-0003): `io` in `eff*` (the order and content of its interactions
    /// are in no contract), `panic` in `eff*` (an escape below it may trap),
    /// `unproved` (an obligation failed) and `trust` (its proof rests on
    /// trusted facts, ADR-0029). `alloc` is no reason: running out of memory
    /// is the environment's, and the values are proved.
    fn test_reasons(&self, d: &Def) -> Vec<String> {
        let mut out = Vec::new();
        if d.f.kind != FnKind::Exec {
            return out;
        }
        if self
            .effects
            .get(&d.path)
            .is_some_and(|e| e.all.contains(crate::check::Effects::IO))
        {
            out.push("io".to_string());
        }
        if self
            .effects
            .get(&d.path)
            .is_some_and(|e| e.all.contains(crate::check::Effects::NONDET))
        {
            out.push("nondet".to_string());
        }
        if self
            .effects
            .get(&d.path)
            .is_some_and(|e| e.all.contains(crate::check::Effects::PANIC))
        {
            out.push("panic".to_string());
        }
        if self.nonterminating.contains(&d.path) {
            out.push("nonterminating".to_string());
        }
        if d.status == "failed" {
            out.push("unproved".to_string());
        } else if self.trust.contains_key(&d.path) {
            // `assumed` or `external` (ADR-0029): the contract rests on
            // trusted facts.
            out.push("trust".to_string());
        }
        out
    }

    /// The edges from `path`, in order: a range of the ordered edge set, so
    /// the cost follows the definition's own edges, not the program's.
    fn out_edges<'m>(&'m self, path: &str) -> impl Iterator<Item = &'m Edge> + use<'m> {
        let from = Edge {
            from: path.to_string(),
            to: String::new(),
            kind: "",
            arg: None,
            targs: None,
        };
        let path = from.from.clone();
        self.edges.range(from..).take_while(move |e| e.from == path)
    }

    /// The edges into `path`, in edge order.
    fn in_edges<'m>(&'m self, path: &str) -> impl Iterator<Item = &'m Edge> + use<'m> {
        self.incoming.get(path).into_iter().flatten()
    }

    fn l2(e: &Edge) -> J {
        let mut kv = vec![
            ("level", J::S("L2".into())),
            ("from", J::S(e.from.clone())),
            ("to", J::S(e.to.clone())),
            ("kind", J::S(e.kind.into())),
        ];
        if let Some(a) = e.arg {
            kv.push(("arg", J::N(a as u64)));
        }
        if let Some(ts) = &e.targs {
            kv.push(("type_args", J::S(ts.clone())));
        }
        J::O(kv)
    }

    fn lines(rows: impl IntoIterator<Item = J>) -> String {
        let mut out = String::new();
        for r in rows {
            out.push_str(&r.render());
            out.push('\n');
        }
        out
    }

    // ---------- maps ----------

    pub fn l0_rows(&self) -> Vec<J> {
        self.l0_rows_in(None)
    }

    /// The L0 rows of the units, definitions and types in `scope`.
    fn l0_rows_in(&self, scope: Option<&Scope>) -> Vec<J> {
        let mut rows: Vec<(String, J)> = Vec::new();
        for u in self
            .units
            .values()
            .filter(|u| within(scope, &u.path, &u.path))
        {
            rows.push((u.path.clone(), self.l0_unit(u)));
        }
        for d in self.defs_in(scope) {
            rows.push((d.path.clone(), self.l0_def(&d)));
        }
        for ty in self
            .types
            .values()
            .filter(|t| within(scope, &t.path, &t.unit))
        {
            rows.push((ty.path.clone(), Self::l0_type(ty)));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows.into_iter().map(|(_, j)| j).collect()
    }

    pub fn map(&self, level: &str) -> String {
        let mut out = format!("{HEADER}\n");
        if level == "L0" || level == "all" {
            out.push_str(&Self::lines(self.l0_rows()));
        }
        if level == "L1" || level == "all" {
            let mut rows: Vec<(String, J)> = self
                .all_defs()
                .map(|d| (d.path.clone(), self.l1(&d)))
                .collect();
            rows.extend(
                self.types
                    .values()
                    .map(|ty| (ty.path.clone(), Self::l1_type(ty))),
            );
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            out.push_str(&Self::lines(rows.into_iter().map(|(_, j)| j)));
        }
        if level == "L2" || level == "all" {
            out.push_str(&Self::lines(self.edges.iter().map(Self::l2)));
        }
        out
    }

    // ---------- queries ----------

    /// Runs one ADR-0020 query. `Err` is a usage error message.
    pub fn query(&self, name: &str, args: &[String]) -> Result<String, String> {
        // Several definitions: each one's answer, in the order given.
        if matches!(name, "surface" | "slice") && args.len() > 1 {
            let one = |p| self.query(name, std::slice::from_ref(p));
            return args.iter().map(one).collect();
        }
        let def = |i: usize| -> Result<Def, String> {
            let p = args.get(i).ok_or("missing definition path")?;
            self.def(p).ok_or(format!("unknown definition `{p}`"))
        };
        let ty = args.first().and_then(|p| self.types.get(p));
        let body = match name {
            "units" => Self::lines(self.l0_rows_in(self.scope(args)?.as_ref())),
            "overview" => {
                let scope = self.scope(args)?;
                let scope = scope.as_ref();
                Self::lines(
                    self.units
                        .values()
                        .filter(|u| within(scope, &u.path, &u.path))
                        .map(|u| self.overview_unit(u)),
                )
            }
            "surface" if ty.is_some() => Self::lines([Self::l1_type(ty.unwrap())]),
            "impact" if ty.is_some() => {
                let change = args.get(1).map(String::as_str).unwrap_or("iface");
                if !matches!(change, "body" | "iface") {
                    return Err(format!("change must be body or iface, not `{change}`"));
                }
                Self::lines(self.type_impact(ty.unwrap(), change))
            }
            "surface" => match (args.first(), def(0)) {
                (Some(p), Err(e)) => match builtin_rows("L1", |b| under(b, p)) {
                    none if none.is_empty() => return Err(e),
                    rows => Self::lines(rows.into_iter().map(|(_, j)| j)),
                },
                (_, d) => Self::lines([self.l1(&d?)]),
            },
            "edges" => {
                let start = match ty {
                    Some(ty) => ty.path.clone(),
                    None => def(0)?.path.clone(),
                };
                let dir = args.get(1).map(String::as_str).unwrap_or("out");
                if !matches!(dir, "out" | "in" | "both") {
                    return Err(format!("direction must be out, in or both, not `{dir}`"));
                }
                let depth: usize = match args.get(2) {
                    Some(x) => x.parse().map_err(|_| format!("bad depth `{x}`"))?,
                    None => 1,
                };
                // The kinds to follow: none is every kind.
                let mut kinds = Vec::new();
                for k in args.get(3).iter().flat_map(|ks| ks.split(',')) {
                    let Some(known) = EDGE_KINDS.iter().find(|x| **x == k) else {
                        return Err(format!(
                            "unknown edge kind `{k}` (the kinds are {})",
                            EDGE_KINDS.join(", ")
                        ));
                    };
                    kinds.push(*known);
                }
                Self::lines(self.reach(&start, dir, depth, &kinds).iter().map(Self::l2))
            }
            // A type's slice (ADR-0192): its declaration with its invariant,
            // then the definitions that name it, as `edges T in` lists them.
            "slice" => match ty {
                Some(t) => Self::lines(
                    std::iter::once(self.type_slice(t))
                        .chain(self.reach(&t.path, "in", 1, &[]).iter().map(Self::l2)),
                ),
                None => Self::lines([self.slice(&def(0)?)]),
            },
            "find" => {
                let n = args.first().ok_or("missing name")?;
                let hit = |p: &str| p == n || p.rsplit("::").next() == Some(n.as_str());
                let mut rows: Vec<(String, J)> = self
                    .all_defs()
                    .filter(|d| hit(&d.path))
                    .map(|d| (d.path.clone(), self.l0_def(&d)))
                    .collect();
                rows.extend(
                    self.types
                        .values()
                        .filter(|ty| hit(&ty.path))
                        .map(|ty| (ty.path.clone(), Self::l0_type(ty))),
                );
                rows.extend(builtin_rows("L0", hit));
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                Self::lines(rows.into_iter().map(|(_, j)| j))
            }
            "contracts" => {
                let p = args.first().ok_or("missing predicate path")?;
                let by = |clause: fn(&FnDef) -> &Vec<Expr>| -> Vec<String> {
                    self.all_defs()
                        .filter(|d| {
                            let mut v = Vec::new();
                            for c in clause(d.f) {
                                calls_in_expr(c, true, &mut v);
                            }
                            v.iter()
                                .any(|(cp, _, _, _)| self.resolves_to(cp, &d.unit, p))
                        })
                        .map(|d| d.path.clone())
                        .collect()
                };
                let required = by(|f| &f.requires);
                let ensured = by(|f| &f.ensures);
                let uses: Vec<String> = self
                    .in_edges(p)
                    .filter(|e| e.kind == "uses")
                    .map(|e| e.from.clone())
                    .collect();
                Self::lines([J::O(vec![
                    ("pred", J::S(p.clone())),
                    ("required_by", strs(required)),
                    ("ensured_by", strs(ensured)),
                    ("uses_by", strs(uses)),
                ])])
            }
            "status" => {
                let scope = self.scope(args)?;
                let scope = scope.as_ref();
                let mut rows: Vec<J> = self
                    .defs_in(scope)
                    .map(|d| {
                        J::O(
                            vec![
                                ("path", J::S(d.path.clone())),
                                ("status", J::S(d.status.into())),
                                ("obligations", J::N(d.obligations as u64)),
                                ("failed", J::N(d.failed as u64)),
                                ("effects", J::S(Self::effects(&d))),
                                ("rlimit_max", J::N(d.rlimit_max)),
                                ("effects_required", strs(self.effects_required(&d))),
                                ("test_reasons", strs(self.test_reasons(&d))),
                            ]
                            .into_iter()
                            .chain(self.escape_keys(&d))
                            .chain(self.termination_key(&d))
                            .collect(),
                        )
                    })
                    .collect();
                let defs = rows.len();
                let count = |p: &dyn Fn(&Def) -> bool| self.defs_in(scope).filter(p).count();
                let verified = count(&|d| d.status == "verified");
                let failed = count(&|d| d.status == "failed");
                let io = count(&|d| Self::declares_io(d));
                let alloc = self
                    .effects
                    .iter()
                    .filter(|(p, e)| {
                        self.path_in(scope, p) && e.declared.contains(crate::check::Effects::ALLOC)
                    })
                    .count();
                let tested = count(&|d| !self.test_reasons(d).is_empty());
                rows.push(J::O(
                    summary_head(scope)
                        .into_iter()
                        .chain([
                            ("defs", J::N(defs as u64)),
                            ("verified", J::N(verified as u64)),
                            ("failed", J::N(failed as u64)),
                            ("io_defs", J::N(io as u64)),
                            ("alloc_defs", J::N(alloc as u64)),
                            ("test_needed_defs", J::N(tested as u64)),
                        ])
                        .chain(self.escape_summary(scope))
                        .collect(),
                ));
                Self::lines(rows)
            }
            "impact" => {
                let d = def(0)?;
                let change = args.get(1).map(String::as_str).unwrap_or("iface");
                if !matches!(change, "body" | "iface") {
                    return Err(format!("change must be body or iface, not `{change}`"));
                }
                Self::lines(self.impact(&d, change))
            }
            "duplicates" => Self::lines(self.duplicates(self.scope(args)?.as_ref())),
            "tests" => Self::lines(self.tests_needed(self.scope(args)?.as_ref())),
            // One definition: what it reaches. Anything else (no path, a
            // unit, several paths): the listing, of the scope's definitions.
            "effects" => match args {
                [one] if self.defs.contains_key(one) => Self::lines(self.effects_of(&def(0)?)),
                _ => Self::lines(self.effects_all(self.scope(args)?.as_ref())),
            },
            "effect" => {
                let name = args
                    .first()
                    .ok_or("`effect` takes an effect: `alloc` or `io`")?;
                let e = crate::check::Effects::atom(name)
                    .ok_or_else(|| format!("unknown effect `{name}`: `alloc` or `io`"))?;
                Self::lines(self.effect_defs(name, e, self.scope(&args[1..])?.as_ref()))
            }
            "text" => {
                let pat = args
                    .first()
                    .filter(|p| !p.is_empty())
                    .ok_or("`text` takes the text to find")?;
                Self::lines(self.text_rows(pat, self.scope(&args[1..])?.as_ref()))
            }
            other => return Err(format!("unknown query `{other}`")),
        };
        Ok(body)
    }

    /// `text PATTERN [PATH..]` (ADR-0146): a row `{"path","line","text"}`
    /// per line of the normal form that holds PATTERN as written (case
    /// matters, no pattern language), by path and line. `path` is the
    /// definition or type the line is in, `line` counts from 1 within its
    /// normal form (`fmt::def_text`; a type's declaration is one line) and
    /// `text` is the line without the blanks around it, or of a long line
    /// the part around the first occurrence (`around`). Then the summary
    /// row `{"summary":true,"pattern","matches","defs"}`: the lines found
    /// and how many definitions and types hold them.
    fn text_rows(&self, pat: &str, scope: Option<&Scope>) -> Vec<J> {
        let mut found: Vec<(String, u64, String)> = Vec::new();
        for d in self.defs_in(scope) {
            for (i, line) in crate::fmt::def_text(d.f).lines().enumerate() {
                if let Some(at) = line.find(pat) {
                    found.push((d.path.clone(), i as u64 + 1, around(line, at, pat.len())));
                }
            }
        }
        for t in self
            .types
            .values()
            .filter(|t| within(scope, &t.path, &t.unit))
        {
            if let Some(at) = t.text.find(pat) {
                found.push((t.path.clone(), 1, around(&t.text, at, pat.len())));
            }
        }
        found.sort();
        let mut holders: Vec<&str> = found.iter().map(|f| f.0.as_str()).collect();
        holders.dedup();
        let (matches, defs) = (found.len() as u64, holders.len() as u64);
        let mut rows: Vec<J> = found
            .into_iter()
            .map(|(path, line, text)| {
                J::O(vec![
                    ("path", J::S(path)),
                    ("line", J::N(line)),
                    ("text", J::S(text)),
                ])
            })
            .collect();
        let mut summary = summary_head(scope);
        summary.extend([
            ("pattern", J::S(pat.into())),
            ("matches", J::N(matches)),
            ("defs", J::N(defs)),
        ]);
        rows.push(J::O(summary));
        rows
    }

    /// The definitions `target` holds for that are reachable from `start`
    /// over executable `calls` edges (`start` itself included), each with a
    /// shortest call path from `start`, in breadth-first order. Callees are
    /// taken in path order, so each path is the lexicographically smallest
    /// of the shortest ones and the first entry is the nearest.
    fn effect_paths(
        &self,
        start: &str,
        target: impl Fn(&str) -> bool,
    ) -> Vec<(String, Vec<String>)> {
        let mut parent: BTreeMap<String, Option<String>> = BTreeMap::new();
        parent.insert(start.to_string(), None);
        let mut queue = std::collections::VecDeque::from([start.to_string()]);
        let mut found = Vec::new();
        while let Some(at) = queue.pop_front() {
            if target(&at) {
                let mut path = vec![at.clone()];
                while let Some(Some(p)) = parent.get(path.last().unwrap()) {
                    path.push(p.clone());
                }
                path.reverse();
                found.push((at.clone(), path));
            }
            for e in self.out_edges(&at).filter(|e| e.kind == "calls") {
                if !parent.contains_key(&e.to) {
                    parent.insert(e.to.clone(), Some(at.clone()));
                    queue.push_back(e.to.clone());
                }
            }
        }
        found
    }

    /// The `io` definitions (declared, built-ins included) `start` reaches.
    fn io_paths(&self, start: &str) -> Vec<(String, Vec<String>)> {
        self.effect_paths(start, |p| self.io.contains(p))
    }

    /// Whether `p`'s declared effects, or its own operations' (`own`), hold
    /// `alloc`.
    fn has_alloc(&self, p: &str, own: bool) -> bool {
        self.effects.get(p).is_some_and(|e| {
            let set = if own { e.own } else { e.declared };
            set.contains(crate::check::Effects::ALLOC)
        })
    }

    fn effect_row(def: &str, effect: &str, path: Vec<String>) -> J {
        J::O(vec![
            ("def", J::S(def.into())),
            ("effect", J::S(effect.into())),
            ("path", strs(path)),
        ])
    }

    /// `effects DEF` (DESIGN.md §7.2 effect view): one
    /// row `{"def","effect","path"}` per definition DEF reaches that has the
    /// effect (`def` is DEF, `path` a shortest call path from DEF that ends
    /// at it): first each `io` definition (DEF itself and built-ins such as
    /// `print_i64` included), then each definition declaring `alloc`, each
    /// group ordered by that definition; then a summary row.
    fn effects_of(&self, d: &Def) -> Vec<J> {
        let mut io = self.io_paths(&d.path);
        io.sort();
        let mut alloc = self.effect_paths(&d.path, |p| self.has_alloc(p, false));
        alloc.sort();
        let (n, m) = (io.len(), alloc.len());
        let mut rows: Vec<J> = io
            .into_iter()
            .map(|(_, path)| Self::effect_row(&d.path, "io", path))
            .collect();
        rows.extend(
            alloc
                .into_iter()
                .map(|(_, path)| Self::effect_row(&d.path, "alloc", path)),
        );
        rows.push(J::O(vec![
            ("summary", J::B(true)),
            ("def", J::S(d.path.clone())),
            ("io_reached", J::N(n as u64)),
            ("defs", J::N(self.defs.len() as u64)),
            ("alloc_reached", J::N(m as u64)),
        ]));
        rows
    }

    /// `effects` without a definition: one row per definition whose calls
    /// reach a built-in `io` operation (`print_i64`), by path, where `def`
    /// is that definition and `path` a shortest call path to the nearest
    /// such operation; then one row per definition that reaches an
    /// allocating operation (`Vec::new`, `push`, `Box::new` ..: a definition
    /// whose own operations allocate, the path ends there); then a summary
    /// row. The effect check (E0603, E0606) already makes every such
    /// definition declare the effect; a definition that declares one but
    /// reaches no operation has no row.
    fn effects_all(&self, scope: Option<&Scope>) -> Vec<J> {
        let mut rows = Vec::new();
        let defs: Vec<&Entry> = self
            .defs
            .values()
            .filter(|d| within(scope, &d.path, &d.unit))
            .collect();
        for d in &defs {
            let nearest = self
                .io_paths(&d.path)
                .into_iter()
                .find(|(to, _)| !self.defs.contains_key(to));
            if let Some((_, path)) = nearest {
                rows.push(Self::effect_row(&d.path, "io", path));
            }
        }
        let n = rows.len();
        for d in &defs {
            let nearest = self
                .effect_paths(&d.path, |p| self.has_alloc(p, true))
                .into_iter()
                .next();
            if let Some((_, path)) = nearest {
                rows.push(Self::effect_row(&d.path, "alloc", path));
            }
        }
        let m = rows.len() - n;
        let io = defs.iter().filter(|d| self.io.contains(&d.path)).count();
        let alloc = defs
            .iter()
            .filter(|d| self.has_alloc(&d.path, false))
            .count();
        let mut summary = summary_head(scope);
        summary.extend([
            ("io_reaching", J::N(n as u64)),
            ("io_defs", J::N(io as u64)),
            ("defs", J::N(defs.len() as u64)),
            ("alloc_reaching", J::N(m as u64)),
            ("alloc_defs", J::N(alloc as u64)),
        ]);
        rows.push(J::O(summary));
        rows
    }

    /// `effect E` (ADR-0030 §5): the executable definitions
    /// that declare `E` or need it (`E` in `eff*`), by path, as
    /// `{"def","effect","declares","requires","source"}` where `source` is
    /// `own` (the definition's own operations have it: an allocation, a
    /// call of a built-in `io` operation), `callee` (only through its
    /// calls) or `null` (declared, not needed); then a summary row.
    fn effect_defs(&self, name: &str, e: crate::check::Effects, scope: Option<&Scope>) -> Vec<J> {
        let mut rows = Vec::new();
        let (mut declares, mut requires) = (0, 0);
        for (path, d) in self.effects.iter().filter(|(p, _)| self.path_in(scope, p)) {
            let (decl, req) = (d.declared.contains(e), d.all.contains(e));
            if !decl && !req {
                continue;
            }
            declares += usize::from(decl);
            requires += usize::from(req);
            let source = if d.own.contains(e) {
                J::S("own".into())
            } else if req {
                J::S("callee".into())
            } else {
                J::Null
            };
            rows.push(J::O(vec![
                ("def", J::S(path.clone())),
                ("effect", J::S(name.into())),
                ("declares", J::B(decl)),
                ("requires", J::B(req)),
                ("source", source),
            ]));
        }
        let mut summary = summary_head(scope);
        summary.extend([
            ("effect", J::S(name.into())),
            ("declares", J::N(declares as u64)),
            ("requires", J::N(requires as u64)),
            ("defs", J::N(self.defs_in(scope).count() as u64)),
        ]);
        rows.push(J::O(summary));
        rows
    }

    /// `tests` (ADR-0003, DESIGN.md principle 4): the
    /// executable definitions that still need tests, with why
    /// (`test_reasons`, ADR-0030 §4): `io` (`io` is in its transitive
    /// effects: the order and content of its interactions are in no
    /// contract) and `unproved` (an obligation failed, so the contract
    /// itself is not established). One row
    /// `{"path","test_reasons","sites","lines"}` per such definition, by
    /// path: `sites` counts its own calls of built-in `io` operations (where
    /// a test aims), `lines` its normal-form lines. Then a summary row with
    /// the area in definitions, sites and lines.
    fn tests_needed(&self, scope: Option<&Scope>) -> Vec<J> {
        let builtins: Vec<&String> = self
            .io
            .iter()
            .filter(|p| !self.defs.contains_key(*p))
            .collect();
        let mut rows = Vec::new();
        let (mut exec, mut sites_total, mut lines_total) = (0, 0, 0);
        let (mut io_n, mut unproved_n) = (0, 0);
        for d in self.defs_in(scope) {
            if d.f.kind != FnKind::Exec {
                continue;
            }
            exec += 1;
            let reasons = self.test_reasons(&d);
            io_n += usize::from(reasons.iter().any(|r| r == "io"));
            unproved_n += usize::from(reasons.iter().any(|r| r == "unproved"));
            if reasons.is_empty() {
                continue;
            }
            let mut calls = Vec::new();
            calls_in_block(&d.f.body, false, &mut calls);
            let sites = calls
                .iter()
                .filter(|(cp, _, spec, _)| {
                    !spec && builtins.iter().any(|b| self.resolves_to(cp, &d.unit, b))
                })
                .count();
            let lines = crate::fmt::def_text(d.f).lines().count();
            sites_total += sites;
            lines_total += lines;
            rows.push(J::O(vec![
                ("path", J::S(d.path.clone())),
                ("test_reasons", strs(reasons)),
                ("sites", J::N(sites as u64)),
                ("lines", J::N(lines as u64)),
            ]));
        }
        let n = rows.len();
        let mut summary = summary_head(scope);
        summary.extend([
            ("exec_defs", J::N(exec as u64)),
            ("test_needed_defs", J::N(n as u64)),
            ("io_defs", J::N(io_n as u64)),
            ("unproved_defs", J::N(unproved_n as u64)),
            ("test_sites", J::N(sites_total as u64)),
            ("test_lines", J::N(lines_total as u64)),
        ]);
        rows.push(J::O(summary));
        rows
    }

    /// Groups of definitions with the same identity (ADR-0059 §6). The identity has no names (ADR-0059 §1), so equal
    /// identities are the same definition under other names, in another
    /// unit, with other parameter or local names, or calling definitions
    /// that are themselves the same. One row `{"hash","defs"}` per group of
    /// two or more, by identity, then a summary row.
    fn duplicates(&self, scope: Option<&Scope>) -> Vec<J> {
        // Per identity: its definitions, and whether one is in the scope.
        let mut groups: BTreeMap<&str, (Vec<String>, bool)> = BTreeMap::new();
        for d in self.all_defs() {
            let g = groups.entry(self.hashes(&d).id.as_str()).or_default();
            g.0.push(d.path.clone());
            g.1 |= within(scope, &d.path, &d.unit);
        }
        let mut rows = Vec::new();
        let mut dup_defs = 0;
        for (hash, (mut defs, in_scope)) in groups {
            // A library file given as a file of the program is read twice,
            // as its unit and as the library's (`std::`): one definition.
            let twins: Vec<String> = defs.iter().map(|p| format!("std::{p}")).collect();
            defs.retain(|p| !twins.contains(p));
            if defs.len() < 2 || !in_scope {
                continue;
            }
            defs.sort();
            dup_defs += defs.len();
            rows.push(J::O(vec![
                ("hash", J::S(hash.into())),
                ("defs", strs(defs)),
            ]));
        }
        let groups = rows.len();
        let mut summary = summary_head(scope);
        summary.extend([
            ("groups", J::N(groups as u64)),
            ("duplicate_defs", J::N(dup_defs as u64)),
            ("defs", J::N(self.defs_in(scope).count() as u64)),
        ]);
        rows.push(J::O(summary));
        rows
    }

    /// Definitions whose proofs must be redone when `d` changes. Proofs see callees only through their contracts and spec fns
    /// only through `#[uses]`, which does not reach further (ADR-0017 §4),
    /// so the set never grows past one step:
    ///
    /// - body of a `fn`: the definition itself;
    /// - contract or signature of a `fn` (`iface`): itself and its callers;
    /// - body of a `spec fn`: the definitions that reveal it (`#[uses]` or
    ///   the default context, ADR-0095 A1), and itself when it is
    ///   recursive (termination);
    /// - signature of a `spec fn`: every definition that names it (they are
    ///   re-checked, and re-proved where they reveal it).
    fn impact(&self, d: &Def, change: &str) -> Vec<J> {
        let spec = d.f.kind == FnKind::Spec;
        let mut hit: BTreeMap<String, &'static str> = BTreeMap::new();
        if !spec || d.f.decreases.is_some() || change == "iface" {
            hit.insert(d.path.clone(), "changed");
        }
        for e in self.in_edges(&d.path).filter(|e| e.from != d.path) {
            let reason = match (spec, change, e.kind) {
                (false, "iface", "calls" | "proof_calls") => "calls",
                (true, _, "uses") => "uses",
                (true, "iface", "contract" | "spec_calls") => "names",
                _ => continue,
            };
            let slot = hit.entry(e.from.clone()).or_insert(reason);
            if *slot == "names" {
                *slot = reason;
            }
        }
        self.closures_in(&mut hit);
        let n = hit.len();
        let mut rows: Vec<J> = hit
            .into_iter()
            .map(|(path, reason)| J::O(vec![("path", J::S(path)), ("reason", J::S(reason.into()))]))
            .collect();
        rows.push(J::O(vec![
            ("summary", J::B(true)),
            ("changed", J::S(d.path.clone())),
            ("change", J::S(change.into())),
            ("reprove", J::N(n as u64)),
            ("defs", J::N(self.defs.len() as u64)),
        ]));
        rows
    }

    /// Adds the closures whose proofs start in one of `hit` (ADR-0053 §4).
    fn closures_in(&self, hit: &mut BTreeMap<String, &'static str>) {
        for q in self.defs.keys() {
            if self.t.owners_of(q).any(|o| hit.contains_key(o)) {
                hit.entry(q.clone()).or_insert("encloses");
            }
        }
    }

    /// What changing a type re-proves (ADR-0026 §6): the definitions that
    /// name it or a type holding it (`types`), then, as for a change of
    /// their surface, the callers of an executable one that names it in its
    /// surface and what reveals or names a spec fn that does.
    fn type_impact(&self, ty: &TypeEntry, change: &str) -> Vec<J> {
        // The type and every type holding it.
        let mut affected: BTreeSet<String> = [ty.path.clone()].into();
        loop {
            let more: Vec<String> = self
                .types
                .values()
                .filter(|t| {
                    !affected.contains(&t.path) && t.names.iter().any(|n| affected.contains(n))
                })
                .map(|t| t.path.clone())
                .collect();
            if more.is_empty() {
                break;
            }
            affected.extend(more);
        }
        let mut hit: BTreeMap<String, &'static str> = BTreeMap::new();
        let mut direct = Vec::new();
        for a in &affected {
            for e in self.in_edges(a).filter(|e| e.kind == "types") {
                hit.insert(e.from.clone(), "types");
                direct.push(e.from.clone());
            }
        }
        for p in direct {
            let Some(d) = self.def(&p) else { continue };
            let surface = if d.f.kind == FnKind::Spec {
                crate::fmt::def_text(d.f)
            } else {
                crate::fmt::iface_text(d.f)
            };
            let names_it = affected.iter().any(|a| {
                surface.contains(a.as_str()) || surface.contains(a.rsplit("::").next().unwrap_or(a))
            });
            if !names_it {
                continue;
            }
            for row in self.impact(&d, "iface") {
                if let J::O(kv) = &row
                    && let (Some((_, J::S(path))), Some((_, J::S(reason)))) = (
                        kv.iter().find(|(k, _)| *k == "path"),
                        kv.iter().find(|(k, _)| *k == "reason"),
                    )
                    && reason != "changed"
                {
                    let r: &'static str = match reason.as_str() {
                        "calls" => "calls",
                        "uses" => "uses",
                        _ => "names",
                    };
                    hit.entry(path.clone()).or_insert(r);
                }
            }
        }
        // Every definition a value of the type passes through (ADR-0060
        // §3): its invariant is assumed and proved at each boundary there
        // (parameters, locals, results, the signatures of its callees).
        let mentions = |t: &TypeKind| {
            fn walk(t: &TypeKind, affected: &BTreeSet<String>) -> bool {
                match t {
                    TypeKind::Named { path, args } => {
                        affected.contains(&path.join("::"))
                            || args.iter().any(|a| walk(&a.kind, affected))
                    }
                    TypeKind::Array(e, _)
                    | TypeKind::Slice(e)
                    | TypeKind::Vec(e)
                    | TypeKind::Box(e) => walk(&e.kind, affected),
                    TypeKind::Ref { inner, .. } => walk(&inner.kind, affected),
                    _ => false,
                }
            }
            walk(t, &affected)
        };
        for path in self.defs.keys() {
            if hit.contains_key(path) {
                continue;
            }
            let mut tys: Vec<&TypeKind> = self
                .t
                .locals
                .get(path)
                .map(|m| m.values().collect())
                .unwrap_or_default();
            let callees = self
                .out_edges(path)
                .filter(|e| e.kind == "calls")
                .map(|e| e.to.clone());
            for c in std::iter::once(path.clone()).chain(callees) {
                if let Some(s) = self.t.fns.get(&c) {
                    tys.extend(&s.params);
                    tys.push(&s.ret);
                }
            }
            if tys.into_iter().any(mentions) {
                hit.insert(path.clone(), "values");
            }
        }
        self.closures_in(&mut hit);
        let n = hit.len();
        let mut rows: Vec<J> = hit
            .into_iter()
            .map(|(path, reason)| J::O(vec![("path", J::S(path)), ("reason", J::S(reason.into()))]))
            .collect();
        rows.push(J::O(vec![
            ("summary", J::B(true)),
            ("changed", J::S(ty.path.clone())),
            ("change", J::S(change.into())),
            ("reprove", J::N(n as u64)),
            ("defs", J::N(self.defs.len() as u64)),
        ]));
        rows
    }

    fn resolves_to(&self, path: &[Ident], unit: &str, target: &str) -> bool {
        let plain = path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        let local = format!("{unit}::{plain}");
        match self.t.fns.get(&local) {
            Some(sig)
                if self.defs.contains_key(&local)
                    && (path.len() == 1 || (path.len() == 2 && sig.in_impl)) =>
            {
                local == target
            }
            _ => plain == target,
        }
    }

    /// Edges reachable from `start` within `depth` steps, following only
    /// the edges of `kinds` when it names any.
    fn reach(&self, start: &str, dir: &str, depth: usize, kinds: &[&str]) -> BTreeSet<Edge> {
        let follow = |e: &&Edge| kinds.is_empty() || kinds.contains(&e.kind);
        let mut seen = BTreeSet::new();
        let mut frontier: BTreeSet<String> = [start.to_string()].into();
        let mut visited: BTreeSet<String> = frontier.clone();
        for _ in 0..depth {
            // Nothing new to expand: further steps add nothing.
            if frontier.is_empty() {
                break;
            }
            // Only the edges at the frontier are visited; an
            // edge with both ends in the frontier counts as outgoing, and its
            // source is visited already either way.
            let mut next = BTreeSet::new();
            for at in &frontier {
                let out = self.out_edges(at).filter(|_| dir != "in").filter(follow);
                let inn = self
                    .in_edges(at)
                    .filter(|e| dir != "out" && (dir == "in" || !frontier.contains(&e.from)))
                    .filter(follow);
                for (e, other) in out.map(|e| (e, &e.to)).chain(inn.map(|e| (e, &e.from))) {
                    seen.insert(e.clone());
                    if visited.insert(other.clone()) {
                        next.insert(other.clone());
                    }
                }
            }
            frontier = next;
        }
        seen
    }

    /// The `impl` block that holds `f`, when it is an `impl` function.
    fn impl_of(&self, f: &FnDef) -> Option<&'p Impl> {
        fn walk<'p>(ms: &'p [Mod], f: &FnDef) -> Option<&'p Impl> {
            ms.iter().find_map(|m| {
                m.impls
                    .iter()
                    .find(|i| i.fns.iter().any(|g| std::ptr::eq(g, f)))
                    .or_else(|| walk(&m.mods, f))
            })
        }
        walk(&self.p.mods, f)
    }

    /// The first row of a type's slice (ADR-0192), in the shape of a
    /// function's: the declaration, and the predicate of its invariant
    /// with its definition (ADR-0060 §1).
    fn type_slice(&self, t: &TypeEntry) -> J {
        let deps: Vec<(String, String)> = t
            .inv
            .iter()
            .filter_map(|p| Some((p.clone(), crate::fmt::def_text(self.def(p)?.f))))
            .collect();
        let bytes = t.text.len() + deps.iter().map(|(_, x)| x.len()).sum::<usize>();
        J::O(vec![
            ("path", J::S(t.path.clone())),
            ("code", J::S(t.text.clone())),
            (
                "deps",
                J::A(
                    deps.into_iter()
                        .map(|(p, text)| J::O(vec![("path", J::S(p)), ("text", J::S(text))]))
                        .collect(),
                ),
            ),
            ("bytes", J::N(bytes as u64)),
            ("approx_tokens", J::N(bytes.div_ceil(4) as u64)),
        ])
    }

    fn slice(&self, d: &Def) -> J {
        // An `impl` function is shown inside its block's head, so that the
        // text writes back as it is (ADR-0182 §1).
        let code = match self.impl_of(d.f) {
            Some(i) => crate::fmt::impl_fn_text(i, d.f),
            None => crate::fmt::def_text(d.f),
        };
        let mut deps: BTreeMap<String, String> = BTreeMap::new();
        for e in self
            .out_edges(&d.path)
            .filter(|e| e.to != d.path && e.kind != "writes")
        {
            if e.kind == "types" {
                if let Some(ty) = self.types.get(&e.to) {
                    deps.insert(e.to.clone(), ty.text.clone());
                    // The invariant's meaning is its predicate (ADR-0060 §1).
                    if let Some(p) = &ty.inv
                        && let Some(t) = self.def(p)
                    {
                        deps.insert(p.clone(), crate::fmt::def_text(t.f));
                    }
                }
                continue;
            }
            let Some(t) = self.def(&e.to) else {
                continue;
            };
            // A revealed spec fn contributes its definition; anything else its surface.
            let text = if e.kind == "uses" {
                crate::fmt::def_text(t.f)
            } else {
                crate::fmt::iface_text(t.f)
            };
            let entry = deps.entry(e.to.clone()).or_default();
            if text.len() > entry.len() {
                *entry = text;
            }
        }
        let bytes = code.len() + deps.values().map(String::len).sum::<usize>();
        J::O(vec![
            ("path", J::S(d.path.clone())),
            ("code", J::S(code)),
            (
                "deps",
                J::A(
                    deps.into_iter()
                        .map(|(p, text)| J::O(vec![("path", J::S(p)), ("text", J::S(text))]))
                        .collect(),
                ),
            ),
            ("bytes", J::N(bytes as u64)),
            ("approx_tokens", J::N(bytes.div_ceil(4) as u64)),
        ])
    }
}
