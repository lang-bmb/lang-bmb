//! Name resolution, type checking, second-class reference rules, specification
//! placement and effect checking for the milestone-1 subset.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::*;
use crate::diag::{Diag, Diags};
use crate::source::Span;

mod text;
pub use text::{as_bytes_of, is_text, lower, mentions_text, str_slice_of, text_builtin};

/// A function's effects (ADR-0030 §1): a set of atomic effects, ordered by
/// inclusion; `pure` is the empty set. `alloc` is heap allocation (the
/// program ends when memory runs out, as Rust's `handle_alloc_error`), `io`
/// interaction with the outside whose order is observed, `panic` a trap a
/// definition with an escape may end in (ADR-0029 §4), `nondet` a value
/// from outside the program (the system built-ins of ADR-0091).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord, Hash)]
pub struct Effects(u8);

impl Effects {
    pub const PURE: Effects = Effects(0);
    pub const ALLOC: Effects = Effects(1);
    pub const IO: Effects = Effects(2);
    /// The program may end in a trap: a definition with an escape
    /// (`assume`, `#[external_body]`, ADR-0029) keeps its run-time checks.
    pub const PANIC: Effects = Effects(4);
    /// A value that may differ from run to run with the same program and
    /// input to the function: the command-line arguments, standard input,
    /// the environment (ADR-0030 §1, sources from ADR-0091 §3).
    pub const NONDET: Effects = Effects(8);
    /// The atoms with their names, in the normal form's order (by name).
    pub const ATOMS: [(Effects, &'static str); 4] = [
        (Effects::ALLOC, "alloc"),
        (Effects::IO, "io"),
        (Effects::NONDET, "nondet"),
        (Effects::PANIC, "panic"),
    ];

    /// The atom named `name`.
    pub fn atom(name: &str) -> Option<Effects> {
        Effects::ATOMS
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(e, _)| *e)
    }

    pub fn is_pure(self) -> bool {
        self.0 == 0
    }

    /// Every effect of `other` is one of these.
    pub fn contains(self, other: Effects) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn union(self, other: Effects) -> Effects {
        Effects(self.0 | other.0)
    }

    /// These effects without `other`'s.
    pub fn minus(self, other: Effects) -> Effects {
        Effects(self.0 & !other.0)
    }

    /// The atoms' names, by name.
    pub fn names(self) -> Vec<&'static str> {
        Effects::ATOMS
            .iter()
            .filter(|(e, _)| self.contains(*e))
            .map(|(_, n)| *n)
            .collect()
    }

    /// As `#[effects(..)]` writes it: `pure`, or the atoms by name
    /// (`alloc, io`).
    pub fn text(self) -> String {
        if self.is_pure() {
            "pure".into()
        } else {
            self.names().join(", ")
        }
    }
}

/// The kinds of a rationale (ADR-0029 §1): why a fact is taken as given.
pub const RATIONALE_KINDS: [&str; 4] = ["nonlinear", "solver_limit", "boundary", "performance"];

/// A type parameter of a generic definition (ADR-0046): its name and its
/// bounds (`Copy` is built in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TParam {
    pub name: String,
    pub bounds: Vec<String>,
}

/// The function a method call names (ADR-0051), as the call by path the
/// later stages read: `path::<type_args>::f(adjust(x), ..)`.
#[derive(Debug, Clone)]
pub struct MethodTarget {
    /// The function's full path (`geo::Point::norm`, `geo::Shape::area`).
    pub path: Vec<String>,
    /// The arguments of the type's parameters (an inherent `impl` of a
    /// generic type), written after the segment before the name.
    pub type_args: Vec<TypeKind>,
    pub adjust: Adjust,
}

/// How a receiver is passed to a function whose first parameter is
/// `first`: `None` when it is not a receiver (`own` says whether a type is
/// the receiver's). A receiver that is already a reference is passed as it
/// is (one step, ADR-0051).
fn receiver_adjust(
    first: Option<&TypeKind>,
    by_ref: bool,
    own: impl Fn(&TypeKind) -> bool,
) -> Option<Adjust> {
    let adjust = match first? {
        TypeKind::Ref { mutable, inner } if own(&inner.kind) => {
            if by_ref {
                Adjust::Value
            } else if *mutable {
                Adjust::RefMut
            } else {
                Adjust::Ref
            }
        }
        t if own(t) => Adjust::Value,
        _ => return None,
    };
    Some(adjust)
}

/// The built-in methods that change their receiver: `Vec`'s `push`,
/// `pop`, `truncate`, `as_mut_slice` and `copy_within`, and `String`'s
/// `push` and `push_str`. The verifier havocs a receiver of one of them in a
/// loop (`push_str` was missing, so a loop's invariant over
/// the length it grew was assumed of the length before the loop).
pub const RECEIVER_MUT_METHODS: &[&str] = &[
    "push",
    "pop",
    "truncate",
    "as_mut_slice",
    "copy_within",
    "push_str",
    "extend_from_slice",
    "extend_from_within",
    "resize",
];

/// What an operand still refers to while the operands after it run.
enum Held {
    /// A place under this variable.
    Var(String),
    /// One of several places (a reference picked by an `if`).
    Some,
    /// Nothing: a value of its own.
    None,
}

/// What operand `h` holds: `&place`, a view of a place, or (`place`: a
/// receiver or the base of an index) the place itself.
fn held_root(h: &Expr, place: bool) -> Held {
    match &h.kind {
        ExprKind::Ref { expr, .. } => held_root(expr, true),
        ExprKind::Method { recv, name, .. } if VIEW_METHODS.contains(&name.name.as_str()) => {
            held_root(recv, true)
        }
        ExprKind::If { .. }
        | ExprKind::Match { .. }
        | ExprKind::Loop { .. }
        | ExprKind::Block(_)
            if place =>
        {
            Held::Some
        }
        _ if place => root_name(h).map_or(Held::None, Held::Var),
        _ => Held::None,
    }
}

/// The methods whose value is a view of the receiver's memory.
const VIEW_METHODS: &[&str] = &["as_slice", "as_mut_slice", "as_str", "as_bytes"];

/// A variable or a field path on one (`a`, `m.keys`, `(*s).v`).
fn is_place_path(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Var(_) => true,
        ExprKind::Field { base, .. } | ExprKind::Deref(base) => is_place_path(base),
        _ => false,
    }
}

/// The span of the first `name[var]` in `body` (source order), the
/// trigger E0511's fix marks.
fn first_index_on(body: &Expr, var: &str) -> Option<Span> {
    let mut found: Option<Span> = None;
    crate::lint::each_expr(body, &mut |x| {
        if let ExprKind::Index { base, index } = &x.kind
            && is_place_path(base)
            && matches!(&index.kind, ExprKind::Var(v) if v.name == var)
            && found.is_none_or(|f| x.span.lo < f.lo)
        {
            found = Some(x.span);
        }
    });
    found
}

/// Whether `m` is the name of a built-in method of some built-in type: a
/// trait method of that name on a built-in type is called by path.
fn builtin_method_name(m: &str) -> bool {
    matches!(
        m,
        "len"
            | "is_char_boundary"
            | "push_str"
            | "push"
            | "pop"
            | "truncate"
            | "clone"
            | "as_str"
            | "as_bytes"
            | "as_slice"
            | "as_mut_slice"
            | "copy_within"
            | "extend_from_slice"
            | "extend_from_within"
            | "resize"
            | "len_utf8"
            | "unwrap"
            | "expect"
            | "ok"
            | "to_be_bytes"
            | "to_le_bytes"
            | "wrapping_add"
            | "wrapping_sub"
            | "wrapping_mul"
            | "saturating_add"
            | "saturating_sub"
            | "saturating_mul"
            | "checked_add"
            | "checked_sub"
            | "checked_mul"
            | "checked_div"
            | "checked_rem"
    ) || bit_method_arity(m).is_some()
        || f64_method_sig(m).is_some()
}

/// The call by path `x.f(args)` stands for (ADR-0051): `t`'s function with
/// the receiver adjusted. It keeps the method call's span; a borrow added
/// to the receiver spans `x.f`, which no other expression does.
pub fn method_call(
    recv: Expr,
    name: &Ident,
    args: Vec<Expr>,
    t: &MethodTarget,
    span: Span,
) -> Expr {
    let id = |s: &str| Ident {
        name: s.to_string(),
        span: name.span,
    };
    let path: Vec<Ident> = t.path.iter().map(|s| id(s)).collect();
    let targs = if t.type_args.is_empty() {
        Vec::new()
    } else {
        vec![TArgs {
            seg: path.len() - 2,
            args: t
                .type_args
                .iter()
                .map(|k| Type {
                    kind: k.clone(),
                    span: name.span,
                })
                .collect(),
            span: name.span,
        }]
    };
    let first = match t.adjust {
        Adjust::Value => recv,
        Adjust::AsStr => Expr {
            span: recv.span.to(name.span),
            kind: ExprKind::Method {
                recv: Box::new(recv),
                name: Ident {
                    name: "as_str".into(),
                    span: name.span,
                },
                args: Vec::new(),
            },
        },
        Adjust::Ref | Adjust::RefMut => Expr {
            span: recv.span.to(name.span),
            kind: ExprKind::Ref {
                mutable: t.adjust == Adjust::RefMut,
                expr: Box::new(recv),
            },
        },
    };
    Expr {
        kind: ExprKind::Call {
            path,
            targs,
            args: std::iter::once(first).chain(args).collect(),
            method: Some(t.adjust),
        },
        span,
    }
}

/// Checks `p` as `Checker::check_program` does, with its method calls of
/// user functions resolved (ADR-0051): each is rewritten to the call by
/// path it stands for and the program is checked again, until a run
/// resolves none. The later stages (moves, recursion, proof, code) read
/// the returned program, which has no such method call left; the
/// diagnostics are those of the last run.
pub fn check_resolved(mut p: Program, diags: &mut Diags) -> (Program, crate::verify::Tables) {
    // Function values first, lowered to traits and impls (ADR-0053); then
    // `const`s (ADR-0052): array lengths and repeat counts written as a name
    // take their values before any type is read.
    let lowered = crate::closures::lower(&mut p, diags);
    let quiet = lowered.quiet.clone();
    let consts = crate::consts::resolve(&mut p, diags);
    let base = diags.clone();
    loop {
        let mut d = base.clone();
        let mut c = Checker::new(&mut d);
        c.consts = consts.clone();
        c.check_program(&p);
        let methods = std::mem::take(&mut c.methods);
        let uses = std::mem::take(&mut c.const_uses);
        let mut tables = c.into_tables();
        if methods.is_empty() {
            *diags = d;
            // An argument reported already (E0608) is not reported again
            // through the items made for it.
            diags.items.retain(|x| !quiet.contains(&x.span.file));
            // One finding once: a closure's clause is checked where the
            // lowering put it, its spec method and its `call`, at the span written.
            let mut seen = BTreeSet::new();
            diags.items.retain(|x| {
                seen.insert((x.code, x.span.file, x.span.lo, x.span.hi, x.message.clone()))
            });
            // Each reference to a `const` is its value, a literal of its
            // type (the type at that span is the `const`'s).
            // An array or data value is a tree of literals, each node at a
            // span of its own with its type (`consts::literal_tree`).
            let mut next = 0;
            crate::ast::exprs_mut(&mut p, &mut |e| {
                if let Some((v, t)) = uses.get(&(e.span.file, e.span.lo, e.span.hi)) {
                    *e = crate::consts::literal_tree(
                        v,
                        t,
                        e.span,
                        &tables.adts,
                        &mut tables.types,
                        &mut next,
                    );
                }
            });
            tables.context = crate::verify::default_contexts(&p, &tables);
            tables.names = lowered.names.clone();
            tables.passes = lowered.passes.clone();
            tables.at = lowered.at.clone();
            tables.const_types = uses.into_iter().map(|(at, (_, t))| (at, t)).collect();
            return (p, tables);
        }
        crate::ast::exprs_mut(&mut p, &mut |e| {
            let key = (e.span.file, e.span.lo, e.span.hi);
            let Some(t) = methods.get(&key) else {
                return;
            };
            let ExprKind::Method { recv, name, args } = &mut e.kind else {
                return;
            };
            let unit = Expr {
                kind: ExprKind::Unit,
                span: e.span,
            };
            let recv = std::mem::replace(recv.as_mut(), unit);
            let name = name.clone();
            let args = std::mem::take(args);
            *e = method_call(recv, &name, args, t, e.span);
        });
    }
}

/// The declarations the checker reads before any body (`bmb dump decls`): the lowering, the constants and pass 1 of
/// `check_program`, then one JSONL row per data type, function signature,
/// trait and accepted trait `impl`, each kind by path. Types are written by
/// `ty_str`. A row's keys are fixed, so another implementation's rows
/// compare byte for byte.
pub fn dump_decls(mut p: Program, diags: &mut Diags) -> String {
    use crate::diag::json_str as q;
    crate::closures::lower(&mut p, diags);
    let consts = crate::consts::resolve(&mut p, diags);
    let mut c = Checker::new(diags);
    c.consts = consts;
    c.collect(&p);
    let list = |xs: Vec<String>| format!("[{}]", xs.join(","));
    let tys = |ts: &[TypeKind]| list(ts.iter().map(|t| q(&ty_str(t))).collect());
    let generics = |gs: &[TParam]| {
        list(
            gs.iter()
                .map(|g| {
                    let bounds = list(g.bounds.iter().map(|b| q(b)).collect());
                    format!("{{\"name\":{},\"bounds\":{bounds}}}", q(&g.name))
                })
                .collect(),
        )
    };
    let opt = |o: &Option<String>| o.as_ref().map_or("null".to_string(), |x| q(x));
    let mut out = String::new();
    for (path, a) in &c.adts {
        let (kind, body) = match &a.kind {
            AdtKind::Struct(fs) => (
                "struct",
                list(
                    fs.iter()
                        .map(|(n, t)| format!("[{},{}]", q(n), q(&ty_str(t))))
                        .collect(),
                ),
            ),
            AdtKind::Enum(vs) => (
                "enum",
                list(
                    vs.iter()
                        .map(|(n, ts)| format!("[{},{}]", q(n), tys(ts)))
                        .collect(),
                ),
            ),
        };
        out.push_str(&format!(
            "{{\"type\":{},\"generics\":{},\"kind\":\"{kind}\",\"body\":{body},\"inv\":{}}}\n",
            q(path),
            generics(&a.generics),
            opt(&a.inv)
        ));
    }
    for (path, f) in &c.fns {
        let kind = match f.kind {
            FnKind::Exec => "exec",
            FnKind::Spec => "spec",
            FnKind::Proof => "proof",
        };
        out.push_str(&format!(
            "{{\"fn\":{},\"kind\":\"{kind}\",\"generics\":{},\"impl_generics\":{},\"params\":{},\"ret\":{},\"effects\":{},\"vacuous\":{},\"builtin\":{},\"in_impl\":{},\"trait_of\":{},\"default\":{}}}\n",
            q(path),
            generics(&f.generics),
            f.impl_generics,
            tys(&f.params),
            q(&ty_str(&f.ret)),
            q(&f.effect.text()),
            f.vacuous,
            f.builtin,
            f.in_impl,
            opt(&f.trait_of),
            f.default
        ));
    }
    for (path, t) in &c.traits {
        out.push_str(&format!(
            "{{\"trait\":{},\"methods\":{}}}\n",
            q(path),
            list(t.methods.iter().map(|m| q(m)).collect())
        ));
    }
    for i in &c.trait_impls {
        out.push_str(&format!(
            "{{\"impl\":{},\"generics\":{},\"for\":{},\"unit\":{}}}\n",
            q(&i.trait_path),
            generics(&i.generics),
            q(&ty_str(&i.head)),
            q(&i.unit)
        ));
    }
    for (unit, names) in &c.imports {
        for (name, full) in names {
            out.push_str(&format!(
                "{{\"import\":{},\"unit\":{},\"path\":{}}}\n",
                q(name),
                q(unit),
                q(full)
            ));
        }
    }
    out
}

/// What the checker's bodies compute (`bmb dump types|moves`):
/// `p` checked and resolved (`check_resolved`), then JSONL rows
/// another implementation's rows compare with byte for byte. `file` names a
/// file of the source map. A program with an error has rows too: the
/// checker goes on after a finding, and what it went on with is compared.
///
/// - `types`: the resolved program in normal form (each `const` as its
///   value; a resolved method call shows in the call edges), then per definition its locals, the type
///   of every expression by span, the type arguments of generic calls, the
///   call edges, the effects each body needs, the recursive components,
///   the escapes and what may end up untrusted, and the `const`s read.
/// - `moves`: per executable function, where its owned values are dropped
///   (`moves::MoveInfo`).
pub fn dump_tables(
    p: Program,
    diags: &mut Diags,
    file: &dyn Fn(u32) -> String,
    moves: bool,
) -> String {
    use crate::diag::json_str as q;
    let (p, t) = check_resolved(p, diags);
    let list = |xs: Vec<String>| format!("[{}]", xs.join(","));
    let names = |xs: &mut dyn Iterator<Item = &String>| list(xs.map(|x| q(x)).collect());
    let at =
        |k: &(u32, u32, u32)| format!("\"file\":{},\"lo\":{},\"hi\":{}", q(&file(k.0)), k.1, k.2);
    let mut out = String::new();
    if moves {
        for (path, m) in &t.moves {
            let sets = [("replaces", &m.replaces), ("consumed", &m.consumed)];
            let maps = [
                ("drops", &m.drops),
                ("arm_drops", &m.arm_drops),
                ("partial_replaces", &m.partial_replaces),
                ("exits", &m.exits),
                ("branch_drops", &m.branch_drops),
            ];
            for (kind, map) in maps {
                for (k, vs) in map {
                    out.push_str(&format!(
                        "{{\"moves\":{},\"kind\":\"{kind}\",{},\"names\":{}}}\n",
                        q(path),
                        at(k),
                        names(&mut vs.iter())
                    ));
                }
            }
            for (kind, set) in sets {
                for k in set {
                    out.push_str(&format!(
                        "{{\"moves\":{},\"kind\":\"{kind}\",{}}}\n",
                        q(path),
                        at(k)
                    ));
                }
            }
        }
        return out;
    }
    for text in crate::fmt::format_units(&p).values() {
        out.push_str(text);
        out.push('\n');
    }
    for (path, vars) in &t.locals {
        let vars = vars
            .iter()
            .map(|(n, ty)| format!("[{},{}]", q(n), q(&ty_str(ty))))
            .collect();
        out.push_str(&format!(
            "{{\"locals\":{},\"vars\":{}}}\n",
            q(path),
            list(vars)
        ));
    }
    for (k, ty) in &t.types {
        out.push_str(&format!("{{{},\"type\":{}}}\n", at(k), q(&ty_str(ty))));
    }
    for (k, ts) in &t.targs {
        let ts = ts.iter().map(|x| q(&ty_str(x))).collect();
        out.push_str(&format!("{{{},\"targs\":{}}}\n", at(k), list(ts)));
    }
    for (path, to) in &t.calls {
        out.push_str(&format!(
            "{{\"calls\":{},\"to\":{}}}\n",
            q(path),
            names(&mut to.iter())
        ));
    }
    for (path, (own, body)) in &t.effect_needs {
        out.push_str(&format!(
            "{{\"needs\":{},\"own\":{},\"body\":{}}}\n",
            q(path),
            q(&own.text()),
            q(&body.text())
        ));
    }
    for (path, scc) in &t.recursive {
        out.push_str(&format!("{{\"recursive\":{},\"scc\":{scc}}}\n", q(path)));
    }
    for path in &t.trigger_fns {
        out.push_str(&format!("{{\"trigger\":{}}}\n", q(path)));
    }
    for path in &t.external {
        out.push_str(&format!("{{\"external\":{}}}\n", q(path)));
    }
    for path in &t.may_untrusted {
        out.push_str(&format!("{{\"untrusted\":{}}}\n", q(path)));
    }
    for (path, cs) in &t.const_reads {
        out.push_str(&format!(
            "{{\"reads\":{},\"consts\":{}}}\n",
            q(path),
            names(&mut cs.iter())
        ));
    }
    out
}

/// The normal form's method calls (ADR-0051): `src` with
/// each call by path `T::f(a, ..)` of a method written `x.f(..)`, where
/// that names the same function the same way. `resolved` and `tables` are
/// `src` checked (`check_resolved`). The rewrite is checked again: a
/// definition whose identity hash (callees by identity, ADR-0059) it would
/// change, or that would not check, keeps its calls by path (the inherent
/// function shadows the trait's, two traits have the name, ..).
pub fn methodize(src: &Program, resolved: &Program, tables: &crate::verify::Tables) -> Program {
    methodize_spans(src, resolved, tables).0
}

/// `methodize` and the spans of the calls it rewrote.
pub fn methodize_spans(
    src: &Program,
    resolved: &Program,
    tables: &crate::verify::Tables,
) -> (Program, BTreeSet<(u32, u32, u32)>) {
    type Key = (u32, u32, u32);
    let key = |s: Span| (s.file, s.lo, s.hi);
    let want: BTreeMap<String, String> = crate::fmt::hashes(resolved, tables)
        .into_iter()
        .map(|h| (h.path, h.body))
        .collect();
    // Calls and definitions that stay by path.
    let mut keep = Keep::default();
    loop {
        let mut p = src.clone();
        let mut conv: BTreeMap<Key, (Key, String)> = BTreeMap::new();
        for m in &mut p.mods {
            methodize_mod(m, "", tables, &keep, &mut conv);
        }
        if conv.is_empty() {
            return (p, BTreeSet::new());
        }
        let mut d = Diags::default();
        let (r, t) = check_resolved(p.clone(), &mut d);
        let before = (keep.calls.len(), keep.defs.len());
        // A rewritten call that does not resolve, or not to its function.
        let mut seen: BTreeMap<Key, String> = BTreeMap::new();
        crate::ast::exprs_mut(&mut r.clone(), &mut |e| {
            if let ExprKind::Call {
                path,
                method: Some(_),
                ..
            } = &e.kind
            {
                let p: Vec<&str> = path.iter().map(|i| i.name.as_str()).collect();
                seen.insert(key(e.span), p.join("::"));
            }
        });
        for (c, (_, fp)) in &conv {
            if seen.get(c) != Some(fp) {
                keep.calls.insert(*c);
            }
        }
        for x in &d.items {
            let inside = |c: &Key| c.0 == x.span.file && c.1 <= x.span.lo && x.span.hi <= c.2;
            match conv.keys().filter(|c| inside(c)).min_by_key(|c| c.2 - c.1) {
                Some(c) => {
                    keep.calls.insert(*c);
                }
                None => keep.defs.extend(conv.values().map(|(f, _)| *f)),
            }
        }
        // The safety net: a definition whose meaning moved keeps its calls.
        if !d.has_errors() && keep.calls.len() == before.0 {
            let got: BTreeMap<String, String> = crate::fmt::hashes(&r, &t)
                .into_iter()
                .map(|h| (h.path, h.body))
                .collect();
            let changed: BTreeSet<Key> = conv.values().map(|(f, _)| *f).collect();
            for (path, _, f) in defs_of(&r, &t.fns) {
                if changed.contains(&key(f.span)) && want.get(&path) != got.get(&path) {
                    keep.defs.insert(key(f.span));
                }
            }
        }
        if (keep.calls.len(), keep.defs.len()) == before {
            return (p, conv.into_keys().collect());
        }
    }
}

/// What `methodize` leaves by path: calls and whole definitions, by span.
#[derive(Default)]
struct Keep {
    calls: BTreeSet<(u32, u32, u32)>,
    defs: BTreeSet<(u32, u32, u32)>,
}

/// Rewrites the method calls by path of unit `m` (and its sub-units) and
/// records each, by its span, with its definition's span and the full path
/// of its function.
#[allow(clippy::type_complexity)]
fn methodize_mod(
    m: &mut Mod,
    prefix: &str,
    t: &crate::verify::Tables,
    keep: &Keep,
    conv: &mut BTreeMap<(u32, u32, u32), ((u32, u32, u32), String)>,
) {
    let mp = format!("{prefix}{}", m.name.name);
    for s in &mut m.mods {
        methodize_mod(s, &format!("{mp}::"), t, keep, conv);
    }
    for f in crate::ast::fns_mut(m) {
        let fk = (f.span.file, f.span.lo, f.span.hi);
        if keep.defs.contains(&fk) {
            continue;
        }
        crate::ast::fn_exprs_mut(f, &mut |e| {
            let ck = (e.span.file, e.span.lo, e.span.hi);
            if keep.calls.contains(&ck) {
                return;
            }
            let ExprKind::Call {
                path,
                targs,
                args,
                method: None,
            } = &mut e.kind
            else {
                return;
            };
            let Some((by_ref, fp)) = method_callee(t, &mp, path, targs) else {
                return;
            };
            if args.is_empty() {
                return;
            }
            let mut args = std::mem::take(args);
            let first = args.remove(0);
            let recv = match first.kind {
                ExprKind::Ref { expr, .. } if by_ref => *expr,
                kind => Expr {
                    kind,
                    span: first.span,
                },
            };
            let name = path[path.len() - 1].clone();
            e.kind = ExprKind::Method {
                recv: Box::new(recv),
                name,
                args,
            };
            conv.insert(ck, (fk, fp));
        });
    }
}

/// Whether the call by path `path` (written in unit `mp`) names a method:
/// an inherent `impl` function or a trait method with a receiver and no
/// type parameters of its own: whether its receiver is a reference (`&x`
/// is then written `x`) and its full path.
fn method_callee(
    t: &crate::verify::Tables,
    mp: &str,
    path: &[Ident],
    targs: &[TArgs],
) -> Option<(bool, String)> {
    let n = path.len();
    if n < 2 {
        return None;
    }
    let head = path[..n - 1]
        .iter()
        .map(|i| i.name.as_str())
        .collect::<Vec<_>>()
        .join("::");
    let name = &path[n - 1].name;
    let (owner, sig) = [format!("{mp}::{head}"), head]
        .into_iter()
        .find_map(|o| t.fns.get(&format!("{o}::{name}")).map(|s| (o, s)))?;
    let is_trait = sig.trait_of.as_deref() == Some(owner.as_str());
    let inherent = sig.in_impl && sig.trait_of.is_none() && t.adts.contains_key(&owner);
    if (sig.builtin && !sig.in_impl)
        || !(is_trait || inherent)
        || sig.generics.len() != sig.impl_generics
    {
        return None;
    }
    if targs.iter().any(|a| is_trait || a.seg != n - 2) {
        return None;
    }
    let own = |k: &TypeKind| match k {
        TypeKind::Param(p) => is_trait && p == "Self",
        TypeKind::Named { path, .. } => !is_trait && path.join("::") == owner,
        _ => false,
    };
    let by_ref = match sig.params.first()? {
        TypeKind::Ref { inner, .. } if own(&inner.kind) => true,
        k if own(k) => false,
        _ => return None,
    };
    Some((by_ref, format!("{owner}::{name}")))
}

/// `t` with each type parameter in `m` replaced by its type (simultaneous:
/// a replacement is not substituted again).
pub fn subst(t: &TypeKind, m: &BTreeMap<String, TypeKind>) -> TypeKind {
    if m.is_empty() {
        return t.clone();
    }
    let sub = |x: &Type| Type {
        kind: subst(&x.kind, m),
        span: x.span,
    };
    match t {
        TypeKind::Param(n) => m.get(n).cloned().unwrap_or_else(|| t.clone()),
        TypeKind::Array(e, n) => TypeKind::Array(Box::new(sub(e)), *n),
        TypeKind::Slice(e) => TypeKind::Slice(Box::new(sub(e))),
        TypeKind::Vec(e) => TypeKind::Vec(Box::new(sub(e))),
        TypeKind::Box(e) => TypeKind::Box(Box::new(sub(e))),
        TypeKind::Ref { mutable, inner } => TypeKind::Ref {
            mutable: *mutable,
            inner: Box::new(sub(inner)),
        },
        TypeKind::Named { path, args } => TypeKind::Named {
            path: path.clone(),
            args: args.iter().map(sub).collect(),
        },
        other => other.clone(),
    }
}

/// Why the language builds no copy of a value of `t` (ADR-0141 §2), if it
/// does not: a value of a type parameter that may own memory (one of
/// `moving`: its type is not known where the copy is written), or a child
/// process (one resource, one owner).
pub fn clone_blocked(
    t: &TypeKind,
    adts: &BTreeMap<String, Adt>,
    moving: &BTreeSet<String>,
) -> Option<&'static str> {
    fn names(t: &TypeKind, moving: &BTreeSet<String>) -> bool {
        match t {
            TypeKind::Param(n) => moving.contains(n),
            TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
                names(&e.kind, moving)
            }
            TypeKind::Ref { inner, .. } => names(&inner.kind, moving),
            TypeKind::Named { args, .. } => args.iter().any(|a| names(&a.kind, moving)),
            _ => false,
        }
    }
    fn child(t: &TypeKind, adts: &BTreeMap<String, Adt>, seen: &mut BTreeSet<String>) -> bool {
        match t {
            TypeKind::Array(e, _) | TypeKind::Vec(e) | TypeKind::Box(e) => {
                child(&e.kind, adts, seen)
            }
            TypeKind::Named { path, args } => {
                let p = path.join("::");
                if p == CHILD || args.iter().any(|a| child(&a.kind, adts, seen)) {
                    return true;
                }
                if !seen.insert(p.clone()) {
                    return false;
                }
                match adts.get(&p).map(|a| &a.kind) {
                    Some(AdtKind::Struct(fs)) => fs.iter().any(|(_, ft)| child(ft, adts, seen)),
                    Some(AdtKind::Enum(vs)) => vs
                        .iter()
                        .any(|(_, ps)| ps.iter().any(|pt| child(pt, adts, seen))),
                    None => false,
                }
            }
            _ => false,
        }
    }
    if names(t, moving) {
        return Some(
            "a type parameter without `Copy` may own memory: copy the value where its type is known, or bound the parameter with `Copy`",
        );
    }
    if child(t, adts, &mut BTreeSet::new()) {
        return Some("a child process is one resource with one owner; it is not copied");
    }
    None
}

/// Whether `t` mentions a type parameter.
pub fn has_param(t: &TypeKind) -> bool {
    match t {
        TypeKind::Param(_) => true,
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            has_param(&e.kind)
        }
        TypeKind::Ref { inner, .. } => has_param(&inner.kind),
        TypeKind::Named { args, .. } => args.iter().any(|a| has_param(&a.kind)),
        _ => false,
    }
}

/// Binds the parameters `ps` occurring in `pat` by matching it against `t`
/// (first binding wins; a mismatch binds nothing there).
fn unify(pat: &TypeKind, t: &TypeKind, ps: &[TParam], out: &mut BTreeMap<String, TypeKind>) {
    match (pat, t) {
        (TypeKind::Param(n), _) if ps.iter().any(|p| p.name == *n) => {
            if *t != TypeKind::Error {
                out.entry(n.clone()).or_insert_with(|| t.clone());
            }
        }
        (TypeKind::Array(a, _), TypeKind::Array(b, _))
        | (TypeKind::Slice(a), TypeKind::Slice(b))
        | (TypeKind::Vec(a), TypeKind::Vec(b))
        | (TypeKind::Box(a), TypeKind::Box(b)) => unify(&a.kind, &b.kind, ps, out),
        (TypeKind::Ref { inner: a, .. }, TypeKind::Ref { inner: b, .. }) => {
            unify(&a.kind, &b.kind, ps, out)
        }
        // `&[T]` from `&[i64; 4]` or a `Vec<i64>` viewed as a slice.
        (TypeKind::Slice(a), TypeKind::Array(b, _) | TypeKind::Vec(b)) => {
            unify(&a.kind, &b.kind, ps, out)
        }
        (TypeKind::Named { path: p, args: a }, TypeKind::Named { path: q, args: b })
            if p == q && a.len() == b.len() =>
        {
            for (x, y) in a.iter().zip(b) {
                unify(&x.kind, &y.kind, ps, out);
            }
        }
        _ => {}
    }
}

/// The substitution of a generic data type's parameters by the arguments
/// of its instance `t` (empty for a non-generic type).
pub fn adt_subst(adt: &Adt, t: &TypeKind) -> BTreeMap<String, TypeKind> {
    match t {
        TypeKind::Named { args, .. } => adt
            .generics
            .iter()
            .zip(args)
            .map(|(p, a)| (p.name.clone(), a.kind.clone()))
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// Whether the struct instance `t` contains itself through structs alone
/// (fields, `Vec`s, arrays, `Box`es, no enum in between): the prover
/// declares it as a datatype of one constructor instead of a tuple of
/// leaves (ADR-0047 §3).
pub fn struct_cycle(t: &TypeKind, adts: &BTreeMap<String, Adt>) -> bool {
    fn parts(t: &TypeKind, adts: &BTreeMap<String, Adt>, out: &mut Vec<TypeKind>) {
        match t {
            TypeKind::Named { path, .. }
                if matches!(
                    adts.get(&path.join("::")).map(|a| &a.kind),
                    Some(AdtKind::Struct(_))
                ) =>
            {
                out.push(t.clone())
            }
            TypeKind::Vec(e) | TypeKind::Array(e, _) | TypeKind::Box(e) | TypeKind::Slice(e) => {
                parts(&e.kind, adts, out)
            }
            TypeKind::Ref { inner, .. } => parts(&inner.kind, adts, out),
            _ => {}
        }
    }
    fn fields(t: &TypeKind, adts: &BTreeMap<String, Adt>) -> Vec<TypeKind> {
        let mut out = Vec::new();
        if let TypeKind::Named { path, .. } = t
            && let Some(
                a @ Adt {
                    kind: AdtKind::Struct(fs),
                    ..
                },
            ) = adts.get(&path.join("::"))
        {
            let m = adt_subst(a, t);
            for (_, ft) in fs {
                parts(&subst(ft, &m), adts, &mut out);
            }
        }
        out
    }
    let t = match t {
        TypeKind::Ref { inner, .. } => &inner.kind,
        t => t,
    };
    let target = ty_str(t);
    let mut seen = BTreeSet::new();
    let mut todo = fields(t, adts);
    while let Some(c) = todo.pop() {
        let k = ty_str(&c);
        if k == target {
            return true;
        }
        if seen.insert(k) {
            todo.extend(fields(&c, adts));
        }
    }
    false
}

/// Why a specification cannot name the result of executable function `sig`
/// (ADR-0177 decision 1), or `None` when it can.
pub fn result_symbol_bar(sig: &FnSig) -> Option<&'static str> {
    if sig.effect.contains(Effects::IO) {
        Some("its effects include `io`")
    } else if sig.effect.contains(Effects::NONDET) {
        Some("its effects include `nondet`")
    } else if sig.effect.contains(Effects::PANIC) {
        Some("its effects include `panic`")
    } else if sig
        .params
        .iter()
        .any(|t| matches!(t, TypeKind::Ref { mutable: true, .. }))
    {
        Some("it takes a `&mut` parameter")
    } else if sig.trait_of.is_some() {
        Some("it is a trait's method")
    } else if !sig.generics.is_empty() {
        Some("it has type parameters or takes a function value")
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct FnSig {
    pub path: String,
    pub kind: FnKind,
    /// Type parameters (ADR-0046): an `impl`'s first, then the function's.
    pub generics: Vec<TParam>,
    /// How many of `generics` are the `impl`'s.
    pub impl_generics: usize,
    pub params: Vec<TypeKind>,
    pub ret: TypeKind,
    pub effect: Effects,
    /// A spec fn whose body is the literal `true`.
    pub vacuous: bool,
    pub builtin: bool,
    /// Defined in an `impl T` block: named `T::f` in its unit (ADR-0026),
    /// or in an `impl Trait for T` block: named `<T as Trait>::f`.
    pub in_impl: bool,
    /// A method of a trait declaration (`unit::Trait::f`): its first type
    /// parameter is `Self` (ADR-0046 §2).
    pub trait_of: Option<String>,
    /// A trait method with a default body (ADR-0046 §2):
    /// an impl that does not define it runs this one.
    pub default: bool,
    /// The definition's span (`defs` finds trait `impl` functions by it).
    pub span: Span,
}

/// A trait declaration (ADR-0046 §1): its methods by name, in declaration
/// order (each is the function `path::name`).
#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub path: String,
    pub methods: Vec<String>,
    pub span: Span,
}

/// An `impl Trait for T` block (ADR-0046 §2): the trait, the impl's type
/// parameters, the implementing type `head` (naming them), and its unit.
#[derive(Debug, Clone)]
pub struct TraitImplInfo {
    pub trait_path: String,
    pub generics: Vec<TParam>,
    pub head: TypeKind,
    /// The type as written, which the paths of its functions name: `head`
    /// is lowered with the tables (`char` is `u32` there).
    pub name: String,
    pub unit: String,
    /// The `impl` block's span.
    pub span: Span,
}

/// The trait's method that an impl's function is for:
/// `geo::Shape::area` of `<geo::Sq as geo::Shape>::area`.
pub fn trait_decl(path: &str) -> Option<String> {
    let (head, m) = path.strip_prefix('<')?.rsplit_once(">::")?;
    let (_, tr) = head.rsplit_once(" as ")?;
    Some(format!("{tr}::{m}"))
}

impl TraitImplInfo {
    /// The path of the impl's function `name`: `<geo::Sq as geo::Shape>::area`.
    pub fn fn_path(&self, name: &str) -> String {
        format!("<{} as {}>::{name}", self.name, self.trait_path)
    }

    /// The substitution of the impl's parameters that makes `head` the type
    /// `t`, if it matches.
    pub fn matches(&self, t: &TypeKind) -> Option<BTreeMap<String, TypeKind>> {
        let mut m = BTreeMap::new();
        unify(&self.head, t, &self.generics, &mut m);
        (subst(&self.head, &m) == *t).then_some(m)
    }
}

/// The function a call of trait method `target` with type arguments `args`
/// (`Self` first) runs: the impl's function and its type arguments (the
/// impl's, then the method's own). `None` when `target` is no trait method
/// or `Self` is a type parameter (the trait's signature stands for it).
pub fn dispatch(
    fns: &BTreeMap<String, FnSig>,
    impls: &[TraitImplInfo],
    target: &str,
    args: &[TypeKind],
) -> Option<(String, Vec<TypeKind>)> {
    let tr = fns.get(target)?.trait_of.as_ref()?;
    let self_ty = args.first()?;
    let name = target.rsplit("::").next()?;
    let (i, m) = impls
        .iter()
        .filter(|i| &i.trait_path == tr)
        .find_map(|i| i.matches(self_ty).map(|m| (i, m)))?;
    let path = i.fn_path(name);
    if !fns.contains_key(&path) {
        // The impl leaves it out: the trait's default body runs, for the
        // impl's type.
        return fns[target]
            .default
            .then(|| (target.to_string(), args.to_vec()));
    }
    let mut out: Vec<TypeKind> = i
        .generics
        .iter()
        .map(|g| m.get(&g.name).cloned().unwrap_or(TypeKind::Error))
        .collect();
    out.extend(args[1..].iter().cloned());
    Some((path, out))
}

/// Every definition with a body, in walk order (in each unit, its
/// sub-units first, then its functions, `impl T` functions, trait `impl`
/// functions and default method bodies): (path, unit, syntax). A trait `impl` function has the path
/// the checker gave it (`<T as Trait>::f`); one it rejected is left out.
pub fn defs_of<'p>(
    p: &'p Program,
    fns: &BTreeMap<String, FnSig>,
) -> Vec<(String, String, &'p FnDef)> {
    let by_span: BTreeMap<(u32, u32, u32), &str> = fns
        .values()
        // Not an instance (`<..>::f<i64>`, the encoder's tables).
        .filter(|s| s.in_impl && s.path.starts_with('<') && !s.path.ends_with('>'))
        .map(|s| ((s.span.file, s.span.lo, s.span.hi), s.path.as_str()))
        .collect();
    fn walk<'p>(
        m: &'p Mod,
        prefix: &str,
        by_span: &BTreeMap<(u32, u32, u32), &str>,
        out: &mut Vec<(String, String, &'p FnDef)>,
    ) {
        let mp = format!("{prefix}{}", m.name.name);
        for s in &m.mods {
            walk(s, &format!("{mp}::"), by_span, out);
        }
        for f in &m.fns {
            out.push((format!("{mp}::{}", f.name.name), mp.clone(), f));
        }
        for i in &m.impls {
            for f in &i.fns {
                out.push((
                    format!("{mp}::{}::{}", i.ty.name, f.name.name),
                    mp.clone(),
                    f,
                ));
            }
        }
        for i in &m.trait_impls {
            for f in &i.fns {
                if let Some(path) = by_span.get(&(f.span.file, f.span.lo, f.span.hi)) {
                    out.push((path.to_string(), mp.clone(), f));
                }
            }
        }
        // Default method bodies, generic in `Self`.
        for t in &m.traits {
            for tf in t.fns.iter().filter(|tf| tf.has_body) {
                out.push((
                    format!("{mp}::{}::{}", t.name.name, tf.f.name.name),
                    mp.clone(),
                    &tf.f,
                ));
            }
        }
    }
    let mut out = Vec::new();
    for m in &p.mods {
        walk(m, "", &by_span, &mut out);
    }
    out
}

/// The definition `#[uses(name)]` names from unit `mp`: `f` or `Trait::f`
/// of the unit, else a full path (ADR-0046 §4: a trait's `spec fn` method
/// stands for its impls' definitions).
pub fn uses_target(name: &str, mp: &str, fns: &BTreeMap<String, FnSig>) -> Option<String> {
    let local = format!("{mp}::{name}");
    if fns.get(&local).is_some_and(|s| !s.builtin) {
        return Some(local);
    }
    if fns.get(name).is_some_and(|s| !s.builtin) {
        return Some(name.to_string());
    }
    // `<T as Tr>::m` with names of this unit: each side is
    // unit-relative when it is one segment, as a plain name is.
    let (head, m) = name.strip_prefix('<')?.split_once(">::")?;
    let (ty, tr) = head.split_once(" as ")?;
    let full = |s: &str| {
        if s.contains("::") {
            s.to_string()
        } else {
            format!("{mp}::{s}")
        }
    };
    let q = format!("<{} as {}>::{m}", full(ty), full(tr));
    fns.get(&q).filter(|s| !s.builtin).map(|_| q)
}

/// The method declarations of every trait: (path `unit::Trait::f`, unit,
/// syntax).
pub fn trait_decls(p: &Program) -> Vec<(String, String, &FnDef)> {
    fn walk<'p>(m: &'p Mod, prefix: &str, out: &mut Vec<(String, String, &'p FnDef)>) {
        let mp = format!("{prefix}{}", m.name.name);
        for s in &m.mods {
            walk(s, &format!("{mp}::"), out);
        }
        for t in &m.traits {
            for tf in &t.fns {
                out.push((
                    format!("{mp}::{}::{}", t.name.name, tf.f.name.name),
                    mp.clone(),
                    &tf.f,
                ));
            }
        }
    }
    let mut out = Vec::new();
    for m in &p.mods {
        walk(m, "", &mut out);
    }
    out
}

/// A declared data type (ADR-0026), its field and payload types resolved
/// (`TypeKind::Named` paths are full paths).
#[derive(Debug, Clone)]
pub enum AdtKind {
    Struct(Vec<(String, TypeKind)>),
    Enum(Vec<VariantSig>),
}

/// An enum variant: its name and payload types.
pub type VariantSig = (String, Vec<TypeKind>);

#[derive(Debug, Clone)]
pub struct Adt {
    pub path: String,
    /// Type parameters (ADR-0046); field and payload types name them as
    /// `TypeKind::Param`.
    pub generics: Vec<TParam>,
    pub kind: AdtKind,
    pub span: Span,
    /// The type invariant `#[invariant(p)]` (ADR-0060 §1): the full path
    /// of its predicate, a `spec fn` taking `&T` (with the type's
    /// parameters, in order) to `bool`. Set by `check_invariants`.
    pub inv: Option<String>,
}

/// Names the language defines (ADR-0026): user definitions cannot take them.
const BUILTIN_NAMES: &[&str] = &[
    "Option", "Result", "Some", "None", "Ok", "Err", "Vec", "Box",
];

/// A name the language gives a meaning of its own: a type, a trait or a
/// constant of that name could not be named (E0309).
fn reserved_name(n: &str) -> bool {
    BUILTIN_NAMES.contains(&n)
        || IntTy::from_name(n).is_some()
        || matches!(n, "f64" | "bool" | "char" | "String" | "str" | "Self")
}

pub struct Checker<'a> {
    diags: &'a mut Diags,
    pub fns: BTreeMap<String, FnSig>,
    /// Declared structs and enums by full path.
    pub adts: BTreeMap<String, Adt>,
    /// Per unit, the names its `use` items import and their full paths
    /// (rewritten by E0214).
    imports: BTreeMap<String, BTreeMap<String, String>>,
    /// Exec-to-exec and spec-to-spec call edges, by path.
    calls: BTreeMap<String, BTreeSet<String>>,
    /// `verify::Tables::owners`.
    owners: BTreeMap<String, String>,
    /// The executable functions each definition's specifications name by
    /// their result symbol (ADR-0177): in its contract, and elsewhere in it.
    result_names: (
        BTreeMap<String, BTreeSet<String>>,
        BTreeMap<String, BTreeSet<String>>,
    ),
    /// Checking a clause of a contract (`requires`, `ensures`, `decreases`).
    in_contract: bool,
    /// Per executable definition: its own effects and what its body needs
    /// (`Tables::effect_needs`).
    effect_needs: BTreeMap<String, (Effects, Effects)>,
    /// The `#[external_body]` functions (ADR-0029 §1).
    external: BTreeSet<String>,
    /// Type of every checked expression, keyed by its span `(file, lo, hi)`.
    pub types: BTreeMap<(u32, u32, u32), TypeKind>,
    /// The function's `let`s without a type whose initializer says little
    /// (`0`, `Vec::new()`): their E0201 fix waits for the first use
    /// (`settle_lets`). The name and whether it is `Vec::new()`.
    open_lets: Vec<(Ident, bool)>,
    /// The program's `const`s, evaluated (ADR-0052, `consts::resolve`).
    pub(crate) consts: BTreeMap<String, crate::consts::Const>,
    /// Each reference to a `const` and its value, by span: the resolved
    /// program holds the value there (`check_resolved`).
    const_uses: BTreeMap<(u32, u32, u32), (crate::consts::CVal, TypeKind)>,
    /// The `const`s each definition reads (ADR-0052 §7: the map's edges).
    const_reads: BTreeMap<String, BTreeSet<String>>,
    /// In a specification (or ghost code): an integer type widens to one
    /// whose range holds it (ADR-0099), in `expect_ty` and at branch joins.
    spec_widen: bool,
    /// Locals given as the whole initializer of a typed `let`: the name,
    /// where, and the declared type (`settle_lets`).
    typed_uses: Vec<(String, u32, TypeKind)>,
    /// Expressions checked as specification while a `let` waits for its
    /// type (`settle_lets`): their integers are mathematical, so they say
    /// nothing of the local's type.
    spec_at: BTreeSet<(u32, u32, u32)>,
    /// Recursive definitions: path -> id of its strongly connected component.
    pub recursive: BTreeMap<String, usize>,
    /// The spec fns applied inside a `#[trigger]` term anywhere in the
    /// program (a generic one by its own path).
    pub trigger_fns: BTreeSet<String>,
    /// Canonical type of every parameter and local, by definition path.
    pub locals: BTreeMap<String, BTreeMap<String, TypeKind>>,
    /// Where each executable function frees its `Vec` values (ADR-0031 §2).
    pub moves: BTreeMap<String, crate::moves::MoveInfo>,
    /// The type arguments of every call of a generic function, by the
    /// call's span: the `impl`'s, then the function's (ADR-0046).
    pub targs: BTreeMap<(u32, u32, u32), Vec<TypeKind>>,
    /// Trait declarations by full path (ADR-0046 §1).
    pub traits: BTreeMap<String, TraitInfo>,
    /// `impl Trait for T` blocks the checker accepted (ADR-0046 §2).
    pub trait_impls: Vec<TraitImplInfo>,
    /// The `impl Trait for T` blocks of one type reported for their head
    /// (E0420, E0311, E0312): method calls still find their trait, so the one
    /// fault is not reported again as E0404 at every call.
    rejected_impls: Vec<TraitImplInfo>,
    /// The rejected impls that overlap an earlier one (E0311): a second
    /// impl of the type, so what it lacks of the trait is not reported.
    overlapping_impls: Vec<Span>,
    /// The type `Self` stands for in the trait `impl` being read, and its
    /// text (E0305 on `Self` writes it, and checking goes on with it).
    self_head: Option<(TypeKind, String)>,
    /// The type parameters in scope where types are resolved.
    tparams: Vec<TParam>,
    /// The type parameters (by their span) that their definition uses as a
    /// `Vec` element: bound `elem` (`elem_params`).
    elem_params: BTreeSet<(u32, u32, u32)>,
    /// Calls of generic functions: caller, callee, span, type arguments
    /// (E0430 needs the recursive ones).
    gcalls: Vec<(String, String, Span, Vec<TypeKind>)>,
    /// Every field type is resolved, so which types move is known
    /// (`is_move`); fields themselves are checked by `check_owned_fields`.
    owned_ready: bool,
    /// The method calls of user functions this run resolved (ADR-0051), by
    /// the call's span: `check_resolved` rewrites them to calls by path.
    methods: BTreeMap<(u32, u32, u32), MethodTarget>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Exec,
    /// Specification context. `old` is allowed only in `ensures`.
    Spec {
        allow_old: bool,
    },
    /// Ghost statements (ADR-0062 §1): a `proof fn` body or a `proof { .. }`
    /// block. `proof fn` calls, `assert`, `if`/`match` and `let` of
    /// specification values; every other expression is a specification.
    Ghost,
}

/// The mode of the operands of ghost code: specifications, where `old`
/// names a `&mut` parameter's entry value as in an `assert`.
const GHOST_SPEC: Mode = Mode::Spec { allow_old: true };

impl Mode {
    /// The mode of a condition or scrutinee: a specification in ghost code.
    fn operand(self) -> Mode {
        if self == Mode::Ghost {
            GHOST_SPEC
        } else {
            self
        }
    }
}

#[derive(Clone)]
struct Local {
    ty: TypeKind,
    mutable: bool,
    is_param: bool,
}

struct FnCtx {
    path: String,
    mod_path: String,
    effect: Effects,
    scopes: Vec<BTreeMap<String, Local>>,
    /// Every local name bound so far in the function (its type is in
    /// `Checker::locals`: one name has one type in a function).
    all_names: BTreeMap<String, Span>,
    /// Names the body may not bind although they are not in scope there
    /// (the result name of the `ensures`).
    reserved: BTreeSet<String>,
    forall_depth: u32,
    /// How many `#[trigger]` terms are around the expression being checked.
    trigger_depth: u32,
    /// The function's result type (`return e`, ADR-0049 §1).
    ret: TypeKind,
    /// The loops around the expression being checked, innermost last
    /// (`break`, `continue`, ADR-0049 §1).
    loops: Vec<LoopCx>,
    /// The `for` variables (names are unique in a function).
    for_vars: BTreeSet<String>,
    /// Checking ghost code (ADR-0062): mutation is E0257, not E0503.
    ghost: bool,
    /// The effects the body needs (ADR-0030 §3), each atom with its first
    /// source: a built-in operation (`push`) or an executable callee.
    needs: Vec<(Effects, String)>,
    /// The effects of the body's own operations (not its calls).
    own: Effects,
}

impl FnCtx {
    /// Records a source of `e`: an operation of the body or a call.
    fn need(&mut self, e: Effects, what: impl Fn() -> String) {
        for (atom, _) in Effects::ATOMS {
            if e.contains(atom) && !self.needs.iter().any(|(a, _)| *a == atom) {
                self.needs.push((atom, what()));
            }
        }
    }

    /// Records an operation of the body itself with effect `e`.
    fn need_own(&mut self, e: Effects, what: impl Fn() -> String) {
        self.own = self.own.union(e);
        self.need(e, what);
    }

    fn needed(&self) -> Effects {
        self.needs
            .iter()
            .fold(Effects::PURE, |acc, (e, _)| acc.union(*e))
    }
}

/// E0401 at an argument that is not the reference expected. One made by an
/// expression (an `if`, a block) has that very type and is refused for what it
/// is: a reference is passed by name (ADR-0015).
fn not_that_ref(at: Span, want: &str, t: &TypeKind) -> Diag {
    let found = ty_str(t);
    if found != want {
        return Diag::new("E0401", at, format!("expected `{want}`, found `{found}`"));
    }
    Diag::new(
        "E0401",
        at,
        format!("expected a variable of type `{want}`, found an expression"),
    )
    .fix(
        "pass a reference by its name; to choose between two, call the function in each branch",
        None,
    )
}

/// A loop a `break` or `continue` may name.
struct LoopCx {
    label: Option<String>,
    /// A `loop` (whose `break` may carry a value), not a `while`.
    is_loop: bool,
    /// The type of the values its `break`s carry, once one is seen.
    value: Option<TypeKind>,
}

pub fn ty_str(t: &TypeKind) -> String {
    match t {
        TypeKind::Int(t) => t.name().into(),
        TypeKind::F64 => "f64".into(),
        TypeKind::Bool => "bool".into(),
        TypeKind::Unit => "()".into(),
        TypeKind::Char => "char".into(),
        TypeKind::String => "String".into(),
        TypeKind::Str => "str".into(),
        TypeKind::Array(e, n) => format!("[{}; {n}]", ty_str(&e.kind)),
        TypeKind::ArrayN(e, n) => format!("[{}; {}]", ty_str(&e.kind), n.join("::")),
        TypeKind::Slice(e) => format!("[{}]", ty_str(&e.kind)),
        TypeKind::Ref { mutable, inner } => format!(
            "&{}{}",
            if *mutable { "mut " } else { "" },
            ty_str(&inner.kind)
        ),
        TypeKind::Named { path, args } if args.is_empty() => path.join("::"),
        TypeKind::Named { path, args } => format!(
            "{}<{}>",
            path.join("::"),
            args.iter()
                .map(|a| ty_str(&a.kind))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TypeKind::Vec(e) => format!("Vec<{}>", ty_str(&e.kind)),
        TypeKind::Box(e) => format!("Box<{}>", ty_str(&e.kind)),
        TypeKind::Param(n) => n.clone(),
        TypeKind::Never => "!".into(),
        TypeKind::Error => "{error}".into(),
    }
}

/// The type `ty_str` printed (`ty_str(&parse_ty(&ty_str(t))?) ==
/// ty_str(t)`), for stored results (the incremental IR cache). A one-segment name other than `Option` and `Result` is a type
/// parameter.
pub fn parse_ty(s: &str) -> Option<TypeKind> {
    fn ty(s: &str) -> Option<TypeKind> {
        let s = s.trim();
        let t = |k: TypeKind| Type {
            kind: k,
            span: Span::default(),
        };
        Some(match s {
            _ if IntTy::from_name(s).is_some() => TypeKind::Int(IntTy::from_name(s)?),
            "f64" => TypeKind::F64,
            "bool" => TypeKind::Bool,
            "()" => TypeKind::Unit,
            "char" => TypeKind::Char,
            "String" => TypeKind::String,
            "str" => TypeKind::Str,
            "!" => TypeKind::Never,
            "{error}" => TypeKind::Error,
            _ if s.starts_with("&mut ") => TypeKind::Ref {
                mutable: true,
                inner: Box::new(t(ty(&s[5..])?)),
            },
            _ if s.starts_with('&') => TypeKind::Ref {
                mutable: false,
                inner: Box::new(t(ty(&s[1..])?)),
            },
            _ if s.starts_with('[') && s.ends_with(']') => {
                let inner = &s[1..s.len() - 1];
                let parts = split_top(inner, ';');
                match parts.as_slice() {
                    [e] => TypeKind::Slice(Box::new(t(ty(e)?))),
                    [e, n] => TypeKind::Array(Box::new(t(ty(e)?)), n.trim().parse().ok()?),
                    _ => return None,
                }
            }
            _ => {
                let (head, args) = match s.find('<') {
                    Some(i) if s.ends_with('>') => (&s[..i], &s[i + 1..s.len() - 1]),
                    Some(_) => return None,
                    None => (s, ""),
                };
                let args: Vec<Type> = if args.is_empty() {
                    Vec::new()
                } else {
                    split_top(args, ',')
                        .iter()
                        .map(|a| ty(a).map(t))
                        .collect::<Option<_>>()?
                };
                let path: Vec<String> = head.split("::").map(String::from).collect();
                if path
                    .iter()
                    // An item the compiler made has a `$` (`closures::lower`).
                    .any(|p| !crate::parser::is_ident(&p.replace('$', "_")) && p != "Self")
                {
                    return None;
                }
                match (path.as_slice(), args.len()) {
                    ([v], 1) if v == "Vec" => {
                        TypeKind::Vec(Box::new(args.into_iter().next().expect("one")))
                    }
                    ([v], 1) if v == "Box" => {
                        TypeKind::Box(Box::new(args.into_iter().next().expect("one")))
                    }
                    ([n], 0) if n != "Option" && n != "Result" => TypeKind::Param(n.clone()),
                    _ => TypeKind::Named { path, args },
                }
            }
        })
    }
    /// `s` split at `sep` outside brackets.
    fn split_top(s: &str, sep: char) -> Vec<&str> {
        let (mut depth, mut start, mut out) = (0i32, 0usize, Vec::new());
        for (i, c) in s.char_indices() {
            match c {
                '<' | '[' | '(' => depth += 1,
                '>' | ']' | ')' => depth -= 1,
                c if c == sep && depth == 0 => {
                    out.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        out.push(&s[start..]);
        out
    }
    ty(s)
}

fn is_int(t: &TypeKind) -> bool {
    matches!(t, TypeKind::Int(_))
}

/// The number of arguments of a bit method of the integer types (ADR-0048
/// §2), as in Rust: a rotation or wrapping shift
/// takes its `u32` amount; the counts, `swap_bytes` and `reverse_bits` take
/// none.
pub fn bit_method_arity(m: &str) -> Option<usize> {
    match m {
        "rotate_left" | "rotate_right" | "wrapping_shl" | "wrapping_shr" | "checked_shl"
        | "checked_shr" => Some(1),
        "swap_bytes" | "reverse_bits" | "is_power_of_two" => Some(0),
        m if is_bit_count(m) => Some(0),
        _ => None,
    }
}

/// Whether bit method `m` is a count (a `u32` in `0..=w`).
pub fn is_bit_count(m: &str) -> bool {
    matches!(
        m,
        "count_ones"
            | "count_zeros"
            | "leading_zeros"
            | "trailing_zeros"
            | "leading_ones"
            | "trailing_ones"
    )
}
/// A scalar value: an integer, `f64` (ADR-0061 §1), `bool` or `char`
/// (ADR-0050 §1).
pub(crate) fn is_scalar(t: &TypeKind) -> bool {
    is_int(t) || matches!(t, TypeKind::Bool | TypeKind::F64 | TypeKind::Char)
}

/// Whether values of `t` move (ADR-0047 §1): a `Vec`, a `Box`, and the
/// structs, enums and arrays that hold one through fields, payloads,
/// elements or type arguments. The classification is structural (no
/// `Copy` derive). A type parameter is copied here: in generic code,
/// `is_move_in` names the parameters without `Copy`.
/// The variants `e?` continues with and returns on (ADR-0049 §1): `Some`
/// and `None` of an `Option`, `Ok` and `Err` of a `Result`.
pub fn try_variants(t: &TypeKind) -> Option<(&'static str, &'static str)> {
    match t {
        TypeKind::Named { path, args } if path.len() == 1 => match (path[0].as_str(), args.len()) {
            ("Option", 1) => Some(("Some", "None")),
            ("Result", 2) => Some(("Ok", "Err")),
            _ => None,
        },
        _ => None,
    }
}

pub fn is_move(t: &TypeKind, adts: &BTreeMap<String, Adt>) -> bool {
    is_move_in(t, adts, &BTreeSet::new())
}

/// `is_move` where the type parameters `moving` (those without a `Copy`
/// bound) move too.
pub fn is_move_in(t: &TypeKind, adts: &BTreeMap<String, Adt>, moving: &BTreeSet<String>) -> bool {
    fn go(
        t: &TypeKind,
        adts: &BTreeMap<String, Adt>,
        moving: &BTreeSet<String>,
        seen: &mut BTreeSet<String>,
    ) -> bool {
        match t {
            TypeKind::Vec(_) | TypeKind::Box(_) | TypeKind::String => true,
            TypeKind::Param(n) => moving.contains(n),
            TypeKind::Array(e, _) => go(&e.kind, adts, moving, seen),
            TypeKind::Named { path, args } => {
                if args.iter().any(|a| go(&a.kind, adts, moving, seen)) {
                    return true;
                }
                let p = path.join("::");
                // A child process is a resource: one owner, released by
                // `wait` or at the end of its scope (ADR-0091 §2).
                if p == CHILD {
                    return true;
                }
                if !seen.insert(p.clone()) {
                    return false;
                }
                // The type's own parameters are bound to the arguments.
                let none = BTreeSet::new();
                match adts.get(&p).map(|a| &a.kind) {
                    Some(AdtKind::Struct(fs)) => fs.iter().any(|(_, ft)| go(ft, adts, &none, seen)),
                    Some(AdtKind::Enum(vs)) => vs
                        .iter()
                        .any(|(_, ps)| ps.iter().any(|pt| go(pt, adts, &none, seen))),
                    None => false,
                }
            }
            _ => false,
        }
    }
    go(t, adts, moving, &mut BTreeSet::new())
}

fn elem_of(t: &TypeKind) -> Option<&TypeKind> {
    match t {
        TypeKind::Array(e, _) | TypeKind::Vec(e) => Some(&e.kind),
        TypeKind::Ref { inner, .. } => match &inner.kind {
            TypeKind::Slice(e) | TypeKind::Vec(e) => Some(&e.kind),
            _ => None,
        },
        _ => None,
    }
}

/// The element type of a `Vec<T>`, `&Vec<T>` or `&mut Vec<T>`.
fn vec_elem(t: &TypeKind) -> Option<&TypeKind> {
    match t {
        TypeKind::Vec(e) => Some(&e.kind),
        TypeKind::Ref { inner, .. } => match &inner.kind {
            TypeKind::Vec(e) => Some(&e.kind),
            _ => None,
        },
        _ => None,
    }
}
fn mk(kind: TypeKind) -> Box<Type> {
    Box::new(Type {
        kind,
        span: Span::default(),
    })
}

/// The built-ins as the queries show them, by path: path, kind, declaration (a parameter has no name) and effects. The language's own types are written out, each with its functions.
pub fn builtin_rows() -> Vec<(String, &'static str, String, String)> {
    let list = |ts: &[TypeKind]| ts.iter().map(ty_str).collect::<Vec<_>>().join(", ");
    let last = |p: &str| p.rsplit("::").next().unwrap_or(p).to_string();
    let mut rows = Vec::new();
    for (path, params, ret, effect) in system_builtins() {
        let text = format!("fn {}({}) -> {}", last(path), list(&params), ty_str(&ret));
        rows.push((path.to_string(), "fn", text, effect.text()));
    }
    for (path, t) in system_types() {
        let (kind, parts): (_, Vec<String>) = match &t.kind {
            // Its fields are the runtime's (E0436).
            _ if path == CHILD => ("struct", Vec::new()),
            AdtKind::Struct(fs) => {
                let field = |(n, t): &(String, TypeKind)| format!("{n}: {}", ty_str(t));
                ("struct", fs.iter().map(field).collect())
            }
            AdtKind::Enum(vs) => ("enum", vs.iter().map(|v| v.0.clone()).collect()),
        };
        let text = match parts.join(", ") {
            none if none.is_empty() => format!("{kind} {}", last(&path)),
            all => format!("{kind} {} {{ {all} }}", last(&path)),
        };
        rows.push((path, kind, text, String::new()));
    }
    for t in [
        "enum Option<T> { None, Some(T) }, opened with `match o { None => .., Some(v) => .. }`",
        "enum Result<T, E> { Ok(T), Err(E) }, opened with `match r { Ok(v) => .., Err(e) => .. }`",
        "struct Box<T>, whose value is `*b` | fn new(T) -> Box<T> !alloc",
        "struct Vec<T>, whose elements are `v[i]` | fn new() -> Vec<T> !alloc | fn with_capacity(usize) -> Vec<T> !alloc | fn len(&self) -> usize | fn push(&mut self, T) -> () !alloc | fn pop(&mut self) -> Option<T> | fn truncate(&mut self, usize) -> () | fn clone(&self) -> Vec<T> !alloc | fn as_slice(&self) -> &[T] | fn as_mut_slice(&mut self) -> &mut [T] | fn extend_from_slice(&mut self, &[T]) -> () !alloc | fn extend_from_within(&mut self, lo..hi) -> () !alloc | fn resize(&mut self, usize, T) -> () !alloc | fn copy_within(&mut self, lo..hi, usize) -> ()",
        "struct String, which is UTF-8 | fn new() -> String !alloc | fn with_capacity(usize) -> String !alloc | fn from(&str) -> String !alloc | fn from_utf8(Vec<u8>) -> Result<String, Vec<u8>> | fn push(&mut self, char) -> () !alloc | fn push_str(&mut self, &str) -> () !alloc | fn len(&self) -> usize | fn is_char_boundary(&self, usize) -> bool | fn clone(&self) -> String !alloc | fn as_str(&self) -> &str | fn as_bytes(&self) -> &[u8]",
        "primitive str, a part of which is `&s[lo..hi]` | fn len(&self) -> usize | fn is_char_boundary(&self, usize) -> bool | fn as_bytes(&self) -> &[u8]",
        "primitive slice, whose elements are `s[i]` and a part of which is `&s[lo..hi]` | fn len(&self) -> usize | fn copy_within(&mut self, lo..hi, usize) -> ()",
        "primitive char | fn from_u32(u32) -> Option<char> | fn len_utf8(self) -> usize",
        "primitive f64 | fn from(i32) -> f64 | fn sqrt(self) -> f64 | fn abs(self) -> f64 | fn min(self, f64) -> f64 | fn max(self, f64) -> f64 | fn is_nan(self) -> bool | fn is_finite(self) -> bool",
        "primitive integer, `I` below | fn wrapping_add(self, I) -> I | fn wrapping_sub(self, I) -> I | fn wrapping_mul(self, I) -> I | fn saturating_add(self, I) -> I | fn saturating_sub(self, I) -> I | fn saturating_mul(self, I) -> I | fn checked_add(self, I) -> Option<I> | fn checked_sub(self, I) -> Option<I> | fn checked_mul(self, I) -> Option<I> | fn checked_div(self, I) -> Option<I> | fn checked_rem(self, I) -> Option<I> | fn rotate_left(self, u32) -> I | fn rotate_right(self, u32) -> I | fn wrapping_shl(self, u32) -> I | fn wrapping_shr(self, u32) -> I | fn checked_shl(self, u32) -> Option<I> | fn checked_shr(self, u32) -> Option<I> | fn count_ones(self) -> u32 | fn count_zeros(self) -> u32 | fn leading_zeros(self) -> u32 | fn trailing_zeros(self) -> u32 | fn leading_ones(self) -> u32 | fn trailing_ones(self) -> u32 | fn is_power_of_two(self) -> bool | fn swap_bytes(self) -> I | fn reverse_bits(self) -> I | fn to_be_bytes(self) -> [u8 | fn N] | fn to_le_bytes(self) -> [u8 | fn N] | fn from_be_bytes([u8 | fn N]) -> I | fn from_le_bytes([u8 | fn N]) -> I | fn try_from(J) -> I, used as `I::try_from(x).ok()`",
    ] {
        for (i, f) in t.split(" | ").enumerate() {
            let (text, effect) = f.split_once(" !").unwrap_or((f, "pure"));
            let word = |s: &'static str, n| s.split([' ', '(', '<', ',']).nth(n).unwrap_or(s);
            let under = [String::new(), format!("{}::", word(t, 1))][i.min(1)].clone();
            rows.push((under + word(f, 1), word(f, 0), text.into(), effect.into()));
        }
    }
    rows.sort();
    rows
}

/// The built-ins: path, parameters, result and effects. First the printing
/// ones, then the system interface (ADR-0091 §2): a closed list under Rust's
/// paths, implemented by the IR runtime.
fn system_builtins() -> Vec<(&'static str, Vec<TypeKind>, TypeKind, Effects)> {
    let bytes = TypeKind::Ref {
        mutable: false,
        inner: mk(TypeKind::Slice(mk(TypeKind::Int(IntTy::U8)))),
    };
    let int = TypeKind::Int;
    vec![
        (
            "print_i64",
            vec![int(IntTy::I64)],
            TypeKind::Unit,
            Effects::IO,
        ),
        (
            "print_u64",
            vec![int(IntTy::U64)],
            TypeKind::Unit,
            Effects::IO,
        ),
        ("print_bytes", vec![bytes], TypeKind::Unit, Effects::IO),
        // `print_str(s)` (ADR-0050 §2): the bytes of `s`, as `print_bytes`.
        (
            "print_str",
            vec![text::str_ref()],
            TypeKind::Unit,
            Effects::IO,
        ),
        // `print_f64(x, decimals)` (ADR-0061 §6): Rust's
        // `println!("{:.N}", x)`, `decimals <= 65535` (Rust panics above).
        (
            "print_f64",
            vec![TypeKind::F64, int(IntTy::U32)],
            TypeKind::Unit,
            Effects::IO,
        ),
        // `std::process::exit(code)`: ends the process with `code` (the low
        // byte is what a parent sees, as in Rust); no destructor runs.
        (
            "std::process::exit",
            vec![TypeKind::Int(IntTy::I32)],
            TypeKind::Never,
            Effects::IO,
        ),
        // `eprint_str(s)`: the bytes of `s` on standard error, unbuffered
        // (Rust's `eprint!("{s}")`).
        (
            "eprint_str",
            vec![text::str_ref()],
            TypeKind::Unit,
            Effects::IO,
        ),
        // `std::env::args()`: the command-line arguments, the program's
        // name first (Rust's `env::args().collect()`; an argument that is
        // not UTF-8 ends the process as Rust's panic would, code 101).
        (
            "std::env::args",
            Vec::new(),
            TypeKind::Vec(mk(TypeKind::String)),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        // `std::io::read_line(buf)`: the next line of standard input, its
        // `\n` included, appended to `buf`; `Ok(0)` at the end. Input that
        // is not UTF-8 leaves `buf` as it was (Rust's `Stdin::read_line`).
        (
            "std::io::read_line",
            vec![TypeKind::Ref {
                mutable: true,
                inner: mk(TypeKind::String),
            }],
            io_result(TypeKind::Int(IntTy::Usize)),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        // `std::io::read_to_end(buf)`: the rest of standard input appended
        // to `buf` (Rust's `Stdin::read_to_end`).
        (
            "std::io::read_to_end",
            vec![TypeKind::Ref {
                mutable: true,
                inner: mk(TypeKind::Vec(mk(TypeKind::Int(IntTy::U8)))),
            }],
            io_result(TypeKind::Int(IntTy::Usize)),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        // `std::io::read(buf, max)`: at most `max` bytes of what has come,
        // appended to `buf`; waits only when nothing has; `Ok(0)` at the end
        // (Rust's `Stdin::read`, ADR-0209).
        (
            "std::io::read",
            vec![
                TypeKind::Ref {
                    mutable: true,
                    inner: mk(TypeKind::Vec(mk(TypeKind::Int(IntTy::U8)))),
                },
                TypeKind::Int(IntTy::Usize),
            ],
            io_result(TypeKind::Int(IntTy::Usize)),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        // `std::io::flush()`: what was printed goes out now.
        ("std::io::flush", Vec::new(), TypeKind::Unit, Effects::IO),
        // Slice (b), files: `std::fs::read(path)` the bytes of a file,
        // `read_to_string(path)` its text (an error if it is not UTF-8),
        // `write(path, data)` creates or truncates it and writes `data`.
        (
            "std::fs::read",
            vec![text::str_ref()],
            io_result(TypeKind::Vec(mk(TypeKind::Int(IntTy::U8)))),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::fs::read_to_string",
            vec![text::str_ref()],
            io_result(TypeKind::String),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::fs::write",
            vec![
                text::str_ref(),
                TypeKind::Ref {
                    mutable: false,
                    inner: mk(TypeKind::Slice(mk(TypeKind::Int(IntTy::U8)))),
                },
            ],
            io_result(TypeKind::Unit),
            // An error's message is a new `String`.
            Effects::ALLOC.union(Effects::IO),
        ),
        // Slice (c), directories: `rename(from, to)`, `remove_file(path)`,
        // `remove_dir(path)`, `create_dir_all(path)` and `read_dir(path)` (the entries' names,
        // sorted by their bytes, not an iterator: ADR-0091 §2, §6).
        (
            "std::fs::rename",
            vec![text::str_ref(), text::str_ref()],
            io_result(TypeKind::Unit),
            Effects::ALLOC.union(Effects::IO),
        ),
        (
            "std::fs::remove_file",
            vec![text::str_ref()],
            io_result(TypeKind::Unit),
            Effects::ALLOC.union(Effects::IO),
        ),
        (
            "std::fs::remove_dir",
            vec![text::str_ref()],
            io_result(TypeKind::Unit),
            Effects::ALLOC.union(Effects::IO),
        ),
        (
            "std::fs::create_dir_all",
            vec![text::str_ref()],
            io_result(TypeKind::Unit),
            Effects::ALLOC.union(Effects::IO),
        ),
        (
            "std::fs::read_dir",
            vec![text::str_ref()],
            io_result(TypeKind::Vec(mk(TypeKind::String))),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        // `metadata(path)` follows a symbolic link (`stat`),
        // `symlink_metadata(path)` does not (`lstat`); `write_new(path,
        // data)` writes a file that must not exist yet (Rust's
        // `File::create_new(path)?.write_all(data)`: a planted link is not
        // followed).
        (
            "std::fs::metadata",
            vec![text::str_ref()],
            io_result(metadata_ty()),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::fs::symlink_metadata",
            vec![text::str_ref()],
            io_result(metadata_ty()),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::fs::write_new",
            vec![
                text::str_ref(),
                TypeKind::Ref {
                    mutable: false,
                    inner: mk(TypeKind::Slice(mk(TypeKind::Int(IntTy::U8)))),
                },
            ],
            io_result(TypeKind::Unit),
            Effects::ALLOC.union(Effects::IO),
        ),
        // Slice (d): `std::env::var(name)` the variable's value, `None`
        // when it is not set or not UTF-8 (Rust's `env::var` gives a
        // `Result`); `std::time::monotonic_ms()` a monotonic clock in
        // milliseconds from an arbitrary start (Rust's `Instant`).
        (
            "std::env::var",
            vec![text::str_ref()],
            TypeKind::Named {
                path: vec!["Option".into()],
                args: vec![Type {
                    kind: TypeKind::String,
                    span: Span::default(),
                }],
            },
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::time::monotonic_ms",
            Vec::new(),
            TypeKind::Int(IntTy::U64),
            Effects::IO.union(Effects::NONDET),
        ),
        // Slice (e): `std::process::run(prog, args, input)` runs `prog`
        // with `args` (looked up in `PATH`), gives it `input` and waits:
        // its status and what it wrote (Rust's `Command::output` with the
        // input written to its standard input).
        (
            "std::process::run",
            vec![
                text::str_ref(),
                TypeKind::Ref {
                    mutable: false,
                    inner: mk(TypeKind::Slice(mk(TypeKind::String))),
                },
                TypeKind::Ref {
                    mutable: false,
                    inner: mk(TypeKind::Slice(mk(TypeKind::Int(IntTy::U8)))),
                },
            ],
            io_result(TypeKind::Named {
                path: vec!["std".into(), "process".into(), "Output".into()],
                args: Vec::new(),
            }),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        // The rest of slice (e): `std::process::spawn(prog, args, stderr)`
        // starts `prog` with pipes to its standard input and output (its
        // standard error is this process's, `Stdio::Inherit`, or discarded,
        // `Stdio::Null`), and the methods of the `Child` talk to
        // it: `write_all` writes and flushes, `read_line` reads one line
        // of its output as `std::io::read_line` does, `id` is its process
        // id and `wait` closes its input, waits and gives its status (the
        // exit code, or 128 + the signal). A `Child` dropped without
        // `wait` closes its pipes and is not waited for (Rust's `Drop`).
        (
            "std::process::spawn",
            vec![
                text::str_ref(),
                TypeKind::Ref {
                    mutable: false,
                    inner: mk(TypeKind::Slice(mk(TypeKind::String))),
                },
                TypeKind::Named {
                    path: vec!["std".into(), "process".into(), "Stdio".into()],
                    args: Vec::new(),
                },
            ],
            io_result(child_ty()),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::process::Child::write_all",
            vec![
                TypeKind::Ref {
                    mutable: true,
                    inner: mk(child_ty()),
                },
                TypeKind::Ref {
                    mutable: false,
                    inner: mk(TypeKind::Slice(mk(TypeKind::Int(IntTy::U8)))),
                },
            ],
            io_result(TypeKind::Unit),
            Effects::ALLOC.union(Effects::IO),
        ),
        (
            "std::process::Child::read_line",
            vec![
                TypeKind::Ref {
                    mutable: true,
                    inner: mk(child_ty()),
                },
                TypeKind::Ref {
                    mutable: true,
                    inner: mk(TypeKind::String),
                },
            ],
            io_result(TypeKind::Int(IntTy::Usize)),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
        (
            "std::process::Child::id",
            vec![TypeKind::Ref {
                mutable: false,
                inner: mk(child_ty()),
            }],
            TypeKind::Int(IntTy::U32),
            Effects::IO.union(Effects::NONDET),
        ),
        (
            "std::process::Child::wait",
            vec![child_ty()],
            io_result(TypeKind::Int(IntTy::I32)),
            Effects::ALLOC.union(Effects::IO).union(Effects::NONDET),
        ),
    ]
}

/// `Result<T, std::io::Error>`.
fn io_result(t: TypeKind) -> TypeKind {
    TypeKind::Named {
        path: vec!["Result".into()],
        args: vec![
            Type {
                kind: t,
                span: Span::default(),
            },
            Type {
                kind: io_error(),
                span: Span::default(),
            },
        ],
    }
}

/// `std::io::Error` (ADR-0091 §2): a struct, where Rust has a type with
/// methods (open question 1, decided with 2M).
pub fn io_error() -> TypeKind {
    TypeKind::Named {
        path: vec!["std".into(), "io".into(), "Error".into()],
        args: Vec::new(),
    }
}

/// The system types (ADR-0091 §2): `std::io::Error { code, message }` and
/// `std::process::Output { status, stdout, stderr }` (`status` the exit
/// code, or 128 + the signal that ended the process).
/// `code` is the OS error number (`errno`), 0 for an error that has none
/// (invalid UTF-8); `message` is what Rust's `Display` writes for it
/// (`strerror` and ` (os error N)`, or Rust's own text).
fn system_types() -> BTreeMap<String, Adt> {
    let path = "std::io::Error".to_string();
    let adt = Adt {
        path: path.clone(),
        generics: Vec::new(),
        kind: AdtKind::Struct(vec![
            ("code".into(), TypeKind::Int(IntTy::I32)),
            ("message".into(), TypeKind::String),
        ]),
        span: Span::default(),
        inv: None,
    };
    let out = "std::process::Output".to_string();
    let output = Adt {
        path: out.clone(),
        generics: Vec::new(),
        kind: AdtKind::Struct(vec![
            ("status".into(), TypeKind::Int(IntTy::I32)),
            ("stdout".into(), TypeKind::Vec(mk(TypeKind::Int(IntTy::U8)))),
            ("stderr".into(), TypeKind::Vec(mk(TypeKind::Int(IntTy::U8)))),
        ]),
        span: Span::default(),
        inv: None,
    };
    // `std::process::Child`: the process id and the two ends of its pipes
    // (`FILE` pointers of the runtime). The checker keeps them out of reach
    // (E0436).
    let child = Adt {
        path: CHILD.into(),
        generics: Vec::new(),
        kind: AdtKind::Struct(vec![
            ("pid".into(), TypeKind::Int(IntTy::I32)),
            ("stdin".into(), TypeKind::Int(IntTy::U64)),
            ("stdout".into(), TypeKind::Int(IntTy::U64)),
        ]),
        span: Span::default(),
        inv: None,
    };
    // `std::fs::Metadata`: what `metadata` and `symlink_metadata` tell of
    // a path, as fields where Rust has methods (as `io::Error`, ADR-0091
    // §2): `is_dir`, `is_file`, `is_symlink`, `len`.
    let meta = Adt {
        path: "std::fs::Metadata".into(),
        generics: Vec::new(),
        kind: AdtKind::Struct(vec![
            ("is_dir".into(), TypeKind::Bool),
            ("is_file".into(), TypeKind::Bool),
            ("is_symlink".into(), TypeKind::Bool),
            ("len".into(), TypeKind::Int(IntTy::U64)),
        ]),
        span: Span::default(),
        inv: None,
    };
    // `std::process::Stdio`: where a child's standard error goes, Rust's
    // `Stdio::inherit()` and `Stdio::null()`.
    let stdio = Adt {
        path: "std::process::Stdio".into(),
        generics: Vec::new(),
        kind: AdtKind::Enum(vec![
            ("Inherit".into(), Vec::new()),
            ("Null".into(), Vec::new()),
        ]),
        span: Span::default(),
        inv: None,
    };
    BTreeMap::from([
        (path, adt),
        (out, output),
        (CHILD.into(), child),
        ("std::fs::Metadata".into(), meta),
        ("std::process::Stdio".into(), stdio),
    ])
}

/// `std::fs::Metadata`, as a type.
pub fn metadata_ty() -> TypeKind {
    TypeKind::Named {
        path: vec!["std".into(), "fs".into(), "Metadata".into()],
        args: Vec::new(),
    }
}

/// The path of the child process type (ADR-0091 §2).
pub const CHILD: &str = "std::process::Child";

/// `std::process::Child`, as a type.
pub fn child_ty() -> TypeKind {
    TypeKind::Named {
        path: CHILD.split("::").map(String::from).collect(),
        args: Vec::new(),
    }
}

/// Whether `t` is a `std::process::Child` (or a reference to one).
pub fn is_child(t: &TypeKind) -> bool {
    let v = match t {
        TypeKind::Ref { inner, .. } => &inner.kind,
        t => t,
    };
    *v == child_ty()
}

/// The help of E0402 for an array inside an array element.
const ARRAY_ELEMENT_HELP: &str = "an array element is a scalar, a struct or enum, a `Box` or a fixed-size array; for growable elements use `Vec<Vec<T>>`";

/// The message of E0402 for a value or a written type that is no array
/// element: one wording for both.
fn array_elem_message(found: &TypeKind) -> String {
    format!(
        "array elements are scalars, structs, enums, `Box`es or arrays, found `{}`",
        ty_str(found)
    )
}

/// Whether `e` may be the element of a fixed-size array: a scalar, a struct or enum, a `Box`, or such an array again; not
/// a `Vec` or a `String`. The one rule of written array types and of the
/// values in `[a, b]` and `[v; N]`, so it reads a type as written and as
/// resolved.
fn array_elem_ok(e: &TypeKind) -> bool {
    match e {
        TypeKind::Named { path, .. } => {
            !(path.len() == 1 && (path[0] == "Vec" || path[0] == "String"))
        }
        TypeKind::Array(inner, _) => array_elem_ok(&inner.kind),
        TypeKind::Box(_) | TypeKind::Param(_) => true,
        // A reported type, and a value that never arrives (`[return 1]`).
        TypeKind::Error | TypeKind::Never => true,
        t => is_scalar(t),
    }
}

impl<'a> Checker<'a> {
    pub fn new(diags: &'a mut Diags) -> Self {
        let sig = |(path, params, ret, effect): (&str, _, _, _)| FnSig {
            path: path.into(),
            kind: FnKind::Exec,
            params,
            ret,
            effect,
            vacuous: false,
            builtin: true,
            // The `Child`'s methods are the functions of an `impl` of the
            // system type (ADR-0051: `c.wait()`).
            in_impl: path.starts_with("std::process::Child::"),
            trait_of: None,
            default: false,
            span: Span::default(),
            generics: Vec::new(),
            impl_generics: 0,
        };
        let fns = system_builtins().into_iter().map(|b| (b.0.into(), sig(b)));
        let fns = fns.collect();
        Checker {
            diags,
            fns,
            adts: system_types(),
            imports: BTreeMap::new(),
            calls: BTreeMap::new(),
            owners: BTreeMap::new(),
            result_names: (BTreeMap::new(), BTreeMap::new()),
            in_contract: false,
            types: BTreeMap::new(),
            open_lets: Vec::new(),
            consts: BTreeMap::new(),
            const_uses: BTreeMap::new(),
            const_reads: BTreeMap::new(),
            spec_widen: false,
            typed_uses: Vec::new(),
            spec_at: BTreeSet::new(),
            recursive: BTreeMap::new(),
            trigger_fns: BTreeSet::new(),
            locals: BTreeMap::new(),
            moves: BTreeMap::new(),
            targs: BTreeMap::new(),
            traits: BTreeMap::new(),
            trait_impls: Vec::new(),
            rejected_impls: Vec::new(),
            overlapping_impls: Vec::new(),
            self_head: None,
            tparams: Vec::new(),
            elem_params: BTreeSet::new(),
            gcalls: Vec::new(),
            owned_ready: false,
            effect_needs: BTreeMap::new(),
            external: BTreeSet::new(),
            methods: BTreeMap::new(),
        }
    }

    /// Hands the tables the proof gate needs to the verifier.
    pub fn into_tables(self) -> crate::verify::Tables {
        let may_untrusted = self.may_untrusted();
        let text = self
            .types
            .iter()
            .filter(|(_, t)| is_text(t))
            .map(|(k, _)| *k)
            .collect();
        let text_sigs = self
            .fns
            .iter()
            .map(|(p, s)| {
                (
                    p.clone(),
                    (
                        s.params.iter().map(is_text).collect::<Vec<bool>>(),
                        is_text(&s.ret),
                    ),
                )
            })
            .filter(|(_, (ps, r))| *r || ps.iter().any(|x| *x))
            .collect();
        crate::verify::Tables {
            text,
            text_sigs,
            fns: self.fns,
            types: self.types,
            recursive: self.recursive,
            trigger_fns: self.trigger_fns,
            adts: self.adts,
            locals: self.locals,
            moves: self.moves,
            targs: self.targs,
            trait_impls: self.trait_impls,
            insts: BTreeMap::new(),
            inst_types: Vec::new(),
            may_untrusted,
            external: self.external.clone(),
            calls: self.calls.clone(),
            owners: self.owners,
            result_names: self.result_names.clone(),
            context: BTreeMap::new(),
            effect_needs: self.effect_needs,
            consts: self.consts,
            const_reads: self.const_reads,
            names: BTreeMap::new(),
            passes: Vec::new(),
            at: BTreeMap::new(),
            const_types: BTreeMap::new(),
        }
    }

    /// `Tables::may_untrusted`: the definitions with an escape (own effect
    /// `panic`, ADR-0029), closed over callers and over trait methods with
    /// such an `impl` function.
    fn may_untrusted(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self
            .effect_needs
            .iter()
            .filter(|(_, (own, _))| own.contains(Effects::PANIC))
            .map(|(p, _)| p.clone())
            .collect();
        loop {
            let mut add = Vec::new();
            for (f, callees) in &self.calls {
                if !out.contains(f) && callees.iter().any(|c| out.contains(c)) {
                    add.push(f.clone());
                }
            }
            for p in &out {
                // `<T as unit::Trait>::m` makes `unit::Trait::m` untrusted.
                add.extend(trait_decl(p).filter(|decl| !out.contains(decl)));
                // The proof of a closure written there starts in its own.
                let made = |s: &str| self.owners.get(s) == Some(p);
                let closures = self.fns.keys().filter(|f| {
                    crate::verify::closure_of(f).is_some_and(made) && !out.contains(*f)
                });
                add.extend(closures.cloned());
            }
            if add.is_empty() {
                break out;
            }
            out.extend(add);
        }
    }

    fn err(&mut self, code: &'static str, span: Span, msg: impl Into<String>) {
        self.diags.push(Diag::new(code, span, msg));
    }

    pub fn check_program(&mut self, p: &Program) {
        self.collect(p);
        // Pass 2: check bodies.
        for m in &p.mods {
            self.check_mod(m, "");
        }
        self.check_recursion(p);
        self.check_main(p);
    }

    /// Pass 1 of `check_program`: every declaration read, no body checked.
    fn collect(&mut self, p: &Program) {
        self.elem_params = elem_params(p);
        // Pass 1: collect signatures.
        let mut seen = BTreeMap::new();
        for m in &p.mods {
            if let Some(prev) = seen.insert(m.name.name.clone(), m.name.span) {
                let _ = prev;
                self.err(
                    "E0302",
                    m.name.span,
                    format!("unit `{}` is defined more than once", m.name.name),
                );
            }
        }
        // Trait names, then types: bounds, signatures and fields may name
        // any unit's traits and types.
        for m in &p.mods {
            self.collect_trait_names(m, "");
        }
        for m in &p.mods {
            self.collect_types(m, "");
        }
        // Which types implement which traits, before any bound is checked.
        for m in &p.mods {
            self.collect_impl_heads(m, "");
        }
        for m in &p.mods {
            self.resolve_types(m, "");
        }
        self.owned_ready = true;
        for m in &p.mods {
            self.check_owned_fields(m, "");
        }
        self.check_type_cycles();
        for m in &p.mods {
            self.collect_trait_sigs(m, "");
        }
        for m in &p.mods {
            self.collect_mod(m, "");
        }
        for m in &p.mods {
            self.check_invariants(m, "");
        }
    }

    /// Registers the unit's trait names (ADR-0046 §1; their methods come
    /// after the types).
    fn collect_trait_names(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.collect_trait_names(sub, &format!("{mp}::"));
        }
        for t in &m.traits {
            if matches!(t.name.name.as_str(), "Copy" | "Eq" | "Ord") {
                self.diags.push(
                    Diag::new(
                        "E0309",
                        t.name.span,
                        format!("`{}` is a built-in trait (ADR-0046 §1)", t.name.name),
                    )
                    .fix("choose another name", None),
                );
            }
            for a in &t.attrs {
                if a.name.name == "summary" {
                    self.check_summary(a, &t.attrs);
                    continue;
                }
                self.diags.push(
                    Diag::new(
                        "E0605",
                        a.span,
                        format!("unknown attribute `{}` on a trait", a.name.name),
                    )
                    .fix("traits take `#[summary(\"..\")]`", Some(String::new())),
                );
            }
            let path = format!("{mp}::{}", t.name.name);
            // A second declaration is reported by `collect_mod`.
            self.traits.entry(path.clone()).or_insert(TraitInfo {
                path,
                methods: Vec::new(),
                span: t.name.span,
            });
        }
    }

    /// The implementing types of the unit's `impl Trait for T` blocks
    /// (ADR-0046 §2): no blanket impl (E0235), every impl parameter in the
    /// type, the impl in the unit of the trait or of the type (E0312), no
    /// two impls of a trait for types that can be the same (E0311,
    /// conservatively: a type parameter matches anything).
    fn collect_impl_heads(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.collect_impl_heads(sub, &format!("{mp}::"));
        }
        for i in &m.trait_impls {
            let name = Self::path_text(&i.trait_path);
            let tspan = i.trait_path[0]
                .span
                .to(i.trait_path[i.trait_path.len() - 1].span);
            let Some(tr) = self.trait_path(&i.trait_path, &mp) else {
                let help = if self.type_path(&i.trait_path, &mp).is_some() {
                    format!("`{name}` is a type; its own functions go in `impl {name} {{ .. }}`")
                } else {
                    "a trait of another unit is named by full path, e.g. `unit::Shape`".into()
                };
                let d = self.unknown_trait(&name, tspan, &mp, help);
                self.diags.push(d);
                continue;
            };
            let gens = self.tparams_of(&i.generics, true, &mp);
            self.tparams = gens.clone();
            let head = self.canon(&i.self_ty, &mp, true);
            self.tparams.clear();
            let span = i.self_ty.span;
            if head == TypeKind::Error {
                continue;
            }
            let info = TraitImplInfo {
                trait_path: tr.clone(),
                generics: gens.clone(),
                name: ty_str(&head),
                head: head.clone(),
                unit: mp.clone(),
                span: i.span,
            };
            if let TypeKind::Param(n) = &head {
                self.diags.push(
                    Diag::new(
                        "E0235",
                        span,
                        format!(
                            "`impl<{n}> {name} for {n}` implements `{name}` for every type (a blanket impl)"
                        ),
                    )
                    .fix(
                        format!("implement it for each type: `impl {name} for Point {{ .. }}`, or bound a type parameter `T: {name}` where it is used"),
                        None,
                    ),
                );
                self.rejected_impls.push(info);
                continue;
            }
            let own = TParam {
                name: "Self".into(),
                bounds: Vec::new(),
            };
            if !self.targ_ok(&head, &own, &tr, span, true) {
                continue;
            }
            if let Some((g, p)) = i
                .generics
                .iter()
                .zip(&gens)
                .find(|(_, p)| !mentions_param(&head, &p.name))
            {
                self.diags.push(
                    Diag::new(
                        "E0420",
                        g.span,
                        format!(
                            "type parameter `{}` of the impl does not appear in `{}`",
                            p.name,
                            ty_str_in(&head, &mp)
                        ),
                    )
                    .fix("remove it, or use it in the implemented type", None),
                );
                self.rejected_impls.push(info);
                continue;
            }
            // One way to write an impl (as the inherent `impl<A, B> T<A, B>`):
            // the parameters are declared in the order the type names them.
            let mut seen = Vec::new();
            params_in(&head, &mut seen);
            if !seen.iter().eq(gens.iter().map(|p| &p.name)) {
                self.diags.push(
                    Diag::new(
                        "E0420",
                        span,
                        format!(
                            "the `impl` for `{}` takes its type parameters in order",
                            ty_str_in(&head, &mp)
                        ),
                    )
                    .fix(
                        format!(
                            "declare them in the order the type names them: `{}`",
                            seen.join("`, `")
                        ),
                        None,
                    ),
                );
                self.rejected_impls.push(info);
                continue;
            }
            let trait_unit = tr.rsplit_once("::").map_or("", |x| x.0).to_string();
            let type_unit = match &head {
                TypeKind::Named { path, .. } if self.adts.contains_key(&path.join("::")) => {
                    Some(path[..path.len() - 1].join("::"))
                }
                _ => None,
            };
            let ty = ty_str_in(&head, &mp);
            if mp != trait_unit && type_unit.as_deref() != Some(mp.as_str()) {
                let help = match &type_unit {
                    Some(u) if *u != trait_unit => {
                        format!("move it to unit `{trait_unit}` or unit `{u}`")
                    }
                    _ => format!("move it to unit `{trait_unit}`"),
                };
                self.diags.push(
                    Diag::new(
                        "E0312",
                        span,
                        format!(
                            "`impl {name} for {ty}` is in neither the unit of the trait nor the unit of the type"
                        ),
                    )
                    .fix(help, None),
                );
                self.rejected_impls.push(info);
                continue;
            }
            if let Some(prev) = self
                .trait_impls
                .iter()
                .find(|p| p.trait_path == tr && overlaps(&lower(&p.head), &lower(&head)))
            {
                let prev_ty = ty_str_in(&prev.head, &mp);
                self.diags.push(
                    Diag::new(
                        "E0311",
                        span,
                        format!("`impl {name} for {ty}` overlaps `impl {name} for {prev_ty}`"),
                    )
                    .fix(
                        "a trait has one impl for a type: remove one of them, or make their types differ",
                        None,
                    ),
                );
                self.overlapping_impls.push(info.span);
                self.rejected_impls.push(info);
                continue;
            }
            self.trait_impls.push(info);
        }
    }

    /// The method signatures of the unit's traits (ADR-0046 §2): generic in
    /// `Self` (bounded by the trait), then their own parameters. Their
    /// contracts and default bodies are checked with the other bodies
    /// (`check_fn`); a `decreases` is E0207.
    fn collect_trait_sigs(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.collect_trait_sigs(sub, &format!("{mp}::"));
        }
        for t in &m.traits {
            let path = format!("{mp}::{}", t.name.name);
            if self.traits.get(&path).is_none_or(|x| x.span != t.name.span) {
                continue;
            }
            let selfp = TParam {
                name: "Self".into(),
                bounds: vec![path.clone()],
            };
            let mut names: Vec<String> = Vec::new();
            for tf in &t.fns {
                let f = &tf.f;
                if names.contains(&f.name.name) {
                    self.err(
                        "E0302",
                        f.name.span,
                        format!(
                            "`{}` is defined more than once in trait `{}`",
                            f.name.name, t.name.name
                        ),
                    );
                    continue;
                }
                names.push(f.name.name.clone());
                // A call through a bound carries no measure (ADR-0046 §4):
                // recursion through it is rejected (`trait_cycles`).
                if let Some(d) = &f.decreases {
                    self.diags.push(
                        Diag::new(
                            "E0207",
                            d.span,
                            "a trait method takes no `decreases`: recursion through a bound is not supported",
                        )
                        .fix("remove it; an impl's function may recurse on its own type with its own `decreases`", None),
                    );
                }
                let own = self.tparams_of(&f.generics, false, &mp);
                self.tparams = vec![selfp.clone()];
                self.tparams.extend(own);
                self.receiver_rule(f, Some("Self"), &mp);
                self.tparams.clear();
                self.collect_fn(
                    f,
                    format!("{path}::{}", f.name.name),
                    &mp,
                    false,
                    std::slice::from_ref(&selfp),
                );
                if let Some(sig) = self.fns.get_mut(&format!("{path}::{}", f.name.name)) {
                    sig.trait_of = Some(path.clone());
                    sig.default = tf.has_body;
                }
            }
            if let Some(x) = self.traits.get_mut(&path) {
                x.methods = names;
            }
        }
    }

    /// The functions of an `impl Trait for T` block against the trait's
    /// methods (ADR-0046 §2): each one defined (E0315), with the trait's
    /// signature for `Self = T` (E0316). That its contract refines the
    /// trait's (E0817) is a proof obligation (`verify`).
    fn conform(&mut self, info: &TraitImplInfo, ti: &TraitImpl, mp: &str) {
        let tr = &info.trait_path;
        let name = Self::path_text(&ti.trait_path);
        let head = ty_str_in(&info.head, mp);
        let methods = self.traits[tr].methods.clone();
        let missing: Vec<&str> = methods
            .iter()
            .filter(|m| !ti.fns.iter().any(|f| f.name.name == **m))
            .filter(|m| {
                !self
                    .fns
                    .get(&format!("{tr}::{m}"))
                    .is_some_and(|s| s.default)
            })
            .map(|m| m.as_str())
            .collect();
        if !missing.is_empty() {
            self.diags.push(
                Diag::new(
                    "E0315",
                    ti.self_ty.span,
                    format!(
                        "`impl {name} for {head}` does not define `{}`",
                        missing.join("`, `")
                    ),
                )
                .fix(
                    "define every method of the trait, with the trait's signature for `Self`",
                    None,
                ),
            );
        }
        for f in &ti.fns {
            if !methods.contains(&f.name.name) {
                self.diags.push(
                    Diag::new(
                        "E0315",
                        f.name.span,
                        format!("`{}` is not a method of `{name}`", f.name.name),
                    )
                    .fix(
                        format!("remove it, or declare it in `{name}`; a function of the type alone goes in `impl {head} {{ .. }}`"),
                        None,
                    ),
                );
                continue;
            }
            let Some(tsig) = self.fns.get(&format!("{tr}::{}", f.name.name)).cloned() else {
                continue;
            };
            let Some(isig) = self.fns.get(&info.fn_path(&f.name.name)).cloned() else {
                continue;
            };
            let town = &tsig.generics[tsig.impl_generics..];
            let iown = &isig.generics[isig.impl_generics..];
            let mut m = BTreeMap::from([("Self".to_string(), info.head.clone())]);
            for (a, b) in town.iter().zip(iown) {
                m.insert(a.name.clone(), TypeKind::Param(b.name.clone()));
            }
            let want: Vec<TypeKind> = tsig.params.iter().map(|t| subst(t, &m)).collect();
            let want_ret = subst(&tsig.ret, &m);
            let same_bounds = town.len() == iown.len()
                && town.iter().zip(iown).all(|(a, b)| {
                    // `elem` follows from each body's own `Vec`s.
                    let x: BTreeSet<&String> = a.bounds.iter().filter(|b| *b != ELEM).collect();
                    let y: BTreeSet<&String> = b.bounds.iter().filter(|b| *b != ELEM).collect();
                    x == y
                });
            let error = |t: &TypeKind| *t == TypeKind::Error;
            let known = !want.iter().chain(&isig.params).any(error)
                && !error(&want_ret)
                && !error(&isig.ret);
            if known
                && (tsig.kind != isig.kind
                    || !same_bounds
                    || want != isig.params
                    || want_ret != isig.ret)
            {
                let gs = if town.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<{}>",
                        town.iter()
                            .map(|g| format!("{}: {}", g.name, g.bounds.join(" + ")))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let kw = if tsig.kind == FnKind::Spec {
                    "spec fn"
                } else {
                    "fn"
                };
                let ps: Vec<String> = want
                    .iter()
                    .enumerate()
                    .map(|(k, t)| {
                        let n = match f.params.get(k) {
                            Some(p) if f.params.len() == want.len() => p.name.name.as_str(),
                            _ => "_",
                        };
                        format!("{n}: {}", ty_str_in(t, mp))
                    })
                    .collect();
                self.diags.push(
                    Diag::new(
                        "E0316",
                        f.name.span,
                        format!(
                            "`{}` does not match its declaration in `{name}`",
                            f.name.name
                        ),
                    )
                    .fix(
                        format!(
                            "for `Self = {head}` the signature is `{kw} {}{gs}({}) -> {}`",
                            f.name.name,
                            ps.join(", "),
                            ty_str_in(&want_ret, mp)
                        ),
                        None,
                    ),
                );
            }
            // An impl's function has no effect its trait method does not
            // declare: a bound call sees the trait's (ADR-0030 §3).
            if !tsig.effect.contains(isig.effect) {
                let extra = isig.effect.minus(tsig.effect);
                self.diags.push(
                    Diag::new(
                        "E0316",
                        f.name.span,
                        format!(
                            "`{}` has effect `{}`, but `{name}` declares `{}`",
                            f.name.name,
                            extra.text(),
                            tsig.effect.text()
                        ),
                    )
                    .fix(
                        format!(
                            "remove the effect from the function, or declare the trait method \
                             `#[effects({})]`",
                            tsig.effect.union(isig.effect).text()
                        ),
                        None,
                    ),
                );
            }
        }
    }

    /// Resolves each type's `#[invariant(p)]` (ADR-0060 §1, after every
    /// signature is known): `p` names a `spec fn` with the type's
    /// parameters (same bounds) taking `&T<..>` to `bool`, and its body is
    /// not the constant `true` (E0254). A second attribute is E0255
    /// (`collect_types`).
    fn check_invariants(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.check_invariants(sub, &format!("{mp}::"));
        }
        for t in &m.types {
            let Some(a) = t.attrs.iter().find(|a| a.name.name == "invariant") else {
                continue;
            };
            let path = format!("{mp}::{}", t.name.name);
            let Some(adt) = self.adts.get(&path).cloned() else {
                continue;
            };
            let gens: Vec<&str> = adt.generics.iter().map(|g| g.name.as_str()).collect();
            let applied = if gens.is_empty() {
                t.name.name.clone()
            } else {
                format!("{}<{}>", t.name.name, gens.join(", "))
            };
            let shape = |name: &str| {
                let g = if adt.generics.is_empty() {
                    String::new()
                } else {
                    let ps: Vec<String> = adt
                        .generics
                        .iter()
                        .map(|g| {
                            if g.bounds.is_empty() {
                                g.name.clone()
                            } else {
                                format!("{}: {}", g.name, g.bounds.join(" + "))
                            }
                        })
                        .collect();
                    format!("<{}>", ps.join(", "))
                };
                format!("declare `spec fn {name}{g}(x: &{applied}) -> bool {{ .. }}`")
            };
            let (name, span) = match a.args.as_slice() {
                [AttrArg::Ident(i)] => (i.name.clone(), i.span),
                _ => {
                    self.diags.push(
                        Diag::new(
                            "E0254",
                            a.span,
                            "`#[invariant(..)]` takes one predicate name",
                        )
                        .fix(format!("write `#[invariant(p)]` and {}", shape("p")), None),
                    );
                    continue;
                }
            };
            let target = uses_target(&name, &mp, &self.fns);
            let Some((full, sig)) = target
                .as_ref()
                .and_then(|p| self.fns.get(p).map(|s| (p.clone(), s.clone())))
                .filter(|(_, s)| s.kind == FnKind::Spec && s.trait_of.is_none())
            else {
                let what = if target.is_some() {
                    format!("`{name}` is not a spec function")
                } else {
                    format!("no spec function `{name}`")
                };
                self.diags.push(
                    Diag::new(
                        "E0254",
                        span,
                        format!("{what}: an invariant is a predicate of `{applied}`"),
                    )
                    .fix(shape(&name), None),
                );
                continue;
            };
            let want = TypeKind::Ref {
                mutable: false,
                inner: Box::new(Type {
                    kind: TypeKind::Named {
                        path: path.split("::").map(String::from).collect(),
                        args: sig
                            .generics
                            .iter()
                            .map(|g| Type {
                                kind: TypeKind::Param(g.name.clone()),
                                span: Span::default(),
                            })
                            .collect(),
                    },
                    span: Span::default(),
                }),
            };
            let bounds_ok = sig.generics.len() == adt.generics.len()
                && sig
                    .generics
                    .iter()
                    .zip(&adt.generics)
                    .all(|(p, g)| p.bounds.iter().all(|b| g.bounds.contains(b)));
            if !bounds_ok
                || sig.params.len() != 1
                || sig.params[0] != want
                || sig.ret != TypeKind::Bool
            {
                self.diags.push(
                    Diag::new(
                        "E0254",
                        span,
                        format!(
                            "`{name}` does not have the shape of an invariant of `{applied}`: one parameter `&{applied}` (with the type's parameters, in order) and result `bool`"
                        ),
                    )
                    .fix(shape(&name), None),
                );
                continue;
            }
            if sig.vacuous {
                self.diags.push(
                    Diag::new(
                        "E0254",
                        span,
                        format!("`{name}` is the constant `true`: the invariant states nothing"),
                    )
                    .fix(
                        "state the condition every value of the type keeps, or remove the attribute",
                        None,
                    ),
                );
                continue;
            }
            if let Some(adt) = self.adts.get_mut(&path) {
                adt.inv = Some(full);
            }
        }
    }

    /// Registers the unit's struct and enum names (their fields come next).
    fn collect_types(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.collect_types(sub, &format!("{mp}::"));
        }
        for t in &m.types {
            let path = format!("{mp}::{}", t.name.name);
            if self.adts.contains_key(&path) {
                continue; // reported as a duplicate name by `collect_mod`
            }
            let kind = match t.kind {
                TypeDefKind::Struct(_) => AdtKind::Struct(Vec::new()),
                TypeDefKind::Enum(_) => AdtKind::Enum(Vec::new()),
            };
            let generics = self.tparams_of(&t.generics, false, &mp);
            self.adts.insert(
                path.clone(),
                Adt {
                    path,
                    generics,
                    kind,
                    span: t.name.span,
                    inv: None,
                },
            );
            let mut invariants = 0;
            for a in &t.attrs {
                if a.name.name == "invariant" {
                    // Its predicate is resolved once every signature is
                    // known (`check_invariants`); one per type (ADR-0060 §1).
                    invariants += 1;
                    if invariants > 1 {
                        self.diags.push(
                            Diag::new(
                                "E0255",
                                a.span,
                                format!(
                                    "`{}` has more than one `#[invariant(..)]`",
                                    t.name.name
                                ),
                            )
                            .fix(
                                "state every condition in one predicate joined with `&&`, and keep one attribute",
                                None,
                            ),
                        );
                    }
                    continue;
                }
                if a.name.name == "summary" {
                    self.check_summary(a, &t.attrs);
                    continue;
                }
                let d = if a.name.name == "derive" {
                    // Rust habit: copying and specification `==` are built in.
                    Diag::new("E0220", a.span, "`#[derive(..)]` is not used").fix(
                        "remove it: data types copy by value and `==` is built in for specifications",
                        Some(String::new()),
                    )
                } else {
                    Diag::new(
                        "E0605",
                        a.span,
                        format!("unknown attribute `{}` on a type", a.name.name),
                    )
                    .fix("types take no attributes", Some(String::new()))
                };
                self.diags.push(d);
            }
        }
    }

    /// Resolves field and payload types and checks what a field may hold.
    fn resolve_types(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.resolve_types(sub, &format!("{mp}::"));
        }
        let mut done = BTreeSet::new();
        for t in &m.types {
            let path = format!("{mp}::{}", t.name.name);
            if !done.insert(path.clone()) {
                continue;
            }
            self.tparams = self.tparams_of(&t.generics, true, &mp);
            let kind = match &t.kind {
                TypeDefKind::Struct(fields) => {
                    if fields.is_empty() {
                        self.err("E0420", t.name.span, "a struct needs at least one field");
                    }
                    let mut seen = BTreeSet::new();
                    let mut out = Vec::new();
                    for f in fields {
                        if !seen.insert(f.name.name.clone()) {
                            self.err(
                                "E0302",
                                f.name.span,
                                format!(
                                    "field `{}` is defined more than once in `{path}`",
                                    f.name.name
                                ),
                            );
                        }
                        let ty = self.field_type(&f.ty, &mp);
                        out.push((f.name.name.clone(), ty));
                    }
                    AdtKind::Struct(out)
                }
                TypeDefKind::Enum(variants) => {
                    if variants.is_empty() {
                        self.err("E0420", t.name.span, "an enum needs at least one variant");
                    }
                    let mut seen = BTreeSet::new();
                    let mut out = Vec::new();
                    for v in variants {
                        if !seen.insert(v.name.name.clone()) {
                            self.err(
                                "E0302",
                                v.name.span,
                                format!(
                                    "variant `{}` is defined more than once in `{path}`",
                                    v.name.name
                                ),
                            );
                        }
                        let tys = v
                            .payload
                            .iter()
                            .map(|ty| self.field_type(ty, &mp))
                            .collect();
                        out.push((v.name.name.clone(), tys));
                    }
                    AdtKind::Enum(out)
                }
            };
            self.tparams.clear();
            if let Some(a) = self.adts.get_mut(&path) {
                a.kind = kind;
            }
        }
    }

    /// The type parameters `gs` (ADR-0046). With `report`, their problems
    /// are diagnosed (once per definition): an unknown bound, a duplicate
    /// name. A parameter without `Copy` moves.
    fn tparams_of(&mut self, gs: &[TypeParam], report: bool, mp: &str) -> Vec<TParam> {
        let mut out: Vec<TParam> = Vec::new();
        for g in gs {
            let mut bounds = Vec::new();
            for b in &g.bounds {
                let name = b
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join("::");
                if matches!(name.as_str(), "Copy" | "Eq" | "Ord") {
                    bounds.push(name);
                } else if let Some(tr) = self.trait_path(b, mp) {
                    bounds.push(tr);
                } else if report {
                    let span = b[0].span.to(b[b.len() - 1].span);
                    let d = self.unknown_trait(&name, span, mp, "the built-in bounds are `Copy`, `Eq` and `Ord`; a trait of another unit is named by full path, e.g. `unit::Shape`".into());
                    self.diags.push(d);
                }
            }
            if report && out.iter().any(|p| p.name == g.name.name) {
                self.diags.push(
                    Diag::new(
                        "E0302",
                        g.name.span,
                        format!("type parameter `{}` is declared twice", g.name.name),
                    )
                    .fix("give each type parameter its own name", None),
                );
            }
            // `Vec<T>` in its definition: `T` must be a `Vec` element.
            if self
                .elem_params
                .contains(&(g.span.file, g.span.lo, g.span.hi))
            {
                bounds.push(ELEM.to_string());
            }
            out.push(TParam {
                name: g.name.name.clone(),
                bounds,
            });
        }
        out
    }

    /// E0305 for trait `name`: the nearest trait of the unit, else `help`.
    fn unknown_trait(&self, name: &str, span: Span, mp: &str, help: String) -> Diag {
        let local: Vec<String> = self
            .traits
            .keys()
            .filter_map(|k| k.strip_prefix(&format!("{mp}::")).map(String::from))
            .filter(|k| !k.contains("::"))
            .collect();
        let d = Diag::new("E0305", span, format!("unknown trait `{name}`"));
        match closest(name, local.iter()) {
            Some(near) => d.fix(format!("did you mean `{near}`?"), Some(near)),
            None => d.fix(help, None),
        }
    }

    /// The full path of the trait named by `segs` from unit `mp`.
    fn trait_path(&self, segs: &[Ident], mp: &str) -> Option<String> {
        let name = Self::path_text(segs);
        let local = format!("{mp}::{name}");
        if segs.len() == 1 && self.traits.contains_key(&local) {
            return Some(local);
        }
        self.traits.contains_key(&name).then_some(name)
    }

    /// Whether `t` implements the user trait `tr` (ADR-0046 §2): a type
    /// parameter bounded by it, or a type an `impl` of it matches (with the
    /// impl's own bounds met).
    fn has_trait(&self, t: &TypeKind, tr: &str) -> bool {
        if let TypeKind::Param(n) = t {
            return self
                .tparams
                .iter()
                .any(|p| p.name == *n && p.bounds.iter().any(|b| b == tr));
        }
        self.trait_impls
            .iter()
            .chain(&self.rejected_impls)
            .filter(|i| i.trait_path == tr)
            .any(|i| {
                // A parameter the head does not name is that impl's
                // reported fault (E0420), not a bound the type fails.
                i.matches(t).is_some_and(|m| {
                    i.generics
                        .iter()
                        .all(|g| m.get(&g.name).is_none_or(|a| self.meets(a, &g.bounds)))
                })
            })
    }

    /// Whether `t` meets every bound in `bounds` (no diagnostics).
    fn meets(&self, t: &TypeKind, bounds: &[String]) -> bool {
        bounds.iter().all(|b| match b.as_str() {
            "Copy" => self.is_copy(t),
            "Eq" | "Ord" => self.has_builtin(t, b),
            tr => self.has_trait(t, tr),
        })
    }

    /// Whether values of `t` copy (Rust `Copy`): everything but a `&mut`
    /// and a type that moves (`is_move`).
    fn is_copy(&self, t: &TypeKind) -> bool {
        !matches!(t, TypeKind::Ref { mutable: true, .. })
            && !is_move_in(t, &self.adts, &self.moving_params())
    }

    /// The type parameters in scope without a `Copy` bound: their values
    /// move.
    fn moving_params(&self) -> BTreeSet<String> {
        moving_of(&self.tparams)
    }

    /// Whether `t` has the built-in trait `b` (`Eq` or `Ord`): the integer
    /// types, `bool`, `char`, `String` (Rust's byte-lexicographic order), and a type parameter in scope bounded by it (`Ord`
    /// includes `Eq`). Not `f64`: NaN is not equal to itself (ADR-0061 §1).
    fn has_builtin(&self, t: &TypeKind, b: &str) -> bool {
        match t {
            TypeKind::Param(n) => self.tparams.iter().any(|p| {
                p.name == *n && p.bounds.iter().any(|x| x == b || (b == "Eq" && x == "Ord"))
            }),
            t => is_int(t) || matches!(t, TypeKind::Bool | TypeKind::Char | TypeKind::String),
        }
    }

    /// E0428/E0403 for a type argument `t` (at `span`) of parameter `p`:
    /// a value type that satisfies the bounds. False when reported.
    fn targ_ok(&mut self, t: &TypeKind, p: &TParam, of: &str, span: Span, report: bool) -> bool {
        match t {
            TypeKind::Error => false,
            TypeKind::Ref { .. } | TypeKind::Slice(_) | TypeKind::Str | TypeKind::Unit => {
                if report {
                    self.diags.push(
                        Diag::new(
                            "E0403",
                            span,
                            format!(
                                "type argument `{}` for `{}` of `{of}` is not a value type",
                                ty_str(t),
                                p.name
                            ),
                        )
                        .fix(
                            "type arguments are value types: references are second-class (ADR-0015)",
                            None,
                        ),
                    );
                }
                false
            }
            _ if p
                .bounds
                .iter()
                .find(|b| matches!(b.as_str(), "Eq" | "Ord") && !self.has_builtin(t, b))
                .is_some() =>
            {
                let b = p
                    .bounds
                    .iter()
                    .find(|b| matches!(b.as_str(), "Eq" | "Ord") && !self.has_builtin(t, b))
                    .unwrap()
                    .clone();
                if report {
                    self.diags.push(
                        Diag::new(
                            "E0428",
                            span,
                            format!(
                                "`{}` is not `{b}`, a bound of `{}` in `{of}`",
                                ty_str(t),
                                p.name
                            ),
                        )
                        .fix(
                            if *t == TypeKind::F64 {
                                format!("`f64` is not `{b}`, as in Rust: NaN is not equal to itself (ADR-0061 §1); compare `f64` values with `<`, `==` in code, or drop the bound")
                            } else {
                                format!("`{b}` holds for the integer types, `bool`, `char`, `String` and type parameters bounded by it; for data types it is ADR-0046 open question 4")
                            },
                            None,
                        ),
                    );
                }
                false
            }
            _ if p
                .bounds
                .iter()
                .any(|b| b.contains("::") && !self.has_trait(t, b)) =>
            {
                let b = p
                    .bounds
                    .iter()
                    .find(|b| b.contains("::") && !self.has_trait(t, b))
                    .unwrap()
                    .clone();
                if report {
                    let what = if p.name == "Self" {
                        format!("`{}` does not implement `{b}`", ty_str(t))
                    } else {
                        format!(
                            "`{}` does not implement `{b}`, a bound of `{}` in `{of}`",
                            ty_str(t),
                            p.name
                        )
                    };
                    let help = if matches!(t, TypeKind::Param(_)) {
                        format!("bound the type parameter: `{}: {b}`", ty_str(t))
                    } else {
                        format!("write `impl {b} for {} {{ .. }}`", ty_str(t))
                    };
                    self.diags
                        .push(Diag::new("E0428", span, what).fix(help, None));
                }
                false
            }
            _ if p.bounds.iter().any(|b| b == ELEM) && !self.vec_elem_ok(t) => {
                if report {
                    self.diags.push(
                        Diag::new(
                            "E0428",
                            span,
                            format!(
                                "`{}` cannot be a `Vec` element, which `{}` is in `{of}`",
                                ty_str(t),
                                p.name
                            ),
                        )
                        .fix(
                            "pass a scalar, a struct or enum without arrays, a `String`, or a `Vec` or `Box` of them",
                            None,
                        ),
                    );
                }
                false
            }
            _ if p.bounds.iter().any(|b| b == "Copy") && !self.is_copy(t) => {
                if report {
                    self.diags.push(
                        Diag::new(
                            "E0428",
                            span,
                            format!(
                                "`{}` is not `Copy`, a bound of `{}` in `{of}`",
                                ty_str(t),
                                p.name
                            ),
                        )
                        .fix(
                            "pass a `Copy` type (a scalar, a struct or enum, an array of them); a `Vec`, a `Box` and what holds them move (ADR-0047)",
                            None,
                        ),
                    );
                }
                false
            }
            _ => true,
        }
    }

    /// A field or payload type: a value type without references (ADR-0015).
    fn field_type(&mut self, t: &Type, mp: &str) -> TypeKind {
        match &t.kind {
            TypeKind::Ref { .. } | TypeKind::Slice(_) | TypeKind::Str => {
                self.diags.push(
                    Diag::new(
                        "E0403",
                        t.span,
                        "a field cannot hold a reference or a slice",
                    )
                    .fix(
                        "references are second-class: pass them as arguments only (ADR-0015)",
                        None,
                    ),
                );
                TypeKind::Error
            }
            TypeKind::Unit => {
                self.err("E0402", t.span, "a field cannot have type `()`");
                TypeKind::Error
            }
            _ => self.canon(t, mp, true),
        }
    }

    /// Recursive types (ADR-0047 §1). A type that contains
    /// itself by value has no finite size (E0421: put the recursion in a
    /// `Box`); one whose every value would be infinite has no value at all
    /// (E0421: end the recursion in a variant). A generic type may contain
    /// itself only with its own parameters, and not through another type
    /// (instances would never end). A recursive type holds no array yet
    /// (E0402: its specification equality would recurse without end).
    fn check_type_cycles(&mut self) {
        /// The types `t` holds by value (`Box` and `Vec` break it).
        fn contained(t: &TypeKind, out: &mut Vec<String>) {
            match t {
                TypeKind::Named { path, args } => {
                    if !(path.len() == 1 && matches!(path[0].as_str(), "Option" | "Result")) {
                        out.push(path.join("::"));
                    }
                    for a in args {
                        contained(&a.kind, out);
                    }
                }
                TypeKind::Array(e, _) => contained(&e.kind, out),
                _ => {}
            }
        }
        /// Every user type `t` names, through anything.
        fn named(t: &TypeKind, out: &mut Vec<(String, Vec<TypeKind>)>) {
            match t {
                TypeKind::Named { path, args } => {
                    out.push((
                        path.join("::"),
                        args.iter().map(|a| a.kind.clone()).collect(),
                    ));
                    for a in args {
                        named(&a.kind, out);
                    }
                }
                TypeKind::Array(e, _) | TypeKind::Box(e) | TypeKind::Vec(e) => named(&e.kind, out),
                _ => {}
            }
        }
        let parts = |a: &Adt| -> Vec<TypeKind> {
            match &a.kind {
                AdtKind::Struct(fs) => fs.iter().map(|(_, t)| t.clone()).collect(),
                AdtKind::Enum(vs) => vs.iter().flat_map(|(_, ts)| ts.iter().cloned()).collect(),
            }
        };
        let adts = self.adts.clone();
        let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut uses: BTreeMap<String, Vec<(String, Vec<TypeKind>)>> = BTreeMap::new();
        for (p, a) in &adts {
            let mut out = Vec::new();
            let mut all = Vec::new();
            for t in parts(a) {
                contained(&t, &mut out);
                named(&t, &mut all);
            }
            edges.insert(p.clone(), out);
            uses.insert(p.clone(), all);
        }
        let reach = |edges: &BTreeMap<String, Vec<String>>, p: &str| -> BTreeSet<String> {
            let mut stack: Vec<String> = edges.get(p).cloned().unwrap_or_default();
            let mut seen = BTreeSet::new();
            while let Some(q) = stack.pop() {
                if seen.insert(q.clone())
                    && let Some(next) = edges.get(&q)
                {
                    stack.extend(next.iter().cloned());
                }
            }
            seen
        };
        let mut reported = BTreeSet::new();
        for (p, a) in &adts {
            if reach(&edges, p).contains(p) {
                reported.insert(p.clone());
                self.diags.push(
                    Diag::new("E0421", a.span, format!("`{p}` contains itself"))
                        .fix("hold the recursive part in a `Box<..>` (ADR-0047 §1)", None),
                );
            }
        }
        // Types with a finite value: the least fixpoint.
        fn finite(t: &TypeKind, ok: &BTreeSet<String>) -> bool {
            match t {
                TypeKind::Named { path, .. } if path.len() == 1 && path[0] == "Option" => true,
                TypeKind::Named { path, args } if path.len() == 1 && path[0] == "Result" => {
                    args.iter().any(|a| finite(&a.kind, ok))
                }
                TypeKind::Named { path, .. } => ok.contains(&path.join("::")),
                TypeKind::Array(_, 0) | TypeKind::Vec(_) => true,
                TypeKind::Array(e, _) | TypeKind::Box(e) => finite(&e.kind, ok),
                _ => true,
            }
        }
        let mut ok: BTreeSet<String> = BTreeSet::new();
        loop {
            let before = ok.len();
            for (p, a) in &adts {
                let fin = match &a.kind {
                    AdtKind::Struct(fs) => fs.iter().all(|(_, t)| finite(t, &ok)),
                    AdtKind::Enum(vs) => vs.iter().any(|(_, ts)| ts.iter().all(|t| finite(t, &ok))),
                };
                if fin {
                    ok.insert(p.clone());
                }
            }
            if ok.len() == before {
                break;
            }
        }
        for (p, a) in &adts {
            // An enum without variants is reported where it is declared.
            let empty = matches!(&a.kind, AdtKind::Enum(vs) if vs.is_empty());
            if !ok.contains(p) && !reported.contains(p) && !empty {
                reported.insert(p.clone());
                self.diags.push(
                    Diag::new("E0421", a.span, format!("`{p}` has no finite value")).fix(
                        "end the recursion: an enum variant without it, or `Option<Box<..>>` (ADR-0047 §1)",
                        None,
                    ),
                );
            }
        }
        // Recursion through anything.
        let all_edges: BTreeMap<String, Vec<String>> = uses
            .iter()
            .map(|(p, us)| (p.clone(), us.iter().map(|(q, _)| q.clone()).collect()))
            .collect();
        for (p, a) in &adts {
            if reported.contains(p) {
                continue;
            }
            let r = reach(&all_edges, p);
            if !r.contains(p) {
                continue;
            }
            if !a.generics.is_empty() {
                let mutual = r
                    .iter()
                    .any(|q| q != p && adts.contains_key(q) && reach(&all_edges, q).contains(p));
                let own: Vec<TypeKind> = a
                    .generics
                    .iter()
                    .map(|g| TypeKind::Param(g.name.clone()))
                    .collect();
                let changed = uses[p].iter().any(|(q, args)| q == p && *args != own);
                if mutual || changed {
                    self.diags.push(
                        Diag::new(
                            "E0421",
                            a.span,
                            format!("`{p}` contains itself with other type arguments or through another type"),
                        )
                        .fix(
                            "a generic type may contain itself only as itself (`List<T>` in `List<T>`): its instances must be finitely many",
                            None,
                        ),
                    );
                    continue;
                }
            }
            if self.holds_array(
                &TypeKind::Named {
                    path: p.split("::").map(String::from).collect(),
                    args: Vec::new(),
                },
                &mut BTreeSet::new(),
            ) {
                self.diags.push(
                    Diag::new(
                        "E0402",
                        a.span,
                        format!("the recursive type `{p}` holds an array"),
                    )
                    .fix(
                        "hold the elements in a `Vec` or in separate fields: a recursive type with arrays is not supported yet (ADR-0047)",
                        None,
                    ),
                );
            }
        }
    }

    /// E0401 unless `t` is a measure: an integer, or the value of a
    /// recursive enum (its structural size, ADR-0047 §3).
    fn measure_type(&mut self, t: &TypeKind, span: Span) {
        let v = match t {
            TypeKind::Ref { inner, .. } => &inner.kind,
            t => t,
        };
        let v = match v {
            TypeKind::Box(inner) => &inner.kind,
            v => v,
        };
        if is_int(t) || *t == TypeKind::Error {
            return;
        }
        let is_enum = match v {
            TypeKind::Named { path, .. } => {
                (path.len() == 1 && matches!(path[0].as_str(), "Option" | "Result"))
                    || matches!(
                        self.adts.get(&path.join("::")).map(|a| &a.kind),
                        Some(AdtKind::Enum(_))
                    )
            }
            _ => false,
        };
        if (is_enum && self.reaches_itself(v)) || struct_cycle(v, &self.adts) {
            return;
        }
        let fix = if matches!(v, TypeKind::Named { .. }) && self.reaches_itself(v) {
            "decrease the enum-valued part that holds the recursion (a field such as `n.next`)"
        } else {
            "an integer, or a value of a recursive enum or of a struct that holds itself in a `Vec` (its structural size)"
        };
        self.diags.push(
            Diag::new(
                "E0401",
                span,
                format!(
                    "`decreases` must be an integer, a recursive enum or a recursive struct, found `{}`",
                    ty_str(t)
                ),
            )
            .fix(fix, None),
        );
    }

    /// Whether values of `t` can hold a value of type `t` again (a
    /// recursive type, ADR-0047 §1): through fields, payloads, type
    /// arguments of `Option` and `Result`, `Box`es and arrays.
    fn reaches_itself(&self, t: &TypeKind) -> bool {
        let target = ty_str(t);
        let mut seen = BTreeSet::new();
        let mut todo = self.components(t);
        while let Some(c) = todo.pop() {
            let k = ty_str(&c);
            if k == target {
                return true;
            }
            if seen.insert(k) {
                todo.extend(self.components(&c));
            }
        }
        false
    }

    /// The types a value of type `t` holds directly.
    /// A type reachable from `t` (`t` included) that contains itself and
    /// holds a `Vec` or an array: its specification `==` would compare
    /// values of unbounded depth element by element, which the prover's
    /// `==` (field by field, element by element) cannot unfold.
    fn recursive_with_vec(&self, t: &TypeKind) -> Option<TypeKind> {
        let reachable = |from: &TypeKind| {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            let mut todo = vec![from.clone()];
            while let Some(c) = todo.pop() {
                if seen.insert(ty_str(&c)) {
                    todo.extend(self.components(&c));
                    out.push(c);
                }
            }
            out
        };
        reachable(t).into_iter().find(|c| {
            matches!(c, TypeKind::Named { .. })
                && self.reaches_itself(c)
                && reachable(c)
                    .iter()
                    .any(|x| matches!(x, TypeKind::Vec(_) | TypeKind::Array(..)))
        })
    }

    fn components(&self, t: &TypeKind) -> Vec<TypeKind> {
        match t {
            TypeKind::Array(e, _) | TypeKind::Box(e) | TypeKind::Vec(e) => vec![e.kind.clone()],
            TypeKind::Named { path, args }
                if path.len() == 1 && matches!(path[0].as_str(), "Option" | "Result") =>
            {
                args.iter().map(|a| a.kind.clone()).collect()
            }
            TypeKind::Named { path, .. } => match self.adts.get(&path.join("::")) {
                Some(a) => {
                    let m = adt_subst(a, t);
                    match &a.kind {
                        AdtKind::Struct(fs) => fs.iter().map(|(_, ft)| subst(ft, &m)).collect(),
                        AdtKind::Enum(vs) => vs
                            .iter()
                            .flat_map(|(_, ps)| ps.iter().map(|pt| subst(pt, &m)))
                            .collect(),
                    }
                }
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// The type with every named type resolved to its full path (ADR-0026).
    /// `report`: emit the diagnostics (once, where the type is checked).
    fn canon(&mut self, t: &Type, mp: &str, report: bool) -> TypeKind {
        let sub = |c: &mut Self, x: &Type| Type {
            kind: c.canon(x, mp, report),
            span: x.span,
        };
        match &t.kind {
            TypeKind::Named { path, args }
                if path.len() == 1 && self.tparams.iter().any(|p| p.name == path[0]) =>
            {
                if !args.is_empty() && report {
                    self.diags.push(
                        Diag::new(
                            "E0420",
                            t.span,
                            format!("type parameter `{}` takes no type arguments", path[0]),
                        )
                        .fix(format!("write `{}`", path[0]), Some(path[0].clone())),
                    );
                }
                TypeKind::Param(path[0].clone())
            }
            TypeKind::Named { path, args } => {
                let name = path.join("::");
                if name == "Self"
                    && let Some((head, _)) = self.self_head.clone()
                {
                    if report {
                        let d = self.unknown_type(&name, t.span, mp);
                        self.diags.push(d);
                    }
                    return head;
                }
                if path.len() == 1 && name == "Vec" {
                    return self.vec_type(t, args, mp, report);
                }
                if path.len() == 1 && name == "Box" {
                    return self.box_type(t, args, mp, report);
                }
                let last = path.last().map_or("", String::as_str);
                if (path.len() == 1 || path[0] == "std")
                    && matches!(last, "Rc" | "RefCell" | "Cell" | "Arc")
                    && !self.adts.contains_key(&format!("{mp}::{name}"))
                {
                    if report {
                        self.diags.push(
                            Diag::new(
                                "E0238",
                                t.span,
                                format!("`{last}` is not used: values have one owner"),
                            )
                            .fix(
                                "hold the value in an owned tree (`Box`, `Vec`) or refer to it by an index into a `Vec` (ADR-0047 §5)",
                                None,
                            ),
                        );
                    }
                    return TypeKind::Error;
                }
                if path.len() == 1
                    && name == "String"
                    && !self.adts.contains_key(&format!("{mp}::String"))
                {
                    if !args.is_empty() {
                        if report {
                            self.err("E0420", t.span, "`String` takes no type arguments");
                        }
                        return TypeKind::Error;
                    }
                    return TypeKind::String;
                }
                if path.len() == 1 && (name == "Option" || name == "Result") {
                    let want = if name == "Option" { 1 } else { 2 };
                    if args.len() != want {
                        if report {
                            self.err(
                                "E0420",
                                t.span,
                                format!(
                                    "`{name}` takes {want} type argument(s), found {}",
                                    args.len()
                                ),
                            );
                        }
                        return TypeKind::Error;
                    }
                    let args: Vec<Type> = args.iter().map(|a| sub(self, a)).collect();
                    // The payload is a value, as a user type's argument is
                    // (`targ_ok`): a reference is stored nowhere (ADR-0015).
                    if let Some(a) = args.iter().find(|a| {
                        matches!(
                            a.kind,
                            TypeKind::Ref { .. } | TypeKind::Slice(_) | TypeKind::Str
                        )
                    }) {
                        if report {
                            self.diags.push(
                                Diag::new(
                                    "E0403",
                                    a.span,
                                    format!(
                                        "type argument `{}` of `{name}` is not a value type",
                                        ty_str(&a.kind)
                                    ),
                                )
                                .fix(
                                    "type arguments are value types: references are second-class (ADR-0015)",
                                    None,
                                ),
                            );
                        }
                        return TypeKind::Error;
                    }
                    return TypeKind::Named {
                        path: path.clone(),
                        args,
                    };
                }
                let full = if path.len() == 1 {
                    format!("{mp}::{name}")
                } else {
                    name.clone()
                };
                if let Some(adt) = self.adts.get(&full) {
                    let ps = adt.generics.clone();
                    if args.len() != ps.len() {
                        if report {
                            let want = if ps.is_empty() {
                                format!("`{name}` has no type parameters: write `{name}`")
                            } else {
                                format!(
                                    "write one type for each parameter: `{name}<{}>`",
                                    ps.iter()
                                        .map(|p| p.name.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )
                            };
                            self.diags.push(
                                Diag::new(
                                    "E0420",
                                    t.span,
                                    format!(
                                        "`{name}` takes {} type argument(s), found {}",
                                        ps.len(),
                                        args.len()
                                    ),
                                )
                                .fix(want, None),
                            );
                        }
                        return TypeKind::Error;
                    }
                    let args: Vec<Type> = args.iter().map(|a| sub(self, a)).collect();
                    let mut ok = true;
                    for (a, p) in args.iter().zip(&ps) {
                        ok &= self.targ_ok(&a.kind, p, &name, a.span, report);
                    }
                    if !ok {
                        return TypeKind::Error;
                    }
                    TypeKind::Named {
                        path: full.split("::").map(String::from).collect(),
                        args,
                    }
                } else {
                    if report {
                        let d = self.unknown_type(&name, t.span, mp);
                        self.diags.push(d);
                    }
                    TypeKind::Error
                }
            }
            TypeKind::Array(e, n) => {
                // Here and not where a type is used: every position a
                // type is written in (parameters, results, type
                // arguments) has the same element rule.
                if !array_elem_ok(&e.kind) {
                    if report {
                        self.diags.push(
                            Diag::new("E0402", t.span, array_elem_message(&e.kind))
                                .fix(ARRAY_ELEMENT_HELP, None),
                        );
                    }
                    return TypeKind::Error;
                }
                let el = sub(self, e);
                TypeKind::Array(Box::new(el), *n)
            }
            TypeKind::Slice(e) => TypeKind::Slice(Box::new(sub(self, e))),
            TypeKind::Ref { mutable, inner } => TypeKind::Ref {
                mutable: *mutable,
                inner: Box::new(sub(self, inner)),
            },
            other => other.clone(),
        }
    }

    /// `Box<T>` (ADR-0047 §1): `T` a value type.
    fn box_type(&mut self, t: &Type, args: &[Type], mp: &str, report: bool) -> TypeKind {
        if args.len() != 1 {
            if report {
                self.err(
                    "E0420",
                    t.span,
                    format!("`Box` takes 1 type argument, found {}", args.len()),
                );
            }
            return TypeKind::Error;
        }
        let e = self.canon(&args[0], mp, report);
        match &e {
            TypeKind::Error => return TypeKind::Error,
            TypeKind::Ref { .. } | TypeKind::Slice(_) | TypeKind::Str | TypeKind::Unit => {
                if report {
                    self.diags.push(
                        Diag::new(
                            "E0402",
                            args[0].span,
                            format!("a `Box` holds a value, found `{}`", ty_str(&e)),
                        )
                        .fix(
                            "box a scalar, a struct or enum, an array or another `Box`",
                            None,
                        ),
                    );
                }
                return TypeKind::Error;
            }
            _ => {}
        }
        TypeKind::Box(Box::new(Type {
            kind: e,
            span: args[0].span,
        }))
    }

    /// Fields that hold owned values (ADR-0047 §1), once every field type
    /// is known: none as the argument of a `Copy` type parameter.
    fn check_owned_fields(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        for sub in &m.mods {
            self.check_owned_fields(sub, &format!("{mp}::"));
        }
        for t in &m.types {
            let path = format!("{mp}::{}", t.name.name);
            let Some(adt) = self.adts.get(&path) else {
                continue;
            };
            let written: Vec<&Type> = match &t.kind {
                TypeDefKind::Struct(fs) => fs.iter().map(|f| &f.ty).collect(),
                TypeDefKind::Enum(vs) => vs.iter().flat_map(|v| v.payload.iter()).collect(),
            };
            let resolved: Vec<TypeKind> = match &adt.kind {
                AdtKind::Struct(fs) => fs.iter().map(|(_, ft)| ft.clone()).collect(),
                AdtKind::Enum(vs) => vs.iter().flat_map(|(_, ps)| ps.iter().cloned()).collect(),
            };
            for (w, r) in written.into_iter().zip(resolved) {
                self.owned_field(&r, w.span);
            }
        }
    }

    fn owned_field(&mut self, t: &TypeKind, span: Span) {
        match t {
            TypeKind::Array(e, _) | TypeKind::Box(e) => self.owned_field(&e.kind, span),
            TypeKind::Named { path, args } => {
                let ps = self
                    .adts
                    .get(&path.join("::"))
                    .map(|a| a.generics.clone())
                    .unwrap_or_default();
                for (a, p) in args.iter().zip(&ps) {
                    if p.bounds.iter().any(|b| b == "Copy") && !self.is_copy(&a.kind) {
                        self.targ_ok(&a.kind, p, &path.join("::"), span, true);
                    }
                }
                for a in args {
                    self.owned_field(&a.kind, span);
                }
            }
            _ => {}
        }
    }

    /// `Vec<T>` (ADR-0031 §1): `T` a scalar, or a struct or enum without
    /// arrays (the boundary of data type slices in the proof gate).
    fn vec_type(&mut self, t: &Type, args: &[Type], mp: &str, report: bool) -> TypeKind {
        if args.len() != 1 {
            if report {
                self.err(
                    "E0420",
                    t.span,
                    format!("`Vec` takes 1 type argument, found {}", args.len()),
                );
            }
            return TypeKind::Error;
        }
        let e = self.canon(&args[0], mp, report);
        if e == TypeKind::Error {
            return TypeKind::Error;
        }
        let ok = self.vec_elem_ok(&e);
        if !ok {
            if report {
                self.err(
                    "E0402",
                    args[0].span,
                    format!(
                        "`Vec` elements are scalars, structs and enums without arrays, or `Vec`s and `Box`es of them, found `{}`",
                        ty_str(&e)
                    ),
                );
            }
            return TypeKind::Error;
        }
        TypeKind::Vec(Box::new(Type {
            kind: e,
            span: args[0].span,
        }))
    }

    /// Whether `e` may be a `Vec` element: a scalar, a struct or enum
    /// without arrays, another `Vec` or a `Box` of one.
    fn vec_elem_ok(&self, e: &TypeKind) -> bool {
        match e {
            TypeKind::Named { .. } => !self.holds_array(e, &mut BTreeSet::new()),
            TypeKind::Vec(inner) | TypeKind::Box(inner) => self.vec_elem_ok(&inner.kind),
            // A `String` is a `Vec<u8>` (ADR-0050 §4).
            TypeKind::String => true,
            // Its definition gives it the bound `elem`, which every
            // instantiation checks.
            TypeKind::Param(_) => true,
            other => is_scalar(other),
        }
    }

    /// Whether a value of type `t` holds an array (through fields and payloads).
    fn holds_array(&self, t: &TypeKind, seen: &mut BTreeSet<String>) -> bool {
        match t {
            TypeKind::Array(..) => true,
            TypeKind::Named { path, args } => {
                if args.iter().any(|a| self.holds_array(&a.kind, seen)) {
                    return true;
                }
                let p = path.join("::");
                if !seen.insert(p.clone()) {
                    return false;
                }
                match self.adts.get(&p).map(|a| &a.kind) {
                    Some(AdtKind::Struct(fs)) => {
                        fs.iter().any(|(_, ft)| self.holds_array(ft, seen))
                    }
                    Some(AdtKind::Enum(vs)) => vs
                        .iter()
                        .any(|(_, ps)| ps.iter().any(|pt| self.holds_array(pt, seen))),
                    None => false,
                }
            }
            _ => false,
        }
    }

    fn collect_mod(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        // `use` is not part of the language: the item goes, and every name
        // it imports is written in full where it is used.
        for u in &m.uses {
            let full = u
                .path
                .iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>()
                .join("::");
            let last = u.path.last().expect("a path").name.clone();
            self.imports
                .entry(mp.clone())
                .or_default()
                .insert(last, full.clone());
            self.diags.push(
                Diag::new(
                    "E0214",
                    u.span,
                    format!("`use {full};` is not used: write `{full}` where it is used"),
                )
                .fix(
                    "delete the `use`; its names are rewritten to full paths",
                    Some(String::new()),
                ),
            );
        }
        let mut names = BTreeSet::new();
        for n in m
            .traits
            .iter()
            .map(|t| &t.name)
            .chain(m.consts.iter().map(|c| &c.name))
        {
            if reserved_name(&n.name) {
                self.err(
                    "E0309",
                    n.span,
                    format!("`{}` is a built-in name (ADR-0026)", n.name),
                );
            }
        }
        for t in &m.types {
            if reserved_name(&t.name.name) {
                self.err(
                    "E0309",
                    t.name.span,
                    format!("`{}` is a built-in name (ADR-0026)", t.name.name),
                );
            }
            if !names.insert(t.name.name.clone()) {
                self.err(
                    "E0302",
                    t.name.span,
                    format!("`{}` is defined more than once in `{mp}`", t.name.name),
                );
            }
        }
        for t in &m.traits {
            if !names.insert(t.name.name.clone()) {
                self.err(
                    "E0302",
                    t.name.span,
                    format!("`{}` is defined more than once in `{mp}`", t.name.name),
                );
            }
        }
        for sub in &m.mods {
            if !names.insert(sub.name.name.clone()) {
                self.err(
                    "E0302",
                    sub.name.span,
                    format!("`{}` is defined more than once in `{mp}`", sub.name.name),
                );
            }
            self.collect_mod(sub, &format!("{mp}::"));
        }
        for f in &m.fns {
            if BUILTIN_NAMES.contains(&f.name.name.as_str()) {
                self.err(
                    "E0309",
                    f.name.span,
                    format!("`{}` is a built-in name (ADR-0026)", f.name.name),
                );
            }
            if !names.insert(f.name.name.clone()) {
                self.err(
                    "E0302",
                    f.name.span,
                    format!("`{}` is defined more than once in `{mp}`", f.name.name),
                );
                continue;
            }
            let path = format!("{mp}::{}", f.name.name);
            self.collect_fn(f, path, &mp, false, &[]);
        }
        let mut with_impl = BTreeSet::new();
        let mut impl_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for i in &m.impls {
            let ty = format!("{mp}::{}", i.ty.name);
            if !m.types.iter().any(|t| t.name.name == i.ty.name) {
                self.err(
                    "E0308",
                    i.ty.span,
                    format!(
                        "`impl {}` needs the type declared in the same unit `{mp}`",
                        i.ty.name
                    ),
                );
                continue;
            }
            let ig = self.tparams_of(&i.generics, true, &mp);
            // One block per list of bounds (ADR-0097): a method's block is
            // the one with the bounds it needs.
            let mut bounds: Vec<(String, Vec<String>)> = ig
                .iter()
                .map(|p| {
                    let mut b = p.bounds.clone();
                    b.sort();
                    (p.name.clone(), b)
                })
                .collect();
            bounds.sort();
            if !with_impl.insert((ty.clone(), bounds)) {
                self.diags.push(
                    Diag::new(
                        "E0308",
                        i.ty.span,
                        format!(
                            "`{}` already has an `impl` block with these bounds; one per list of bounds",
                            i.ty.name
                        ),
                    )
                    .fix(
                        "move these functions into the first block with the same bounds (ADR-0097)",
                        None,
                    ),
                );
                continue;
            }
            let arity = self.adts.get(&ty).map_or(0, |a| a.generics.len());
            let written: Vec<Option<&str>> = i
                .ty_args
                .iter()
                .map(|a| match &a.kind {
                    TypeKind::Named { path, args } if path.len() == 1 && args.is_empty() => {
                        Some(path[0].as_str())
                    }
                    _ => None,
                })
                .collect();
            let own: Vec<Option<&str>> = ig.iter().map(|p| Some(p.name.as_str())).collect();
            if ig.len() != arity || written != own {
                let ps: Vec<String> = self.adts[&ty]
                    .generics
                    .iter()
                    .map(|p| p.name.clone())
                    .collect();
                let r = if ps.is_empty() {
                    format!("impl {}", i.ty.name)
                } else {
                    format!(
                        "impl<{}> {}<{}>",
                        ps.iter()
                            .map(|p| format!("{p}: Copy"))
                            .collect::<Vec<_>>()
                            .join(", "),
                        i.ty.name,
                        ps.join(", ")
                    )
                };
                self.diags.push(
                    Diag::new(
                        "E0420",
                        i.ty.span,
                        format!(
                            "the `impl` of `{}` takes its type parameters in order",
                            i.ty.name
                        ),
                    )
                    .fix(format!("write `{r}`"), None),
                );
                continue;
            }
            // A name is one function of the type, whichever block holds it.
            let fnames = impl_names.entry(ty.clone()).or_default();
            let mut dup = Vec::new();
            for f in &i.fns {
                if !fnames.insert(f.name.name.clone()) {
                    dup.push(f.name.span);
                }
            }
            for f in &i.fns {
                if dup.contains(&f.name.span) {
                    self.diags.push(
                        Diag::new(
                            "E0302",
                            f.name.span,
                            format!(
                                "`{}` is defined more than once in the `impl` blocks of `{}`",
                                f.name.name, i.ty.name
                            ),
                        )
                        .fix(
                            "a name is one function of the type, whichever block holds it: rename one or remove it",
                            None,
                        ),
                    );
                    continue;
                }
                let fg = self.tparams_of(&f.generics, false, &mp);
                self.tparams = ig.clone();
                self.tparams.extend(fg);
                self.receiver_rule(f, Some(&ty), &mp);
                self.tparams.clear();
                self.collect_fn(f, format!("{ty}::{}", f.name.name), &mp, true, &ig);
            }
        }
        for f in &m.fns {
            self.tparams = self.tparams_of(&f.generics, false, &mp);
            self.receiver_rule(f, None, &mp);
            self.tparams.clear();
        }
        for ti in &m.trait_impls {
            let Some((info, rejected)) = self.impl_info(ti.span) else {
                continue;
            };
            let recv = match &info.head {
                TypeKind::Named { path, .. } => path.join("::"),
                t => ty_str(t),
            };
            self.self_head = Some((info.head.clone(), ty_str_in(&info.head, &mp)));
            let mut fnames = BTreeSet::new();
            for f in &ti.fns {
                if !fnames.insert(f.name.name.clone()) {
                    self.err(
                        "E0302",
                        f.name.span,
                        format!("`{}` is defined more than once in this `impl`", f.name.name),
                    );
                    continue;
                }
                // A rejected impl whose function path another impl's
                // function has (E0311 on the same type): that one stays.
                if rejected && self.fns.contains_key(&info.fn_path(&f.name.name)) {
                    continue;
                }
                let fg = self.tparams_of(&f.generics, false, &mp);
                self.tparams = info.generics.clone();
                self.tparams.extend(fg);
                self.receiver_rule(f, Some(&recv), &mp);
                self.tparams.clear();
                self.collect_fn(f, info.fn_path(&f.name.name), &mp, true, &info.generics);
            }
            if !self.overlapping_impls.contains(&ti.span) {
                self.conform(&info, ti, &mp);
            }
            self.self_head = None;
        }
    }

    /// The `impl Trait for T` block at `span` and whether its head was
    /// rejected (E0235, E0420, E0312, E0311). A rejected impl's functions
    /// are still collected and checked: their faults are
    /// the program's whatever the head becomes. `None`: the head names no
    /// trait or no type.
    fn impl_info(&self, span: Span) -> Option<(TraitImplInfo, bool)> {
        let find = |xs: &[TraitImplInfo]| xs.iter().find(|x| x.span == span).cloned();
        find(&self.trait_impls)
            .map(|i| (i, false))
            .or_else(|| find(&self.rejected_impls).map(|i| (i, true)))
    }

    /// `T`, when the type is `T`, `&T` or `&mut T` for a type `T` of unit `mp`.
    fn own_type(ty: &TypeKind, mp: &str) -> Option<String> {
        let t = match ty {
            TypeKind::Ref { inner, .. } => &inner.kind,
            t => t,
        };
        match t {
            TypeKind::Named { path, .. } => {
                let (name, unit) = path.split_last()?;
                (unit.join("::") == mp).then(|| name.clone())
            }
            _ => None,
        }
    }

    /// `self` names the receiver: the first parameter of an `impl T` function
    /// whose type is `T`, `&T` or `&mut T`; that parameter is named `self`
    /// (ADR-0026 §3).
    fn receiver_rule(&mut self, f: &FnDef, impl_ty: Option<&str>, mp: &str) {
        for (k, p) in f.params.iter().enumerate() {
            let ty = self.canon(&p.ty, mp, false);
            let own = |t: &TypeKind| match t {
                TypeKind::Named { path, .. } => Some(path.join("::")) == impl_ty.map(String::from),
                TypeKind::Error => false,
                t => impl_ty.is_some_and(|i| ty_str(t) == i),
            };
            let receiver_type = match &ty {
                TypeKind::Ref { inner, .. } => own(&inner.kind),
                t => own(t),
            };
            let is_self = p.name.name == "self";
            if k == 0 && receiver_type && !is_self {
                self.diags.push(
                    Diag::new(
                        "E0310",
                        p.name.span,
                        format!("the receiver of `{}` is named `self`", f.name.name),
                    )
                    .fix(
                        format!(
                            "rename `{}` to `self` in the signature and the body",
                            p.name.name
                        ),
                        None,
                    ),
                );
            } else if is_self && (k != 0 || !receiver_type) && ty != TypeKind::Error {
                self.diags.push(
                    Diag::new(
                        "E0310",
                        p.name.span,
                        "`self` names only the receiver: the first parameter of an `impl T` function, typed `T`, `&T` or `&mut T`",
                    )
                    .fix(
                        // A method written outside its block: where it goes
                        // (ADR-0182 §2).
                        match (impl_ty, k, Self::own_type(&ty, mp)) {
                            (None, 0, Some(t)) => {
                                format!("write the function inside `impl {t} {{ .. }}`")
                            }
                            _ => "choose another name".to_string(),
                        },
                        None,
                    ),
                );
            }
        }
    }

    fn collect_fn(&mut self, f: &FnDef, path: String, mp: &str, in_impl: bool, ig: &[TParam]) {
        let own = self.tparams_of(&f.generics, true, mp);
        for (g, p) in f.generics.iter().zip(&own) {
            if ig.iter().any(|q| q.name == p.name) {
                self.err(
                    "E0302",
                    g.name.span,
                    format!("type parameter `{}` is already the `impl`'s", p.name),
                );
            }
        }
        let mut generics = ig.to_vec();
        generics.extend(own);
        self.tparams = generics.clone();
        let params = f
            .params
            .iter()
            .map(|p| self.canon(&p.ty, mp, false))
            .collect();
        let ret = self.canon(&f.ret.ty, mp, false);
        self.tparams.clear();
        {
            let effect = self.fn_effect(f);
            let vacuous = f.kind == FnKind::Spec
                && f.body.stmts.is_empty()
                && matches!(
                    f.body.tail.as_deref(),
                    Some(Expr {
                        kind: ExprKind::Bool(true),
                        ..
                    })
                );
            self.fns.insert(
                path.clone(),
                FnSig {
                    path,
                    kind: f.kind,
                    generics,
                    impl_generics: ig.len(),
                    params,
                    ret,
                    effect,
                    vacuous,
                    builtin: false,
                    in_impl,
                    trait_of: None,
                    default: false,
                    span: f.span,
                },
            );
        }
    }

    /// The effect set an `#[effects(..)]` attribute declares (ADR-0030 §2):
    /// `pure`, or atoms (`alloc`, `io`). `pure` with another effect and an
    /// effect named twice are E0607, fixed to the normal form; an unknown
    /// name is E0602.
    fn effects_attr(&mut self, a: &Attr) -> Effects {
        let mut e = Effects::PURE;
        let mut pure = false;
        let mut repeated = false;
        if a.args.is_empty() {
            self.diags.push(
                Diag::new("E0602", a.span, "`#[effects(..)]` names no effect").fix(
                    "write `#[effects(pure)]`, or the effects the function has",
                    None,
                ),
            );
        }
        for arg in &a.args {
            match arg {
                AttrArg::Ident(i) if i.name == "pure" => {
                    repeated |= pure;
                    pure = true;
                }
                AttrArg::Ident(i) if let Some(atom) = Effects::atom(&i.name) => {
                    repeated |= e.contains(atom);
                    e = e.union(atom);
                }
                AttrArg::Ident(i) => self.diags.push(
                    Diag::new("E0602", i.span, format!("unknown effect `{}`", i.name)).fix(
                        "effects are `pure` (none), `alloc` (the function allocates: `Vec`, \
                         `Box`), `io` (it prints or touches the system), `nondet` (it reads \
                         a value from outside: arguments, input) and `panic` (it has an \
                         escape: `assume`, `#[external_body]`)",
                        None,
                    ),
                ),
                AttrArg::Str(_, sp) => self.err("E0602", *sp, "effect must be an identifier"),
                AttrArg::Pair(k, _) => self.err("E0602", k.span, "effect must be an identifier"),
            }
        }
        if (pure && !e.is_pure()) || repeated {
            let msg = if pure && !e.is_pure() {
                format!(
                    "`pure` means no effect: it cannot be listed with `{}`",
                    e.text()
                )
            } else {
                "an effect is listed twice".to_string()
            };
            self.diags.push(Diag::new("E0607", a.span, msg).fix(
                format!("write `#[effects({})]`", e.text()),
                Some(format!("#[effects({})]", e.text())),
            ));
        }
        e
    }

    /// A definition's `#[summary("..")]` (ADR-0117): one string, once.
    fn check_summary(&mut self, a: &Attr, all: &[Attr]) {
        if !(a.args.len() == 1 && matches!(a.args[0], AttrArg::Str(..))) {
            self.diags.push(
                Diag::new("E0704", a.span, "`#[summary(..)]` takes exactly one string").fix(
                    "write the summary as one string: `#[summary(\"..\")]`",
                    None,
                ),
            );
        } else if all
            .iter()
            .find(|x| x.name.name == "summary")
            .is_some_and(|first| first.span != a.span)
        {
            self.diags.push(
                Diag::new("E0605", a.span, "duplicate `#[summary(..)]` attribute")
                    .fix("keep one: join the text", Some(String::new())),
            );
        }
    }

    /// Reads `#[effects(..)]` and reports attribute problems once, during collection.
    fn fn_effect(&mut self, f: &FnDef) -> Effects {
        let mut effect = None;
        for a in &f.attrs {
            match a.name.name.as_str() {
                "effects" => {
                    if f.kind == FnKind::Proof {
                        self.diags.push(
                            Diag::new(
                                "E0256",
                                a.span,
                                "a `proof fn` has no effect: it is ghost code, erased before it runs",
                            )
                            .fix("remove the attribute", Some(String::new())),
                        );
                        continue;
                    }
                    if f.kind == FnKind::Spec {
                        self.diags.push(
                            Diag::new("E0604", a.span, "spec functions are pure by definition")
                                .fix("remove the attribute", Some(String::new())),
                        );
                        continue;
                    }
                    if effect.is_some() {
                        self.diags.push(
                            Diag::new("E0605", a.span, "duplicate `#[effects(..)]` attribute")
                                .fix("remove the attribute", Some(String::new())),
                        );
                        continue;
                    }
                    effect = Some(self.effects_attr(a));
                }
                "uses" => {}
                // ADR-0029 §1: the escape and its rationale.
                "external_body" => {
                    if f.kind != FnKind::Exec || f.name.name == "main" {
                        self.diags.push(
                            Diag::new(
                                "E1004",
                                a.span,
                                "`#[external_body]` is for an executable function other than `main`",
                            )
                            .fix("remove the attribute", Some(String::new())),
                        );
                    } else if !f.attrs.iter().any(|r| r.name.name == "rationale") {
                        self.missing_rationale(a.span, "`#[external_body]`");
                    }
                }
                // A rationale states why an escape holds (ADR-0029): on a
                // function it belongs to `#[external_body]`.
                "rationale" if !f.attrs.iter().any(|r| r.name.name == "external_body") => {
                    self.diags.push(
                        Diag::new(
                            "E1002",
                            a.span,
                            "a rationale on a function that is not `#[external_body]`",
                        )
                        .fix(
                            "remove it: a rationale stands before `#[external_body]` or an `assume`",
                            Some(String::new()),
                        ),
                    );
                }
                "rationale" => self.check_rationale(a),
                "summary" => self.check_summary(a, &f.attrs),
                other => self.diags.push(
                    Diag::new(
                        "E0605",
                        a.span,
                        format!("unknown attribute `{other}` on a function"),
                    )
                    .fix(
                        "remove it: functions take `#[summary(\"..\")]`, `#[effects(..)]`, `#[uses(..)]`, `#[external_body]` and `#[rationale(..)]`",
                        Some(String::new()),
                    ),
                ),
            }
        }
        if f.kind == FnKind::Exec && effect.is_none() {
            self.diags.push(
                Diag::new(
                    "E0601",
                    // The `fn` keyword, so the replacement can prepend the attribute.
                    Span {
                        hi: f.span.lo + 2,
                        ..f.span
                    },
                    format!("`{}` has no `#[effects(..)]` attribute", f.name.name),
                )
                .fix(
                    "add `#[effects(pure)]` above the function",
                    Some("#[effects(pure)]\nfn".into()),
                ),
            );
        }
        effect.unwrap_or(Effects::PURE)
    }

    fn check_mod(&mut self, m: &Mod, prefix: &str) {
        let mp = format!("{prefix}{}", m.name.name);
        let mut has_summary = false;
        for a in &m.attrs {
            if a.name.name == "summary"
                && a.args.len() == 1
                && matches!(a.args[0], AttrArg::Str(..))
            {
                if has_summary {
                    self.diags.push(
                        Diag::new("E0605", a.span, "duplicate `#[summary(..)]` attribute")
                            .fix("keep one: join the text", Some(String::new())),
                    );
                }
                has_summary = true;
            } else if a.name.name == "summary" {
                self.err("E0704", a.span, "`#[summary(..)]` takes exactly one string");
                has_summary = true;
            } else {
                self.diags.push(
                    Diag::new(
                        "E0605",
                        a.span,
                        format!("unknown attribute `{}` on a unit", a.name.name),
                    )
                    .fix(
                        "remove it: units take `#[summary(\"..\")]`",
                        Some(String::new()),
                    ),
                );
            }
        }
        if !has_summary {
            self.diags.push(
                Diag::new(
                    "E0704",
                    m.name.span,
                    format!("unit `{}` has no summary", m.name.name),
                )
                .fix("add `#[summary(\"one line\")]` above `mod`", None),
            );
        }
        for sub in &m.mods {
            self.check_mod(sub, &format!("{mp}::"));
        }
        for c in &m.consts {
            for a in &c.attrs {
                if a.name.name == "summary" {
                    self.check_summary(a, &c.attrs);
                } else {
                    self.diags.push(
                        Diag::new(
                            "E0605",
                            a.span,
                            format!("unknown attribute `{}` on a constant", a.name.name),
                        )
                        .fix("constants take `#[summary(\"..\")]`", Some(String::new())),
                    );
                }
            }
            self.check_const(c, &mp);
        }
        for f in &m.fns {
            self.check_fn(f, &mp, &format!("{mp}::{}", f.name.name));
        }
        for i in &m.impls {
            for f in &i.fns {
                self.check_fn(f, &mp, &format!("{mp}::{}::{}", i.ty.name, f.name.name));
            }
        }
        // Trait method declarations: their signatures and contracts.
        for t in &m.traits {
            for tf in &t.fns {
                let path = format!("{mp}::{}::{}", t.name.name, tf.f.name.name);
                if self.fns.get(&path).is_some_and(|s| s.span == tf.f.span) {
                    self.check_fn(&tf.f, &mp, &path);
                }
            }
        }
        for ti in &m.trait_impls {
            let Some((info, _)) = self.impl_info(ti.span) else {
                continue;
            };
            self.self_head = Some((info.head.clone(), ty_str_in(&info.head, &mp)));
            for f in &ti.fns {
                let path = info.fn_path(&f.name.name);
                if self.fns.get(&path).is_some_and(|s| s.span == f.span) {
                    self.check_fn(f, &mp, &path);
                }
            }
            self.self_head = None;
        }
    }

    fn resolve(&self, path: &[Ident], mod_path: &str) -> Option<String> {
        // `T::f(..)` on a type of this unit (ADR-0026 §3), `Trait::f(..)`
        // on a trait of this unit (ADR-0046 §2).
        if path.len() == 2
            && (self
                .adts
                .contains_key(&format!("{mod_path}::{}", path[0].name))
                || self
                    .traits
                    .contains_key(&format!("{mod_path}::{}", path[0].name)))
        {
            let full = format!("{mod_path}::{}::{}", path[0].name, path[1].name);
            if self.fns.contains_key(&full) {
                return Some(full);
            }
        }
        if path.len() == 1 {
            let local = format!("{mod_path}::{}", path[0].name);
            if self.fns.contains_key(&local) {
                return Some(local);
            }
            if self.fns.get(&path[0].name).is_some_and(|s| s.builtin) {
                return Some(path[0].name.clone());
            }
            return None;
        }
        let p = path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        self.fns.contains_key(&p).then_some(p)
    }

    /// The E0201 fixes of `let x = 0;` and `let v = Vec::new();`: the type comes from the local's first use after it, as
    /// Rust's inference would take it: the other operand of an arithmetic
    /// or comparison operator (not a literal), an index (`usize`), an
    /// argument of a function (its parameter's type), and for a `Vec` its
    /// first `push` (the element's type). Without such a use the fix keeps
    /// the initializer's own type.
    fn settle_lets(&mut self, f: &FnDef, mod_path: &str) {
        let open = std::mem::take(&mut self.open_lets);
        let typed = std::mem::take(&mut self.typed_uses);
        let spec_at = std::mem::take(&mut self.spec_at);
        if open.is_empty() {
            return;
        }
        let mut body = f.clone();
        for (name, vec_new) in open {
            let mut best: Option<(u32, TypeKind)> = None;
            let key = |e: &Expr| (e.span.file, e.span.lo, e.span.hi);
            let is_var = |e: &Expr| {
                matches!(&e.kind, ExprKind::Var(v) if v.name == name.name)
                    && e.span.lo > name.span.hi
                    && !spec_at.contains(&(e.span.file, e.span.lo, e.span.hi))
            };
            let literal = |e: &Expr| matches!(e.kind, ExprKind::Int(..));
            let types = &self.types;
            let fns = &self.fns;
            let mut found = |lo: u32, t: TypeKind| {
                if best.as_ref().is_none_or(|(b, _)| lo < *b) {
                    best = Some((lo, t));
                }
            };
            let mut cands: Vec<(u32, TypeKind)> = Vec::new();
            let mut calls: Vec<(u32, Vec<Ident>, usize)> = Vec::new();
            crate::ast::fn_exprs_mut(&mut body, &mut |e| match &e.kind {
                ExprKind::Binary(op, a, b)
                    if !vec_new && (op.is_arith() || op.is_cmp() || op.is_bit()) =>
                {
                    let other = if is_var(a) {
                        Some((a.span.lo, b))
                    } else if is_var(b) {
                        Some((b.span.lo, a))
                    } else {
                        None
                    };
                    if let Some((lo, o)) = other
                        && !literal(o)
                        && let Some(t) = types.get(&key(o))
                        && is_int(t)
                    {
                        cands.push((lo, t.clone()));
                    }
                }
                ExprKind::Index { index, .. } if !vec_new && is_var(index) => {
                    cands.push((index.span.lo, TypeKind::Int(IntTy::Usize)));
                }
                ExprKind::Call { path, args, .. } => {
                    for (k, a) in args.iter().enumerate() {
                        if is_var(a) {
                            calls.push((a.span.lo, path.clone(), k));
                        }
                    }
                }
                ExprKind::Method {
                    recv,
                    name: m,
                    args,
                } if vec_new
                    && m.name == "push"
                    && is_var(recv)
                    && args.len() == 1
                    && !literal(&args[0]) =>
                {
                    if let Some(t) = types.get(&key(&args[0])) {
                        cands.push((
                            recv.span.lo,
                            TypeKind::Vec(Box::new(Type {
                                kind: t.clone(),
                                span: args[0].span,
                            })),
                        ));
                    }
                }
                _ => {}
            });
            for (lo, t) in cands {
                found(lo, t);
            }
            for (n, lo, t) in &typed {
                let fits = if vec_new {
                    matches!(t, TypeKind::Vec(_))
                } else {
                    is_int(t)
                };
                if *n == name.name && *lo > name.span.hi && fits {
                    found(*lo, t.clone());
                }
            }
            for (lo, path, k) in calls {
                let Some(sig) = self.resolve(&path, mod_path).and_then(|p| fns.get(&p)) else {
                    continue;
                };
                if let Some(t) = sig.params.get(k)
                    && (if vec_new {
                        matches!(t, TypeKind::Vec(_))
                    } else {
                        is_int(t)
                    })
                {
                    found(lo, t.clone());
                }
            }
            let Some((_, t)) = best else {
                continue;
            };
            let r = format!("{}: {}", name.name, ty_str(&t));
            if let Some(d) = self
                .diags
                .items
                .iter_mut()
                .find(|d| d.code == "E0201" && d.span == name.span)
            {
                *d = Diag::new(
                    "E0201",
                    name.span,
                    format!("`let {}` requires an explicit type", name.name),
                )
                .fix(format!("write `{r}`"), Some(r));
            }
        }
    }

    // ---------- functions ----------

    /// E0410: an operand may not change a variable that an earlier operand
    /// of the same expression still refers to. The earlier one is an
    /// address (`&p`, `v.as_slice()`, the receiver of a method, the base of
    /// an index) and is read after the later one ran, so the proof, which
    /// takes the operands in order, and the program would disagree, and a
    /// `Vec` that grew would be read where it no longer is.
    fn held_writes(&mut self, f: &FnDef) {
        let passed_on = |n: &str| {
            f.params.iter().any(|p| {
                p.name.name == n && matches!(p.ty.kind, TypeKind::Ref { mutable: true, .. })
            })
        };
        let mut found: Vec<(Span, String)> = Vec::new();
        for e in crate::lint::block_exprs(&f.body) {
            crate::lint::each_expr(e, &mut |n| {
                let (ops, first): (Vec<&Expr>, bool) = match &n.kind {
                    ExprKind::Call { args, .. } => (args.iter().collect(), false),
                    ExprKind::Method { recv, args, .. } => {
                        (std::iter::once(&**recv).chain(args).collect(), true)
                    }
                    ExprKind::Index { base, index } => (vec![base, index], true),
                    ExprKind::Binary(_, l, r) => (vec![l, r], false),
                    _ => return,
                };
                for (j, later) in ops.iter().enumerate().skip(1) {
                    let mut w = BTreeSet::new();
                    crate::verify::assigned_in_expr(later, &mut w);
                    let held = |r: &str| {
                        ops[..j].iter().enumerate().any(|(i, h)| {
                            match held_root(h, first && i == 0) {
                                Held::Var(x) => x == r,
                                Held::Some => mentions_strict(h, r),
                                Held::None => false,
                            }
                        })
                    };
                    let hit = w.iter().find_map(|r| match r.strip_prefix('?') {
                        Some(n) => (passed_on(n) && held(n)).then_some(n),
                        None => held(r).then_some(r.as_str()),
                    });
                    if let Some(r) = hit {
                        found.push((later.span, r.to_string()));
                    }
                }
            });
        }
        for (span, r) in found {
            if !self
                .diags
                .items
                .iter()
                .any(|d| d.code == "E0410" && d.span == span)
            {
                self.diags.push(
                    Diag::new(
                        "E0410",
                        span,
                        format!(
                            "`{r}` is changed here while an earlier operand still refers to it"
                        ),
                    )
                    .fix(
                        "compute this operand into a `let` before the expression",
                        None,
                    ),
                );
            }
        }
    }

    fn check_fn(&mut self, f: &FnDef, mod_path: &str, path: &str) {
        let path = path.to_string();
        let Some(sig) = self.fns.get(&path).cloned() else {
            return;
        };
        self.tparams = sig.generics.clone();
        let mut cx = FnCtx {
            path: path.clone(),
            mod_path: mod_path.to_string(),
            effect: sig.effect,
            scopes: vec![BTreeMap::new()],
            all_names: BTreeMap::new(),
            reserved: BTreeSet::new(),
            forall_depth: 0,
            trigger_depth: 0,
            ret: TypeKind::Error,
            loops: Vec::new(),
            for_vars: BTreeSet::new(),
            ghost: f.kind == FnKind::Proof,
            needs: Vec::new(),
            own: Effects::PURE,
        };
        self.calls.entry(path.clone()).or_default();

        for a in &f.attrs {
            if a.name.name == "uses" {
                for arg in &a.args {
                    match arg {
                        AttrArg::Ident(i) => {
                            let target = uses_target(&i.name, mod_path, &self.fns);
                            let kind = target.and_then(|p| self.fns.get(&p)).map(|s| s.kind);
                            if kind != Some(FnKind::Spec) {
                                let fix = if kind.is_some() {
                                    "remove it from `#[uses(..)]`: only spec function bodies are \
                                     revealed; executable functions are seen through their contracts"
                                } else {
                                    "remove it from `#[uses(..)]`, or define the spec function \
                                     (another unit's as `unit::name`)"
                                };
                                self.diags.push(
                                    Diag::new(
                                        "E0509",
                                        i.span,
                                        format!("`{}` is not a spec function", i.name),
                                    )
                                    .fix(fix, None),
                                );
                            }
                        }
                        AttrArg::Str(_, sp) => {
                            self.err("E0509", *sp, "`#[uses(..)]` takes spec function names")
                        }
                        AttrArg::Pair(k, _) => {
                            self.err("E0509", k.span, "`#[uses(..)]` takes spec function names")
                        }
                    }
                }
            }
        }

        for p in &f.params {
            let ty = self.canon(&p.ty, mod_path, true);
            // `self: &String`: the receiver of a trait's spec fn is the
            // type the impl is for (ADR-0050 §3).
            if p.name.name != "self" || ty_str(&ty) != "&String" {
                self.check_param_type(&p.ty, f.kind, !ty_has_error(&ty));
            }
            self.declare(&mut cx, &p.name, ty, false, true);
        }
        self.check_value_type(&f.ret.ty, "return type");
        if f.kind == FnKind::Spec
            && matches!(&f.ret.ty.kind, TypeKind::Named { path, .. } if path.len() == 1 && path[0] == "Vec")
        {
            self.spec_vec(f.ret.ty.span);
        }
        if f.kind == FnKind::Spec
            && matches!(&f.ret.ty.kind, TypeKind::Named { path, .. } if path.len() == 1 && path[0] == "String")
        {
            self.spec_string(f.ret.ty.span);
        }
        let ret_ty = self.canon(&f.ret.ty, mod_path, true);
        cx.ret = ret_ty.clone();

        if f.kind == FnKind::Spec && (!f.requires.is_empty() || !f.ensures.is_empty()) {
            let sp = f.requires.first().or(f.ensures.first()).unwrap().span;
            self.err(
                "E0207",
                sp,
                "spec functions take no `requires` / `ensures` in milestone 1",
            );
        }

        for r in &f.requires {
            self.check_contract(&mut cx, r, false);
        }
        if !f.ensures.is_empty() {
            cx.scopes.push(BTreeMap::new());
            if let Some(n) = &f.ret.name {
                self.declare(&mut cx, n, ret_ty.clone(), false, false);
            }
            for e in &f.ensures {
                self.check_contract(&mut cx, e, true);
            }
            cx.scopes.pop();
        }
        if let Some(n) = &f.ret.name {
            // The result name stays reserved: the body cannot rebind it.
            cx.reserved.insert(n.name.clone());
            cx.all_names.insert(n.name.clone(), n.span);
        }
        if let Some(d) = &f.decreases {
            self.in_contract = true;
            let t = self.expr(&mut cx, d, None, Mode::Spec { allow_old: false });
            self.in_contract = false;
            self.measure_type(&t, d.span);
        }

        // A trait method declaration without a default body (ADR-0046 §1).
        if sig.trait_of.is_some() && !sig.default {
            self.tparams.clear();
            return;
        }
        let mode = match f.kind {
            FnKind::Spec => Mode::Spec { allow_old: false },
            FnKind::Proof => Mode::Ghost,
            FnKind::Exec => Mode::Exec,
        };
        self.open_lets.clear();
        self.typed_uses.clear();
        self.spec_at.clear();
        let t = self.block(&mut cx, &f.body, Some(&ret_ty), mode);
        // A spec fn's or proof fn's result widens (ADR-0099).
        self.spec_widen = mode != Mode::Exec;
        self.expect_ty(
            &t,
            &ret_ty,
            f.body.tail.as_ref().map_or(f.body.span, |e| e.span),
        );
        self.spec_widen = false;
        self.settle_lets(f, mod_path);
        if f.kind == FnKind::Exec {
            self.held_writes(f);
            if f.attrs.iter().any(|a| a.name.name == "external_body") {
                cx.need_own(Effects::PANIC, || "`#[external_body]`".into());
                self.external.insert(path.clone());
            }
            self.check_effects(f, &cx);
            self.effect_needs
                .insert(path.clone(), (cx.own, cx.needed()));
            let none = BTreeMap::new();
            let locals = self.locals.get(&path).unwrap_or(&none);
            let moving = self.moving_params();
            let (diags, info) = crate::moves::check(f, locals, &self.types, &self.adts, &moving);
            for d in diags {
                self.diags.push(d);
            }
            self.moves.insert(path, info);
        }
        self.tparams.clear();
    }

    /// The declared effects contain what the body needs (ADR-0030 §3): its
    /// own operations (`alloc`: `Vec::new`, `Vec::with_capacity`, `push`,
    /// `clone` of a `Vec`, `Box::new`) and the declared effects of its
    /// executable callees. A missing effect is E0606, one per definition,
    /// whose fix writes the attribute with every effect the body needs. A
    /// `pure` function calling an `io` one is E0603 at the call (as in
    /// milestone 1); when that is all that is missing, E0606 is not added.
    fn check_effects(&mut self, f: &FnDef, cx: &FnCtx) {
        let missing = cx.needed().minus(cx.effect);
        if missing.is_pure() || (cx.effect.is_pure() && missing == Effects::IO) {
            return;
        }
        let Some(attr) = f.attrs.iter().find(|a| a.name.name == "effects") else {
            return; // E0601
        };
        let why: Vec<String> = cx
            .needs
            .iter()
            .filter(|(e, _)| missing.contains(*e))
            .map(|(e, what)| format!("`{}` ({what})", e.text()))
            .collect();
        let want = cx.effect.union(cx.needed());
        self.diags.push(
            Diag::new(
                "E0606",
                attr.span,
                format!(
                    "`{}` needs {} but declares `#[effects({})]`",
                    f.name.name,
                    why.join(" and "),
                    cx.effect.text()
                ),
            )
            .fix(
                format!("declare `#[effects({})]`", want.text()),
                Some(format!("#[effects({})]", want.text())),
            ),
        );
    }

    /// The shapes a parameter's type may have. `resolved` is false when the
    /// type is already reported (a type inside it is the fault): the shape
    /// of the reference around it is not a second one.
    fn check_param_type(&mut self, t: &Type, kind: FnKind, resolved: bool) {
        match &t.kind {
            TypeKind::Ref { mutable, inner } => match &inner.kind {
                // `&[T]`, `&Point`, `&[Point]` (ADR-0026 §2), `&[Vec<T>]`.
                TypeKind::Slice(e)
                    if array_elem_ok(&e.kind)
                        || matches!(&e.kind, TypeKind::Named { path, .. } if path.len() == 1 && (path[0] == "Vec" || path[0] == "String")) =>
                {
                    if *mutable && kind != FnKind::Exec {
                        self.ghost_mut_param(t.span, kind);
                    }
                }
                TypeKind::Named { path, .. } if path.len() == 1 && path[0] == "Vec" => {
                    if kind != FnKind::Exec {
                        self.spec_vec(t.span);
                    }
                }
                TypeKind::Named { path, .. } if path.len() == 1 && path[0] == "String" => {
                    if kind != FnKind::Exec {
                        self.spec_string(t.span);
                    }
                }
                TypeKind::Named { .. } => {
                    if *mutable && kind != FnKind::Exec {
                        self.ghost_mut_param(t.span, kind);
                    }
                }
                // `&i64`, `&mut bool`: a receiver of a
                // trait impl for a scalar, an out-parameter.
                k if is_scalar(k) => {
                    if *mutable && kind != FnKind::Exec {
                        self.ghost_mut_param(t.span, kind);
                    }
                }
                // `&str` (ADR-0050 §1). A `&mut str` could change no
                // length; the owner of growable text is `&mut String`.
                TypeKind::Str if *mutable => self.diags.push(
                    Diag::new("E0402", t.span, "a `&mut str` parameter is not supported")
                        .fix("take `&mut String` to change the text", None),
                ),
                TypeKind::Str => {}
                TypeKind::Error => {}
                _ if !resolved => {}
                _ => self.diags.push(
                    Diag::new(
                        "E0402",
                        t.span,
                        "references are `&[T]`, `&mut [T]`, `&T` or `&mut T` with `T` a scalar, struct or enum",
                    )
                    .fix(
                        "pass the value itself, or a reference to the scalar, struct, enum or slice that holds it",
                        None,
                    ),
                ),
            },
            TypeKind::Named { path, .. }
                if kind != FnKind::Exec && path.len() == 1 && path[0] == "Vec" =>
            {
                self.spec_vec(t.span)
            }
            TypeKind::Named { path, .. }
                if kind != FnKind::Exec && path.len() == 1 && path[0] == "String" =>
            {
                self.spec_string(t.span)
            }
            _ => self.check_value_type(t, "parameter type"),
        }
    }

    /// A `&mut` parameter of a spec fn (E0402) or a proof fn (E0257: ghost
    /// code changes no state, ADR-0062 §1).
    fn ghost_mut_param(&mut self, span: Span, kind: FnKind) {
        let (code, what) = if kind == FnKind::Proof {
            (
                "E0257",
                "a `proof fn` parameter cannot be `&mut`: ghost code changes no executable state",
            )
        } else {
            ("E0402", "spec function parameters cannot be `&mut`")
        };
        self.diags
            .push(Diag::new(code, span, what).fix("take the value or `&T`", None));
    }

    /// E0257: ghost code (ADR-0062 §1) reads executable state and never
    /// changes it.
    fn ghost_violation(&mut self, span: Span, what: &str, fix: &str) {
        self.diags.push(
            Diag::new(
                "E0257",
                span,
                format!("{what} is not allowed in ghost code (a `proof fn` body or a `proof {{ .. }}` block)"),
            )
            .fix(fix, None),
        );
    }

    /// E0402: specifications see a `Vec` as a slice (ADR-0031 §3).
    fn spec_vec(&mut self, span: Span) {
        self.diags.push(
            Diag::new(
                "E0402",
                span,
                "a spec function cannot take or return a `Vec`",
            )
            .fix("take `&[T]` and pass `v.as_slice()`", None),
        );
    }

    /// E0402: specifications see a `String` as its `&str` (ADR-0050 §3).
    fn spec_string(&mut self, span: Span) {
        self.diags.push(
            Diag::new(
                "E0402",
                span,
                "a spec function cannot take or return a `String`",
            )
            .fix("take `&str` and pass `s.as_str()`", None),
        );
    }

    /// Types for locals and results: no references, no bare slices.
    fn check_value_type(&mut self, t: &Type, what: &str) {
        match &t.kind {
            TypeKind::Ref { .. } => self.diags.push(
                Diag::new("E0403", t.span, format!("a reference cannot be a {what}")).fix(
                    "references are second-class: pass them as arguments only (ADR-0015)",
                    None,
                ),
            ),
            TypeKind::Slice(_) => self.err(
                "E0402",
                t.span,
                "a bare slice is unsized; use `&[T]` as a parameter or `[T; N]`",
            ),
            TypeKind::Str => self.err(
                "E0402",
                t.span,
                "a bare `str` is unsized; use `&str` as a parameter or `String`",
            ),
            _ => {}
        }
    }

    /// An element of an array literal or repeat: the element rule of the
    /// array type, then `Copy` for a
    /// repeat. False when the value is no element: the literal then has
    /// the reported type, so an enclosing literal does not report it again.
    fn literal_elem(&mut self, t: &TypeKind, span: Span, repeat: bool) -> bool {
        if !array_elem_ok(t) {
            self.diags.push(
                Diag::new("E0402", span, array_elem_message(t)).fix(ARRAY_ELEMENT_HELP, None),
            );
            return false;
        }
        // `[v; N]` copies `v` (Rust: `Copy`); a literal moves each element.
        if repeat && is_move_in(t, &self.adts, &self.moving_params()) {
            self.diags.push(
                Diag::new(
                    "E0402",
                    span,
                    format!("`[v; N]` copies `v`, and `{}` moves", ty_str(t)),
                )
                .fix("write the elements one by one: `[a, b, ..]`", None),
            );
        }
        true
    }

    /// `assume(p(..));` (ADR-0029 §1): in executable code, one named
    /// predicate call (E1003), a rationale before it (E1001, E1002). It is a
    /// source of `panic` (§4: the definition may keep its checks).
    fn assume_stmt(
        &mut self,
        cx: &mut FnCtx,
        cond: &Expr,
        rationale: Option<&Attr>,
        span: Span,
        mode: Mode,
    ) {
        if mode != Mode::Exec {
            self.diags.push(
                Diag::new(
                    "E1003",
                    span,
                    "`assume` is not allowed in a specification or ghost code",
                )
                .fix(
                    "an escape is a statement of executable code; a ghost fact is proved \
                         (`assert`, a `proof fn`)",
                    None,
                ),
            );
        }
        let t = self.expr(
            cx,
            cond,
            Some(&TypeKind::Bool),
            Mode::Spec { allow_old: false },
        );
        let named = match &cond.kind {
            ExprKind::Call { path, .. } => self
                .resolve(path, &cx.mod_path)
                .and_then(|p| self.fns.get(&p).cloned()),
            _ => None,
        };
        let is_pred = named.is_some_and(|s| s.kind == FnKind::Spec && s.ret == TypeKind::Bool);
        if !is_pred && t != TypeKind::Error {
            self.diags.push(
                Diag::new(
                    "E1003",
                    cond.span,
                    "`assume` takes one named predicate call",
                )
                .fix(
                    "move the condition into `spec fn name(..) -> bool { .. }` and assume \
                         `name(..)`",
                    None,
                ),
            );
        }
        match rationale {
            Some(a) => self.check_rationale(a),
            None => self.missing_rationale(span, "`assume`"),
        }
        if mode == Mode::Exec {
            cx.need_own(Effects::PANIC, || "`assume`".into());
        }
    }

    /// E1001: an escape with no `#[rationale(..)]` before it.
    fn missing_rationale(&mut self, span: Span, what: &str) {
        self.diags.push(
            Diag::new(
                "E1001",
                span,
                format!("{what} is an escape and needs a `#[rationale(..)]` before it"),
            )
            .fix(
                "write `#[rationale(kind = K, \"why the fact holds\")]` before it, `K` one of \
                 `nonlinear`, `solver_limit`, `boundary`, `performance`",
                None,
            ),
        );
    }

    /// A `#[rationale(kind = K, hash = "..", "explanation")]` (ADR-0029 §1):
    /// `kind` from the closed list, one non-empty explanation, `hash` a
    /// string the tools write (E1002).
    fn check_rationale(&mut self, a: &Attr) {
        let mut kind = None;
        let mut kind_written = false;
        let mut text = None;
        let mut bad = Vec::new();
        for arg in &a.args {
            match arg {
                AttrArg::Pair(k, v) if k.name == "kind" => {
                    kind_written = true;
                    match &**v {
                        AttrArg::Ident(i) if RATIONALE_KINDS.contains(&i.name.as_str()) => {
                            if kind.replace(i.name.clone()).is_some() {
                                bad.push("`kind` is given twice".to_string());
                            }
                        }
                        _ => bad.push(format!(
                            "`kind` is one of {}",
                            RATIONALE_KINDS.map(|k| format!("`{k}`")).join(", ")
                        )),
                    }
                }
                AttrArg::Pair(k, v) if k.name == "hash" => {
                    if !matches!(&**v, AttrArg::Str(..)) {
                        bad.push("`hash` is a string (the tools write it)".into());
                    }
                }
                AttrArg::Pair(k, _) => bad.push(format!("unknown key `{}`", k.name)),
                AttrArg::Str(t, _) => {
                    if t.trim().is_empty() {
                        bad.push("the explanation is empty".into());
                    }
                    if text.replace(t.clone()).is_some() {
                        bad.push("one explanation, as one string".into());
                    }
                }
                AttrArg::Ident(i) => bad.push(format!("`{}` needs a key (`kind = ..`)", i.name)),
            }
        }
        if !kind_written {
            bad.push("`kind = ..` is missing".into());
        }
        if text.is_none() {
            bad.push("the explanation (a string) is missing".into());
        }
        if !bad.is_empty() {
            self.diags.push(
                Diag::new(
                    "E1002",
                    a.span,
                    format!("malformed rationale: {}", bad.join("; ")),
                )
                .fix(
                    "write `#[rationale(kind = K, \"why the fact holds\")]`, `K` one of \
                         `nonlinear`, `solver_limit`, `boundary`, `performance`",
                    None,
                ),
            );
        }
    }

    fn check_contract(&mut self, cx: &mut FnCtx, e: &Expr, ensures: bool) {
        let mode = Mode::Spec { allow_old: ensures };
        self.in_contract = true;
        let t = self.expr(cx, e, Some(&TypeKind::Bool), mode);
        self.in_contract = false;
        // A clause is a `bool` (found by the conformance suite: an integer clause reached the solver).
        self.expect_ty(&t, &TypeKind::Bool, e.span);
        let named = match &e.kind {
            ExprKind::Call { path, .. } => self
                .resolve(path, &cx.mod_path)
                .and_then(|p| self.fns.get(&p).cloned()),
            _ => None,
        };
        match named {
            Some(sig) if sig.kind == FnKind::Spec && sig.ret == TypeKind::Bool => {
                if sig.vacuous {
                    self.err(
                        "E0502",
                        e.span,
                        format!("`{}` is the constant `true`; it states nothing", sig.path),
                    );
                }
            }
            // A clause without a quantifier is an expression (ADR-0095 A2);
            // one with a quantifier is the unit of triggers and reuse, a
            // named predicate.
            _ => {
                if t != TypeKind::Error && crate::ast::has_quant(e) {
                    self.diags.push(
                        Diag::new(
                            "E0501",
                            e.span,
                            "a contract clause with a quantifier is not a named predicate",
                        )
                        .fix(
                            "move the quantified condition into `spec fn name(..) -> bool { .. }` and call it here",
                            None,
                        ),
                    );
                }
            }
        }
    }

    fn declare(
        &mut self,
        cx: &mut FnCtx,
        name: &Ident,
        ty: TypeKind,
        mutable: bool,
        is_param: bool,
    ) {
        // A name may not hide a visible one (a parameter, an outer local,
        // the result); disjoint scopes may reuse a name with its type
        // (ADR-0095 A3): the locals' table has one type per name.
        let value =
            crate::consts::lookup(&self.consts, std::slice::from_ref(&name.name), &cx.mod_path);
        let hides = Self::lookup(cx, &name.name).is_some() || cx.reserved.contains(&name.name);
        let other = if cx.all_names.contains_key(&name.name) {
            self.locals
                .get(&cx.path)
                .and_then(|m| m.get(&name.name))
                .filter(|t| **t != ty)
                .cloned()
        } else {
            None
        };
        let first = cx.all_names.get(&name.name).copied();
        let said = if let Some(c) = value {
            let message = format!("`{}` hides the constant `{c}`", name.name);
            Some((message, "choose a new name", None))
        } else if hides {
            let message = format!("`{}` hides a visible name of this function", name.name);
            Some((message, "choose a new name", first))
        } else {
            let message = |t| {
                let (n, t) = (&name.name, ty_str(t));
                format!("`{n}` is bound elsewhere in this function with type `{t}`")
            };
            let help = "choose a new name: a name has one type in a function";
            other.as_ref().map(|t| (message(t), help, first))
        };
        match said {
            Some((message, help, first)) => {
                let mut d = Diag::new("E0303", name.span, message).fix(help, None);
                d.first = first;
                self.diags.push(d);
            }
            None => {
                cx.all_names.insert(name.name.clone(), name.span);
            }
        }
        self.locals
            .entry(cx.path.clone())
            .or_default()
            .insert(name.name.clone(), ty.clone());
        cx.scopes.last_mut().unwrap().insert(
            name.name.clone(),
            Local {
                ty,
                mutable,
                is_param,
            },
        );
    }

    fn lookup(cx: &FnCtx, name: &str) -> Option<Local> {
        cx.scopes.iter().rev().find_map(|s| s.get(name).cloned())
    }

    /// E0301 for a local that is not in scope, with the one visible local
    /// closest to it (edit distance at most 2) as the fix.
    /// A reference to a `const` (ADR-0052): its type, the value kept for
    /// the resolved program. A `const` that did not evaluate is an error
    /// already: its references are too.
    fn const_ref(
        &mut self,
        from: &str,
        path: &[String],
        unit: &str,
        span: Span,
    ) -> Option<TypeKind> {
        let full = crate::consts::lookup(&self.consts, path, unit)?;
        self.const_reads
            .entry(from.to_string())
            .or_default()
            .insert(full.clone());
        let c = self.consts[&full].clone();
        let Some(v) = c.value.clone() else {
            return Some(TypeKind::Error);
        };
        let t = self.const_type(&c);
        if t == TypeKind::Error {
            return Some(t);
        }
        self.const_uses
            .insert((span.file, span.lo, span.hi), (v, t.clone()));
        Some(t)
    }

    /// A `const`'s declared type with its named types resolved (read in
    /// its own unit, outside any function's type parameters).
    fn const_type(&mut self, c: &crate::consts::Const) -> TypeKind {
        if crate::consts::scalar(&c.ty) {
            return c.ty.clone();
        }
        let saved = std::mem::take(&mut self.tparams);
        let t = Type {
            kind: c.ty.clone(),
            span: Span::default(),
        };
        let t = self.canon(&t, &c.unit, false);
        self.tparams = saved;
        if self.holds_values(&t, &mut BTreeSet::new()) {
            t
        } else {
            TypeKind::Error
        }
    }

    /// Whether `t` holds only values (ADR-0052 §2): integers, `bool`,
    /// `char`, and arrays, structs and enums of them.
    fn holds_values(&self, t: &TypeKind, seen: &mut BTreeSet<String>) -> bool {
        match t {
            TypeKind::Int(_) | TypeKind::Bool | TypeKind::Char => true,
            TypeKind::Array(e, _) => self.holds_values(&e.kind, seen),
            TypeKind::Named { path, args } => {
                if !args.iter().all(|a| self.holds_values(&a.kind, seen)) {
                    return false;
                }
                let full = path.join("::");
                if full == "Option" || full == "Result" {
                    return true;
                }
                let Some(a) = self.adts.get(&full) else {
                    return false;
                };
                if !seen.insert(full.clone()) {
                    return true;
                }
                let sub: BTreeMap<String, TypeKind> = a
                    .generics
                    .iter()
                    .map(|g| g.name.clone())
                    .zip(args.iter().map(|x| x.kind.clone()))
                    .collect();
                let parts: Vec<TypeKind> = match &a.kind {
                    AdtKind::Struct(fs) => fs.iter().map(|(_, t)| t.clone()).collect(),
                    AdtKind::Enum(vs) => vs.iter().flat_map(|(_, ps)| ps.clone()).collect(),
                };
                parts
                    .iter()
                    .all(|t| self.holds_values(&subst(t, &sub), seen))
            }
            _ => false,
        }
    }

    /// A `const` (ADR-0052): its type holds only values
    /// (E0437) and its initializer has that type. The evaluator
    /// (`consts::resolve`) has reported what only evaluation finds.
    fn check_const(&mut self, c: &ConstDef, mp: &str) {
        let saved = std::mem::take(&mut self.tparams);
        let t = self.canon(&c.ty, mp, true);
        if t == TypeKind::Error || ty_has_error(&t) {
            self.tparams = saved;
            return;
        }
        // The evaluator ran first (`consts::resolve`); where the checker
        // finds the initializer wrong, its reports there are the checker's
        // alone.
        let inside = |d: &Diag| {
            d.span.file == c.value.span.file
                && d.span.lo >= c.value.span.lo
                && d.span.hi <= c.value.span.hi
        };
        let before = self.diags.items.len();
        let drop_evaluator = |c: &mut Self| {
            let mut k = 0;
            c.diags.items.retain(|d| {
                k += 1;
                k > before || !inside(d) || !matches!(d.code, "E0259" | "E0260" | "E0401")
            });
        };
        if !self.holds_values(&t, &mut BTreeSet::new()) {
            self.diags.push(crate::consts::not_value(&t, c.ty.span));
            drop_evaluator(self);
            self.tparams = saved;
            return;
        }
        let mut cx = FnCtx {
            path: format!("{mp}::{}", c.name.name),
            mod_path: mp.to_string(),
            effect: Effects::PURE,
            scopes: vec![BTreeMap::new()],
            all_names: BTreeMap::new(),
            reserved: BTreeSet::new(),
            forall_depth: 0,
            trigger_depth: 0,
            ret: t.clone(),
            loops: Vec::new(),
            for_vars: BTreeSet::new(),
            ghost: false,
            needs: Vec::new(),
            own: Effects::PURE,
        };
        let got = self.expr(&mut cx, &c.value, Some(&t), Mode::Exec);
        self.expect_ty(&got, &t, c.value.span);
        if self.diags.items[before..]
            .iter()
            .any(|d| d.code.starts_with('E'))
        {
            drop_evaluator(self);
        }
        self.tparams = saved;
    }

    fn unknown_local(&mut self, cx: &FnCtx, name: &str, span: Span) {
        let mut d = Diag::new("E0301", span, format!("unknown name `{name}`"));
        if cx.for_vars.contains(name) {
            d = d.fix(
                "a `for` variable lives only in its loop; keep what you need in a local declared before it",
                None,
            );
        } else if let Some(near) = closest(name, cx.scopes.iter().flat_map(|s| s.keys())) {
            d = d.fix(format!("did you mean `{near}`?"), Some(near));
        }
        self.diags.push(d);
    }

    /// E0401 with the fix `*e` when `e` is a `&T` / `&mut T` given where a
    /// struct or enum `T` is expected (`moved(old(self), ..)`).
    /// Whether it reported.
    fn deref_fix(&mut self, found: &TypeKind, want: &TypeKind, e: &Expr) -> bool {
        let TypeKind::Ref { inner, .. } = found else {
            return false;
        };
        if inner.kind != *want || !matches!(want, TypeKind::Named { .. }) {
            return false;
        }
        let r = format!("*{}", crate::fmt::expr_text(e));
        self.diags.push(
            Diag::new(
                "E0401",
                e.span,
                format!("expected `{}`, found `{}`", ty_str(want), ty_str(found)),
            )
            .fix(format!("pass the value: `{r}`"), Some(r)),
        );
        true
    }

    fn expect_ty(&mut self, found: &TypeKind, want: &TypeKind, span: Span) {
        if self.spec_widen && widens(found, want) {
            return;
        }
        // A type that holds an error was reported where the error is.
        if ty_has_error(found) || ty_has_error(want) {
            return;
        }
        if found != want
            && *found != TypeKind::Error
            && *want != TypeKind::Error
            && *found != TypeKind::Never
        {
            let d = Diag::new(
                "E0401",
                span,
                format!("expected `{}`, found `{}`", ty_str(want), ty_str(found)),
            );
            // A binding of a `match` on a reference refers to its payload.
            let d = match found {
                TypeKind::Ref { inner, .. } if inner.kind == *want => {
                    d.fix("read the value it refers to: `*x`", None)
                }
                // Integers convert explicitly (ADR-0028): no implicit widening.
                TypeKind::Int(_) if is_int(want) => {
                    let w = ty_str(want);
                    let fix = if self.spec_widen {
                        // A conversion there is E0513.
                        format!(
                            "pass the value through a `spec fn` whose parameter is `{w}`: it takes every integer type"
                        )
                    } else if conv_obligation(found, want) {
                        format!(
                            "convert: `x as {w}` (its range is a proof obligation)"
                        )
                    } else {
                        format!("convert: `x as {w}` (every value fits)")
                    };
                    d.fix(fix, None)
                }
                // ADR-0061 §4: integers convert to `f64` explicitly, and
                // `f64` does not convert to integers.
                TypeKind::Int(_) if *want == TypeKind::F64 => d.fix(
                    "convert: `f64::from(x)` (exact; a 64-bit integer has the obligation `|x| <= 2^53`)",
                    None,
                ),
                TypeKind::F64 if is_int(want) => d.fix(
                    "`f64` does not convert to an integer type (ADR-0061 §4, open question 1)",
                    None,
                ),
                _ => d,
            };
            self.diags.push(d);
        }
    }

    // ---------- blocks and statements ----------

    fn block(
        &mut self,
        cx: &mut FnCtx,
        b: &Block,
        expected: Option<&TypeKind>,
        mode: Mode,
    ) -> TypeKind {
        cx.scopes.push(BTreeMap::new());
        for s in &b.stmts {
            self.stmt(cx, s, mode);
        }
        let t = match &b.tail {
            Some(e) => self.expr(cx, e, expected, mode),
            // A block whose statements do not all finish has type `!`
            // (`{ return 1; }`).
            None if b.stmts.iter().any(|s| {
                matches!(s, Stmt::Expr(e) if self.types.get(&(e.span.file, e.span.lo, e.span.hi)) == Some(&TypeKind::Never))
            }) =>
            {
                TypeKind::Never
            }
            None => TypeKind::Unit,
        };
        cx.scopes.pop();
        t
    }

    fn stmt(&mut self, cx: &mut FnCtx, s: &Stmt, mode: Mode) {
        match s {
            // Rust habit: destructuring. The field types make the fix.
            Stmt::LetFields {
                path: _,
                fields,
                init,
                span,
            } => {
                let it = self.expr(cx, init, None, mode);
                let decl = self.struct_fields(&it);
                let mut lets = Vec::new();
                for f in fields {
                    let t = decl
                        .as_ref()
                        .and_then(|(_, fs)| fs.iter().find(|(n, _)| *n == f.name))
                        .map(|(_, t)| t.clone());
                    if let (Some(t), ExprKind::Var(v)) = (&t, &init.kind) {
                        lets.push(format!(
                            "let {}: {} = {}.{};",
                            f.name,
                            ty_str(t),
                            v.name,
                            f.name
                        ));
                    }
                    self.declare(cx, f, t.unwrap_or(TypeKind::Error), false, false);
                }
                let mut d = Diag::new("E0230", *span, "destructuring `let` is not allowed");
                d = if lets.len() == fields.len() {
                    d.fix("read each field into its own `let`", Some(lets.join(" ")))
                } else {
                    d.fix(
                        "read each field into its own `let`: `let x: T = p.x;`",
                        None,
                    )
                };
                self.diags.push(d);
            }
            Stmt::Let {
                mutable,
                name,
                ty_missing: true,
                init,
                ..
            } => {
                // Rust habit: infer the type only to offer it as the fix.
                let t = self.expr(cx, init, None, mode);
                // A bare integer literal or `Vec::new()` says little: the
                // fix takes the type from the local's first use (`settle_lets`).
                let literal = match &init.kind {
                    ExprKind::Int(..) => true,
                    ExprKind::Unary(UnOp::Neg, x) => matches!(x.kind, ExprKind::Int(..)),
                    _ => false,
                };
                let vec_new = matches!(&init.kind, ExprKind::Call { path, args, .. }
                    if path.len() == 2 && path[0].name == "Vec"
                        && ((path[1].name == "new" && args.is_empty())
                            || (path[1].name == "with_capacity" && args.len() == 1)));
                if literal || vec_new {
                    self.open_lets.push((name.clone(), vec_new));
                }
                let mut d = Diag::new(
                    "E0201",
                    name.span,
                    format!("`let {}` requires an explicit type", name.name),
                );
                d = if t == TypeKind::Error {
                    d.fix("add `: T` after the name", None)
                } else {
                    let r = format!("{}: {}", name.name, ty_str(&t));
                    d.fix(format!("write `{r}`"), Some(r))
                };
                self.diags.push(d);
                self.declare(cx, name, t, *mutable, false);
            }
            Stmt::Let {
                mutable,
                name,
                ty,
                init,
                ..
            } => {
                self.check_value_type(ty, "local variable type");

                if *mutable && mode == Mode::Ghost {
                    self.ghost_violation(
                        name.span,
                        "`let mut`",
                        "bind the value with `let`: ghost values do not change",
                    );
                } else if *mutable && mode != Mode::Exec {
                    self.err(
                        "E0503",
                        name.span,
                        "`let mut` is not allowed in a specification",
                    );
                }
                let lty = self.canon(ty, &cx.mod_path.clone(), true);
                // `let w: T = v;` types an untyped `v` (`settle_lets`).
                if let ExprKind::Var(v) = &init.kind {
                    self.typed_uses
                        .push((v.name.clone(), init.span.lo, lty.clone()));
                }
                let t = self.expr(cx, init, Some(&lty), mode.operand());
                if !self.deref_fix(&t, &lty, init) {
                    // In a specification it widens, as a result does (ADR-0099).
                    let widen = std::mem::replace(&mut self.spec_widen, mode != Mode::Exec);
                    self.expect_ty(&t, &lty, init.span);
                    self.spec_widen = widen;
                }
                self.declare(cx, name, lty, *mutable, false);
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                if mode == Mode::Ghost {
                    self.ghost_violation(
                        *span,
                        "assignment",
                        "ghost code proves facts about the state; assign outside the `proof` block",
                    );
                } else if mode != Mode::Exec {
                    self.err(
                        "E0503",
                        *span,
                        "assignment is not allowed in a specification",
                    );
                }
                let tt = self.place(cx, target);
                // The target's type, for the move check (`moves.rs`).
                self.types.insert(
                    (target.span.file, target.span.lo, target.span.hi),
                    tt.clone(),
                );
                let vt = self.expr(cx, value, Some(&tt), mode);
                self.expect_ty(&vt, &tt, value.span);
            }
            Stmt::While {
                label,
                cond,
                invariants,
                decreases,
                body,
                span,
            } => {
                if mode == Mode::Ghost {
                    self.ghost_loop(*span);
                } else if mode != Mode::Exec {
                    self.spec_loop(*span);
                }
                let ct = self.expr(cx, cond, Some(&TypeKind::Bool), mode.operand());
                self.expect_ty(&ct, &TypeKind::Bool, cond.span);
                let missing = Span {
                    hi: cond.span.hi,
                    ..*span
                };
                self.loop_clauses(cx, invariants, decreases.as_ref(), missing, "while");
                cx.loops.push(LoopCx {
                    label: label.as_ref().map(|l| l.name.clone()),
                    is_loop: false,
                    value: None,
                });
                let bt = self.block(cx, body, Some(&TypeKind::Unit), mode);
                cx.loops.pop();
                self.expect_ty(&bt, &TypeKind::Unit, body.span);
            }
            Stmt::For {
                label,
                var,
                lo,
                hi,
                invariants,
                body,
                span,
                ..
            } => {
                if mode == Mode::Ghost {
                    self.ghost_loop(*span);
                } else if mode != Mode::Exec {
                    self.spec_loop(*span);
                }
                let mode_in = mode;
                let mode = mode.operand();
                // The bounds share one integer type (a literal takes the
                // other's), evaluated once before the loop.
                let (lt, ht) = if untyped_literal(lo) && !untyped_literal(hi) {
                    let ht = self.expr(cx, hi, None, mode);
                    let want = Some(&ht).filter(|t| is_int(t));
                    (self.expr(cx, lo, want, mode), ht)
                } else {
                    let lt = self.expr(cx, lo, None, mode);
                    let want = Some(&lt).filter(|t| is_int(t));
                    (lt.clone(), self.expr(cx, hi, want, mode))
                };
                if !is_int(&lt) && lt != TypeKind::Error {
                    self.diags.push(
                        Diag::new(
                            "E0401",
                            lo.span,
                            format!("a `for` range is of integers, found `{}`", ty_str(&lt)),
                        )
                        .fix("loop over integer bounds and index with them", None),
                    );
                }
                if is_int(&lt) && is_int(&ht) && lt != ht {
                    self.diags.push(
                        Diag::new(
                            "E0401",
                            hi.span,
                            format!(
                                "the ends of a `for` range have one type: `{}` and `{}`",
                                ty_str(&lt),
                                ty_str(&ht)
                            ),
                        )
                        .fix(format!("convert one end: `.. as {}`", ty_str(&lt)), None),
                    );
                } else {
                    self.expect_ty(&ht, &lt, hi.span);
                }
                // The variable is local to the loop and not assigned in it.
                cx.scopes.push(BTreeMap::new());
                self.declare(cx, var, lt, false, false);
                cx.for_vars.insert(var.name.clone());
                for inv in invariants {
                    let t = self.expr(
                        cx,
                        inv,
                        Some(&TypeKind::Bool),
                        Mode::Spec { allow_old: true },
                    );
                    self.expect_ty(&t, &TypeKind::Bool, inv.span);
                }
                cx.loops.push(LoopCx {
                    label: label.as_ref().map(|l| l.name.clone()),
                    is_loop: false,
                    value: None,
                });
                let bt = self.block(cx, body, Some(&TypeKind::Unit), mode_in);
                cx.loops.pop();
                cx.scopes.pop();
                self.expect_ty(&bt, &TypeKind::Unit, body.span);
            }
            // `assert(e) by (bit_vector);` is a statement wherever `assert`
            // is: executable code, a `proof` block and a `proof fn` body
            // (ADR-0048 §4, as in Verus).
            Stmt::Assert { cond, by, span } => {
                if mode != Mode::Exec && mode != Mode::Ghost {
                    self.diags.push(
                        Diag::new("E0503", *span, "`assert` is not allowed in a specification")
                            .fix(
                                "an assertion is a statement of code, a `proof` block or a `proof fn`; a fact about a specification is a `proof fn`'s `ensures`",
                                None,
                            ),
                    );
                }
                let t = self.expr(
                    cx,
                    cond,
                    Some(&TypeKind::Bool),
                    Mode::Spec { allow_old: true },
                );
                self.expect_ty(&t, &TypeKind::Bool, cond.span);
                if by.is_some() && t == TypeKind::Bool {
                    self.bit_vector_terms(cond, &mut Vec::new());
                }
            }
            Stmt::Assume {
                cond,
                rationale,
                span,
            } => self.assume_stmt(cx, cond, rationale.as_ref(), *span, mode),
            Stmt::Expr(e) => {
                self.expr(cx, e, None, mode);
            }
            // `proof { .. }` (ADR-0062 §1): ghost statements in executable
            // code. Its `let`s are local to it, so no ghost value reaches
            // executable code.
            Stmt::Proof { body, span } => {
                match mode {
                    Mode::Exec => {}
                    Mode::Ghost => self.ghost_violation(
                        *span,
                        "a `proof` block",
                        "this is ghost code already: write the statements without `proof { .. }`",
                    ),
                    Mode::Spec { .. } => self.diags.push(
                        Diag::new(
                            "E0503",
                            *span,
                            "a `proof` block is not allowed in a specification",
                        )
                        .fix(
                            "call lemmas from a `proof { .. }` block of executable code, or from a `proof fn`",
                            None,
                        ),
                    ),
                }
                let ghost = std::mem::replace(&mut cx.ghost, true);
                let t = self.block(cx, body, Some(&TypeKind::Unit), Mode::Ghost);
                cx.ghost = ghost;
                self.expect_ty(&t, &TypeKind::Unit, body.span);
            }
        }
    }

    /// E0257 for a loop in ghost code.
    fn ghost_loop(&mut self, span: Span) {
        self.ghost_violation(
            span,
            "a loop",
            "prove by induction: a recursive `proof fn` with `decreases`",
        );
    }

    /// E0411: an unsigned value has no negation.
    fn unsigned_negation(&mut self, span: Span, t: &TypeKind) {
        self.diags.push(
            Diag::new(
                "E0411",
                span,
                format!("cannot negate a value of type `{}`", ty_str(t)),
            )
            .fix(
                "an unsigned type has no negative values: use a signed type, or subtract from a larger value",
                None,
            ),
        );
    }

    /// E0503 for a loop in a specification, which is one expression.
    fn spec_loop(&mut self, span: Span) {
        self.diags.push(
            Diag::new("E0503", span, "loops are not allowed in a specification").fix(
                "state the property with `forall`, or with a recursive spec fn and `decreases`",
                None,
            ),
        );
    }

    /// `x?` (ADR-0049 §1): `x` is an `Option` in a function returning an
    /// `Option`, or a `Result` in one returning a `Result` with the same
    /// error type (no implicit conversion, E0241); its type is the payload.
    fn try_expr(&mut self, cx: &mut FnCtx, e: &Expr, x: &Expr, mode: Mode) -> TypeKind {
        if mode != Mode::Exec {
            self.diags.push(
                Diag::new("E0503", e.span, "`?` is not allowed in a specification").fix(
                    "a specification is one expression: test the variant with `match`",
                    None,
                ),
            );
        }
        let xt = self.expr(cx, x, None, mode);
        let Some(kind) = try_variants(&xt) else {
            if !matches!(xt, TypeKind::Error | TypeKind::Never) {
                let fix = match &xt {
                    TypeKind::Ref { inner, .. } if try_variants(&inner.kind).is_some() => {
                        "`?` takes the value itself: `(*x)?` when it is `Copy`, otherwise `match` the reference"
                    }
                    _ => "test the value with `if` or `match` instead",
                };
                self.diags.push(
                    Diag::new(
                        "E0401",
                        x.span,
                        format!(
                            "`?` applies to an `Option` or a `Result`, found `{}`",
                            ty_str(&xt)
                        ),
                    )
                    .fix(fix, None),
                );
            }
            return TypeKind::Error;
        };
        let TypeKind::Named { args, .. } = &xt else {
            unreachable!("try_variants")
        };
        let payload = args[0].kind.clone();
        if mode != Mode::Exec {
            return payload;
        }
        let ret = cx.ret.clone();
        let fix = match (try_variants(&ret), &ret) {
            (Some(k), TypeKind::Named { args: ra, .. }) if k == kind => {
                if kind.0 == "Some" || ra[1].kind == args[1].kind {
                    return payload;
                }
                let (have, want) = (ty_str(&args[1].kind), ty_str(&ra[1].kind));
                (
                    format!("the error type `{have}` of `?` is not the function's `{want}`"),
                    format!(
                        "convert it explicitly: `match` the value and `return Err(..)` with a `{want}`"
                    ),
                )
            }
            _ if ret == TypeKind::Error => return payload,
            _ => (
                format!(
                    "`?` on `{}` returns its `{}` from a function returning `{}`",
                    ty_str(&xt),
                    kind.1,
                    ty_str(&ret)
                ),
                format!(
                    "`?` needs the function to return `{}`; otherwise `match` the value",
                    if kind.0 == "Some" {
                        "Option<..>"
                    } else {
                        "Result<.., E>"
                    }
                ),
            ),
        };
        self.diags
            .push(Diag::new("E0241", e.span, fix.0).fix(fix.1, None));
        payload
    }

    /// The `invariant` and `decreases` clauses of a `while` or `loop`:
    /// `old(a)` in an invariant is `a` on function entry; `decreases` is
    /// required (E0506, reported at `missing`).
    fn loop_clauses(
        &mut self,
        cx: &mut FnCtx,
        invariants: &[Expr],
        decreases: Option<&Expr>,
        missing: Span,
        kw: &str,
    ) {
        for inv in invariants {
            let t = self.expr(
                cx,
                inv,
                Some(&TypeKind::Bool),
                Mode::Spec { allow_old: true },
            );
            self.expect_ty(&t, &TypeKind::Bool, inv.span);
        }
        match decreases {
            Some(d) => {
                let t = self.expr(cx, d, None, Mode::Spec { allow_old: false });
                if !is_int(&t) && t != TypeKind::Error {
                    self.err(
                        "E0401",
                        d.span,
                        format!("`decreases` must be an integer, found `{}`", ty_str(&t)),
                    );
                }
            }
            // A `loop` whose end is decided by input from outside (a
            // `nondet` function reading until the input ends, ADR-0094) may
            // have no measure: it is proved without termination and the map
            // marks the function (`termination: unproved`).
            None if kw == "loop" && cx.effect.contains(Effects::NONDET) => {}
            None => {
                let mut d = Diag::new(
                    "E0506",
                    missing,
                    format!("`{kw}` has no `decreases` clause"),
                );
                d = if kw == "loop" {
                    d.fix(
                        "add `decreases <expr>,` before the loop body; a loop that runs until outside input ends goes in a `nondet` function, where it may have none (its termination is then unproved, ADR-0094)",
                        None,
                    )
                } else {
                    d.fix("add `decreases <expr>,` before the loop body", None)
                };
                self.diags.push(d);
            }
        }
    }

    /// The loop a `break` or `continue` at `span` leaves, by label or the
    /// innermost: its index in `cx.loops` (E0250, E0317 when there is none).
    fn jump_target(
        &mut self,
        cx: &FnCtx,
        label: &Option<Ident>,
        span: Span,
        what: &str,
    ) -> Option<usize> {
        if cx.loops.is_empty() {
            self.diags.push(
                Diag::new("E0250", span, format!("`{what}` outside a loop")).fix(
                    "use it inside a `while`, `for` or `loop`; to leave the function, `return`",
                    None,
                ),
            );
            return None;
        }
        let Some(l) = label else {
            return Some(cx.loops.len() - 1);
        };
        let found = cx
            .loops
            .iter()
            .rposition(|c| c.label.as_deref() == Some(l.name.as_str()));
        if found.is_none() {
            let known: Vec<String> = cx
                .loops
                .iter()
                .filter_map(|c| c.label.as_ref().map(|n| format!("'{n}")))
                .collect();
            let help = if known.is_empty() {
                "label the loop: `'name: while ..`".to_string()
            } else {
                format!("the labels in scope are {}", known.join(", "))
            };
            self.diags.push(
                Diag::new(
                    "E0317",
                    l.span,
                    format!("no loop labeled `'{}` around this", l.name),
                )
                .fix(help, None),
            );
        }
        found
    }

    /// Checks an assignment target and returns its type.
    fn place(&mut self, cx: &mut FnCtx, target: &Expr) -> TypeKind {
        match &target.kind {
            ExprKind::Var(id) => match Self::lookup(cx, &id.name) {
                Some(l) => {
                    if !l.mutable {
                        let fix = if l.is_param {
                            "copy the parameter into a `let mut` local"
                        } else if cx.for_vars.contains(&id.name) {
                            "a `for` variable steps by itself; copy it into a `let mut` local to change the copy"
                        } else {
                            "declare it with `let mut`"
                        };
                        self.diags.push(
                            Diag::new(
                                "E0408",
                                target.span,
                                format!("`{}` is not mutable", id.name),
                            )
                            .fix(fix, None),
                        );
                    }
                    l.ty
                }
                None => {
                    self.unknown_local(cx, &id.name, id.span);
                    TypeKind::Error
                }
            },
            // An element of an array field or of an inner array: `s.w[i] = v`,
            // `p.q.w[i] = v`, `g[i][j] = v`, `b.r[i].c[j] = v`, or of a boxed array: `(*b)[i] = v`. The base's type is recorded for the back ends
            // (assignment targets have none otherwise).
            ExprKind::Index { base, index }
                if matches!(
                    base.kind,
                    ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Deref(_)
                ) =>
            {
                let (bt, writable) = self.place_of(cx, base);
                self.types
                    .insert((base.span.file, base.span.lo, base.span.hi), bt.clone());
                let it = self.expr(cx, index, Some(&TypeKind::Int(IntTy::Usize)), Mode::Exec);
                self.expect_ty(&it, &TypeKind::Int(IntTy::Usize), index.span);
                let Some(elem) = elem_of(&bt).cloned() else {
                    if bt != TypeKind::Error {
                        self.err(
                            "E0407",
                            base.span,
                            format!("type `{}` cannot be indexed", ty_str(&bt)),
                        );
                    }
                    return TypeKind::Error;
                };
                if !writable && bt != TypeKind::Error {
                    self.diags.push(
                        Diag::new("E0408", target.span, "this place cannot be assigned").fix(
                            "assign through a `let mut` local or a `&mut` parameter",
                            None,
                        ),
                    );
                }
                elem
            }
            ExprKind::Index { base, index } => {
                let ExprKind::Var(id) = &base.kind else {
                    self.err(
                        "E0408",
                        target.span,
                        "only elements of a variable, a field or an element can be assigned",
                    );
                    return TypeKind::Error;
                };
                let Some(l) = Self::lookup(cx, &id.name) else {
                    self.unknown_local(cx, &id.name, id.span);
                    return TypeKind::Error;
                };
                let writable = match &l.ty {
                    TypeKind::Array(..) | TypeKind::Vec(_) => l.mutable,
                    TypeKind::Ref { mutable, .. } => *mutable,
                    _ => false,
                };
                let it = self.expr(cx, index, Some(&TypeKind::Int(IntTy::Usize)), Mode::Exec);
                self.expect_ty(&it, &TypeKind::Int(IntTy::Usize), index.span);
                let Some(elem) = elem_of(&l.ty).cloned() else {
                    self.err(
                        "E0407",
                        base.span,
                        format!(
                            "`{}` has type `{}` and cannot be indexed",
                            id.name,
                            ty_str(&l.ty)
                        ),
                    );
                    return TypeKind::Error;
                };
                if !writable {
                    self.err(
                        "E0408",
                        target.span,
                        format!(
                            "elements of `{}` cannot be assigned (`{}`)",
                            id.name,
                            ty_str(&l.ty)
                        ),
                    );
                }
                elem
            }
            ExprKind::Field { .. } | ExprKind::Deref(_) => {
                let (t, writable) = self.place_of(cx, target);
                if !writable && t != TypeKind::Error {
                    self.diags.push(
                        Diag::new("E0408", target.span, "this place cannot be assigned").fix(
                            "assign through a `let mut` local or a `&mut` parameter",
                            None,
                        ),
                    );
                }
                t
            }
            _ => {
                self.err("E0408", target.span, "invalid assignment target");
                TypeKind::Error
            }
        }
    }

    /// The type of a place under a field or `*` target, and whether it can be
    /// written: a `let mut` local, a `&mut` parameter, a writable element.
    fn place_of(&mut self, cx: &mut FnCtx, e: &Expr) -> (TypeKind, bool) {
        let (t, w) = self.place_of_inner(cx, e);
        // The back ends read the types of places too (`&mut **a`).
        self.types
            .entry((e.span.file, e.span.lo, e.span.hi))
            .or_insert_with(|| t.clone());
        (t, w)
    }

    fn place_of_inner(&mut self, cx: &mut FnCtx, e: &Expr) -> (TypeKind, bool) {
        match &e.kind {
            ExprKind::Var(id) => match Self::lookup(cx, &id.name) {
                Some(l) => {
                    let w = match &l.ty {
                        TypeKind::Ref { mutable, .. } => *mutable,
                        _ => l.mutable,
                    };
                    (l.ty, w)
                }
                None => {
                    self.unknown_local(cx, &id.name, id.span);
                    (TypeKind::Error, false)
                }
            },
            ExprKind::Field { base, name } => {
                self.deref_field(e, base, name);
                let (bt, w) = self.place_of(cx, base);
                (self.field_type_of(&bt, name), w)
            }
            ExprKind::Deref(x) => {
                let (t, w) = self.place_of(cx, x);
                match t {
                    TypeKind::Ref { inner, .. } if !matches!(inner.kind, TypeKind::Slice(_)) => {
                        (inner.kind, w)
                    }
                    TypeKind::Box(inner) => (inner.kind, w),
                    TypeKind::Error => (TypeKind::Error, false),
                    other => {
                        self.err(
                            "E0401",
                            e.span,
                            format!(
                                "`*` needs a reference `&T` or `&mut T` or a `Box<T>`, found `{}`",
                                ty_str(&other)
                            ),
                        );
                        (TypeKind::Error, false)
                    }
                }
            }
            ExprKind::Index { base, index } => {
                let (bt, w) = self.place_of(cx, base);
                let it = self.expr(cx, index, Some(&TypeKind::Int(IntTy::Usize)), Mode::Exec);
                self.expect_ty(&it, &TypeKind::Int(IntTy::Usize), index.span);
                match elem_of(&bt) {
                    Some(t) => (t.clone(), w),
                    None => {
                        if bt != TypeKind::Error {
                            self.err(
                                "E0407",
                                base.span,
                                format!("type `{}` cannot be indexed", ty_str(&bt)),
                            );
                        }
                        (TypeKind::Error, false)
                    }
                }
            }
            _ => {
                self.err("E0408", e.span, "invalid assignment target");
                (TypeKind::Error, false)
            }
        }
    }

    /// E0231: `(*p).x` is written `p.x` (fields project through references).
    fn deref_field(&mut self, e: &Expr, base: &Expr, name: &Ident) {
        if let ExprKind::Deref(x) = &base.kind {
            let r = format!("{}.{}", crate::fmt::expr_text(x), name.name);
            self.diags.push(
                Diag::new("E0231", e.span, format!("write `{r}`"))
                    .fix("fields are read through a reference directly", Some(r)),
            );
        }
    }

    /// The struct a type denotes (through one reference and any `Box`es:
    /// `p.x` on `p: &Point` or `p: &Box<Point>`).
    fn struct_fields(&self, t: &TypeKind) -> Option<(String, Vec<(String, TypeKind)>)> {
        let mut t = match t {
            TypeKind::Ref { inner, .. } => &inner.kind,
            t => t,
        };
        while let TypeKind::Box(inner) = t {
            t = &inner.kind;
        }
        let TypeKind::Named { path, .. } = t else {
            return None;
        };
        match self.adts.get(&path.join("::")) {
            Some(
                a @ Adt {
                    kind: AdtKind::Struct(fs),
                    path,
                    ..
                },
            ) => {
                let m = adt_subst(a, t);
                Some((
                    path.clone(),
                    fs.iter()
                        .map(|(n, ft)| (n.clone(), subst(ft, &m)))
                        .collect(),
                ))
            }
            _ => None,
        }
    }

    /// `base.name` for a struct (or a reference to one).
    /// `&v[lo..hi]` for a `&[T]` parameter: `v` an array,
    /// `Vec` or slice of the integer type `T` (read-only), `lo` and `hi`
    /// `usize`. The bounds are an obligation (E0805); the slice is the
    /// elements from `lo` to `hi`.
    #[allow(clippy::too_many_arguments)]
    fn sub_slice_arg(
        &mut self,
        cx: &mut FnCtx,
        a: &Expr,
        base: &Expr,
        lo: &Expr,
        hi: &Expr,
        pm: bool,
        want_elem: &TypeKind,
        want: &str,
        mode: Mode,
    ) {
        let bt = self.expr(cx, base, None, mode);
        let u = TypeKind::Int(IntTy::Usize);
        for x in [lo, hi] {
            let t = self.expr(cx, x, Some(&u), mode);
            self.expect_ty(&t, &u, x.span);
        }
        if bt == TypeKind::Error {
            return;
        }
        let Some(et) = elem_of(&bt).cloned() else {
            self.diags.push(
                Diag::new(
                    "E0401",
                    a.span,
                    format!("expected `{want}`, found a range of `{}`", ty_str(&bt)),
                )
                .fix(
                    "a range argument `&v[lo..hi]` is of an array, a `Vec` or a slice",
                    None,
                ),
            );
            return;
        };
        if !is_int(&et) {
            self.diags.push(
                Diag::new(
                    "E0409",
                    a.span,
                    format!("a part of a slice of `{}` is not passed", ty_str(&et)),
                )
                .fix(
                    "a range argument `&v[lo..hi]` is of integers; pass the whole slice and the bounds",
                    None,
                ),
            );
            return;
        }
        if pm || et != *want_elem {
            self.diags.push(
                Diag::new(
                    "E0401",
                    a.span,
                    format!("expected `{want}`, found `&[{}]` (read-only)", ty_str(&et)),
                )
                .fix(
                    "a range argument `&v[lo..hi]` is a shared slice of the elements' type",
                    None,
                ),
            );
            return;
        }
        let k = |e: &Expr| (e.span.file, e.span.lo, e.span.hi);
        if let ExprKind::Ref { expr, .. } = &a.kind {
            self.types.insert(k(expr), TypeKind::Slice(mk(et.clone())));
        }
        self.types.insert(
            k(a),
            TypeKind::Ref {
                mutable: false,
                inner: mk(TypeKind::Slice(mk(et))),
            },
        );
    }

    /// E0436: a `std::process::Child` built or read by hand (ADR-0091 §2:
    /// its fields are the runtime's handles).
    fn child_by_hand(&mut self, span: Span) {
        self.diags.push(
            Diag::new(
                "E0436",
                span,
                "a `std::process::Child` is not built or read by its fields",
            )
            .fix(
                "get one from `std::process::spawn(prog, args.as_slice(), std::process::Stdio::Inherit)` and use its methods: `write_all`, `read_line`, `id`, `wait`",
                None,
            ),
        );
    }

    fn field_type_of(&mut self, bt: &TypeKind, name: &Ident) -> TypeKind {
        if *bt == TypeKind::Error {
            return TypeKind::Error;
        }
        if is_child(bt) {
            self.child_by_hand(name.span);
            return TypeKind::Error;
        }
        match self.struct_fields(bt) {
            Some((path, fs)) => match fs.iter().find(|(n, _)| *n == name.name) {
                Some((_, t)) => t.clone(),
                None => {
                    let mut d = Diag::new(
                        "E0306",
                        name.span,
                        format!("`{path}` has no field `{}`", name.name),
                    );
                    let names: Vec<String> = fs.iter().map(|(n, _)| n.clone()).collect();
                    if let Some(near) = closest(&name.name, names.iter()) {
                        d = d.fix(format!("did you mean `{near}`?"), Some(near));
                    } else {
                        d = d.fix(format!("fields of `{path}`: {}", names.join(", ")), None);
                    }
                    self.diags.push(d);
                    TypeKind::Error
                }
            },
            None => {
                let fix = if matches!(bt, TypeKind::Named { .. }) {
                    "enum values have no fields: `match` the variants"
                } else {
                    "only structs have fields"
                };
                self.diags.push(
                    Diag::new(
                        "E0306",
                        name.span,
                        format!("`{}` has no field `{}`", ty_str(bt), name.name),
                    )
                    .fix(fix, None),
                );
                TypeKind::Error
            }
        }
    }

    /// E0214 for a path whose first segment a `use` of unit `mp` imports:
    /// the fix writes the imported full path in its place.
    fn imported(&mut self, path: &[&str], span: Span, mp: &str) -> bool {
        let Some(text) = self.import_text(path, mp) else {
            return false;
        };
        self.diags.push(
            Diag::new(
                "E0214",
                span,
                format!("`{}` comes from a `use`", path.join("::")),
            )
            .fix(format!("write `{text}`"), Some(text)),
        );
        true
    }

    /// The full path for `path` when its first segment comes from a `use`
    /// of unit `mp`.
    fn import_text(&self, path: &[&str], mp: &str) -> Option<String> {
        let mut text = self.imports.get(mp)?.get(path[0])?.clone();
        for seg in &path[1..] {
            text.push_str("::");
            text.push_str(seg);
        }
        Some(text)
    }

    /// E0305 for a type name, with the nearest type of unit `mp` as the fix.
    fn unknown_type(&self, name: &str, span: Span, mp: &str) -> Diag {
        if name == "Self" {
            let d = Diag::new(
                "E0305",
                span,
                "`Self` names the implementing type only in a trait declaration",
            );
            return match &self.self_head {
                Some((_, t)) => d.fix(format!("write `{t}`"), Some(t.clone())),
                None => d.fix("write the type", None),
            };
        }
        let segs: Vec<&str> = name.split("::").collect();
        if let Some(text) = self.import_text(&segs, mp) {
            return Diag::new("E0214", span, format!("`{name}` comes from a `use`"))
                .fix(format!("write `{text}`"), Some(text));
        }
        let mut d = Diag::new("E0305", span, format!("unknown type `{name}`"));
        let local: Vec<String> = self
            .adts
            .keys()
            .filter_map(|k| k.strip_prefix(&format!("{mp}::")).map(String::from))
            .filter(|k| !k.contains("::"))
            .collect();
        if let Some(near) = closest(name, local.iter()) {
            d = d.fix(format!("did you mean `{near}`?"), Some(near));
        } else if !name.contains("::") {
            d = d.fix(
                "types of other units are named by full path, e.g. `unit::Point`",
                None,
            );
        }
        d
    }

    /// The full path of a type named by `segs` from unit `mp`.
    fn type_path(&self, segs: &[Ident], mp: &str) -> Option<String> {
        let name = segs
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        let local = format!("{mp}::{name}");
        if segs.len() == 1 && self.adts.contains_key(&local) {
            return Some(local);
        }
        self.adts.contains_key(&name).then_some(name)
    }

    /// `T::V` / `unit::T::V`: (enum path, variant index, payload types).
    fn variant(&self, segs: &[Ident], mp: &str) -> Option<(String, usize, Vec<TypeKind>)> {
        let (v, ty) = segs.split_last()?;
        if ty.is_empty() {
            return None;
        }
        let tp = self.type_path(ty, mp)?;
        let AdtKind::Enum(vs) = &self.adts[&tp].kind else {
            return None;
        };
        let k = vs.iter().position(|(n, _)| *n == v.name)?;
        Some((tp, k, vs[k].1.clone()))
    }

    /// `Option::V` / `Result::V` for a built-in variant `V` of that type.
    fn builtin_path(segs: &[Ident]) -> bool {
        segs.len() == 2
            && matches!(
                (segs[0].name.as_str(), segs[1].name.as_str()),
                ("Option", "Some" | "None") | ("Result", "Ok" | "Err")
            )
    }

    /// E0221: the built-in variants are written bare (ADR-0026 §3).
    fn builtin_by_path(&mut self, segs: &[Ident]) {
        let v = &segs[1].name;
        self.diags.push(
            Diag::new(
                "E0221",
                segs[0].span.to(segs[1].span),
                format!("write `{v}`, not `{}::{v}`", segs[0].name),
            )
            .fix(format!("`{v}` is a built-in name"), Some(v.clone())),
        );
    }

    /// Whether `segs` without its last segment names an enum.
    fn enum_prefix(&self, segs: &[Ident], mp: &str) -> bool {
        segs.len() > 1
            && self
                .type_path(&segs[..segs.len() - 1], mp)
                .is_some_and(|tp| matches!(self.adts[&tp].kind, AdtKind::Enum(_)))
    }

    /// A variant value: `T::V` (no payload) or `T::V(a, ..)`.
    fn variant_value(
        &mut self,
        cx: &mut FnCtx,
        segs: &[Ident],
        args: &[Expr],
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let Some((tp, _, payload)) = self.variant(segs, &cx.mod_path) else {
            // Not a variant: an enum with no such variant, or an unknown type.
            let (v, ty) = segs.split_last().unwrap();
            match self.type_path(ty, &cx.mod_path) {
                Some(tp) => {
                    let names: Vec<String> = match &self.adts[&tp].kind {
                        AdtKind::Enum(vs) => vs.iter().map(|(n, _)| n.clone()).collect(),
                        AdtKind::Struct(_) => Vec::new(),
                    };
                    let mut d = Diag::new(
                        "E0307",
                        v.span,
                        format!("`{tp}` has no variant `{}`", v.name),
                    );
                    if let Some(near) = closest(&v.name, names.iter()) {
                        d = d.fix(format!("did you mean `{near}`?"), Some(near));
                    } else if names.is_empty() {
                        d = d.fix(
                            format!(
                                "`{tp}` is a struct: build it with `{} {{ .. }}`",
                                ty.last().unwrap().name
                            ),
                            None,
                        );
                    } else {
                        d = d.fix(format!("variants of `{tp}`: {}", names.join(", ")), None);
                    }
                    self.diags.push(d);
                }
                None => {
                    let name = ty
                        .iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join("::");
                    let d = self.unknown_type(
                        &name,
                        ty[0].span.to(ty[ty.len() - 1].span),
                        &cx.mod_path,
                    );
                    self.diags.push(d);
                }
            }
            for a in args {
                self.expr(cx, a, None, mode);
            }
            return TypeKind::Error;
        };
        if args.len() != payload.len() {
            let tys: Vec<String> = payload.iter().map(ty_str).collect();
            self.diags.push(
                Diag::new(
                    "E0405",
                    span,
                    format!(
                        "`{}` takes {} value(s), found {}",
                        segs.last().unwrap().name,
                        payload.len(),
                        args.len()
                    ),
                )
                .fix(format!("the payload is `({})`", tys.join(", ")), None),
            );
        }
        let ps = self.adts[&tp].generics.clone();
        let mut tm = self.expected_args(&tp, expected);
        let slots: Vec<(&Expr, TypeKind)> = args.iter().zip(payload).collect();
        self.check_slots(cx, &ps, &mut tm, &slots, mode);
        if ps.is_empty() {
            return TypeKind::Named {
                path: tp.split("::").map(String::from).collect(),
                args: Vec::new(),
            };
        }
        let v = Self::path_text(segs);
        self.instance(&tp, &tm, &format!("`{v}`"), span)
    }

    /// `Some(x)`, `None`, `Ok(x)`, `Err(e)`: the type comes from the expected
    /// one (`Some(x)` alone is `Option<type of x>`).
    fn builtin_variant(
        &mut self,
        cx: &mut FnCtx,
        name: &str,
        args: &[Expr],
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let arity = usize::from(name != "None");
        if args.len() != arity {
            self.err(
                "E0405",
                span,
                format!("`{name}` takes {arity} value(s), found {}", args.len()),
            );
        }
        let want = match (name, expected) {
            ("Some" | "None", Some(TypeKind::Named { path, args: ta })) if path == &["Option"] => {
                Some((
                    expected.unwrap().clone(),
                    ta.first().map(|t| t.kind.clone()),
                ))
            }
            ("Ok" | "Err", Some(TypeKind::Named { path, args: ta })) if path == &["Result"] => {
                let k = usize::from(name == "Err");
                Some((expected.unwrap().clone(), ta.get(k).map(|t| t.kind.clone())))
            }
            _ => None,
        };
        match want {
            Some((whole, Some(inner))) => {
                for a in args {
                    let at = self.expr(cx, a, Some(&inner), mode);
                    self.expect_ty(&at, &inner, a.span);
                }
                whole
            }
            _ if name == "Some" && args.len() == 1 => {
                let at = self.expr(cx, &args[0], None, mode);
                if at == TypeKind::Error {
                    return TypeKind::Error;
                }
                TypeKind::Named {
                    path: vec!["Option".into()],
                    args: vec![Type {
                        kind: at,
                        span: Span::default(),
                    }],
                }
            }
            _ => {
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                self.diags.push(
                    Diag::new("E0424", span, format!("the type of `{name}` is not known here"))
                        .fix("give it a type: `let o: Option<i64> = None;`, or pass it where the type is written", None),
                );
                TypeKind::Error
            }
        }
    }

    /// The variants a `match` on a `t` value covers, in declaration order:
    /// (type path, variants). `Option` is `None, Some`, `Result` is `Ok, Err`.
    fn match_variants(&self, t: &TypeKind) -> Option<(String, Vec<VariantSig>)> {
        let TypeKind::Named { path, args } = t else {
            return None;
        };
        match (path.as_slice(), args.as_slice()) {
            ([o], [a]) if o == "Option" => Some((
                "Option".into(),
                vec![
                    ("None".into(), Vec::new()),
                    ("Some".into(), vec![a.kind.clone()]),
                ],
            )),
            ([r], [a, b]) if r == "Result" => Some((
                "Result".into(),
                vec![
                    ("Ok".into(), vec![a.kind.clone()]),
                    ("Err".into(), vec![b.kind.clone()]),
                ],
            )),
            _ => match self.adts.get(&path.join("::")) {
                Some(
                    a @ Adt {
                        kind: AdtKind::Enum(vs),
                        path,
                        ..
                    },
                ) => {
                    let m = adt_subst(a, t);
                    Some((
                        path.clone(),
                        vs.iter()
                            .map(|(n, ps)| (n.clone(), ps.iter().map(|p| subst(p, &m)).collect()))
                            .collect(),
                    ))
                }
                _ => None,
            },
        }
    }

    /// How a variant is written from unit `mp`: `Some`, `Shape::Dot`,
    /// `geo::Shape::Dot`.
    fn variant_text(tp: &str, v: &str, mp: &str) -> String {
        if tp == "Option" || tp == "Result" {
            return v.to_string();
        }
        match tp.strip_prefix(mp).and_then(|r| r.strip_prefix("::")) {
            Some(short) if !short.contains("::") => format!("{short}::{v}"),
            _ => format!("{tp}::{v}"),
        }
    }

    /// The variant index an arm pattern names, for a value of enum `tp`.
    fn arm_variant(
        &mut self,
        cx: &FnCtx,
        p: &Pat,
        tp: &str,
        vs: &[VariantSig],
        st: &TypeKind,
    ) -> Option<usize> {
        let names: Vec<String> = vs.iter().map(|(n, _)| n.clone()).collect();
        let (v, mut ty) = p.path.split_last().unwrap();
        if Self::builtin_path(&p.path) {
            self.builtin_by_path(&p.path);
            ty = &[];
        }
        let pt = if ty.is_empty() {
            match v.name.as_str() {
                "Some" | "None" => "Option".to_string(),
                "Ok" | "Err" => "Result".to_string(),
                _ => {
                    // `Dot` alone would bind everything in Rust.
                    let mut d = Diag::new(
                        "E0307",
                        v.span,
                        format!("`{}` is not a variant path", v.name),
                    );
                    if names.contains(&v.name) {
                        d = d.fix(
                            "a user enum variant is written with its type",
                            Some(Self::variant_text(tp, &v.name, &cx.mod_path)),
                        );
                    } else if let Some(near) = closest(&v.name, names.iter()) {
                        d = d.fix(
                            format!(
                                "did you mean `{}`?",
                                Self::variant_text(tp, &near, &cx.mod_path)
                            ),
                            Some(Self::variant_text(tp, &near, &cx.mod_path)),
                        );
                    } else {
                        d = d.fix("a variant pattern is `Type::Variant`", None);
                    }
                    self.diags.push(d);
                    return None;
                }
            }
        } else {
            match self.type_path(ty, &cx.mod_path) {
                Some(pt) => pt,
                None => {
                    let name = ty
                        .iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join("::");
                    let d = self.unknown_type(
                        &name,
                        ty[0].span.to(ty[ty.len() - 1].span),
                        &cx.mod_path,
                    );
                    self.diags.push(d);
                    return None;
                }
            }
        };
        if pt != tp {
            let arms: Vec<String> = vs
                .iter()
                .map(|(n, _)| Self::variant_text(tp, n, &cx.mod_path))
                .collect();
            self.diags.push(
                Diag::new(
                    "E0401",
                    p.span,
                    format!(
                        "this pattern is a `{pt}` variant; the value is `{}`",
                        ty_str(st)
                    ),
                )
                .fix(
                    format!("the variants of `{}`: {}", ty_str(st), arms.join(", ")),
                    None,
                ),
            );
            return None;
        }
        match names.iter().position(|n| *n == v.name) {
            Some(k) => Some(k),
            None => {
                let mut d = Diag::new(
                    "E0307",
                    v.span,
                    format!("`{tp}` has no variant `{}`", v.name),
                );
                if let Some(near) = closest(&v.name, names.iter()) {
                    d = d.fix(format!("did you mean `{near}`?"), Some(near));
                } else {
                    d = d.fix(format!("variants of `{tp}`: {}", names.join(", ")), None);
                }
                self.diags.push(d);
                None
            }
        }
    }

    /// E0224 for a `_ =>` arm and E0225 for `if let`: the fix is the whole
    /// `match`, one arm per variant in declaration order, the wildcard's
    /// body on each variant it stood for.
    #[allow(clippy::too_many_arguments)]
    fn wildcard_arms(
        &mut self,
        cx: &FnCtx,
        scrut: &Expr,
        arms: &[Arm],
        kinds: &[Option<usize>],
        tp: &str,
        vs: &[VariantSig],
        span: Span,
    ) {
        let wild = arms.iter().position(|a| {
            a.pat.origin == PatOrigin::IfLetElse
                || (a.pat.origin == PatOrigin::Written
                    && a.pat.path.len() == 1
                    && a.pat.path[0].name == "_")
        });
        let Some(w) = wild else {
            return;
        };
        let if_let = arms[w].pat.origin == PatOrigin::IfLetElse;
        // Mechanical only when every other arm names its variant.
        let exact = arms
            .iter()
            .zip(kinds)
            .enumerate()
            .all(|(i, (a, k))| i == w || (k.is_some() && a.pat.origin == PatOrigin::Written));
        let text = exact.then(|| {
            let wild_body = crate::fmt::expr_text(&arms[w].body);
            let lines: Vec<String> = (0..vs.len())
                .map(|k| match kinds.iter().position(|x| *x == Some(k)) {
                    Some(i) => format!(
                        "{} => {}",
                        crate::fmt::pat_text(&arms[i].pat),
                        crate::fmt::expr_text(&arms[i].body)
                    ),
                    None => {
                        let vt = Self::variant_text(tp, &vs[k].0, &cx.mod_path);
                        let pat = if vs[k].1.is_empty() {
                            vt
                        } else {
                            format!("{vt}({})", vec!["_"; vs[k].1.len()].join(", "))
                        };
                        format!("{pat} => {wild_body}")
                    }
                })
                .collect();
            format!(
                "match {} {{ {} }}",
                crate::fmt::expr_text(scrut),
                lines.join(", ")
            )
        });
        let d = if if_let {
            Diag::new("E0225", span, "`if let` is not allowed")
        } else {
            Diag::new("E0224", span, "a wildcard arm is not allowed")
        };
        self.diags.push(d.fix(
            if if_let {
                "`match` with one arm per variant"
            } else {
                "one arm per variant, the wildcard's body on each it stood for"
            },
            text,
        ));
    }

    /// `match s { E::A => e0, E::B(x, _) => e1 }`: one arm per variant in
    /// declaration order, each payload position a new name or `_`, arms of
    /// one type (ADR-0026 §3).
    fn match_expr(
        &mut self,
        cx: &mut FnCtx,
        scrut: &Expr,
        arms: &[Arm],
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        // A reference matched (Rust's default binding mode, ADR-0055):
        // `match r` for `r: &E`, `match &place`; each binding is a
        // reference to its payload.
        let st = match &scrut.kind {
            ExprKind::Ref { mutable, expr: x } => {
                if *mutable && mode == Mode::Ghost {
                    self.ghost_violation(
                        scrut.span,
                        "`&mut`",
                        "match the value or `&` it: ghost code does not write",
                    );
                }
                let t = self.expr(cx, x, None, mode.operand());
                let rt = if t == TypeKind::Error {
                    t
                } else {
                    TypeKind::Ref {
                        mutable: *mutable,
                        inner: mk(t),
                    }
                };
                self.types
                    .insert((scrut.span.file, scrut.span.lo, scrut.span.hi), rt.clone());
                rt
            }
            _ => self.expr(cx, scrut, None, mode.operand()),
        };
        let (st, by_ref, by_mut) = match &st {
            TypeKind::Ref { mutable, inner } if self.match_variants(&inner.kind).is_some() => {
                (inner.kind.clone(), true, *mutable)
            }
            _ => (st, false, false),
        };
        // The bindings of a `&mut` match borrow the scrutinee's place: the
        // arms may not name its variable (Rust: a second borrow).
        if by_mut {
            let place = match &scrut.kind {
                ExprKind::Ref { expr, .. } => root_name(expr),
                _ => root_name(scrut),
            };
            if let Some(root) = place {
                for a in arms {
                    if mentions_strict(&a.body, &root) {
                        self.diags.push(
                            Diag::new(
                                "E0410",
                                a.body.span,
                                format!("`{root}` is used while the `match` borrows it"),
                            )
                            .fix("use the bindings of the arm instead", None),
                        );
                    }
                }
            }
        }
        let vs = self.match_variants(&st);
        if vs.is_none() && st != TypeKind::Error {
            let mut d = Diag::new(
                "E0423",
                scrut.span,
                format!("`match` needs an enum value, found `{}`", ty_str(&st)),
            );
            d = match (&st, &scrut.kind) {
                (TypeKind::Ref { inner, .. }, ExprKind::Var(v))
                    if self.match_variants(&inner.kind).is_some() =>
                {
                    d.fix(
                        "match the value the reference points to",
                        Some(format!("*{}", v.name)),
                    )
                }
                _ => d.fix("branch with `if` on a condition", None),
            };
            self.diags.push(d);
        }
        // The variant of each arm (None: wildcard or unresolved) and the
        // types its bindings get.
        let mut kinds: Vec<Option<usize>> = Vec::new();
        let mut bind_tys: Vec<Vec<TypeKind>> = Vec::new();
        let mut wildcard = false;
        let mut unresolved = false;
        for a in arms {
            let p = &a.pat;
            // A wildcard (E0224), the `else` of an `if let` (E0225) or a
            // pattern the parser rejected (E0232): covers the rest.
            if p.origin != PatOrigin::Written || (p.path.len() == 1 && p.path[0].name == "_") {
                wildcard = true;
                kinds.push(None);
                bind_tys.push(Vec::new());
                continue;
            }
            let Some((tp, vs)) = &vs else {
                kinds.push(None);
                bind_tys.push(Vec::new());
                continue;
            };
            let k = self.arm_variant(cx, p, tp, vs, &st);
            let mut tys = Vec::new();
            match k {
                Some(k) => {
                    let payload = &vs[k].1;
                    let vt = Self::variant_text(tp, &vs[k].0, &cx.mod_path);
                    if payload.is_empty() && p.parens {
                        self.diags.push(
                            Diag::new("E0427", p.span, format!("`{vt}` has no payload"))
                                .fix(format!("write `{vt}`"), Some(vt.clone())),
                        );
                    } else if p.binds.len() != payload.len() {
                        let holes = vec!["_"; payload.len()].join(", ");
                        self.diags.push(
                            Diag::new(
                                "E0427",
                                p.span,
                                format!(
                                    "`{vt}` holds {} value(s), the pattern names {}",
                                    payload.len(),
                                    p.binds.len()
                                ),
                            )
                            .fix(
                                "one new name or `_` per payload position",
                                Some(format!("{vt}({holes})")),
                            ),
                        );
                    }
                    tys = if by_ref {
                        payload
                            .iter()
                            .map(|t| TypeKind::Ref {
                                mutable: by_mut,
                                inner: mk(t.clone()),
                            })
                            .collect()
                    } else {
                        payload.clone()
                    };
                }
                None => unresolved = true,
            }
            kinds.push(k);
            bind_tys.push(tys);
        }
        if let Some((tp, vs)) = &vs {
            let mut seen = BTreeSet::new();
            let mut dup = false;
            for (a, k) in arms.iter().zip(&kinds) {
                if let Some(k) = k
                    && !seen.insert(*k)
                {
                    dup = true;
                    let vt = Self::variant_text(tp, &vs[*k].0, &cx.mod_path);
                    self.diags.push(
                        Diag::new("E0426", a.pat.span, format!("a second arm for `{vt}`"))
                            .fix("one arm per variant: merge the two", None),
                    );
                }
            }
            let missing: Vec<String> = (0..vs.len())
                .filter(|k| !seen.contains(k))
                .map(|k| {
                    let vt = Self::variant_text(tp, &vs[k].0, &cx.mod_path);
                    if vs[k].1.is_empty() {
                        vt
                    } else {
                        format!("{vt}({})", vec!["_"; vs[k].1.len()].join(", "))
                    }
                })
                .collect();
            self.wildcard_arms(cx, scrut, arms, &kinds, tp, vs, span);
            if !wildcard && !unresolved && !missing.is_empty() {
                self.diags.push(
                    Diag::new(
                        "E0426",
                        span,
                        format!("`match` misses `{}`", missing.join("`, `")),
                    )
                    .fix(
                        format!("add an arm for each: `{} => ..`", missing.join(" => .., ")),
                        None,
                    ),
                );
            }
            let ks: Vec<usize> = kinds.iter().flatten().copied().collect();
            if !dup && ks.windows(2).any(|w| w[0] > w[1]) {
                let at = kinds
                    .iter()
                    .zip(arms)
                    .scan(None, |prev: &mut Option<usize>, (k, a)| {
                        let out = matches!((*prev, k), (Some(p), Some(k)) if p > *k)
                            .then_some(a.pat.span);
                        if k.is_some() {
                            *prev = *k;
                        }
                        Some(out)
                    })
                    .flatten()
                    .next()
                    .unwrap_or(span);
                let order: Vec<String> = vs
                    .iter()
                    .map(|(n, _)| Self::variant_text(tp, n, &cx.mod_path))
                    .collect();
                self.diags.push(
                    Diag::new("E0426", at, "`match` arms are not in declaration order").fix(
                        format!("order the arms as declared: {}", order.join(", ")),
                        None,
                    ),
                );
            }
        }
        // A literal arm takes its type from the others, as in `if`.
        let first = if expected.is_none() {
            arms.iter()
                .position(|a| !untyped_literal(&a.body))
                .unwrap_or(0)
        } else {
            0
        };
        let order = std::iter::once(first).chain((0..arms.len()).filter(|&i| i != first));
        // A known expected type is the type of every arm.
        let mut ty: Option<TypeKind> = expected.filter(|t| **t != TypeKind::Error).cloned();
        for i in order.take(arms.len()) {
            let a = &arms[i];
            cx.scopes.push(BTreeMap::new());
            for (pos, b) in a.pat.binds.iter().enumerate() {
                if let Some(id) = b {
                    let t = bind_tys[i].get(pos).cloned().unwrap_or(TypeKind::Error);
                    self.declare(cx, id, t, false, false);
                }
            }
            let hint = ty
                .as_ref()
                .filter(|t| !matches!(t, TypeKind::Error | TypeKind::Never))
                .or(expected);
            let bt = self.expr(cx, &a.body, hint, mode);
            // An arm that does not finish (`None => return 0`) takes the
            // others' type.
            match &ty {
                // In a specification the join is the wider integer type
                // (ADR-0099), unless the type was expected.
                Some(t) if mode != Mode::Exec && expected.is_none() && widens(t, &bt) => {
                    ty = Some(bt)
                }
                Some(t) if *t != TypeKind::Never => self.expect_ty(&bt, t, a.body.span),
                _ => ty = Some(bt),
            }
            cx.scopes.pop();
        }
        ty.unwrap_or(TypeKind::Error)
    }

    /// `T { f: e, .. }`: every field once.
    /// The bindings of a generic data type's parameters from the expected
    /// type, when it is an instance of that type.
    fn expected_args(&self, tp: &str, expected: Option<&TypeKind>) -> BTreeMap<String, TypeKind> {
        match expected {
            Some(t @ TypeKind::Named { path, .. }) if path.join("::") == tp => {
                adt_subst(&self.adts[tp], t)
            }
            _ => BTreeMap::new(),
        }
    }

    /// Checks the field or payload values `xs` against their declared types,
    /// which may name the parameters `ps` of a generic data type: a
    /// parameter `tm` does not bind yet is bound from the value (integer
    /// literals last, so another value fixes their type).
    fn check_slots(
        &mut self,
        cx: &mut FnCtx,
        ps: &[TParam],
        tm: &mut BTreeMap<String, TypeKind>,
        xs: &[(&Expr, TypeKind)],
        mode: Mode,
    ) {
        let mut deferred = Vec::new();
        for (x, t) in xs {
            if has_param_of(t, ps, tm) {
                if untyped_literal(x) {
                    deferred.push((*x, t));
                    continue;
                }
                let xt = self.expr(cx, x, None, mode);
                unify(t, &xt, ps, tm);
                let want = subst(t, tm);
                if !has_param_of(t, ps, tm) {
                    self.expect_ty(&xt, &want, x.span);
                }
            } else {
                let want = subst(t, tm);
                let xt = self.expr(cx, x, Some(&want), mode);
                self.expect_ty(&xt, &want, x.span);
            }
        }
        for (x, t) in deferred {
            if has_param_of(t, ps, tm) {
                self.expr(cx, x, None, mode);
                continue;
            }
            let want = subst(t, tm);
            let xt = self.expr(cx, x, Some(&want), mode);
            self.expect_ty(&xt, &want, x.span);
        }
    }

    /// The instance of generic data type `tp` the bindings `tm` give, or
    /// E0424 when a parameter is still unknown.
    fn instance(
        &mut self,
        tp: &str,
        tm: &BTreeMap<String, TypeKind>,
        what: &str,
        span: Span,
    ) -> TypeKind {
        let ps = self.adts[tp].generics.clone();
        let path: Vec<String> = tp.split("::").map(String::from).collect();
        if ps.iter().any(|p| !tm.contains_key(&p.name)) {
            self.diags.push(
                Diag::new("E0424", span, format!("the type of {what} is not known here")).fix(
                    format!(
                        "give it a type: `let x: {}<..> = ..;`, or pass it where the type is written",
                        path.last().unwrap()
                    ),
                    None,
                ),
            );
            return TypeKind::Error;
        }
        TypeKind::Named {
            path,
            args: ps
                .iter()
                .map(|p| Type {
                    kind: tm[&p.name].clone(),
                    span: Span::default(),
                })
                .collect(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn struct_lit(
        &mut self,
        cx: &mut FnCtx,
        path: &[Ident],
        fields: &[(Ident, Expr)],
        rest: Option<&Expr>,
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let name = path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        let decl = match self.type_path(path, &cx.mod_path) {
            Some(tp) => match &self.adts[&tp].kind {
                AdtKind::Struct(fs) => Some((tp.clone(), fs.clone())),
                AdtKind::Enum(_) => {
                    self.diags.push(
                        Diag::new("E0422", span, format!("`{name}` is an enum, not a struct"))
                            .fix(format!("build a variant: `{name}::V(..)`"), None),
                    );
                    None
                }
            },
            None => {
                let d = self.unknown_type(
                    &name,
                    path[0].span.to(path[path.len() - 1].span),
                    &cx.mod_path,
                );
                self.diags.push(d);
                None
            }
        };
        let Some((tp, fs)) = decl else {
            for (_, x) in fields {
                self.expr(cx, x, None, mode);
            }
            return TypeKind::Error;
        };
        if tp.contains("::__closure$") {
            self.owners.insert(tp.clone(), cx.path.clone());
        }
        let ps = self.adts[&tp].generics.clone();
        let mut tm = self.expected_args(&tp, expected);
        let mut slots = Vec::new();
        let mut given = BTreeSet::new();
        for (f, x) in fields {
            if !given.insert(f.name.clone()) {
                self.diags.push(
                    Diag::new(
                        "E0422",
                        f.span,
                        format!("field `{}` is given more than once", f.name),
                    )
                    .fix("give each field once", None),
                );
            }
            match fs.iter().find(|(n, _)| *n == f.name) {
                Some((_, t)) => slots.push((x, t.clone())),
                None => {
                    let names: Vec<String> = fs.iter().map(|(n, _)| n.clone()).collect();
                    let mut d =
                        Diag::new("E0306", f.span, format!("`{tp}` has no field `{}`", f.name));
                    if let Some(near) = closest(&f.name, names.iter()) {
                        d = d.fix(format!("did you mean `{near}`?"), Some(near));
                    } else {
                        d = d.fix(format!("fields of `{tp}`: {}", names.join(", ")), None);
                    }
                    self.diags.push(d);
                    self.expr(cx, x, None, mode);
                }
            }
        }
        self.check_slots(cx, &ps, &mut tm, &slots, mode);
        let whole = if ps.is_empty() {
            TypeKind::Named {
                path: tp.split("::").map(String::from).collect(),
                args: Vec::new(),
            }
        } else {
            let name = path.last().unwrap().name.clone();
            self.instance(&tp, &tm, &format!("`{name} {{ .. }}`"), span)
        };
        // The fields in declaration order (ADR-0080): the
        // order is the order of evaluation, so the normal form does not sort
        // them and a literal that gives them in another order is fixed by
        // writing them in declaration order.
        let order: Vec<usize> = fields
            .iter()
            .filter_map(|(f, _)| fs.iter().position(|(n, _)| *n == f.name))
            .collect();
        if rest.is_none()
            && order.len() == fields.len()
            && given.len() == fields.len()
            && order.windows(2).any(|w| w[0] > w[1])
        {
            let name = path
                .iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>()
                .join("::");
            let sorted: Vec<String> = fs
                .iter()
                .filter_map(|(n, _)| {
                    let (_, x) = fields.iter().find(|(f, _)| f.name == *n)?;
                    Some(format!("{n}: {}", crate::fmt::expr_text(x)))
                })
                .collect();
            let decl: Vec<&str> = fs.iter().map(|(n, _)| n.as_str()).collect();
            self.diags.push(
                Diag::new(
                    "E0434",
                    span,
                    format!(
                        "the fields of `{tp}` are given out of their declaration order ({})",
                        decl.join(", ")
                    ),
                )
                .fix(
                    "give the fields in declaration order (they are evaluated in the order written)",
                    Some(format!("{name} {{ {} }}", sorted.join(", "))),
                ),
            );
        }
        let missing: Vec<&str> = fs
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| !given.contains(*n))
            .collect();
        if let Some(r) = rest {
            // Rust habit: `..base`. Every field is written out instead.
            let want = whole.clone();
            let rt = self.expr(cx, r, Some(&want), mode);
            self.expect_ty(&rt, &want, r.span);
            // The replacement is the whole literal, so the span is too.
            let mut d = Diag::new("E0223", span, "struct update syntax `..` is not allowed");
            d = if matches!(r.kind, ExprKind::Var(_) | ExprKind::Field { .. }) {
                let base = crate::fmt::expr_text(r);
                let all: Vec<String> = fs
                    .iter()
                    .map(|(n, _)| match fields.iter().find(|(f, _)| f.name == *n) {
                        Some((_, x)) => format!("{n}: {}", crate::fmt::expr_text(x)),
                        None => format!("{n}: {base}.{n}"),
                    })
                    .collect();
                d.fix(
                    "write every field",
                    Some(format!("{name} {{ {} }}", all.join(", "))),
                )
            } else {
                d.fix("write every field: `f: base.f`", None)
            };
            self.diags.push(d);
        } else if !missing.is_empty() {
            self.diags.push(
                Diag::new(
                    "E0422",
                    span,
                    format!("missing field(s) `{}` of `{tp}`", missing.join("`, `")),
                )
                .fix(
                    "give every field a value (ADR-0026: no `..` update syntax)",
                    None,
                ),
            );
        }
        whole
    }

    // ---------- expressions ----------

    fn expr(
        &mut self,
        cx: &mut FnCtx,
        e: &Expr,
        expected: Option<&TypeKind>,
        mode: Mode,
    ) -> TypeKind {
        let widen = std::mem::replace(&mut self.spec_widen, mode != Mode::Exec);
        let t = self.expr_inner(cx, e, expected, mode);
        self.spec_widen = widen;
        self.types
            .insert((e.span.file, e.span.lo, e.span.hi), t.clone());
        if mode != Mode::Exec && !self.open_lets.is_empty() {
            self.spec_at.insert((e.span.file, e.span.lo, e.span.hi));
        }
        // An untyped local where a type is expected takes that type: the
        // argument of a generic call with type arguments, a field of a
        // generic struct expression (`settle_lets`).
        if mode == Mode::Exec
            && let ExprKind::Var(v) = &e.kind
            && let Some(x) = expected
            && self.open_lets.iter().any(|(n, _)| n.name == v.name)
            && settled(x, &self.tparams)
        {
            self.typed_uses.push((v.name.clone(), e.span.lo, x.clone()));
        }
        t
    }

    fn expr_inner(
        &mut self,
        cx: &mut FnCtx,
        e: &Expr,
        expected: Option<&TypeKind>,
        mode: Mode,
    ) -> TypeKind {
        // Ghost code (ADR-0062 §1): `if`, `match` and blocks hold ghost
        // statements, calls are checked by kind (`call`), loops are E0257;
        // anything else is a specification.
        if mode == Mode::Ghost {
            match &e.kind {
                ExprKind::If { .. }
                | ExprKind::Match { .. }
                | ExprKind::Block(_)
                | ExprKind::Loop { .. } => {}
                ExprKind::Call { path, .. }
                    if self
                        .resolve(path, &cx.mod_path)
                        .is_some_and(|t| self.fns[&t].kind != FnKind::Spec) => {}
                _ => return self.expr_inner(cx, e, expected, GHOST_SPEC),
            }
        }
        match &e.kind {
            // Lowered before checking (`closures::lower`), which reports one
            // it cannot lower.
            ExprKind::Closure(_) => TypeKind::Error,
            ExprKind::Error => TypeKind::Error,
            ExprKind::Range { lo, hi, inclusive } => {
                for x in [lo, hi] {
                    self.expr(cx, x, None, mode);
                }
                // `lo..=hi` has its own report (E0438, the parser's).
                if *inclusive {
                    return TypeKind::Error;
                }
                self.diags.push(
                    Diag::new(
                        "E0435",
                        e.span,
                        "a range `lo..hi` is only the source of `copy_within` and `extend_from_within` or the bounds of an argument `&v[lo..hi]`",
                    )
                    .fix("use a `for` loop over the range, or pass both bounds", None),
                );
                TypeKind::Error
            }
            ExprKind::Return(x) => {
                if mode != Mode::Exec {
                    self.diags.push(
                        Diag::new(
                            "E0503",
                            e.span,
                            "`return` is not allowed in a specification",
                        )
                        .fix(
                            "a specification is one expression: put the value in the branch (`if c { a } else { b }`)",
                            None,
                        ),
                    );
                }
                let want = cx.ret.clone();
                match x {
                    Some(v) => {
                        let t = self.expr(cx, v, Some(&want), mode);
                        if !self.deref_fix(&t, &want, v)
                            && t != want
                            && !matches!(t, TypeKind::Error | TypeKind::Never)
                            && want != TypeKind::Error
                        {
                            self.diags.push(
                                Diag::new(
                                    "E0401",
                                    v.span,
                                    format!("expected `{}`, found `{}`", ty_str(&want), ty_str(&t)),
                                )
                                .fix(
                                    format!(
                                        "the function returns `{}`: return a value of that type",
                                        ty_str(&want)
                                    ),
                                    None,
                                ),
                            );
                        }
                    }
                    None if !matches!(want, TypeKind::Unit | TypeKind::Error) => {
                        self.diags.push(
                            Diag::new(
                                "E0401",
                                e.span,
                                format!("expected `{}`, found `()`", ty_str(&want)),
                            )
                            .fix(
                                format!(
                                    "the function returns `{}`: write `return <value>`",
                                    ty_str(&want)
                                ),
                                None,
                            ),
                        );
                    }
                    None => {}
                }
                TypeKind::Never
            }
            ExprKind::Try(x) => self.try_expr(cx, e, x, mode),
            ExprKind::Loop {
                label,
                invariants,
                decreases,
                body,
            } => {
                if mode == Mode::Ghost {
                    self.ghost_loop(e.span);
                } else if mode != Mode::Exec {
                    self.spec_loop(e.span);
                }
                let missing = Span {
                    hi: e.span.lo + 4,
                    ..e.span
                };
                self.loop_clauses(cx, invariants, decreases.as_deref(), missing, "loop");
                // The expected type, when known, is every `break`'s.
                cx.loops.push(LoopCx {
                    label: label.as_ref().map(|l| l.name.clone()),
                    is_loop: true,
                    value: expected
                        .filter(|t| !matches!(t, TypeKind::Error | TypeKind::Never))
                        .cloned(),
                });
                let bt = self.block(cx, body, Some(&TypeKind::Unit), mode);
                let lc = cx.loops.pop().expect("pushed");
                self.expect_ty(&bt, &TypeKind::Unit, body.span);
                // Its value is its `break`s'; with none it does not finish.
                lc.value.unwrap_or(TypeKind::Never)
            }
            ExprKind::Break { label, value } => {
                if mode != Mode::Exec {
                    self.diags.push(
                        Diag::new("E0503", e.span, "`break` is not allowed in a specification")
                            .fix(
                                "a specification is one expression: it has no loop to leave",
                                None,
                            ),
                    );
                }
                let target = self.jump_target(cx, label, e.span, "break");
                let want = target.and_then(|k| cx.loops[k].value.clone());
                let t = match value {
                    Some(v) => self.expr(cx, v, want.as_ref(), mode),
                    None => TypeKind::Unit,
                };
                if let Some(k) = target {
                    if !cx.loops[k].is_loop && value.is_some() {
                        self.diags.push(
                            Diag::new("E0251", e.span, "`break` with a value leaves only a `loop`")
                                .fix(
                                    "assign the value to a variable declared before the `while`, then `break`",
                                    None,
                                ),
                        );
                    } else if cx.loops[k].is_loop {
                        match &want {
                            Some(w) => {
                                let sp = value.as_ref().map_or(e.span, |v| v.span);
                                let mark = self.diags.items.len();
                                self.expect_ty(&t, w, sp);
                                if self.diags.items.len() > mark
                                    && let Some(d) = self.diags.items.last_mut()
                                    && d.fix.is_none()
                                {
                                    *d = d.clone().fix(
                                        format!(
                                            "every `break` of this `loop` carries its value, a `{}`",
                                            ty_str(w)
                                        ),
                                        None,
                                    );
                                }
                            }
                            None if t != TypeKind::Never => cx.loops[k].value = Some(t),
                            None => {}
                        }
                    }
                }
                TypeKind::Never
            }
            ExprKind::Continue { label } => {
                if mode != Mode::Exec {
                    self.diags.push(
                        Diag::new(
                            "E0503",
                            e.span,
                            "`continue` is not allowed in a specification",
                        )
                        .fix(
                            "a specification is one expression: it has no loop to go on",
                            None,
                        ),
                    );
                }
                self.jump_target(cx, label, e.span, "continue");
                TypeKind::Never
            }
            ExprKind::Path(path) if int_const(path).is_some() => {
                int_const(path).expect("checked").0
            }
            ExprKind::Path(path) if f64_const(path).is_some() => TypeKind::F64,
            ExprKind::Path(path) if path.len() == 2 && path[0].name == "f64" => {
                self.diags.push(
                    Diag::new(
                        "E0305",
                        e.span,
                        format!("`f64` has no constant `{}`", path[1].name),
                    )
                    .fix(
                        format!(
                            "the `f64` constants are {}",
                            F64_CONSTS
                                .iter()
                                .map(|(n, _)| format!("`f64::{n}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        None,
                    ),
                );
                TypeKind::Error
            }
            ExprKind::Path(path) if path.len() == 2 && int_type(&path[0].name).is_some() => {
                self.diags.push(
                    Diag::new(
                        "E0305",
                        e.span,
                        format!("`{}` has no constant `{}`", path[0].name, path[1].name),
                    )
                    .fix(
                        format!(
                            "the integer constants are `{0}::MIN` and `{0}::MAX`",
                            path[0].name
                        ),
                        None,
                    ),
                );
                TypeKind::Error
            }
            // A function named without arguments, not a variant (variants are
            // capitalised, ADR-0026).
            ExprKind::Path(path)
                if self.resolve(path, &cx.mod_path).is_some()
                    || path
                        .last()
                        .is_some_and(|i| i.name.starts_with(|c: char| c.is_ascii_lowercase())) =>
            {
                self.err("E0301", e.span, "a path must be followed by call arguments");
                TypeKind::Error
            }
            ExprKind::StructLit { path, fields, rest } => {
                let t = self.struct_lit(cx, path, fields, rest.as_deref(), expected, e.span, mode);
                if is_child(&t) {
                    self.child_by_hand(e.span);
                    return TypeKind::Error;
                }
                // The prover holds a recursive struct as an uninterpreted
                // value whose fields are facts of the function's query
                // (ADR-0047 §3): there is no term for one in
                // a definition's axiom.
                if mode != Mode::Exec && struct_cycle(&t, &self.adts) {
                    self.diags.push(
                        Diag::new(
                            "E0432",
                            e.span,
                            format!(
                                "a value of the recursive struct `{}` is built in a specification",
                                ty_str(&t)
                            ),
                        )
                        .fix(
                            "state its fields instead (`r.v == x && r.kids.len() == 0`)",
                            None,
                        ),
                    );
                }
                t
            }
            ExprKind::Path(path) if Self::builtin_path(path) => {
                self.builtin_by_path(path);
                let v = &path[1].name;
                self.builtin_variant(cx, v, &[], expected, e.span, mode)
            }
            ExprKind::Path(path)
                if let Some(t) = self.const_ref(
                    &cx.path,
                    &path.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
                    &cx.mod_path,
                    e.span,
                ) =>
            {
                t
            }
            ExprKind::Path(path) => self.variant_value(cx, path, &[], expected, e.span, mode),
            ExprKind::Field { base, name } => {
                self.deref_field(e, base, name);
                let bt = self.expr(cx, base, None, mode);
                self.field_type_of(&bt, name)
            }
            ExprKind::Deref(x) => {
                let t = self.expr(cx, x, None, mode);
                match t {
                    TypeKind::Ref { inner, .. } if !matches!(inner.kind, TypeKind::Slice(_)) => {
                        inner.kind
                    }
                    TypeKind::Box(inner) => inner.kind,
                    TypeKind::Error => TypeKind::Error,
                    other => {
                        self.err(
                            "E0401",
                            e.span,
                            format!(
                                "`*` needs a reference `&T` or `&mut T` or a `Box<T>`, found `{}`",
                                ty_str(&other)
                            ),
                        );
                        TypeKind::Error
                    }
                }
            }
            ExprKind::Match { scrut, arms } => {
                self.match_expr(cx, scrut, arms, expected, e.span, mode)
            }
            ExprKind::Unit => TypeKind::Unit,
            ExprKind::Bool(_) => TypeKind::Bool,
            ExprKind::Int(v, _) if expected == Some(&TypeKind::F64) => {
                self.int_for_float(&v.to_string(), e.span)
            }
            ExprKind::Int(v, _) => self.int_lit(*v, false, expected, e.span, mode),
            ExprKind::Float(_) => TypeKind::F64,
            // A byte where a character is wanted.
            ExprKind::ByteLit(b) if expected == Some(&TypeKind::Char) => {
                let c = char::from(*b);
                self.diags.push(
                    Diag::new("E0401", e.span, "expected `char`, found `u8`").fix(
                        "a character is `'a'`",
                        Some(crate::lexer::str_text(&c.to_string(), '\'')),
                    ),
                );
                TypeKind::Char
            }
            ExprKind::ByteLit(_) => TypeKind::Int(IntTy::U8),
            // The Rust habit of a character where a byte is wanted: in BMB
            // as in Rust, a byte is `b'a'`.
            ExprKind::CharLit(c) if expected == Some(&TypeKind::Int(IntTy::U8)) => {
                let mut d = Diag::new("E0401", e.span, "expected `u8`, found `char`");
                if let Some(b) = u8::try_from(*c).ok().filter(u8::is_ascii) {
                    d = d.fix(
                        "a byte is `b'..'` (`u8`)",
                        Some(crate::lexer::byte_text(&[b], '\'')),
                    );
                } else {
                    d = d.fix(
                        "a byte is `b'..'`; this character is more than one byte",
                        None,
                    );
                }
                self.diags.push(d);
                TypeKind::Int(IntTy::U8)
            }
            ExprKind::CharLit(_) => TypeKind::Char,
            // A `&str` is a reference: second-class (ADR-0015, ADR-0050 §1).
            ExprKind::StrLit(t) => {
                self.diags.push(
                    Diag::new(
                        "E0409",
                        e.span,
                        "a string literal may only appear directly as a call argument",
                    )
                    .fix(
                        "pass it to a `&str` parameter, or own it: `String::from(\"..\")`",
                        Some(format!("String::from({})", crate::lexer::str_text(t, '"'))),
                    ),
                );
                TypeKind::Error
            }
            // A `&[u8]` is a reference: second-class (ADR-0015, ADR-0044 §2).
            ExprKind::ByteStr(_) => {
                self.diags.push(
                    Diag::new(
                        "E0409",
                        e.span,
                        "a byte string may only appear directly as a call argument",
                    )
                    .fix(
                        "pass it to a `&[u8]` parameter, e.g. `bytes::extend(&mut v, b\"..\")`",
                        None,
                    ),
                );
                TypeKind::Error
            }
            ExprKind::Var(id) if id.name == "None" && Self::lookup(cx, "None").is_none() => {
                self.builtin_variant(cx, "None", &[], expected, e.span, mode)
            }
            ExprKind::Var(id) => match Self::lookup(cx, &id.name) {
                Some(l) => l.ty,
                None if let Some(t) = self.const_ref(
                    &cx.path,
                    std::slice::from_ref(&id.name),
                    &cx.mod_path,
                    e.span,
                ) =>
                {
                    t
                }
                None => {
                    if id.name == "result" {
                        self.diags.push(
                            Diag::new("E0301", id.span, "unknown name `result`")
                                .fix("name the result: `-> (r: T)` and use `r`", None),
                        );
                    } else {
                        self.unknown_local(cx, &id.name, id.span);
                    }
                    TypeKind::Error
                }
            },
            ExprKind::Unary(UnOp::Neg, inner) => {
                if let ExprKind::Int(v, _) = inner.kind {
                    if expected == Some(&TypeKind::F64) {
                        // The literal is the operand: record its type too.
                        let t = self.int_for_float(&format!("-{v}"), e.span);
                        self.types
                            .insert((inner.span.file, inner.span.lo, inner.span.hi), t.clone());
                        return t;
                    }
                    return self.int_lit(v, true, expected, e.span, mode);
                }
                let t = self.expr(cx, inner, expected, mode);
                match t {
                    TypeKind::Int(i) if i.signed() => t,
                    TypeKind::F64 | TypeKind::Error => t,
                    // Specification integers are mathematical: `-x` of an
                    // unsigned value is just an integer (ADR-0024).
                    TypeKind::Int(_) if mode != Mode::Exec => TypeKind::Int(IntTy::I64),
                    TypeKind::Int(_) => {
                        self.unsigned_negation(e.span, &t);
                        TypeKind::Error
                    }
                    _ => {
                        self.err("E0401", e.span, format!("cannot negate `{}`", ty_str(&t)));
                        TypeKind::Error
                    }
                }
            }
            // `!` is logical on `bool` and bitwise on integers (ADR-0048 §2).
            ExprKind::Unary(UnOp::Not, inner) => {
                // Without an expected type (a method receiver) the operand
                // decides: `(!(a ^ 9)).rotate_left(1)` is bitwise.
                let hint = expected.filter(|t| is_int(t) || **t == TypeKind::Bool);
                let t = self.expr(cx, inner, hint, mode);
                if is_int(&t) {
                    self.width_counts(inner);
                }
                match t {
                    TypeKind::Bool | TypeKind::Int(_) | TypeKind::Error => t,
                    _ => {
                        self.diags.push(
                            Diag::new(
                                "E0401",
                                e.span,
                                format!("`!` is not defined for `{}`", ty_str(&t)),
                            )
                            .fix(
                                "`!` is logical not on `bool` and bitwise not on integers",
                                None,
                            ),
                        );
                        TypeKind::Error
                    }
                }
            }
            ExprKind::Binary(op, l, r) => self.binary(cx, *op, l, r, expected, mode, e.span),
            // A byte of a string (ADR-0050 §2): `s.as_bytes()[i]`.
            ExprKind::Index { base, index } if as_bytes_of(base).is_some() => {
                let recv = as_bytes_of(base).expect("as_bytes");
                let ok = self.as_bytes_arg(cx, base, recv, mode);
                let it = self.expr(cx, index, Some(&TypeKind::Int(IntTy::Usize)), mode);
                self.expect_ty(&it, &TypeKind::Int(IntTy::Usize), index.span);
                if !ok {
                    self.err(
                        "E0404",
                        base.span,
                        "`as_bytes` is defined for `String` and `&str`",
                    );
                    return TypeKind::Error;
                }
                TypeKind::Int(IntTy::U8)
            }
            ExprKind::Index { base, index } => {
                let bt = self.expr(cx, base, None, mode);
                let it = self.expr(cx, index, Some(&TypeKind::Int(IntTy::Usize)), mode);
                self.expect_ty(&it, &TypeKind::Int(IntTy::Usize), index.span);
                match elem_of(&bt) {
                    Some(t) => t.clone(),
                    None => {
                        if is_text(&bt) {
                            self.diags.push(
                                Diag::new(
                                    "E0407",
                                    base.span,
                                    format!("type `{}` cannot be indexed", ty_str(&bt)),
                                )
                                .fix(
                                    "read a byte with `s.as_bytes()[i]`; a part of the text is `&s[a..b]`, as an argument",
                                    None,
                                ),
                            );
                        } else if bt != TypeKind::Error {
                            self.err(
                                "E0407",
                                base.span,
                                format!("type `{}` cannot be indexed", ty_str(&bt)),
                            );
                        }
                        TypeKind::Error
                    }
                }
            }
            ExprKind::Method { recv, name, args } if conv_call(recv).is_some() => {
                self.conversion(cx, recv, name, args, e.span, mode)
            }
            ExprKind::Method { recv, name, args } => {
                let t = self.method(cx, recv, name, args, e.span, mode);
                self.width_counts(recv);
                t
            }
            // An integer from its bytes.
            ExprKind::Call { path, args, .. } if from_bytes_call(path).is_some() => {
                let (i, _) = from_bytes_call(path).expect("a byte conversion");
                let bt = bytes_ty(i);
                if args.len() != 1 {
                    self.diags.push(
                        Diag::new(
                            "E0405",
                            e.span,
                            format!("`{}` takes one argument", path[1].name),
                        )
                        .fix(
                            format!(
                                "write `{}::{}(b)` with `b: {}`",
                                i.name(),
                                path[1].name,
                                ty_str(&bt)
                            ),
                            None,
                        ),
                    );
                    return TypeKind::Error;
                }
                let at = self.expr(cx, &args[0], Some(&bt), mode);
                if at != bt && at != TypeKind::Error && at != TypeKind::Never {
                    self.diags.push(
                        Diag::new(
                            "E0401",
                            args[0].span,
                            format!("expected `{}`, found `{}`", ty_str(&bt), ty_str(&at)),
                        )
                        .fix(
                            format!(
                                "the bytes of a `{}` are a `{}` (`x.to_be_bytes()`, `x.to_le_bytes()`)",
                                i.name(),
                                ty_str(&bt)
                            ),
                            None,
                        ),
                    );
                }
                TypeKind::Int(i)
            }
            // An integer (or `f64`) to `f64` (ADR-0061 §4).
            ExprKind::Call { path, args, .. } if is_f64_from(path) => {
                self.f64_from(cx, args, e.span, mode)
            }
            // A conversion without `.unwrap()` / `.ok()` (ADR-0028 §1), and
            // `T::from(x)` (E0212).
            ExprKind::Call { path, args, .. }
                if conv_call(e).is_some() || from_call(path).is_some() =>
            {
                let ats: Vec<TypeKind> =
                    args.iter().map(|a| self.expr(cx, a, None, mode)).collect();
                // A character's scalar value (ADR-0050 §2): `u32::from(c)`.
                if from_call(path) == Some(TypeKind::Int(IntTy::U32)) && ats == [TypeKind::Char] {
                    return TypeKind::Int(IntTy::U32);
                }
                let x = args.first().map(crate::fmt::expr_text).unwrap_or_default();
                if let Some(t) = from_call(path) {
                    // `u32::from()`, `u32::from(a, b)`: there is no operand
                    // to write the conversion of.
                    if args.len() != 1 {
                        self.diags.push(
                            Diag::new(
                                "E0405",
                                e.span,
                                format!("`{}::from` takes one argument", ty_str(&t)),
                            )
                            .fix(
                                format!("an integer conversion is `x as {}`", ty_str(&t)),
                                None,
                            ),
                        );
                        return t;
                    }
                    let c = crate::fmt::cast_text(&args[0], &ty_str(&t));
                    self.diags
                        .push(Diag::new("E0212", e.span, format!("write `{c}`")).fix(
                            "an integer conversion has a range obligation (ADR-0028)",
                            Some(c),
                        ));
                    return t;
                }
                let (t, _) = conv_call(e).unwrap();
                let r = format!("{}::try_from({x}).unwrap()", ty_str(&t));
                self.diags.push(
                    Diag::new(
                        "E0412",
                        e.span,
                        "`T::try_from(x)` is used as `.unwrap()` or `.ok()`",
                    )
                    .fix(
                        "`.unwrap()`: the value, with a range obligation; `.ok()`: an `Option`",
                        Some(r),
                    ),
                );
                TypeKind::Error
            }
            // Rust habit: `Option::Some(x)`, `Result::Err(e)`, `Option::None`.
            ExprKind::Call { path, args, .. } if Self::builtin_path(path) => {
                self.builtin_by_path(path);
                let v = &path[1].name;
                self.builtin_variant(cx, v, args, expected, e.span, mode)
            }
            // The built-in variants of `Option` and `Result` (ADR-0026).
            ExprKind::Call { path, args, .. }
                if path.len() == 1 && matches!(path[0].name.as_str(), "Some" | "Ok" | "Err") =>
            {
                self.builtin_variant(cx, &path[0].name, args, expected, e.span, mode)
            }
            // `E::V(..)`: a variant constructor (no function of that name
            // and `E` an enum; a missing one is an unknown variant).
            ExprKind::Call { path, args, .. }
                if self.resolve(path, &cx.mod_path).is_none()
                    && self.enum_prefix(path, &cx.mod_path) =>
            {
                self.variant_value(cx, path, args, expected, e.span, mode)
            }
            ExprKind::Call { path, args, .. }
                if self.resolve(path, &cx.mod_path).is_none() && mem_op(path).is_some() =>
            {
                self.mem_call(cx, path, args, e.span, mode)
            }
            ExprKind::Call { path, args, .. }
                if self.resolve(path, &cx.mod_path).is_none() && is_box_new(path) =>
            {
                if mode == Mode::Exec {
                    cx.need_own(Effects::ALLOC, || "`Box::new`".into());
                }
                self.box_new(cx, args, expected, e.span, mode)
            }
            ExprKind::Call { path, args, .. }
                if self.resolve(path, &cx.mod_path).is_none() && text::text_builtin(path) =>
            {
                self.text_call(cx, path, args, e.span, mode)
            }
            ExprKind::Call { path, args, .. }
                if self.resolve(path, &cx.mod_path).is_none() && vec_builtin(path) =>
            {
                if mode == Mode::Exec && path[0].name == "Vec" {
                    cx.need_own(Effects::ALLOC, || format!("`{}`", Self::path_text(path)));
                }
                self.vec_call(cx, path, args, expected, e.span, mode)
            }
            ExprKind::Call {
                path, targs, args, ..
            } => self.call(cx, path, targs, args, expected, e.span, mode),
            ExprKind::Ref { .. } => {
                self.diags.push(Diag::new(
                    "E0409",
                    e.span,
                    "`&` / `&mut` may only appear directly as a call argument",
                ));
                TypeKind::Error
            }
            ExprKind::If { cond, then, els } => {
                let ct = self.expr(cx, cond, Some(&TypeKind::Bool), mode.operand());
                self.expect_ty(&ct, &TypeKind::Bool, cond.span);
                // `if c { 5 } else { y }`: the literal branch takes its type
                // from the other one, as in Rust.
                let then_lit =
                    then.stmts.is_empty() && then.tail.as_ref().is_some_and(|t| untyped_literal(t));
                if expected.is_none()
                    && then_lit
                    && let Some(el) = els
                    && !untyped_literal(el)
                {
                    let et = self.expr(cx, el, None, mode);
                    let want = Some(&et).filter(|t| is_int(t));
                    let tt = self.block(cx, then, want, mode);
                    self.expect_ty(&et, &tt, el.span);
                    return tt;
                }
                let tt = self.block(cx, then, expected, mode);
                match els {
                    Some(el) => {
                        let et = self.expr(
                            cx,
                            el,
                            Some(&tt)
                                .filter(|t| !matches!(t, TypeKind::Error | TypeKind::Never))
                                .or(expected),
                            mode,
                        );
                        // A branch that does not finish takes the other's type.
                        if tt == TypeKind::Never {
                            return et;
                        }
                        // In a specification the join is the wider integer
                        // type (ADR-0099).
                        if mode != Mode::Exec && widens(&tt, &et) {
                            return et;
                        }
                        self.expect_ty(&et, &tt, el.span);
                        tt
                    }
                    None => {
                        self.expect_ty(&tt, &TypeKind::Unit, then.span);
                        TypeKind::Unit
                    }
                }
            }
            ExprKind::Block(b) => self.block(cx, b, expected, mode),
            ExprKind::Array(items) => {
                let want_elem = match expected {
                    Some(TypeKind::Array(el, _)) => Some(el.kind.clone()),
                    // The written type is wrong and reported: so are
                    // its elements.
                    Some(TypeKind::Error) => Some(TypeKind::Error),
                    _ => None,
                };
                let mut elem = want_elem.clone();
                let mut ok = true;
                for it in items {
                    let t = self.expr(cx, it, elem.as_ref(), mode);
                    if !self.literal_elem(&t, it.span, false) {
                        ok = false;
                        continue;
                    }
                    match &elem {
                        None => elem = Some(t),
                        Some(want) => self.expect_ty(&t, want, it.span),
                    }
                }
                match elem {
                    _ if !ok => TypeKind::Error,
                    Some(el) => TypeKind::Array(mk(el), items.len() as u64),
                    None => {
                        self.err(
                            "E0401",
                            e.span,
                            "cannot determine the element type of an empty array",
                        );
                        TypeKind::Error
                    }
                }
            }
            ExprKind::Repeat {
                value,
                count,
                count_span,
            } => {
                let want_elem = match expected {
                    Some(TypeKind::Array(el, _)) => Some(el.kind.clone()),
                    Some(TypeKind::Error) => Some(TypeKind::Error),
                    _ => None,
                };
                let t = self.expr(cx, value, want_elem.as_ref(), mode);
                let ok = self.literal_elem(&t, value.span, true);
                if *count > u32::MAX as u128 {
                    self.err("E0406", *count_span, "array length is too large");
                }
                if !ok {
                    return TypeKind::Error;
                }
                TypeKind::Array(mk(t), *count as u64)
            }
            ExprKind::Old(inner) => {
                let ok_mode = matches!(mode, Mode::Spec { allow_old: true });
                let var_ty = match &inner.kind {
                    ExprKind::Var(id) => Self::lookup(cx, &id.name),
                    _ => None,
                };
                match var_ty {
                    Some(Local {
                        ty: ty @ TypeKind::Ref { mutable: true, .. },
                        is_param: true,
                        ..
                    }) if ok_mode => ty,
                    _ => {
                        let code = if mode == Mode::Exec { "E0503" } else { "E0508" };
                        self.err(
                            code,
                            e.span,
                            "`old(x)` is only allowed in `ensures`, loop invariants and `assert`, on a `&mut` parameter `x`",
                        );
                        TypeKind::Error
                    }
                }
            }
            ExprKind::Quant { q, binders, body } => {
                // `forall` and `exists` follow the same rules (ADR-0079).
                let kw = q.keyword();
                if mode == Mode::Exec {
                    self.diags.push(
                        Diag::new(
                            "E0503",
                            e.span,
                            format!("`{kw}` is only allowed in specifications"),
                        )
                        .fix(
                            "state it in a `spec fn` used by a contract, or compute it in code with a loop",
                            None,
                        ),
                    );
                    return TypeKind::Error;
                }
                cx.scopes.push(BTreeMap::new());
                for b in binders {
                    if !is_int(&b.ty.kind) && b.ty.kind != TypeKind::Error {
                        self.diags.push(
                            Diag::new(
                                "E0402",
                                b.ty.span,
                                format!("`{kw}` binders must be integers"),
                            )
                            .fix(
                                "bind an integer index (e.g. `i: usize`) and reach the value through it",
                                None,
                            ),
                        );
                    }
                    self.declare(cx, &b.name, b.ty.kind.clone(), false, false);
                }
                let mut triggers = Vec::new();
                collect_triggers(body, &mut triggers);
                if triggers.is_empty() {
                    // One bound variable: its first `name[var]` term is the
                    // trigger the written corpora chose every time (36 of 36), so the fix marks it.
                    let first = match binders.as_slice() {
                        [b] => first_index_on(body, &b.name.name),
                        _ => None,
                    };
                    let d = match first {
                        Some(at) => Diag::new(
                            "E0511",
                            Span { hi: at.lo, ..at },
                            format!("`{kw}` has no `#[trigger]`"),
                        )
                        .fix(
                            "mark the first term indexed by the bound variable",
                            Some("#[trigger] ".to_string()),
                        ),
                        None => Diag::new("E0511", e.span, format!("`{kw}` has no `#[trigger]`"))
                            .fix(
                                "mark a term that mentions every bound variable, e.g. `#[trigger] a[i]`",
                                None,
                            ),
                    };
                    self.diags.push(d);
                }
                // A bound variable alone is no pattern: the solver rejects
                // the query.
                for t in &triggers {
                    if let ExprKind::Var(v) = &t.kind
                        && binders.iter().any(|b| b.name.name == v.name)
                    {
                        self.diags.push(
                            Diag::new(
                                "E0517",
                                t.span,
                                format!("`#[trigger]` marks the bound variable `{}` alone", v.name),
                            )
                            .fix(
                                format!(
                                    "mark a term that applies a function or an index to `{}`, e.g. `#[trigger] p({})` or `#[trigger] a[{}]`",
                                    v.name, v.name, v.name
                                ),
                                None,
                            ),
                        );
                    }
                }
                // All triggers of one quantifier form a single multi-pattern.
                if !triggers.is_empty() {
                    for b in binders {
                        if !triggers.iter().any(|t| mentions_strict(t, &b.name.name)) {
                            self.diags.push(
                                Diag::new(
                                    "E0512",
                                    b.name.span,
                                    format!(
                                        "no trigger mentions bound variable `{}`",
                                        b.name.name
                                    ),
                                )
                                .fix(
                                    format!(
                                        "mark a term that mentions `{}` with `#[trigger]` as well (the triggers form one pattern)",
                                        b.name.name
                                    ),
                                    None,
                                ),
                            );
                        }
                    }
                }
                cx.forall_depth += 1;
                let t = self.expr(cx, body, Some(&TypeKind::Bool), mode);
                cx.forall_depth -= 1;
                cx.scopes.pop();
                self.expect_ty(&t, &TypeKind::Bool, body.span);
                TypeKind::Bool
            }
            ExprKind::Trigger(inner) => {
                if mode == Mode::Exec {
                    self.err(
                        "E0503",
                        e.span,
                        "`#[trigger]` is only allowed in specifications",
                    );
                } else if cx.forall_depth == 0 {
                    self.diags.push(
                        Diag::new("E0510", e.span, "`#[trigger]` outside `forall`").fix(
                            "remove `#[trigger]`, or move the term into a `forall` or `exists` body",
                            None,
                        ),
                    );
                }
                cx.trigger_depth += 1;
                let t = self.expr(cx, inner, expected, mode);
                cx.trigger_depth -= 1;
                t
            }
        }
    }

    /// An integer literal where an `f64` is expected (`let x: f64 = 1;`):
    /// E0401 with the float literal as the fix, as in Rust. Checking goes
    /// on with an `f64`.
    fn int_for_float(&mut self, text: &str, span: Span) -> TypeKind {
        self.diags.push(
            Diag::new(
                "E0401",
                span,
                format!("expected `f64`, found integer literal `{text}`"),
            )
            .fix(
                "write a float literal (ADR-0061 §2)",
                Some(format!("{text}.0")),
            ),
        );
        TypeKind::F64
    }

    /// `f64::from(x)` (ADR-0061 §4): `x` an integer of any type (exact up
    /// to 32 bits; a 64-bit source has the obligation `|x| <= 2^53`,
    /// E0815) or an `f64` (itself).
    fn f64_from(&mut self, cx: &mut FnCtx, args: &[Expr], span: Span, mode: Mode) -> TypeKind {
        if args.len() != 1 {
            self.diags.push(
                Diag::new("E0405", span, "`f64::from` takes one argument")
                    .fix("write `f64::from(x)` with an integer `x`", None),
            );
            for a in args {
                self.expr(cx, a, None, mode);
            }
            return TypeKind::Error;
        }
        let t = self.expr(cx, &args[0], None, mode);
        match t {
            TypeKind::Int(_) | TypeKind::F64 | TypeKind::Error => TypeKind::F64,
            other => {
                self.diags.push(
                    Diag::new(
                        "E0401",
                        args[0].span,
                        format!("`f64::from` takes an integer, found `{}`", ty_str(&other)),
                    )
                    .fix("`f64::from(x)` converts an integer of any type", None),
                );
                TypeKind::Error
            }
        }
    }

    fn int_lit(
        &mut self,
        v: u128,
        negative: bool,
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let t = match expected {
            // A negative literal in a specification is just an integer (ADR-0022).
            Some(t) if !t.is_signed() && negative && mode != Mode::Exec && is_int(t) => {
                TypeKind::Int(IntTy::I64)
            }
            Some(t) if is_int(t) => t.clone(),
            _ => TypeKind::Int(IntTy::I64),
        };
        let i = t.int().expect("an integer type");
        if negative && v != 0 && !i.signed() {
            self.unsigned_negation(span, &t);
            return TypeKind::Error;
        }
        let fits = if negative {
            v <= i.min_value().unsigned_abs()
        } else {
            v <= i.max_value() as u128
        };
        // Specification integers are unbounded (ADR-0017, ADR-0024).
        if !fits && mode == Mode::Exec {
            self.diags.push(
                Diag::new(
                    "E0406",
                    span,
                    format!("literal does not fit in `{}`", ty_str(&t)),
                )
                .fix(
                    format!(
                        "`{}` holds {}..={}: use a wider type or a value in range",
                        ty_str(&t),
                        i.min_value(),
                        i.max_value()
                    ),
                    None,
                ),
            );
        }
        t
    }

    #[allow(clippy::too_many_arguments)]
    fn binary(
        &mut self,
        cx: &mut FnCtx,
        op: BinOp,
        l: &Expr,
        r: &Expr,
        expected: Option<&TypeKind>,
        mode: Mode,
        span: Span,
    ) -> TypeKind {
        match op {
            BinOp::Shl | BinOp::Shr => self.shift(cx, op, l, r, expected, mode, span),
            BinOp::And | BinOp::Or | BinOp::Implies => {
                if op == BinOp::Implies && mode == Mode::Exec {
                    self.err("E0503", span, "`==>` is only allowed in specifications");
                }
                let lt = self.expr(cx, l, Some(&TypeKind::Bool), mode);
                let rt = self.expr(cx, r, Some(&TypeKind::Bool), mode);
                self.expect_ty(&lt, &TypeKind::Bool, l.span);
                self.expect_ty(&rt, &TypeKind::Bool, r.span);
                TypeKind::Bool
            }
            _ => {
                // Literals take their type from the other operand.
                let lit = untyped_literal;
                // An operation whose value has its operands' type.
                let valued = op.is_arith() || op.is_bit();
                let hint = if op.is_arith() {
                    expected.filter(|t| is_int(t) || **t == TypeKind::F64)
                } else if op.is_bit() {
                    expected.filter(|t| is_int(t) || **t == TypeKind::Bool)
                } else {
                    None
                };
                let (lt, rt) = if lit(l) && !lit(r) {
                    let rt = self.text_operand(cx, r, hint, mode);
                    let lt = self.text_operand(cx, l, Some(&rt), mode);
                    (lt, rt)
                } else {
                    let lt = self.text_operand(cx, l, hint, mode);
                    let rt = self.text_operand(cx, r, Some(&lt), mode);
                    (lt, rt)
                };
                if lt == TypeKind::Error || rt == TypeKind::Error {
                    return if valued {
                        TypeKind::Error
                    } else {
                        TypeKind::Bool
                    };
                }
                // A `char` is no number (Rust's): its scalar value is.
                if (lt == TypeKind::Char || rt == TypeKind::Char) && !op.is_cmp() {
                    self.diags.push(
                        Diag::new(
                            "E0401",
                            span,
                            format!("`{}` is not defined for `char`", op.symbol()),
                        )
                        .fix(
                            "compute on the scalar value `u32::from(c)` and make a character with `char::from_u32(x)`",
                            None,
                        ),
                    );
                    return if valued {
                        TypeKind::Error
                    } else {
                        TypeKind::Bool
                    };
                }
                // Text compares by bytes, in code and in specifications;
                // `String`, `&String` and `&str` mix (Rust's `PartialEq`
                // and `PartialOrd`, ADR-0050 §2).
                if is_text(&lt) || is_text(&rt) {
                    if is_text(&lt) && is_text(&rt) && op.is_cmp() {
                        return TypeKind::Bool;
                    }
                    let d = Diag::new(
                        "E0401",
                        span,
                        format!(
                            "`{}` is not defined for `{}` and `{}`",
                            op.symbol(),
                            ty_str(&lt),
                            ty_str(&rt)
                        ),
                    );
                    self.diags.push(if op == BinOp::Add && is_text(&lt) {
                        d.fix("append with `s.push_str(t)` (or `s.push(c)`)", None)
                    } else {
                        d.fix(
                            "text compares with text: `==`, `<` and the other comparisons",
                            None,
                        )
                    });
                    return if valued {
                        TypeKind::Error
                    } else {
                        TypeKind::Bool
                    };
                }
                // Specifications compute over unbounded integers (ADR-0017 §2),
                // so integer types may mix there (ADR-0022). A bit operation
                // has a width: that of the type holding both, as if the other
                // operand were converted to it.
                if lt != rt && mode != Mode::Exec && is_int(&lt) && is_int(&rt) && op.is_bit() {
                    if !conv_obligation(&rt, &lt) {
                        return lt;
                    }
                    if !conv_obligation(&lt, &rt) {
                        return rt;
                    }
                    self.diags.push(
                        Diag::new(
                            "E0401",
                            span,
                            format!(
                                "`{}` needs a width, and no integer type holds both `{}` and `{}`",
                                op.symbol(),
                                ty_str(&lt),
                                ty_str(&rt)
                            ),
                        )
                        .fix(
                            "give both operands one type, e.g. a spec fn parameter of that type",
                            None,
                        ),
                    );
                    return TypeKind::Error;
                }
                if lt != rt && mode != Mode::Exec && is_int(&lt) && is_int(&rt) {
                    return if op.is_arith() {
                        TypeKind::Int(IntTy::I64)
                    } else {
                        TypeKind::Bool
                    };
                }
                if lt != rt {
                    let d = Diag::new(
                        "E0401",
                        span,
                        format!(
                            "`{}` needs operands of one type, found `{}` and `{}`",
                            op.symbol(),
                            ty_str(&lt),
                            ty_str(&rt)
                        ),
                    );
                    // Integers convert explicitly (ADR-0028), to `f64` too
                    // (ADR-0061 §4).
                    let d = if (is_int(&lt) && rt == TypeKind::F64)
                        || (lt == TypeKind::F64 && is_int(&rt))
                    {
                        d.fix(
                            "convert the integer operand: `f64::from(x)` (`f64` does not convert to integers)",
                            None,
                        )
                    } else if is_int(&lt) && is_int(&rt) {
                        let wide = if conv_obligation(&lt, &rt) { &lt } else { &rt };
                        let narrow = if wide == &lt { &rt } else { &lt };
                        d.fix(
                            format!(
                                "convert the `{}` operand: `x as {}`",
                                ty_str(narrow),
                                ty_str(wide)
                            ),
                            None,
                        )
                    } else {
                        d
                    };
                    self.diags.push(d);
                    return if valued {
                        TypeKind::Error
                    } else {
                        TypeKind::Bool
                    };
                }
                // The sum of two types is no value of a type that is asked for:
                // a conversion in it can be what makes them one (no W0917).
                if op.is_arith() && hint == Some(&lt) && !lit(l) && !lit(r) {
                    self.width_counts(l);
                    self.width_counts(r);
                }
                // A `Vec`'s array goes on past its length, so array equality
                // is not `Vec` equality (ADR-0031 §3).
                if matches!(op, BinOp::Eq | BinOp::Ne) && matches!(lt, TypeKind::Vec(_)) {
                    self.diags.push(
                        Diag::new(
                            "E0514",
                            span,
                            format!("`{}` is not defined for `{}`", op.symbol(), ty_str(&lt)),
                        )
                        .fix(
                            "compare the lengths and the elements with a spec predicate over `v.as_slice()`",
                            None,
                        ),
                    );
                    return TypeKind::Bool;
                }
                // Structural `==` on data types, arrays and slices is a
                // specification term only (ADR-0026 §2; elements below the
                // length).
                let slice = matches!(&lt, TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Slice(_)));
                // A type parameter: equality in specifications (ADR-0046 §4);
                // in code it needs the bound `Eq` (traits).
                if let TypeKind::Param(n) = &lt
                    && op.is_cmp()
                    && !matches!(op, BinOp::Eq | BinOp::Ne)
                {
                    if !self.has_builtin(&lt, "Ord") {
                        self.diags.push(
                            Diag::new(
                                "E0428",
                                span,
                                format!("`{}` on `{n}` needs the bound `{n}: Ord`", op.symbol()),
                            )
                            .fix(format!("add `Ord` to the bounds of `{n}`"), None),
                        );
                    }
                    return TypeKind::Bool;
                }
                if matches!(op, BinOp::Eq | BinOp::Ne) && matches!(lt, TypeKind::Param(_)) {
                    if mode == Mode::Exec && !self.has_builtin(&lt, "Eq") {
                        self.diags.push(
                            Diag::new(
                                "E0428",
                                span,
                                format!(
                                    "`{}` on `{}` in code needs the bound `{}: Eq`",
                                    op.symbol(),
                                    ty_str(&lt),
                                    ty_str(&lt)
                                ),
                            )
                            .fix(
                                format!("add `Eq` (or `Ord`) to the bounds of `{}`", ty_str(&lt)),
                                None,
                            ),
                        );
                    }
                    return TypeKind::Bool;
                }
                if matches!(op, BinOp::Eq | BinOp::Ne)
                    && (matches!(
                        lt,
                        TypeKind::Named { .. } | TypeKind::Array(..) | TypeKind::Box(_)
                    ) || slice)
                {
                    if mode != Mode::Exec
                        && let Some(c) = self.recursive_with_vec(&lt)
                    {
                        self.diags.push(
                            Diag::new(
                                "E0431",
                                span,
                                format!(
                                    "`{}` on `{}` is not defined: `{}` is recursive and holds a `Vec`",
                                    op.symbol(),
                                    ty_str(&lt),
                                    ty_str(&c)
                                ),
                            )
                            .fix(
                                "compare the parts that matter, or write a recursive spec fn over them",
                                None,
                            ),
                        );
                    }
                    if mode == Mode::Exec {
                        let fix = if matches!(lt, TypeKind::Box(_)) {
                            format!(
                                "compare the values: `*{} {} *{}`",
                                crate::fmt::expr_text(l),
                                op.symbol(),
                                crate::fmt::expr_text(r)
                            )
                        } else {
                            "compare the fields (or `match` the variants) in code".into()
                        };
                        self.diags.push(
                            Diag::new(
                                "E0425",
                                span,
                                format!(
                                    "`{}` on `{}` is only defined in specifications",
                                    op.symbol(),
                                    ty_str(&lt)
                                ),
                            )
                            .fix(fix, None),
                        );
                    }
                    return TypeKind::Bool;
                }
                let ok = match op {
                    BinOp::Eq | BinOp::Ne => is_scalar(&lt),
                    // Rust's `&`, `|`, `^` on `bool` evaluate both sides.
                    _ if op.is_bit() => is_int(&lt) || lt == TypeKind::Bool,
                    // `f64`: IEEE arithmetic and comparisons; the remainder
                    // is not in the first range (ADR-0061 §3).
                    BinOp::Rem => is_int(&lt),
                    // A `char` compares by its scalar value and `false < true`
                    // (Rust's `Ord`, ADR-0046 §1).
                    _ if op.is_cmp() && matches!(lt, TypeKind::Char | TypeKind::Bool) => true,
                    _ => is_int(&lt) || lt == TypeKind::F64,
                };
                if !ok {
                    let d = Diag::new(
                        "E0401",
                        span,
                        format!("`{}` is not defined for `{}`", op.symbol(), ty_str(&lt)),
                    );
                    let d = if lt == TypeKind::F64 && op == BinOp::Rem {
                        d.fix(
                            "`%` on `f64` (Rust's truncated remainder) is not supported yet (ADR-0061 §3): compute `x - y * q` with the quotient you need",
                            None,
                        )
                    } else if lt == TypeKind::F64 {
                        d.fix(
                            "`f64` has `+ - * /`, unary `-` and the comparisons; bit operations are on integers",
                            None,
                        )
                    } else if op.is_bit() {
                        d.fix(
                            "`&`, `|` and `^` take two integers of one type, or two `bool`s",
                            None,
                        )
                    } else {
                        d
                    };
                    self.diags.push(d);
                    return if valued {
                        TypeKind::Error
                    } else {
                        TypeKind::Bool
                    };
                }
                if valued { lt } else { TypeKind::Bool }
            }
        }
    }

    /// The terms of `assert(e) by (bit_vector)` (ADR-0048 §4): integer,
    /// `f64` (ADR-0061 §5) and `bool` values built from variables,
    /// literals, integer and `f64` constants,
    /// operators, `if`, `let` blocks, integer methods with an integer value
    /// and spec fn calls (whose bodies the prover unfolds, E0818 when it
    /// cannot). A scalar read of another value (an element, a field, a
    /// value behind a reference, a method of a non-scalar receiver such as
    /// `v.len()`) is a variable of the sub-proof (`verify::abstract_reads`) unless it names a `let` of the assertion.
    /// Anything else (a quantifier, `old`, a data value) is E0515.
    fn bit_vector_terms(&mut self, e: &Expr, bound: &mut Vec<String>) {
        let ty = self
            .types
            .get(&(e.span.file, e.span.lo, e.span.hi))
            .cloned()
            .unwrap_or(TypeKind::Error);
        let scalar = is_scalar(&ty);
        let what = match &e.kind {
            _ if ty == TypeKind::Error => return,
            ExprKind::Int(..)
            | ExprKind::Float(_)
            | ExprKind::ByteLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::Bool(_)
                if scalar =>
            {
                None
            }
            ExprKind::Path(p) if int_const(p).is_some() || f64_const(p).is_some() => None,
            ExprKind::Index { .. } | ExprKind::Field { .. } | ExprKind::Deref(_)
                if scalar && !bound.iter().any(|b| mentions(e, b)) =>
            {
                None
            }
            ExprKind::Method { recv, .. } if scalar && conv_call(recv).is_some() => {
                let (_, args) = conv_call(recv).unwrap();
                args.iter().for_each(|a| self.bit_vector_terms(a, bound));
                None
            }
            ExprKind::Method { recv, .. }
                if scalar
                    && !self
                        .types
                        .get(&(recv.span.file, recv.span.lo, recv.span.hi))
                        .is_some_and(is_scalar)
                    && !bound.iter().any(|b| mentions(e, b)) =>
            {
                None
            }
            ExprKind::Var(_) if scalar => None,
            ExprKind::Var(_) => Some(format!("a value of type `{}`", ty_str(&ty))),
            ExprKind::Unary(_, x) if scalar => {
                self.bit_vector_terms(x, bound);
                None
            }
            ExprKind::Binary(_, a, b) if scalar => {
                self.bit_vector_terms(a, bound);
                self.bit_vector_terms(b, bound);
                None
            }
            ExprKind::If { cond, then, els } if scalar => {
                self.bit_vector_terms(cond, bound);
                self.bit_vector_block(then, bound);
                if let Some(x) = els {
                    self.bit_vector_terms(x, bound);
                }
                None
            }
            ExprKind::Block(b) if scalar => {
                self.bit_vector_block(b, bound);
                None
            }
            ExprKind::Call { args, .. } if scalar => {
                args.iter().for_each(|a| self.bit_vector_terms(a, bound));
                None
            }
            ExprKind::Method { recv, args, .. } if scalar => {
                self.bit_vector_terms(recv, bound);
                args.iter().for_each(|a| self.bit_vector_terms(a, bound));
                None
            }
            ExprKind::Index { .. } => Some("an element".to_string()),
            ExprKind::Field { .. } => Some("a field".to_string()),
            ExprKind::Quant { .. } => Some("a quantifier".to_string()),
            ExprKind::Old(_) => Some("an entry value (`old`)".to_string()),
            ExprKind::Deref(_) => Some("a value behind a reference".to_string()),
            _ if !scalar => Some(format!("a value of type `{}`", ty_str(&ty))),
            _ => Some("not a bit-vector term".to_string()),
        };
        if let Some(what) = what {
            let d = Diag::new(
                "E0515",
                e.span,
                format!(
                    "`by (bit_vector)` takes integer, `f64` and `bool` terms: `{}` is {what}",
                    crate::fmt::expr_text(e)
                ),
            )
            .fix(
                "assert over integer and `bool` terms: an element, a field or a length is one when it names no `let` of the assertion; a quantified fact is a `proof fn` over one value",
                None,
            );
            self.diags.push(d);
        }
    }

    fn bit_vector_block(&mut self, b: &Block, bound: &mut Vec<String>) {
        let n = bound.len();
        for s in &b.stmts {
            if let Stmt::Let { name, init, .. } = s {
                self.bit_vector_terms(init, bound);
                bound.push(name.name.clone());
            }
        }
        if let Some(t) = &b.tail {
            self.bit_vector_terms(t, bound);
        }
        bound.truncate(n);
    }

    /// `a << s`, `a >> s` (ADR-0048 §2): `a` is an integer and so is the
    /// amount `s`, of any integer type as in Rust (a literal amount is a
    /// `u32`, the type of Rust's `shl` methods); the value has `a`'s type.
    /// The amount's range is a proof obligation (E0803).
    #[allow(clippy::too_many_arguments)]
    fn shift(
        &mut self,
        cx: &mut FnCtx,
        op: BinOp,
        l: &Expr,
        r: &Expr,
        expected: Option<&TypeKind>,
        mode: Mode,
        span: Span,
    ) -> TypeKind {
        let lt = self.expr(cx, l, expected.filter(|t| is_int(t)), mode);
        self.width_counts(l);
        // Only a literal amount is a `u32`: an amount with a type of its own
        // keeps it (`x >> (match b { None => 1, Some(v) => v })` with
        // `v: u8`), as Rust infers it.
        let hint = untyped_literal(r).then_some(&TypeKind::Int(IntTy::U32));
        let rt = self.expr(cx, r, hint, mode);
        if lt == TypeKind::Error || rt == TypeKind::Error {
            return TypeKind::Error;
        }
        if !is_int(&lt) {
            self.diags.push(
                Diag::new(
                    "E0401",
                    span,
                    format!("`{}` is not defined for `{}`", op.symbol(), ty_str(&lt)),
                )
                .fix("only integers shift", None),
            );
            return TypeKind::Error;
        }
        if !is_int(&rt) {
            self.diags.push(
                Diag::new(
                    "E0401",
                    r.span,
                    format!("a shift amount is an integer, found `{}`", ty_str(&rt)),
                )
                .fix(
                    "shift by an integer of any type: `x << k` with `k: u32`",
                    None,
                ),
            );
            return TypeKind::Error;
        }
        lt
    }

    fn method(
        &mut self,
        cx: &mut FnCtx,
        recv: &Expr,
        name: &Ident,
        args: &[Expr],
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        // A string literal receiver is a `&str` where the method is a text
        // function of the standard library, which takes it as an argument
        // (`"key=v".find("=")`, ADR-0092 §2); elsewhere E0409 as before.
        let lit = matches!(recv.kind, ExprKind::StrLit(_));
        let rt = if lit {
            let t = text::str_ref();
            self.types.insert(Self::key_of(recv), t.clone());
            t
        } else {
            self.expr(cx, recv, None, mode)
        };
        // The receiver's error is reported; its methods would only repeat it.
        if rt == TypeKind::Error {
            for a in args {
                self.expr(cx, a, None, mode);
            }
            return TypeKind::Error;
        }
        if name.name == "clone" && self.builtin_clone(&rt) {
            return self.clone_method(cx, &rt, name, args, span, mode);
        }
        match self.method_target(cx, &rt, recv, name, args, span) {
            Some(Some(t)) => {
                // `x.f(..)` is `T::f(adjust(x), ..)` (ADR-0051): checked as
                // that call, and rewritten to it by `check_resolved`.
                let call = method_call(recv.clone(), name, args.to_vec(), &t, span);
                self.methods.insert((span.file, span.lo, span.hi), t);
                return self.expr(cx, &call, None, mode);
            }
            Some(None) => {
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                return TypeKind::Error;
            }
            None => {}
        }
        if lit {
            self.expr(cx, recv, None, mode);
            for a in args {
                self.expr(cx, a, None, mode);
            }
            return TypeKind::Error;
        }
        if is_text(&rt) {
            return self.text_method(cx, recv, &rt, name, args, span, mode);
        }
        if rt == TypeKind::Char {
            return self.char_method(cx, name, args, mode);
        }
        if let Some(et) = vec_elem(&rt).cloned() {
            return self.vec_method(cx, recv, &rt, et, name, args, span, mode);
        }
        let value = match &rt {
            TypeKind::Ref { inner, .. } => &inner.kind,
            t => t,
        };
        if let TypeKind::Named { path, .. } = value {
            let tp = path.join("::");
            if (tp == "Option" || tp == "Result")
                && matches!(name.name.as_str(), "unwrap" | "expect")
            {
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                let arms = if tp == "Option" {
                    "None => .., Some(v) => v"
                } else {
                    "Ok(v) => v, Err(e) => .."
                };
                self.diags.push(
                    Diag::new("E0229", span, format!("`.{}()` is not allowed", name.name))
                        .fix(format!("`match` both cases: `match x {{ {arms} }}`"), None),
                );
                return TypeKind::Error;
            }
        }
        if *value == TypeKind::F64 {
            return self.f64_method(cx, &rt, name, args, mode);
        }
        match name.name.as_str() {
            "copy_within" if elem_of(&rt).is_some() => {
                let et = elem_of(&rt).cloned().expect("an element type");
                self.copy_within(cx, recv, &rt, &et, name, args, span, mode)
            }
            "len" => {
                if !args.is_empty() {
                    self.err("E0405", name.span, "`len` takes no arguments");
                }
                if elem_of(&rt).is_none() && rt != TypeKind::Error {
                    self.err(
                        "E0404",
                        name.span,
                        format!("`len` is not defined for `{}`", ty_str(&rt)),
                    );
                    return TypeKind::Error;
                }
                TypeKind::Int(IntTy::Usize)
            }
            "wrapping_add" | "wrapping_sub" | "wrapping_mul" | "saturating_add"
            | "saturating_sub" | "saturating_mul" | "checked_add" | "checked_sub"
            | "checked_mul" | "checked_div" | "checked_rem" => {
                if args.len() != 1 {
                    self.err(
                        "E0405",
                        name.span,
                        format!("`{}` takes one argument", name.name),
                    );
                    return TypeKind::Error;
                }
                let at = self.expr(cx, &args[0], Some(&rt), mode);
                if !is_int(&rt) && rt != TypeKind::Error {
                    self.err(
                        "E0404",
                        name.span,
                        format!("`{}` is not defined for `{}`", name.name, ty_str(&rt)),
                    );
                    return TypeKind::Error;
                }
                self.expect_ty(&at, &rt, args[0].span);
                // `checked_*` is `Some` exactly when the result is in range
                // (ADR-0028 §3).
                if name.name.starts_with("checked_") && rt != TypeKind::Error {
                    return option_of(rt);
                }
                rt
            }
            // The bytes of an integer (ADR-0048 §2): a
            // `[u8; w / 8]`, most or least significant first.
            m @ ("to_be_bytes" | "to_le_bytes") => {
                if !args.is_empty() {
                    self.diags.push(
                        Diag::new("E0405", name.span, format!("`{m}` takes no arguments"))
                            .fix(format!("write `x.{m}()` (Rust's signature)"), None),
                    );
                    return TypeKind::Error;
                }
                match &rt {
                    TypeKind::Int(i) => bytes_ty(*i),
                    TypeKind::Error => TypeKind::Error,
                    _ => {
                        self.diags.push(
                            Diag::new(
                                "E0404",
                                name.span,
                                format!("`{m}` is not defined for `{}`", ty_str(&rt)),
                            )
                            .fix("bit methods are methods of the integer types", None),
                        );
                        TypeKind::Error
                    }
                }
            }
            // Bit methods (ADR-0048 §2), Rust's signatures:
            // the amount is a `u32` and the counts are `u32`s.
            m if bit_method_arity(m).is_some() => {
                let arity = bit_method_arity(m).expect("a bit method");
                if args.len() != arity {
                    let (n, form) = if arity == 0 {
                        ("no arguments", format!("`x.{m}()`"))
                    } else {
                        (
                            "one argument",
                            format!("`x.{m}(n)` with an amount `n: u32`"),
                        )
                    };
                    self.diags.push(
                        Diag::new("E0405", name.span, format!("`{m}` takes {n}"))
                            .fix(format!("write {form} (Rust's signature)"), None),
                    );
                    return TypeKind::Error;
                }
                let u32t = TypeKind::Int(IntTy::U32);
                let at = args.first().map(|a| self.expr(cx, a, Some(&u32t), mode));
                if !is_int(&rt) {
                    if rt != TypeKind::Error {
                        self.diags.push(
                            Diag::new(
                                "E0404",
                                name.span,
                                format!("`{m}` is not defined for `{}`", ty_str(&rt)),
                            )
                            .fix("bit methods are methods of the integer types", None),
                        );
                    }
                    return TypeKind::Error;
                }
                if let (Some(at), Some(a)) = (at, args.first()) {
                    self.expect_ty(&at, &u32t, a.span);
                }
                // `is_power_of_two` is a method of the unsigned types only
                // (Rust's); `checked_shl`/`checked_shr` are `Some` exactly
                // when the amount is below the width.
                if m == "is_power_of_two" {
                    if rt.is_signed() {
                        self.diags.push(
                            Diag::new(
                                "E0404",
                                name.span,
                                format!("`{m}` is not defined for `{}`", ty_str(&rt)),
                            )
                            .fix(
                                "it is a method of the unsigned integer types (Rust's)",
                                None,
                            ),
                        );
                        return TypeKind::Error;
                    }
                    return TypeKind::Bool;
                }
                if m.starts_with("checked_") {
                    return option_of(rt);
                }
                if is_bit_count(m) { u32t } else { rt }
            }
            "into" | "try_into" if is_int(&rt) => {
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                self.diags.push(
                    Diag::new(
                        "E0212",
                        name.span,
                        format!("`.{}()` is not used", name.name),
                    )
                    .fix(
                        format!(
                            "write `{} as T` with the target type `T`",
                            crate::fmt::expr_text(recv)
                        ),
                        None,
                    ),
                );
                TypeKind::Error
            }
            other => {
                let fix = match other {
                    "unwrap" | "expect" => {
                        Some("handle each case explicitly; panics are not allowed")
                    }
                    "is_ok" | "is_err" | "is_some" | "is_none" | "ok" | "err" | "ok_or"
                    | "map_err" | "and_then" | "unwrap_or" | "unwrap_or_else"
                    | "unwrap_or_default" => Some(
                        "`match` both cases: `match x { Ok(v) => .., Err(e) => .. }`, of an `Option` `match x { None => .., Some(v) => .. }`",
                    ),
                    "iter" | "iter_mut" | "into_iter" | "map" | "for_each" => {
                        Some("use `while` with an index")
                    }
                    "clone" => Some("arrays and scalars are copied by value; remove `.clone()`"),
                    "pow" | "abs" | "overflowing_add" | "overflowing_sub" | "overflowing_mul" => {
                        Some(
                            "not available; use `checked_*`, `saturating_*` or `wrapping_*` (ADR-0028 §3)",
                        )
                    }
                    _ => None,
                };
                let mut d = Diag::new("E0404", name.span, format!("unknown method `{other}`"));
                if let Some(f) = fix {
                    d = d.fix(f, None);
                }
                self.diags.push(d);
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                TypeKind::Error
            }
        }
    }

    /// The user function `x.f(..)` names (ADR-0051): `f` of the inherent
    /// `impl` of `x`'s type (the type behind one reference), else the one
    /// trait that has `f` among the bounds of a type parameter or the
    /// traits the type implements. `None` when it names none (a built-in
    /// method, or an unknown one, reported by the caller); `Some(None)`
    /// when the call is reported here (E0313, E0314).
    fn method_target(
        &mut self,
        cx: &FnCtx,
        rt: &TypeKind,
        recv: &Expr,
        name: &Ident,
        args: &[Expr],
        span: Span,
    ) -> Option<Option<MethodTarget>> {
        let (value, by_ref) = match rt {
            TypeKind::Ref { inner, .. } => (&inner.kind, true),
            t => (t, false),
        };
        // The inherent `impl` first, as in Rust.
        if let TypeKind::Named { path, .. } = value
            && self.adts.contains_key(&path.join("::"))
        {
            let tp = path.join("::");
            let fp = format!("{tp}::{}", name.name);
            if let Some(sig) = self.fns.get(&fp).filter(|s| s.trait_of.is_none()).cloned() {
                let own =
                    |t: &TypeKind| matches!(t, TypeKind::Named { path: q, .. } if *q == *path);
                let Some(adjust) = receiver_adjust(sig.params.first(), by_ref, own) else {
                    self.not_a_method(cx, &tp, recv, name, args, span, true, None);
                    return Some(None);
                };
                if self.shared_receiver(cx, rt, &sig, &tp, recv, name) {
                    return Some(None);
                }
                if sig.generics.len() > sig.impl_generics {
                    self.not_a_method(cx, &tp, recv, name, args, span, false, Some(adjust));
                    return Some(None);
                }
                let ig = &sig.generics[..sig.impl_generics];
                let mut m = BTreeMap::new();
                if let Some(first) = sig.params.first() {
                    let decl = match first {
                        TypeKind::Ref { inner, .. } => &inner.kind,
                        t => t,
                    };
                    unify(decl, value, ig, &mut m);
                }
                let type_args = ig
                    .iter()
                    .map(|g| m.get(&g.name).cloned().unwrap_or(TypeKind::Error))
                    .collect();
                let mut path: Vec<String> = path.clone();
                path.push(name.name.clone());
                return Some(Some(MethodTarget {
                    path,
                    type_args,
                    adjust,
                }));
            }
        }
        // A text function of the standard library (ADR-0092 §2):
        // `s.starts_with(p)` is `std::str::starts_with(s, p)`, a `String`
        // passed as its text. The built-in methods come first.
        if matches!(value, TypeKind::String | TypeKind::Str)
            && !builtin_method_name(&name.name)
            && let Some(sig) = self.fns.get(&format!("std::str::{}", name.name))
            && sig.generics.is_empty()
            && sig.params.first().is_some_and(is_text)
        {
            let adjust = if *value == TypeKind::Str {
                Adjust::Value
            } else {
                Adjust::AsStr
            };
            return Some(Some(MethodTarget {
                path: vec!["std".into(), "str".into(), name.name.clone()],
                type_args: Vec::new(),
                adjust,
            }));
        }
        // The traits that could name it: a type parameter's bounds, or the
        // traits with an `impl` for the type. A built-in method of a
        // built-in type comes first (Rust's inherent methods).
        let user_type = matches!(value, TypeKind::Named { path, .. } if self.adts.contains_key(&path.join("::")));
        let traits: Vec<String> = match value {
            TypeKind::Param(p) => self
                .tparams
                .iter()
                .filter(|t| t.name == *p)
                .flat_map(|t| t.bounds.iter().cloned())
                .collect(),
            _ if !user_type && builtin_method_name(&name.name) => return None,
            TypeKind::Error | TypeKind::Never => return None,
            t => self
                .trait_impls
                .iter()
                .chain(&self.rejected_impls)
                .filter(|i| i.matches(t).is_some())
                .map(|i| i.trait_path.clone())
                .collect(),
        };
        let candidates = traits.clone();
        let mut with: Vec<String> = traits
            .into_iter()
            .filter(|t| {
                self.traits
                    .get(t)
                    .is_some_and(|i| i.methods.contains(&name.name))
            })
            .collect();
        with.sort();
        with.dedup();
        match with.as_slice() {
            [] if user_type || matches!(value, TypeKind::Param(_)) => {
                self.unknown_method(cx, value, name, &candidates);
                Some(None)
            }
            [] => None,
            [tr] => {
                let fp = format!("{tr}::{}", name.name);
                let sig = self.fns.get(&fp)?.clone();
                let own = |t: &TypeKind| *t == TypeKind::Param("Self".into());
                let Some(adjust) = receiver_adjust(sig.params.first(), by_ref, own) else {
                    self.not_a_method(cx, tr, recv, name, args, span, true, None);
                    return Some(None);
                };
                if self.shared_receiver(cx, rt, &sig, tr, recv, name) {
                    return Some(None);
                }
                if sig.generics.len() > sig.impl_generics {
                    self.not_a_method(cx, tr, recv, name, args, span, false, Some(adjust));
                    return Some(None);
                }
                let mut path: Vec<String> = tr.split("::").map(String::from).collect();
                path.push(name.name.clone());
                Some(Some(MethodTarget {
                    path,
                    type_args: Vec::new(),
                    adjust,
                }))
            }
            several => {
                let shown: Vec<String> = several
                    .iter()
                    .map(|t| Self::variant_text(t, &name.name, &cx.mod_path))
                    .collect();
                self.diags.push(
                    Diag::new(
                        "E0313",
                        name.span,
                        format!(
                            "`{}` is a method of more than one trait of `{}`: `{}`",
                            name.name,
                            ty_str_in(value, &cx.mod_path),
                            shown.join("`, `")
                        ),
                    )
                    .fix(
                        format!("call the one you mean by path: `{}(..)`", shown[0]),
                        None,
                    ),
                );
                Some(None)
            }
        }
    }

    /// E0401 for a shared receiver (`x: &T`) of a `self: &mut T` method:
    /// a reference is passed as it is (one step, ADR-0051), so the call
    /// would write through a `&`. Whether it was reported.
    fn shared_receiver(
        &mut self,
        cx: &FnCtx,
        rt: &TypeKind,
        sig: &FnSig,
        owner: &str,
        recv: &Expr,
        name: &Ident,
    ) -> bool {
        let shared = matches!(rt, TypeKind::Ref { mutable: false, .. });
        let wants_mut = matches!(
            sig.params.first(),
            Some(TypeKind::Ref { mutable: true, .. })
        );
        if !(shared && wants_mut) {
            return false;
        }
        let callee = Self::variant_text(owner, &name.name, &cx.mod_path);
        self.diags.push(
            Diag::new(
                "E0401",
                recv.span,
                format!(
                    "`{callee}` takes `self: &mut`, found the shared reference `{}`",
                    ty_str_in(rt, &cx.mod_path)
                ),
            )
            .fix(
                format!(
                    "pass a `&mut {}` receiver: declare `{}` with that type",
                    match rt {
                        TypeKind::Ref { inner, .. } => ty_str_in(&inner.kind, &cx.mod_path),
                        t => ty_str_in(t, &cx.mod_path),
                    },
                    crate::fmt::expr_text(recv)
                ),
                None,
            ),
        );
        true
    }

    /// E0404 for a method name that neither the type's `impl` nor its
    /// traits (`traits`: the bounds or the implemented traits) have, with
    /// the methods it does have.
    fn unknown_method(&mut self, cx: &FnCtx, value: &TypeKind, name: &Ident, traits: &[String]) {
        let mut have: Vec<String> = Vec::new();
        if let TypeKind::Named { path, .. } = value {
            let prefix = format!("{}::", path.join("::"));
            for (p, sig) in &self.fns {
                if let Some(m) = p.strip_prefix(&prefix)
                    && !m.contains("::")
                    && sig.trait_of.is_none()
                    && sig.in_impl
                    && sig.params.first().is_some_and(|t| {
                        let t = match t {
                            TypeKind::Ref { inner, .. } => &inner.kind,
                            t => t,
                        };
                        matches!(t, TypeKind::Named { path: q, .. } if q == path)
                    })
                {
                    have.push(m.to_string());
                }
            }
        }
        for t in traits {
            if let Some(i) = self.traits.get(t) {
                have.extend(i.methods.iter().cloned());
            }
        }
        have.sort();
        have.dedup();
        let ty = ty_str_in(value, &cx.mod_path);
        let copied = name.name == "clone"
            && matches!(value, TypeKind::Named { .. })
            && !is_move_in(value, &self.adts, &self.moving_params());
        let fix = if copied {
            // Only a value that owns memory has the built-in copy
            // (ADR-0141 §1).
            format!("a `{ty}` is copied by value; remove `.clone()`")
        } else if have.is_empty() {
            format!(
                "`{ty}` has no methods; define `{}` in an `impl` of it",
                name.name
            )
        } else {
            format!("the methods of `{ty}` are `{}`", have.join("`, `"))
        };
        self.diags.push(
            Diag::new(
                "E0404",
                name.span,
                format!("unknown method `{}` of `{ty}`", name.name),
            )
            .fix(fix, None),
        );
    }

    /// E0314: `x.f(..)` names a function of `owner` that is not called as a
    /// method; the fix is the call by path. A function without a receiver
    /// (`no_receiver`) does not take `x`; one with type parameters of its
    /// own takes them written out.
    #[allow(clippy::too_many_arguments)]
    fn not_a_method(
        &mut self,
        cx: &FnCtx,
        owner: &str,
        recv: &Expr,
        name: &Ident,
        args: &[Expr],
        span: Span,
        no_receiver: bool,
        adjust: Option<Adjust>,
    ) {
        let callee = Self::variant_text(owner, &name.name, &cx.mod_path);
        let x = crate::fmt::expr_text(recv);
        let first = match adjust {
            Some(Adjust::Ref) => Some(format!("&{x}")),
            Some(Adjust::RefMut) => Some(format!("&mut {x}")),
            Some(Adjust::Value) => Some(x),
            Some(Adjust::AsStr) => Some(format!("{x}.as_str()")),
            None => None,
        };
        let all: Vec<String> = first
            .into_iter()
            .chain(args.iter().map(crate::fmt::expr_text))
            .collect();
        let (why, call) = if no_receiver {
            (
                "it has no receiver",
                format!("{callee}({})", all.join(", ")),
            )
        } else {
            (
                "it has type parameters of its own",
                format!("{callee}::<..>({})", all.join(", ")),
            )
        };
        self.diags.push(
            Diag::new(
                "E0314",
                span,
                format!("`{callee}` is not called as a method: {why}"),
            )
            .fix(format!("call it by path: `{call}`"), None),
        );
    }

    /// A method of `f64` (ADR-0061 §3): `sqrt`, `abs`, `is_nan` and
    /// `is_finite` take no argument, `min` and `max` one `f64`, as in Rust.
    fn f64_method(
        &mut self,
        cx: &mut FnCtx,
        rt: &TypeKind,
        name: &Ident,
        args: &[Expr],
        mode: Mode,
    ) -> TypeKind {
        let m = name.name.as_str();
        let Some((arity, ret)) = f64_method_sig(m) else {
            for a in args {
                self.expr(cx, a, None, mode);
            }
            let fix = match m {
                "to_bits" | "from_bits" | "to_be_bytes" | "to_le_bytes" | "to_ne_bytes" => {
                    "bit reinterpretation of `f64` is not available (ADR-0061 §4: NaN payloads are not portable)".to_string()
                }
                "total_cmp" | "partial_cmp" | "clamp" => {
                    "not available yet (ADR-0061 open question 4): compare with `<`, `<=`, `>`, `>=`".to_string()
                }
                "round" | "floor" | "ceil" | "trunc" | "fract" | "rem_euclid" | "div_euclid"
                | "signum" | "copysign" | "mul_add" | "recip" | "to_int_unchecked" => {
                    "not available yet: the `f64` methods are `sqrt`, `abs`, `min`, `max`, `is_nan` and `is_finite` (ADR-0061 §3)".to_string()
                }
                _ => "the `f64` methods are `sqrt`, `abs`, `min`, `max`, `is_nan` and `is_finite` (ADR-0061 §3); libm functions (`sin`, `exp`, `ln`, `powf`, ..) are not available (open question 2)".to_string(),
            };
            self.diags.push(
                Diag::new("E0404", name.span, format!("unknown method `{m}` of `f64`"))
                    .fix(fix, None),
            );
            return TypeKind::Error;
        };
        if args.len() != arity {
            let form = if arity == 0 {
                format!("`x.{m}()`")
            } else {
                format!("`x.{m}(y)` with `y: f64`")
            };
            self.diags.push(
                Diag::new(
                    "E0405",
                    name.span,
                    format!(
                        "`{m}` takes {}",
                        if arity == 0 {
                            "no arguments"
                        } else {
                            "one argument"
                        }
                    ),
                )
                .fix(format!("write {form} (Rust's signature)"), None),
            );
            for a in args {
                self.expr(cx, a, None, mode);
            }
            return TypeKind::Error;
        }
        if let Some(a) = args.first() {
            let at = self.expr(cx, a, Some(&TypeKind::F64), mode);
            self.expect_ty(&at, &TypeKind::F64, a.span);
        }
        let _ = rt;
        ret
    }

    /// `a.copy_within(lo..hi, dest)` on an array, a `&mut [T]` or a `Vec<T>`
    /// with `T: Copy` (ADR-0083): copies `a[lo..hi]` to `a[dest..]` in
    /// place (the ranges may overlap). The bounds are proof obligations
    /// (E0805). `v.extend_from_within(lo..hi)` (ADR-0199) is the same with
    /// the end of a `Vec` for the destination.
    #[allow(clippy::too_many_arguments)]
    fn copy_within(
        &mut self,
        cx: &mut FnCtx,
        recv: &Expr,
        rt: &TypeKind,
        et: &TypeKind,
        name: &Ident,
        args: &[Expr],
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let usize_ty = TypeKind::Int(IntTy::Usize);
        let range = args.first().and_then(|a| match &a.kind {
            ExprKind::Range { lo, hi, .. } => Some((lo, hi)),
            _ => None,
        });
        let m = name.name.as_str();
        let extend = m == "extend_from_within";
        match (range, args.len()) {
            (Some((lo, hi)), n) if n == if extend { 1 } else { 2 } => {
                for x in [&**lo, &**hi].into_iter().chain(&args[1..]) {
                    let t = self.expr(cx, x, Some(&usize_ty), mode);
                    self.expect_ty(&t, &usize_ty, x.span);
                }
            }
            _ => {
                for a in args {
                    if !matches!(a.kind, ExprKind::Range { .. }) {
                        self.expr(cx, a, None, mode);
                    }
                }
                let (msg, fix) = if extend {
                    (
                        "`extend_from_within` takes a range: `v.extend_from_within(lo..hi)`",
                        "give the part to append as `lo..hi`",
                    )
                } else {
                    (
                        "`copy_within` takes a range and a destination: `a.copy_within(lo..hi, dest)`",
                        "give the source as `lo..hi` and the destination index",
                    )
                };
                self.diags
                    .push(Diag::new("E0405", name.span, msg).fix(fix, None));
                return TypeKind::Error;
            }
        }
        if mode != Mode::Exec {
            if cx.ghost {
                self.ghost_violation(
                    span,
                    &format!("`.{m}()`"),
                    "change the value outside the `proof` block",
                );
            } else {
                self.diags.push(
                    Diag::new(
                        "E0503",
                        span,
                        format!("`.{m}()` is not allowed in a specification"),
                    )
                    .fix(
                        "state the result with a predicate over the old and new values",
                        None,
                    ),
                );
            }
            return TypeKind::Unit;
        }
        self.copied(et, name);
        let shared_slice = matches!(rt, TypeKind::Ref { mutable: false, .. });
        if (shared_slice || !Self::writable(cx, recv)) && *rt != TypeKind::Error {
            let fix = if matches!(rt, TypeKind::Ref { .. }) {
                "take the parameter as `&mut`"
            } else {
                "declare it with `let mut`"
            };
            self.diags.push(
                Diag::new(
                    "E0408",
                    recv.span,
                    format!("`.{m}()` needs a mutable receiver"),
                )
                .fix(fix, None),
            );
        }
        TypeKind::Unit
    }

    /// The argument of `v.extend_from_slice(s)` (ADR-0199): a `&[T]` that is
    /// no part of `v` (its buffer may move while it grows), `T: Copy`.
    fn extend_arg(
        &mut self,
        cx: &mut FnCtx,
        recv: &Expr,
        et: &TypeKind,
        name: &Ident,
        args: &[Expr],
        mode: Mode,
    ) {
        self.copied(et, name);
        for a in args {
            self.ref_arg(cx, a, false, &mk(TypeKind::Slice(mk(et.clone()))), mode);
            if let (Some(v), Some(s)) = (place_path(recv), place_path(a))
                && v.iter().zip(&s).all(|(x, y)| x == y)
            {
                self.diags.push(
                    Diag::new(
                        "E0410",
                        a.span,
                        format!("`{}` grows here and is also read by the argument", v[0]),
                    )
                    .fix(
                        "append a part of the `Vec` itself with `v.extend_from_within(lo..hi)`",
                        None,
                    ),
                );
            }
        }
    }

    /// E0404 when a method that copies elements is called on elements that
    /// move (ADR-0083, ADR-0199).
    fn copied(&mut self, et: &TypeKind, name: &Ident) {
        if !self.is_copy(et) && *et != TypeKind::Error {
            self.diags.push(
                Diag::new(
                    "E0404",
                    name.span,
                    format!(
                        "`{}` copies elements, and `{}` moves",
                        name.name,
                        ty_str(et)
                    ),
                )
                .fix(
                    "move the elements one by one, or keep elements of a `Copy` type",
                    None,
                ),
            );
        }
    }

    /// Whether `x.clone()` on a receiver of type `rt` is the built-in deep
    /// copy (ADR-0141 §1): a type that owns memory, a struct, enum, `Box`
    /// or array, with no `clone` of its own (an inherent function or a
    /// trait's method comes first, as every method does).
    fn builtin_clone(&self, rt: &TypeKind) -> bool {
        let value = match rt {
            TypeKind::Ref { inner, .. } => &inner.kind,
            t => t,
        };
        let own = match value {
            TypeKind::Box(_) | TypeKind::Array(..) => false,
            TypeKind::Named { path, .. } => {
                let tp = path.join("::");
                self.fns
                    .get(&format!("{tp}::clone"))
                    .is_some_and(|s| s.trait_of.is_none())
                    || self
                        .trait_impls
                        .iter()
                        .chain(&self.rejected_impls)
                        .filter(|i| i.matches(value).is_some())
                        .any(|i| {
                            self.traits
                                .get(&i.trait_path)
                                .is_some_and(|t| t.methods.iter().any(|m| m == "clone"))
                        })
            }
            _ => return false,
        };
        !own && is_move_in(value, &self.adts, &self.moving_params())
    }

    /// The built-in `clone` of a value that owns memory (ADR-0141): a new
    /// value equal to the receiver, owning its own memory.
    fn clone_method(
        &mut self,
        cx: &mut FnCtx,
        rt: &TypeKind,
        name: &Ident,
        args: &[Expr],
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        for a in args {
            self.expr(cx, a, None, mode);
        }
        let value = match rt {
            TypeKind::Ref { inner, .. } => inner.kind.clone(),
            t => t.clone(),
        };
        if let Some(why) = clone_blocked(&value, &self.adts, &self.moving_params()) {
            self.no_clone(name.span, &value, why);
            return TypeKind::Error;
        }
        if !args.is_empty() {
            self.diags.push(
                Diag::new(
                    "E0405",
                    name.span,
                    format!("`clone` takes 0 argument(s), found {}", args.len()),
                )
                .fix("write `x.clone()`", None),
            );
        }
        if mode == Mode::Exec {
            cx.need_own(Effects::ALLOC, || format!("`{}::clone`", ty_str(&value)));
        } else {
            self.diags.push(
                Diag::new(
                    "E0503",
                    span,
                    "`.clone()` is not allowed in a specification",
                )
                .fix(
                    "a specification reads the value itself: remove `.clone()`",
                    None,
                ),
            );
        }
        value
    }

    /// E0404 for a `clone` the language does not build (ADR-0141 §2).
    fn no_clone(&mut self, at: Span, t: &TypeKind, why: &str) {
        self.diags.push(
            Diag::new(
                "E0404",
                at,
                format!("`clone` is not defined for `{}`", ty_str(t)),
            )
            .fix(why, None),
        );
    }

    /// A built-in method of `Vec<T>` (ADR-0031 §1): `push`, `pop`, `len`,
    /// `truncate`, `clone`, `copy_within`; `as_slice` / `as_mut_slice` only
    /// as arguments.
    #[allow(clippy::too_many_arguments)]
    fn vec_method(
        &mut self,
        cx: &mut FnCtx,
        recv: &Expr,
        rt: &TypeKind,
        et: TypeKind,
        name: &Ident,
        args: &[Expr],
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let m = name.name.as_str();
        if mode == Mode::Exec
            && matches!(
                m,
                "push" | "clone" | "extend_from_slice" | "extend_from_within" | "resize"
            )
        {
            // Growing or copying the buffer (ADR-0030 §1).
            cx.need_own(Effects::ALLOC, || format!("`Vec::{m}`"));
        }
        let (arity, mutates, ret) = match m {
            "push" => (1, true, TypeKind::Unit),
            "pop" => (0, true, option_of(et.clone())),
            "truncate" => (1, true, TypeKind::Unit),
            "extend_from_slice" => (1, true, TypeKind::Unit),
            "resize" => (2, true, TypeKind::Unit),
            "copy_within" | "extend_from_within" => {
                return self.copy_within(cx, recv, rt, &et, name, args, span, mode);
            }
            "len" => (0, false, TypeKind::Int(IntTy::Usize)),
            "clone" if clone_blocked(&et, &self.adts, &self.moving_params()).is_some() => {
                let why = clone_blocked(&et, &self.adts, &self.moving_params()).expect("a reason");
                self.no_clone(name.span, &TypeKind::Vec(mk(et.clone())), why);
                return TypeKind::Error;
            }
            "clone" => (0, false, TypeKind::Vec(mk(et.clone()))),
            "as_slice" | "as_mut_slice" => {
                let r = crate::fmt::expr_text(recv);
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                self.diags.push(
                    Diag::new(
                        "E0409",
                        span,
                        format!("`.{m}()` may only appear directly as a call argument"),
                    )
                    .fix(format!("write `{r}.{m}()` in each call that takes a slice, without a `&` before it; `{r}[i]` and `{r}.len()` need no slice"), None),
                );
                return TypeKind::Error;
            }
            _ => {
                for a in args {
                    self.expr(cx, a, None, mode);
                }
                let fix = match m {
                    "get" | "first" | "last" => Some("index with `v[i]`: its bound is proved"),
                    "is_empty" => Some("compare `v.len() == 0`"),
                    "iter" | "iter_mut" | "into_iter" => Some("use `while` with an index"),
                    "insert" | "remove" | "swap_remove" | "sort" | "reverse" | "contains" => {
                        Some("not available; write the loop (ADR-0031 §1)")
                    }
                    _ => None,
                };
                let mut d = Diag::new("E0404", name.span, format!("unknown method `{m}`"));
                if let Some(f) = fix {
                    d = d.fix(f, None);
                }
                self.diags.push(d);
                return TypeKind::Error;
            }
        };
        if mode != Mode::Exec && m != "len" {
            if cx.ghost && mutates {
                self.ghost_violation(
                    span,
                    &format!("`.{m}()`"),
                    "change the value outside the `proof` block",
                );
            } else {
                self.err(
                    "E0503",
                    span,
                    format!("`.{m}()` is not allowed in a specification"),
                );
            }
        }
        if args.len() != arity {
            self.err(
                "E0405",
                name.span,
                format!("`{m}` takes {arity} argument(s), found {}", args.len()),
            );
        }
        if m == "resize" {
            self.copied(&et, name);
        }
        if m == "extend_from_slice" {
            self.extend_arg(cx, recv, &et, name, args, mode);
        } else {
            for (i, a) in args.iter().enumerate() {
                let want = if m == "push" || m == "resize" && i > 0 {
                    et.clone()
                } else {
                    TypeKind::Int(IntTy::Usize)
                };
                let at = self.expr(cx, a, Some(&want), mode);
                self.expect_ty(&at, &want, a.span);
            }
        }
        debug_assert!(!mutates || RECEIVER_MUT_METHODS.contains(&m), "{m}");
        if mutates && mode == Mode::Exec {
            let writable = Self::writable(cx, recv);
            if !writable && *rt != TypeKind::Error {
                let fix = if matches!(rt, TypeKind::Ref { .. }) {
                    "take the parameter as `&mut Vec<T>`"
                } else {
                    "declare it with `let mut`"
                };
                self.diags.push(
                    Diag::new(
                        "E0408",
                        recv.span,
                        format!("`.{m}()` needs a mutable `Vec`"),
                    )
                    .fix(fix, None),
                );
            }
        }
        ret
    }

    /// `std::mem::replace(&mut p, v)` (the old value of `p`, which now
    /// holds `v`) and `std::mem::swap(&mut a, &mut b)` (ADR-0047 §2): the
    /// ways to take an owned value out of a place that stays usable.
    fn mem_call(
        &mut self,
        cx: &mut FnCtx,
        path: &[Ident],
        args: &[Expr],
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let op = mem_op(path).expect("checked");
        if mode != Mode::Exec && cx.ghost {
            self.ghost_violation(
                span,
                &format!("`std::mem::{op}`"),
                "change the value outside the `proof` block",
            );
        } else if mode != Mode::Exec {
            self.err(
                "E0503",
                span,
                format!("`std::mem::{op}` is not allowed in a specification"),
            );
        }
        if args.len() != 2 {
            self.err(
                "E0405",
                span,
                format!("`std::mem::{op}` takes 2 arguments, found {}", args.len()),
            );
            return TypeKind::Error;
        }
        let mut place_ty = |c: &mut Self, a: &Expr| -> TypeKind {
            // A `&mut T` parameter passed on (`std::mem::replace(r, v)`).
            if let ExprKind::Var(id) = &a.kind
                && let Some(Local {
                    ty:
                        TypeKind::Ref {
                            mutable: true,
                            inner,
                        },
                    ..
                }) = Self::lookup(cx, &id.name)
            {
                c.types.insert(
                    (a.span.file, a.span.lo, a.span.hi),
                    TypeKind::Ref {
                        mutable: true,
                        inner: inner.clone(),
                    },
                );
                return inner.kind;
            }
            let ExprKind::Ref {
                mutable: true,
                expr: x,
            } = &a.kind
            else {
                c.diags.push(
                    Diag::new(
                        "E0401",
                        a.span,
                        format!("`std::mem::{op}` takes a place as `&mut place`"),
                    )
                    .fix(format!("write `&mut {}`", crate::fmt::expr_text(a)), None),
                );
                c.expr(cx, a, None, mode);
                return TypeKind::Error;
            };
            let t = c.place(cx, x);
            c.types
                .insert((x.span.file, x.span.lo, x.span.hi), t.clone());
            let rt = TypeKind::Ref {
                mutable: true,
                inner: mk(t.clone()),
            };
            c.types.insert((a.span.file, a.span.lo, a.span.hi), rt);
            t
        };
        let t = place_ty(self, &args[0]);
        if op == "replace" {
            let vt = self.expr(cx, &args[1], Some(&t), mode);
            self.expect_ty(&vt, &t, args[1].span);
            return t;
        }
        let u = place_ty(self, &args[1]);
        self.expect_ty(&u, &t, args[1].span);
        // The two places may not overlap (Rust: two `&mut` borrows).
        let root = |a: &Expr| match &a.kind {
            ExprKind::Ref { expr, .. } => root_name(expr),
            _ => None,
        };
        if let (Some(r0), Some(r1)) = (root(&args[0]), root(&args[1]))
            && r0 == r1
        {
            self.diags.push(
                Diag::new(
                    "E0410",
                    args[1].span,
                    format!("both places of `std::mem::swap` are in `{r0}`"),
                )
                .fix(
                    "swap two different variables; for two elements of one `Vec` write a loop or two `std::mem::replace`s through a temporary",
                    None,
                ),
            );
        }
        TypeKind::Unit
    }

    /// Whether place `e` can be written: under a `let mut` local or a
    /// `&mut` parameter, through fields, `Box`es and elements (`s.buf`,
    /// `b.v`, `(*b).w`).
    fn writable(cx: &FnCtx, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Var(id) => Self::lookup(cx, &id.name).is_some_and(|l| match &l.ty {
                TypeKind::Ref { mutable, .. } => *mutable,
                _ => l.mutable,
            }),
            ExprKind::Field { base, .. } | ExprKind::Index { base, .. } | ExprKind::Deref(base) => {
                Self::writable(cx, base)
            }
            _ => false,
        }
    }

    /// `Vec::new()`, `Vec::with_capacity(n)` (the element type is the
    /// expected one), and the Rust habits `drop(v)`, `mem::take` (E0219).
    fn vec_call(
        &mut self,
        cx: &mut FnCtx,
        path: &[Ident],
        args: &[Expr],
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let last = path.last().unwrap().name.as_str();
        if path.len() == 2 && path[0].name == "mem" && matches!(last, "replace" | "swap") {
            let full = format!("std::mem::{last}");
            self.diags.push(
                Diag::new(
                    "E0214",
                    path[0].span.to(path[1].span),
                    format!("`mem::{last}` comes from a `use`"),
                )
                .fix(format!("write `{full}`"), Some(full)),
            );
            return TypeKind::Error;
        }
        if path[0].name != "Vec" {
            for a in args {
                self.expr(cx, a, None, mode);
            }
            self.diags.push(
                Diag::new(
                    "E0219",
                    span,
                    format!("`{}` is not used", Self::path_text(path)),
                )
                .fix(
                    "a `Vec` is freed at the end of its block; assign a new value to replace it",
                    None,
                ),
            );
            return TypeKind::Error;
        }
        if mode != Mode::Exec {
            self.err(
                "E0503",
                span,
                format!("`Vec::{last}` is not allowed in a specification"),
            );
        }
        let arity = usize::from(last == "with_capacity");
        if args.len() != arity {
            self.err(
                "E0405",
                span,
                format!(
                    "`Vec::{last}` takes {arity} argument(s), found {}",
                    args.len()
                ),
            );
        }
        for a in args {
            let t = self.expr(cx, a, Some(&TypeKind::Int(IntTy::Usize)), mode);
            self.expect_ty(&t, &TypeKind::Int(IntTy::Usize), a.span);
        }
        match expected {
            Some(t @ TypeKind::Vec(_)) => t.clone(),
            // The written type is wrong and reported.
            Some(TypeKind::Error) => TypeKind::Error,
            Some(t) => {
                let t = ty_str(t);
                let fix = format!(
                    "a struct is written `Name {{ field: value, .. }}`, with `Vec::{last}()` at a field that is a `Vec`"
                );
                let msg = format!("expected `{t}`, found a `Vec`");
                self.diags
                    .push(Diag::new("E0401", span, msg).fix(fix, None));
                TypeKind::Error
            }
            None => {
                self.diags.push(
                    Diag::new(
                        "E0401",
                        span,
                        format!("the element type of `Vec::{last}()` comes from the expected type"),
                    )
                    .fix("write it: `let v: Vec<T> = Vec::new();`", None),
                );
                TypeKind::Error
            }
        }
    }

    /// `Box::new(v)` (ADR-0047 §1): the boxed type is the expected
    /// type's, else `v`'s.
    fn box_new(
        &mut self,
        cx: &mut FnCtx,
        args: &[Expr],
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        if args.len() != 1 {
            self.err(
                "E0405",
                span,
                format!("`Box::new` takes 1 argument, found {}", args.len()),
            );
            for a in args {
                self.expr(cx, a, None, mode);
            }
            return TypeKind::Error;
        }
        let want = match expected {
            Some(TypeKind::Box(e)) => Some(e.kind.clone()),
            // The written type is wrong and reported.
            Some(TypeKind::Error) => {
                self.expr(cx, &args[0], Some(&TypeKind::Error), mode);
                return TypeKind::Error;
            }
            _ => None,
        };
        let t = self.expr(cx, &args[0], want.as_ref(), mode);
        if let Some(w) = want {
            self.expect_ty(&t, &w, args[0].span);
            return TypeKind::Box(mk(w));
        }
        match t {
            TypeKind::Error => TypeKind::Error,
            TypeKind::Unit => {
                self.err(
                    "E0402",
                    args[0].span,
                    "a `Box<()>` is not supported (ADR-0047 §1)",
                );
                TypeKind::Error
            }
            t => TypeKind::Box(mk(t)),
        }
    }

    fn path_text(path: &[Ident]) -> String {
        path.iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::")
    }

    /// The type of argument `a` from its syntax, before it is checked: a
    /// local, a reference to one, or a `Vec` viewed as a slice. Used to
    /// infer type arguments (E0237).
    fn arg_peek(&self, cx: &FnCtx, a: &Expr) -> Option<TypeKind> {
        match &a.kind {
            ExprKind::Var(id) => Self::lookup(cx, &id.name).map(|l| l.ty),
            ExprKind::Ref { mutable, expr } => Some(TypeKind::Ref {
                mutable: *mutable,
                inner: mk(self.place_peek(cx, expr)?),
            }),
            // `old(p)` in a contract: the parameter's type.
            ExprKind::Old(x) => self.arg_peek(cx, x),
            ExprKind::Method { recv, name, args }
                if args.is_empty() && matches!(name.name.as_str(), "as_slice" | "as_mut_slice") =>
            {
                let ExprKind::Var(id) = &recv.kind else {
                    return None;
                };
                let e = vec_elem(&Self::lookup(cx, &id.name)?.ty)?.clone();
                Some(TypeKind::Ref {
                    mutable: name.name == "as_mut_slice",
                    inner: mk(TypeKind::Slice(mk(e))),
                })
            }
            _ => None,
        }
    }

    /// The type of a place `x`, `x.f.g`, `*p`, from the locals' types.
    fn place_peek(&self, cx: &FnCtx, e: &Expr) -> Option<TypeKind> {
        match &e.kind {
            ExprKind::Var(id) => Self::lookup(cx, &id.name).map(|l| l.ty),
            ExprKind::Field { base, name } => {
                let (_, fs) = self.struct_fields(&self.place_peek(cx, base)?)?;
                fs.into_iter()
                    .find(|(n, _)| *n == name.name)
                    .map(|(_, t)| t)
            }
            ExprKind::Deref(x) => match self.place_peek(cx, x)? {
                TypeKind::Ref { inner, .. } | TypeKind::Box(inner) => Some(inner.kind),
                _ => None,
            },
            ExprKind::Index { base, .. } => elem_of(&self.place_peek(cx, base)?).cloned(),
            ExprKind::Trigger(x) => self.place_peek(cx, x),
            // `&Point { .. }`: a struct without type parameters names itself.
            ExprKind::StructLit { path, .. } => {
                let tp = self.type_path(path, &cx.mod_path)?;
                self.adts[&tp].generics.is_empty().then(|| TypeKind::Named {
                    path: tp.split("::").map(String::from).collect(),
                    args: Vec::new(),
                })
            }
            _ => None,
        }
    }

    /// The type arguments written in a call of `sig` (ADR-0046 §3): the
    /// `impl`'s after the type segment, the function's after its own name.
    /// Returns the bindings and whether a level was left out.
    fn written_targs(
        &mut self,
        cx: &FnCtx,
        path: &[Ident],
        targs: &[TArgs],
        sig: &FnSig,
    ) -> (BTreeMap<String, TypeKind>, bool) {
        let mut m = BTreeMap::new();
        let ig = sig.impl_generics;
        // A trait method's `Self` is never written: it comes from the
        // arguments (ADR-0046 §2).
        let own_ty = if sig.trait_of.is_some() {
            &sig.generics[..0]
        } else {
            &sig.generics[..ig]
        };
        let levels = [
            (path.len().wrapping_sub(2), own_ty, "the type"),
            (path.len() - 1, &sig.generics[ig..], "the function"),
        ];
        let mut missing = false;
        for (seg, ps, what) in levels {
            let written: Vec<&TArgs> = targs.iter().filter(|t| t.seg == seg).collect();
            match written.as_slice() {
                [] => missing |= !ps.is_empty(),
                [t] if sig.trait_of.is_some() && what == "the type" => {
                    self.diags.push(
                        Diag::new(
                            "E0429",
                            t.span,
                            format!(
                                "the trait of `{}` takes no type arguments: `Self` comes from the arguments",
                                Self::path_text(path)
                            ),
                        )
                        .fix("remove them", Some(String::new())),
                    );
                }
                [t] if t.args.len() == ps.len() => {
                    for (a, p) in t.args.iter().zip(ps) {
                        let k = self.canon(a, &cx.mod_path, true);
                        let name = Self::path_text(path);
                        if self.targ_ok(&k, p, &name, a.span, true) {
                            m.insert(p.name.clone(), k);
                        } else {
                            m.insert(p.name.clone(), TypeKind::Error);
                        }
                    }
                }
                [t, ..] => {
                    self.diags.push(
                        Diag::new(
                            "E0429",
                            t.span,
                            format!(
                                "{what} `{}` takes {} type argument(s), found {}",
                                Self::path_text(path),
                                ps.len(),
                                t.args.len()
                            ),
                        )
                        .fix(
                            format!(
                                "write one type for each of `{}`",
                                ps.iter()
                                    .map(|p| p.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join("`, `")
                            ),
                            None,
                        ),
                    );
                    for p in ps {
                        m.insert(p.name.clone(), TypeKind::Error);
                    }
                }
            }
        }
        for t in targs {
            if t.seg != path.len() - 1 && t.seg != path.len().wrapping_sub(2) {
                self.err(
                    "E0429",
                    t.span,
                    "type arguments follow the type or the function name",
                );
            }
        }
        (m, missing)
    }

    /// E0237: the call with its type arguments written out, for the
    /// inferred `m` (`None` when one could not be inferred).
    fn targs_fix(
        &mut self,
        path: &[Ident],
        targs: &[TArgs],
        sig: &FnSig,
        m: &BTreeMap<String, TypeKind>,
        mp: &str,
    ) -> bool {
        let lo = path[0].span;
        let hi = targs
            .iter()
            .map(|t| t.span)
            .chain([path[path.len() - 1].span])
            .max_by_key(|s| s.hi)
            .unwrap();
        let span = lo.to(hi);
        let unbound: Vec<&str> = sig
            .generics
            .iter()
            .filter(|p| !m.contains_key(&p.name))
            .map(|p| p.name.as_str())
            .collect();
        let name = Self::path_text(path);
        if !unbound.is_empty() {
            self.diags.push(
                Diag::new(
                    "E0237",
                    span,
                    format!(
                        "the type arguments of `{name}` are not written, and `{}` cannot be inferred from the arguments",
                        unbound.join("`, `")
                    ),
                )
                .fix(format!("write them: `{name}::<..>(..)`"), None),
            );
            return false;
        }
        let ig = sig.impl_generics;
        let text = |ps: &[TParam]| {
            ps.iter()
                .map(|p| {
                    // A function value's type is one the compiler made
                    // (`closures::lower`): its name cannot be written, and
                    // its argument is written `_` (ADR-0053).
                    let s = ty_str_in(&m[&p.name], mp);
                    if s.contains('$') { "_".to_string() } else { s }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut segs: Vec<String> = path.iter().map(|i| i.name.clone()).collect();
        let n = segs.len();
        if ig > 0 && sig.trait_of.is_none() {
            segs[n - 2] = format!("{}::<{}>", segs[n - 2], text(&sig.generics[..ig]));
        }
        if sig.generics.len() > ig {
            segs[n - 1] = format!("{}::<{}>", segs[n - 1], text(&sig.generics[ig..]));
        }
        let r = segs.join("::");
        self.diags.push(
            Diag::new(
                "E0237",
                span,
                format!("the type arguments of `{name}` are written out: `{r}`"),
            )
            .fix("write the inferred type arguments (ADR-0046 §3)", Some(r)),
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn call(
        &mut self,
        cx: &mut FnCtx,
        path: &[Ident],
        targs: &[TArgs],
        args: &[Expr],
        expected: Option<&TypeKind>,
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let name = path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        let Some(target) = self.resolve(path, &cx.mod_path) else {
            let segs: Vec<&str> = path.iter().map(|i| i.name.as_str()).collect();
            let pspan = path[0].span.to(path[path.len() - 1].span);
            if self.imported(&segs, pspan, &cx.mod_path.clone()) {
                for a in args {
                    if !matches!(a.kind, ExprKind::Ref { .. }) {
                        self.expr(cx, a, None, mode);
                    }
                }
                return TypeKind::Error;
            }
            let hint = if path.len() == 1 {
                format!(
                    "no `{name}` in unit `{}`; other units are reached by full path `unit::{name}`",
                    cx.mod_path
                )
            } else {
                format!("no function `{name}`")
            };
            self.diags.push(
                Diag::new("E0304", span, format!("unknown function `{name}`")).fix(hint, None),
            );
            for a in args {
                if !matches!(a.kind, ExprKind::Ref { .. }) {
                    self.expr(cx, a, None, mode);
                }
            }
            return TypeKind::Error;
        };
        let sig = self.fns[&target].clone();
        if cx.trigger_depth > 0 && sig.kind == FnKind::Spec {
            self.trigger_fns.insert(target.clone());
        }
        match (mode, sig.kind) {
            // ADR-0062 §1: lemmas are called from ghost code only.
            (Mode::Exec, FnKind::Proof) => {
                let call = Expr {
                    kind: ExprKind::Call {
                        path: path.to_vec(),
                        targs: targs.to_vec(),
                        args: args.to_vec(),
                        method: None,
                    },
                    span,
                };
                let r = format!("proof {{ {}; }}", crate::fmt::expr_text(&call));
                self.diags.push(
                    Diag::new(
                        "E0258",
                        span,
                        format!("`{name}` is a `proof fn`: executable code calls it in a `proof {{ .. }}` block"),
                    )
                    .fix(format!("wrap the call: `{r}`"), Some(r)),
                );
            }
            (Mode::Spec { .. }, FnKind::Proof) => {
                self.diags.push(
                    Diag::new(
                        "E0258",
                        span,
                        format!("`{name}` is a `proof fn` and has no value in a specification"),
                    )
                    .fix(
                        "call it as a statement of a `proof { .. }` block or a `proof fn`; its `ensures` then hold after the call",
                        None,
                    ),
                );
            }
            (Mode::Ghost, FnKind::Proof) => {
                self.calls
                    .entry(cx.path.clone())
                    .or_default()
                    .insert(target.clone());
            }
            (Mode::Ghost, FnKind::Exec) => {
                self.ghost_violation(
                    span,
                    &format!("a call of executable function `{name}`"),
                    "call it outside the `proof` block, or state the fact with a spec fn or a `proof fn`",
                );
            }
            (Mode::Exec, FnKind::Spec) => {
                let msg = format!(
                    "`{name}` is a spec function and cannot be called from executable code"
                );
                let fix = format!(
                    "compute it in place, or in a function whose `ensures` says that it gives the value of `{name}`; contracts, invariants and `assert` may call `{name}`"
                );
                self.diags
                    .push(Diag::new("E0505", span, msg).fix(fix, None));
            }
            (Mode::Spec { .. }, FnKind::Exec) if cx.ghost => {
                self.ghost_violation(
                    span,
                    &format!("a call of executable function `{name}`"),
                    "call it outside the `proof` block, or state the fact with a spec fn or a `proof fn`",
                );
            }
            (Mode::Spec { .. }, FnKind::Exec) => match result_symbol_bar(&sig) {
                // ADR-0177: the call is the function's result symbol.
                None => {
                    let at = if self.in_contract {
                        &mut self.result_names.0
                    } else {
                        &mut self.result_names.1
                    };
                    at.entry(cx.path.clone())
                        .or_default()
                        .insert(target.clone());
                }
                Some(why) => {
                    self.diags.push(
                        Diag::new(
                            "E0504",
                            span,
                            format!("`{name}` is executable and cannot be called from a specification: {why}"),
                        )
                        .fix(
                            "a specification names the result of an executable function only when its effects are within `alloc`, it takes no `&mut` parameter and no function value and it has no type parameter (ADR-0177); state the fact with a spec fn",
                            None,
                        ),
                    );
                }
            },
            (Mode::Exec, FnKind::Exec) => {
                cx.need(sig.effect, || format!("a call of `{name}`"));
                if cx.effect.is_pure() && sig.effect.contains(Effects::IO) {
                    self.diags.push(
                        Diag::new(
                            "E0603",
                            span,
                            format!("`{name}` has effect `io`, but `{}` is `pure`", cx.path),
                        )
                        .fix(
                            format!(
                                "declare `#[effects(io)]` on `{}`, or move the call out of it",
                                cx.path
                            ),
                            None,
                        ),
                    );
                }
                self.calls
                    .entry(cx.path.clone())
                    .or_default()
                    .insert(target.clone());
            }
            (Mode::Spec { .. } | Mode::Ghost, FnKind::Spec) => {
                self.calls
                    .entry(cx.path.clone())
                    .or_default()
                    .insert(target.clone());
            }
        }
        // A lemma has no value in a specification (E0258 above).
        let no_value = matches!(mode, Mode::Spec { .. }) && sig.kind == FnKind::Proof;
        // The arguments of a call in ghost code are specifications.
        let ghost = mode == Mode::Ghost;
        let mode = mode.operand();
        if ghost {
            for a in args {
                if matches!(a.kind, ExprKind::Ref { mutable: true, .. }) {
                    self.ghost_violation(a.span, "`&mut`", "pass the value or `&` it");
                }
            }
        }
        if args.len() != sig.params.len() {
            self.err(
                "E0405",
                span,
                format!(
                    "`{name}` takes {} argument(s), found {}",
                    sig.params.len(),
                    args.len()
                ),
            );
        }
        // Type arguments (ADR-0046 §3): written, or inferred from the
        // arguments with E0237 writing them out.
        if sig.generics.is_empty() && !targs.is_empty() {
            self.diags.push(
                Diag::new(
                    "E0429",
                    targs[0].span,
                    format!("`{name}` takes no type arguments"),
                )
                .fix("remove them", Some(String::new())),
            );
        }
        let (mut tm, missing) = if sig.generics.is_empty() {
            (BTreeMap::new(), false)
        } else {
            self.written_targs(cx, path, targs, &sig)
        };
        // A trait method's `Self` is always inferred (ADR-0046 §2).
        let is_trait = sig.trait_of.is_some();
        let infer = missing || is_trait;
        // Rust infers from the expected result type too.
        if infer && let Some(want) = expected {
            unify(&sig.ret, want, &sig.generics, &mut tm);
        }
        let unbound = |tm: &BTreeMap<String, TypeKind>, t: &TypeKind| {
            has_param(&subst(t, tm))
                && sig
                    .generics
                    .iter()
                    .any(|p| mentions_param(t, &p.name) && !tm.contains_key(&p.name))
        };
        let mut deferred = Vec::new();
        let mut mut_roots: Vec<(String, usize)> = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let Some(pt0) = sig.params.get(i) else {
                self.expr(cx, a, None, mode);
                continue;
            };
            if infer && unbound(&tm, pt0) {
                if untyped_literal(a) {
                    deferred.push(i);
                    continue;
                }
                let at = if matches!(pt0, TypeKind::Ref { .. }) {
                    self.arg_peek(cx, a)
                } else {
                    Some(self.expr(cx, a, None, mode))
                };
                if let Some(at) = &at {
                    unify(pt0, at, &sig.generics, &mut tm);
                }
                if !matches!(pt0, TypeKind::Ref { .. }) {
                    let pt = subst(pt0, &tm);
                    if let Some(t) = at
                        && !has_param_of(&pt, &sig.generics, &tm)
                        && !(mode != Mode::Exec && is_int(&t) && is_int(&pt))
                    {
                        self.expect_ty(&t, &pt, a.span);
                    }
                    continue;
                }
            }
            let pt = subst(pt0, &tm);
            // A reference whose type parameters stay unknown: reported below.
            if is_trait && matches!(pt, TypeKind::Ref { .. }) && unbound(&tm, pt0) {
                continue;
            }
            if let TypeKind::Ref { mutable: pm, inner } = &pt {
                if let Some(root) = self.ref_arg(cx, a, *pm, inner, mode)
                    && *pm
                {
                    mut_roots.push((root, i));
                }
            } else {
                let t = self.expr(cx, a, Some(&pt), mode);
                if !(mode != Mode::Exec && is_int(&t) && is_int(&pt)) && !self.deref_fix(&t, &pt, a)
                {
                    self.expect_ty(&t, &pt, a.span);
                }
            }
        }
        for i in deferred {
            let pt = subst(&sig.params[i], &tm);
            let a = &args[i];
            if has_param_of(&pt, &sig.generics, &tm) {
                self.expr(cx, a, None, mode);
                continue;
            }
            let t = self.expr(cx, a, Some(&pt), mode);
            if !(mode != Mode::Exec && is_int(&t) && is_int(&pt)) {
                self.expect_ty(&t, &pt, a.span);
            }
        }
        if is_trait {
            let Some(t) = tm.get("Self").filter(|t| **t != TypeKind::Error).cloned() else {
                let tr = sig.trait_of.clone().unwrap_or_default();
                self.diags.push(
                    Diag::new(
                        "E0237",
                        span,
                        format!(
                            "the implementing type of `{name}` cannot be inferred: no argument or expected result gives `Self`"
                        ),
                    )
                    .fix(
                        format!("give an argument or the result a type that implements `{tr}`"),
                        None,
                    ),
                );
                return TypeKind::Error;
            };
            if !self.targ_ok(&t, &sig.generics[0], &name, span, true) {
                return TypeKind::Error;
            }
        }
        if missing {
            let inferred = sig
                .generics
                .iter()
                .all(|p| tm.get(&p.name).is_some_and(|t| *t != TypeKind::Error));
            if inferred {
                let mut ok = true;
                for p in &sig.generics[usize::from(is_trait)..] {
                    let t = tm[&p.name].clone();
                    ok &= self.targ_ok(&t, p, &name, span, true);
                }
                // The inferred argument fails its bound: writing it out
                // (E0237) is not the fault.
                if !ok {
                    return TypeKind::Error;
                }
            }
            let known: BTreeMap<String, TypeKind> = tm
                .iter()
                .filter(|(_, t)| **t != TypeKind::Error)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !self.targs_fix(path, targs, &sig, &known, &cx.mod_path.clone()) {
                return TypeKind::Error;
            }
        }
        if !sig.generics.is_empty() {
            if sig
                .generics
                .iter()
                .any(|p| tm.get(&p.name).is_none_or(|t| *t == TypeKind::Error))
            {
                return TypeKind::Error;
            }
            let args: Vec<TypeKind> = sig.generics.iter().map(|p| tm[&p.name].clone()).collect();
            // A trait call with a known `Self` runs its impl's function.
            if let Some((imp, _)) = dispatch(&self.fns, &self.trait_impls, &target, &args) {
                self.calls.entry(cx.path.clone()).or_default().insert(imp);
            }
            self.gcalls
                .push((cx.path.clone(), target.clone(), span, args.clone()));
            self.targs.insert((span.file, span.lo, span.hi), args);
        }
        for (root, i) in mut_roots {
            for (j, a) in args.iter().enumerate() {
                // A scalar argument that only reads the array is a value
                // computed before the call, so it cannot alias (ADR-0024):
                // `fill(&mut a, a.len())`, `put(&mut a, a[0])`.
                let by_value = !matches!(
                    sig.params.get(j),
                    Some(TypeKind::Ref { .. } | TypeKind::Vec(_))
                );
                if j != i && by_value && reads_only(a) {
                    continue;
                }
                if j != i && mentions_strict(a, &root) {
                    self.err(
                        "E0410",
                        a.span,
                        format!("`{root}` is passed as `&mut` and also used by another argument"),
                    );
                }
            }
        }
        if no_value {
            return TypeKind::Error;
        }
        subst(&sig.ret, &tm)
    }

    /// The type of `e` says what the operation on it means (`!`, the left of
    /// a shift, a method): a widening conversion in it is not an alias of the
    /// value, `(x as u64) << 40` is not `x << 40` (no W0917).
    fn width_counts(&mut self, e: &Expr) {
        self.diags.aliases.retain(|d| {
            let (a, b) = (d.span, e.span);
            d.code != "W0917" || a.file != b.file || a.lo < b.lo || a.hi > b.hi
        });
    }

    /// `T::try_from(x).unwrap()` / `.ok()` (ADR-0028 §1): the value of `x`
    /// in integer type `T` (a range obligation, E0815, for the prover), or
    /// an `Option<T>`.
    fn conversion(
        &mut self,
        cx: &mut FnCtx,
        recv: &Expr,
        name: &Ident,
        margs: &[Expr],
        span: Span,
        mode: Mode,
    ) -> TypeKind {
        let (target, args) = conv_call(recv).unwrap();
        if args.len() != 1 {
            self.err("E0405", recv.span, "`try_from` takes one value");
            return TypeKind::Error;
        }
        let st = self.expr(cx, &args[0], None, mode);
        for a in margs {
            self.expr(cx, a, None, mode);
        }
        let x = crate::fmt::expr_text(&args[0]);
        let unwrapped = format!("{}::try_from({x}).unwrap()", ty_str(&target));
        // A widening conversion in a specification is the value itself (an
        // input alias, ADR-0099): `bmb lint` reports it, `bmb fix` removes it.
        if mode != Mode::Exec && name.name == "unwrap" && widens(&st, &target) {
            let v = if crate::fmt::prec(&args[0]) < crate::fmt::CAST {
                format!("({x})")
            } else {
                x.clone()
            };
            self.diags.aliases.push(
                Diag::new(
                    "W0917",
                    span,
                    format!(
                        "`{x} as {}` in a specification: every value fits, so it is `{x}` (ADR-0099)",
                        ty_str(&target)
                    ),
                )
                .fix("remove the conversion", Some(v)),
            );
            return target;
        }
        if mode != Mode::Exec {
            self.diags.push(
                Diag::new("E0513", span, "conversions are not used in specifications").fix(
                    "integer types mix in specifications (ADR-0022): write the value, and where a type is fixed (a `let`, a field) pass it to a function whose parameter has that type",
                    Some(x),
                ),
            );
            return st;
        }
        if !is_int(&st) {
            if st != TypeKind::Error {
                let msg = format!(
                    "`try_from` converts between integer types, found `{}`",
                    ty_str(&st)
                );
                // A `bool` becomes an integer by choosing the values.
                self.diags
                    .push(if st == TypeKind::Bool && name.name == "unwrap" {
                        Diag::new("E0412", span, msg).fix(
                            "choose the values",
                            Some(format!("if {x} {{ 1 }} else {{ 0 }}")),
                        )
                    } else if st == TypeKind::F64 {
                        Diag::new("E0412", args[0].span, msg).fix(
                            "`f64` does not convert to an integer type yet (ADR-0061 §4, open question 1)",
                            None,
                        )
                    } else {
                        Diag::new("E0412", args[0].span, msg)
                    });
            }
            return TypeKind::Error;
        }
        match name.name.as_str() {
            "unwrap" if margs.is_empty() => target,
            "ok" if margs.is_empty() => option_of(target),
            "expect" => {
                self.diags
                    .push(Diag::new("E0213", span, "write `.unwrap()`").fix(
                        "a conversion has one form (its range is proved)",
                        Some(unwrapped),
                    ));
                target
            }
            _ => {
                self.diags.push(
                    Diag::new(
                        "E0412",
                        span,
                        "`T::try_from(x)` is used as `.unwrap()` or `.ok()`",
                    )
                    .fix(
                        "`.unwrap()`: the value, with a range obligation",
                        Some(unwrapped),
                    ),
                );
                TypeKind::Error
            }
        }
    }

    /// Checks an argument for a reference parameter; returns the root variable name.
    fn ref_arg(
        &mut self,
        cx: &mut FnCtx,
        a: &Expr,
        pm: bool,
        inner: &Type,
        mode: Mode,
    ) -> Option<String> {
        // A parameter type that holds an error was reported where the
        // error is (a type argument that fails its bound): no argument
        // fits it, and none is a second fault.
        if ty_has_error(&inner.kind) {
            return None;
        }
        let want = format!("&{}{}", if pm { "mut " } else { "" }, ty_str(&inner.kind));
        if inner.kind == TypeKind::Str {
            self.text_arg(cx, a, mode);
            return None;
        }
        let TypeKind::Slice(pe) = &inner.kind else {
            return self.data_ref_arg(cx, a, pm, &inner.kind, &want, mode);
        };
        if let Some(r) = self.slice_of_vec(cx, a, pm, &pe.kind, &want, mode) {
            return r;
        }
        if let Some(recv) = as_bytes_of(a) {
            if !self.as_bytes_arg(cx, a, recv, mode) {
                self.err(
                    "E0404",
                    a.span,
                    "`as_bytes` is defined for `String` and `&str`",
                );
            } else if pm || pe.kind != TypeKind::Int(IntTy::U8) {
                self.err(
                    "E0401",
                    a.span,
                    format!("expected `{want}`, found the bytes of a string (`&[u8]`, read-only)"),
                );
            }
            return None;
        }
        // A string literal for bytes: in BMB as in Rust, bytes are `b"..."`.
        if let ExprKind::StrLit(t) = &a.kind {
            self.types
                .insert((a.span.file, a.span.lo, a.span.hi), text::str_ref());
            let mut d = Diag::new(
                "E0401",
                a.span,
                format!("expected `{want}`, found a string literal (`&str`)"),
            );
            if !pm && pe.kind == TypeKind::Int(IntTy::U8) {
                d = d.fix(
                    "write a byte string `b\"...\"`",
                    Some(crate::lexer::byte_text(t.as_bytes(), '"')),
                );
            }
            self.diags.push(d);
            return None;
        }
        if let ExprKind::ByteStr(_) = &a.kind {
            let st = TypeKind::Ref {
                mutable: false,
                inner: mk(TypeKind::Slice(mk(TypeKind::Int(IntTy::U8)))),
            };
            self.types.insert((a.span.file, a.span.lo, a.span.hi), st);
            if pm || pe.kind != TypeKind::Int(IntTy::U8) {
                self.err(
                    "E0401",
                    a.span,
                    format!("expected `{want}`, found a byte string (`&[u8]`, read-only)"),
                );
            }
            return None;
        }
        // A part of an array, `Vec` or slice of integers, `&v[lo..hi]`
        // (as `&s[a..b]` of text).
        if let Some((base, lo, hi)) = str_slice_of(a) {
            self.sub_slice_arg(cx, a, base, lo, hi, pm, &pe.kind, &want, mode);
            return None;
        }
        let (var, explicit_ref, am) = match &a.kind {
            ExprKind::Ref { mutable, expr } => match &expr.kind {
                ExprKind::Var(id) => (id, true, *mutable),
                ExprKind::Index { index, .. } if matches!(index.kind, ExprKind::Range { .. }) => {
                    self.diags.push(
                        Diag::new("E0409", a.span, "a part of a slice is passed read-only").fix(
                            "pass `&mut v` and the bounds; `&v[lo..hi]` is a shared slice",
                            None,
                        ),
                    );
                    return None;
                }
                _ => {
                    self.diags.push(
                        Diag::new("E0409", a.span, format!("expected `{want}` of a variable"))
                            .fix(
                                "pass a variable's slice (`&v`, `v.as_slice()`), a part of one (`&v[lo..hi]`) or the bytes of text (`s.as_bytes()`)",
                                None,
                            ),
                    );
                    return None;
                }
            },
            ExprKind::Var(id) => (id, false, false),
            ExprKind::Old(inner_e) => {
                let t = self.expr(cx, a, None, mode);
                if let (ExprKind::Var(id), TypeKind::Ref { inner: ri, .. }) = (&inner_e.kind, &t)
                    && !pm
                    && ri.kind == inner.kind
                {
                    return Some(id.name.clone());
                }
                if t != TypeKind::Error {
                    self.diags.push(not_that_ref(a.span, &want, &t));
                }
                return None;
            }
            _ => {
                let t = self.expr(cx, a, None, mode);
                if t != TypeKind::Error {
                    self.diags.push(not_that_ref(a.span, &want, &t));
                }
                return None;
            }
        };
        let Some(l) = Self::lookup(cx, &var.name) else {
            self.unknown_local(cx, &var.name, var.span);
            return None;
        };
        let ok = match (&l.ty, explicit_ref) {
            // `&arr` / `&mut arr` for a local array.
            (TypeKind::Array(e, _), true) => {
                if e.kind != pe.kind {
                    false
                } else if am && !l.mutable {
                    self.diags.push(
                        Diag::new("E0408", a.span, format!("`{}` is not mutable", var.name))
                            .fix("declare it with `let mut`", None),
                    );
                    return None;
                } else {
                    am == pm
                }
            }
            // Passing a reference parameter on: `f(a)`.
            (
                TypeKind::Ref {
                    mutable: lm,
                    inner: li,
                },
                false,
            ) => li.kind == inner.kind && (*lm || !pm),
            _ => false,
        };
        if !ok {
            let found = if explicit_ref {
                format!("&{}{}", if am { "mut " } else { "" }, ty_str(&l.ty))
            } else {
                ty_str(&l.ty)
            };
            let mut d = Diag::new(
                "E0401",
                a.span,
                format!("expected `{want}`, found `{found}`"),
            );
            if !explicit_ref && matches!(l.ty, TypeKind::Array(..)) {
                let r = format!("&{}{}", if pm { "mut " } else { "" }, var.name);
                d = d.fix(format!("pass `{r}`"), Some(r));
            }
            self.diags.push(d);
            return None;
        }
        Some(var.name.clone())
    }

    /// A `&[T]` / `&mut [T]` argument made from a `Vec` (ADR-0031 §1):
    /// `v.as_slice()`, `v.as_mut_slice()`, and the Rust habits `&v`, `&mut v`
    /// and a `&Vec<T>` parameter passed on (E0218). `None` when the
    /// argument is not about a `Vec`; else the result for `ref_arg`.
    fn slice_of_vec(
        &mut self,
        cx: &mut FnCtx,
        a: &Expr,
        pm: bool,
        pe: &TypeKind,
        want: &str,
        mode: Mode,
    ) -> Option<Option<String>> {
        let want_m = if pm { "as_mut_slice" } else { "as_slice" };
        let vec_var = |cx: &FnCtx, x: &Expr| match &x.kind {
            ExprKind::Var(id) => Self::lookup(cx, &id.name).filter(|l| vec_elem(&l.ty).is_some()),
            _ => None,
        };
        match &a.kind {
            ExprKind::Method { recv, name, args }
                if matches!(name.name.as_str(), "as_slice" | "as_mut_slice") =>
            {
                let rt = self.expr(cx, recv, None, mode);
                let Some(et) = vec_elem(&rt).cloned() else {
                    if rt != TypeKind::Error {
                        self.err(
                            "E0404",
                            name.span,
                            format!("`{}` is not defined for `{}`", name.name, ty_str(&rt)),
                        );
                    }
                    return Some(None);
                };
                if !args.is_empty() {
                    self.err(
                        "E0405",
                        name.span,
                        format!("`{}` takes no arguments", name.name),
                    );
                }
                let st = TypeKind::Ref {
                    mutable: name.name == "as_mut_slice",
                    inner: mk(TypeKind::Slice(mk(et.clone()))),
                };
                let found = ty_str(&st);
                self.types.insert((a.span.file, a.span.lo, a.span.hi), st);
                if et != *pe || (name.name == "as_mut_slice") != pm {
                    let r = format!("{}.{want_m}()", crate::fmt::expr_text(recv));
                    let mut d = Diag::new(
                        "E0401",
                        a.span,
                        format!("expected `{want}`, found `{found}`"),
                    );
                    if et == *pe {
                        d = d.fix(format!("pass `{r}`"), Some(r));
                    }
                    self.diags.push(d);
                    return Some(None);
                }
                if !pm || mode != Mode::Exec {
                    return Some(None);
                }
                let writable = vec_var(cx, recv).is_some_and(|l| match &l.ty {
                    TypeKind::Ref { mutable, .. } => *mutable,
                    _ => l.mutable,
                });
                if !writable {
                    self.diags.push(
                        Diag::new(
                            "E0408",
                            recv.span,
                            "`.as_mut_slice()` needs a mutable `Vec`",
                        )
                        .fix("declare it with `let mut` or take `&mut Vec<T>`", None),
                    );
                    return Some(None);
                }
                Some(root_name(recv))
            }
            ExprKind::Ref { expr, .. } | ExprKind::Old(expr) if vec_var(cx, expr).is_some() => {
                self.e0218(cx, a, expr, want_m, mode)
            }
            ExprKind::Var(_) if vec_var(cx, a).is_some() => self.e0218(cx, a, a, want_m, mode),
            _ => None,
        }
    }

    /// E0218: a `Vec` given where a slice is expected (Rust's Deref coercion).
    fn e0218(
        &mut self,
        cx: &mut FnCtx,
        a: &Expr,
        v: &Expr,
        want_m: &str,
        mode: Mode,
    ) -> Option<Option<String>> {
        self.expr(cx, v, None, mode);
        let r = format!("{}.{want_m}()", crate::fmt::expr_text(v));
        self.diags.push(
            Diag::new("E0218", a.span, "a `Vec` is not a slice")
                .fix(format!("pass `{r}`"), Some(r)),
        );
        Some(None)
    }

    /// Checks an argument for a `&T` / `&mut T` parameter of a struct or
    /// enum `T` (ADR-0026 §2): `&e` of a `T` value, `&mut p` of a mutable
    /// place, or a reference parameter passed on. Returns the root variable
    /// of a `&mut` argument (for the aliasing check, E0410).
    fn data_ref_arg(
        &mut self,
        cx: &mut FnCtx,
        a: &Expr,
        pm: bool,
        want_ty: &TypeKind,
        want: &str,
        mode: Mode,
    ) -> Option<String> {
        match &a.kind {
            ExprKind::Ref { mutable: am, expr } => {
                if *am != pm {
                    let r = format!(
                        "&{}{}",
                        if pm { "mut " } else { "" },
                        crate::fmt::expr_text(expr)
                    );
                    self.diags.push(
                        Diag::new("E0401", a.span, format!("expected `{want}`"))
                            .fix(format!("pass `{r}`"), Some(r)),
                    );
                }
                if !pm {
                    let t = self.expr(cx, expr, Some(want_ty), mode);
                    self.expect_ty(&t, want_ty, expr.span);
                    return None;
                }
                let (t, writable) = self.place_of(cx, expr);
                self.expect_ty(&t, want_ty, expr.span);
                let root = root_name(expr);
                if !writable && t != TypeKind::Error {
                    self.diags.push(
                        Diag::new(
                            "E0408",
                            expr.span,
                            format!("`{}` is not mutable", crate::fmt::expr_text(expr)),
                        )
                        .fix("declare the variable with `let mut`", None),
                    );
                    return None;
                }
                root
            }
            // Passing a reference parameter on: `f(p)`.
            ExprKind::Var(id) => {
                let t = self.expr(cx, a, None, mode);
                let ok = match &t {
                    TypeKind::Ref { mutable: lm, inner } => inner.kind == *want_ty && (*lm || !pm),
                    TypeKind::Error => true,
                    _ => false,
                };
                if !ok {
                    let mut d = Diag::new(
                        "E0401",
                        a.span,
                        format!("expected `{want}`, found `{}`", ty_str(&t)),
                    );
                    if t == *want_ty {
                        let r = format!("&{}{}", if pm { "mut " } else { "" }, id.name);
                        d = d.fix(format!("pass `{r}`"), Some(r));
                    }
                    self.diags.push(d);
                    return None;
                }
                pm.then(|| id.name.clone())
            }
            // `old(p)` of a reference parameter, passed on in a contract.
            ExprKind::Old(_) if !pm => {
                let t = self.expr(cx, a, None, mode);
                let ok = match &t {
                    TypeKind::Ref { inner, .. } => inner.kind == *want_ty,
                    TypeKind::Error => true,
                    _ => false,
                };
                if !ok {
                    self.diags.push(Diag::new(
                        "E0401",
                        a.span,
                        format!("expected `{want}`, found `{}`", ty_str(&t)),
                    ));
                }
                None
            }
            _ => {
                let t = self.expr(cx, a, None, mode);
                if t != TypeKind::Error {
                    let mut d = not_that_ref(a.span, want, &t);
                    if t == *want_ty && !pm {
                        let r = format!("&{}", crate::fmt::expr_text(a));
                        d = d.fix(format!("pass `{r}`"), Some(r));
                    }
                    self.diags.push(d);
                }
                None
            }
        }
    }

    // ---------- whole-program checks ----------

    fn check_recursion(&mut self, p: &Program) {
        let mut defs: BTreeMap<String, (Span, bool)> = BTreeMap::new();
        for (path, _, f) in defs_of(p, &self.fns) {
            defs.entry(path)
                .or_insert((f.name.span, f.decreases.is_some()));
        }
        let comps = sccs_with_cycles(&self.calls);
        for (id, comp) in comps.iter().enumerate() {
            for path in comp {
                self.recursive.insert(path.clone(), id);
            }
        }
        let through_trait = self.trait_cycles(&defs);
        for path in comps.into_iter().flatten() {
            if let Some((span, has_dec)) = defs.get(&path)
                && !has_dec
                && !through_trait.contains(&path)
            {
                self.diags.push(
                    Diag::new(
                        "E0507",
                        *span,
                        format!("`{path}` is recursive and has no `decreases` clause"),
                    )
                    .fix("add `decreases <expr>,` after `ensures`", None),
                );
            }
        }
        // A recursive call that wraps a type parameter in a larger type
        // (`f::<Option<T>>` inside `f<T>`) has no last instance.
        for (caller, callee, span, args) in std::mem::take(&mut self.gcalls) {
            let same = self.recursive.get(&caller);
            if same.is_none() || same != self.recursive.get(&callee) {
                continue;
            }
            if let Some(a) = args
                .iter()
                .find(|a| has_param(a) && !matches!(a, TypeKind::Param(_)))
            {
                self.diags.push(
                    Diag::new(
                        "E0430",
                        span,
                        format!(
                            "the recursive call of `{callee}` wraps a type parameter in `{}`: its instances would never end",
                            ty_str(a)
                        ),
                    )
                    .fix(
                        "pass a type parameter itself or a type without parameters",
                        None,
                    ),
                );
            }
        }
    }

    /// Recursion through a call on a bounded `Self` (ADR-0046 §2): a cycle,
    /// on the graph of the instances the program reaches from its
    /// definitions without type parameters, that takes such a call. A
    /// generic definition is proved once, where that call names only the
    /// trait's contract, which carries no measure (a trait method takes no
    /// `decreases`), so none is checked along it. Reports E0207 on the
    /// definitions of such
    /// a cycle and returns them. Structural delegation (`impl<T: Shape>
    /// Shape for Wrap<T>` calling `T`'s) makes no cycle.
    fn trait_cycles(&mut self, defs: &BTreeMap<String, (Span, bool)>) -> BTreeSet<String> {
        let mut edges: BTreeMap<&str, Vec<(&str, Vec<TypeKind>)>> = BTreeMap::new();
        for (caller, callee, _, args) in &self.gcalls {
            edges
                .entry(caller.as_str())
                .or_default()
                .push((callee.as_str(), args.clone()));
        }
        for (caller, cs) in &self.calls {
            for c in cs {
                if self.fns.get(c).is_some_and(|s| s.generics.is_empty()) {
                    edges
                        .entry(caller.as_str())
                        .or_default()
                        .push((c.as_str(), Vec::new()));
                }
            }
        }
        let key = |p: &str, a: &[TypeKind]| {
            if a.is_empty() {
                p.to_string()
            } else {
                crate::verify::inst_key(p, a)
            }
        };
        let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut bound_edges: BTreeSet<(String, String)> = BTreeSet::new();
        let mut base_of: BTreeMap<String, String> = BTreeMap::new();
        let mut work: Vec<(String, Vec<TypeKind>)> = defs
            .keys()
            .filter(|p| self.fns.get(*p).is_some_and(|s| s.generics.is_empty()))
            .map(|p| (p.clone(), Vec::new()))
            .collect();
        while let Some((p, args)) = work.pop() {
            let k = key(&p, &args);
            if graph.contains_key(&k) {
                continue;
            }
            graph.insert(k.clone(), BTreeSet::new());
            base_of.insert(k.clone(), p.clone());
            let sub: BTreeMap<String, TypeKind> = self.fns[&p]
                .generics
                .iter()
                .map(|g| g.name.clone())
                .zip(args.iter().cloned())
                .collect();
            for (c, cargs) in edges.get(p.as_str()).cloned().unwrap_or_default() {
                let a: Vec<TypeKind> = cargs.iter().map(|t| subst(t, &sub)).collect();
                if a.iter()
                    .any(|t| crate::verify::type_depth(t) > crate::verify::MAX_INST_DEPTH)
                {
                    continue;
                }
                let (tp, ta, bound) = if self.fns[c].trait_of.is_some() {
                    match dispatch(&self.fns, &self.trait_impls, c, &a) {
                        Some((ip, ia)) => {
                            (ip, ia, matches!(cargs.first(), Some(TypeKind::Param(_))))
                        }
                        None => continue,
                    }
                } else {
                    (c.to_string(), a, false)
                };
                let ck = key(&tp, &ta);
                if bound {
                    bound_edges.insert((k.clone(), ck.clone()));
                }
                graph.get_mut(&k).expect("inserted").insert(ck);
                work.push((tp, ta));
            }
        }
        let mut out = BTreeSet::new();
        for comp in sccs_with_cycles(&graph) {
            let set: BTreeSet<&String> = comp.iter().collect();
            let Some((_, to)) = bound_edges
                .iter()
                .find(|(a, b)| set.contains(a) && set.contains(b))
            else {
                continue;
            };
            let to = to.clone();
            for k in &comp {
                let b = base_of[k].clone();
                if out.insert(b.clone())
                    && let Some((span, _)) = defs.get(&b)
                {
                    self.diags.push(
                        Diag::new(
                            "E0207",
                            *span,
                            format!(
                                "`{b}` is recursive through a call on a bounded `Self` (reaching `{to}`), which carries no measure (ADR-0046 §4)"
                            ),
                        )
                        .fix(
                            "call with a known `Self` type, or break the cycle",
                            None,
                        ),
                    );
                }
            }
        }
        out
    }

    fn check_main(&mut self, p: &Program) {
        let mut mains = Vec::new();
        fn walk<'b>(m: &'b Mod, out: &mut Vec<&'b FnDef>) {
            for s in &m.mods {
                walk(s, out);
            }
            out.extend(
                m.fns
                    .iter()
                    .filter(|f| f.kind == FnKind::Exec && f.name.name == "main"),
            );
        }
        for m in &p.mods {
            walk(m, &mut mains);
        }
        // In text order: a unit's own `main` is written before or after
        // those of the units nested in it, and the later one is the extra.
        mains.sort_by_key(|f| (f.name.span.file, f.name.span.lo));
        for (i, f) in mains.iter().enumerate() {
            if i > 0 {
                self.err("E0702", f.name.span, "the program already has a `main`");
            }
            let io = f.attrs.iter().any(|a| {
                a.name.name == "effects"
                    && a.args
                        .iter()
                        .any(|x| matches!(x, AttrArg::Ident(i) if i.name == "io"))
            });
            if !f.params.is_empty() || f.ret.ty.kind != TypeKind::Unit || !io {
                self.diags.push(
                    Diag::new(
                        "E0701",
                        f.name.span,
                        "`main` must be `#[effects(io)] fn main() -> ()`",
                    )
                    .fix(
                        "write `#[effects(io)] fn main() -> ()`: no parameters, no result \
                         (other effects may be listed with `io`)",
                        None,
                    ),
                );
            }
        }
    }
}

/// True if `e` mentions variable `name` anywhere.
pub(crate) fn mentions(e: &Expr, name: &str) -> bool {
    match &e.kind {
        ExprKind::Closure(_) => false,
        ExprKind::Var(id) => id.name == name,
        ExprKind::Call { args, .. } | ExprKind::Array(args) => {
            args.iter().any(|a| mentions(a, name))
        }
        ExprKind::Method { recv, args, .. } => {
            mentions(recv, name) || args.iter().any(|a| mentions(a, name))
        }
        ExprKind::Index { base, index } => mentions(base, name) || mentions(index, name),
        ExprKind::Unary(_, x)
        | ExprKind::Ref { expr: x, .. }
        | ExprKind::Old(x)
        | ExprKind::Deref(x)
        | ExprKind::Try(x)
        | ExprKind::Trigger(x) => mentions(x, name),
        ExprKind::Repeat { value, .. } => mentions(value, name),
        ExprKind::Range { lo: l, hi: r, .. } => mentions(l, name) || mentions(r, name),
        ExprKind::Binary(_, l, r) => mentions(l, name) || mentions(r, name),
        ExprKind::Field { base, .. } => mentions(base, name),
        ExprKind::Return(x) | ExprKind::Break { value: x, .. } => {
            x.as_ref().is_some_and(|x| mentions(x, name))
        }
        ExprKind::Loop { .. } => true,
        ExprKind::Continue { .. } => false,
        ExprKind::StructLit { fields, .. } => fields.iter().any(|(_, x)| mentions(x, name)),
        // Blocks and conditionals as call arguments are rare; be conservative.
        ExprKind::If { .. }
        | ExprKind::Block(_)
        | ExprKind::Quant { .. }
        | ExprKind::Match { .. } => true,
        ExprKind::Int(..)
        | ExprKind::ByteLit(_)
        | ExprKind::Float(_)
        | ExprKind::ByteStr(_)
        | ExprKind::StrLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::Bool(_)
        | ExprKind::Unit
        | ExprKind::Path(_)
        | ExprKind::Error => false,
    }
}

/// `#[trigger]` terms of a quantifier body, not descending into nested quantifiers.
fn collect_triggers<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match &e.kind {
        ExprKind::Closure(_) => {}
        ExprKind::Trigger(inner) => {
            out.push(inner);
            collect_triggers(inner, out);
        }
        ExprKind::Quant { .. } => {}
        ExprKind::Call { args, .. } | ExprKind::Array(args) => {
            args.iter().for_each(|a| collect_triggers(a, out))
        }
        ExprKind::Method { recv, args, .. } => {
            collect_triggers(recv, out);
            args.iter().for_each(|a| collect_triggers(a, out));
        }
        ExprKind::Index { base, index } => {
            collect_triggers(base, out);
            collect_triggers(index, out);
        }
        ExprKind::Unary(_, x)
        | ExprKind::Ref { expr: x, .. }
        | ExprKind::Old(x)
        | ExprKind::Deref(x)
        | ExprKind::Try(x) => collect_triggers(x, out),
        ExprKind::Repeat { value, .. } => collect_triggers(value, out),
        ExprKind::Range { lo: l, hi: r, .. } => {
            collect_triggers(l, out);
            collect_triggers(r, out);
        }
        ExprKind::Binary(_, l, r) => {
            collect_triggers(l, out);
            collect_triggers(r, out);
        }
        ExprKind::If { cond, then, els } => {
            collect_triggers(cond, out);
            if let Some(t) = &then.tail {
                collect_triggers(t, out);
            }
            if let Some(x) = els {
                collect_triggers(x, out);
            }
        }
        ExprKind::Block(b) => {
            if let Some(t) = &b.tail {
                collect_triggers(t, out);
            }
        }
        ExprKind::Field { base, .. } => collect_triggers(base, out),
        ExprKind::StructLit { fields, .. } => {
            fields.iter().for_each(|(_, x)| collect_triggers(x, out))
        }
        ExprKind::Match { scrut, arms } => {
            collect_triggers(scrut, out);
            arms.iter().for_each(|a| collect_triggers(&a.body, out));
        }
        ExprKind::Var(_)
        | ExprKind::Path(_)
        | ExprKind::Int(..)
        | ExprKind::ByteLit(_)
        | ExprKind::Float(_)
        | ExprKind::ByteStr(_)
        | ExprKind::StrLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::Bool(_)
        | ExprKind::Unit
        | ExprKind::Return(_)
        | ExprKind::Loop { .. }
        | ExprKind::Break { .. }
        | ExprKind::Continue { .. }
        | ExprKind::Error => {}
    }
}

/// Like `mentions`, but exact for every expression kind (used for triggers).
/// True if any statement or the tail of `b` mentions `name`.
fn block_mentions(b: &Block, name: &str) -> bool {
    b.stmts.iter().any(|s| match s {
        Stmt::Let { init, .. } | Stmt::LetFields { init, .. } => mentions_strict(init, name),
        Stmt::Assign { target, value, .. } => {
            mentions_strict(target, name) || mentions_strict(value, name)
        }
        Stmt::While {
            cond,
            invariants,
            decreases,
            body,
            ..
        } => {
            mentions_strict(cond, name)
                || invariants.iter().any(|i| mentions_strict(i, name))
                || decreases.as_ref().is_some_and(|d| mentions_strict(d, name))
                || block_mentions(body, name)
        }
        Stmt::For {
            lo,
            hi,
            invariants,
            body,
            ..
        } => {
            mentions_strict(lo, name)
                || mentions_strict(hi, name)
                || invariants.iter().any(|i| mentions_strict(i, name))
                || block_mentions(body, name)
        }
        Stmt::Assert { cond, .. } | Stmt::Assume { cond, .. } => mentions_strict(cond, name),
        Stmt::Expr(e) => mentions_strict(e, name),
        Stmt::Proof { body, .. } => block_mentions(body, name),
    }) || b.tail.as_ref().is_some_and(|t| mentions_strict(t, name))
}

fn mentions_strict(e: &Expr, name: &str) -> bool {
    match &e.kind {
        ExprKind::If { cond, then, els } => {
            mentions_strict(cond, name)
                || block_mentions(then, name)
                || els.as_ref().is_some_and(|x| mentions_strict(x, name))
        }
        ExprKind::Block(b) => block_mentions(b, name),
        ExprKind::Quant { body, .. } => mentions_strict(body, name),
        ExprKind::Call { args, .. } | ExprKind::Array(args) => {
            args.iter().any(|a| mentions_strict(a, name))
        }
        ExprKind::Method { recv, args, .. } => {
            mentions_strict(recv, name) || args.iter().any(|a| mentions_strict(a, name))
        }
        ExprKind::Index { base, index } => {
            mentions_strict(base, name) || mentions_strict(index, name)
        }
        ExprKind::Unary(_, x)
        | ExprKind::Ref { expr: x, .. }
        | ExprKind::Old(x)
        | ExprKind::Trigger(x) => mentions_strict(x, name),
        ExprKind::Repeat { value, .. } => mentions_strict(value, name),
        ExprKind::Binary(_, l, r) => mentions_strict(l, name) || mentions_strict(r, name),
        ExprKind::Range { lo, hi, .. } => mentions_strict(lo, name) || mentions_strict(hi, name),
        ExprKind::StructLit { fields, .. } => fields.iter().any(|(_, x)| mentions_strict(x, name)),
        ExprKind::Match { scrut, arms } => {
            mentions_strict(scrut, name) || arms.iter().any(|a| mentions_strict(&a.body, name))
        }
        ExprKind::Field { base: x, .. } | ExprKind::Deref(x) | ExprKind::Try(x) => {
            mentions_strict(x, name)
        }
        _ => mentions(e, name),
    }
}

/// Strongly connected components that contain a cycle (Tarjan), each sorted,
/// in a deterministic order.
fn sccs_with_cycles(g: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    struct T<'g> {
        g: &'g BTreeMap<String, BTreeSet<String>>,
        index: BTreeMap<&'g str, usize>,
        low: BTreeMap<&'g str, usize>,
        on: BTreeSet<&'g str>,
        stack: Vec<&'g str>,
        next: usize,
        out: Vec<Vec<String>>,
    }
    impl<'g> T<'g> {
        fn visit(&mut self, v: &'g str) {
            self.index.insert(v, self.next);
            self.low.insert(v, self.next);
            self.next += 1;
            self.stack.push(v);
            self.on.insert(v);
            if let Some(ws) = self.g.get(v) {
                for w in ws {
                    let w = w.as_str();
                    if !self.index.contains_key(w) {
                        self.visit(w);
                        let lw = self.low[w];
                        let lv = self.low.get_mut(v).unwrap();
                        *lv = (*lv).min(lw);
                    } else if self.on.contains(w) {
                        let iw = self.index[w];
                        let lv = self.low.get_mut(v).unwrap();
                        *lv = (*lv).min(iw);
                    }
                }
            }
            if self.low[v] == self.index[v] {
                let mut comp = Vec::new();
                loop {
                    let w = self.stack.pop().unwrap();
                    self.on.remove(w);
                    comp.push(w);
                    if w == v {
                        break;
                    }
                }
                let self_loop = self.g.get(v).is_some_and(|s| s.contains(v));
                if comp.len() > 1 || self_loop {
                    let mut c: Vec<String> = comp.iter().map(|s| s.to_string()).collect();
                    c.sort();
                    self.out.push(c);
                }
            }
        }
    }
    let mut t = T {
        g,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        on: BTreeSet::new(),
        stack: Vec::new(),
        next: 0,
        out: Vec::new(),
    };
    for v in g.keys() {
        if !t.index.contains_key(v.as_str()) {
            t.visit(v);
        }
    }
    t.out.sort();
    t.out
}

/// An integer expression made of literals only (`5`, `-1`, `(2 * 3)`,
/// `{ 7 }`, `if c { 1 } else { 2 }`): it has no type of its own and takes one
/// from its context, as unsuffixed literals do in Rust.
/// Whether `t` names type parameter `n`.
/// Whether two implementing types can be the same type (a type parameter
/// matches anything; conservative for a parameter written twice).
fn overlaps(a: &TypeKind, b: &TypeKind) -> bool {
    match (a, b) {
        (TypeKind::Param(_), _) | (_, TypeKind::Param(_)) => true,
        (TypeKind::Array(x, n), TypeKind::Array(y, k)) => n == k && overlaps(&x.kind, &y.kind),
        (TypeKind::Slice(x), TypeKind::Slice(y))
        | (TypeKind::Vec(x), TypeKind::Vec(y))
        | (TypeKind::Box(x), TypeKind::Box(y)) => overlaps(&x.kind, &y.kind),
        (
            TypeKind::Ref {
                mutable: p,
                inner: x,
            },
            TypeKind::Ref {
                mutable: q,
                inner: y,
            },
        ) => p == q && overlaps(&x.kind, &y.kind),
        (TypeKind::Named { path: p, args: x }, TypeKind::Named { path: q, args: y }) => {
            p == q && x.len() == y.len() && x.iter().zip(y).all(|(a, b)| overlaps(&a.kind, &b.kind))
        }
        _ => a == b,
    }
}

fn mentions_param(t: &TypeKind, n: &str) -> bool {
    match t {
        TypeKind::Param(x) => x == n,
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            mentions_param(&e.kind, n)
        }
        TypeKind::Ref { inner, .. } => mentions_param(&inner.kind, n),
        TypeKind::Named { args, .. } => args.iter().any(|a| mentions_param(&a.kind, n)),
        _ => false,
    }
}

/// The type parameters `t` names, each once, in the order it first names
/// them.
fn params_in(t: &TypeKind, out: &mut Vec<String>) {
    match t {
        TypeKind::Param(x) => {
            if !out.contains(x) {
                out.push(x.clone());
            }
        }
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            params_in(&e.kind, out)
        }
        TypeKind::Ref { inner, .. } => params_in(&inner.kind, out),
        TypeKind::Named { args, .. } => args.iter().for_each(|a| params_in(&a.kind, out)),
        _ => {}
    }
}

/// Whether `t` is a written type in a definition with parameters `ps`: no
/// error and no parameter of another definition.
fn settled(t: &TypeKind, ps: &[TParam]) -> bool {
    match t {
        TypeKind::Error => false,
        TypeKind::Param(n) => ps.iter().any(|p| p.name == *n),
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            settled(&e.kind, ps)
        }
        TypeKind::Ref { inner, .. } => settled(&inner.kind, ps),
        TypeKind::Named { args, .. } => args.iter().all(|a| settled(&a.kind, ps)),
        _ => true,
    }
}

/// Whether `t` still names a parameter of `ps` that `tm` does not bind.
fn has_param_of(t: &TypeKind, ps: &[TParam], tm: &BTreeMap<String, TypeKind>) -> bool {
    ps.iter()
        .any(|p| !tm.contains_key(&p.name) && mentions_param(t, &p.name))
}

/// `ty_str` with the types of unit `mp` written by their own name.
pub fn ty_str_in(t: &TypeKind, mp: &str) -> String {
    let local = |path: &[String]| {
        let full = path.join("::");
        full.strip_prefix(&format!("{mp}::"))
            .filter(|r| !r.contains("::"))
            .map_or(full.clone(), String::from)
    };
    match t {
        TypeKind::Array(e, n) => format!("[{}; {n}]", ty_str_in(&e.kind, mp)),
        TypeKind::Slice(e) => format!("[{}]", ty_str_in(&e.kind, mp)),
        TypeKind::Ref { mutable, inner } => format!(
            "&{}{}",
            if *mutable { "mut " } else { "" },
            ty_str_in(&inner.kind, mp)
        ),
        TypeKind::Named { path, args } if args.is_empty() => local(path),
        TypeKind::Named { path, args } => format!(
            "{}<{}>",
            local(path),
            args.iter()
                .map(|a| ty_str_in(&a.kind, mp))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TypeKind::Vec(e) => format!("Vec<{}>", ty_str_in(&e.kind, mp)),
        TypeKind::Box(e) => format!("Box<{}>", ty_str_in(&e.kind, mp)),
        other => ty_str(other),
    }
}

fn untyped_literal(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(..) => true,
        ExprKind::Unary(_, i) => untyped_literal(i),
        // A shift has the type of what it shifts (`1 << k`).
        ExprKind::Binary(op, l, _) if op.is_shift() => untyped_literal(l),
        ExprKind::Binary(op, l, r) => {
            (op.is_arith() || op.is_bit()) && untyped_literal(l) && untyped_literal(r)
        }
        ExprKind::Block(b) => {
            b.stmts.is_empty() && b.tail.as_ref().is_some_and(|t| untyped_literal(t))
        }
        ExprKind::If { then, els, .. } => {
            then.stmts.is_empty()
                && then.tail.as_ref().is_some_and(|t| untyped_literal(t))
                && els.as_ref().is_some_and(|e| untyped_literal(e))
        }
        _ => false,
    }
}

/// An expression that cannot write anything: no calls (a call may take
/// `&mut`) and no `&mut` borrows. Built-in methods (`len`, `wrapping_*`) only
/// read.
fn reads_only(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Call { .. }
        | ExprKind::Ref { mutable: true, .. }
        | ExprKind::Block(_)
        | ExprKind::If { .. } => false,
        ExprKind::Method { recv, args, .. } => reads_only(recv) && args.iter().all(reads_only),
        ExprKind::Index { base, index } => reads_only(base) && reads_only(index),
        ExprKind::Unary(_, x) | ExprKind::Ref { expr: x, .. } => reads_only(x),
        ExprKind::Binary(_, l, r) => reads_only(l) && reads_only(r),
        ExprKind::Int(..) | ExprKind::Bool(_) | ExprKind::Unit | ExprKind::Var(_) => true,
        _ => false,
    }
}

/// Levenshtein distance between two names (characters).
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// The one candidate nearest to `name` within edit distance 2 (and shorter
/// than the name), or None when there is none or two are equally near.
fn closest<'a>(name: &str, candidates: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    let mut tie = false;
    for c in candidates {
        let d = edit_distance(name, c);
        if d == 0 || d > 2 || d >= name.chars().count() {
            continue;
        }
        match best {
            Some((bd, bc)) if d == bd && c != bc => tie = true,
            Some((bd, _)) if d >= bd => {}
            _ => {
                best = Some((d, c));
                tie = false;
            }
        }
    }
    if tie {
        None
    } else {
        best.map(|(_, c)| c.to_string())
    }
}

/// The variable a place expression starts from: `p` of `p.a.x`, `*p`, `a[i]`.
/// The variable and the fields of the place `e` is, or is a view or a part
/// of (`&s.v[a..b]`: `s`, `v`). Two places whose names agree as far as
/// both go may share memory.
fn place_path(e: &Expr) -> Option<Vec<&str>> {
    match &e.kind {
        ExprKind::Var(id) => Some(vec![&id.name]),
        ExprKind::Deref(x) | ExprKind::Ref { expr: x, .. } | ExprKind::Index { base: x, .. } => {
            place_path(x)
        }
        ExprKind::Field { base, name } => {
            let mut p = place_path(base)?;
            p.push(&name.name);
            Some(p)
        }
        ExprKind::Method { recv, name, .. } if VIEW_METHODS.contains(&name.name.as_str()) => {
            place_path(recv)
        }
        _ => None,
    }
}

fn root_name(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Var(id) => Some(id.name.clone()),
        ExprKind::Deref(x) | ExprKind::Field { base: x, .. } | ExprKind::Index { base: x, .. } => {
            root_name(x)
        }
        _ => None,
    }
}

/// `T::try_from(x)` with `T` an integer type: `T` and the arguments.
pub(crate) fn conv_call(e: &Expr) -> Option<(TypeKind, &[Expr])> {
    let ExprKind::Call { path, args, .. } = &e.kind else {
        return None;
    };
    if path.len() != 2 || path[1].name != "try_from" {
        return None;
    }
    Some((int_type(&path[0].name)?, args))
}

/// `T::from` with `T` an integer type (a Rust habit, E0212).
fn from_call(path: &[Ident]) -> Option<TypeKind> {
    if path.len() == 2 && path[1].name == "from" {
        int_type(&path[0].name)
    } else {
        None
    }
}

/// `T::MIN` / `T::MAX` of an integer type (Rust's associated constants): its type and value.
pub fn int_const(path: &[Ident]) -> Option<(TypeKind, i128)> {
    let [ty, c] = path else { return None };
    let t = int_type(&ty.name)?;
    let i = t.int().expect("an integer type");
    let (min, max) = (i.min_value(), i.max_value());
    match c.name.as_str() {
        "MIN" => Some((t, min)),
        "MAX" => Some((t, max)),
        _ => None,
    }
}

/// The associated constants of `f64` (ADR-0061 §2), as Rust's, and their
/// bits.
pub const F64_CONSTS: [(&str, u64); 7] = [
    ("INFINITY", 0x7ff0_0000_0000_0000),
    ("NEG_INFINITY", 0xfff0_0000_0000_0000),
    ("NAN", 0x7ff8_0000_0000_0000),
    ("MAX", 0x7fef_ffff_ffff_ffff),
    ("MIN", 0xffef_ffff_ffff_ffff),
    ("MIN_POSITIVE", 0x0010_0000_0000_0000),
    ("EPSILON", 0x3cb0_0000_0000_0000),
];

/// `f64::NAN`, `f64::MAX`, ..: the constant's bits (same path as
/// `int_const`).
pub fn f64_const(path: &[Ident]) -> Option<u64> {
    let [ty, c] = path else { return None };
    if ty.name != "f64" {
        return None;
    }
    F64_CONSTS
        .iter()
        .find(|(n, _)| *n == c.name)
        .map(|(_, b)| *b)
}

/// A method of `f64` (ADR-0061 §3): its number of arguments and its
/// result type.
pub fn f64_method_sig(m: &str) -> Option<(usize, TypeKind)> {
    Some(match m {
        "sqrt" | "abs" => (0, TypeKind::F64),
        "is_nan" | "is_finite" => (0, TypeKind::Bool),
        "min" | "max" => (1, TypeKind::F64),
        _ => return None,
    })
}

/// `T::from_be_bytes(..)` / `T::from_le_bytes(..)` with `T` an integer type
/// (ADR-0048 §2): `T` and whether the first byte is the
/// least significant.
pub fn from_bytes_call(path: &[Ident]) -> Option<(IntTy, bool)> {
    let [ty, f] = path else { return None };
    let le = match f.name.as_str() {
        "from_be_bytes" => false,
        "from_le_bytes" => true,
        _ => return None,
    };
    Some((IntTy::from_name(&ty.name)?, le))
}

/// The type of an integer's bytes: `[u8; w / 8]`.
pub fn bytes_ty(i: IntTy) -> TypeKind {
    TypeKind::Array(mk(TypeKind::Int(IntTy::U8)), u64::from(i.bits() / 8))
}

/// `f64::from(..)` (ADR-0061 §4).
pub fn is_f64_from(path: &[Ident]) -> bool {
    path.len() == 2 && path[0].name == "f64" && path[1].name == "from"
}

fn int_type(name: &str) -> Option<TypeKind> {
    IntTy::from_name(name).map(TypeKind::Int)
}

/// Whether converting a `source` value to `target` has a range obligation
/// (ADR-0028 §1, ADR-0044 §1): every pair but `u64` <-> `usize`, a type to
/// itself, and a `u8` to any other type (every type holds 0..=255).
/// Whether `t` is or holds `TypeKind::Error`.
fn ty_has_error(t: &TypeKind) -> bool {
    match t {
        TypeKind::Error => true,
        TypeKind::Array(e, _)
        | TypeKind::ArrayN(e, _)
        | TypeKind::Slice(e)
        | TypeKind::Vec(e)
        | TypeKind::Box(e) => ty_has_error(&e.kind),
        TypeKind::Ref { inner, .. } => ty_has_error(&inner.kind),
        TypeKind::Named { args, .. } => args.iter().any(|a| ty_has_error(&a.kind)),
        _ => false,
    }
}

/// Whether integer type `from` widens to another integer type `to`: every
/// value of `from` is one of `to` (ADR-0099).
fn widens(from: &TypeKind, to: &TypeKind) -> bool {
    from != to && is_int(from) && is_int(to) && !conv_obligation(from, to)
}

pub(crate) fn conv_obligation(source: &TypeKind, target: &TypeKind) -> bool {
    let (Some(s), Some(t)) = (source.int(), target.int()) else {
        return true;
    };
    !(t.min_value() <= s.min_value() && s.max_value() <= t.max_value())
}

/// `Option<t>`.
fn option_of(t: TypeKind) -> TypeKind {
    TypeKind::Named {
        path: vec!["Option".into()],
        args: vec![Type {
            kind: t,
            span: Span::default(),
        }],
    }
}

/// The implicit bound of a type parameter used as a `Vec` element.
const ELEM: &str = "elem";

/// The type parameters `p`'s definitions use as a `Vec` element, by span: a struct's or enum's in its fields, a function's in its
/// signature, `let`s and type arguments, an `impl`'s in any of its
/// functions or its head.
fn elem_params(p: &Program) -> BTreeSet<(u32, u32, u32)> {
    fn names(t: &Type, out: &mut BTreeSet<String>) {
        match &t.kind {
            TypeKind::Vec(e) => {
                if let TypeKind::Named { path, args } = &e.kind
                    && path.len() == 1
                    && args.is_empty()
                {
                    out.insert(path[0].clone());
                }
                names(e, out);
            }
            TypeKind::Named { path, args } => {
                if path.len() == 1
                    && path[0] == "Vec"
                    && args.len() == 1
                    && let TypeKind::Named { path: q, args: a } = &args[0].kind
                    && q.len() == 1
                    && a.is_empty()
                {
                    out.insert(q[0].clone());
                }
                args.iter().for_each(|a| names(a, out));
            }
            TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Box(e) => names(e, out),
            TypeKind::Ref { inner, .. } => names(inner, out),
            _ => {}
        }
    }
    fn mark(gs: &[TypeParam], used: &BTreeSet<String>, out: &mut BTreeSet<(u32, u32, u32)>) {
        for g in gs {
            if used.contains(&g.name.name) {
                out.insert((g.span.file, g.span.lo, g.span.hi));
            }
        }
    }
    /// The names the functions `fs` use, when `wanted` (by the type
    /// parameters of the `impl` around them). A function's names are used
    /// for its own type parameters and for those: a function without type
    /// parameters whose names are not wanted is not walked.
    fn of_fns<'a>(
        fs: impl Iterator<Item = &'a FnDef>,
        out: &mut BTreeSet<(u32, u32, u32)>,
        wanted: bool,
    ) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        for f in fs {
            if f.generics.is_empty() && !wanted {
                continue;
            }
            let mut used = BTreeSet::new();
            for t in crate::ast::fn_types(f) {
                names(&t, &mut used);
            }
            mark(&f.generics, &used, out);
            all.extend(used);
        }
        all
    }
    fn module(m: &Mod, out: &mut BTreeSet<(u32, u32, u32)>) {
        for s in &m.mods {
            module(s, out);
        }
        for t in &m.types {
            let mut used = BTreeSet::new();
            match &t.kind {
                TypeDefKind::Struct(fs) => fs.iter().for_each(|f| names(&f.ty, &mut used)),
                TypeDefKind::Enum(vs) => vs
                    .iter()
                    .for_each(|v| v.payload.iter().for_each(|t| names(t, &mut used))),
            }
            mark(&t.generics, &used, out);
        }
        of_fns(m.fns.iter(), out, false);
        for t in &m.traits {
            of_fns(t.fns.iter().map(|t| &t.f), out, false);
        }
        for i in &m.impls {
            let used = of_fns(i.fns.iter(), out, !i.generics.is_empty());
            mark(&i.generics, &used, out);
        }
        for i in &m.trait_impls {
            let mut used = of_fns(i.fns.iter(), out, !i.generics.is_empty());
            names(&i.self_ty, &mut used);
            mark(&i.generics, &used, out);
        }
    }
    let mut out = BTreeSet::new();
    for m in &p.mods {
        module(m, &mut out);
    }
    out
}

/// The parameters of `ps` without a `Copy` bound.
pub fn moving_of(ps: &[TParam]) -> BTreeSet<String> {
    ps.iter()
        .filter(|p| !p.bounds.iter().any(|b| b == "Copy"))
        .map(|p| p.name.clone())
        .collect()
}

/// `std::mem::replace` / `std::mem::swap` (ADR-0047 §2): the operation.
pub fn mem_op(path: &[Ident]) -> Option<&'static str> {
    let p: Vec<&str> = path.iter().map(|i| i.name.as_str()).collect();
    match p.as_slice() {
        ["std", "mem", "replace"] => Some("replace"),
        ["std", "mem", "swap"] => Some("swap"),
        _ => None,
    }
}

/// `Box::new` (ADR-0047 §1).
pub fn is_box_new(path: &[Ident]) -> bool {
    path.len() == 2 && path[0].name == "Box" && path[1].name == "new"
}

/// `Vec::new` / `Vec::with_capacity`, and `drop`, `mem::take` and its
/// kin (a Rust habit, E0219).
fn vec_builtin(path: &[Ident]) -> bool {
    let p: Vec<&str> = path.iter().map(|i| i.name.as_str()).collect();
    matches!(
        p.as_slice(),
        ["Vec", "new" | "with_capacity"]
            | ["drop"]
            | ["mem" | "std::mem", "take" | "replace" | "swap"]
            | ["std", "mem", "take"]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ty_reads_what_ty_str_prints() {
        for s in [
            "i64",
            "u8",
            "bool",
            "()",
            "[i64; 4]",
            "[[u8; 2]; 3]",
            "&[geo::Pt]",
            "&mut u64",
            "Vec<geo::Cell<i64>>",
            "Box<Option<Box<u8>>>",
            "Option<Result<i64, bool>>",
            "geo::Pair<geo::Cell<[bool; 2]>, usize>",
            "&geo::__closure$0",
            "Option<!>",
            "{error}",
            "T",
        ] {
            let t = parse_ty(s).unwrap_or_else(|| panic!("{s}"));
            assert_eq!(ty_str(&t), s);
        }
        assert!(matches!(parse_ty("T"), Some(TypeKind::Param(_))));
        assert!(parse_ty("geo::<").is_none());
        assert!(parse_ty("geo::a-b").is_none());
    }
}
