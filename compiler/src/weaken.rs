//! Contract weakening between two versions of a program (DESIGN.md §8.2 "Contract adjustment", hypothesis H-GAME): `bmb weaken OLD NEW`.
//!
//! **Matching.** Executable functions and `proof fn`s (free and in `impl T`
//! blocks) are matched by path; the rest by identity `id` (ADR-0059: a pure
//! rename or move); the rest by the identity of the program with every
//! `requires`, `ensures` and `#[uses]` removed (a rename together with a
//! contract change: the `id` holds the contract, so it changes with it).
//! Each of the last two only where the hash is unique on both sides.
//!
//! **Verdicts.** Old contract (R0, E0), new (R1, E1). Forward, by the
//! prover's refinement obligations (`verify::contract_refinements`, the
//! trait refinement of ADR-0046 §4): R0 ⇒ each clause of R1, and
//! R0 ∧ E1 ⇒ each clause of E0, over the parameters, the result and the
//! values behind `&mut` parameters. Backward: R1 ⇒ each clause of R0, and
//! R0 ∧ E0 ⇒ each clause of E1. `weakened`: a forward clause is refuted, or
//! the new effects do not lie within the old. `undecided`: no forward clause is
//! refuted and one is not decided (G1: never a guess). `same`: all four
//! proved and the same effect. `refined`: forward proved and a backward
//! clause refuted, or `io` became `pure` (the commutation relation's
//! non-conflicting change, collaboration review §4). `compatible`: forward
//! proved, backward not decided. `signature`: the parameters, result, type
//! parameters or their bounds differ (by type identity, so a renamed type is the
//! same). Every refuted clause carries the solver's counterexample.
//!
//! **One program.** Both versions are encoded in one query: the old units
//! under fresh names (`old_u`), with every old definition and type whose
//! `id` the new version also has shared with it (references rewritten to
//! the new one, `refs.rs`), so an unchanged `spec fn` is the same function
//! on both sides, opaque or revealed alike, and an unchanged type the same
//! sort. When several new items have the `id`, only the one of the same
//! path is taken; a trait and its `impl` functions only under the same
//! path. The changed `impl` functions of a shared type become functions of
//! the old unit (`T__f`, with the `impl`'s type parameters before its
//! own). A compared definition always keeps its old copy, and anything
//! that refers to an unshared item is unshared too. The aligned
//! program must check and every old item must keep its `id` there; else
//! the compared definitions are `undecided` with the reason.
//!
//! **What the solver sees.** The spec fns each side's `#[uses]` reveals
//! (as the ordinary proofs see them), and every spec fn the two contracts
//! reach through revealed bodies whose `id` changed between the versions:
//! a contract that names a changed spec fn is compared through its
//! bodies, not its name. The pinned `rlimit`, no time limit (DESIGN.md
//! §8.2): the same input gives the same bytes.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::*;
use crate::check::FnSig;
use crate::diag::{Diag, Diags, json_str};
use crate::identity::{Ids, Key};
use crate::refs::{Rewrite, Site};
use crate::verify::{ClauseAnswer, RefineJob};

/// The warning a weakened contract gets.
pub const CODE: &str = "W0908";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Same,
    Refined,
    Compatible,
    Weakened,
    Undecided,
    Signature,
    Added,
    Removed,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Same => "same",
            Verdict::Refined => "refined",
            Verdict::Compatible => "compatible",
            Verdict::Weakened => "weakened",
            Verdict::Undecided => "undecided",
            Verdict::Signature => "signature",
            Verdict::Added => "added",
            Verdict::Removed => "removed",
        }
    }
}

/// The new clauses (or effect) against the old: `weaker` requires and
/// `stronger` ensures refine, `stronger` requires and `weaker` ensures
/// weaken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rel {
    Same,
    Weaker,
    Stronger,
    Incomparable,
    Undecided,
}

impl Rel {
    pub fn name(self) -> &'static str {
        match self {
            Rel::Same => "same",
            Rel::Weaker => "weaker",
            Rel::Stronger => "stronger",
            Rel::Incomparable => "incomparable",
            Rel::Undecided => "undecided",
        }
    }

    /// Effects that promise less: some effect is new.
    fn loses(self) -> bool {
        matches!(self, Rel::Weaker | Rel::Incomparable)
    }
}

/// A clause one version promises that the other does not, with the
/// version it is from (`new requires p(x)`, `old ensures q(x, r)`,
/// `effects pure`), and the counterexample, or why it was not decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clause {
    pub clause: String,
    pub detail: String,
    /// The spec fns the refuting query saw only by name (neither side's
    /// `#[uses]` reveals them and their `id` did not change): the model
    /// interprets them freely, as a caller's proof that names them may.
    pub opaque: Vec<String>,
}

/// One compared definition.
#[derive(Clone, Debug)]
pub struct Row {
    pub def: Option<String>,
    pub old: Option<String>,
    /// How the two were matched: `path`, `id` or `body`.
    pub matched: Option<&'static str>,
    pub verdict: Verdict,
    pub requires: Option<Rel>,
    pub ensures: Option<Rel>,
    pub effects: Option<Rel>,
    /// What the old contract promised that the new one does not (refuted
    /// forward clauses, a lost `pure`).
    pub lost: Vec<Clause>,
    /// What the new contract promises that the old one did not (refuted
    /// backward clauses).
    pub gained: Vec<Clause>,
    /// Clauses the solver did not decide.
    pub undecided: Vec<Clause>,
    pub why: Option<String>,
    /// A reader's comparison (`weaken_for_readers`): the reader's `uses`
    /// and the revealed spec fns the two contracts reach.
    pub reader: Option<(Vec<String>, Vec<String>)>,
}

impl Row {
    fn new(def: Option<&str>, old: Option<&str>, verdict: Verdict) -> Row {
        Row {
            def: def.map(String::from),
            old: old.map(String::from),
            matched: None,
            verdict,
            requires: None,
            ensures: None,
            effects: None,
            lost: Vec::new(),
            gained: Vec::new(),
            undecided: Vec::new(),
            why: None,
            reader: None,
        }
    }

    /// The row as one JSON object (every key present, `null` where it does
    /// not apply).
    pub fn json(&self) -> String {
        let opt = |s: &Option<String>| s.as_deref().map_or("null".into(), json_str);
        let rel = |r: Option<Rel>| r.map_or("null".into(), |r| json_str(r.name()));
        let list = |cs: &[Clause], refuted: bool| {
            let xs: Vec<String> = cs
                .iter()
                .map(|c| {
                    let opaque: Vec<String> = c.opaque.iter().map(|o| json_str(o)).collect();
                    if refuted {
                        format!(
                            "{{\"clause\":{},\"counterexample\":{},\"opaque\":[{}]}}",
                            json_str(&c.clause),
                            json_str(&c.detail),
                            opaque.join(",")
                        )
                    } else {
                        format!(
                            "{{\"clause\":{},\"why\":{}}}",
                            json_str(&c.clause),
                            json_str(&c.detail)
                        )
                    }
                })
                .collect();
            format!("[{}]", xs.join(","))
        };
        let strs = |xs: &[String]| {
            let xs: Vec<String> = xs.iter().map(|x| json_str(x)).collect();
            format!("[{}]", xs.join(","))
        };
        let reader = self.reader.as_ref().map_or(String::new(), |(u, r)| {
            format!(",\"uses\":{},\"revealed\":{}", strs(u), strs(r))
        });
        format!(
            "{{\"def\":{},\"old\":{},\"match\":{},\"verdict\":{},\"requires\":{},\"ensures\":{},\"effects\":{},\"lost\":{},\"gained\":{},\"undecided\":{},\"why\":{}{reader}}}",
            opt(&self.def),
            opt(&self.old),
            self.matched.map_or("null".into(), json_str),
            json_str(self.verdict.name()),
            rel(self.requires),
            rel(self.ensures),
            rel(self.effects),
            list(&self.lost, true),
            list(&self.gained, true),
            list(&self.undecided, false),
            opt(&self.why),
        )
    }
}

#[derive(Debug)]
pub struct WeakenOutput {
    /// One row per definition of either version, by path.
    pub rows: Vec<Row>,
    /// `W0908` for each weakened definition, at the new version (JSONL).
    pub diagnostics: String,
    /// Solver obligations run.
    pub queries: usize,
}

impl WeakenOutput {
    fn count(&self, v: Verdict) -> usize {
        self.rows.iter().filter(|r| r.verdict == v).count()
    }

    /// No contract got weaker and every comparison was decided.
    pub fn ok(&self) -> bool {
        self.count(Verdict::Weakened) == 0 && self.count(Verdict::Undecided) == 0
    }

    /// JSONL: the rows, the `W0908` diagnostics, then
    /// `{"summary":true,"defs","same","refined","compatible","weakened","undecided","signature","added","removed","queries"}`.
    pub fn report(&self) -> String {
        let mut out = String::new();
        for r in &self.rows {
            out.push_str(&r.json());
            out.push('\n');
        }
        out.push_str(&self.diagnostics);
        out.push_str(&format!(
            "{{\"summary\":true,\"defs\":{},\"same\":{},\"refined\":{},\"compatible\":{},\"weakened\":{},\"undecided\":{},\"signature\":{},\"added\":{},\"removed\":{},\"queries\":{}}}\n",
            self.rows.len(),
            self.count(Verdict::Same),
            self.count(Verdict::Refined),
            self.count(Verdict::Compatible),
            self.count(Verdict::Weakened),
            self.count(Verdict::Undecided),
            self.count(Verdict::Signature),
            self.count(Verdict::Added),
            self.count(Verdict::Removed),
            self.queries
        ));
        out
    }
}

/// A compared definition of one version.
struct Def<'p> {
    f: &'p FnDef,
    sig: &'p FnSig,
    id: String,
    /// The contract as a caller's proof sees it, by full paths: the
    /// qualified surface without its name and `#[uses]`.
    contract: String,
}

/// The executable functions and `proof fn`s of a checked program (free and
/// in `impl T` blocks; trait impl functions and default bodies refine their
/// trait's contract, which the gate proves, E0817), with their `id`s.
fn defs<'p>(p: &'p Program, t: &'p crate::verify::Tables, ids: &Ids) -> BTreeMap<String, Def<'p>> {
    crate::check::defs_of(p, &t.fns)
        .into_iter()
        .filter(|(path, _, f)| {
            f.kind != FnKind::Spec && !path.starts_with('<') && t.fns[path].trait_of.is_none()
        })
        .filter_map(|(path, unit, f)| {
            let id = ids.def(&path)?.id;
            let mut g = f.clone();
            g.name.name = String::new();
            let contract = crate::fmt::caller_text(&g, &unit, t);
            Some((
                path.clone(),
                Def {
                    f,
                    sig: &t.fns[&path],
                    id,
                    contract,
                },
            ))
        })
        .collect()
}

/// The identity of each definition in the program with every `requires`,
/// `ensures` and `#[uses]` removed: what a rename that also changes the
/// contract keeps. Empty when that program does not check.
fn body_ids(p: &Program) -> BTreeMap<String, String> {
    fn strip(m: &mut Mod) {
        let fns = m
            .fns
            .iter_mut()
            .chain(m.impls.iter_mut().flat_map(|i| &mut i.fns))
            .chain(m.trait_impls.iter_mut().flat_map(|i| &mut i.fns))
            .chain(
                m.traits
                    .iter_mut()
                    .flat_map(|t| t.fns.iter_mut().map(|tf| &mut tf.f)),
            );
        for f in fns {
            f.requires.clear();
            f.ensures.clear();
            f.attrs.retain(|a| a.name.name != "uses");
        }
        m.mods.iter_mut().for_each(strip);
    }
    let mut q = p.clone();
    q.mods.iter_mut().for_each(strip);
    let mut d = Diags::default();
    let (q, t) = crate::check::check_resolved(q, &mut d);
    if d.has_errors() {
        return BTreeMap::new();
    }
    let ids = Ids::new(&q, &t);
    crate::check::defs_of(&q, &t.fns)
        .into_iter()
        .filter_map(|(path, _, _)| Some((path.clone(), ids.def(&path)?.id)))
        .collect()
}

/// The program as the comparison identifies its items. A trait's identity
/// holds its `impl`s and a type's the `impl`s for it (ADR-0059 §1), and most
/// of that is no part of a contract: the executable functions of an `impl` and
/// the default bodies go (no specification names a method's result,
/// ADR-0177), and so do the `impl`s `gone` tells. A type or trait in `both`
/// versions at one path holds the path: it is that one in the other version,
/// not one declared alike. `back`: an aligned program's old units.
fn view(
    p: &Program,
    both: &BTreeSet<String>,
    back: &BTreeMap<&String, &String>,
    gone: &dyn Fn(&str, &TraitImpl) -> bool,
) -> Program {
    fn walk(
        m: &mut Mod,
        prefix: &str,
        was: &str,
        both: &BTreeSet<String>,
        gone: &dyn Fn(&str, &TraitImpl) -> bool,
    ) {
        let mp = format!("{prefix}{}", m.name.name);
        let mark = |attrs: &mut Vec<Attr>, name: &Ident| {
            let path = format!("{was}::{}", name.name);
            if both.contains(&path) {
                attrs.push(Attr {
                    name: Ident {
                        name: "path".into(),
                        span: name.span,
                    },
                    args: vec![AttrArg::Str(path, name.span)],
                    span: name.span,
                });
            }
        };
        m.types.iter_mut().for_each(|t| mark(&mut t.attrs, &t.name));
        for t in &mut m.traits {
            mark(&mut t.attrs, &t.name);
            for f in t.fns.iter_mut().filter(|f| f.f.kind != FnKind::Spec) {
                f.has_body = false;
            }
        }
        m.trait_impls.retain(|i| !gone(&mp, i));
        for i in &mut m.trait_impls {
            i.fns.retain(|f| f.kind == FnKind::Spec);
        }
        for s in &mut m.mods {
            let was = format!("{was}::{}", s.name.name);
            walk(s, &format!("{mp}::"), &was, both, gone);
        }
    }
    let mut p = p.clone();
    for m in &mut p.mods {
        let was = back.get(&m.name.name).map_or(&m.name.name, |u| *u).clone();
        walk(m, "", &was, both, gone);
    }
    p
}

/// The types and traits of a version, but the made ones.
fn declared(f: &crate::Frontend) -> BTreeSet<String> {
    let mut out = crate::workspace::trait_paths(&f.program);
    out.extend(f.tables.adts.keys().cloned());
    out.retain(|p| !p.contains('$'));
    out
}

/// Which trait an `impl` block of `unit` is of and for which type, up to
/// names.
fn impl_key(unit: &str, i: &TraitImpl, ids: &Ids) -> String {
    let segs: Vec<&str> = i.trait_path.iter().map(|s| s.name.as_str()).collect();
    let tr = match segs.as_slice() {
        [one] => format!("{unit}::{one}"),
        more => more.join("::"),
    };
    let tr = ids.get(&Key::Trait(tr.clone())).map_or(tr, |h| h.id);
    format!("{tr} for {}", ty_key(&i.self_ty.kind, ids, &[], unit))
}

/// A type with named types by identity and type parameters by position:
/// equal for two versions exactly when the type is the same up to names. A
/// name alone is one of `unit`.
fn ty_key(t: &TypeKind, ids: &Ids, tparams: &[String], unit: &str) -> String {
    let k = |x: &Type| ty_key(&x.kind, ids, tparams, unit);
    match t {
        TypeKind::Named { path, args } => {
            let full = path.join("::");
            let own = format!("{unit}::{full}");
            let id = |p: &String| Some(ids.get(&Key::Type(p.clone()))?.id);
            let head = id(&full).or_else(|| id(&own)).unwrap_or(full);
            let a: Vec<String> = args.iter().map(k).collect();
            format!("{head}<{}>", a.join(", "))
        }
        TypeKind::Param(n) => match tparams.iter().position(|p| p == n) {
            Some(i) => format!("'{i}"),
            None => format!("'{n}"),
        },
        TypeKind::Array(e, n) => format!("[{}; {n}]", k(e)),
        TypeKind::Slice(e) => format!("[{}]", k(e)),
        TypeKind::Vec(e) => format!("Vec<{}>", k(e)),
        TypeKind::Box(e) => format!("Box<{}>", k(e)),
        TypeKind::Ref { mutable, inner } => {
            format!("&{}{}", if *mutable { "mut " } else { "" }, k(inner))
        }
        t => crate::check::ty_str(t),
    }
}

/// A type parameter's bounds in name order, with the trait made for an
/// `Fn(A) -> R` bound written as that bound: its name holds the place of its
/// function among the generic ones, which another function changes.
fn bounds_text(
    bounds: impl Iterator<Item = String>,
    t: &crate::verify::Tables,
    ty: &dyn Fn(&TypeKind) -> String,
) -> String {
    let mut out: Vec<String> = bounds
        .map(|b| match t.fns.get(&format!("{b}::call")) {
            Some(s) if b.contains("::__fn$") => {
                let a: Vec<String> = s.params[1..].iter().map(ty).collect();
                let kind = match &s.params[0] {
                    TypeKind::Ref { mutable: true, .. } => "FnMut",
                    TypeKind::Ref { .. } => "Fn",
                    _ => "FnOnce",
                };
                format!("{kind}({}) -> {}", a.join(", "), ty(&s.ret))
            }
            _ => b,
        })
        .collect();
    out.sort();
    out.join(" + ")
}

/// How the signatures differ (parameters, result, type parameters), if
/// they do.
fn signature_change(
    (o, io, ot): (&Def, &Ids, &crate::verify::Tables),
    (n, inw, nt): (&Def, &Ids, &crate::verify::Tables),
) -> Option<String> {
    let names = |s: &FnSig| {
        s.generics
            .iter()
            .map(|g| g.name.clone())
            .collect::<Vec<_>>()
    };
    let (go, gn) = (names(o.sig), names(n.sig));
    if go.len() != gn.len() {
        return Some(format!("type parameters: {} -> {}", go.len(), gn.len()));
    }
    for (k, (a, b)) in o.sig.generics.iter().zip(&n.sig.generics).enumerate() {
        // A trait the new version has only under another name is that one.
        let renamed = |x: &String| {
            let id = io.get(&Key::Trait(x.clone()))?.id;
            let is = |y: &&String| {
                inw.get(&Key::Trait((*y).clone()))
                    .is_some_and(|h| h.id == id)
            };
            let gone = !x.contains("::__fn$") && inw.get(&Key::Trait(x.clone())).is_none();
            b.bounds.iter().find(|y| gone && is(y)).cloned()
        };
        let was = a.bounds.iter().map(|x| renamed(x).unwrap_or(x.clone()));
        let key = |t: &TypeKind| ty_key(t, io, &[], "");
        let was = bounds_text(was, ot, &key);
        let now = bounds_text(b.bounds.iter().cloned(), nt, &|t| ty_key(t, inw, &[], ""));
        if was != now {
            let show = |g: &crate::check::TParam, t| {
                let b = bounds_text(g.bounds.iter().cloned(), t, &crate::check::ty_str);
                format!("`{}{}{b}`", g.name, if b.is_empty() { "" } else { ": " })
            };
            let (a, b) = (show(a, ot), show(b, nt));
            return Some(format!("type parameter {}: {a} -> {b}", k + 1));
        }
    }
    if o.sig.params.len() != n.sig.params.len() {
        return Some(format!(
            "parameters: {} -> {}",
            o.sig.params.len(),
            n.sig.params.len()
        ));
    }
    let change = |a: &TypeKind, b: &TypeKind| {
        let (a, b) = (crate::check::ty_str(a), crate::check::ty_str(b));
        if a == b {
            return format!("the declaration of `{a}` changed");
        }
        format!("`{a}` -> `{b}`")
    };
    for (k, (a, b)) in o.sig.params.iter().zip(&n.sig.params).enumerate() {
        if ty_key(a, io, &go, "") != ty_key(b, inw, &gn, "") {
            return Some(format!("parameter {}: {}", k + 1, change(a, b)));
        }
    }
    if ty_key(&o.sig.ret, io, &go, "") != ty_key(&n.sig.ret, inw, &gn, "") {
        return Some(format!("result: {}", change(&o.sig.ret, &n.sig.ret)));
    }
    None
}

/// The effects of the new version against the old (ADR-0030 §1, sets
/// ordered by inclusion): more effects promise less.
fn effects_rel(o: &FnSig, n: &FnSig) -> Rel {
    match (o.effect, n.effect) {
        (a, b) if a == b => Rel::Same,
        (a, b) if b.contains(a) => Rel::Weaker,
        (a, b) if a.contains(b) => Rel::Stronger,
        _ => Rel::Incomparable,
    }
}

/// Matches the definitions of the two versions: (old, new, how).
fn match_defs(
    od: &BTreeMap<String, Def>,
    nd: &BTreeMap<String, Def>,
    ob: &BTreeMap<String, String>,
    nb: &BTreeMap<String, String>,
) -> Vec<(Option<String>, Option<String>, Option<&'static str>)> {
    let mut out = Vec::new();
    let mut old_left: BTreeSet<&String> = od.keys().collect();
    let mut new_left: BTreeSet<&String> = BTreeSet::new();
    for (p, n) in nd {
        match od.get(p) {
            Some(o) if o.f.kind == n.f.kind => {
                old_left.remove(p);
                out.push((Some(p.clone()), Some(p.clone()), Some("path")));
            }
            _ => {
                new_left.insert(p);
            }
        }
    }
    // Then by a hash unique on both sides.
    let mut by = |how: &'static str,
                  oh: &dyn Fn(&String) -> Option<String>,
                  nh: &dyn Fn(&String) -> Option<String>| {
        let group = |left: &BTreeSet<&String>, h: &dyn Fn(&String) -> Option<String>| {
            let mut g: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for p in left {
                if let Some(x) = h(p) {
                    g.entry(x).or_default().push((*p).clone());
                }
            }
            g
        };
        let (go, gn) = (group(&old_left, oh), group(&new_left, nh));
        for (h, os) in &go {
            if let (Some(ns), [o]) = (gn.get(h), os.as_slice())
                && let [n] = ns.as_slice()
                && od[o].f.kind == nd[n].f.kind
            {
                old_left.remove(o);
                new_left.remove(n);
                out.push((Some(o.clone()), Some(n.clone()), Some(how)));
            }
        }
    };
    by("id", &|p| Some(od[p].id.clone()), &|p| {
        Some(nd[p].id.clone())
    });
    by("body", &|p| ob.get(p).cloned(), &|p| nb.get(p).cloned());
    out.extend(old_left.into_iter().map(|p| (Some(p.clone()), None, None)));
    out.extend(new_left.into_iter().map(|p| (None, Some(p.clone()), None)));
    out
}

/// The definition a path written at `site` in `unit` names, as the
/// checker resolves it (`verify::resolve_in`, `check::uses_target`): its
/// full path and how many segments name it (a variant's type leaves the
/// variant after it).
fn resolve(
    t: &crate::verify::Tables,
    traits: &BTreeSet<String>,
    segs: &[String],
    site: Site,
    unit: &[String],
    tparams: &[String],
) -> Option<(String, usize)> {
    let first = segs.first()?;
    if tparams.contains(first) || first == "Self" {
        return None;
    }
    let n = segs.len();
    let u = unit.join("::");
    let local = |k: usize| format!("{u}::{}", segs[..k].join("::"));
    let abs = |k: usize| segs[..k].join("::");
    let is_fn = |p: &str| t.fns.get(p).is_some_and(|s| !s.builtin);
    let is_ty = |p: &str| t.adts.contains_key(p);
    match site {
        Site::Type | Site::Struct => {
            let p = if n == 1 { local(1) } else { abs(n) };
            is_ty(&p).then_some((p, n))
        }
        Site::Bound => {
            let p = if n == 1 { local(1) } else { abs(n) };
            traits.contains(&p).then_some((p, n))
        }
        Site::Call | Site::Variant => {
            if n == 1 {
                return (site == Site::Call && is_fn(&local(1))).then(|| (local(1), 1));
            }
            if n == 2 && (is_ty(&local(1)) || traits.contains(&local(1))) {
                if is_fn(&local(2)) {
                    return Some((local(2), 2));
                }
                return is_ty(&local(1)).then(|| (local(1), 1));
            }
            if is_fn(&abs(n)) {
                return Some((abs(n), n));
            }
            // A `const` of `consts_back` goes with its unit.
            if segs[n - 1].starts_with("C$") {
                return Some((abs(n), n));
            }
            is_ty(&abs(n - 1)).then(|| (abs(n - 1), n - 1))
        }
    }
}

/// The old program's references, rewritten to the aligned program's paths.
struct Align<'a> {
    t: &'a crate::verify::Tables,
    traits: &'a BTreeSet<String>,
    to: &'a dyn Fn(&str) -> String,
}

impl Rewrite for Align<'_> {
    fn path(&mut self, segs: &mut Vec<String>, site: Site, unit: &[String], tparams: &[String]) {
        // `#[uses(<T as Tr>::f)]`: the type and the trait.
        let whole = segs.join("::");
        if let Some((ty, rest)) = whole.strip_prefix('<').and_then(|s| s.split_once(" as "))
            && let Some((tr, f)) = rest.rsplit_once(">::")
        {
            let mut to = |p: &str, site| {
                let mut s: Vec<String> = p.split("::").map(String::from).collect();
                self.path(&mut s, site, unit, tparams);
                s.join("::")
            };
            let (ty, tr) = (to(ty, Site::Type), to(tr, Site::Bound));
            *segs = vec![format!("<{ty} as {tr}>::{f}")];
        } else if let Some((e, k)) = resolve(self.t, self.traits, segs, site, unit, tparams) {
            let mut out: Vec<String> = (self.to)(&e).split("::").map(String::from).collect();
            out.extend(segs[k..].iter().cloned());
            *segs = out;
        }
    }
}

/// The two versions as one program.
struct Aligned {
    files: Vec<(String, String)>,
    /// Each compared old definition's path there.
    at: BTreeMap<String, String>,
    /// The private names of the old units (old -> aligned).
    units: BTreeMap<String, String>,
    /// The changed `impl` functions of shared types, by old path: where
    /// they are (functions of the old unit).
    moved: BTreeMap<String, String>,
    /// Every old function's path there (a reader's reveal set, ADR-0065 §3).
    paths: BTreeMap<String, String>,
}

/// Which old items the aligned program shares with the new version: old
/// path -> new path (see the module comment).
fn shared(
    ot: &crate::verify::Tables,
    io: &Ids,
    inw: &Ids,
    nt: &crate::verify::Tables,
    compared: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    // A trait, its `impl` functions and its default bodies are named by
    // the trait's path (`<T as Tr>::m`, `Tr::m`): shared only under the same
    // path.
    let in_trait = |k: &Key, t: &crate::verify::Tables| match k {
        Key::Def(p) => p.starts_with('<') || t.fns.get(p).is_some_and(|s| s.trait_of.is_some()),
        Key::Type(_) => false,
        Key::Trait(_) => true,
    };
    let item = |k: &Key, t: &crate::verify::Tables| match k {
        Key::Def(p) => t.fns.contains_key(p),
        _ => true,
    };
    let kind = |k: &Key| match k {
        Key::Def(_) => 0u8,
        Key::Type(_) => 1,
        Key::Trait(_) => 2,
    };
    // New items by identity. Two declarations can have one `id` (two
    // structs of the same fields and no trait `impl`s): an old item is
    // shared with the new item of its own path and `id`, else with the one
    // new item of its `id`, else not at all.
    let mut by_id: BTreeMap<(u8, String), Vec<String>> = BTreeMap::new();
    for k in inw.keys().filter(|k| item(k, nt)) {
        if let Some(h) = inw.get(k) {
            by_id
                .entry((kind(k), h.id))
                .or_default()
                .push(k.path().to_string());
        }
    }
    let mut share: BTreeMap<String, String> = BTreeMap::new();
    let mut keys: BTreeMap<String, Key> = BTreeMap::new();
    for k in io.keys().filter(|k| item(k, ot)) {
        let Some(h) = io.get(k) else { continue };
        let Some(ns) = by_id.get(&(kind(k), h.id)) else {
            continue;
        };
        let np = if ns.iter().any(|n| n == k.path()) {
            k.path().to_string()
        } else if let [n] = ns.as_slice()
            && !in_trait(k, ot)
        {
            n.clone()
        } else {
            continue;
        };
        share.insert(k.path().to_string(), np);
        keys.insert(k.path().to_string(), k.clone());
    }
    // A compared definition keeps its old copy even when a new definition
    // has its `id`: the backward comparison is made on that copy.
    for c in compared {
        share.remove(c);
    }
    // The `impl T` functions of each old type, and whether their block
    // has type parameters.
    let impl_fns: Vec<(String, String)> = ot
        .fns
        .iter()
        .filter(|(p, s)| s.in_impl && !p.starts_with('<') && !s.builtin)
        .filter_map(|(p, _)| Some((p.rsplit_once("::")?.0.to_string(), p.clone())))
        .collect();
    loop {
        let before = share.len();
        // An `impl` function goes with its type, into the shared type's
        // `impl`. A changed one of a shared type becomes a function of the
        // old unit (`align`).
        for (ty, f) in &impl_fns {
            let ok = match (share.get(ty), share.get(f)) {
                (Some(nt), Some(nf)) => nf.rsplit_once("::").is_some_and(|(h, _)| h == nt),
                _ => false,
            };
            if !ok {
                share.remove(f);
            }
        }
        // Nothing that refers to an unshared item.
        let gone: Vec<String> = share
            .keys()
            .filter(|p| {
                io.refs(&keys[*p])
                    .iter()
                    .any(|r| !share.contains_key(r.path()))
            })
            .cloned()
            .collect();
        for p in gone {
            share.remove(&p);
        }
        if share.len() == before {
            break;
        }
    }
    share
}

/// Builds the aligned program (see the module comment).
fn align(
    old: &crate::Frontend,
    io: &Ids,
    new_files: &[(String, String)],
    new: &crate::Frontend,
    inw: &Ids,
    compared: &BTreeSet<String>,
) -> Aligned {
    let share = shared(&old.tables, io, inw, &new.tables, compared);
    let taken: BTreeSet<String> = old
        .program
        .mods
        .iter()
        .chain(&new.program.mods)
        .map(|m| m.name.name.clone())
        .collect();
    let mut units: BTreeMap<String, String> = BTreeMap::new();
    for m in &old.program.mods {
        let mut pu = format!("old_{}", m.name.name);
        while taken.contains(&pu) || units.values().any(|v| v == &pu) {
            pu = format!("old_{pu}");
        }
        units.insert(m.name.name.clone(), pu);
    }
    let private = |p: &str| match p.split_once("::") {
        Some((u, rest)) => format!("{}::{rest}", units.get(u).map_or(u, String::as_str)),
        None => p.to_string(),
    };
    let traits = crate::workspace::trait_paths(&old.program);
    let mut prog = old.program.clone();
    // Method calls are written as the calls by path they resolved to
    // (ADR-0051): an `impl` function below may become a function of its
    // unit, which no method call reaches.
    crate::ast::exprs_mut(&mut prog, &mut |e| {
        match &mut e.kind {
            ExprKind::Call { method, .. } => *method = None,
            // `k` of a closure is a field of its struct, printed `k`: as
            // `self$.k` it is read back as one (`frontend_aligned`).
            ExprKind::Var(v) if v.span.file == crate::source::CAPTURE => v.name.push('$'),
            _ => {}
        }
    });
    // Drops the shared items (and `main`, which the new version has). The
    // changed `impl` functions of a shared type become functions of their
    // unit, `T__f` (`conv`: old path -> that path), with `Self` written `T`
    // and the receiver `self` renamed.
    fn prune(
        m: &mut Mod,
        prefix: &str,
        share: &BTreeMap<String, String>,
        conv: &mut BTreeMap<String, String>,
    ) {
        let mp = format!("{prefix}{}", m.name.name);
        m.fns.retain(|f| {
            !share.contains_key(&format!("{mp}::{}", f.name.name))
                && !(f.kind == FnKind::Exec && f.name.name == "main")
        });
        m.types
            .retain(|t| !share.contains_key(&format!("{mp}::{}", t.name.name)));
        // A shared trait goes with its `impl`s (they are part of its `id`).
        m.traits
            .retain(|t| !share.contains_key(&format!("{mp}::{}", t.name.name)));
        m.trait_impls.retain(|i| {
            let names: Vec<&str> = i.trait_path.iter().map(|s| s.name.as_str()).collect();
            let tr = match names.as_slice() {
                [one] => format!("{mp}::{one}"),
                more => more.join("::"),
            };
            !share.contains_key(&tr)
        });
        let unit: Vec<String> = mp.split("::").map(String::from).collect();
        let mut kept = Vec::new();
        for mut i in std::mem::take(&mut m.impls) {
            let ty = i.ty.name.clone();
            if !share.contains_key(&format!("{mp}::{ty}")) {
                kept.push(i);
                continue;
            }
            for mut f in std::mem::take(&mut i.fns) {
                let path = format!("{mp}::{ty}::{}", f.name.name);
                if share.contains_key(&path) {
                    continue;
                }
                let taken = |n: &str| {
                    m.fns.iter().any(|g| g.name.name == n)
                        || m.types.iter().any(|t| t.name.name == n)
                };
                let mut name = format!("{ty}__{}", f.name.name);
                while taken(&name) {
                    name.push('_');
                }
                let mut vars = Vars(BTreeSet::new());
                crate::refs::walk_fn(&mut f, &unit, &mut vars);
                let mut this = "this".to_string();
                while vars.0.contains(&this) || f.params.iter().any(|p| p.name.name == this) {
                    this.push('_');
                }
                for p in f.params.iter_mut().filter(|p| p.name.name == "self") {
                    p.name.name = this.clone();
                }
                crate::refs::walk_fn(
                    &mut f,
                    &unit,
                    &mut ImplToFree {
                        ty: &ty,
                        this: &this,
                    },
                );
                // In a signature's order: the `impl`'s, then its own.
                f.generics.splice(0..0, i.generics.iter().cloned());
                f.name.name = name.clone();
                conv.insert(path, format!("{mp}::{name}"));
                m.fns.push(f);
            }
        }
        m.impls = kept;
        for s in &mut m.mods {
            prune(s, &format!("{mp}::"), share, conv);
        }
    }
    let mut conv = BTreeMap::new();
    for m in &mut prog.mods {
        prune(m, "", &share, &mut conv);
    }
    // A method of a shared trait keeps its path (traits are shared only
    // under their own path).
    let to = |p: &str| match conv.get(p) {
        Some(c) => private(c),
        None => match share.get(p) {
            Some(n) => n.clone(),
            None if p
                .rsplit_once("::")
                .is_some_and(|(tr, _)| share.contains_key(tr) && traits.contains(tr)) =>
            {
                p.to_string()
            }
            None => private(p),
        },
    };
    let mut a = Align {
        t: &old.tables,
        traits: &traits,
        to: &to,
    };
    consts_back(&mut prog, &old.tables);
    crate::refs::walk(&mut prog, &mut a);
    for m in &mut prog.mods {
        m.name.name = units[&m.name.name].clone();
    }
    // `T::<A>::f::<B>` of a function made free is `T__f::<A, B>`.
    let free: BTreeSet<String> = conv.values().map(|c| private(c)).collect();
    crate::ast::exprs_mut(&mut prog, &mut |e| {
        if matches!(&e.kind, ExprKind::Call { path, .. } if free.contains(&crate::fmt::path_str(path)))
        {
            flat_targs(e);
        }
    });
    let mut files = new_files.to_vec();
    for (unit, text) in crate::fmt::format_units(&prog) {
        files.push((format!("<old>/{unit}.bmb"), text));
    }
    let at = compared.iter().map(|p| (p.clone(), to(p))).collect();
    let moved = conv.iter().map(|(p, c)| (p.clone(), private(c))).collect();
    let paths = old
        .tables
        .fns
        .iter()
        .filter(|(_, s)| !s.builtin)
        .map(|(p, _)| (p.clone(), to(p)))
        .collect();
    Aligned {
        files,
        at,
        units,
        moved,
        paths,
    }
}

/// Writes each value of a `const` as a `const` again, of its own at each
/// reference (`C$K`, in the first unit): the checked program holds values
/// there, and a value printed alone has lost the `const`'s type, which is
/// part of the identity of what reads it. The old items go, and lengths
/// are numbers.
fn consts_back(p: &mut Program, t: &crate::verify::Tables) {
    fn clear(m: &mut Mod) {
        m.consts.clear();
        m.lens.clear();
        m.mods.iter_mut().for_each(clear);
    }
    p.mods.iter_mut().for_each(clear);
    let Some(unit) = p.mods.first().map(|m| m.name.name.clone()) else {
        return;
    };
    let mut made: Vec<ConstDef> = Vec::new();
    crate::ast::exprs_mut(p, &mut |e| {
        let span = e.span;
        let Some(ty) = t.const_types.get(&(span.file, span.lo, span.hi)) else {
            return;
        };
        let id = |name: String| Ident { name, span };
        let name = id(format!("C${}", made.len()));
        let kind = ExprKind::Path(vec![id(unit.clone()), name.clone()]);
        made.push(ConstDef {
            attrs: Vec::new(),
            name,
            ty: Type {
                kind: ty.clone(),
                span,
            },
            value: Expr {
                kind: std::mem::replace(&mut e.kind, kind),
                span,
            },
            span,
        });
    });
    p.mods[0].consts = made;
}

/// References to the traits of the map (and to their methods), as to what
/// it gives.
struct OneTrait<'a>(&'a BTreeMap<&'a String, &'a String>);

impl Rewrite for OneTrait<'_> {
    fn path(&mut self, segs: &mut Vec<String>, _: Site, _: &[String], _: &[String]) {
        for k in [segs.len(), segs.len() - 1] {
            if let Some(t) = self.0.get(&segs[..k].join("::")) {
                segs.splice(..k, t.split("::").map(String::from));
                return;
            }
        }
    }
}

/// The variables a function reads.
struct Vars(BTreeSet<String>);

impl Rewrite for Vars {
    fn path(&mut self, _: &mut Vec<String>, _: Site, _: &[String], _: &[String]) {}
    fn var(&mut self, name: &mut String) {
        self.0.insert(name.clone());
    }
}

/// An `impl T` function made a function of `T`'s unit: `Self` is `T`, the
/// receiver `self` is `this`.
struct ImplToFree<'a> {
    ty: &'a str,
    this: &'a str,
}

impl Rewrite for ImplToFree<'_> {
    fn path(&mut self, segs: &mut Vec<String>, _: Site, _: &[String], _: &[String]) {
        if segs.first().is_some_and(|s| s == "Self") {
            segs[0] = self.ty.to_string();
        }
    }
    fn var(&mut self, name: &mut String) {
        if name == "self" {
            *name = self.this.to_string();
        }
    }
}

/// Every old item the aligned program holds keeps its `id` there (the
/// alignment changed no meaning), or the first that does not.
fn audit(old: &Ids, aligned: &Ids, al: &Aligned) -> Result<(), String> {
    for k in old.keys() {
        let p = k.path();
        if p.starts_with('<') {
            continue;
        }
        let Some((u, rest)) = p.split_once("::") else {
            continue;
        };
        let q = match al.moved.get(p) {
            Some(m) => m.clone(),
            None => format!("{}::{rest}", al.units[u]),
        };
        let ak = match k {
            Key::Def(_) => Key::Def(q),
            Key::Type(_) => Key::Type(q),
            Key::Trait(_) => Key::Trait(q),
        };
        let Some(a) = aligned.get(&ak) else {
            continue; // shared with the new version, or `main`
        };
        if old.get(k).map(|h| h.id) != Some(a.id) {
            return Err(format!(
                "aligning the versions changed the meaning of `{p}`"
            ));
        }
    }
    Ok(())
}

/// The function at `path` in `p` (free or in an `impl T` block).
fn def_mut<'p>(p: &'p mut Program, path: &str) -> Option<&'p mut FnDef> {
    fn walk<'p>(m: &'p mut Mod, prefix: &str, path: &str) -> Option<&'p mut FnDef> {
        let mp = format!("{prefix}{}", m.name.name);
        let rest = path.strip_prefix(&format!("{mp}::"))?;
        if let Some(i) = m.fns.iter().position(|f| f.name.name == rest) {
            return Some(&mut m.fns[i]);
        }
        if let Some((ty, name)) = rest.split_once("::")
            && let Some(i) = m.impls.iter().position(|i| i.ty.name == ty)
            && let Some(k) = m.impls[i].fns.iter().position(|f| f.name.name == name)
        {
            return Some(&mut m.impls[i].fns[k]);
        }
        let sub = format!("{mp}::");
        m.mods.iter_mut().find_map(|s| walk(s, &sub, path))
    }
    p.mods.iter_mut().find_map(|m| walk(m, "", path))
}

/// The spec fns a comparison reveals: both sides' `#[uses]`, and every spec
/// fn the two surfaces reach through revealed bodies whose identity changed
/// between the versions.
fn reveal(
    ids: &Ids,
    t: &crate::verify::Tables,
    p: &Program,
    sides: [&str; 2],
    changed: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for path in sides {
        for (q, unit, f) in crate::check::defs_of(p, &t.fns) {
            if q == path {
                out.extend(crate::verify::context_of(&q, f, &unit, t));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut work: Vec<Key> = sides
        .iter()
        .flat_map(|s| ids.surface_refs(&Key::Def(s.to_string())))
        .collect();
    work.extend(out.iter().map(|s| Key::Def(s.clone())));
    while let Some(k) = work.pop() {
        let Key::Def(s) = &k else { continue };
        if !seen.insert(s.clone()) || t.fns.get(s).is_none_or(|g| g.kind != FnKind::Spec) {
            continue;
        }
        if changed(s) {
            out.insert(s.clone());
        }
        if out.contains(s) {
            work.extend(ids.surface_refs(&k));
        }
    }
    out.into_iter().collect()
}

/// The answers to one side's clauses, by clause position. A clause the
/// comparison made no obligation for holds trivially (`Enc::refines` makes
/// none when there is nothing to imply); a comparison that did not run
/// decides nothing.
fn answers(
    results: Option<&Vec<(crate::source::Span, ClauseAnswer)>>,
    clauses: &[Expr],
) -> Vec<ClauseAnswer> {
    let Some(r) = results else {
        return vec![ClauseAnswer::Undecided("not compared".into()); clauses.len().max(1)];
    };
    clauses
        .iter()
        .map(|c| {
            r.iter()
                .find(|(s, _)| *s == c.span)
                .map_or(ClauseAnswer::Proved, |(_, a)| a.clone())
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    Proved,
    Refuted,
    Undecided,
}

fn dir(xs: &[ClauseAnswer]) -> Dir {
    if xs.iter().any(|a| matches!(a, ClauseAnswer::Refuted { .. })) {
        Dir::Refuted
    } else if xs.iter().any(|a| matches!(a, ClauseAnswer::Undecided(_))) {
        Dir::Undecided
    } else {
        Dir::Proved
    }
}

/// The relation of the new clauses to the old from the two directions:
/// `fwd` (the old side implies the new clauses) and `back`. For
/// `requires`, a refuted forward direction is a stronger precondition; for
/// `ensures`, a weaker postcondition.
fn relation(fwd: Dir, back: Dir, requires: bool) -> Rel {
    let (f_fails, b_fails) = match (fwd, back) {
        (Dir::Undecided, _) | (_, Dir::Undecided) => return Rel::Undecided,
        (f, b) => (f == Dir::Refuted, b == Dir::Refuted),
    };
    match (f_fails, b_fails, requires) {
        (false, false, _) => Rel::Same,
        (true, true, _) => Rel::Incomparable,
        (true, false, true) | (false, true, false) => Rel::Stronger,
        (false, true, true) | (true, false, false) => Rel::Weaker,
    }
}

/// The verdict of a comparison the solver could not make: `weakened`
/// still when the effect alone weakens the contract.
fn undecided(r: &Row) -> Verdict {
    if r.effects.is_some_and(Rel::loses) {
        Verdict::Weakened
    } else {
        Verdict::Undecided
    }
}

/// A proof that reads a definition's contract (ADR-0065 §3): the definition (its path in the new version, or the old path of
/// a removed one) and the spec fns the reading proof's `#[uses]` reveals
/// (full paths).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reader {
    pub def: String,
    pub uses: Vec<String>,
}

/// The readers of `bmb weaken --readers FILE`: one JSON object per line,
/// `{"def":"u::f","uses":["u::p",..]}`.
pub fn parse_readers(text: &str) -> Result<Vec<Reader>, String> {
    let mut out = Vec::new();
    for (k, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = |what: &str| format!("readers line {}: {what}", k + 1);
        let v = crate::json::parse(line).map_err(|e| bad(&e))?;
        let def = v
            .get("def")
            .and_then(|d| d.as_str())
            .ok_or_else(|| bad("no string `def`"))?;
        let uses = match v.get("uses") {
            Some(crate::json::Value::Array(xs)) => xs
                .iter()
                .map(|x| x.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| bad("`uses` holds a non-string"))?,
            None => Vec::new(),
            Some(_) => return Err(bad("`uses` is not an array")),
        };
        out.push(Reader {
            def: def.to_string(),
            uses,
        });
    }
    Ok(out)
}

/// Compares the contracts of two versions of a program (see the module
/// comment). `Err` carries the diagnostics when a version does not check.
pub fn weaken_sources(
    old: &[(String, String)],
    new: &[(String, String)],
) -> Result<WeakenOutput, String> {
    compare(old, new, None)
}

/// The reader's comparison (`bmb weaken --readers`, ADR-0065 §3): one row
/// per reader, in order, comparing the reader's definition with the spec
/// fns that reader reveals and no others. A spec fn the reader does not
/// reveal is seen by name only, as the reader's proof sees it, so a
/// refinement that holds only through the definition's own `#[uses]` is not
/// one for that reader. Only the forward direction is asked (what a reader
/// needs), so a proved comparison is `compatible` (or `same` by identity).
/// Each row carries the reader's `uses` and `revealed`: the revealed spec
/// fns the two contracts reach (through revealed bodies), whose bodies the
/// answer depends on. No W0908 lines.
pub fn weaken_for_readers(
    old: &[(String, String)],
    new: &[(String, String)],
    readers: &[Reader],
) -> Result<WeakenOutput, String> {
    compare(old, new, Some(readers))
}

/// A comparison that needs the solver: the row, the two paths, and the
/// reader's reveal set (`None`: both versions' `#[uses]` and the changed
/// spec fns, `reveal`).
struct Ask {
    k: usize,
    o: String,
    n: String,
    uses: Option<Vec<String>>,
}

/// The revealed spec fns of `list` that the two surfaces reach through
/// revealed bodies.
fn reached(
    ids: &Ids,
    t: &crate::verify::Tables,
    sides: [&str; 2],
    list: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut work: Vec<Key> = sides
        .iter()
        .flat_map(|s| ids.surface_refs(&Key::Def(s.to_string())))
        .collect();
    while let Some(k) = work.pop() {
        let Key::Def(s) = &k else { continue };
        if !seen.insert(s.clone()) || t.fns.get(s).is_none_or(|g| g.kind != FnKind::Spec) {
            continue;
        }
        if list.contains(s) {
            out.insert(s.clone());
            work.extend(ids.surface_refs(&k));
        }
    }
    out
}

fn compare(
    old: &[(String, String)],
    new: &[(String, String)],
    readers: Option<&[Reader]>,
) -> Result<WeakenOutput, String> {
    let fo = crate::frontend(old);
    if fo.diags.has_errors() {
        return Err(fo.diags.to_jsonl(&fo.sm));
    }
    let fnw = crate::frontend(new);
    if fnw.diags.has_errors() {
        return Err(fnw.diags.to_jsonl(&fnw.sm));
    }
    // The items as they are declared, for the signatures; then with the
    // `impl`s a contract can depend on, for the rest. An `impl` only the new
    // version has changes nothing the old one says.
    let both: BTreeSet<String> = &declared(&fo) & &declared(&fnw);
    let same_units = BTreeMap::new();
    let bare = |p: &Program| view(p, &both, &same_units, &|_, _| true);
    let (po, pn) = (bare(&fo.program), bare(&fnw.program));
    let (od_ids, nd_ids) = (Ids::new(&po, &fo.tables), Ids::new(&pn, &fnw.tables));
    let impls = std::cell::RefCell::new(BTreeSet::new());
    let vo = view(&fo.program, &both, &same_units, &|u, i| {
        impls.borrow_mut().insert(impl_key(u, i, &od_ids));
        false
    });
    let impls = impls.into_inner();
    let vn = view(&fnw.program, &both, &same_units, &|u, i| {
        !impls.contains(&impl_key(u, i, &nd_ids))
    });
    let inw = Ids::new(&vn, &fnw.tables);
    let io = Ids::new(&vo, &fo.tables);
    // The program's definitions: the standard library's are the
    // compiler's, the same in both versions (ADR-0092 §1).
    let mut od = defs(&fo.program, &fo.tables, &io);
    let mut nd = defs(&fnw.program, &fnw.tables, &inw);
    od.retain(|p, _| !crate::stdlib::in_std(p));
    nd.retain(|p, _| !crate::stdlib::in_std(p));
    let pairs = match_defs(&od, &nd, &body_ids(&fo.program), &body_ids(&fnw.program));

    // Each pair's row without the solver, and the paths when it needs it.
    let mut base: Vec<(Row, Option<(String, String)>)> = Vec::new();
    for (op, np, how) in pairs {
        let (o, n) = match (&op, &np) {
            (Some(o), Some(n)) => (o, n),
            (Some(o), None) => {
                base.push((Row::new(None, Some(o), Verdict::Removed), None));
                continue;
            }
            (None, Some(n)) => {
                base.push((Row::new(Some(n), None, Verdict::Added), None));
                continue;
            }
            (None, None) => continue,
        };
        let (od1, nd1) = (&od[o], &nd[n]);
        let mut row = Row::new(Some(n), Some(o), Verdict::Same);
        row.matched = how;
        if let Some(why) = signature_change((od1, &od_ids, &fo.tables), (nd1, &nd_ids, &fnw.tables))
        {
            row.verdict = Verdict::Signature;
            row.why = Some(why);
            base.push((row, None));
            continue;
        }
        let eff = effects_rel(od1.sig, nd1.sig);
        row.effects = Some(eff);
        if eff.loses() {
            row.lost.push(Clause {
                clause: format!("effects {}", od1.sig.effect.text()),
                detail: String::new(),
                opaque: Vec::new(),
            });
        }
        let empty = |f: &FnDef| f.requires.is_empty() && f.ensures.is_empty();
        // The same `id` is the same contract only when it names the same
        // definitions: the `id` is nameless, so two spec fns of one body
        // share it, but a proof that does not reveal them sees two symbols
        // (`pos(x)` rewritten as an equal `gt0(x)`, `tests/weaken/readers`).
        if (od1.id == nd1.id && od1.contract == nd1.contract) || (empty(od1.f) && empty(nd1.f)) {
            row.requires = Some(Rel::Same);
            row.ensures = Some(Rel::Same);
            row.verdict = match eff {
                Rel::Same => Verdict::Same,
                Rel::Stronger => Verdict::Refined,
                _ => Verdict::Weakened,
            };
            base.push((row, None));
            continue;
        }
        base.push((row, Some((o.clone(), n.clone()))));
    }

    let mut rows: Vec<Row> = Vec::new();
    let mut asks: Vec<Ask> = Vec::new();
    match readers {
        None => {
            for (row, need) in base {
                if let Some((o, n)) = need {
                    asks.push(Ask {
                        k: rows.len(),
                        o,
                        n,
                        uses: None,
                    });
                }
                rows.push(row);
            }
        }
        Some(readers) => {
            for r in readers {
                let found = base
                    .iter()
                    .find(|(row, _)| row.def.as_deref() == Some(r.def.as_str()))
                    .or_else(|| {
                        base.iter().find(|(row, _)| {
                            row.def.is_none() && row.old.as_deref() == Some(r.def.as_str())
                        })
                    });
                let mut row = match found {
                    Some((row, need)) => {
                        if let Some((o, n)) = need {
                            asks.push(Ask {
                                k: rows.len(),
                                o: o.clone(),
                                n: n.clone(),
                                uses: Some(r.uses.clone()),
                            });
                        }
                        row.clone()
                    }
                    None => {
                        let mut row = Row::new(Some(&r.def), None, Verdict::Undecided);
                        row.why = Some(format!(
                            "neither version has an executable function or proof fn `{}`",
                            r.def
                        ));
                        row
                    }
                };
                row.reader = Some((r.uses.clone(), Vec::new()));
                rows.push(row);
            }
        }
    }

    let mut queries = 0;
    if !asks.is_empty() {
        let compared: BTreeSet<String> = asks.iter().map(|a| a.o.clone()).collect();
        let al = align(&fo, &io, new, &fnw, &inw, &compared);
        let fc = crate::frontend_aligned(&al.files, new.len());
        let back: BTreeMap<&String, &String> = al.units.iter().map(|(o, a)| (a, o)).collect();
        let vc = view(&fc.program, &both, &back, &|u, i| {
            let unit = u.split("::").next().unwrap_or_default();
            !back.contains_key(&unit.to_string()) && !impls.contains(&impl_key(u, i, &nd_ids))
        });
        let ic = Ids::new(&vc, &fc.tables);
        let ready = if fc.diags.has_errors() {
            let first = fc
                .diags
                .items
                .iter()
                .find(|d| crate::diag::severity(d.code) == "error")
                .map(|d| format!("{}: {}", d.code, d.message))
                .unwrap_or_default();
            Err(format!(
                "the two versions could not be checked as one program ({first})"
            ))
        } else {
            let of_generic = |p: &String| fo.tables.fns[p].impl_generics > 0;
            if al.moved.keys().any(of_generic) {
                let ic = Ids::new(&vc, &fc.tables).flat();
                audit(&Ids::new(&vo, &fo.tables).flat(), &ic, &al)
            } else {
                audit(&io, &ic, &al)
            }
        };
        match ready {
            Err(why) => {
                for a in &asks {
                    rows[a.k].verdict = undecided(&rows[a.k]);
                    rows[a.k].requires = Some(Rel::Undecided);
                    rows[a.k].ensures = Some(Rel::Undecided);
                    rows[a.k].why = Some(why.clone());
                }
            }
            Ok(()) => {
                let old_ids: BTreeSet<String> =
                    io.keys().filter_map(|k| io.get(k)).map(|h| h.id).collect();
                let private: BTreeSet<&String> = al.units.values().collect();
                let changed = |s: &str| {
                    let unit = s.split("::").next().unwrap_or_default().to_string();
                    private.contains(&unit) || ic.def(s).is_none_or(|h| !old_ids.contains(&h.id))
                };
                // A spec fn the prover named from `unit`, by its full path
                // in the version it is from.
                let full = |name: &str, unit: &str| -> String {
                    let q = if name.contains("::") {
                        name.to_string()
                    } else {
                        format!("{unit}::{name}")
                    };
                    match q.split_once("::") {
                        Some((u, rest)) if back.contains_key(&u.to_string()) => {
                            format!("{}::{rest}", back[&u.to_string()])
                        }
                        _ => q,
                    }
                };
                let tsub = |from: &str, to: &str| -> BTreeMap<String, TypeKind> {
                    let (a, b) = (&fc.tables.fns[from], &fc.tables.fns[to]);
                    a.generics
                        .iter()
                        .zip(&b.generics)
                        .map(|(x, y)| (x.name.clone(), TypeKind::Param(y.name.clone())))
                        .collect()
                };
                let is_spec = |t: &crate::verify::Tables, p: &str| {
                    t.fns.get(p).is_some_and(|s| s.kind == FnKind::Spec)
                };
                // What each comparison reveals; `None`: not compared.
                let mut lists: Vec<Option<Vec<String>>> = vec![None; asks.len()];
                for (i, a) in asks.iter().enumerate() {
                    let oc = &al.at[&a.o];
                    // The aligned signatures: a type the alignment could not
                    // share makes them differ.
                    let (so, sn) = (&fc.tables.fns[oc], &fc.tables.fns[&a.n]);
                    let sub = tsub(oc, &a.n);
                    let tys = |s: &FnSig, m: &BTreeMap<String, TypeKind>| -> Vec<String> {
                        s.params
                            .iter()
                            .chain([&s.ret])
                            .map(|t| crate::check::ty_str(&crate::check::subst(t, m)))
                            .collect()
                    };
                    if tys(so, &sub) != tys(sn, &BTreeMap::new()) {
                        let row = &mut rows[a.k];
                        row.verdict = undecided(row);
                        row.requires = Some(Rel::Undecided);
                        row.ensures = Some(Rel::Undecided);
                        row.why = Some(format!(
                            "a type of `{}`'s signature could not be shared between the versions",
                            a.o
                        ));
                        continue;
                    }
                    lists[i] = Some(match &a.uses {
                        None => reveal(&ic, &fc.tables, &fc.program, [&a.n, oc], &changed),
                        Some(uses) => {
                            // The reader's spec fns, in each version.
                            let mut list: BTreeSet<String> = BTreeSet::new();
                            for u in uses {
                                if is_spec(&fnw.tables, u) {
                                    list.insert(u.clone());
                                }
                                if is_spec(&fo.tables, u)
                                    && let Some(q) = al.paths.get(u)
                                {
                                    list.insert(q.clone());
                                }
                            }
                            // A reader's default context holds what the
                            // compared contracts name (ADR-0095 A1).
                            for side in [&a.n, oc] {
                                list.extend(crate::verify::contract_specs(
                                    &fc.program,
                                    &fc.tables,
                                    side,
                                ));
                            }
                            let seen = reached(&ic, &fc.tables, [&a.n, oc], &list);
                            let shown: BTreeSet<String> =
                                seen.iter().map(|s| full(s, "")).collect();
                            if let Some(r) = rows[a.k].reader.as_mut() {
                                r.1 = shown.into_iter().collect();
                            }
                            list.into_iter().collect()
                        }
                    });
                }
                drop(ic);
                let find = |prog: &Program, p: &str| -> Option<(FnDef, String)> {
                    crate::check::defs_of(prog, &fc.tables.fns)
                        .into_iter()
                        .find(|(q, _, _)| q == p)
                        .map(|(_, u, f)| (f.clone(), u))
                };
                // A definition holds one `#[uses]` list, so each round
                // compares a definition once (several readers of one
                // definition take several rounds).
                let mut done = vec![false; asks.len()];
                loop {
                    let mut taken: BTreeSet<&str> = BTreeSet::new();
                    let round: Vec<usize> = (0..asks.len())
                        .filter(|&i| {
                            !done[i] && lists[i].is_some() && taken.insert(asks[i].n.as_str())
                        })
                        .collect();
                    if round.is_empty() {
                        break;
                    }
                    let mut prog = fc.program.clone();
                    let mut jobs: BTreeMap<String, RefineJob> = BTreeMap::new();
                    let mut uses: Vec<(String, Vec<String>)> = Vec::new();
                    for &i in &round {
                        done[i] = true;
                        let a = &asks[i];
                        let oc = &al.at[&a.o];
                        let list = lists[i].clone().unwrap_or_default();
                        uses.push((a.n.clone(), list.clone()));
                        uses.push((oc.clone(), list));
                        jobs.insert(
                            a.n.clone(),
                            RefineJob {
                                decl: oc.clone(),
                                tsub: tsub(oc, &a.n),
                                own_domain: false,
                            },
                        );
                    }
                    // The backward direction, except for a reader (it needs
                    // the forward one only).
                    if readers.is_none() {
                        for &i in &round {
                            let a = &asks[i];
                            let oc = &al.at[&a.o];
                            if jobs.contains_key(&a.n) && !jobs.contains_key(oc) {
                                jobs.insert(
                                    oc.clone(),
                                    RefineJob {
                                        decl: a.n.clone(),
                                        tsub: tsub(&a.n, oc),
                                        own_domain: true,
                                    },
                                );
                            }
                        }
                    }
                    // Each side reveals what the comparison needs.
                    for (path, list) in uses {
                        if let Some(f) = def_mut(&mut prog, &path) {
                            f.attrs.retain(|a| a.name.name != "uses");
                            if !list.is_empty() {
                                f.attrs.push(Attr {
                                    name: Ident {
                                        name: "uses".into(),
                                        span: f.name.span,
                                    },
                                    args: list
                                        .iter()
                                        .map(|s| {
                                            AttrArg::Ident(Ident {
                                                name: s.clone(),
                                                span: f.name.span,
                                            })
                                        })
                                        .collect(),
                                    span: f.name.span,
                                });
                            }
                        }
                    }
                    // The trait made for an `Fn` bound is one trait on both
                    // sides (the signatures agree): it is unshared when a
                    // function value passed to it changed.
                    for &i in &round {
                        let oc = &al.at[&asks[i].o];
                        let bounds = |p: &str| fc.tables.fns[p].generics.iter().map(|g| &g.bounds);
                        let one: BTreeMap<&String, &String> = bounds(oc)
                            .zip(bounds(&asks[i].n))
                            .flat_map(|(a, b)| a.iter().zip(b))
                            .filter(|(a, _)| a.contains("::__fn$"))
                            .collect();
                        if let Some(f) = def_mut(&mut prog, oc) {
                            crate::refs::walk_fn(f, &[], &mut OneTrait(&one));
                        }
                    }
                    let results =
                        crate::verify::contract_refinements(&prog, &fc.tables, jobs.clone());
                    queries += results.values().map(Vec::len).sum::<usize>();
                    for &i in &round {
                        let a = &asks[i];
                        let (o, n) = (&a.o, &a.n);
                        let oc = &al.at[o];
                        let (Some((fo_c, uo)), Some((fn_c, un))) =
                            (find(&prog, oc), find(&prog, n))
                        else {
                            continue;
                        };
                        let fwd_req = answers(results.get(n), &fn_c.requires);
                        let fwd_ens = answers(results.get(n), &fo_c.ensures);
                        let backward = jobs.get(oc).is_some_and(|j| &j.decl == n);
                        let (back_req, back_ens) = if backward {
                            (
                                answers(results.get(oc), &fo_c.requires),
                                answers(results.get(oc), &fn_c.ensures),
                            )
                        } else {
                            let u = |cs: &[Expr]| {
                                vec![
                                    ClauseAnswer::Undecided("not compared".into());
                                    cs.len().max(1)
                                ]
                            };
                            (u(&fo_c.requires), u(&fn_c.ensures))
                        };
                        let (of, nf) = (od[o].f, nd[n].f);
                        let text =
                            |kw: &str, e: &Expr| format!("{kw} {}", crate::fmt::expr_text(e));
                        let row = &mut rows[a.k];
                        let mut put = |xs: &[ClauseAnswer], cs: &[Expr], kw: &str, fwd: bool| {
                            // Forward obligations are the new version's,
                            // backward ones the old version's (named from its
                            // unit).
                            let unit = if fwd { &un } else { &uo };
                            for (a, c) in xs.iter().zip(cs) {
                                match a {
                                    ClauseAnswer::Proved => {}
                                    ClauseAnswer::Refuted {
                                        counterexample,
                                        opaque,
                                    } => {
                                        let c = Clause {
                                            clause: text(kw, c),
                                            detail: counterexample.clone(),
                                            opaque: opaque.iter().map(|o| full(o, unit)).collect(),
                                        };
                                        if fwd {
                                            row.lost.push(c);
                                        } else {
                                            row.gained.push(c);
                                        }
                                    }
                                    ClauseAnswer::Undecided(why) if fwd => {
                                        row.undecided.push(Clause {
                                            clause: text(kw, c),
                                            detail: why.clone(),
                                            opaque: Vec::new(),
                                        })
                                    }
                                    ClauseAnswer::Undecided(_) => {}
                                }
                            }
                        };
                        // Forward: the new requires the old ones must imply,
                        // the old ensures the new ones must imply. Backward:
                        // the other way.
                        put(&fwd_req, &nf.requires, "new requires", true);
                        put(&fwd_ens, &of.ensures, "old ensures", true);
                        if backward {
                            put(&back_req, &of.requires, "old requires", false);
                            put(&back_ens, &nf.ensures, "new ensures", false);
                        }
                        let (fr, fe) = (dir(&fwd_req), dir(&fwd_ens));
                        let (br, be) = (dir(&back_req), dir(&back_ens));
                        row.requires = Some(relation(fr, br, true));
                        row.ensures = Some(relation(fe, be, false));
                        let eff = row.effects.unwrap_or(Rel::Same);
                        row.verdict = if fr == Dir::Refuted || fe == Dir::Refuted || eff.loses() {
                            Verdict::Weakened
                        } else if fr == Dir::Undecided || fe == Dir::Undecided {
                            Verdict::Undecided
                        } else if br == Dir::Refuted || be == Dir::Refuted || eff == Rel::Stronger {
                            Verdict::Refined
                        } else if br == Dir::Proved && be == Dir::Proved {
                            Verdict::Same
                        } else {
                            Verdict::Compatible
                        };
                    }
                }
            }
        }
    }

    // A reader's rows stay in the readers' order, with no diagnostics.
    if readers.is_some() {
        return Ok(WeakenOutput {
            rows,
            diagnostics: String::new(),
            queries,
        });
    }
    rows.sort_by(|a, b| {
        let key = |r: &Row| (r.def.clone().or(r.old.clone()), r.old.clone());
        key(a).cmp(&key(b))
    });

    // W0908 at the new version: the first lost clause.
    let mut diags = Diags::default();
    for r in rows.iter().filter(|r| r.verdict == Verdict::Weakened) {
        let (Some(n), Some(o)) = (&r.def, &r.old) else {
            continue;
        };
        let f = nd[n].f;
        let first = &r.lost[0];
        let (span, what) = if let Some(c) = first.clause.strip_prefix("new requires ") {
            let at = f
                .requires
                .iter()
                .find(|e| crate::fmt::expr_text(e) == c)
                .map_or(f.name.span, |e| e.span);
            (
                at,
                format!("precondition `{c}` is not implied by the old preconditions"),
            )
        } else if let Some(c) = first.clause.strip_prefix("old ensures ") {
            let at = match (f.ensures.first(), f.ensures.last()) {
                (Some(a), Some(b)) => a.span.to(b.span),
                _ => f.name.span,
            };
            (
                at,
                format!("old postcondition `{c}` is not implied by the new contract"),
            )
        } else {
            (
                f.name.span,
                format!(
                    "the effect went from `{}` to `{}`",
                    od[o].sig.effect.text(),
                    nd[n].sig.effect.text()
                ),
            )
        };
        let mut msg = format!("the contract of `{n}` is weaker than the old one (`{o}`): {what}");
        if !first.detail.is_empty() {
            msg.push_str(&format!("; counterexample: {}", first.detail));
        }
        if !first.opaque.is_empty() {
            let names: Vec<String> = first.opaque.iter().map(|o| format!("`{o}`")).collect();
            msg.push_str(&format!(
                ", with {} seen only by name (neither version reveals it)",
                names.join(", ")
            ));
        }
        if r.lost.len() > 1 {
            msg.push_str(&format!(" (and {} more)", r.lost.len() - 1));
        }
        diags.push(Diag::new(CODE, span, msg).fix(
            "callers may rely on the old contract: keep it, or change it only by weakening `requires` or strengthening `ensures` (a refinement)",
            None,
        ));
    }
    Ok(WeakenOutput {
        rows,
        diagnostics: diags.to_jsonl(&fnw.sm),
        queries,
    })
}
