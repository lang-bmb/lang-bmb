//! Proof gate (semantics in ADR-0017).
//!
//! Each executable function is symbolically executed over its checked syntax
//! tree. Local variables become single-assignment SMT constants; loops are cut
//! by their invariants; calls assume only the callee's `ensures`. Every implicit
//! and explicit proof obligation is checked separately by Z3. Only `unsat`
//! proves an obligation.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

mod examples;
mod invariants;
pub(crate) use invariants::invariants_reached;
pub mod text;
pub use examples::{Example, Examples, MAX_EXAMPLES, examples};
use invariants::Boundary;
/// The text terms (ADR-0050 §3), for `tests/lemmas.rs`.
pub use text::{boundary as text_boundary, scalar as char_scalar, utf8_len as char_utf8_len};

use crate::ast::*;
use crate::cache::{self, ProofCache};
use crate::check::FnSig;
use crate::diag::{Diag, Diags};
use crate::smt::{self, Answer, Solver};
use crate::source::Span;

/// `isize::MAX / size_of(T)` (ADR-0017 §3).
const LEN_MAX_WORD: &str = "1152921504606846975";
const LEN_MAX_BYTE: &str = "9223372036854775807";
/// `isize::MAX / 2` and `isize::MAX / 4`: elements of 16 and 32 bits.
const LEN_MAX_HALF: &str = "4611686018427387903";
const LEN_MAX_QUARTER: &str = "2305843009213693951";

/// Tables produced by the checker that the verifier needs.
pub struct Tables {
    pub fns: BTreeMap<String, FnSig>,
    pub types: BTreeMap<(u32, u32, u32), TypeKind>,
    pub recursive: BTreeMap<String, usize>,
    /// The spec fns applied inside a `#[trigger]` term anywhere in the
    /// program, a generic one by its own path: their SMT functions keep
    /// every parameter (`Prog::project_specs`).
    pub trigger_fns: BTreeSet<String>,
    /// Declared structs and enums by full path.
    pub adts: BTreeMap<String, crate::check::Adt>,
    /// Canonical type of every parameter and local, by definition path.
    pub locals: BTreeMap<String, BTreeMap<String, TypeKind>>,
    /// Where each executable function frees its `Vec` values (ADR-0031 §2).
    pub moves: BTreeMap<String, crate::moves::MoveInfo>,
    /// The type of the `const` at each reference to one, which the program
    /// holds as its value (`consts::literal_tree`), by the reference's span.
    pub const_types: BTreeMap<(u32, u32, u32), TypeKind>,
    /// The type arguments of every generic call, by the call's span.
    pub targs: BTreeMap<(u32, u32, u32), Vec<TypeKind>>,
    /// The `impl Trait for T` blocks (ADR-0046 §2), for `check::dispatch`.
    pub trait_impls: Vec<crate::check::TraitImplInfo>,
    /// The instances of generic spec fns the program reaches (ADR-0046 §4),
    /// by key `path<A, B>`: the generic path and the substitution of its
    /// parameters. Filled for the encoder (`prepare`).
    pub insts: BTreeMap<String, (String, BTreeMap<String, TypeKind>)>,
    /// The types instances and substituted contracts mention, for the
    /// datatype declarations.
    pub inst_types: Vec<TypeKind>,
    /// Per executable definition (ADR-0030 §3): the effects of its own
    /// operations and the effects its body needs (those and its callees'
    /// declared effects).
    pub effect_needs: BTreeMap<String, (crate::check::Effects, crate::check::Effects)>,
    /// Definitions that may end up not `proved` (ADR-0029 §2), from the
    /// text alone: those with an escape (`assume`, `#[external_body]`),
    /// those that call one of them, and a trait method one of whose `impl`
    /// functions is one. Only these can have trusted facts in their proofs.
    pub may_untrusted: BTreeSet<String>,
    /// The `#[external_body]` functions (no obligations, trust `external`).
    pub external: BTreeSet<String>,
    /// The executable calls of each definition (the checker's call graph).
    pub calls: BTreeMap<String, BTreeSet<String>>,
    /// The executable functions each definition's specifications name by
    /// their result symbol (ADR-0177): in its contract, and elsewhere in it.
    pub result_names: (
        BTreeMap<String, BTreeSet<String>>,
        BTreeMap<String, BTreeSet<String>>,
    ),
    /// The default proof context of each definition (ADR-0095 A1,
    /// `default_contexts`): spec fns revealed without `#[uses]`.
    pub context: BTreeMap<String, BTreeSet<String>>,
    /// The expressions whose value is text (`String`, `&String`, `&str`,
    /// ADR-0050): the prover and the code generator see their bytes
    /// (`lowered`) and tell text operations from byte ones by this.
    pub text: BTreeSet<(u32, u32, u32)>,
    /// Which parameters and whether the result of each function are text,
    /// by path (ADR-0050 §3): the values the prover assumes
    /// valid UTF-8 where they enter a definition (`Enc::assume_text`).
    pub text_sigs: BTreeMap<String, (Vec<bool>, bool)>,
    /// The program's `const`s by path (ADR-0052 §7, for the maps).
    pub consts: BTreeMap<String, crate::consts::Const>,
    /// The `const`s each definition reads, by the definition's path.
    pub const_reads: BTreeMap<String, BTreeSet<String>>,
    /// What a reader calls each item the function-value lowering made
    /// (`closures::Lowered::names`): diagnostics show these.
    pub names: BTreeMap<String, String>,
    /// Where function values are passed and where generated definitions
    /// are written (`closures::Lowered::passes`, `at`): the map's edges
    /// and locations.
    pub passes: Vec<(Span, String)>,
    pub at: BTreeMap<String, Span>,
    /// The function each closure is written in, by the closure's struct.
    pub owners: BTreeMap<String, String>,
}

/// The type a closure's `call` (or another trait's) is of: `S` in
/// `<S as T>::call`.
pub fn closure_of(path: &str) -> Option<&str> {
    let head = path.strip_prefix('<')?.strip_suffix(">::call")?;
    head.split(" as ").next()
}

impl Tables {
    /// The function whose proof the proof of `path` starts in: `path` is
    /// the `call` of a closure written there (ADR-0053 §4). None for an
    /// `FnMut` closure, whose calls may change what it captured, and in a
    /// function that is not proved.
    pub fn owner(&self, path: &str) -> Option<&String> {
        let of = self.owners.get(closure_of(path)?)?;
        let state = self.fns.get(path)?.params.first()?;
        let kept = !matches!(state, TypeKind::Ref { mutable: true, .. });
        (kept && !self.external.contains(of)).then_some(of)
    }

    /// `owner`, its own owner when it is a closure's `call` too, and so on.
    pub fn owners_of<'a>(&'a self, path: &str) -> impl Iterator<Item = &'a String> {
        std::iter::successors(self.owner(path), |o| self.owner(o))
    }

    /// `text` with each item the function-value lowering made named as a
    /// reader knows it (`names`): a closure's
    /// `<u::__closure$0 as u::__fn$0_0>::call` is `u::f::{closure#0}` and
    /// its `pre`·`post` that closure's `requires`·`ensures`; a function
    /// item's `<u::__fnitem$0 as u::__fn$0_0>::call` is
    /// `<u::h as u::g::F>::call`; a bound's trait `u::__fn$0_0` is `u::g::F`.
    pub fn shown(&self, text: &str) -> String {
        if self.names.is_empty() {
            return text.to_string();
        }
        let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let mut out = text.to_string();
        for (made, name) in &self.names {
            let head = format!("<{made} as ");
            while let Some(at) = out.find(&head) {
                let rest = &out[at + head.len()..];
                let Some(close) = rest.find(">::") else { break };
                let tr = rest[..close].to_string();
                let m: String = rest[close + 3..]
                    .chars()
                    .take_while(|c| ident(*c))
                    .collect();
                let end = at + head.len() + close + 3 + m.len();
                let shown = if name.ends_with('}') {
                    match m.as_str() {
                        "call" => name.clone(),
                        "pre" => format!("{name}::requires"),
                        "post" => format!("{name}::ensures"),
                        _ => format!("{name}::{m}"),
                    }
                } else {
                    let tr = self.names.get(&tr).cloned().unwrap_or(tr);
                    format!("<{name} as {tr}>::{m}")
                };
                out.replace_range(at..end, &shown);
            }
        }
        // The bare paths, longest first so one is not a prefix of another.
        let mut bare: Vec<(&String, &String)> = self.names.iter().collect();
        bare.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
        for (made, name) in bare {
            let mut from = 0;
            while let Some(i) = out[from..].find(made.as_str()) {
                let at = from + i;
                let end = at + made.len();
                if out[end..].chars().next().is_some_and(ident) {
                    from = end;
                    continue;
                }
                out.replace_range(at..end, name);
                from = at + name.len();
            }
        }
        out
    }

    /// The tables with text as bytes and `char` as `u32` (ADR-0050 §3,
    /// §4, `check::lower`): what the prover and the code generator see.
    pub fn lowered(&self) -> Tables {
        let low = crate::check::lower;
        let mut adts = self.adts.clone();
        for a in adts.values_mut() {
            match &mut a.kind {
                crate::check::AdtKind::Struct(fs) => {
                    for (_, ft) in fs.iter_mut() {
                        *ft = low(ft);
                    }
                }
                crate::check::AdtKind::Enum(vs) => {
                    for (_, ps) in vs.iter_mut() {
                        for pt in ps.iter_mut() {
                            *pt = low(pt);
                        }
                    }
                }
            }
        }
        let mut fns = self.fns.clone();
        for s in fns.values_mut() {
            s.params = s.params.iter().map(low).collect();
            s.ret = low(&s.ret);
        }
        let mut trait_impls = self.trait_impls.clone();
        for i in &mut trait_impls {
            i.head = low(&i.head);
        }
        Tables {
            fns,
            types: self.types.iter().map(|(k, t)| (*k, low(t))).collect(),
            recursive: self.recursive.clone(),
            trigger_fns: self.trigger_fns.clone(),
            adts,
            locals: self
                .locals
                .iter()
                .map(|(p, m)| {
                    (
                        p.clone(),
                        m.iter().map(|(n, t)| (n.clone(), low(t))).collect(),
                    )
                })
                .collect(),
            moves: self.moves.clone(),
            targs: self
                .targs
                .iter()
                .map(|(k, ts)| (*k, ts.iter().map(low).collect()))
                .collect(),
            trait_impls,
            insts: self
                .insts
                .iter()
                .map(|(k, (g, sub))| {
                    (
                        k.clone(),
                        (
                            g.clone(),
                            sub.iter().map(|(n, t)| (n.clone(), low(t))).collect(),
                        ),
                    )
                })
                .collect(),
            inst_types: self.inst_types.iter().map(low).collect(),
            effect_needs: self.effect_needs.clone(),
            may_untrusted: self.may_untrusted.clone(),
            external: self.external.clone(),
            text_sigs: self.text_sigs.clone(),
            consts: self.consts.clone(),
            const_reads: self.const_reads.clone(),
            names: self.names.clone(),
            passes: self.passes.clone(),
            at: self.at.clone(),
            const_types: self.const_types.clone(),
            owners: self.owners.clone(),
            calls: self.calls.clone(),
            result_names: self.result_names.clone(),
            context: self.context.clone(),
            text: self.text.clone(),
        }
    }

    /// The tables as the encoder sees them (ADR-0031 §3): a `Vec<T>` is a
    /// slice value, the pair of its element array and length, and
    /// `&Vec<T>` / `&mut Vec<T>` are slice references. The operations that
    /// change a length (`push`, `pop`, `truncate`, `Vec::new`) and a callee
    /// taking `&mut Vec<T>` are told apart by the program text. A `Box<T>`
    /// is its value `T` everywhere (ADR-0047 §3), also in fields, payloads
    /// and type arguments.
    fn slice_view(&self) -> Tables {
        let view = view_ty;
        let mut adts = self.adts.clone();
        for a in adts.values_mut() {
            match &mut a.kind {
                crate::check::AdtKind::Struct(fs) => {
                    for (_, ft) in fs.iter_mut() {
                        *ft = view(ft);
                    }
                }
                crate::check::AdtKind::Enum(vs) => {
                    for (_, ps) in vs.iter_mut() {
                        for pt in ps.iter_mut() {
                            *pt = view(pt);
                        }
                    }
                }
            }
        }
        let mut trait_impls = self.trait_impls.clone();
        for i in &mut trait_impls {
            i.head = view(&i.head);
        }
        let mut fns = self.fns.clone();
        for s in fns.values_mut() {
            s.params = s.params.iter().map(view).collect();
            s.ret = view(&s.ret);
        }
        Tables {
            fns,
            types: self.types.iter().map(|(k, t)| (*k, view(t))).collect(),
            recursive: self.recursive.clone(),
            trigger_fns: self.trigger_fns.clone(),
            adts,
            locals: self
                .locals
                .iter()
                .map(|(p, m)| {
                    (
                        p.clone(),
                        m.iter().map(|(n, t)| (n.clone(), view(t))).collect(),
                    )
                })
                .collect(),
            moves: BTreeMap::new(),
            targs: self
                .targs
                .iter()
                .map(|(k, ts)| (*k, ts.iter().map(view).collect()))
                .collect(),
            trait_impls,
            insts: BTreeMap::new(),
            inst_types: Vec::new(),
            effect_needs: self.effect_needs.clone(),
            may_untrusted: self.may_untrusted.clone(),
            external: self.external.clone(),
            text_sigs: self.text_sigs.clone(),
            consts: self.consts.clone(),
            const_reads: self.const_reads.clone(),
            names: self.names.clone(),
            passes: self.passes.clone(),
            at: self.at.clone(),
            const_types: self.const_types.clone(),
            owners: self.owners.clone(),
            calls: self.calls.clone(),
            result_names: self.result_names.clone(),
            context: self.context.clone(),
            text: self.text.clone(),
        }
    }
}

/// The key of an instance of generic definition `path`.
pub(crate) fn inst_key(path: &str, args: &[TypeKind]) -> String {
    format!(
        "{path}<{}>",
        args.iter()
            .map(crate::check::ty_str)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The definition a call `path` from unit `mod_path` names.
pub(crate) fn resolve_in(t: &Tables, path: &[Ident], mod_path: &str) -> String {
    let name = path
        .iter()
        .map(|i| i.name.as_str())
        .collect::<Vec<_>>()
        .join("::");
    let local = format!("{mod_path}::{name}");
    let local_type = path.len() == 2
        && (t
            .adts
            .contains_key(&format!("{mod_path}::{}", path[0].name))
            || t.fns.get(&local).is_some_and(|s| s.trait_of.is_some()));
    if (path.len() == 1 || local_type) && t.fns.contains_key(&local) {
        return local;
    }
    name
}

/// For a trait impl's function `path`: the trait method it implements and
/// the substitution that states the trait's contract for it (`Self` by the
/// implementing type, the method's own type parameters by the impl
/// function's), ADR-0046 §4.
pub(crate) fn refinement_of(
    t: &Tables,
    path: &str,
) -> Option<(String, BTreeMap<String, TypeKind>)> {
    let sig = t.fns.get(path)?;
    if !(sig.in_impl && path.starts_with('<')) {
        return None;
    }
    let name = path.rsplit("::").next()?;
    let i = t.trait_impls.iter().find(|i| i.fn_path(name) == path)?;
    let decl = format!("{}::{name}", i.trait_path);
    let dsig = t.fns.get(&decl)?;
    let mut sub = BTreeMap::from([("Self".to_string(), i.head.clone())]);
    for (a, b) in dsig.generics[dsig.impl_generics..]
        .iter()
        .zip(&sig.generics[sig.impl_generics..])
    {
        sub.insert(a.name.clone(), TypeKind::Param(b.name.clone()));
    }
    Some((decl, sub))
}

/// The definition a call of `target` with type arguments `args` runs, and
/// its type arguments: for a trait method with a known `Self`, its impl's
/// function (ADR-0046 §2).
fn dispatched(t: &Tables, target: String, args: Vec<TypeKind>) -> (String, Vec<TypeKind>) {
    crate::check::dispatch(&t.fns, &t.trait_impls, &target, &args).unwrap_or((target, args))
}

/// Every expression node of `e`, specification parts included.
fn each_expr<'e>(e: &'e Expr, f: &mut dyn FnMut(&'e Expr)) {
    f(e);
    let mut sub = |x: &'e Expr| each_expr(x, f);
    match &e.kind {
        ExprKind::Call { args, .. } | ExprKind::Array(args) => args.iter().for_each(&mut sub),
        ExprKind::Method { recv, args, .. } => {
            sub(recv);
            args.iter().for_each(sub);
        }
        ExprKind::Index { base, index } => {
            sub(base);
            sub(index);
        }
        // The two ends of a range: a generic call written there has its
        // contract's instances like any other call.
        ExprKind::Range { lo: l, hi: r, .. } | ExprKind::Binary(_, l, r) => {
            sub(l);
            sub(r);
        }
        ExprKind::Unary(_, x)
        | ExprKind::Ref { expr: x, .. }
        | ExprKind::Old(x)
        | ExprKind::Deref(x)
        | ExprKind::Try(x)
        | ExprKind::Trigger(x)
        | ExprKind::Repeat { value: x, .. }
        | ExprKind::Field { base: x, .. }
        | ExprKind::Quant { body: x, .. } => sub(x),
        ExprKind::If { cond, then, els } => {
            sub(cond);
            each_block_expr(then, f);
            if let Some(x) = els {
                each_expr(x, f);
            }
        }
        ExprKind::Block(b) => each_block_expr(b, f),
        ExprKind::StructLit { fields, rest, .. } => {
            fields.iter().for_each(|(_, x)| each_expr(x, f));
            if let Some(r) = rest {
                each_expr(r, f);
            }
        }
        ExprKind::Match { scrut, arms } => {
            each_expr(scrut, f);
            arms.iter().for_each(|a| each_expr(&a.body, f));
        }
        ExprKind::Return(Some(x)) | ExprKind::Break { value: Some(x), .. } => sub(x),
        ExprKind::Loop {
            invariants,
            decreases,
            body,
            ..
        } => {
            invariants.iter().for_each(|x| each_expr(x, f));
            if let Some(d) = decreases {
                each_expr(d, f);
            }
            each_block_expr(body, f);
        }
        _ => {}
    }
}

fn each_block_expr<'e>(b: &'e Block, f: &mut dyn FnMut(&'e Expr)) {
    for s in &b.stmts {
        match s {
            Stmt::Let { init, .. } | Stmt::LetFields { init, .. } => each_expr(init, f),
            Stmt::Assign { target, value, .. } => {
                each_expr(target, f);
                each_expr(value, f);
            }
            Stmt::While {
                cond,
                invariants,
                decreases,
                body,
                ..
            } => {
                each_expr(cond, f);
                invariants.iter().for_each(|x| each_expr(x, f));
                if let Some(d) = decreases {
                    each_expr(d, f);
                }
                each_block_expr(body, f);
            }
            Stmt::For {
                lo,
                hi,
                invariants,
                body,
                ..
            } => {
                each_expr(lo, f);
                each_expr(hi, f);
                invariants.iter().for_each(|x| each_expr(x, f));
                each_block_expr(body, f);
            }
            Stmt::Assert { cond, .. } | Stmt::Assume { cond, .. } => each_expr(cond, f),
            Stmt::Expr(e) => each_expr(e, f),
            Stmt::Proof { body, .. } => each_block_expr(body, f),
        }
    }
    if let Some(t) = &b.tail {
        each_expr(t, f);
    }
}

/// How deep type arguments may nest before instantiation stops (a generic
/// call that wraps its own parameter would never end; the checker reports
/// it).
pub(crate) const MAX_INST_DEPTH: usize = 8;

pub(crate) fn type_depth(t: &TypeKind) -> usize {
    match t {
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            1 + type_depth(&e.kind)
        }
        TypeKind::Ref { inner, .. } => 1 + type_depth(&inner.kind),
        TypeKind::Named { args, .. } => {
            1 + args.iter().map(|a| type_depth(&a.kind)).max().unwrap_or(0)
        }
        _ => 0,
    }
}

/// The encoder's tables (ADR-0031 §3 slice view) with the instances of
/// generic spec fns the program reaches (ADR-0046 §4): each definition's
/// generic calls, with type arguments in its own terms (a generic
/// definition is proved once over its parameters as sorts), then each
/// instance's body and each generic exec callee's contract under the
/// substitution of the call. Instances get signatures of their own.
pub fn prepare(p: &Program, t: &Tables) -> Tables {
    let mut view = t.slice_view();
    let defs = collect(p, t);
    let mut insts: BTreeMap<String, (String, BTreeMap<String, TypeKind>)> = BTreeMap::new();
    let mut seen_exec: BTreeSet<String> = BTreeSet::new();
    let mut types: Vec<TypeKind> = Vec::new();
    let mut work: Vec<(String, BTreeMap<String, TypeKind>, bool)> = defs
        .keys()
        .map(|k| (k.clone(), BTreeMap::new(), true))
        .collect();
    loop {
        while let Some((path, sub, whole)) = work.pop() {
            // A trait impl's function is also checked against the trait's
            // contract, stated for it (its refinement obligations).
            if whole
                && sub.is_empty()
                && let Some((decl, rsub)) = refinement_of(&view, &path)
                && defs.contains_key(&decl)
            {
                work.push((decl, rsub, false));
            }
            let d = &defs[&path];
            // An instance's values have their types under `sub` (their
            // invariants' instances, below).
            if !sub.is_empty() {
                if let Some(ls) = view.locals.get(&path) {
                    types.extend(ls.values().map(|t| crate::check::subst(t, &sub)));
                }
                if let Some(sig) = view.fns.get(&path) {
                    types.extend(sig.params.iter().map(|t| crate::check::subst(t, &sub)));
                    types.push(crate::check::subst(&sig.ret, &sub));
                }
            }
            let mut roots: Vec<&Expr> = d.f.requires.iter().chain(&d.f.ensures).collect();
            if whole {
                roots.extend(&d.f.decreases);
            }
            let mut nodes: Vec<&Expr> = Vec::new();
            for r in roots {
                each_expr(r, &mut |e| nodes.push(e));
            }
            if whole {
                each_block_expr(&d.f.body, &mut |e| nodes.push(e));
            }
            for e in nodes {
                let k = (e.span.file, e.span.lo, e.span.hi);
                if !sub.is_empty()
                    && let Some(ty) = view.types.get(&k)
                {
                    types.push(crate::check::subst(ty, &sub));
                }
                let ExprKind::Call { path: cp, .. } = &e.kind else {
                    continue;
                };
                let Some(targs) = view.targs.get(&k) else {
                    continue;
                };
                let args: Vec<TypeKind> =
                    targs.iter().map(|a| crate::check::subst(a, &sub)).collect();
                if args.iter().any(|a| type_depth(a) > MAX_INST_DEPTH) {
                    continue;
                }
                let (target, args) = dispatched(&view, resolve_in(&view, cp, &d.mod_path), args);
                // A trait call that runs a non-generic impl function.
                if args.is_empty() {
                    continue;
                }
                let Some(sig) = view.fns.get(&target) else {
                    continue;
                };
                let csub: BTreeMap<String, TypeKind> = sig
                    .generics
                    .iter()
                    .map(|g| g.name.clone())
                    .zip(args.iter().cloned())
                    .collect();
                let key = inst_key(&target, &args);
                if sig.kind == FnKind::Spec {
                    if let std::collections::btree_map::Entry::Vacant(v) = insts.entry(key) {
                        v.insert((target.clone(), csub.clone()));
                        work.push((target, csub, true));
                    }
                } else if seen_exec.insert(key) {
                    work.push((target, csub, false));
                }
            }
        }
        // The invariant predicates of generic types (ADR-0060 §2) at every
        // type a value of the program has: an instance's body may call further
        // generic spec fns.
        let mut all: Vec<TypeKind> = view.types.values().cloned().collect();
        all.extend(view.locals.values().flat_map(|m| m.values().cloned()));
        // A built-in's types count where it is called (ADR-0091 §4).
        for s in view.fns.values().filter(|s| !s.builtin) {
            all.extend(s.params.iter().cloned());
            all.push(s.ret.clone());
        }
        all.extend(types.iter().cloned());
        let mut grew = false;
        for (key, base, sub) in invariants::instances(&view, &all) {
            if let std::collections::btree_map::Entry::Vacant(v) = insts.entry(key) {
                v.insert((base.clone(), sub.clone()));
                work.push((base, sub, true));
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    for (key, (base, sub)) in &insts {
        let mut sig = view.fns[base].clone();
        sig.path = key.clone();
        sig.params = sig
            .params
            .iter()
            .map(|x| crate::check::subst(x, sub))
            .collect();
        sig.ret = crate::check::subst(&sig.ret, sub);
        sig.generics = Vec::new();
        sig.impl_generics = 0;
        types.extend(sig.params.iter().cloned());
        types.push(sig.ret.clone());
        view.fns.insert(key.clone(), sig);
    }
    view.insts = insts;
    view.inst_types = types;
    view
}

/// `bmb dump smt-decls`: what the encoder derives from the checked tables
/// before it reads a body, as JSONL rows, with no solver. The spec fn
/// instances the program reaches and the types they mention (`prepare`);
/// per function of the prepared tables its parameter sorts, its result
/// sorts, the SMT functions of a spec fn and the declarations of its type
/// parameters; the datatype declarations in their order; which parameters
/// and results are text; and each definition's default proof context.
pub fn dump_decls(p: &Program, t: &Tables) -> String {
    use crate::check::ty_str;
    let q = crate::diag::json_str;
    let list = |xs: Vec<String>| format!("[{}]", xs.join(","));
    let view = prepare(p, t);
    let mut out = String::new();
    for (key, (base, sub)) in &view.insts {
        let subs = sub
            .iter()
            .map(|(n, x)| format!("[{},{}]", q(n), q(&ty_str(x))))
            .collect();
        out.push_str(&format!(
            "{{\"inst\":{},\"base\":{},\"sub\":{}}}\n",
            q(key),
            q(base),
            list(subs)
        ));
    }
    for x in &view.inst_types {
        out.push_str(&format!("{{\"inst_type\":{}}}\n", q(&ty_str(x))));
    }
    for (path, sig) in &view.fns {
        let funs = if sig.kind == FnKind::Spec {
            spec_funs(path, &view)
                .iter()
                .map(|(n, s)| format!("[{},{}]", q(n), q(s)))
                .collect()
        } else {
            Vec::new()
        };
        let sorts = |ts: &[TypeKind]| list(param_sorts(ts, &view).iter().map(|s| q(s)).collect());
        out.push_str(&format!(
            "{{\"fn\":{},\"params\":{},\"ret\":{},\"funs\":{},\"sorts\":{}}}\n",
            q(path),
            sorts(&sig.params),
            sorts(std::slice::from_ref(&sig.ret)),
            list(funs),
            q(&sort_decls(sig))
        ));
    }
    for (key, name, decl) in datatypes(&view) {
        out.push_str(&format!(
            "{{\"datatype\":{},\"name\":{},\"decl\":{}}}\n",
            q(&key),
            q(&name),
            q(&decl)
        ));
    }
    for (path, (params, ret)) in &view.text_sigs {
        out.push_str(&format!(
            "{{\"text_sig\":{},\"params\":{},\"ret\":{ret}}}\n",
            q(path),
            list(params.iter().map(|b| b.to_string()).collect())
        ));
    }
    for (path, specs) in &view.context {
        out.push_str(&format!(
            "{{\"context\":{},\"specs\":{}}}\n",
            q(path),
            list(specs.iter().map(|s| q(s)).collect())
        ));
    }
    out
}

/// `bmb dump smt`: what the encoder builds of each definition, with no
/// solver and nothing canonicalised, as JSONL rows. The declaration of every
/// spec fn (`Prog::spec_decls`); then per definition and instance a `def`
/// row (its kind, unit and substitution, its `#[uses]`, proof context,
/// the spec fns of its contract and the definitions it reveals, which
/// parameters and result hold an array, the field positions of its struct
/// parameters). A spec fn that is not generic has an `axiom` row (its
/// definition as the queries take it, its parts for ground instances, the
/// struct facts of its text); a recursive one a `termination` row. A proof
/// fn has a `proof_params` row (the declarations and facts of its
/// parameters on entry). An executable or proof function with a body
/// has an `exec` row: the declarations, the obligations that hold
/// by their own text, whether the body's end is unreachable, the path
/// condition there, the entry values, the texts known valid, the validity
/// functions defined and the reach points (`vacuous_ends`). Each obligation
/// of a `termination` or `exec` row follows as an `obl` row: its
/// `assumptions` are those after the first `shared`, which are the row
/// before's (the path condition grows by its end, so the lists repeat);
/// `shown` is the value its counterexample adds; `sub` is the query of a
/// sub-proof, or why its assertion has no translation and the spec fns it
/// does not reveal. `encoded` is false for `#[external_body]` alone, which
/// has no obligations.
pub fn dump_smt(p: &Program, t: &Tables) -> String {
    let q = crate::diag::json_str;
    let raw = |xs: Vec<String>| format!("[{}]", xs.join(","));
    let list = |xs: &[String]| raw(xs.iter().map(|x| q(x)).collect());
    let value = |n: &str, v: &Val, ty: &TypeKind| {
        let mut terms = Vec::new();
        flatten(v, &mut terms);
        format!(
            "[{},{},{}]",
            q(n),
            list(&terms),
            q(&crate::check::ty_str(ty))
        )
    };
    let part = |a: &AxiomParts| {
        let (sym, guard, body, sort, rec) =
            (q(&a.sym), q(&a.guard), q(&a.body), q(&a.sort), a.recursive);
        let (params, binders) = (list(&a.params), list(&a.binders));
        format!(
            "{{\"sym\":{sym},\"params\":{params},\"binders\":{binders},\"guard\":{guard},\"body\":{body},\"sort\":{sort},\"recursive\":{rec}}}"
        )
    };
    let view = prepare(p, t);
    let t = &view;
    let prog = prog_of(p, t);
    let mut out = String::new();
    // The reach points are recorded as under `vacuous_ends`.
    let reaching = REACH.with(|r| r.replace(true));
    for (path, key, decl) in prog.spec_decls() {
        let (a, b, c) = (q(&path), q(&key), q(&decl));
        out += &format!("{{\"spec_decl\":{a},\"key\":{b},\"decl\":{c}}}\n");
    }
    for (path, d) in &prog.defs {
        let Some(sig) = t.fns.get(path) else { continue };
        let (name, unit, inst, spec) = (q(path), q(&d.mod_path), d.inst, d.f.kind == FnKind::Spec);
        let exec = !spec && !inst && !t.external.contains(path);
        let kind = match d.f.kind {
            FnKind::Spec => "spec fn",
            FnKind::Proof => "proof fn",
            FnKind::Exec => "fn",
        };
        let sub = d.tsub.iter();
        let sub = sub.map(|(n, x)| format!("[{},{}]", q(n), q(&crate::check::ty_str(x))));
        let sub = raw(sub.collect());
        let arrays = sig.params.iter().chain([&sig.ret]);
        let arrays = raw(arrays.map(|x| has_array(x, t).to_string()).collect());
        let fields = sig.params.iter().map(|x| {
            let fs = struct_fields(x, t).unwrap_or_default();
            let at = fs.iter().map(|(n, _)| field_index(x, t, n).to_string());
            raw(at.collect())
        });
        let fields = raw(fields.collect());
        let uses = list(&uses_of(d.f, &d.mod_path, &t.fns));
        let ctx = list(&context_of(path, d.f, &d.mod_path, t));
        let specs = list(&Vec::from_iter(contract_specs(p, t, path)));
        let shown = list(&prog.revealed(path, d.f, &d.mod_path));
        let encoded = spec || exec;
        out += &format!(
            "{{\"def\":{name},\"kind\":\"{kind}\",\"inst\":{inst},\"unit\":{unit},\"sub\":{sub},\"uses\":{uses},\"context\":{ctx},\"contract\":{specs},\"revealed\":{shown},\"arrays\":{arrays},\"fields\":{fields},\"encoded\":{encoded}}}\n"
        );
        if spec && sig.generics.is_empty() {
            let (text, parts) = prog.axiom(path);
            let (parts, facts, text) = (
                raw(parts.iter().map(part).collect()),
                q(&prog.struct_facts(&text)),
                q(&text),
            );
            out += &format!(
                "{{\"axiom\":{name},\"text\":{text},\"facts\":{facts},\"parts\":{parts}}}\n"
            );
        }
        let mut enc = Enc::new(&prog, path, &d.mod_path);
        if d.f.kind == FnKind::Proof {
            for prm in &d.f.params {
                enc.proof_param(&prm.name.name);
            }
            let (decls, facts) = (list(&enc.decls), list(&enc.pc));
            out += &format!("{{\"proof_params\":{name},\"decls\":{decls},\"facts\":{facts}}}\n");
            enc = Enc::new(&prog, path, &d.mod_path);
        }
        let row = match (t.recursive.get(path), &d.f.decreases) {
            _ if exec && d.f.kind == FnKind::Proof => {
                enc.proof_body(d.f);
                "exec"
            }
            _ if exec => {
                enc.exec_body(d.f);
                "exec"
            }
            (Some(comp), Some(dec)) if spec && !inst => {
                enc.termination(d.f, *comp, dec);
                "termination"
            }
            _ => continue,
        };
        let trivial = enc.trivial.iter();
        let trivial = trivial.map(|(c, s)| format!("[{},{},{},{}]", q(c), s.file, s.lo, s.hi));
        let (decls, trivial) = (list(&enc.decls), raw(trivial.collect()));
        out += &format!("{{\"{row}\":{name},\"decls\":{decls},\"trivial\":{trivial}");
        if exec {
            let inputs = enc.inputs.iter().map(|(n, v, ty)| value(n, v, ty));
            let texts = enc
                .texts
                .iter()
                .map(|(a, n)| format!("[{},{}]", q(a), q(n)));
            let (inputs, texts, pc) = (raw(inputs.collect()), raw(texts.collect()), list(&enc.pc));
            let valid = raw(enc.valid_defs.iter().map(part).collect());
            let reach = enc.reach.iter().map(|(s, what, pc)| {
                format!("[{},{},{},{},{}]", s.file, s.lo, s.hi, q(what), list(pc))
            });
            let reach = raw(reach.collect());
            out += &format!(
                ",\"dead\":{},\"pc\":{pc},\"inputs\":{inputs},\"texts\":{texts},\"valid\":{valid},\"reach\":{reach}",
                enc.dead
            );
        }
        out += "}\n";
        // An obligation's struct facts are those of its query text (the
        // assumptions asserted, then the goal negated): the union of each
        // assertion's, read once per assumption that the row before lacks.
        let mut prev: &[String] = &[];
        let mut own: Vec<BTreeSet<String>> = Vec::new();
        for o in &enc.obls {
            let (code, s, msg, goal) = (o.code, o.span, q(&o.msg), q(&o.goal));
            let shared = prev.iter().zip(&o.assumptions).take_while(|(a, b)| a == b);
            let shared = shared.count();
            prev = &o.assumptions;
            let rest = &o.assumptions[shared..];
            own.truncate(shared);
            own.extend(
                rest.iter()
                    .map(|a| prog.struct_fact_set(&format!("(assert {a})"))),
            );
            let mut facts = prog.struct_fact_set(&format!("(assert (not {}))", o.goal));
            facts.extend(own.iter().flatten().cloned());
            let (given, facts) = (list(rest), q(&assertions(&facts)));
            let shown = o.shown.as_ref();
            let shown = shown.map_or("null".to_string(), |(n, v, ty)| value(n, v, ty));
            let sub = match &o.sub {
                None => "null".to_string(),
                Some(Err((why, hidden))) => {
                    format!("{{\"error\":{},\"hidden\":{}}}", q(why), list(hidden))
                }
                Some(Ok(b)) => {
                    let vars = b
                        .vars
                        .iter()
                        .map(|(n, s)| format!("[{},{}]", q(n), q(s.name())));
                    format!(
                        "{{\"logic\":{},\"decls\":{},\"hyps\":{},\"goal\":{},\"vars\":{},\"guards\":{}}}",
                        q(b.logic),
                        list(&b.decls),
                        list(&b.hyps),
                        q(&b.goal),
                        raw(vars.collect()),
                        list(&b.guards)
                    )
                }
            };
            out += &format!(
                "{{\"obl\":{name},\"code\":\"{code}\",\"file\":{},\"lo\":{},\"hi\":{},\"msg\":{msg},\"shared\":{shared},\"assumptions\":{given},\"goal\":{goal},\"facts\":{facts},\"shown\":{shown},\"sub\":{sub}}}\n",
                s.file, s.lo, s.hi
            );
        }
    }
    REACH.with(|r| r.set(reaching));
    out
}

/// `bmb dump smt-queries`: per definition, what `bmb verify --emit-smt`
/// writes of it before the solver's first answer, with no solver: a
/// `queries` row with its script (per obligation the abstracted query, the
/// probe and the full query, or the sub-proof's query; the retries that
/// follow an answer are not there) and its legend, as `smt::canonical_script`
/// gives them. Then, per definition, a `reach` row: every form each of its
/// reach points may be asked in (`vacuous_ends`). The pass is the first of
/// the proof gate (ADR-0029 §2): in a program with escapes, the one without
/// trusted facts. Nothing is shared between the rows: queries repeat their
/// bases, and the dump of a large program is large (2.5 GB for this
/// compiler's own port in BMB).
pub fn dump_queries(p: &Program, t: &Tables) -> String {
    let q = crate::diag::json_str;
    let mut out = String::new();
    for reach in [false, true] {
        let pass = (!t.may_untrusted.is_empty()).then(|| TrustPass {
            trusted: false,
            untrusted: close(&t.external),
        });
        TRUST.with(|x| *x.borrow_mut() = pass);
        let prev = (FIRST.replace(true), REACH.replace(reach));
        let o = verify_pass(p, t, &mut Diags::default(), 0, None, None, false, None);
        FIRST.set(prev.0);
        REACH.set(prev.1);
        TRUST.with(|x| *x.borrow_mut() = None);
        let row = if reach { "reach" } else { "queries" };
        for (def, script) in o.scripts {
            let (text, legend) = smt::canonical_script(&script);
            let (text, legend) = (q(&text), q(&legend));
            out += &format!(
                "{{\"{row}\":{},\"script\":{text},\"legend\":{legend}}}\n",
                q(&def)
            );
        }
    }
    out
}

/// Each of `facts` asserted, one per line.
fn assertions(facts: &BTreeSet<String>) -> String {
    facts.iter().map(|f| format!("(assert {f})\n")).collect()
}

/// The definitions of `p` and the spec fn instances of `t` (`prepare`).
pub fn prog_of<'p>(p: &'p Program, t: &'p Tables) -> Prog<'p> {
    let mut defs = collect(p, t);
    for (key, (base, sub)) in &t.insts {
        let d = &defs[base];
        let inst = Def {
            f: d.f,
            mod_path: d.mod_path.clone(),
            tsub: sub.clone(),
            inst: true,
        };
        defs.insert(key.clone(), inst);
    }
    let mut enums = enum_dts(t);
    // The selectors of recursive structs move into their own table.
    let struct_sels = enums
        .1
        .values_mut()
        .flat_map(|d| std::mem::take(&mut d.leaves))
        .collect();
    let dts = &enums.1;
    let selectors = dts
        .values()
        .flat_map(|d| {
            d.ctors
                .iter()
                .flat_map(|(c, fs)| fs.iter().map(move |(sel, _)| (sel.clone(), c.clone())))
        })
        .collect();
    let struct_ctors = dts
        .values()
        .filter(|d| d.arb.is_some())
        .filter_map(|d| d.ctors.first().map(|(c, _)| c.clone()))
        .collect();
    let prog = Prog {
        defs,
        t,
        enums,
        selectors,
        struct_ctors,
        struct_sels,
        valid_memo: RefCell::default(),
        valid_touches: RefCell::default(),
        spec_reads: RefCell::default(),
        param_types: RefCell::default(),
        payloads: RefCell::default(),
    };
    if !whole_queries() {
        prog.project_specs();
    }
    prog
}

/// The sorts of a generic definition's type parameters (ADR-0046 §4) and a
/// value of each (the base of an empty array). A parameter bounded by
/// `Ord` has an uninterpreted total order `le` (reflexive, antisymmetric,
/// transitive, total: the contract of the built-in `Ord`).
fn sort_decls(sig: &FnSig) -> String {
    sig.generics
        .iter()
        .map(|g| {
            let s = sort_of(&TypeKind::Param(g.name.clone()));
            let mut d = format!(
                "(declare-sort {s} 0)\n(declare-const {} {s})\n",
                sym(&format!("'{}.default", g.name))
            );
            if g.bounds.iter().any(|b| b == "Ord") {
                let le = sym(&format!("'{}.le", g.name));
                d.push_str(&format!(
                    "(declare-fun {le} ({s} {s}) Bool)\n\
                     (assert (forall ((a {s})) (! ({le} a a) :pattern (({le} a a)))))\n\
                     (assert (forall ((a {s}) (b {s})) (! (=> (and ({le} a b) ({le} b a)) (= a b)) :pattern (({le} a b) ({le} b a)))))\n\
                     (assert (forall ((a {s}) (b {s}) (c {s})) (! (=> (and ({le} a b) ({le} b c)) ({le} a c)) :pattern (({le} a b) ({le} b c)))))\n\
                     (assert (forall ((a {s}) (b {s})) (! (or ({le} a b) ({le} b a)) :pattern (({le} a b)))))\n"
                ));
            }
            d
        })
        .collect()
}

/// An ordering comparison of `a` and `b` of type `t` (Rust `Ord`): the
/// sort's total order for a type parameter, `false < true` for `bool`,
/// integer order otherwise.
pub fn ord_term(op: BinOp, t: &TypeKind, a: &str, b: &str) -> String {
    match t {
        TypeKind::Param(n) => {
            let le = sym(&format!("'{n}.le"));
            match op {
                BinOp::Le => format!("({le} {a} {b})"),
                BinOp::Ge => format!("({le} {b} {a})"),
                BinOp::Lt => format!("(and ({le} {a} {b}) (not (= {a} {b})))"),
                _ => format!("(and ({le} {b} {a}) (not (= {a} {b})))"),
            }
        }
        TypeKind::Bool => match op {
            BinOp::Le => format!("(=> {a} {b})"),
            BinOp::Ge => format!("(=> {b} {a})"),
            BinOp::Lt => format!("(and (not {a}) {b})"),
            _ => format!("(and {a} (not {b}))"),
        },
        _ => {
            let o = match op {
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                _ => ">=",
            };
            format!("({o} {a} {b})")
        }
    }
}

#[derive(Debug, Clone)]
pub struct FnStatus {
    pub path: String,
    pub obligations: usize,
    pub failed: usize,
    /// How the definition's proof stands when it has no failure (ADR-0029
    /// §2): `Proved` without trusted facts, `Assumed` with them, `External`
    /// for `#[external_body]` (no obligations).
    pub trust: Trust,
    /// Solver resource units over all obligations, and the largest single one
    /// (compare with the pinned rlimit to see how close a proof is to failing).
    pub rlimit_total: u64,
    pub rlimit_max: u64,
    /// Queries the wall-clock backstop ended instead of the rlimit: nonzero means this definition's result depends on the
    /// machine. Status lines carry it only when nonzero.
    pub backstop: usize,
}

/// An obligation's identity: diagnostic code and source span `(file, lo, hi)`.
pub type ObKey = (&'static str, u32, u32, u32);

/// What proving found. The default is the outcome of not proving: no
/// statuses, nothing proven.
#[derive(Default)]
pub struct Outcome {
    pub statuses: Vec<FnStatus>,
    /// Obligations proved at every symbolic visit; code generation may drop
    /// the corresponding runtime check (DESIGN.md principle 9).
    pub proven: BTreeSet<ObKey>,
    /// SMT-LIB script per definition, as sent to the solver (without model queries).
    pub scripts: BTreeMap<String, String>,
    /// Under `vacuous_ends` only: the points of each definition whose path
    /// condition the solver refutes.
    pub vacuous: Vec<(String, Span, &'static str)>,
    /// Under `vacuous_ends` only: what deciding the reach points cost.
    pub reach_cost: SatCost,
    /// The definitions code generation compiles with every check (ADR-0029
    /// §4): those that are not `proved` and every definition they reach.
    /// Their checks are not missing proofs.
    pub checked: BTreeSet<String>,
    /// Per `assumed` definition: its obligations that only trusted facts
    /// prove (those that failed without them, ADR-0029 §5).
    pub assumed_obligations: BTreeMap<String, usize>,
}

/// What a satisfiability check (`vacuous_ends`, `preconditions_satisfiable`)
/// cost the solver: the `rlimit` of every query it sent
/// (probes, full queries, ground-instance retries) and the number of its
/// points or functions left undecided. An undecided one is not reported,
/// so this cost is the check's only trace of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SatCost {
    pub rlimit: u64,
    pub undecided: usize,
}

/// Whether a query's answer is undecided: `unknown`, or a limit ended the
/// query before it answered (the `rlimit` in a command before `check-sat`,
/// the memory limit). What follows an undecided query (the
/// ground-instance retry, the bounded search) follows either.
fn undecided(a: &Result<Answer, String>) -> bool {
    match a {
        Ok(Answer::Unknown(_)) => true,
        Ok(_) => false,
        Err(e) => smt::limit_reason(e).is_some(),
    }
}

/// Whether the resource limit ended the query of answer `a`: the one
/// undecided answer a larger limit can change.
fn at_rlimit(a: &Result<Answer, String>) -> bool {
    match a {
        Ok(Answer::Unknown(why)) => {
            !why.contains("timeout") && (why.contains("canceled") || why.contains("resource"))
        }
        Ok(_) => false,
        Err(e) => !smt::out_of_memory(e) && e.contains("canceled"),
    }
}

/// `check-sat`, adding the query's `rlimit` to `spent` when it answered.
fn check_sat_counted(sol: &mut Solver, spent: &mut u64) -> Result<Answer, String> {
    let a = sol.check_sat();
    if a.is_ok()
        && let Ok(u) = sol.rlimit_used()
    {
        *spent += u;
    }
    a
}

/// The limit of a reach point's query (`vacuous_ends`): a refutation comes
/// fast, a model may take long.
const REACH_LIMIT: &str = "(set-option :rlimit 1000000)";

/// The reach-point query `q` (assertions) over the encoder's declarations
/// `decls` as an exact bit-vector query (`subproof::bit_vector_sat`), when every integer constant it uses is
/// asserted in an integer type's range and it names nothing else than
/// constants: no definition is then relevant to it.
fn bv_reach(decls: &str, q: &str) -> Option<crate::subproof::SatQuery> {
    use crate::subproof::Const;
    use smt::Sexp;
    let Sexp::List(forms) = smt::parse(&format!("({q})"))? else {
        return None;
    };
    let mut asserts = Vec::new();
    for f in forms {
        match f {
            Sexp::List(mut xs) if xs.len() == 2 && xs[0] == Sexp::Atom("assert".into()) => {
                asserts.push(xs.pop().expect("an assertion"));
            }
            _ => return None,
        }
    }
    // `(and (<= lo x) (<= x hi))`: the range of `x`.
    let mut ranges: BTreeMap<String, (i128, i128)> = BTreeMap::new();
    for a in &asserts {
        let Sexp::List(xs) = a else { continue };
        let [and, l, h] = xs.as_slice() else { continue };
        let (Sexp::List(l), Sexp::List(h)) = (l, h) else {
            continue;
        };
        if and != &Sexp::Atom("and".into()) || l.len() != 3 || h.len() != 3 {
            continue;
        }
        let le = Sexp::Atom("<=".into());
        if l[0] != le || h[0] != le || l[2] != h[1] {
            continue;
        }
        let (Some(lo), Some(hi), Sexp::Atom(x)) = (
            numeral(&smt::print(&l[1])),
            numeral(&smt::print(&h[2])),
            &l[2],
        ) else {
            continue;
        };
        ranges.insert(x.clone(), (lo, hi));
    }
    let mut consts = Vec::new();
    for d in decls.lines() {
        let Some(Sexp::List(xs)) = smt::parse(d) else {
            continue;
        };
        let [kw, Sexp::Atom(name), sort] = xs.as_slice() else {
            continue;
        };
        if kw != &Sexp::Atom("declare-const".into()) {
            continue;
        }
        let c = match smt::print(sort).as_str() {
            "Int" => ranges.get(name).and_then(|&(lo, hi)| {
                IntTy::ALL
                    .into_iter()
                    .find(|i| i.min_value() == lo && i.max_value() == hi)
                    .map(Const::Int)
            }),
            "Bool" => Some(Const::Bool),
            other => other
                .strip_prefix("(_ BitVec ")
                .and_then(|w| w.strip_suffix(')'))
                .and_then(|w| w.parse().ok())
                .map(Const::Bv),
        };
        if let Some(c) = c {
            consts.push((name.clone(), c));
        }
    }
    crate::subproof::bit_vector_sat(&asserts, &consts).ok()
}

thread_local! {
    /// Set by `vacuous_ends`: record reach points, check them instead of the
    /// obligations.
    static REACH: Cell<bool> = const { Cell::new(false) };
    /// Set by `contract_refinements`: the comparison of each listed
    /// definition, encoded instead of its body; the obligations each one
    /// made are recorded.
    static REFINE: RefCell<Option<Refining>> = const { RefCell::new(None) };
    /// The trust of the pass being run (ADR-0029 §2), set by
    /// `verify_trusting`; `None` (a program without escapes) trusts all.
    static TRUST: RefCell<Option<TrustPass>> = const { RefCell::new(None) };
    /// Set by `dump_queries`: no solver is started, so a definition's script
    /// is what is written before the first answer.
    static FIRST: Cell<bool> = const { Cell::new(false) };
}

/// The trust level of a definition's proof (ADR-0029 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trust {
    #[default]
    Proved,
    Assumed,
    External,
}

impl Trust {
    pub fn name(self) -> &'static str {
        match self {
            Trust::Proved => "proved",
            Trust::Assumed => "assumed",
            Trust::External => "external",
        }
    }
}

/// One pass of `verify_trusting`: whether trusted facts enter the proof
/// (`assume`, the `ensures` of the `untrusted` callees and the validity of
/// what they give back), and which callees
/// are not `proved`.
struct TrustPass {
    trusted: bool,
    untrusted: BTreeSet<String>,
}

/// Whether the current pass assumes `assume` facts.
fn trusts_assumptions() -> bool {
    TRUST.with(|t| t.borrow().as_ref().is_none_or(|t| t.trusted))
}

/// Whether the current pass assumes callee `path`'s `ensures`.
fn trusts_callee(path: &str) -> bool {
    TRUST.with(|t| {
        t.borrow()
            .as_ref()
            .is_none_or(|t| t.trusted || !t.untrusted.contains(path))
    })
}

/// Where the obligations of `Enc::refines` stand.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RefineAt {
    /// A trait impl function against its trait (E0817): the `ensures`
    /// obligations at the function's name.
    Trait,
    /// Two versions of a definition: each obligation at
    /// its clause, the result shown in a counterexample.
    Version { own_domain: bool },
}

/// One contract comparison of `contract_refinements`: the definition it
/// is listed under (the refiner) against `decl`, as a trait impl
/// function's contract against its trait's (ADR-0046 §4): `decl`'s
/// `requires` imply each of the refiner's, and `decl`'s `requires` with
/// the refiner's `ensures` imply each of `decl`'s `ensures`.
#[derive(Clone, Debug)]
pub struct RefineJob {
    pub decl: String,
    /// `decl`'s type parameters by the refiner's (by position).
    pub tsub: BTreeMap<String, TypeKind>,
    /// The `ensures` obligations assume the refiner's own `requires` in
    /// place of `decl`'s: both sides' `ensures` compared on the
    /// refiner's domain.
    pub own_domain: bool,
}

struct Refining {
    jobs: BTreeMap<String, RefineJob>,
    /// The obligations each refiner made: (code, span).
    made: Vec<(String, Vec<(&'static str, Span)>)>,
}

/// The answer to one obligation of a contract comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClauseAnswer {
    Proved,
    /// The solver found a model: the counterexample (inputs, and the result
    /// for an `ensures` clause), as Rust values, and the spec fns the query
    /// saw only by name (the model interprets them freely, as a caller's
    /// proof that does not reveal them may).
    Refuted {
        counterexample: String,
        opaque: Vec<String>,
    },
    /// Unknown, resource limit, or no solver (G1: never a guess).
    Undecided(String),
}

/// The contract comparisons `jobs` (`weaken.rs`), each by the
/// prover's own encoding: the refiner's parameters on entry, the spec fns
/// its `#[uses]` reveals, every obligation on a reset solver with the
/// pinned `rlimit` and the ground-instance retry. No body is encoded.
/// Returns, per refiner, each obligation's span and answer, in the order
/// made: `requires` obligations at the refiner's clauses, `ensures`
/// obligations at `decl`'s.
pub fn contract_refinements(
    p: &Program,
    t: &Tables,
    jobs: BTreeMap<String, RefineJob>,
) -> BTreeMap<String, Vec<(Span, ClauseAnswer)>> {
    let only: BTreeSet<String> = jobs.keys().cloned().collect();
    let prev = REFINE.with(|r| {
        r.replace(Some(Refining {
            jobs,
            made: Vec::new(),
        }))
    });
    let mut diags = Diags::default();
    let o = verify_impl(p, t, &mut diags, 0, None, Some(&only), false, None);
    let made = REFINE
        .with(|r| std::mem::replace(&mut *r.borrow_mut(), prev))
        .map(|r| r.made)
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    for (path, obls) in made {
        let answers = obls
            .into_iter()
            .map(|(code, span)| {
                let key = (code, span.file, span.lo, span.hi);
                let at = |d: &&Diag| d.span == span;
                let answer = if o.proven.contains(&key) {
                    ClauseAnswer::Proved
                } else if let Some(d) = diags.items.iter().find(|d| at(d) && d.code == code) {
                    let cex = d
                        .message
                        .split_once("; counterexample: ")
                        .map_or("", |(_, c)| c);
                    // The hint `with_hint` attaches names them.
                    let opaque = d
                        .fix
                        .as_ref()
                        .and_then(|f| f.message.strip_prefix("the proof sees "))
                        .and_then(|m| m.split_once(" only by name"))
                        .map(|(names, _)| {
                            names
                                .split(", ")
                                .map(|n| n.trim_matches('`').to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    ClauseAnswer::Refuted {
                        counterexample: cex.to_string(),
                        opaque,
                    }
                } else {
                    let why = diags
                        .items
                        .iter()
                        .find(at)
                        .or_else(|| diags.items.iter().find(|d| d.code == "E0812"))
                        .map_or("not decided".to_string(), |d| {
                            // The reason, without the prover's own names
                            // and an unconfirmed model.
                            let m = &d.message;
                            let m = m
                                .find("solver could not decide")
                                .map_or(m.as_str(), |k| &m[k..]);
                            m.split("; unconfirmed counterexample")
                                .next()
                                .unwrap_or(m)
                                .to_string()
                        });
                    ClauseAnswer::Undecided(why)
                };
                (span, answer)
            })
            .collect();
        out.insert(path, answers);
    }
    out
}

/// The points of a definition that its own encoding makes unreachable: each loop exit and the end of each executable body,
/// with the path condition there (contracts, revealed definitions, loop
/// invariants, callee postconditions) refuted by the solver. In a verified
/// function with satisfiable preconditions this cannot happen honestly:
/// proved obligations never trap, every loop has a decreasing measure, so
/// the end is reached. A refuted point means its proofs hold vacuously:
/// contradictory contracts, or a fault in the encoding (the loop-length fault was one).
/// An undecided point is not reported; it is counted in the cost.
pub fn vacuous_ends(p: &Program, t: &Tables) -> (Vec<(String, Span, &'static str)>, SatCost) {
    let prev = REACH.with(|r| r.replace(true));
    let o = verify_impl(p, t, &mut Diags::default(), 0, None, None, false, None);
    REACH.with(|r| r.set(prev));
    (o.vacuous, o.reach_cost)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    S(String),
    A {
        elems: String,
        len: String,
    },
    Unit,
    /// A struct, field by field in declaration order (ADR-0027 §1).
    Struct(Vec<Val>),
    /// A slice of structs, one SMT array per leaf (ADR-0027 §2): `elem` has
    /// the element's shape with an array term at each leaf.
    Arr {
        elem: Box<Val>,
        len: String,
    },
}

impl Val {
    pub fn s(&self) -> String {
        match self {
            Val::S(t) => t.clone(),
            Val::Unit => "true".into(),
            Val::A { .. } => panic!("array used as scalar"),
            Val::Struct(_) | Val::Arr { .. } => panic!("data value used as scalar"),
        }
    }
}

/// Element `i` of a slice of structs.
pub fn select_val(elem: &Val, i: &str) -> Val {
    match elem {
        Val::S(a) => Val::S(format!("(select {a} {i})")),
        Val::Struct(fs) => Val::Struct(fs.iter().map(|f| select_val(f, i)).collect()),
        // An array inside the element: its leaves are
        // arrays over the outer index; a fixed length is a constant, an
        // inner `Vec`'s is one more array.
        Val::A { elems, len } => Val::A {
            elems: format!("(select {elems} {i})"),
            len: select_len(len, i),
        },
        Val::Arr { elem, len } => Val::Arr {
            elem: Box::new(select_val(elem, i)),
            len: select_len(len, i),
        },
        v => panic!("not an element template {v:?}"),
    }
}

/// The range of every inner `Vec` length in element template `v` of type
/// `e` (its lengths are arrays over the outer index), at the first level.
pub fn inner_len_facts(v: &Val, e: &TypeKind, tb: &Tables, out: &mut Vec<String>) {
    if let (Some(fs), Val::Struct(xs)) = (flat_fields(e, tb), v) {
        for ((_, ft), x) in fs.iter().zip(xs) {
            inner_len_facts(x, ft, tb, out);
        }
        return;
    }
    if let (TypeKind::Ref { .. }, Val::A { len, .. } | Val::Arr { len, .. }) = (e, v)
        && !fixed_len(len)
    {
        let x = format!("(select {len} k)");
        out.push(format!(
            "(forall ((k Int)) (! (and (<= 0 {x}) (<= {x} {})) :pattern ({x})))",
            len_max(&elem_ty(e))
        ));
    }
}

/// The range of every integer in element template `v` of type `e`, which is
/// `depth` arrays deep, however deep it lies: what a lemma may read.
fn elem_facts(
    v: &Val,
    e: &TypeKind,
    tb: &Tables,
    depth: usize,
    of: &mut dyn FnMut(&TypeKind, String) -> Vec<String>,
    out: &mut Vec<String>,
) {
    let (ty, a, n) = match (flat_fields(e, tb), v) {
        (Some(fs), Val::Struct(xs)) => {
            for ((_, ft), x) in fs.iter().zip(xs) {
                elem_facts(x, ft, tb, depth, of, out);
            }
            return;
        }
        (_, Val::Arr { elem, .. }) => return elem_facts(elem, &elem_ty(e), tb, depth + 1, of, out),
        (_, Val::A { elems, .. }) => (elem_ty(e), elems, depth + 1),
        (_, Val::S(a)) => (e.clone(), a, depth),
        _ => return,
    };
    let x = (0..n).fold(a.clone(), |x, i| format!("(select {x} k{i})"));
    let vars: String = (0..n).map(|i| format!("(k{i} Int)")).collect();
    let fs = of(&ty, x.clone());
    if !fs.is_empty() {
        let r = and(&fs);
        out.push(format!("(forall ({vars}) (! {r} :pattern ({x})))"));
    }
}

/// Whether an element template's length is a fixed constant (a numeral),
/// not the array of an inner `Vec`'s lengths.
pub fn fixed_len(len: &str) -> bool {
    len.parse::<u64>().is_ok()
}

pub fn select_len(len: &str, i: &str) -> String {
    if fixed_len(len) {
        len.to_string()
    } else {
        format!("(select {len} {i})")
    }
}

pub fn store_len(len: &str, i: &str, x: &str) -> String {
    if fixed_len(len) {
        len.to_string()
    } else {
        format!("(store {len} {i} {x})")
    }
}

/// The longest `copy_within` with constant bounds encoded as stores.
const COPY_UNROLL: u64 = 16;

/// The leaf arrays of two element templates of the same type, paired
/// (`copy_within`): every array over the outer index, inner lengths that
/// are arrays included, fixed lengths left out.
pub fn leaf_pairs(new: &Val, old: &Val, out: &mut Vec<(String, String)>) {
    match (new, old) {
        (Val::S(n), Val::S(o)) => out.push((n.clone(), o.clone())),
        (Val::Struct(ns), Val::Struct(os)) => {
            ns.iter().zip(os).for_each(|(n, o)| leaf_pairs(n, o, out))
        }
        (Val::A { elems: n, len: nl }, Val::A { elems: o, len: ol }) => {
            out.push((n.clone(), o.clone()));
            if !fixed_len(nl) {
                out.push((nl.clone(), ol.clone()));
            }
        }
        (Val::Arr { elem: n, len: nl }, Val::Arr { elem: o, len: ol }) => {
            leaf_pairs(n, o, out);
            if !fixed_len(nl) {
                out.push((nl.clone(), ol.clone()));
            }
        }
        (n, o) => panic!("element {n:?} does not match {o:?}"),
    }
}

/// The number of places from `lo` to `hi`, when both are constants.
fn span_of(lo: &str, hi: &str) -> Option<u64> {
    let (lo, hi) = (lo.parse::<u64>().ok()?, hi.parse::<u64>().ok()?);
    Some(hi.saturating_sub(lo))
}

/// The length and the elements of a `Vec`, an array or a slice.
fn seq_parts(v: Val) -> (String, Val) {
    match v {
        Val::A { elems, len } => (len, Val::S(elems)),
        Val::Arr { elem, len } => (len, *elem),
        v => panic!("elements of {v:?}"),
    }
}

/// The element arrays of a slice of structs with element `i` set to `v`.
pub fn store_val(elem: &Val, i: &str, v: &Val) -> Val {
    match (elem, v) {
        (Val::S(a), Val::S(x)) => Val::S(format!("(store {a} {i} {x})")),
        (Val::Struct(fs), Val::Struct(xs)) => {
            Val::Struct(fs.iter().zip(xs).map(|(f, x)| store_val(f, i, x)).collect())
        }
        (Val::A { elems, len }, Val::A { elems: x, len: xl }) => Val::A {
            elems: format!("(store {elems} {i} {x})"),
            len: store_len(len, i, xl),
        },
        (Val::Arr { elem, len }, Val::Arr { elem: x, len: xl }) => Val::Arr {
            elem: Box::new(store_val(elem, i, x)),
            len: store_len(len, i, xl),
        },
        // The value of an expression that does not end (`return`, `break`,
        // `continue`: the checker gives it the type `!`, which fits any
        // element): what follows is dead, and the elements stay as they are.
        (e, Val::Unit) => e.clone(),
        (e, v) => panic!("element {v:?} does not match {e:?}"),
    }
}

/// The SMT terms a value is passed as (spec fn arguments): its scalars, an
/// array's elements and length, a struct's fields in order, recursively.
pub fn flatten(v: &Val, out: &mut Vec<String>) {
    match v {
        Val::S(t) => out.push(t.clone()),
        Val::A { elems, len } => {
            out.push(elems.clone());
            out.push(len.clone());
        }
        Val::Struct(fs) => fs.iter().for_each(|f| flatten(f, out)),
        Val::Arr { elem, len } => {
            flatten_elem(elem, out);
            out.push(len.clone());
        }
        Val::Unit => {}
    }
}

/// Some value of type `t` (the base of an empty array): the
/// default scalar, each field's, the first variant with default payloads
/// that does not need a value of an enum being built (a recursive type,
/// ADR-0047: the checker ensures one exists, E0421).
pub fn default_val(t: &TypeKind, tb: &Tables) -> Val {
    default_in(t, tb, &mut Vec::new()).expect("a type with a finite value")
}

fn default_in(t: &TypeKind, tb: &Tables, building: &mut Vec<String>) -> Option<Val> {
    if dt_struct(t, tb) {
        return Some(Val::S(arb(t)));
    }
    if let Some(fs) = flat_fields(t, tb) {
        let mut out = Vec::new();
        for (_, ft) in &fs {
            out.push(default_in(ft, tb, building)?);
        }
        return Some(Val::Struct(out));
    }
    if let Some(vs) = variants(t, tb) {
        let ts = crate::check::ty_str(t);
        if building.contains(&ts) {
            return None;
        }
        building.push(ts);
        let found = vs.iter().find_map(|(v, ps)| {
            let mut leaves = Vec::new();
            for pt in ps {
                flatten(&default_in(pt, tb, building)?, &mut leaves);
            }
            let c = ctor(t, v);
            Some(Val::S(if leaves.is_empty() {
                c
            } else {
                format!("({c} {})", leaves.join(" "))
            }))
        });
        building.pop();
        return found;
    }
    Some(match t {
        TypeKind::Param(n) => Val::S(sym(&format!("'{n}.default"))),
        TypeKind::Array(e, n) => match const_elems(&e.kind, &elem_default(&e.kind, tb), tb) {
            Val::S(elems) => Val::A {
                elems,
                len: n.to_string(),
            },
            elem => Val::Arr {
                elem: Box::new(elem),
                len: n.to_string(),
            },
        },
        TypeKind::Unit => Val::Unit,
        // An empty `Vec` (an inner one's default).
        _ if is_array(t) => {
            let e = elem_ty(t);
            match const_elems(&e, &elem_default(&e, tb), tb) {
                Val::S(elems) => Val::A {
                    elems,
                    len: "0".into(),
                },
                elem => Val::Arr {
                    elem: Box::new(elem),
                    len: "0".into(),
                },
            }
        }
        _ => Val::S(default_of(t).to_string()),
    })
}

/// The value an array of `e` holds at every element by default: the
/// default value, or for a recursive struct (whose default holds such an
/// array) an arbitrary one, `arb`.
pub fn elem_default(e: &TypeKind, tb: &Tables) -> Val {
    if dt_struct(e, tb) {
        Val::S(arb(e))
    } else {
        default_val(e, tb)
    }
}

/// The arbitrary constant of a recursive struct's datatype.
fn arb(t: &TypeKind) -> String {
    sym(&format!("{}::'arb", crate::check::ty_str(value_ty(t))))
}

/// The element arrays of an array whose every element is `v` (of type
/// `e`): one constant array, or one per leaf for an aggregate element.
pub fn const_elems(e: &TypeKind, v: &Val, tb: &Tables) -> Val {
    if !agg_elem(e, tb) {
        return Val::S(format!("((as const (Array Int {})) {})", sort_of(e), v.s()));
    }
    let mut ls = Vec::new();
    elem_leaves(e, tb, "", &mut ls);
    let mut terms = Vec::new();
    flatten_elem_of(v, e, tb, &mut terms);
    let consts: Vec<String> = ls
        .iter()
        .zip(terms)
        .map(|((_, sort), x)| format!("((as const (Array Int {sort})) {x})"))
        .collect();
    elem_template(e, tb, &mut consts.into_iter())
}

/// The longest fixed array whose `==` is written element by element.
const UNROLL_EQ: usize = 16;

/// The leaf arrays of an element template (`elem_leaves` order): inner
/// fixed lengths are constants, not terms.
pub fn flatten_elem(v: &Val, out: &mut Vec<String>) {
    match v {
        Val::S(t) => out.push(t.clone()),
        Val::A { elems, len } => {
            out.push(elems.clone());
            if !fixed_len(len) {
                out.push(len.clone());
            }
        }
        Val::Arr { elem, len } => {
            flatten_elem(elem, out);
            if !fixed_len(len) {
                out.push(len.clone());
            }
        }
        Val::Struct(fs) => fs.iter().for_each(|f| flatten_elem(f, out)),
        Val::Unit => {}
    }
}

/// The leaf terms of one element value `v` of type `e`, in
/// `elem_leaves` order (an inner `Vec`'s length is a leaf even when it is
/// a numeral).
pub fn flatten_elem_of(v: &Val, e: &TypeKind, tb: &Tables, out: &mut Vec<String>) {
    if let Some(fs) = flat_fields(e, tb) {
        if let Val::Struct(xs) = v {
            for ((_, ft), x) in fs.iter().zip(xs) {
                flatten_elem_of(x, ft, tb, out);
            }
        }
        return;
    }
    match (e, v) {
        (TypeKind::Array(inner, _), Val::A { elems, .. }) if !agg_elem(&inner.kind, tb) => {
            out.push(elems.clone())
        }
        (TypeKind::Array(inner, _), Val::Arr { elem, .. }) => {
            flatten_elem_of(elem, &inner.kind, tb, out)
        }
        (TypeKind::Ref { inner, .. }, Val::A { elems, len }) => {
            let _ = inner;
            out.push(elems.clone());
            out.push(len.clone());
        }
        (TypeKind::Ref { inner, .. }, Val::Arr { elem, len }) => {
            if let TypeKind::Slice(el) = &inner.kind {
                flatten_elem_of(elem, &el.kind, tb, out);
            }
            out.push(len.clone());
        }
        (_, Val::Unit) => {}
        (_, v) => flatten_elem(v, out),
    }
}

/// Whether an array of `e` holds its elements as one array per leaf
/// (ADR-0027 §2): structs and fixed-size arrays.
pub fn agg_elem(e: &TypeKind, tb: &Tables) -> bool {
    flat_fields(e, tb).is_some() || is_array(e)
}

/// The leaves of an element of type `e`, each with the sort of its value
/// for one element: a struct's fields in order, an inner array's leaves
/// one array level deeper (its fixed length is a constant).
pub fn elem_leaves(e: &TypeKind, tb: &Tables, suffix: &str, out: &mut Vec<(String, String)>) {
    if let Some(fs) = flat_fields(e, tb) {
        for (n, ft) in &fs {
            elem_leaves(ft, tb, &format!("{suffix}.{n}"), out);
        }
        return;
    }
    match e {
        TypeKind::Unit => {}
        TypeKind::Array(inner, _) => {
            let mut el = Vec::new();
            elem_leaves(&inner.kind, tb, &format!("{suffix}.e"), &mut el);
            out.extend(el.into_iter().map(|(n, s)| (n, format!("(Array Int {s})"))));
        }
        // An inner `Vec`: its leaves one level deeper and
        // its length.
        TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Slice(_)) => {
            let el = elem_ty(e);
            let mut l = Vec::new();
            elem_leaves(&el, tb, &format!("{suffix}.e"), &mut l);
            out.extend(l.into_iter().map(|(n, s)| (n, format!("(Array Int {s})"))));
            out.push((format!("{suffix}.len"), "Int".into()));
        }
        t => out.push((suffix.to_string(), sort_of(t))),
    }
}

/// The element template of type `e` whose leaf arrays are `terms` (the
/// inverse of `flatten_elem`).
pub fn elem_template(e: &TypeKind, tb: &Tables, terms: &mut impl Iterator<Item = String>) -> Val {
    if let Some(fs) = flat_fields(e, tb) {
        return Val::Struct(
            fs.iter()
                .map(|(_, ft)| elem_template(ft, tb, terms))
                .collect(),
        );
    }
    match e {
        TypeKind::Unit => Val::Unit,
        TypeKind::Array(inner, n) if agg_elem(&inner.kind, tb) => Val::Arr {
            elem: Box::new(elem_template(&inner.kind, tb, terms)),
            len: n.to_string(),
        },
        TypeKind::Array(_, n) => Val::A {
            elems: terms.next().expect("array leaf"),
            len: n.to_string(),
        },
        TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Slice(_)) => {
            let el = elem_ty(e);
            if agg_elem(&el, tb) {
                let elem = Box::new(elem_template(&el, tb, terms));
                Val::Arr {
                    elem,
                    len: terms.next().expect("length leaf"),
                }
            } else {
                let elems = terms.next().expect("array leaf");
                Val::A {
                    elems,
                    len: terms.next().expect("length leaf"),
                }
            }
        }
        _ => Val::S(terms.next().expect("scalar leaf")),
    }
}

/// One SMT leaf of a value: a scalar, or an array's elements or length
/// (`Some(n)` for a fixed-size array).
pub enum Leaf {
    Scalar(TypeKind),
    /// A recursive struct (`dt_struct`): a value of its sort.
    Dt(TypeKind),
    Elems(TypeKind),
    /// One leaf array of an array of aggregates: the sort of one element's leaf.
    Leaves(String),
    Len(TypeKind, Option<u64>),
}

impl Leaf {
    fn sort(&self) -> String {
        match self {
            Leaf::Scalar(t) | Leaf::Dt(t) => sort_of(t),
            Leaf::Elems(e) => format!("(Array Int {})", sort_of(e)),
            Leaf::Leaves(s) => format!("(Array Int {s})"),
            Leaf::Len(..) => "Int".into(),
        }
    }

    /// What every value of the leaf satisfies (ADR-0017 §3).
    pub fn fact(&self, x: &str) -> Option<String> {
        match self {
            Leaf::Scalar(t) => range(t, x),
            Leaf::Dt(_) => None,
            Leaf::Elems(_) | Leaf::Leaves(_) => None,
            Leaf::Len(_, Some(n)) => Some(format!("(= {x} {n})")),
            Leaf::Len(e, None) => Some(format!("(and (<= 0 {x}) (<= {x} {}))", len_max(e))),
        }
    }
}

/// The fields of the struct `t` denotes (through a reference), in
/// declaration order.
/// A generic struct's field types are those of the instance `t`.
#[track_caller]
pub(crate) fn struct_fields(t: &TypeKind, tb: &Tables) -> Option<Vec<(String, TypeKind)>> {
    let t = match t {
        TypeKind::Ref { inner, .. } => &inner.kind,
        t => t,
    };
    let TypeKind::Named { path, .. } = t else {
        return None;
    };
    match tb.adts.get(&path.join("::")) {
        Some(
            a @ crate::check::Adt {
                kind: crate::check::AdtKind::Struct(fs),
                ..
            },
        ) => {
            if crate::touch::on() {
                crate::touch::touch("fields", &a.path, std::panic::Location::caller());
            }
            let m = crate::check::adt_subst(a, t);
            Some(
                fs.iter()
                    .map(|(n, ft)| (n.clone(), crate::check::subst(ft, &m)))
                    .collect(),
            )
        }
        _ => None,
    }
}

/// The variants of the enum `t` denotes (through a reference), in
/// declaration order, with their payload types. `Option` is `None, Some`,
/// `Result` is `Ok, Err` (ADR-0026).
pub(crate) fn enum_variants(t: &TypeKind, tb: &Tables) -> Option<Vec<(String, Vec<TypeKind>)>> {
    let t = match t {
        TypeKind::Ref { inner, .. } => &inner.kind,
        t => t,
    };
    let TypeKind::Named { path, args } = t else {
        return None;
    };
    match (path.join("::").as_str(), args.as_slice()) {
        ("Option", [a]) => Some(vec![
            ("None".into(), Vec::new()),
            ("Some".into(), vec![a.kind.clone()]),
        ]),
        ("Result", [a, b]) => Some(vec![
            ("Ok".into(), vec![a.kind.clone()]),
            ("Err".into(), vec![b.kind.clone()]),
        ]),
        (p, _) => match tb.adts.get(p) {
            Some(
                a @ crate::check::Adt {
                    kind: crate::check::AdtKind::Enum(vs),
                    ..
                },
            ) => {
                crate::touch::named("variants", p);
                let m = crate::check::adt_subst(a, t);
                Some(
                    vs.iter()
                        .map(|(n, ps)| {
                            (
                                n.clone(),
                                ps.iter().map(|p| crate::check::subst(p, &m)).collect(),
                            )
                        })
                        .collect(),
                )
            }
            _ => None,
        },
    }
}

/// Whether `t` (through a reference) is a struct that contains itself
/// through structs alone: a datatype of one constructor, not a tuple of
/// leaves (ADR-0047 §3).
pub fn dt_struct(t: &TypeKind, tb: &Tables) -> bool {
    let _reads = crate::touch::force("recursive");
    struct_fields(t, tb).is_some() && crate::check::struct_cycle(t, &tb.adts)
}

/// The fields of a struct the encoder holds as a tuple of leaves: every
/// struct but a recursive one (`dt_struct`).
#[track_caller]
fn flat_fields(t: &TypeKind, tb: &Tables) -> Option<Vec<(String, TypeKind)>> {
    if dt_struct(t, tb) {
        return None;
    }
    struct_fields(t, tb)
}

/// The constructor name of a recursive struct's datatype: the struct's.
fn dt_ctor_name(t: &TypeKind) -> String {
    match value_ty(t) {
        TypeKind::Named { path, .. } => path.last().cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

/// The variants of the datatype of `t`: an enum's, or the one constructor
/// of a recursive struct with its fields as the payload.
fn variants(t: &TypeKind, tb: &Tables) -> Option<Vec<(String, Vec<TypeKind>)>> {
    let _reads = crate::touch::scope("variants");
    if dt_struct(t, tb) {
        let fs = struct_fields(t, tb)?;
        return Some(vec![(
            dt_ctor_name(t),
            fs.into_iter().map(|(_, ft)| ft).collect(),
        )]);
    }
    enum_variants(t, tb)
}

/// The type without a reference around it.
pub(crate) fn value_ty(t: &TypeKind) -> &TypeKind {
    match t {
        TypeKind::Ref { inner, .. } if !matches!(inner.kind, TypeKind::Slice(_)) => &inner.kind,
        t => t,
    }
}

/// The constructor symbol of variant `v` of enum `t` (ADR-0027 §3).
fn ctor(t: &TypeKind, v: &str) -> String {
    sym(&format!("{}::{v}", crate::check::ty_str(value_ty(t))))
}

/// The selector leaves of payload position `k` of variant `v`.
fn payload_leaves(
    t: &TypeKind,
    v: &str,
    k: usize,
    pt: &TypeKind,
    tb: &Tables,
) -> Vec<(String, Leaf)> {
    let mut ls = Vec::new();
    leaves(pt, tb, &payload_base(t, v, k), &mut ls);
    ls
}

/// What the selectors of payload position `k` of variant `v` are named
/// from.
fn payload_base(t: &TypeKind, v: &str, k: usize) -> String {
    format!("{}::{v}.{k}", crate::check::ty_str(value_ty(t)))
}

/// Whether a value of type `t` holds an array anywhere (its SMT equality
/// would compare elements past the length).
fn has_array(t: &TypeKind, tb: &Tables) -> bool {
    fn go(t: &TypeKind, tb: &Tables, seen: &mut BTreeSet<String>) -> bool {
        if is_array(t) {
            return true;
        }
        // A recursive type is visited once.
        if !seen.insert(crate::check::ty_str(t)) {
            return false;
        }
        if let Some(fs) = flat_fields(t, tb) {
            return fs.iter().any(|(_, ft)| go(ft, tb, seen));
        }
        variants(t, tb).is_some_and(|vs| {
            vs.iter()
                .any(|(_, ps)| ps.iter().any(|pt| go(pt, tb, seen)))
        })
    }
    go(t, tb, &mut BTreeSet::new())
}

/// Whether an element of type `t` holds an enum whose payload has an array:
/// what that payload holds is not asked of a call (`type_facts`), so it is
/// not known of an element.
fn open_enum(t: &TypeKind, tb: &Tables) -> bool {
    if holds_itself(t, tb) {
        return false;
    }
    if is_array(t) {
        return open_enum(&elem_ty(t), tb);
    }
    match variants(value_ty(t), tb) {
        Some(_) => has_array(value_ty(t), tb),
        None => {
            flat_fields(value_ty(t), tb).is_some_and(|fs| fs.iter().any(|(_, f)| open_enum(f, tb)))
        }
    }
}

/// Whether a value of type `t` can hold another of its type (a recursive
/// type): comparing it part by part would not end.
fn holds_itself(t: &TypeKind, tb: &Tables) -> bool {
    let (mut seen, mut todo) = (BTreeSet::new(), vec![t.clone()]);
    while let Some(c) = todo.pop() {
        let mut parts: Vec<TypeKind> = Vec::new();
        parts.extend(variants(&c, tb).into_iter().flatten().flat_map(|v| v.1));
        parts.extend(flat_fields(&c, tb).into_iter().flatten().map(|f| f.1));
        if is_array(&c) {
            parts = vec![elem_ty(&c)];
        }
        if parts.iter().any(|p| value_ty(p) == value_ty(t)) {
            return true;
        }
        parts.retain(|p| seen.insert(crate::check::ty_str(p)));
        todo.extend(parts);
    }
    false
}

/// An enum instance as the encoder declares it: constructor symbols and
/// their fields (selector symbol, sort).
struct Dt {
    ctors: Vec<(String, Vec<(String, String)>)>,
    /// A recursive struct's arbitrary constant (`arb`).
    arb: Option<String>,
    /// A recursive struct's selectors with their leaves.
    leaves: Vec<(String, Leaf)>,
    /// The base its selectors of each payload are named from
    /// (`payload_leaves`), with the payload's type.
    payloads: Vec<(String, TypeKind)>,
}

/// Every enum instance a program uses, by type text, and the order that
/// lists each one after the enums its payloads name.
fn enum_dts(tb: &Tables) -> (Vec<String>, BTreeMap<String, Dt>) {
    fn visit(t: &TypeKind, tb: &Tables, order: &mut Vec<String>, dts: &mut BTreeMap<String, Dt>) {
        match t {
            TypeKind::Array(e, _) | TypeKind::Slice(e) => return visit(&e.kind, tb, order, dts),
            TypeKind::Ref { inner, .. } => return visit(&inner.kind, tb, order, dts),
            TypeKind::Named { .. } => {}
            _ => return,
        }
        if let Some(fs) = flat_fields(t, tb) {
            for (_, ft) in &fs {
                visit(ft, tb, order, dts);
            }
            return;
        }
        let Some(vs) = variants(t, tb) else {
            return;
        };
        let ts = crate::check::ty_str(t);
        if dts.contains_key(&ts) {
            return;
        }
        dts.insert(
            ts.clone(),
            Dt {
                ctors: Vec::new(),
                arb: dt_struct(t, tb).then(|| arb(t)),
                leaves: Vec::new(),
                payloads: Vec::new(),
            },
        );
        let mut ctors = Vec::new();
        let mut kept = Vec::new();
        let mut payloads = Vec::new();
        let is_struct = dt_struct(t, tb);
        for (v, ps) in &vs {
            let mut fields = Vec::new();
            for (k, pt) in ps.iter().enumerate() {
                visit(pt, tb, order, dts);
                payloads.push((payload_base(t, v, k), pt.clone()));
                for (name, leaf) in payload_leaves(t, v, k, pt, tb) {
                    fields.push((sym(&name), leaf.sort()));
                    if is_struct {
                        kept.push((sym(&name), leaf));
                    }
                }
            }
            ctors.push((ctor(t, v), fields));
        }
        let d = dts.get_mut(&ts).expect("inserted");
        d.ctors = ctors;
        d.leaves = kept;
        d.payloads = payloads;
        order.push(ts);
    }
    let mut all: Vec<&TypeKind> = tb.types.values().collect();
    all.extend(tb.inst_types.iter());
    all.extend(tb.locals.values().flat_map(|m| m.values()));
    // A built-in's types count where it is called (ADR-0091 §4): a
    // program that does not call one declares nothing for it.
    for sig in tb.fns.values().filter(|s| !s.builtin) {
        all.extend(sig.params.iter());
        all.push(&sig.ret);
    }
    let mut order = Vec::new();
    let mut dts: BTreeMap<String, Dt> = BTreeMap::new();
    // A type text met again is not walked again: the walk of a type
    // depends on its text alone, and after it every datatype under the
    // type is in `dts`, so a second walk from here adds nothing. A program
    // has an expression type for every expression and few distinct ones.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for t in all {
        if seen.insert(crate::check::ty_str(t)) {
            visit(t, tb, &mut order, &mut dts);
        }
    }
    (order, dts)
}

/// Every enum instance a program uses, as (constructor prefix, sort,
/// `declare-datatypes`), dependencies first. Recursive enums (ADR-0047 §3,
/// through a `Box`, which the encoder does not see) are declared together
/// with the enums of their cycle, under the first one's entry (the others'
/// entries name it).
fn datatypes(tb: &Tables) -> Vec<(String, String, String)> {
    let (all, dts) = enum_dts(tb);
    datatypes_of(&all, &dts)
}

/// The datatype declarations of a program (`datatypes_of`: key prefix, sort
/// and declaration, dependencies first) with, for each, the earlier ones
/// whose sort its declaration names. The relation is a property of the
/// program: read once here, not per query (`needed_decls` closes each
/// query's datatypes over it, and a definition has hundreds of queries).
struct Dts {
    rows: Vec<(String, String, String)>,
    names: Vec<Vec<usize>>,
}

impl Dts {
    fn of(rows: Vec<(String, String, String)>) -> Dts {
        let names = (0..rows.len())
            .map(|i| {
                (0..i)
                    .filter(|&j| rows[i].2.contains(rows[j].1.as_str()))
                    .collect()
            })
            .collect();
        Dts { rows, names }
    }
}

impl std::ops::Deref for Dts {
    type Target = [(String, String, String)];
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

/// `datatypes` of the enum instances `enum_dts` found.
fn datatypes_of(all: &[String], dts: &BTreeMap<String, Dt>) -> Vec<(String, String, String)> {
    // Recursive structs are handles, `Int` under the
    // struct's sort name, declared before every datatype, with their
    // selector functions after them. Not datatypes: Z3 4.15.4 does not end
    // satisfiable queries over a datatype nested in an array whose every
    // constructor holds it, and not uninterpreted sorts: with a quantified
    // spec fn its model search ran to the resource limit where `Int`
    // handles answer at once (measured against Z3 4.15.4).
    //
    // The order of the declarations is a property of the types alone: by type text here, by depth below. The order of first
    // use in the program put a definition's declarations in another order
    // when an unrelated definition was added before it, so its script, and
    // with it the solver's cost, changed while its proof key did not.
    let mut structs: Vec<String> = all
        .iter()
        .filter(|ts| dts[*ts].arb.is_some())
        .cloned()
        .collect();
    structs.sort();
    let mut order: Vec<String> = all
        .iter()
        .filter(|ts| dts[*ts].arb.is_none())
        .cloned()
        .collect();
    order.sort();
    // The enums each one's fields name (by sort symbol).
    let deps: BTreeMap<String, Vec<String>> = dts
        .iter()
        .map(|(ts, d)| {
            let sorts: Vec<&String> = d
                .ctors
                .iter()
                .flat_map(|(_, fs)| fs.iter().map(|(_, s)| s))
                .collect();
            let named = order
                .iter()
                .filter(|o| {
                    let s = sym(o);
                    sorts.iter().any(|x| x.contains(s.as_str()))
                })
                .cloned()
                .collect();
            (ts.clone(), named)
        })
        .collect();
    // Tarjan's components, dependencies first.
    struct Tarjan<'a> {
        deps: &'a BTreeMap<String, Vec<String>>,
        index: BTreeMap<String, usize>,
        low: BTreeMap<String, usize>,
        stack: Vec<String>,
        on: BTreeSet<String>,
        out: Vec<Vec<String>>,
    }
    impl Tarjan<'_> {
        fn go(&mut self, v: &str) {
            let i = self.index.len();
            self.index.insert(v.to_string(), i);
            self.low.insert(v.to_string(), i);
            self.stack.push(v.to_string());
            self.on.insert(v.to_string());
            for w in self.deps[v].clone() {
                if !self.index.contains_key(&w) {
                    self.go(&w);
                    let lw = self.low[&w];
                    let lv = self.low.get_mut(v).expect("visited");
                    *lv = (*lv).min(lw);
                } else if self.on.contains(&w) {
                    let iw = self.index[&w];
                    let lv = self.low.get_mut(v).expect("visited");
                    *lv = (*lv).min(iw);
                }
            }
            if self.low[v] == self.index[v] {
                let mut comp = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.on.remove(&w);
                    let done = w == v;
                    comp.push(w);
                    if done {
                        break;
                    }
                }
                comp.reverse();
                self.out.push(comp);
            }
        }
    }
    let mut tj = Tarjan {
        deps: &deps,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on: BTreeSet::new(),
        out: Vec::new(),
    };
    for ts in &order {
        if !tj.index.contains_key(ts) {
            tj.go(ts);
        }
    }
    let ctor_text = |c: &String, fs: &Vec<(String, String)>| {
        if fs.is_empty() {
            format!("({c})")
        } else {
            let f: Vec<String> = fs.iter().map(|(n, s)| format!("({n} {s})")).collect();
            format!("({c} {})", f.join(" "))
        }
    };
    let mut out: Vec<(String, String, String)> = structs
        .iter()
        .map(|ts| {
            (
                format!("|{ts}::"),
                sym(ts),
                format!("(define-sort {} () Int)", sym(ts)),
            )
        })
        .collect();
    // A component comes after the ones its payloads name (its depth), and
    // among those of one depth by the text of its first type. Both are read
    // off the types, so two declarations keep their order in every program
    // that has both.
    let mut comps: Vec<Vec<String>> = tj.out;
    for c in &mut comps {
        c.sort();
    }
    let comp_of: BTreeMap<String, usize> = comps
        .iter()
        .enumerate()
        .flat_map(|(i, c)| c.iter().map(move |ts| (ts.clone(), i)))
        .collect();
    let mut depth: Vec<usize> = vec![0; comps.len()];
    for (i, c) in comps.iter().enumerate() {
        // Tarjan lists a component after the ones it names.
        depth[i] = c
            .iter()
            .flat_map(|ts| deps[ts].iter())
            .map(|w| comp_of[w])
            .filter(|j| *j != i)
            .map(|j| depth[j] + 1)
            .max()
            .unwrap_or(0);
    }
    let mut by_depth: Vec<usize> = (0..comps.len()).collect();
    by_depth.sort_by(|a, b| (depth[*a], &comps[*a][0]).cmp(&(depth[*b], &comps[*b][0])));
    for comp in by_depth.into_iter().map(|i| &comps[i]) {
        let heads: Vec<String> = comp.iter().map(|ts| format!("({} 0)", sym(ts))).collect();
        let bodies: Vec<String> = comp
            .iter()
            .map(|ts| {
                let cs: Vec<String> = dts[ts]
                    .ctors
                    .iter()
                    .map(|(c, fs)| ctor_text(c, fs))
                    .collect();
                format!("({})", cs.join(" "))
            })
            .collect();
        let decl = format!(
            "(declare-datatypes ({}) ({}))",
            heads.join(" "),
            bodies.join(" ")
        );
        let first = sym(&comp[0]);
        out.push((format!("|{}::", comp[0]), first.clone(), decl));
        for ts in &comp[1..] {
            out.push((
                format!("|{ts}::"),
                sym(ts),
                format!("; {} is declared with {first}", sym(ts)),
            ));
        }
    }
    for ts in &structs {
        let d = &dts[ts];
        let mut decl = String::new();
        for (_, fs) in &d.ctors {
            for (sel, sort) in fs {
                decl.push_str(&format!("(declare-fun {sel} ({}) {sort})\n", sym(ts)));
            }
        }
        decl.push_str(&format!(
            "(declare-const {} {})",
            d.arb.as_ref().expect("a recursive struct"),
            sym(ts)
        ));
        out.push((format!("|{ts}::"), sym(ts), decl));
    }
    out
}

/// Whether a result of type `t` is several SMT functions, one per leaf: a
/// struct or an array.
fn split_result(t: &TypeKind, tb: &Tables) -> bool {
    is_array(t) || flat_fields(t, tb).is_some()
}

/// The SMT functions of spec fn `path`: one, or one per leaf of a struct
/// or array result (`|geo::mid.x|`), with their result sorts.
fn spec_funs(path: &str, tb: &Tables) -> Vec<(String, String)> {
    let ret = &tb.fns[path].ret;
    if !split_result(ret, tb) {
        return vec![(sym(path), sort_of(ret))];
    }
    let mut ls = Vec::new();
    leaves(ret, tb, path, &mut ls);
    ls.iter().map(|(n, l)| (sym(n), l.sort())).collect()
}

/// What marks spec fn `path` in a query text: its symbol, or the prefix of
/// its leaf symbols.
fn spec_key(path: &str, tb: &Tables) -> String {
    if split_result(&tb.fns[path].ret, tb) {
        format!("|{path}.")
    } else {
        sym(path)
    }
}

/// The result symbol of executable function `path` (ADR-0177): one SMT
/// function per leaf of its result, each with its leaf. The base name is
/// the path with `!r`, which no other symbol of a query starts with (the
/// result of a call in code is `path.result@n`).
fn result_funs(path: &str, tb: &Tables) -> Vec<(String, Leaf)> {
    let mut ls = Vec::new();
    leaves(&tb.fns[path].ret, tb, &format!("{path}!r"), &mut ls);
    ls.into_iter().map(|(n, l)| (sym(&n), l)).collect()
}

/// What marks the result symbol of `path` in a query text.
fn result_key(path: &str) -> String {
    format!("|{path}!r")
}

/// The declarations of the result symbol of `path`, one per leaf of the
/// result as (symbol, declaration): a query declares the leaves it names.
/// With each, what an executable value of that leaf always holds, at every
/// application: the range of an integer leaf and of the elements of an
/// integer array, the bound of a length. A struct's invariant is not among
/// them (ADR-0177).
fn result_decls(path: &str, tb: &Tables) -> Vec<(String, String)> {
    let sig = &tb.fns[path];
    let sorts = param_sorts(&sig.params, tb);
    let binders: Vec<String> = sorts
        .iter()
        .enumerate()
        .map(|(i, s)| format!("(|r!a{i}| {s})"))
        .collect();
    let args: Vec<String> = (0..sorts.len()).map(|i| format!("|r!a{i}|")).collect();
    let mut out = Vec::new();
    for (f, leaf) in result_funs(path, tb) {
        let mut decl = format!("(declare-fun {f} ({}) {})", sorts.join(" "), leaf.sort());
        let app = if args.is_empty() {
            f.clone()
        } else {
            format!("({f} {})", args.join(" "))
        };
        let fact = match &leaf {
            Leaf::Scalar(t) => range(t, &app),
            Leaf::Len(e, None) => Some(format!("(and (<= 0 {app}) (<= {app} {}))", len_max(e))),
            Leaf::Elems(e) => range(e, &format!("(select {app} |r!k|)"))
                .map(|r| format!("(forall ((|r!k| Int)) (! {r} :pattern ((select {app} |r!k|))))")),
            _ => None,
        };
        if let Some(fact) = fact {
            decl.push('\n');
            decl.push_str(&if args.is_empty() {
                format!("(assert {fact})")
            } else {
                format!(
                    "(assert (forall ({}) (! {fact} :pattern ({app}))))",
                    binders.join(" ")
                )
            });
        }
        out.push((f, decl));
    }
    out
}

fn field_index(t: &TypeKind, tb: &Tables, name: &str) -> usize {
    let at = struct_fields(t, tb)
        .and_then(|fs| fs.iter().position(|(n, _)| n == name))
        .unwrap_or_else(|| panic!("no field `{name}` in {t:?}"));
    if crate::touch::on()
        && let TypeKind::Named { path, .. } = value_ty(t)
    {
        crate::touch::field(&path.join("::"), at);
    }
    at
}

/// The leaves of a value of type `t`, named `base` + a suffix, in the order
/// `flatten` writes them.
pub fn leaves(t: &TypeKind, tb: &Tables, base: &str, out: &mut Vec<(String, Leaf)>) {
    if let Some(fs) = flat_fields(t, tb) {
        for (n, ft) in &fs {
            leaves(ft, tb, &format!("{base}.{n}"), out);
        }
        return;
    }
    match t {
        TypeKind::Unit => {}
        _ if is_array(t) => {
            let e = elem_ty(t);
            let n = match t {
                TypeKind::Array(_, n) => Some(*n),
                _ => None,
            };
            // A struct or array element: one array per leaf (ADR-0027 §2).
            if agg_elem(&e, tb) {
                let mut el = Vec::new();
                elem_leaves(&e, tb, "", &mut el);
                for (suf, sort) in el {
                    out.push((format!("{base}.e{suf}"), Leaf::Leaves(sort)));
                }
            } else {
                out.push((format!("{base}.e"), Leaf::Elems(e.clone())));
            }
            out.push((format!("{base}.len"), Leaf::Len(e, n)));
        }
        TypeKind::Ref { inner, .. } => leaves(&inner.kind, tb, base, out),
        _ if dt_struct(t, tb) => out.push((base.to_string(), Leaf::Dt(t.clone()))),
        _ => out.push((base.to_string(), Leaf::Scalar(t.clone()))),
    }
}

/// The value of type `t` whose leaves are `terms` (the inverse of `flatten`).
pub fn build(t: &TypeKind, tb: &Tables, terms: &mut impl Iterator<Item = String>) -> Val {
    if let Some(fs) = flat_fields(t, tb) {
        return Val::Struct(fs.iter().map(|(_, ft)| build(ft, tb, terms)).collect());
    }
    match t {
        TypeKind::Unit => Val::Unit,
        _ if is_array(t) => {
            let e = elem_ty(t);
            if agg_elem(&e, tb) {
                let elem = Box::new(elem_template(&e, tb, terms));
                let len = terms.next().expect("length leaf");
                return Val::Arr { elem, len };
            }
            let elems = terms.next().expect("array leaf");
            let len = terms.next().expect("length leaf");
            Val::A { elems, len }
        }
        TypeKind::Ref { inner, .. } => build(&inner.kind, tb, terms),
        _ => Val::S(terms.next().expect("scalar leaf")),
    }
}

/// A step from a variable to the place an assignment writes.
pub enum Step {
    Field(usize),
    /// Field `k` of a recursive struct of type `t` (`dt_struct`).
    DtField(usize, TypeKind),
    Index(String),
}

/// The fields of the recursive struct value `x` of type `t`, one value per
/// field (its selectors applied to `x`).
pub fn dt_fields(t: &TypeKind, x: &str, tb: &Tables) -> Vec<Val> {
    let name = dt_ctor_name(t);
    let fs = struct_fields(t, tb).expect("a struct");
    fs.iter()
        .enumerate()
        .map(|(k, (_, ft))| {
            let terms: Vec<String> = payload_leaves(t, &name, k, ft, tb)
                .iter()
                .map(|(n, _)| format!("({} {x})", sym(n)))
                .collect();
            build(ft, tb, &mut terms.into_iter())
        })
        .collect()
}

/// `v` with the place at `steps` replaced by `new`; `mk` builds a
/// recursive struct value from its fields (`Enc::mk_struct`).
fn set_at(
    v: Val,
    steps: &[Step],
    new: Val,
    tb: &Tables,
    mk: &mut dyn FnMut(&TypeKind, Vec<Val>) -> Val,
) -> Val {
    match (steps.split_first(), v) {
        (None, _) => new,
        (Some((Step::Field(k), rest)), Val::Struct(mut fs)) => {
            let f = std::mem::replace(&mut fs[*k], Val::Unit);
            fs[*k] = set_at(f, rest, new, tb, mk);
            Val::Struct(fs)
        }
        (Some((Step::DtField(k, t), rest)), Val::S(x)) => {
            let mut fs = dt_fields(t, &x, tb);
            let f = std::mem::replace(&mut fs[*k], Val::Unit);
            fs[*k] = set_at(f, rest, new, tb, mk);
            mk(t, fs)
        }
        (Some((Step::Index(i), rest)), Val::Arr { elem, len }) => {
            let cur = select_val(&elem, i);
            let new = set_at(cur, rest, new, tb, mk);
            Val::Arr {
                elem: Box::new(store_val(&elem, i, &new)),
                len,
            }
        }
        // A scalar element, or a recursive struct one.
        (Some((Step::Index(i), rest)), Val::A { elems, len }) => {
            let cur = Val::S(format!("(select {elems} {i})"));
            let new = set_at(cur, rest, new, tb, mk);
            Val::A {
                elems: format!("(store {elems} {i} {})", new.s()),
                len,
            }
        }
        (_, v) => panic!("place does not match value {v:?}"),
    }
}

/// `ite(c, a, b)` on values of one type, leaf by leaf.
pub fn ite_val(c: &str, a: &Val, b: &Val) -> Val {
    match (a, b) {
        (Val::S(x), Val::S(y)) => Val::S(ite(c, x, y)),
        (Val::A { elems: e1, len: l1 }, Val::A { elems: e2, len: l2 }) => Val::A {
            elems: ite(c, e1, e2),
            len: ite(c, l1, l2),
        },
        (Val::Struct(xs), Val::Struct(ys)) => {
            Val::Struct(xs.iter().zip(ys).map(|(x, y)| ite_val(c, x, y)).collect())
        }
        (Val::Arr { elem: e1, len: l1 }, Val::Arr { elem: e2, len: l2 }) => Val::Arr {
            elem: Box::new(ite_val(c, e1, e2)),
            len: ite(c, l1, l2),
        },
        _ => Val::Unit,
    }
}

struct Obl {
    code: &'static str,
    span: Span,
    msg: String,
    assumptions: Vec<String>,
    goal: String,
    /// A sub-proof (`assert(e) by (bit_vector)`, ADR-0048 §4): its own
    /// query in place of the assumptions and goal, or why `e` has none
    /// (and the spec fns it would unfold that `#[uses]` does not reveal).
    sub: Option<Result<crate::subproof::Query, (String, Vec<String>)>>,
    /// A value the counterexample shows besides the inputs: the one an
    /// invariant obligation is about (E0823, ADR-0060 §4).
    shown: Option<(String, Val, TypeKind)>,
}

struct Def<'p> {
    f: &'p FnDef,
    mod_path: String,
    /// An instance of a generic spec fn: the substitution of its type
    /// parameters (empty otherwise: a generic definition is proved over its
    /// parameters as sorts).
    tsub: BTreeMap<String, TypeKind>,
    /// An instance (`Tables::insts`): declared and revealed, not proved.
    inst: bool,
}

pub struct Prog<'p> {
    defs: BTreeMap<String, Def<'p>>,
    t: &'p Tables,
    /// The enum instances of the program and their order (`enum_dts`),
    /// walked once: the selector tables below, the declarations of a query
    /// (`Prog::datatypes`) and the payload types are read off it.
    enums: (Vec<String>, BTreeMap<String, Dt>),
    /// The constructor of every enum selector symbol (structural
    /// `decreases`, ADR-0047 §3).
    selectors: BTreeMap<String, String>,
    /// The constructors of recursive structs (`dt_struct`): every program
    /// value of such a type is one.
    struct_ctors: BTreeSet<String>,
    /// The leaf of every recursive struct selector (`Prog::struct_facts`).
    struct_sels: BTreeMap<String, Leaf>,
    /// Whether a type has a validity (`needs_valid`), by its text.
    valid_memo: RefCell<BTreeMap<String, bool>>,
    /// Touch audit only (`crate::touch`): the types `needs_valid` went
    /// through for each answer it keeps, recorded again at each question.
    valid_touches: RefCell<BTreeMap<String, crate::touch::Rec>>,
    /// The parameter leaves each spec fn reads (`Prog::project_specs`): its
    /// SMT function takes those and no others.
    spec_reads: RefCell<BTreeMap<String, Vec<bool>>>,
    /// The types of the parameters of the program's functions, by the
    /// parameter's name (`fields_read`: a bound leaf `x!p.f` is a leaf of
    /// one of them).
    param_types: RefCell<Option<ParamTypes>>,
    /// The type of each datatype payload, by the base its selectors are
    /// named from (`fields_read`).
    payloads: RefCell<Option<BTreeMap<String, TypeKind>>>,
}

/// Whether a type as written is one whose length changes: a `Vec` or a
/// `String` (both a byte or element array and a length to the encoder; a
/// `String` was missed here, so a loop or a callee growing one kept its
/// old length).
fn growable(t: &TypeKind) -> bool {
    match t {
        TypeKind::Named { path, .. } => {
            path.len() == 1 && (path[0] == "Vec" || path[0] == "String")
        }
        TypeKind::Vec(_) | TypeKind::String => true,
        _ => false,
    }
}

/// Symbolic state of one definition.
pub struct Enc<'p, 'q> {
    prog: &'q Prog<'p>,
    path: String,
    /// The executable functions whose result symbol a specification this
    /// proof sees names (`names_result`), once asked.
    result_named: Option<BTreeSet<String>>,
    mod_path: String,
    /// The substitution of the type parameters of the definition whose text
    /// is being translated (a callee's contract, an instance's body) into
    /// the query's types.
    tsub: BTreeMap<String, TypeKind>,
    /// Unit whose names the specification being translated refers to.
    spec_mod: String,
    pub decls: Vec<String>,
    counters: BTreeMap<String, u32>,
    /// What each base a value's constants were named from holds
    /// (`fields_read`): the type of the value, or of its elements.
    roots: BTreeMap<String, Vec<Root>>,
    pc: Vec<String>,
    /// The facts a fresh constant has by its type or its validity: a query
    /// that reads none of a fact's constants leaves it out with them.
    leaf_facts: BTreeSet<String>,
    vars: BTreeMap<String, Val>,
    /// The order in which each local was first bound (ADR-0063 §2): merges
    /// and loop heads walk locals in this order, not by name, so a renamed
    /// local leaves the query text the same.
    var_rank: BTreeMap<String, usize>,
    old: BTreeMap<String, Val>,
    entry_measure: Option<(String, bool)>,
    obls: Vec<Obl>,
    /// Obligations that hold by their own text (a goal that folded to
    /// `true`, as a shift by a local of a known value): nothing is asked,
    /// and code generation drops their checks as it does a proved one's
    /// (found by the conformance suite).
    trivial: Vec<(&'static str, Span)>,
    /// Entry constants of the parameters, for counterexamples: (name, terms,
    /// type).
    inputs: Vec<(String, Val, TypeKind)>,
    /// Spec translation: enclosing conditions, and the recursion check context.
    spec_pc: Vec<String>,
    term_check: Option<(usize, String, bool)>,
    /// The `forall`s around the specification being translated: bound
    /// declarations, their range facts, and `spec_pc`'s length on entry.
    foralls: Vec<(Vec<String>, Vec<String>, usize)>,
    /// Per enclosing `forall`, its `#[trigger]` terms: each one a list of
    /// alternatives (a struct-valued trigger has one per leaf).
    triggers: Vec<Vec<Vec<String>>>,
    bound: u32,
    /// Under `vacuous_ends`: each reach point and its path condition.
    reach: Vec<(Span, &'static str, Vec<String>)>,
    /// The current path has returned or left a loop (ADR-0049 §3): what
    /// follows on it does not run, and a join takes the other paths.
    dead: bool,
    /// The loops around the code being encoded, innermost last.
    loops: Vec<VLoop>,
    /// The arms of `&mut` matches being encoded, innermost last: the place
    /// matched, its type, the variant, and the bindings with the payload
    /// values (ADR-0055).
    backs: Vec<MutArm>,
    /// Encoding ghost code (ADR-0062 §2): a `proof fn` body or a `proof`
    /// block. Its expressions are specifications (no overflow or index
    /// obligations); its effects are the facts it proves.
    ghost: bool,
    /// In a `proof` block, the variables that hold values of code: each is
    /// in its type at every depth. A value built in a proof may hold what
    /// is outside its type, `O::A(x - 1)` (ADR-0202).
    coded: BTreeSet<String>,
    /// The parameters of the `proof fn` proved: every call proves that what
    /// they hold is in its type.
    typed: BTreeSet<String>,
    /// The field, with its type, that is read of the element translated next.
    part: Option<(usize, TypeKind)>,
    /// The text values known valid UTF-8 here, bytes and length
    /// (`assume_text`).
    texts: Vec<(String, String)>,
    /// Type invariants (ADR-0060 §2, `invariants.rs`): the validity
    /// symbols declared, the nesting depth of element quantifiers (their
    /// bound index: the same value gets the same text), and the definitions
    /// of the recursive types' validity functions (ground instances).
    valid_decl: BTreeSet<String>,
    valid_depth: u32,
    valid_defs: Vec<AxiomParts>,
    /// The sorts of the type parameters in scope (`sort_decls`).
    sorts: String,
    /// A closure's struct, and where its literals were evaluated: the state
    /// there and the value (`in_place`).
    site: Option<(String, Vec<(Self, Val)>)>,
    /// The value of the closure whose `call` this encodes.
    captured: Option<Val>,
}

/// An arm of a `match` on `&mut` the path is inside: the place matched, its
/// type and variant, the bindings (`None` is `_`) and the payload's values
/// on entry.
type MutArm = (Expr, TypeKind, String, Vec<Option<Ident>>, Vec<Val>);

/// A loop a `break` or `continue` may leave (ADR-0049 §3).
struct VLoop {
    label: Option<String>,
    /// The path condition's length at the head of the iteration: what was
    /// assumed in the iteration up to a `break` follows it.
    start: usize,
    invariants: Vec<Expr>,
    decreases: Option<Expr>,
    /// The measure at the head of the iteration.
    measure: Option<String>,
    /// Each `break`: the iteration's path condition there, the state, and
    /// the value it carries.
    breaks: Vec<(Vec<String>, BTreeMap<String, Val>, Val)>,
    /// A range `for`'s variable and bounds: the end of an iteration (the
    /// body's or a `continue`) steps it (ADR-0049 §2).
    step: Option<ForStep>,
    /// The length of `backs` when the loop began.
    backs: usize,
    /// The loop, and the locals it havocs that have a validity: valid
    /// again when an iteration goes back to the head (ADR-0060 §2).
    span: Span,
    valid_vars: Vec<(String, TypeKind)>,
}

/// A range `for`: `var` from `lo` to `hi` (excluded, or included), the
/// bounds evaluated once on entry.
#[derive(Clone)]
struct ForStep {
    var: String,
    ty: TypeKind,
    lo: String,
    hi: String,
    inclusive: bool,
    span: Span,
}

/// A range `for`'s head invariant at `i`: `lo <= i && (i <= hi || i ==
/// lo)` (the second part also holds on entry to an empty range).
fn for_bounds(st: &ForStep, i: &str) -> String {
    format!(
        "(and {} (or {} (= {i} {})))",
        ord_term(BinOp::Le, &st.ty, &st.lo, i),
        ord_term(BinOp::Le, &st.ty, i, &st.hi),
        st.lo
    )
}

/// `(select a i)` as (`a`, `i`).
pub fn select_app(t: &str) -> Option<(&str, &str)> {
    let inner = t.strip_prefix("(select ")?.strip_suffix(')')?;
    let (mut depth, mut quoted) = (0i32, false);
    for (k, c) in inner.char_indices() {
        match c {
            '|' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ' ' if !quoted && depth == 0 => return Some((&inner[..k], &inner[k + 1..])),
            _ => {}
        }
    }
    None
}

/// `(f a)` as (`f`, `a`): an application of a symbol to one argument (a
/// selector application in a measure term).
pub fn sel_app(t: &str) -> Option<(&str, &str)> {
    let inner = t.strip_prefix('(')?.strip_suffix(')')?;
    let head_end = if let Some(q) = inner.strip_prefix('|') {
        q.find('|')? + 2
    } else {
        inner.find(' ')?
    };
    let (head, rest) = inner.split_at(head_end);
    let arg = rest.strip_prefix(' ')?;
    // One balanced argument.
    let mut depth = 0i32;
    let mut quoted = false;
    for (i, c) in arg.char_indices() {
        match c {
            '|' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ' ' if !quoted && depth == 0 && i + 1 < arg.len() => return None,
            _ => {}
        }
    }
    Some((head, arg))
}

pub fn num(v: i128) -> String {
    if v < 0 {
        format!("(- {})", -v)
    } else {
        v.to_string()
    }
}

/// The numeral of `-v` for a literal `v`: a literal has up to 128 bits, so
/// its value may lie above `i128`.
fn neg_lit(v: u128) -> String {
    if v == 0 {
        v.to_string()
    } else {
        format!("(- {v})")
    }
}

fn sort_of(t: &TypeKind) -> String {
    match t {
        TypeKind::Bool => "Bool".into(),
        TypeKind::F64 => "Float64".into(),
        // A type parameter is an uninterpreted sort (ADR-0046 §4).
        TypeKind::Param(n) => sym(&format!("'{n}")),
        // An enum is a datatype named after its type (ADR-0027 §3).
        TypeKind::Named { .. } => sym(&crate::check::ty_str(t)),
        TypeKind::Ref { inner, .. } if !matches!(inner.kind, TypeKind::Slice(_)) => {
            sort_of(&inner.kind)
        }
        _ => "Int".into(),
    }
}

pub fn elem_ty(t: &TypeKind) -> TypeKind {
    match t {
        TypeKind::Array(e, _) => e.kind.clone(),
        // A reference to an array comes from a generic `&T` at an array
        // type: its elements are the array's.
        TypeKind::Ref { inner, .. } => match &inner.kind {
            TypeKind::Slice(e) | TypeKind::Array(e, _) => e.kind.clone(),
            // A `Vec` or `String` type argument is seen as `&[T]`.
            r @ TypeKind::Ref { .. } => elem_ty(r),
            other => other.clone(),
        },
        TypeKind::Slice(e) => e.kind.clone(),
        other => other.clone(),
    }
}

pub fn is_array(t: &TypeKind) -> bool {
    matches!(t, TypeKind::Array(..))
        || matches!(t, TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Slice(_)))
}

pub fn range(t: &TypeKind, x: &str) -> Option<String> {
    t.int().map(|i| range_int(i, x))
}

pub fn range_int(i: IntTy, x: &str) -> String {
    format!(
        "(and (<= {} {x}) (<= {x} {}))",
        num(i.min_value()),
        num(i.max_value())
    )
}

/// A type as the encoder sees it (`Tables::slice_view`): a `Vec<T>` is a
/// slice value, `&Vec<T>` a slice reference, a `Box<T>` its value `T`,
/// also inside fields, payloads and type arguments.
pub(crate) fn view_ty(t: &TypeKind) -> TypeKind {
    let t = &crate::check::lower(t);
    let sub = |x: &Type| Type {
        kind: view_ty(&x.kind),
        span: x.span,
    };
    match t {
        TypeKind::Box(e) => view_ty(&e.kind),
        TypeKind::Named { path, args } => TypeKind::Named {
            path: path.clone(),
            args: args.iter().map(sub).collect(),
        },
        TypeKind::Array(e, n) => TypeKind::Array(Box::new(sub(e)), *n),
        TypeKind::Vec(e) => TypeKind::Ref {
            mutable: false,
            inner: Box::new(Type {
                kind: TypeKind::Slice(Box::new(sub(e))),
                span: e.span,
            }),
        },
        TypeKind::Ref { mutable, inner } => match &inner.kind {
            TypeKind::Vec(e) => TypeKind::Ref {
                mutable: *mutable,
                inner: Box::new(Type {
                    kind: TypeKind::Slice(Box::new(sub(e))),
                    span: e.span,
                }),
            },
            _ => TypeKind::Ref {
                mutable: *mutable,
                inner: Box::new(sub(inner)),
            },
        },
        TypeKind::Slice(e) => TypeKind::Slice(Box::new(sub(e))),
        _ => t.clone(),
    }
}

/// The facts a value of type `t` brings to a query whether or not the
/// field that holds it is read (ADR-0176): the range of every integer leaf
/// and the bound of every length, through structs held as leaves, array
/// elements and references, each with the depth of arrays it is under.
/// A read of one leaf of an element brings these facts for every leaf of
/// the element, so a proof key that reads a struct by fields writes them
/// for the struct's whole declaration (`incremental::Keyer`). The text
/// names nothing: a bound, or a range.
pub(crate) fn fact_leaves(t: &TypeKind, tb: &Tables, depth: usize, out: &mut Vec<String>) {
    let t = &view_ty(t);
    if let Some(fs) = flat_fields(t, tb) {
        for (_, ft) in &fs {
            fact_leaves(ft, tb, depth, out);
        }
        return;
    }
    match t {
        _ if is_array(t) => {
            let e = elem_ty(t);
            match t {
                TypeKind::Array(_, n) => out.push(format!("{depth}len={n}")),
                _ => out.push(format!("{depth}len<={}", len_max(&e))),
            }
            fact_leaves(&e, tb, depth + 1, out);
        }
        TypeKind::Ref { inner, .. } => fact_leaves(&inner.kind, tb, depth, out),
        _ => {
            if let Some(i) = t.int() {
                out.push(format!(
                    "{depth}int{}..{}",
                    num(i.min_value()),
                    num(i.max_value())
                ));
            }
        }
    }
}

pub fn len_max(elem: &TypeKind) -> &'static str {
    // A data type may be one byte (a fieldless enum, a struct of a bool):
    // only `isize::MAX` is known without its layout.
    match elem {
        TypeKind::Bool | TypeKind::Named { .. } | TypeKind::Param(_) => LEN_MAX_BYTE,
        TypeKind::Int(i) => match i.bits() {
            8 => LEN_MAX_BYTE,
            16 => LEN_MAX_HALF,
            32 => LEN_MAX_QUARTER,
            _ => LEN_MAX_WORD,
        },
        _ => LEN_MAX_WORD,
    }
}

pub fn and(xs: &[String]) -> String {
    match xs.len() {
        0 => "true".into(),
        1 => xs[0].clone(),
        _ => format!("(and {})", xs.join(" ")),
    }
}

/// The facts of one side of a branch (or of the right of `&&`/`||`) under
/// its guard `c`, with connectives nested no deeper than `LIFT_DEPTH` plus
/// the guard. The facts stay one `(=> c (and ..))`, except
/// that an implication `(=> g x)` among them at least `LIFT_DEPTH` deep, such
/// as an inner branch's own facts, becomes `(=> (and c g) x)` beside it.
/// Nesting `(=> c (and .. (=> g (and ..))))` at every `if` made Z3's context
/// simplifier (`ctx-simplify`, in the preprocessing of every quantified
/// query) visit each inner conjunct again under each of its siblings,
/// exponentially in the depth: `utf8::width` (nested `if`s, depth 15) spent
/// 1,821,059 of its 1,843,925 `rlimit` there, and 8,180 lifted. The meaning
/// is the same (`c => (a && (g => x))` is `(c => a) && (c && g => x)`), and
/// a side without deep implications keeps its old text.
pub fn guarded(c: &str, facts: &[String]) -> Vec<String> {
    let mut plain = Vec::new();
    let mut lifted = Vec::new();
    for f in facts {
        match implication(f).filter(|_| bool_depth(f) >= LIFT_DEPTH) {
            Some((g, x)) => lifted.push(format!("(=> (and {c} {g}) {x})")),
            None => plain.push(f.clone()),
        }
    }
    let mut out = Vec::new();
    if !plain.is_empty() {
        out.push(format!("(=> {c} {})", and(&plain)));
    }
    out.extend(lifted);
    out
}

/// The connective depth (`and`, `or`, `=>`) from which `guarded` lifts an
/// implication out of the conjunction it would nest in. Below it the facts
/// keep their nested form: a two-level group such as a division lemma's
/// `(=> (and (>= a 0) (> b 0)) (and ..))` costs `ctx-simplify` a constant
/// factor, and lifting it too changed the nonlinear search of `gcd_exec`
/// (`vc-va0053-aspect-pairs`) from 226,723 to 3,755,290 at seed 0 and to
/// `unknown` at two of seeds 0..7.
const LIFT_DEPTH: usize = 3;

/// The nesting depth of the connectives `and`, `or` and `=>` in term `t`.
pub fn bool_depth(t: &str) -> usize {
    // For each open list: whether its head is a connective, and the
    // deepest connective nesting among its children so far.
    let mut stack: Vec<(bool, usize)> = Vec::new();
    let mut best = 0;
    let mut quoted = false;
    let b = t.as_bytes();
    for (i, &ch) in b.iter().enumerate() {
        match ch {
            b'|' => quoted = !quoted,
            _ if quoted => {}
            b'(' => {
                let rest = &t[i + 1..];
                let head = ["and ", "or ", "=> "].iter().any(|h| rest.starts_with(h));
                stack.push((head, 0));
            }
            b')' => {
                if let Some((head, inner)) = stack.pop() {
                    let d = inner + usize::from(head);
                    match stack.last_mut() {
                        Some(parent) => parent.1 = parent.1.max(d),
                        None => best = best.max(d),
                    }
                }
            }
            _ => {}
        }
    }
    best
}

/// The antecedent and consequent of an SMT implication `(=> g x)`, as text.
pub fn implication(f: &str) -> Option<(&str, &str)> {
    let rest = f.strip_prefix("(=> ")?.strip_suffix(')')?;
    let g = first_term(rest)?;
    let x = rest[g.len()..].strip_prefix(' ')?;
    (first_term(x)? == x).then_some((g, x))
}

/// The first complete term of `s` (an atom, a `|quoted|` symbol or a
/// parenthesized list), as a prefix of `s`.
pub fn first_term(s: &str) -> Option<&str> {
    let (mut depth, mut quoted) = (0usize, false);
    for (i, ch) in s.char_indices() {
        match ch {
            '|' => quoted = !quoted,
            _ if quoted => {}
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            ' ' if depth == 0 => return (i > 0).then_some(&s[..i]),
            _ => {}
        }
    }
    (depth == 0 && !quoted && !s.is_empty()).then_some(s)
}

pub fn ite(c: &str, a: &str, b: &str) -> String {
    if a == b {
        a.to_string()
    } else {
        format!("(ite {c} {a} {b})")
    }
}

/// `x` reduced into the range of `t` (two's complement).
pub fn wrap(t: &TypeKind, x: &str) -> String {
    wrap_int(t.int().expect("integer type"), x)
}

pub fn wrap_int(i: IntTy, x: &str) -> String {
    let size = num(1i128 << i.bits());
    if i.signed() {
        let half = num(1i128 << (i.bits() - 1));
        format!("(- (mod (+ {x} {half}) {size}) {half})")
    } else {
        format!("(mod {x} {size})")
    }
}

/// The value of a numeral term (`5`, `(- 5)`).
pub fn numeral(t: &str) -> Option<i128> {
    if !is_numeral(t) {
        return None;
    }
    match t.strip_prefix("(- ").and_then(|x| x.strip_suffix(')')) {
        Some(x) => x.parse::<i128>().ok().map(|v| -v),
        None => t.parse().ok(),
    }
}

/// `x` as a bitvector of `i`'s width: its value modulo `2^w`, so a negative
/// value is its two's complement (ADR-0048 §4).
pub fn to_bv(i: IntTy, x: &str) -> String {
    format!("((_ int2bv {}) {x})", i.bits())
}

/// The value of a bitvector `v` of `i`'s width as an integer of `i`:
/// unsigned, or two's complement (flipping the sign bit adds `2^(w-1)`
/// modulo `2^w`, so one `bv2nat` suffices).
pub fn from_bv(i: IntTy, v: &str) -> String {
    if i.signed() {
        let half = 1i128 << (i.bits() - 1);
        format!("(- (bv2nat (bvxor {v} (_ bv{half} {}))) {half})", i.bits())
    } else {
        format!("(bv2nat {v})")
    }
}

/// `!a` on integer type `i`: every bit flipped, which is linear
/// (`-a - 1`, or `MAX - a` unsigned).
/// Whether the specification value of `e` is a value of its type
/// syntactically: a literal, a variable, a place, a method result, or a bit
/// operation. Arithmetic, calls and branches may leave the type (ADR-0022).
fn in_type(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(..)
        | ExprKind::Var(_)
        | ExprKind::Path(_)
        | ExprKind::Field { .. }
        | ExprKind::Index { .. }
        | ExprKind::Deref(_)
        | ExprKind::Method { .. } => true,
        ExprKind::Old(x) | ExprKind::Unary(UnOp::Not, x) => in_type(x),
        ExprKind::Binary(op, ..) => op.is_bit() || op.is_shift(),
        _ => false,
    }
}

/// The operand `a` (the term of `e`) of a bit operation on `i` as the
/// operation reads it (ADR-0090): a value outside `i`, which specification
/// arithmetic may produce, stands for its two's complement image at `i`'s
/// width, the value the bit-vector forms take (`int2bv`). Terms of values
/// of `i` stay as they are, so their queries do not change.
fn image(i: IntTy, e: &Expr, a: &str) -> String {
    if in_type(e) {
        a.to_string()
    } else {
        wrap_int(i, a)
    }
}

pub fn not_term(i: IntTy, a: &str) -> String {
    if i.signed() {
        format!("(- (- {a}) 1)")
    } else {
        format!("(- {} {a})", num(i.max_value()))
    }
}

/// A bit operation `a op b` on integer type `i` (ADR-0048 §4): its term and
/// the facts about the term that hold when the operands are in `i`'s range.
/// Integers stay `Int`; only the term goes through a bitvector of the
/// operand width (`int2bv`, the operation, back with `bv2nat`). Forms that
/// are linear stay linear (`linear_bit`). The facts (checked by
/// `tests/lemmas.rs`) bound the result by the operands, so range obligations
/// need no bitvector reasoning. A shift amount outside `0..w` is the
/// caller's obligation (E0803). Code names its operands' bitvectors instead
/// (`Enc::operand_bv`): the solver finds models far sooner that way.
pub fn bit_op(op: BinOp, i: IntTy, a: &str, b: &str) -> (String, Vec<String>) {
    if let Some(t) = linear_bit(op, i, a, b) {
        return (t, Vec::new());
    }
    let r = bv_term(op, i, &to_bv(i, a), &to_bv(i, b));
    let facts = bit_facts(op, i, a, b, &r);
    (r, facts)
}

/// The linear form of `a op b` on `i`, where there is one: a constant shift
/// amount is a multiplication (wrapped into the range) or a floor division,
/// and `a & m` with `m = 2^k - 1` is `a mod 2^k`.
pub fn linear_bit(op: BinOp, i: IntTy, a: &str, b: &str) -> Option<String> {
    let w = i.bits() as i128;
    // `a & (2^k - 1)` keeps the low `k` bits.
    let mask = |m: Option<i128>| {
        m.filter(|m| *m >= 0 && *m <= i.max_value() && (m + 1) & m == 0)
            .map(|m| (m + 1).trailing_zeros())
    };
    match op {
        BinOp::BitAnd => match (mask(numeral(b)), mask(numeral(a))) {
            (Some(k), _) => Some(format!("(mod {a} {})", num(1i128 << k))),
            (_, Some(k)) => Some(format!("(mod {b} {})", num(1i128 << k))),
            _ => None,
        },
        BinOp::Shl | BinOp::Shr if numeral(b) == Some(0) => Some(a.to_string()),
        BinOp::Shl => numeral(b)
            .filter(|k| 0 < *k && *k < w)
            .map(|k| wrap_int(i, &format!("(* {a} {})", num(1i128 << k)))),
        // Floor division: `>>` rounds toward negative infinity on signed
        // values (arithmetic shift), as SMT `div` does.
        BinOp::Shr => numeral(b)
            .filter(|k| 0 < *k && *k < w)
            .map(|k| format!("(div {a} {})", num(1i128 << k))),
        _ => None,
    }
}

/// The term of `a op b` on `i` over bitvectors `xa`, `xb` of `i`'s width.
pub fn bv_term(op: BinOp, i: IntTy, xa: &str, xb: &str) -> String {
    let f = match op {
        BinOp::BitAnd => "bvand",
        BinOp::BitOr => "bvor",
        BinOp::BitXor => "bvxor",
        BinOp::Shl => "bvshl",
        BinOp::Shr if i.signed() => "bvashr",
        BinOp::Shr => "bvlshr",
        _ => unreachable!("not a bit operation: {op:?}"),
    };
    from_bv(i, &format!("({f} {xa} {xb})"))
}

/// The unsigned value of the bitvector that stands for `a`, a value of
/// `i` in range: `a` itself, or its two's complement below zero. Code
/// declares a bitvector with this value for each operand (`Enc::operand_bv`).
pub fn bv_value(i: IntTy, a: &str) -> String {
    if i.signed() {
        format!("(ite (< {a} 0) (+ {a} {}) {a})", num(1i128 << i.bits()))
    } else {
        a.to_string()
    }
}

/// `bit_facts_of`, each under the range of the operands (a shift amount's
/// range is its own obligation).
pub fn bit_facts(op: BinOp, i: IntTy, a: &str, b: &str, r: &str) -> Vec<String> {
    let ra = range_int(i, a);
    let pre = if op.is_shift() {
        ra
    } else {
        format!("(and {ra} {})", range_int(i, b))
    };
    bit_facts_of(op, i, a, b, r)
        .into_iter()
        .map(|f| format!("(=> {pre} {f})"))
        .collect()
}

/// What a bitvector term `r = a op b` is known to satisfy when `a` (and
/// `b`, but for a shift amount) are in `i`'s range: the range of `i`, and
/// its order against the operands (clearing bits makes a value smaller,
/// setting bits larger, in two's complement as well).
fn bit_facts_of(op: BinOp, i: IntTy, a: &str, b: &str, r: &str) -> Vec<String> {
    let mut fs = vec![range_int(i, r)];
    let s = i.signed();
    match op {
        BinOp::BitAnd if s => {
            fs.push(format!("(=> (<= 0 {a}) (and (<= 0 {r}) (<= {r} {a})))"));
            fs.push(format!("(=> (<= 0 {b}) (and (<= 0 {r}) (<= {r} {b})))"));
            fs.push(format!(
                "(=> (and (< {a} 0) (< {b} 0)) (and (< {r} 0) (<= {r} {a}) (<= {r} {b})))"
            ));
        }
        BinOp::BitAnd => {
            fs.push(format!("(<= {r} {a})"));
            fs.push(format!("(<= {r} {b})"));
        }
        BinOp::BitOr if s => {
            fs.push(format!(
                "(=> (and (<= 0 {a}) (<= 0 {b})) (and (<= {a} {r}) (<= {b} {r})))"
            ));
            fs.push(format!("(=> (< {a} 0) (and (<= {a} {r}) (< {r} 0)))"));
            fs.push(format!("(=> (< {b} 0) (and (<= {b} {r}) (< {r} 0)))"));
        }
        BinOp::BitOr => {
            fs.push(format!("(<= {a} {r})"));
            fs.push(format!("(<= {b} {r})"));
        }
        BinOp::BitXor if s => {
            fs.push(format!("(= (< {r} 0) (not (= (< {a} 0) (< {b} 0))))"));
        }
        BinOp::Shr if s => {
            fs.push(format!("(=> (<= 0 {a}) (and (<= 0 {r}) (<= {r} {a})))"));
            fs.push(format!("(=> (< {a} 0) (and (<= {a} {r}) (< {r} 0)))"));
        }
        BinOp::Shr => fs.push(format!("(<= {r} {a})")),
        _ => {}
    }
    fs
}

/// The operations of `f64` (ADR-0061 §5) as the encoder names them: in an
/// ordinary query each is an uninterpreted function or predicate over
/// `Float64` (`f64_decls`); a `by (bit_vector)` sub-proof, and the search
/// for a counterexample (`f64_decls` interpreted), give them their IEEE 754
/// meaning with rounding to nearest even. `>` and `>=` are `f64.lt` and
/// `f64.le` with the operands swapped (IEEE: `a > b` iff `b < a`, NaN
/// included). `f64.from` takes an integer (`f64::from`, ADR-0061 §4).
pub const F64_FUNS: [(&str, &str, &str, &str); 14] = [
    (
        "f64.add",
        "(Float64 Float64)",
        "Float64",
        "(fp.add RNE a b)",
    ),
    (
        "f64.sub",
        "(Float64 Float64)",
        "Float64",
        "(fp.sub RNE a b)",
    ),
    (
        "f64.mul",
        "(Float64 Float64)",
        "Float64",
        "(fp.mul RNE a b)",
    ),
    (
        "f64.div",
        "(Float64 Float64)",
        "Float64",
        "(fp.div RNE a b)",
    ),
    ("f64.neg", "(Float64)", "Float64", "(fp.neg a)"),
    ("f64.sqrt", "(Float64)", "Float64", "(fp.sqrt RNE a)"),
    ("f64.abs", "(Float64)", "Float64", "(fp.abs a)"),
    ("f64.min", "(Float64 Float64)", "Float64", "(fp.min a b)"),
    ("f64.max", "(Float64 Float64)", "Float64", "(fp.max a b)"),
    (
        "f64.from",
        "(Int)",
        "Float64",
        "((_ to_fp 11 53) RNE (to_real a))",
    ),
    ("f64.lt", "(Float64 Float64)", "Bool", "(fp.lt a b)"),
    ("f64.le", "(Float64 Float64)", "Bool", "(fp.leq a b)"),
    ("f64.eq", "(Float64 Float64)", "Bool", "(fp.eq a b)"),
    ("f64.is_nan", "(Float64)", "Bool", "(fp.isNaN a)"),
];

/// `f64.is_finite` is defined from `f64.is_nan`'s kin in both readings: a
/// separate symbol keeps the opaque query free of `fp.*` terms.
const F64_IS_FINITE: (&str, &str) = (
    "(declare-fun f64.is_finite (Float64) Bool)",
    "(define-fun f64.is_finite ((a Float64)) Bool (not (or (fp.isInfinite a) (fp.isNaN a))))",
);

/// The declarations of the `f64` operations `text` applies, in a fixed
/// order: uninterpreted (an ordinary query, ADR-0061 §5), or with their
/// IEEE definitions (`interpreted`, the counterexample search). Empty for
/// a query without `f64` operations, so its text is unchanged.
pub fn f64_decls(text: &str, interpreted: bool) -> String {
    if !text.contains("(f64.") {
        return String::new();
    }
    let mut out = String::new();
    for (name, args, ret, def) in F64_FUNS {
        if !text.contains(&format!("({name} ")) {
            continue;
        }
        if interpreted {
            let params: Vec<String> = args
                .trim_matches(|c| c == '(' || c == ')')
                .split(' ')
                .zip(["a", "b"])
                .map(|(s, p)| format!("({p} {s})"))
                .collect();
            out.push_str(&format!(
                "(define-fun {name} ({}) {ret} {def})\n",
                params.join(" ")
            ));
        } else {
            out.push_str(&format!("(declare-fun {name} {args} {ret})\n"));
        }
    }
    if text.contains("(f64.is_finite ") {
        out.push_str(if interpreted {
            F64_IS_FINITE.1
        } else {
            F64_IS_FINITE.0
        });
        out.push('\n');
    }
    out
}

/// An `f64` value as an SMT term (ADR-0061 §5): its exact bit pattern
/// (sign, exponent, significand); every NaN is SMT-LIB's one NaN.
pub fn f64_lit(bits: u64) -> String {
    if f64::from_bits(bits).is_nan() {
        return "(_ NaN 11 53)".into();
    }
    format!(
        "(fp #b{} #b{:011b} #x{:013x})",
        bits >> 63,
        (bits >> 52) & 0x7ff,
        bits & ((1u64 << 52) - 1)
    )
}

/// `a op b` on `f64` (ADR-0061 §3, §5): arithmetic and comparisons as the
/// encoder's `f64.*` symbols. `None` for an operation `f64` does not have.
pub fn f64_binary(op: BinOp, a: &str, b: &str) -> Option<String> {
    Some(match op {
        BinOp::Add => format!("(f64.add {a} {b})"),
        BinOp::Sub => format!("(f64.sub {a} {b})"),
        BinOp::Mul => format!("(f64.mul {a} {b})"),
        BinOp::Div => format!("(f64.div {a} {b})"),
        BinOp::Lt => format!("(f64.lt {a} {b})"),
        BinOp::Le => format!("(f64.le {a} {b})"),
        BinOp::Gt => format!("(f64.lt {b} {a})"),
        BinOp::Ge => format!("(f64.le {b} {a})"),
        BinOp::Eq => format!("(f64.eq {a} {b})"),
        BinOp::Ne => format!("(not (f64.eq {a} {b}))"),
        _ => return None,
    })
}

/// `-x` on `f64`: a literal's negation is the literal of the negated value
/// (`-0.0` is negative zero, as in Rust).
fn f64_neg(x: &Expr, v: &str) -> String {
    match x.kind {
        ExprKind::Float(b) => f64_lit(b ^ (1u64 << 63)),
        _ => format!("(f64.neg {v})"),
    }
}

/// A method of `f64` (ADR-0061 §3) as its symbol applied to `a` (and `b`).
pub fn f64_method(m: &str, a: &str, b: Option<&str>) -> String {
    match b {
        Some(b) => format!("(f64.{m} {a} {b})"),
        None => format!("(f64.{m} {a})"),
    }
}

/// `2^53`: the integers up to it in absolute value are exactly `f64`s
/// (ADR-0061 §4).
pub const F64_EXACT: &str = "9007199254740992";

/// `&`, `|`, `^` on `bool`: both sides evaluated (Rust).
pub fn bool_bit(op: BinOp, a: &str, b: &str) -> String {
    match op {
        BinOp::BitAnd => format!("(and {a} {b})"),
        BinOp::BitOr => format!("(or {a} {b})"),
        BinOp::BitXor => format!("(xor {a} {b})"),
        _ => unreachable!("only `&`, `|` and `^` take `bool`"),
    }
}

/// A bit method `a.m(n)` of integer type `i` (ADR-0048 §2)
/// in a specification: its term and the facts about it when `a` is in
/// range (code assumes them, as `bit_op`'s). Rust's semantics: a rotation or
/// wrapping shift moves by `n mod w` (`n` is a `u32`); the counts are `u32`
/// values in `0..=w`. A constant amount is linear (ADR-0048 §4): a wrapping
/// shift has `<<`'s or `>>`'s form, a rotation is the sum of its two parts.
/// Anything else is one bit-vector term behind `bv2nat`, through a named
/// function (`subproof::helper_def`), so the abstracted query sees one
/// constant with its facts and code and specification terms stay
/// comparable (`bit_congruences`). Checked by `tests/lemmas.rs`.
pub fn bit_method(m: &str, i: IntTy, a: &str, n: Option<&str>) -> (String, Vec<String>) {
    let xn = n.map(|n| to_bv(i, n));
    let t = method_term(m, i, a, &to_bv(i, a), n, xn.as_deref());
    let facts = method_facts(m, i, a, &t);
    (t, facts)
}

/// Byte `k` (array index) of `a.to_be_bytes()` (`le` false) or
/// `a.to_le_bytes()` of type `i`: bits `s..s + 8` of `a`'s
/// two's complement image, `s` counted from the end the order starts at.
/// `div` by a positive constant is the floor, so the bits are those of the
/// image for every integer `a`, in `i`'s range or not (ADR-0090). Linear;
/// checked by `tests/lemmas.rs`.
pub fn byte_term(i: IntTy, le: bool, a: &str, k: u32) -> String {
    let n = i.bits() / 8;
    let s = 8 * if le { k } else { n - 1 - k };
    if s == 0 {
        format!("(mod {a} 256)")
    } else {
        format!("(mod (div {a} {}) 256)", num(1i128 << s))
    }
}

/// `T::from_be_bytes(b)` (`le` false) or `T::from_le_bytes(b)` of the byte
/// terms `bs` in index order: the unsigned sum of each
/// byte's image at its place, read as a value of `i`.
pub fn from_bytes_term(i: IntTy, le: bool, bs: &[String]) -> String {
    let n = bs.len() as u32;
    let parts: Vec<String> = bs
        .iter()
        .enumerate()
        .map(|(k, b)| {
            let k = k as u32;
            let s = 8 * if le { k } else { n - 1 - k };
            let b = byte_image(b);
            if s == 0 {
                b
            } else {
                format!("(* {b} {})", num(1i128 << s))
            }
        })
        .collect();
    let u = if parts.len() == 1 {
        parts[0].clone()
    } else {
        format!("(+ {})", parts.join(" "))
    };
    if i.signed() { wrap_int(i, &u) } else { u }
}

/// The image of `b` in `u8`: `b` itself when it is a byte, so the solver
/// needs no `mod` there (ADR-0157).
fn byte_image(b: &str) -> String {
    format!("(ite (and (<= 0 {b}) (<= {b} 255)) {b} (mod {b} 256))")
}

/// `to_be_bytes`/`to_le_bytes` of `a`: the byte array value. In a
/// specification, when `a` is read from the bytes of an array `e` in the
/// same order and width, byte `k` is the image of `e[k]` (ADR-0157; checked
/// by `tests/lemmas.rs`); code assumes `from_bytes_fact` instead.
pub fn bytes_val(i: IntTy, le: bool, a: &str, spec: bool) -> Val {
    let n = i.bits() / 8;
    let read = unapply(a, |e| from_bytes_term(i, le, &byte_selects(e, n))).filter(|_| spec);
    let mut arr = "((as const (Array Int Int)) 0)".to_string();
    for k in 0..n {
        let b = match &read {
            Some(e) => byte_image(&format!("(select {e} {k})")),
            None => byte_term(i, le, a, k),
        };
        arr = format!("(store {arr} {k} {b})");
    }
    Val::A {
        elems: arr,
        len: n.to_string(),
    }
}

/// `from_be_bytes`/`from_le_bytes` of the byte array value `v`. Of the
/// bytes of a value `a` in the same order and width, the image of `a` in
/// `i` (ADR-0157; checked by `tests/lemmas.rs`).
///
/// The unit value for the unit value: the argument is an expression that
/// does not end (`u64::from_le_bytes(return b)`: its type `!` fits the
/// array), and what follows is dead.
pub fn from_bytes_val(i: IntTy, le: bool, v: &Val) -> Val {
    let elems = match v {
        Val::A { elems, .. } => elems,
        Val::Unit => return Val::Unit,
        v => panic!("bytes of a non-array {v:?}"),
    };
    match bytes_source(i, le, elems) {
        Some(a) => Val::S(wrap_int(i, &a)),
        None => Val::S(from_bytes_term(i, le, &byte_selects(elems, i.bits() / 8))),
    }
}

/// The `a` whose `a.to_be_bytes()` (`le` false) or `a.to_le_bytes()` of
/// `i`'s width is the array `elems`.
fn bytes_source(i: IntTy, le: bool, elems: &str) -> Option<String> {
    unapply(elems, |a| match bytes_val(i, le, a, false) {
        Val::A { elems, .. } => elems,
        _ => unreachable!(),
    })
}

/// What code assumes with `a.to_be_bytes()` (`le` false) or
/// `a.to_le_bytes()`: for `a` in `i`'s range, the bytes read back in the
/// same order are `a` (their `bytes_value`). The solver does not find this
/// from the `div` and `mod` of the byte terms (ADR-0157; checked by
/// `tests/lemmas.rs`).
pub fn bytes_fact(i: IntTy, le: bool, a: &str) -> String {
    let n = i.bits() / 8;
    let Val::A { elems, .. } = bytes_val(i, le, a, false) else {
        unreachable!()
    };
    let back = bytes_value(i, le, &byte_selects(&elems, n));
    format!("(=> {} (= {back} {a}))", range_int(i, a))
}

/// The value of the bytes `bs` (values of `u8`) of `i` in index order,
/// without `mod`: each at its place, less `2^w` from `2^(w - 1)` on for a
/// signed type. The images through `mod` made the solver's search far
/// costlier.
fn bytes_value(i: IntTy, le: bool, bs: &[String]) -> String {
    let n = bs.len() as u32;
    let parts: Vec<String> = (0..n)
        .map(|k| {
            let s = 8 * if le { k } else { n - 1 - k };
            format!("(* {} {})", bs[k as usize], num(1i128 << s))
        })
        .collect();
    let u = format!("(+ {})", parts.join(" "));
    if !i.signed() {
        return u;
    }
    let w = i.bits();
    let (half, size) = (num(1i128 << (w - 1)), num(1i128 << w));
    format!("(ite (< {u} {half}) {u} (- {u} {size}))")
}

/// What code assumes with `T::from_be_bytes(b)` or `T::from_le_bytes(b)`,
/// `b`'s elements the array `e`: when they are values of `u8`, the result
/// is their `bytes_value` and its bytes in the same order are `b`
/// (ADR-0157; checked by `tests/lemmas.rs`). None when `e` is the bytes of
/// a value, whose image is the result.
pub fn from_bytes_fact(i: IntTy, le: bool, e: &str) -> Option<String> {
    if bytes_source(i, le, e).is_some() {
        return None;
    }
    let n = i.bits() / 8;
    let bs = byte_selects(e, n);
    let r = from_bytes_term(i, le, &bs);
    let ranges: Vec<String> = bs.iter().map(|b| range_int(IntTy::U8, b)).collect();
    let value = std::iter::once(format!("(= {r} {})", bytes_value(i, le, &bs)));
    let same = (0..n).map(|k| format!("(= {} {})", byte_term(i, le, &r, k), bs[k as usize]));
    let facts: Vec<String> = value.chain(same).collect();
    Some(format!(
        "(=> (and {}) (and {}))",
        ranges.join(" "),
        facts.join(" ")
    ))
}

/// `(select e 0)` .. `(select e (n - 1))`.
fn byte_selects(e: &str, n: u32) -> Vec<String> {
    (0..n).map(|k| format!("(select {e} {k})")).collect()
}

/// The `a` for which `f(a)` is the text `t`, where `f` writes `a` some
/// number of times into a text of its own: `a`'s length and place follow
/// from `f`'s text with `#` for `a`, and the candidate is checked by
/// writing it again.
fn unapply(t: &str, f: impl Fn(&str) -> String) -> Option<String> {
    let probe = f("#");
    let at = probe.find('#')?;
    let n = probe.matches('#').count();
    let len = (t.len() + n).checked_sub(probe.len())? / n;
    let a = t.get(at..at + len)?;
    (f(a) == t).then(|| a.to_string())
}

/// `bit_method`'s term over `xa`, the bit-vector of `a`, and `xn`, the
/// amount modulo `2^w` as a bit-vector of `a`'s width `w` (which `w`
/// divides, so the amount modulo `w` is its low bits).
fn method_term(m: &str, i: IntTy, a: &str, xa: &str, n: Option<&str>, xn: Option<&str>) -> String {
    let w = i.bits();
    let wi = w as i128;
    if let Some(k) = n.and_then(numeral) {
        let k = k.rem_euclid(wi);
        let left = if m == "rotate_right" {
            (wi - k) % wi
        } else {
            k
        };
        match m {
            "wrapping_shl" => {
                return linear_bit(BinOp::Shl, i, a, &k.to_string()).expect("a constant shift");
            }
            "wrapping_shr" => {
                return linear_bit(BinOp::Shr, i, a, &k.to_string()).expect("a constant shift");
            }
            "rotate_left" | "rotate_right" if left == 0 => return a.to_string(),
            "rotate_left" | "rotate_right" => {
                // The low `w - left` bits move up, the high `left` bits down,
                // of the unsigned image of `a`.
                let lo = num(1i128 << (wi - left));
                let u = if i.signed() {
                    format!("(mod {a} {})", num(1i128 << w))
                } else {
                    a.to_string()
                };
                let r = format!(
                    "(+ (* (mod {a} {lo}) {}) (div {u} {lo}))",
                    num(1i128 << left)
                );
                return if i.signed() { wrap_int(i, &r) } else { r };
            }
            _ => {}
        }
    }
    let h = |op: &str| format!("bmb_{op}{w}");
    match m {
        "wrapping_shl" | "wrapping_shr" => {
            let s = format!("(bvand {} (_ bv{} {w}))", xn.expect("an amount"), w - 1);
            let op = if m == "wrapping_shl" {
                BinOp::Shl
            } else {
                BinOp::Shr
            };
            bv_term(op, i, xa, &s)
        }
        "rotate_left" | "rotate_right" => {
            let f = if m == "rotate_left" { "rotl" } else { "rotr" };
            from_bv(i, &format!("({} {xa} {})", h(f), xn.expect("an amount")))
        }
        "swap_bytes" if w == 8 => a.to_string(),
        "swap_bytes" => from_bv(i, &format!("({} {xa})", h("bswap"))),
        "count_ones" => format!("(bv2nat ({} {xa}))", h("ctpop")),
        "count_zeros" => format!("(- {w} (bv2nat ({} {xa})))", h("ctpop")),
        "leading_zeros" => format!("(bv2nat ({} {xa}))", h("clz")),
        "trailing_zeros" => format!("(bv2nat ({} {xa}))", h("ctz")),
        // The ones as the zeros of the complement.
        "leading_ones" => format!("(bv2nat ({} (bvnot {xa})))", h("clz")),
        "trailing_ones" => format!("(bv2nat ({} (bvnot {xa})))", h("ctz")),
        "reverse_bits" => from_bv(i, &format!("({} {xa})", h("brev"))),
        _ => unreachable!("bit method {m}"),
    }
}

/// What a bit method's bit-vector term `r` satisfies when `a` is in `i`'s
/// range: a value of `i`, or a count in `0..=w` that is extreme exactly at
/// zero. A linear term needs none.
fn method_facts(m: &str, i: IntTy, a: &str, r: &str) -> Vec<String> {
    if !r.contains("(bv2nat ") {
        return Vec::new();
    }
    let w = i.bits();
    let fs = match m {
        "count_ones" => vec![
            format!("(and (<= 0 {r}) (<= {r} {w}))"),
            format!("(= (= {r} 0) (= {a} 0))"),
        ],
        "count_zeros" | "leading_zeros" | "trailing_zeros" => vec![
            format!("(and (<= 0 {r}) (<= {r} {w}))"),
            format!("(= (= {r} {w}) (= {a} 0))"),
        ],
        // Every bit set: all ones, `-1` signed and `MAX` unsigned.
        "leading_ones" | "trailing_ones" => vec![
            format!("(and (<= 0 {r}) (<= {r} {w}))"),
            format!(
                "(= (= {r} {w}) (= {a} {}))",
                num(if i.signed() { -1 } else { i.max_value() })
            ),
        ],
        _ => vec![range_int(i, r)],
    };
    let ra = range_int(i, a);
    fs.into_iter().map(|f| format!("(=> {ra} {f})")).collect()
}

/// A built-in integer method `a.op(b)` on type `t` (ADR-0028 §3, §5).
pub enum IntMethod {
    /// `wrapping_*`, `saturating_*`: a value of `t`.
    Value(String),
    /// `checked_*`: `Some(v)` exactly when `ok`; `lemmas` are the division
    /// facts of `v` (true for every divisor).
    Checked {
        ok: String,
        v: String,
        lemmas: Vec<String>,
    },
}

pub fn int_method(op: &str, t: &TypeKind, a: &str, b: &str) -> IntMethod {
    let signed = t.is_signed();
    let (kind, base) = op.split_once('_').expect("integer method");
    let (v, lemmas) = match base {
        "add" => (format!("(+ {a} {b})"), Vec::new()),
        "sub" => (format!("(- {a} {b})"), Vec::new()),
        "mul" => (format!("(* {a} {b})"), Vec::new()),
        "div" | "rem" => {
            let (q, r, ls) = if signed {
                (
                    format!("(bmb_tdiv {a} {b})"),
                    format!("(bmb_trem {a} {b})"),
                    SIGNED_DIV_LEMMAS,
                )
            } else {
                (
                    format!("(div {a} {b})"),
                    format!("(mod {a} {b})"),
                    UNSIGNED_DIV_LEMMAS,
                )
            };
            let lemmas = ls.iter().map(|l| instantiate(l, a, b, &q, &r)).collect();
            (if base == "div" { q } else { r }, lemmas)
        }
        _ => unreachable!("integer method {op}"),
    };
    let i = t.int().expect("integer type");
    let (min, max) = (num(i.min_value()), num(i.max_value()));
    match kind {
        "wrapping" => IntMethod::Value(wrap(t, &v)),
        "saturating" => IntMethod::Value(format!(
            "(ite (> {v} {max}) {max} (ite (< {v} {min}) {min} {v}))"
        )),
        _ => {
            let in_range = range(t, &v).expect("integer type");
            let ok = match base {
                "div" => format!("(and (not (= {b} 0)) {in_range})"),
                // `i64::MIN % -1` is 0 in mathematics but overflows in Rust.
                "rem" if signed => {
                    format!("(and (not (= {b} 0)) (not (and (= {a} {min}) (= {b} (- 1)))))")
                }
                "rem" => format!("(not (= {b} 0))"),
                _ => in_range,
            };
            IntMethod::Checked { ok, v, lemmas }
        }
    }
}

/// The SMT array of a byte string (ADR-0044 §2): elements past the end
/// are 0, as the encoding of any array's tail is unconstrained by use.
pub fn byte_array(v: &[u8]) -> String {
    let mut a = "((as const (Array Int Int)) 0)".to_string();
    for (k, b) in v.iter().enumerate() {
        a = format!("(store {a} {k} {b})");
    }
    a
}

pub fn sym(name: &str) -> String {
    format!("|{name}|")
}

/// `e` with each atom in `m` replaced by its term.
pub fn subst_atoms(e: &smt::Sexp, m: &BTreeMap<String, smt::Sexp>) -> smt::Sexp {
    match e {
        smt::Sexp::Atom(a) => m.get(a).cloned().unwrap_or_else(|| e.clone()),
        smt::Sexp::List(xs) => smt::Sexp::List(xs.iter().map(|x| subst_atoms(x, m)).collect()),
    }
}

impl<'p, 'q> Enc<'p, 'q> {
    /// `Some(v)` when `ok`, else `None`, of `e`'s `Option` type.
    fn checked(&mut self, e: &Expr, ok: &str, v: String) -> Val {
        let opt = self.ty(e);
        let some = self.variant_value(&opt, "Some", &[Val::S(v)]).s();
        let none = self.variant_value(&opt, "None", &[]).s();
        Val::S(ite(ok, &some, &none))
    }

    pub fn new(prog: &'q Prog<'p>, path: &str, mod_path: &str) -> Self {
        Enc {
            prog,
            path: path.to_string(),
            mod_path: mod_path.to_string(),
            tsub: prog
                .defs
                .get(path)
                .map(|d| d.tsub.clone())
                .unwrap_or_default(),
            spec_mod: mod_path.to_string(),
            decls: Vec::new(),
            counters: BTreeMap::new(),
            roots: BTreeMap::new(),
            pc: Vec::new(),
            leaf_facts: BTreeSet::new(),
            vars: BTreeMap::new(),
            var_rank: BTreeMap::new(),
            old: BTreeMap::new(),
            entry_measure: None,
            obls: Vec::new(),
            trivial: Vec::new(),
            inputs: Vec::new(),
            spec_pc: Vec::new(),
            term_check: None,
            foralls: Vec::new(),
            triggers: Vec::new(),
            bound: 0,
            reach: Vec::new(),
            dead: false,
            loops: Vec::new(),
            backs: Vec::new(),
            ghost: false,
            coded: BTreeSet::new(),
            typed: BTreeSet::new(),
            part: None,
            texts: Vec::new(),
            valid_decl: BTreeSet::new(),
            valid_depth: 0,
            valid_defs: Vec::new(),
            result_named: None,
            sorts: prog.t.fns.get(path).map(sort_decls).unwrap_or_default(),
            site: None,
            captured: None,
        }
    }

    /// The encoder of executable function `path`. A closure's `call` starts
    /// in the state where the closure is made, with the values captured
    /// there (ADR-0053 §4), when its function makes it at one place and is
    /// not one whose proof needs a trusted fact (ADR-0029 §2).
    fn in_place(prog: &'q Prog<'p>, path: &str, mod_path: &str) -> Self {
        let enc = Enc::new(prog, path, mod_path);
        let owner = prog.t.owner(path).filter(|o| trusts_callee(o));
        let Some((owner, d)) = owner.and_then(|o| Some((o, prog.defs.get(o)?))) else {
            return enc;
        };
        let made = closure_of(path).unwrap_or_default();
        let mut o = Enc::in_place(prog, owner, &d.mod_path);
        o.site = Some((made.to_string(), Vec::new()));
        o.exec_body(d.f);
        let mut at = o.site.map(|(_, at)| at).unwrap_or_default();
        match (at.pop(), at.is_empty()) {
            (Some((s, v)), true) => Enc {
                path: enc.path,
                mod_path: enc.mod_path,
                spec_mod: enc.spec_mod,
                tsub: enc.tsub,
                captured: Some(v),
                ..s
            },
            _ => enc,
        }
    }

    /// What is known here, for a proof that starts here.
    fn state(&self) -> Self {
        Enc {
            decls: self.decls.clone(),
            counters: self.counters.clone(),
            roots: self.roots.clone(),
            pc: self.pc.clone(),
            leaf_facts: self.leaf_facts.clone(),
            texts: self.texts.clone(),
            valid_decl: self.valid_decl.clone(),
            valid_defs: self.valid_defs.clone(),
            sorts: self.sorts.clone(),
            ..Enc::new(self.prog, &self.path, &self.mod_path)
        }
    }

    /// A function's `decreases` measure `d`: its term, and whether it is
    /// the value of a recursive enum (structural, ADR-0047 §3) rather than
    /// an integer.
    fn measure(
        &mut self,
        d: &Expr,
        env: &BTreeMap<String, Val>,
        old: &BTreeMap<String, Val>,
    ) -> (String, bool) {
        let v = self.spec(d, env, old).s();
        let t = self.ty(d);
        (v, variants(value_ty(&t), self.prog.t).is_some())
    }

    /// The goal that measure `m1` of a call is below the caller's `m0`. An
    /// integer measure is non-negative and smaller. A structural one is a
    /// part of the caller's value: a chain of selectors from `m0`, each
    /// applied to a value of its constructor (so a strict subterm of a
    /// finite datatype value); any other term fails (it may not be smaller).
    fn decrease_goal(&self, m0: &(String, bool), m1: &(String, bool)) -> String {
        match (m0, m1) {
            ((a, false), (b, false)) => format!("(and (<= 0 {a}) (< {b} {a}))"),
            ((a, true), (b, true)) => {
                let mut testers = Vec::new();
                let mut cur = b.as_str();
                loop {
                    // An element of a `Vec` payload: an
                    // index below that `Vec`'s length.
                    let (head, arg) = if let Some((arr, i)) = select_app(cur)
                        && let Some((sel, x)) = sel_app(arr)
                        && let Some(len) = sel.strip_suffix(".e|").map(|p| format!("{p}.len|"))
                        && self.prog.selectors.contains_key(&len)
                    {
                        testers.push(format!("(and (<= 0 {i}) (< {i} ({len} {x})))"));
                        (sel, x)
                    } else if let Some(p) = sel_app(cur) {
                        p
                    } else {
                        break;
                    };
                    let Some(c) = self.prog.selectors.get(head) else {
                        break;
                    };
                    // A recursive struct's value is its one constructor
                    // (the placeholder is no program value).
                    if !self.prog.struct_ctors.contains(c) {
                        testers.push(format!("((_ is {c}) {arg})"));
                    }
                    cur = arg;
                    if cur == a {
                        return and(&testers);
                    }
                }
                "false".into()
            }
            _ => "false".into(),
        }
    }

    fn ty(&self, e: &Expr) -> TypeKind {
        let t = self
            .prog
            .t
            .types
            .get(&(e.span.file, e.span.lo, e.span.hi))
            .cloned()
            .unwrap_or(TypeKind::Error);
        crate::check::subst(&t, &self.tsub)
    }

    /// The type arguments of the generic call at `span`, in the query's
    /// types, and the substitution of the callee's parameters by them.
    fn call_subst(&self, target: &str, span: Span) -> BTreeMap<String, TypeKind> {
        let Some(targs) = self.prog.t.targs.get(&(span.file, span.lo, span.hi)) else {
            return BTreeMap::new();
        };
        self.prog.t.fns[target]
            .generics
            .iter()
            .map(|g| g.name.clone())
            .zip(targs.iter().map(|a| crate::check::subst(a, &self.tsub)))
            .collect()
    }

    /// The result symbol of executable function `target` applied to the
    /// leaves `flat` of its arguments (ADR-0177), as a value of its result
    /// type.
    fn result_app(&self, target: &str, flat: &[String]) -> Val {
        let apps: Vec<String> = result_funs(target, self.prog.t)
            .into_iter()
            .map(|(f, _)| {
                if flat.is_empty() {
                    f
                } else {
                    format!("({f} {})", flat.join(" "))
                }
            })
            .collect();
        let ret = self.prog.t.fns[target].ret.clone();
        build(&ret, self.prog.t, &mut apps.into_iter())
    }

    /// Does a specification this definition's proof sees name the result
    /// symbol of `target` (ADR-0177 decision 3)? The specifications are
    /// the definition's own, the contracts of what it calls and the spec
    /// fns it reveals: texts its proof key reads.
    fn names_result(&mut self, target: &str) -> bool {
        if self.result_named.is_none() {
            let t = self.prog.t;
            let (contract, rest) = &t.result_names;
            let me = generic_of(&self.path).to_string();
            let mut set = BTreeSet::new();
            let mut add = |m: &BTreeMap<String, BTreeSet<String>>, p: &str| {
                set.extend(m.get(generic_of(p)).into_iter().flatten().cloned());
            };
            add(contract, &me);
            add(rest, &me);
            for c in t.calls.get(&me).into_iter().flatten() {
                add(contract, c);
            }
            if let Some(d) = self.prog.defs.get(&self.path) {
                for s in self.prog.revealed(&self.path, d.f, &d.mod_path) {
                    add(contract, &s);
                    add(rest, &s);
                }
            }
            self.result_named = Some(set);
        }
        self.result_named
            .as_ref()
            .is_some_and(|s| s.contains(target))
    }

    /// The spec fn a call names: an instance for a generic one.
    fn spec_target(&self, target: String, span: Span) -> String {
        let sub = self.call_subst(&target, span);
        if sub.is_empty() {
            return target;
        }
        let args: Vec<TypeKind> = self.prog.t.fns[&target]
            .generics
            .iter()
            .map(|g| sub[&g.name].clone())
            .collect();
        // A trait's spec method with a known `Self` is its impl's.
        let (target, args) = dispatched(self.prog.t, target, args);
        if args.is_empty() {
            target
        } else {
            inst_key(&target, &args)
        }
    }

    /// A value of the recursive struct `t` with `fields`:
    /// a fresh constant of its sort whose selectors are the field leaves,
    /// as ground facts (no constructor function: the queries stay free of
    /// quantifiers).
    fn mk_struct(&mut self, t: &TypeKind, fields: Vec<Val>) -> Val {
        let t = value_ty(t).clone();
        let x = self.fresh(&format!("{}!new", dt_ctor_name(&t)), &sort_of(&t));
        let name = dt_ctor_name(&t);
        let fs = struct_fields(&t, self.prog.t).expect("a struct");
        for ((k, (_, ft)), v) in fs.iter().enumerate().zip(&fields) {
            let mut terms = Vec::new();
            flatten(v, &mut terms);
            for ((sel, _), term) in payload_leaves(&t, &name, k, ft, self.prog.t)
                .iter()
                .zip(terms)
            {
                self.decls
                    .push(format!("(assert (= ({} {x}) {term}))", sym(sel)));
            }
        }
        Val::S(x)
    }

    /// `v` with the place at `steps` replaced by `new`.
    pub fn set_at(&mut self, v: Val, steps: &[Step], new: Val) -> Val {
        let tb = self.prog.t;
        set_at(v, steps, new, tb, &mut |t, fs| self.mk_struct(t, fs))
    }

    fn fresh(&mut self, base: &str, sort: &str) -> String {
        let n = self.counters.entry(base.to_string()).or_insert(0);
        let name = sym(&format!("{base}@{n}"));
        *n += 1;
        self.decls.push(format!("(declare-const {name} {sort})"));
        name
    }

    /// A fresh array of elements of type `e`. Every element is within its
    /// type's range, also where only a specification reads it.
    /// `i64` elements get the fact only when `signed` is set: for parameters
    /// and declared locals, where a spec fn over an element unfolds only when
    /// its argument is known to be in range (ADR-0017 §4). After a call
    /// or loop havoc the callee's contract or the invariant states the range
    /// it needs; the extra quantifier there cost proofs their rlimit.
    fn fresh_elems(&mut self, base: &str, e: &TypeKind, signed: bool) -> String {
        let elems = self.fresh(base, &format!("(Array Int {})", sort_of(e)));
        let wanted = e.int().is_some_and(|i| !i.signed() || signed);
        if wanted && let Some(r) = range(e, &format!("(select {elems} k)")) {
            let f = format!("(forall ((k Int)) (! {r} :pattern ((select {elems} k))))");
            self.leaf_facts.insert(f.clone());
            self.pc.push(f);
        }
        elems
    }

    /// Fresh element arrays of a slice of structs: one per leaf (element
    /// ranges are assumed where an element is read).
    fn fresh_struct_elems(&mut self, base: &str, e: &TypeKind) -> Val {
        self.root(base, Root::Elems(e.clone()));
        let mut ls = Vec::new();
        elem_leaves(e, self.prog.t, &format!("{base}.e"), &mut ls);
        let terms: Vec<String> = ls
            .iter()
            .map(|(name, sort)| self.fresh(name, &format!("(Array Int {sort})")))
            .collect();
        let v = elem_template(e, self.prog.t, &mut terms.into_iter());
        // Every inner `Vec`'s length is a length.
        let mut facts = Vec::new();
        inner_len_facts(&v, e, self.prog.t, &mut facts);
        self.leaf_facts.extend(facts.iter().cloned());
        self.pc.extend(facts);
        v
    }

    fn root(&mut self, base: &str, r: Root) {
        let rs = self.roots.entry(base.to_string()).or_default();
        if !rs.contains(&r) {
            rs.push(r);
        }
    }

    fn fresh_val(&mut self, base: &str, t: &TypeKind) -> Val {
        self.root(base, Root::Val(t.clone()));
        self.fresh_val_in(base, t)
    }

    fn fresh_val_in(&mut self, base: &str, t: &TypeKind) -> Val {
        if let Some(fs) = flat_fields(t, self.prog.t) {
            let fs = fs.to_vec();
            return Val::Struct(
                fs.iter()
                    .map(|(n, ft)| self.fresh_val_in(&format!("{base}.{n}"), ft))
                    .collect(),
            );
        }
        if let TypeKind::Ref { inner, .. } = t
            && !is_array(t)
        {
            return self.fresh_val_in(base, &inner.kind);
        }
        if is_array(t) && agg_elem(&elem_ty(t), self.prog.t) {
            let e = elem_ty(t);
            let elem = Box::new(self.fresh_struct_elems(base, &e));
            let len = match t {
                TypeKind::Array(_, n) => n.to_string(),
                _ => {
                    let l = self.fresh(&format!("{base}.len"), "Int");
                    let f = format!("(and (<= 0 {l}) (<= {l} {}))", len_max(&e));
                    self.leaf_facts.insert(f.clone());
                    self.pc.push(f);
                    l
                }
            };
            return Val::Arr { elem, len };
        }
        if is_array(t) {
            let e = elem_ty(t);
            let elems = self.fresh_elems(base, &e, true);
            let len = match t {
                TypeKind::Array(_, n) => n.to_string(),
                _ => {
                    let l = self.fresh(&format!("{base}.len"), "Int");
                    let f = format!("(and (<= 0 {l}) (<= {l} {}))", len_max(&e));
                    self.leaf_facts.insert(f.clone());
                    self.pc.push(f);
                    l
                }
            };
            Val::A { elems, len }
        } else if *t == TypeKind::Unit {
            Val::Unit
        } else {
            let c = self.fresh(base, &sort_of(t));
            if let Some(r) = range(t, &c) {
                self.leaf_facts.insert(r.clone());
                self.pc.push(r);
            } else if let Some(vs) = enum_variants(t, self.prog.t) {
                // A value of code: each variant's payload leaves are in
                // their ranges when it is that variant (a
                // `match` states the same facts on its arms, ADR-0027 §5).
                // A spec fn taking a payload slice unfolds only for an
                // argument whose length is in range.
                for (v, ps) in &vs {
                    if ps.is_empty() {
                        continue;
                    }
                    let (_, facts) = self.payload(t, v, &c);
                    if !facts.is_empty() {
                        let f = format!("(=> ((_ is {}) {c}) {})", ctor(t, v), and(&facts));
                        self.leaf_facts.insert(f.clone());
                        self.pc.push(f);
                    }
                }
            }
            Val::S(c)
        }
    }

    /// What a `proof fn` assumes of a parameter value `v` of type `t`, and
    /// what a call proves of the argument (E0819, ADR-0062 §2): the
    /// facts `fresh_val` states of a fresh value (the range of every
    /// integer leaf, the length bounds, every element's range in an integer
    /// array) except an enum value's payload ranges. Those are one level
    /// deep, so a lemma recursing into a payload (`&**t`) could not prove
    /// them of the payload's own payload; it states what it needs in
    /// `requires`.
    fn type_facts(&mut self, v: &Val, t: &TypeKind, elems: bool) -> Vec<String> {
        let mut out = Vec::new();
        if let (Some(fs), Val::Struct(vs)) = (flat_fields(t, self.prog.t), v) {
            for ((_, ft), fv) in fs.iter().zip(vs) {
                out.extend(self.type_facts(fv, ft, elems));
            }
            return out;
        }
        if let TypeKind::Ref { inner, .. } = t
            && !is_array(t)
        {
            return self.type_facts(v, &inner.kind, elems);
        }
        let len_fact = |len: &str, e: &TypeKind| {
            (!fixed_len(len)).then(|| format!("(and (<= 0 {len}) (<= {len} {}))", len_max(e)))
        };
        match v {
            Val::A { elems: a, len } if is_array(t) => {
                let e = elem_ty(t);
                let x = format!("(select {a} k)");
                let fs = match elems && !open_enum(&e, self.prog.t) {
                    true => self.type_facts(&Val::S(x), &e, true),
                    false => range(&e, &x).into_iter().collect(),
                };
                if !fs.is_empty() {
                    let (r, elems) = (and(&fs), a);
                    out.push(format!(
                        "(forall ((k Int)) (! {r} :pattern ((select {elems} k))))"
                    ));
                }
                out.extend(len_fact(len, &e));
            }
            // The inner lengths are those of the element template (a
            // `Vec<String>` field of a `proof fn`'s parameter took the outer
            // length for the array of them, an ill-sorted query).
            Val::Arr { elem, len } if is_array(t) => {
                let e = elem_ty(t);
                inner_len_facts(elem, &e, self.prog.t, &mut out);
                if elems {
                    let tb = self.prog.t;
                    let mut of = |t: &TypeKind, x: String| match open_enum(t, tb) {
                        true => Vec::new(),
                        false => self.type_facts(&Val::S(x), t, true),
                    };
                    elem_facts(elem, &e, tb, 1, &mut of, &mut out);
                }
                out.extend(len_fact(len, &e));
            }
            // What a lemma assumes when it matches on a parameter.
            Val::S(c) if elems && enum_variants(t, self.prog.t).is_some() => {
                for (n, ps) in enum_variants(t, self.prog.t).unwrap_or_default() {
                    if holds_itself(t, self.prog.t) {
                        break;
                    }
                    let (vals, mut fs) = self.payload(t, &n, c);
                    for (x, pt) in vals.iter().zip(&ps) {
                        fs.extend(self.type_facts(x, pt, true));
                    }
                    if !fs.is_empty() {
                        out.push(format!("(=> ((_ is {}) {c}) {})", ctor(t, &n), and(&fs)));
                    }
                }
            }
            Val::S(c) => out.extend(range(t, c)),
            _ => {}
        }
        out
    }

    /// Records the path condition here as a reach point (`vacuous_ends`).
    fn mark_reach(&mut self, span: Span, what: &'static str) {
        if REACH.with(|r| r.get()) {
            let mut pc = self.pc.clone();
            pc.extend(self.spec_pc.iter().cloned());
            self.reach.push((span, what, pc));
        }
    }

    /// Facts about the product of `a` and `b` when neither is a constant: its zero and sign, and for each pair of upper bounds
    /// the path condition states for the operands, the bound of a nonnegative
    /// product. Without them the solver's nonlinear search took a bounded
    /// `i * i` past three million steps.
    fn mul_facts(&mut self, a: &str, b: &str) {
        if is_numeral(a) || is_numeral(b) {
            return;
        }
        let p = format!("(* {a} {b})");
        let mut facts: Vec<String> = MUL_LEMMAS
            .iter()
            .map(|l| instantiate_mul(l, a, b, &p, "", ""))
            .collect();
        let xs = upper_bounds(&self.pc, a);
        let ys = if a == b {
            xs.clone()
        } else {
            upper_bounds(&self.pc, b)
        };
        for x in &xs {
            for y in &ys {
                facts.push(instantiate_mul(MUL_BOUND_LEMMA, a, b, &p, x, y));
            }
        }
        self.pc.extend(facts);
    }

    /// A bitvector of `i`'s width standing for operand `x` of a bit
    /// operation in code: a literal, or a fresh constant whose value is
    /// stated (`bv_value`; `x` is in range there, as every value of code is,
    /// and a shift amount is below the width by its obligation).
    fn operand_bv(&mut self, i: IntTy, x: &str) -> String {
        let w = i.bits();
        if let Some(v) = numeral(x) {
            return format!("(_ bv{} {w})", v.rem_euclid(1i128 << w));
        }
        let c = self.fresh("'bv", &format!("(_ BitVec {w})"));
        self.pc.push(format!("(= (bv2nat {c}) {})", bv_value(i, x)));
        c
    }

    /// A bit method in code (`bit_method`): the operand is a named
    /// bit-vector, and the term's facts are assumed. The amount is
    /// converted as in a specification (`int2bv` of `a`'s width), so the two
    /// read alike for the congruence facts. A constant amount is linear and
    /// names nothing.
    fn bit_method_code(&mut self, m: &str, i: IntTy, a: &str, n: Option<&str>) -> String {
        if n.and_then(numeral).is_some() || (m == "swap_bytes" && i.bits() == 8) {
            return method_term(m, i, a, "", n, None);
        }
        let xa = self.operand_bv(i, a);
        let xn = n.map(|n| to_bv(i, n));
        let t = method_term(m, i, a, &xa, n, xn.as_deref());
        let facts = method_facts(m, i, a, &t);
        self.pc.extend(facts);
        t
    }

    /// A shift amount `s` (of any integer type) must be in `0..w`, `w` the
    /// width of the shifted value's type `i` (ADR-0048 §2: Rust's debug
    /// build panics there, so it is an overflow obligation, E0803).
    fn shift_obligation(&mut self, e: &Expr, op: BinOp, i: IntTy, amount: &Expr, s: &str) {
        let w = i.bits();
        let goal = match numeral(s) {
            Some(k) => (0 <= k && k < w as i128).to_string(),
            None if !self.ty(amount).is_signed() => format!("(< {s} {w})"),
            None => format!("(and (<= 0 {s}) (< {s} {w}))"),
        };
        self.oblige(
            "E0803",
            e.span,
            format!(
                "`{}` may overflow `{}`: the shift amount may be outside 0..{w}",
                op.symbol(),
                i.name()
            ),
            goal,
        );
    }

    fn oblige(&mut self, code: &'static str, span: Span, msg: impl Into<String>, goal: String) {
        self.oblige_given(code, span, msg, None, goal);
    }

    /// `oblige` with `given`, a true fact this obligation alone assumes
    /// (the path after it holds the goal, not the fact).
    fn oblige_given(
        &mut self,
        code: &'static str,
        span: Span,
        msg: impl Into<String>,
        given: Option<String>,
        goal: String,
    ) {
        if goal != "true" {
            let mut assumptions = self.pc.clone();
            assumptions.extend(self.spec_pc.iter().cloned());
            assumptions.extend(given);
            self.obls.push(Obl {
                code,
                span,
                msg: msg.into(),
                assumptions,
                goal: goal.clone(),
                sub: None,
                shown: None,
            });
        } else {
            self.trivial.push((code, span));
        }
        if self.term_check.is_none() {
            self.pc.push(goal);
        }
    }

    /// The full path of a function named from unit `mod_path`, as the
    /// checker resolves it: `f`, `T::f` (a type of the unit) and
    /// `Trait::f` (a trait of the unit) are local, anything else is a full
    /// path.
    fn resolve(&self, path: &[Ident], mod_path: &str) -> String {
        resolve_in(self.prog.t, path, mod_path)
    }

    // ---------- specification terms ----------

    fn spec(&mut self, e: &Expr, env: &BTreeMap<String, Val>, old: &BTreeMap<String, Val>) -> Val {
        match &e.kind {
            ExprKind::Closure(_) => unreachable!("lowered before checking"),
            ExprKind::Return(_)
            | ExprKind::Try(_)
            | ExprKind::Loop { .. }
            | ExprKind::Break { .. }
            | ExprKind::Continue { .. }
            | ExprKind::Range { .. } => unreachable!("rejected by the checker (E0503)"),
            ExprKind::Int(v, _) => Val::S(v.to_string()),
            ExprKind::Float(b) => Val::S(f64_lit(*b)),
            ExprKind::ByteLit(v) => Val::S(v.to_string()),
            // A byte string: its length and every element are known.
            ExprKind::ByteStr(v) => Val::A {
                elems: byte_array(v),
                len: v.len().to_string(),
            },
            // A string literal: its UTF-8 bytes (ADR-0050 §3).
            ExprKind::StrLit(t) => Val::A {
                elems: byte_array(t.as_bytes()),
                len: t.len().to_string(),
            },
            ExprKind::CharLit(c) => Val::S(c.to_string()),
            ExprKind::Bool(b) => Val::S(b.to_string()),
            ExprKind::Unit => Val::Unit,
            ExprKind::Var(id) if id.name == "None" && !env.contains_key("None") => {
                self.variant_value(&self.ty(e), "None", &[])
            }
            ExprKind::Var(id) => env
                .get(&id.name)
                .cloned()
                .unwrap_or_else(|| panic!("unbound `{}` in {}", id.name, self.path)),
            ExprKind::Unary(UnOp::Neg, x) if self.ty(x) == TypeKind::F64 => {
                let v = self.spec(x, env, old).s();
                Val::S(f64_neg(x, &v))
            }
            ExprKind::Unary(UnOp::Neg, x) => {
                if let ExprKind::Int(v, _) = x.kind {
                    return Val::S(neg_lit(v));
                }
                Val::S(format!("(- {})", self.spec(x, env, old).s()))
            }
            ExprKind::Unary(UnOp::Not, x) => {
                let v = self.spec(x, env, old).s();
                match self.ty(x).int() {
                    Some(i) => Val::S(not_term(i, &image(i, x, &v))),
                    None => Val::S(format!("(not {v})")),
                }
            }
            // Text compares by bytes (ADR-0050 §2).
            ExprKind::Binary(op, l, r)
                if op.is_cmp() && (self.is_text_expr(l) || self.is_text_expr(r)) =>
            {
                let a = self.spec(l, env, old);
                let b = self.spec(r, env, old);
                Val::S(self.text_cmp_spec(*op, &a, &b))
            }
            // Structural `==` (ADR-0026 §2): field by field; a value that
            // holds an array compares its elements below the length only,
            // also inside enum payloads.
            ExprKind::Binary(op @ (BinOp::Eq | BinOp::Ne), l, r)
                if flat_fields(&self.ty(l), self.prog.t).is_some()
                    || has_array(&self.ty(l), self.prog.t) =>
            {
                let t = self.ty(l);
                let a = self.spec(l, env, old);
                let b = self.spec(r, env, old);
                let q = self.ext_eq(&a, &b, &t);
                if *op == BinOp::Eq {
                    Val::S(q)
                } else {
                    Val::S(format!("(not {q})"))
                }
            }
            ExprKind::Binary(op, l, r) => {
                let lt = self.spec(l, env, old).s();
                let guard = match op {
                    BinOp::And | BinOp::Implies => Some(lt.clone()),
                    BinOp::Or => Some(format!("(not {lt})")),
                    _ => None,
                };
                if let Some(g) = &guard {
                    self.spec_pc.push(g.clone());
                }
                let rt = self.spec(r, env, old).s();
                if guard.is_some() {
                    self.spec_pc.pop();
                }
                let signed = self.ty(l).is_signed();
                if self.ty(l) == TypeKind::F64
                    && let Some(t) = f64_binary(*op, &lt, &rt)
                {
                    return Val::S(t);
                }
                if op.is_bit() || op.is_shift() {
                    // In a specification a bit operation is its term alone:
                    // the facts and the shift obligation belong to code. Its
                    // width is its type's (operands may mix there).
                    return Val::S(match self.ty(e).int() {
                        // A constant `>>` is a division of the operand's
                        // value: its image, as the bit-vector forms read it
                        // (ADR-0090).
                        Some(i) if *op == BinOp::Shr && numeral(&rt).is_some() => {
                            bit_op(*op, i, &image(i, l, &lt), &rt).0
                        }
                        Some(i) => bit_op(*op, i, &lt, &rt).0,
                        None => bool_bit(*op, &lt, &rt),
                    });
                }
                Val::S(match op {
                    BinOp::Add => format!("(+ {lt} {rt})"),
                    BinOp::Sub => format!("(- {lt} {rt})"),
                    BinOp::Mul => format!("(* {lt} {rt})"),
                    BinOp::Div if signed => format!("(bmb_tdiv {lt} {rt})"),
                    BinOp::Div => format!("(div {lt} {rt})"),
                    BinOp::Rem if signed => format!("(bmb_trem {lt} {rt})"),
                    BinOp::Rem => format!("(mod {lt} {rt})"),
                    BinOp::Eq => format!("(= {lt} {rt})"),
                    BinOp::Ne => format!("(not (= {lt} {rt}))"),
                    BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        ord_term(*op, &self.ty(l), &lt, &rt)
                    }
                    BinOp::And => format!("(and {lt} {rt})"),
                    BinOp::Or => format!("(or {lt} {rt})"),
                    BinOp::Implies => format!("(=> {lt} {rt})"),
                    _ => unreachable!("bit operations are above"),
                })
            }
            // `&s[a..b]` (ADR-0050 §2): the bytes between.
            ExprKind::Index { base, index } if matches!(index.kind, ExprKind::Range { .. }) => {
                let ExprKind::Range { lo, hi, .. } = &index.kind else {
                    unreachable!("a range")
                };
                let bv = self.spec(base, env, old);
                let (lo, hi) = (self.spec(lo, env, old).s(), self.spec(hi, env, old).s());
                self.sub_text(&bv, &lo, &hi)
            }
            ExprKind::Index { base, index } => {
                let part = self.part.take();
                let bv = self.spec(base, env, old);
                let i = self.spec(index, env, old).s();
                match bv {
                    Val::A { elems, .. } => Val::S(format!("(select {elems} {i})")),
                    Val::Arr { elem, len } => {
                        let v = select_val(&elem, &i);
                        // What is read of an element of a typed place is in
                        // its type here too (ADR-0214); a name of `env` may
                        // be another value's.
                        let own = root_var(base).is_some_and(|x| env.get(&x) == self.vars.get(&x));
                        if own && self.foralls.is_empty() && self.typed_place(base) {
                            let facts = match (&v, part) {
                                (Val::Struct(fs), Some((k, t))) => self.leaf_facts(&t, &fs[k]),
                                _ => self.leaf_facts(&self.ty(e), &v),
                            };
                            let f = format!("(=> (and (<= 0 {i}) (< {i} {len})) {})", and(&facts));
                            if !self.pc.contains(&f) {
                                self.pc.push(f);
                            }
                        }
                        v
                    }
                    _ => panic!("index of non-array"),
                }
            }
            // A widening `x as T` (ADR-0099): the value itself. It reached
            // the methods below and halted the proof.
            ExprKind::Method { recv, .. } if crate::check::conv_call(recv).is_some() => {
                let (_, args) = crate::check::conv_call(recv).unwrap();
                self.spec(&args[0], env, old)
            }
            ExprKind::Method { recv, name, args } => {
                let rv = self.spec(recv, env, old);
                match name.name.as_str() {
                    "len" => match rv {
                        Val::A { len, .. } | Val::Arr { len, .. } => Val::S(len),
                        _ => panic!("len of scalar"),
                    },
                    "as_slice" | "as_mut_slice" | "as_str" | "as_bytes" => rv,
                    "is_char_boundary" => {
                        let i = self.spec(&args[0], env, old).s();
                        let Val::A { elems, len } = rv else {
                            panic!("is_char_boundary of {rv:?}")
                        };
                        Val::S(text::boundary(&elems, &len, &i))
                    }
                    "len_utf8" => Val::S(text::utf8_len(&rv.s())),
                    m if value_ty(&self.ty(recv)) == &TypeKind::F64 => {
                        let b = args.first().map(|x| self.spec(x, env, old).s());
                        Val::S(f64_method(m, &rv.s(), b.as_deref()))
                    }
                    // `Some` of the wrapping shift exactly
                    // when the amount is below the width; a power of two has
                    // one bit set.
                    m @ ("checked_shl" | "checked_shr") => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = self.spec(&args[0], env, old).s();
                        let a = if numeral(&n).is_some() {
                            image(i, recv, &rv.s())
                        } else {
                            rv.s()
                        };
                        let w = &m.replace("checked", "wrapping");
                        let v = bit_method(w, i, &a, Some(&n)).0;
                        self.checked(e, &format!("(< {n} {})", i.bits()), v)
                    }
                    m @ ("to_be_bytes" | "to_le_bytes") => {
                        let i = self.ty(recv).int().expect("an integer method");
                        bytes_val(i, m == "to_le_bytes", &rv.s(), true)
                    }
                    "is_power_of_two" => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let c = bit_method("count_ones", i, &rv.s(), None).0;
                        Val::S(format!("(= {c} 1)"))
                    }
                    m if crate::check::bit_method_arity(m).is_some() => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = args.first().map(|x| self.spec(x, env, old).s());
                        // The linear forms (a constant amount, `swap_bytes`
                        // on a byte) read the receiver's value: its image
                        // (ADR-0090).
                        let a = if n.as_deref().and_then(numeral).is_some() || m == "swap_bytes" {
                            image(i, recv, &rv.s())
                        } else {
                            rv.s()
                        };
                        Val::S(bit_method(m, i, &a, n.as_deref()).0)
                    }
                    op => {
                        let b = self.spec(&args[0], env, old).s();
                        match int_method(op, &self.ty(recv), &rv.s(), &b) {
                            IntMethod::Value(v) => Val::S(v),
                            IntMethod::Checked { ok, v, .. } => self.checked(e, &ok, v),
                        }
                    }
                }
            }
            // `Box::new(v)` is `v` (ADR-0047 §3).
            ExprKind::Call { path, args, .. } if crate::check::is_box_new(path) => {
                self.spec(&args[0], env, old)
            }
            // An integer from its bytes.
            // `u32::from(c)`: a character's scalar value (ADR-0050 §2).
            ExprKind::Call { path, args, .. } if is_char_value(path) => {
                self.spec(&args[0], env, old)
            }
            ExprKind::Call { path, args, .. }
                if path.len() == 2 && path[0].name == "char" && path[1].name == "from_u32" =>
            {
                let x = self.spec(&args[0], env, old).s();
                self.char_from_u32(e, x)
            }
            ExprKind::Call { path, args, .. } if crate::check::from_bytes_call(path).is_some() => {
                let (i, le) = crate::check::from_bytes_call(path).expect("a byte conversion");
                let v = self.spec(&args[0], env, old);
                from_bytes_val(i, le, &v)
            }
            // `f64::from(x)` (ADR-0061 §4): an integer's `f64`, or `x` itself.
            ExprKind::Call { path, args, .. } if crate::check::is_f64_from(path) => {
                let v = self.spec(&args[0], env, old).s();
                if self.ty(&args[0]) == TypeKind::F64 {
                    Val::S(v)
                } else {
                    Val::S(format!("(f64.from {v})"))
                }
            }
            ExprKind::Call { path, args, .. } if self.is_variant(path) => {
                let vals: Vec<Val> = args.iter().map(|a| self.spec(a, env, old)).collect();
                self.variant_value(&self.ty(e), &path.last().unwrap().name, &vals)
            }
            ExprKind::Path(segs) if crate::check::int_const(segs).is_some() => {
                Val::S(num(crate::check::int_const(segs).expect("checked").1))
            }
            ExprKind::Path(segs) if crate::check::f64_const(segs).is_some() => {
                Val::S(f64_lit(crate::check::f64_const(segs).expect("checked")))
            }
            ExprKind::Path(segs) => {
                self.variant_value(&self.ty(e), &segs.last().unwrap().name, &[])
            }
            ExprKind::Match { scrut, arms } => self.spec_match(scrut, arms, env, old),
            ExprKind::Call { path, args, .. } => {
                let target = self.resolve(path, &self.spec_mod.clone());
                if self.prog.t.fns[&target].kind == FnKind::Exec {
                    // ADR-0177: the result symbol of an executable function.
                    let mut flat = Vec::new();
                    for a in args {
                        let v = self.spec(a, env, old);
                        flatten(&v, &mut flat);
                    }
                    return self.result_app(&target, &flat);
                }
                let target = self.spec_target(target, e.span);
                let mut flat = Vec::new();
                let mut argv = Vec::new();
                for a in args {
                    let v = self.spec(a, env, old);
                    flatten(&v, &mut flat);
                    argv.push(v);
                }
                self.check_spec_recursion(&target, &argv, e.span);
                let flat = self.prog.project(&target, flat);
                let apps: Vec<String> = spec_funs(&target, self.prog.t)
                    .into_iter()
                    .map(|(f, _)| {
                        if flat.is_empty() {
                            f
                        } else {
                            format!("({f} {})", flat.join(" "))
                        }
                    })
                    .collect();
                let ret = self.prog.t.fns[&target].ret.clone();
                build(&ret, self.prog.t, &mut apps.into_iter())
            }
            ExprKind::Old(x) => {
                let ExprKind::Var(id) = &x.kind else {
                    panic!("old of non-variable")
                };
                old.get(&id.name).cloned().expect("old of unknown variable")
            }
            ExprKind::Quant { q, binders, body } => {
                // `exists` binds like `forall`: the same sorts, range facts
                // and triggers (ADR-0079). A recursive call under either is
                // checked for every value of the bound variables.
                let mut env2 = env.clone();
                let mut decl = Vec::new();
                let mut facts = Vec::new();
                for b in binders {
                    let s = sym(&format!("{}!{}", b.name.name, self.bound));
                    self.bound += 1;
                    let bt = self.local_ty(&b.name.name);
                    let sort = if matches!(bt, TypeKind::Param(_)) {
                        sort_of(&bt)
                    } else {
                        "Int".to_string()
                    };
                    decl.push(format!("({s} {sort})"));
                    if let Some(r) = range(&b.ty.kind, &s) {
                        facts.push(r);
                    }
                    env2.insert(b.name.name.clone(), Val::S(s));
                }
                self.foralls
                    .push((decl.clone(), facts.clone(), self.spec_pc.len()));
                self.triggers.push(Vec::new());
                let bt = self.spec(body, &env2, old).s();
                let pats = self.triggers.pop().unwrap();
                self.foralls.pop();
                let inner = match (q, facts.is_empty()) {
                    (_, true) => bt,
                    (Quantifier::Forall, false) => format!("(=> {} {bt})", and(&facts)),
                    (Quantifier::Exists, false) => format!("(and {} {bt})", and(&facts)),
                };
                // One multi-pattern per choice of an alternative from each
                // trigger (a struct trigger offers each of its leaves).
                let mut combos: Vec<Vec<String>> = vec![Vec::new()];
                for alts in &pats {
                    combos = combos
                        .iter()
                        .flat_map(|c| {
                            alts.iter().map(move |a| {
                                let mut c = c.clone();
                                c.push(a.clone());
                                c
                            })
                        })
                        .take(16)
                        .collect();
                }
                let patterns: Vec<String> = combos
                    .iter()
                    .map(|c| format!(":pattern ({})", c.join(" ")))
                    .collect();
                Val::S(format!(
                    "({} ({}) (! {inner} {}))",
                    q.keyword(),
                    decl.join(" "),
                    patterns.join(" ")
                ))
            }
            ExprKind::Trigger(x) => {
                let v = self.spec(x, env, old);
                if let Some(top) = self.triggers.last_mut() {
                    let mut leaves = Vec::new();
                    flatten(&v, &mut leaves);
                    top.push(leaves);
                }
                v
            }
            ExprKind::If { cond, then, els } => {
                let c = self.spec(cond, env, old).s();
                self.spec_pc.push(c.clone());
                let a = self.spec_block(then, env, old);
                self.spec_pc.pop();
                self.spec_pc.push(format!("(not {c})"));
                let b = match els {
                    Some(x) => self.spec(x, env, old),
                    None => Val::Unit,
                };
                self.spec_pc.pop();
                ite_val(&c, &a, &b)
            }
            ExprKind::Block(b) => self.spec_block(b, env, old),
            // `p(&a)` on a local array: the reference denotes the array.
            ExprKind::Ref { expr, .. } => self.spec(expr, env, old),
            ExprKind::StructLit { fields, .. } => {
                let t = self.ty(e);
                let mut vals: Vec<(usize, Val)> = fields
                    .iter()
                    .map(|(n, x)| {
                        (
                            field_index(&t, self.prog.t, &n.name),
                            self.spec(x, env, old),
                        )
                    })
                    .collect();
                vals.sort_by_key(|(k, _)| *k);
                let vals: Vec<Val> = vals.into_iter().map(|(_, v)| v).collect();
                // The checker rejects a recursive struct built here (E0432).
                assert!(
                    !dt_struct(&t, self.prog.t),
                    "recursive struct literal in a specification"
                );
                Val::Struct(vals)
            }
            ExprKind::Field { base, name } => {
                let bt = self.ty(base);
                let k = field_index(&bt, self.prog.t, &name.name);
                self.part = matches!(base.kind, ExprKind::Index { .. }).then(|| (k, self.ty(e)));
                match self.spec(base, env, old) {
                    Val::Struct(mut fs) => fs.swap_remove(k),
                    Val::S(x) if dt_struct(&bt, self.prog.t) => {
                        dt_fields(value_ty(&bt), &x, self.prog.t).swap_remove(k)
                    }
                    v => panic!("field of non-struct {v:?}"),
                }
            }
            ExprKind::Deref(x) => self.spec(x, env, old),
            // Array values in specifications: a constant
            // array of the first element (or the default scalar) with every
            // element stored; a repeat is a constant array per leaf.
            ExprKind::Array(items) => {
                let elem = elem_ty(&self.ty(e));
                let vals: Vec<Val> = items.iter().map(|it| self.spec(it, env, old)).collect();
                let base = match vals.first() {
                    Some(v) => const_elems(&elem, v, self.prog.t),
                    // No element: any value of the element type will do.
                    None => const_elems(&elem, &default_val(&elem, self.prog.t), self.prog.t),
                };
                let mut arr = base;
                for (k, v) in vals.iter().enumerate() {
                    arr = store_val(&arr, &k.to_string(), v);
                }
                let len = items.len().to_string();
                match arr {
                    Val::S(elems) => Val::A { elems, len },
                    elem => Val::Arr {
                        elem: Box::new(elem),
                        len,
                    },
                }
            }
            ExprKind::Repeat { value, count, .. } => {
                let elem = elem_ty(&self.ty(e));
                let v = self.spec(value, env, old);
                match const_elems(&elem, &v, self.prog.t) {
                    Val::S(elems) => Val::A {
                        elems,
                        len: count.to_string(),
                    },
                    t => Val::Arr {
                        elem: Box::new(t),
                        len: count.to_string(),
                    },
                }
            }
            ExprKind::Error => unreachable!("rejected by the checker"),
        }
    }

    fn spec_block(
        &mut self,
        b: &Block,
        env: &BTreeMap<String, Val>,
        old: &BTreeMap<String, Val>,
    ) -> Val {
        let mut env2 = env.clone();
        for s in &b.stmts {
            match s {
                Stmt::Let { name, init, .. } => {
                    let v = self.spec(init, &env2, old);
                    env2.insert(name.name.clone(), v);
                }
                Stmt::Expr(_) => {}
                _ => {
                    unreachable!("other statements in a specification are rejected by the checker")
                }
            }
        }
        match &b.tail {
            Some(t) => self.spec(t, &env2, old),
            None => Val::Unit,
        }
    }

    /// When checking a recursive spec fn's termination, every call into the
    /// same component must decrease the measure.
    fn check_spec_recursion(&mut self, target: &str, args: &[Val], span: Span) {
        let Some((comp, caller_measure, data)) = self.term_check.clone() else {
            return;
        };
        let base = self
            .prog
            .t
            .insts
            .get(target)
            .map_or(target, |(b, _)| b.as_str());
        if self.prog.t.recursive.get(base) != Some(&comp) {
            return;
        }
        let def = &self.prog.defs[target];
        let Some(d) = &def.f.decreases else { return };
        let env = bind_params(def.f, args);
        let saved = self.term_check.take();
        let callee_measure = self.in_def(&def.mod_path.clone(), def.tsub.clone(), |s| {
            s.measure(d, &env, &BTreeMap::new())
        });
        self.term_check = saved;
        let goal = self.decrease_goal(&(caller_measure, data), &callee_measure);
        let msg = format!("recursive call to `{target}` may not decrease its `decreases` measure");
        // Inside `forall`: for every value of the bound variables that
        // reaches the call, as Dafny checks it.
        if let Some((_, _, start)) = self.foralls.first() {
            let start = *start;
            let decls: Vec<String> = self.foralls.iter().flat_map(|f| f.0.clone()).collect();
            let mut inner: Vec<String> = self.foralls.iter().flat_map(|f| f.1.clone()).collect();
            inner.extend(self.spec_pc[start..].iter().cloned());
            let mut assumptions = self.pc.clone();
            assumptions.extend(self.spec_pc[..start].iter().cloned());
            self.obls.push(Obl {
                code: "E0813",
                span,
                msg,
                assumptions,
                goal: format!("(forall ({}) (=> {} {goal}))", decls.join(" "), and(&inner)),
                sub: None,
                shown: None,
            });
            return;
        }
        self.oblige("E0813", span, msg, goal);
    }

    /// Parameter `name` of a `proof fn` on entry: a fresh value with the
    /// facts every call proves of its argument (`type_facts`).
    fn proof_param(&mut self, name: &str) -> (Val, TypeKind) {
        let ty = self.local_ty(name);
        let n = self.pc.len();
        let v = self.fresh_val(name, &ty);
        self.pc.truncate(n);
        let facts = self.type_facts(&v, &ty, false);
        self.typed.insert(name.to_string());
        self.pc.extend(facts);
        (v, ty)
    }

    /// The termination obligations of recursive spec fn `f` of component
    /// `comp` with measure `dec`: on fresh values of its parameters, every
    /// call of its body into the component decreases the measure.
    /// It assumes of them what the definition's axiom asks before it unfolds
    /// (the guard in `axiom`) and nothing more: a branch that only a value
    /// outside its type reaches is unfolded too (ADR-0203).
    fn termination(&mut self, f: &FnDef, comp: usize, dec: &Expr) {
        let mut env = BTreeMap::new();
        let mut facts = Vec::new();
        let n = self.pc.len();
        for prm in &f.params {
            let ty = self.local_ty(&prm.name.name);
            let v = self.fresh_val(&prm.name.name, &ty);
            let (mut ls, mut terms) = (Vec::new(), Vec::new());
            leaves(&ty, self.prog.t, "", &mut ls);
            flatten(&v, &mut terms);
            assert_eq!(ls.len(), terms.len(), "leaves of `{}`", prm.name.name);
            facts.extend(ls.iter().zip(&terms).map(|((_, l), x)| l.fact(x)));
            env.insert(prm.name.name.clone(), v);
        }
        self.pc.truncate(n);
        let facts = self.prog.project(&self.path, facts);
        self.pc.extend(facts.into_iter().flatten());
        let (m, data) = self.measure(dec, &env, &BTreeMap::new());
        self.term_check = Some((comp, m, data));
        self.spec_block(&f.body, &env, &BTreeMap::new());
        self.term_check = None;
    }

    // ---------- executable code ----------

    fn eval(&mut self, e: &Expr) -> Val {
        if self.ghost {
            self.ghost_expr(e);
            return Val::Unit;
        }
        match &e.kind {
            ExprKind::Closure(_) => unreachable!("lowered before checking"),
            ExprKind::Range { .. } => unreachable!("only as `copy_within`'s argument (E0435)"),
            ExprKind::Loop {
                label,
                invariants,
                decreases,
                body,
            } => self.loop_core(
                label.as_ref(),
                None,
                invariants,
                decreases.as_deref(),
                body,
                None,
                e.span,
            ),
            // The state goes to the loop's exit; the path ends.
            ExprKind::Break { label, value } => {
                let v = match value {
                    Some(x) => self.eval(x),
                    None => Val::Unit,
                };
                if !self.dead {
                    let k = self.jump_target(label);
                    self.write_backs(self.loops[k].backs);
                    self.record_break(k, v);
                }
                Val::Unit
            }
            // Back to the loop's head: its invariants and measure (a `for`
            // steps its variable first).
            ExprKind::Continue { label } => {
                if !self.dead {
                    let k = self.jump_target(label);
                    self.write_backs(self.loops[k].backs);
                    self.end_iteration(k);
                    self.dead = true;
                }
                Val::Unit
            }
            // `match x { None => return None, Some(v) => v }` (`Ok(v) => v,
            // Err(e) => return Err(e)`: the arms in declaration order),
            // encoded as that expansion (ADR-0049 §3).
            // An operand that does not finish (`return`) ended the path.
            ExprKind::Try(x) if self.ty(x) == TypeKind::Never => self.eval(x),
            ExprKind::Try(x) => {
                let sv = self.eval(x).s();
                let st = self.ty(x);
                let (ok, bad) = crate::check::try_variants(&st).expect("checked `?`");
                let t = self.ty(e);
                // The checked result type: its data types by full path (the
                // written one names a unit's type by its short name).
                let rt = crate::check::subst(&self.prog.t.fns[&self.path].ret, &self.tsub);
                let go_on = |s: &mut Self| {
                    let (vals, facts) = s.payload(&st, ok, &sv);
                    s.pc.extend(facts);
                    vals.into_iter().next().expect("one payload")
                };
                let leave = |s: &mut Self| {
                    let (vals, facts) = s.payload(&st, bad, &sv);
                    s.pc.extend(facts);
                    let r = s.variant_value(&rt, bad, &vals);
                    s.write_backs(0);
                    s.post_check(r, e.span, "at this `?`");
                    s.dead = true;
                    Val::Unit
                };
                if ok == "Some" {
                    let c = format!("((_ is {}) {sv})", ctor(&st, bad));
                    self.branch(&c, &t, leave, go_on)
                } else {
                    let c = format!("((_ is {}) {sv})", ctor(&st, ok));
                    self.branch(&c, &t, go_on, leave)
                }
            }
            // The postconditions hold here, and the path ends (ADR-0049 §3).
            ExprKind::Return(x) => {
                let v = match x {
                    Some(x) => self.eval(x),
                    None => Val::Unit,
                };
                if !self.dead {
                    self.write_backs(0);
                    self.post_check(v, e.span, "at this `return`");
                    self.dead = true;
                }
                Val::Unit
            }
            ExprKind::Int(v, _) => Val::S(v.to_string()),
            ExprKind::Float(b) => Val::S(f64_lit(*b)),
            ExprKind::ByteLit(v) => Val::S(v.to_string()),
            // A byte string: its length and every element are known.
            ExprKind::ByteStr(v) => Val::A {
                elems: byte_array(v),
                len: v.len().to_string(),
            },
            // A string literal: its UTF-8 bytes (ADR-0050 §3).
            ExprKind::StrLit(t) => Val::A {
                elems: byte_array(t.as_bytes()),
                len: t.len().to_string(),
            },
            ExprKind::CharLit(c) => Val::S(c.to_string()),
            ExprKind::Bool(b) => Val::S(b.to_string()),
            ExprKind::Unit => Val::Unit,
            ExprKind::Var(id) if id.name == "None" && !self.vars.contains_key("None") => {
                self.variant_value(&self.ty(e), "None", &[])
            }
            ExprKind::Var(id) => self.vars[&id.name].clone(),
            // `f64` arithmetic is total in Rust: no obligation (ADR-0061 §3).
            ExprKind::Unary(UnOp::Neg, x) if self.ty(x) == TypeKind::F64 => {
                let v = self.eval(x).s();
                Val::S(f64_neg(x, &v))
            }
            ExprKind::Unary(UnOp::Neg, x) => {
                if let ExprKind::Int(v, _) = x.kind {
                    return Val::S(neg_lit(v));
                }
                let t = format!("(- {})", self.eval(x).s());
                let ty = self.ty(e);
                if let Some(r) = range(&ty, &t) {
                    self.oblige("E0803", e.span, "negation may overflow", r);
                }
                Val::S(t)
            }
            ExprKind::Unary(UnOp::Not, x) => {
                let v = self.eval(x).s();
                match self.ty(x).int() {
                    Some(i) => Val::S(not_term(i, &v)),
                    None => Val::S(format!("(not {v})")),
                }
            }
            ExprKind::Binary(op @ (BinOp::And | BinOp::Or), l, r) => {
                // Short-circuit: the right operand runs only when it matters.
                let lt = self.eval(l).s();
                let n = self.pc.len();
                let (guard, name) = if *op == BinOp::And {
                    (lt.clone(), "and")
                } else {
                    (format!("(not {lt})"), "or")
                };
                self.pc.push(guard.clone());
                let was = self.vars.clone();
                let rt = self.eval(r).s();
                // A right side that returned: the path goes on where it did
                // not run, and the value and the locals are the left one's.
                if std::mem::replace(&mut self.dead, false) {
                    self.vars = was;
                    self.pc.truncate(n);
                    self.pc.push(format!("(not {guard})"));
                    return Val::S(lt);
                }
                // Facts learned on the right (a callee's `ensures`, division
                // lemmas, element ranges) hold whenever it ran.
                let facts: Vec<String> = self.pc[n + 1..].to_vec();
                self.pc.truncate(n);
                // What it changed is changed only then.
                for k in self.in_binding_order(was.keys()) {
                    let now = self.vars[&k].clone();
                    if now != was[&k] {
                        let v = self.merge(&guard, &now, &was[&k], &self.local_ty(&k));
                        self.vars.insert(k, v);
                    }
                }
                self.pc.extend(guarded(&guard, &facts));
                Val::S(format!("({name} {lt} {rt})"))
            }
            // Text compares by bytes (ADR-0050 §2).
            ExprKind::Binary(op, l, r)
                if op.is_cmp() && (self.is_text_expr(l) || self.is_text_expr(r)) =>
            {
                let a = self.eval(l);
                let b = self.eval(r);
                Val::S(self.text_cmp_code(*op, &a, &b))
            }
            ExprKind::Binary(op, l, r) if self.ty(l) == TypeKind::F64 => {
                let lt = self.eval(l).s();
                let rt = self.eval(r).s();
                Val::S(f64_binary(*op, &lt, &rt).expect("an `f64` operation"))
            }
            ExprKind::Binary(op, l, r) => {
                let lt = self.eval(l).s();
                let rt = self.eval(r).s();
                let ty = self.ty(l);
                let signed = ty.is_signed();
                if op.is_bit() || op.is_shift() {
                    let Some(i) = ty.int() else {
                        return Val::S(bool_bit(*op, &lt, &rt));
                    };
                    if op.is_shift() {
                        self.shift_obligation(e, *op, i, r, &rt);
                    }
                    if let Some(t) = linear_bit(*op, i, &lt, &rt) {
                        return Val::S(t);
                    }
                    let xa = self.operand_bv(i, &lt);
                    let xb = self.operand_bv(i, &rt);
                    let t = bv_term(*op, i, &xa, &xb);
                    let facts = bit_facts(*op, i, &lt, &rt, &t);
                    self.pc.extend(facts);
                    return Val::S(t);
                }
                let t = match op {
                    BinOp::Add => format!("(+ {lt} {rt})"),
                    BinOp::Sub => format!("(- {lt} {rt})"),
                    BinOp::Mul => {
                        self.mul_facts(&lt, &rt);
                        format!("(* {lt} {rt})")
                    }
                    BinOp::Div | BinOp::Rem => {
                        self.oblige(
                            "E0804",
                            r.span,
                            "divisor may be zero",
                            format!("(not (= {rt} 0))"),
                        );
                        if *op == BinOp::Rem && signed {
                            let i = ty.int().expect("integer type");
                            self.oblige(
                                "E0803",
                                e.span,
                                format!("`{}::MIN % -1` may occur", i.name()),
                                format!(
                                    "(not (and (= {lt} {}) (= {rt} (- 1))))",
                                    num(i.min_value())
                                ),
                            );
                        }
                        let (q, r, lemmas) = if signed {
                            (
                                format!("(bmb_tdiv {lt} {rt})"),
                                format!("(bmb_trem {lt} {rt})"),
                                SIGNED_DIV_LEMMAS,
                            )
                        } else {
                            (
                                format!("(div {lt} {rt})"),
                                format!("(mod {lt} {rt})"),
                                UNSIGNED_DIV_LEMMAS,
                            )
                        };
                        for l in lemmas {
                            self.pc.push(instantiate(l, &lt, &rt, &q, &r));
                        }
                        if *op == BinOp::Div { q } else { r }
                    }
                    BinOp::Eq => return Val::S(format!("(= {lt} {rt})")),
                    BinOp::Ne => return Val::S(format!("(not (= {lt} {rt}))")),
                    BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        return Val::S(ord_term(*op, &self.ty(l), &lt, &rt));
                    }
                    _ => unreachable!("handled above"),
                };
                if let Some(rg) = range(&ty, &t) {
                    self.oblige(
                        "E0803",
                        e.span,
                        format!(
                            "`{}` may overflow `{}`",
                            op.symbol(),
                            crate::check::ty_str(&ty)
                        ),
                        rg,
                    );
                }
                Val::S(t)
            }
            ExprKind::Index { base, index } if matches!(index.kind, ExprKind::Range { .. }) => {
                let ExprKind::Range { lo, hi, .. } = &index.kind else {
                    unreachable!("a range")
                };
                if self.is_text_expr(base) {
                    self.str_slice(e, base, lo, hi)
                } else {
                    self.elem_slice(e, base, lo, hi)
                }
            }
            ExprKind::Index { base, index } => {
                let bv = self.eval(base);
                let i = self.eval(index).s();
                let len = match &bv {
                    Val::A { len, .. } | Val::Arr { len, .. } => len.clone(),
                    _ => panic!("index of non-array"),
                };
                self.oblige(
                    "E0805",
                    e.span,
                    "index may be out of bounds",
                    format!("(and (<= 0 {i}) (< {i} {len}))"),
                );
                let elems = match bv {
                    Val::Arr { elem, .. } => {
                        // Element ranges hold where an element is read.
                        let v = select_val(&elem, &i);
                        let facts = self.leaf_facts(&self.ty(e), &v);
                        self.pc.extend(facts);
                        return v;
                    }
                    Val::A { elems, .. } => elems,
                    _ => unreachable!(),
                };
                let t = format!("(select {elems} {i})");
                if let Some(r) = range(&self.ty(e), &t) {
                    self.pc.push(r);
                }
                Val::S(t)
            }
            // `T::try_from(x).unwrap()` / `.ok()` (ADR-0028 §1, §5).
            ExprKind::Method { recv, name, .. } if crate::check::conv_call(recv).is_some() => {
                let (target, args) = crate::check::conv_call(recv).unwrap();
                let v = self.eval(&args[0]).s();
                let st = self.ty(&args[0]);
                let r = range(&target, &v).expect("integer target");
                if name.name == "unwrap" {
                    if crate::check::conv_obligation(&st, &target) {
                        self.oblige(
                            "E0815",
                            e.span,
                            format!(
                                "conversion to `{}` may be out of range",
                                crate::check::ty_str(&target)
                            ),
                            r,
                        );
                    }
                    return Val::S(v);
                }
                self.checked(e, &r, v)
            }
            ExprKind::Method { recv, name, args } => {
                let rv = self.eval(recv);
                match name.name.as_str() {
                    "len" => match rv {
                        Val::A { len, .. } | Val::Arr { len, .. } => Val::S(len),
                        _ => panic!("len of scalar"),
                    },
                    "as_slice" | "as_mut_slice" | "clone" | "as_str" | "as_bytes" => rv,
                    // Text (ADR-0050 §2): its bytes change by characters.
                    m @ ("push_str" | "push") if self.is_text_expr(recv) => {
                        self.text_change(recv, rv, m, args)
                    }
                    "is_char_boundary" => {
                        let i = self.eval(&args[0]).s();
                        let Val::A { elems, len } = rv else {
                            panic!("is_char_boundary of {rv:?}")
                        };
                        Val::S(text::boundary(&elems, &len, &i))
                    }
                    "len_utf8" => {
                        let c = rv.s();
                        self.pc.push(text::scalar(&c));
                        Val::S(text::utf8_len(&c))
                    }
                    m @ ("push" | "pop" | "truncate" | "extend_from_slice"
                    | "extend_from_within" | "resize") => self.vec_change(e, recv, rv, m, args),
                    "copy_within" => self.copy_within(e, recv, rv, args),
                    m if value_ty(&self.ty(recv)) == &TypeKind::F64 => {
                        let b = args.first().map(|x| self.eval(x).s());
                        Val::S(f64_method(m, &rv.s(), b.as_deref()))
                    }
                    m @ ("checked_shl" | "checked_shr") => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = self.eval(&args[0]).s();
                        let w = &m.replace("checked", "wrapping");
                        let v = self.bit_method_code(w, i, &rv.s(), Some(&n));
                        self.checked(e, &format!("(< {n} {})", i.bits()), v)
                    }
                    m @ ("to_be_bytes" | "to_le_bytes") => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let le = m == "to_le_bytes";
                        self.pc.push(bytes_fact(i, le, &rv.s()));
                        bytes_val(i, le, &rv.s(), false)
                    }
                    "is_power_of_two" => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let c = self.bit_method_code("count_ones", i, &rv.s(), None);
                        Val::S(format!("(= {c} 1)"))
                    }
                    m if crate::check::bit_method_arity(m).is_some() => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = args.first().map(|x| self.eval(x).s());
                        Val::S(self.bit_method_code(m, i, &rv.s(), n.as_deref()))
                    }
                    op => {
                        let b = self.eval(&args[0]).s();
                        if op.ends_with("_mul") {
                            self.mul_facts(&rv.s(), &b);
                        }
                        match int_method(op, &self.ty(recv), &rv.s(), &b) {
                            IntMethod::Value(v) => Val::S(v),
                            IntMethod::Checked { ok, v, lemmas } => {
                                self.pc.extend(lemmas);
                                self.checked(e, &ok, v)
                            }
                        }
                    }
                }
            }
            ExprKind::Call { path, args, .. }
                if path.len() == 2
                    && matches!(path[0].name.as_str(), "Vec" | "String")
                    && matches!(path[1].name.as_str(), "new" | "with_capacity") =>
            {
                self.vec_new(e, path, args)
            }
            // Text built from text, and `char` (ADR-0050 §2).
            ExprKind::Call { path, args, .. }
                if crate::check::text_builtin(path) || is_char_value(path) =>
            {
                let v = self.eval(&args[0]);
                match path[1].name.as_str() {
                    "from_utf8" => self.string_from_utf8(e, v),
                    "from_u32" => self.char_from_u32(e, v.s()),
                    // What code reads of a `char` is a scalar value
                    // (ADR-0050 §3). Ghost code assumes nothing.
                    "from" if is_char_value(path) && !self.ghost => {
                        self.pc.push(text::scalar(&v.s()));
                        v
                    }
                    _ => v,
                }
            }
            ExprKind::Call { path, args, .. } if crate::check::is_box_new(path) => {
                self.eval(&args[0])
            }
            ExprKind::Call { path, args, .. } if crate::check::from_bytes_call(path).is_some() => {
                let (i, le) = crate::check::from_bytes_call(path).expect("a byte conversion");
                let v = self.eval(&args[0]);
                let r = from_bytes_val(i, le, &v);
                if let Val::A { elems, .. } = &v
                    && let Some(f) = from_bytes_fact(i, le, elems)
                {
                    self.pc.push(f);
                }
                r
            }
            // `f64::from(x)` (ADR-0061 §4): exact for a source of 32 bits or
            // fewer; a 64-bit source must be within `2^53` (E0815).
            ExprKind::Call { path, args, .. } if crate::check::is_f64_from(path) => {
                let v = self.eval(&args[0]).s();
                let st = self.ty(&args[0]);
                match st.int() {
                    None => Val::S(v),
                    Some(i) => {
                        if i.bits() == 64 {
                            self.oblige(
                                "E0815",
                                e.span,
                                format!(
                                    "`f64::from` of `{}` may not be exact (|x| <= 2^53)",
                                    i.name()
                                ),
                                format!("(and (<= (- {F64_EXACT}) {v}) (<= {v} {F64_EXACT}))"),
                            );
                        }
                        Val::S(format!("(f64.from {v})"))
                    }
                }
            }
            ExprKind::Call { path, args, .. } if crate::check::mem_op(path).is_some() => {
                self.mem_call(crate::check::mem_op(path).expect("checked"), args)
            }
            ExprKind::Call { path, args, .. } if self.is_variant(path) => {
                let vals: Vec<Val> = args.iter().map(|a| self.eval(a)).collect();
                self.variant_value(&self.ty(e), &path.last().unwrap().name, &vals)
            }
            ExprKind::Call { path, args, .. } => self.call(path, args, e.span),
            ExprKind::If { cond, then, els } => {
                let c = self.eval(cond).s();
                let t = self.ty(e);
                self.branch(
                    &c,
                    &t,
                    |s| s.block(then),
                    |s| match els {
                        Some(x) => s.eval(x),
                        None => Val::Unit,
                    },
                )
            }
            ExprKind::Block(b) => self.block(b),
            // An array of structs, enums or a type parameter's values: fresh
            // element arrays with each item stored, so no default value is needed.
            ExprKind::Array(items)
                if matches!(
                    elem_ty(&self.ty(e)),
                    TypeKind::Named { .. } | TypeKind::Param(_)
                ) || agg_elem(&elem_ty(&self.ty(e)), self.prog.t) =>
            {
                let elem = elem_ty(&self.ty(e));
                let vals: Vec<Val> = items.iter().map(|it| self.eval(it)).collect();
                let mut arr = if agg_elem(&elem, self.prog.t) {
                    self.fresh_struct_elems("arr", &elem)
                } else {
                    Val::S(self.fresh("arr.e", &format!("(Array Int {})", sort_of(&elem))))
                };
                for (k, v) in vals.iter().enumerate() {
                    arr = store_val(&arr, &k.to_string(), v);
                }
                let len = items.len().to_string();
                match arr {
                    Val::S(elems) => Val::A { elems, len },
                    elem => Val::Arr {
                        elem: Box::new(elem),
                        len,
                    },
                }
            }
            ExprKind::Array(items) => {
                let elem = elem_ty(&self.ty(e));
                let vals: Vec<String> = items.iter().map(|it| self.eval(it).s()).collect();
                // The fill is the one of specifications: one array, one term.
                let base = vals.first().map_or(default_of(&elem), |v| v);
                let mut arr = format!("((as const (Array Int {})) {base})", sort_of(&elem));
                for (k, v) in vals.iter().enumerate() {
                    arr = format!("(store {arr} {k} {v})");
                }
                Val::A {
                    elems: arr,
                    len: items.len().to_string(),
                }
            }
            ExprKind::Repeat { value, count, .. }
                if agg_elem(&elem_ty(&self.ty(e)), self.prog.t) =>
            {
                // One constant array per leaf of the element value.
                let elem = elem_ty(&self.ty(e));
                let v = self.eval(value);
                Val::Arr {
                    elem: Box::new(const_elems(&elem, &v, self.prog.t)),
                    len: count.to_string(),
                }
            }
            ExprKind::Repeat { value, count, .. } => {
                let elem = elem_ty(&self.ty(e));
                let v = self.eval(value).s();
                Val::A {
                    elems: format!("((as const (Array Int {})) {v})", sort_of(&elem)),
                    len: count.to_string(),
                }
            }
            ExprKind::Ref { expr, .. } => self.eval(expr),
            ExprKind::Old(_) | ExprKind::Quant { .. } | ExprKind::Trigger(_) | ExprKind::Error => {
                panic!("specification construct in executable code")
            }
            // Fields are evaluated as written; the value is in declaration order.
            ExprKind::StructLit { fields, .. } => {
                let t = self.ty(e);
                let mut vals: Vec<(usize, Val)> = Vec::new();
                for (n, x) in fields {
                    let v = self.eval(x);
                    vals.push((field_index(&t, self.prog.t, &n.name), v));
                }
                vals.sort_by_key(|(k, _)| *k);
                let vals: Vec<Val> = vals.into_iter().map(|(_, v)| v).collect();
                if dt_struct(&t, self.prog.t) {
                    return self.mk_struct(&t, vals);
                }
                let v = Val::Struct(vals);
                if let Some((made, mut at)) = self.site.take() {
                    if crate::check::ty_str(&t) == made {
                        at.push((self.state(), v.clone()));
                    }
                    self.site = Some((made, at));
                }
                v
            }
            ExprKind::Field { base, name } => {
                // A place under `&`/`&mut` has no recorded type.
                let bt = match self.ty(base) {
                    TypeKind::Error => self.place_ty(base),
                    t => t,
                };
                let k = field_index(&bt, self.prog.t, &name.name);
                match self.eval(base) {
                    Val::Struct(mut fs) => fs.swap_remove(k),
                    // A recursive struct: its selectors
                    // (their facts are added to each query, `struct_facts`).
                    Val::S(x) if dt_struct(&bt, self.prog.t) => {
                        dt_fields(value_ty(&bt), &x, self.prog.t).swap_remove(k)
                    }
                    v => panic!("field of non-struct {v:?}"),
                }
            }
            // A reference denotes its value (references are second-class).
            ExprKind::Deref(x) => self.eval(x),
            ExprKind::Path(segs) if crate::check::int_const(segs).is_some() => {
                Val::S(num(crate::check::int_const(segs).expect("checked").1))
            }
            ExprKind::Path(segs) if crate::check::f64_const(segs).is_some() => {
                Val::S(f64_lit(crate::check::f64_const(segs).expect("checked")))
            }
            ExprKind::Path(segs) => {
                self.variant_value(&self.ty(e), &segs.last().unwrap().name, &[])
            }
            ExprKind::Match { scrut, arms } => {
                let sv = self.eval(scrut).s();
                let st = self.ty(scrut);
                let t = self.ty(e);
                // A `&mut` match (ADR-0055): the arm's bindings are written
                // back to the scrutinee's place at its end.
                let back = match (&st, &scrut.kind) {
                    (TypeKind::Ref { mutable: true, .. }, ExprKind::Ref { expr, .. }) => {
                        Some((**expr).clone())
                    }
                    (TypeKind::Ref { mutable: true, .. }, _) => Some((**scrut).clone()),
                    _ => None,
                };
                self.match_arms(&sv, &st, arms, 0, &t, back.as_ref(), (true, false))
            }
        }
    }

    /// Runs two branches from the same state and merges them under `c`.
    /// Binds local `k` to `v`, noting when it was first bound.
    fn bind_var(&mut self, k: String, v: Val) {
        if !self.var_rank.contains_key(&k) {
            let r = self.var_rank.len();
            self.var_rank.insert(k.clone(), r);
        }
        self.vars.insert(k, v);
    }

    /// `names` in the order they were first bound (ADR-0063 §2).
    fn in_binding_order<'n>(&self, names: impl IntoIterator<Item = &'n String>) -> Vec<String> {
        let mut out: Vec<String> = names.into_iter().cloned().collect();
        out.sort_by_key(|n| self.var_rank.get(n).copied().unwrap_or(usize::MAX));
        out
    }

    fn branch(
        &mut self,
        c: &str,
        ty: &TypeKind,
        then_f: impl FnOnce(&mut Self) -> Val,
        else_f: impl FnOnce(&mut Self) -> Val,
    ) -> Val {
        let base_vars = self.vars.clone();
        let n = self.pc.len();
        self.pc.push(c.to_string());
        let tv = then_f(self);
        let then_vars = std::mem::replace(&mut self.vars, base_vars.clone());
        let then_facts: Vec<String> = self.pc[n + 1..].to_vec();
        let then_dead = std::mem::replace(&mut self.dead, false);
        self.pc.truncate(n);
        self.pc.push(format!("(not {c})"));
        let ev = else_f(self);
        let else_vars = std::mem::take(&mut self.vars);
        let else_facts: Vec<String> = self.pc[n + 1..].to_vec();
        let else_dead = std::mem::replace(&mut self.dead, false);
        self.pc.truncate(n);
        // A side that returned does not reach the join (ADR-0049 §3): the
        // path goes on under the other side's condition and facts. The
        // names that side bound (an arm's bindings, a block's `let`s) end
        // with it, as they do at a join: one left behind met a later loop
        // variable of the same name, which is gone after its loop on one
        // side of a later branch only.
        match (then_dead, else_dead) {
            (true, true) => {
                self.dead = true;
                self.vars = base_vars;
                return tv;
            }
            (true, false) => {
                self.vars = else_vars;
                self.vars.retain(|k, _| base_vars.contains_key(k));
                self.pc.push(format!("(not {c})"));
                self.pc.extend(else_facts);
                return ev;
            }
            (false, true) => {
                self.vars = then_vars;
                self.vars.retain(|k, _| base_vars.contains_key(k));
                self.pc.push(c.to_string());
                self.pc.extend(then_facts);
                return tv;
            }
            (false, false) => {}
        }
        let mut merged = BTreeMap::new();
        for k in &self.in_binding_order(base_vars.keys()) {
            let (a, b) = (&then_vars[k], &else_vars[k]);
            let t = if a == b {
                TypeKind::Error
            } else {
                self.local_ty(k)
            };
            let v = self.merge(c, a, b, &t);
            merged.insert(k.clone(), v);
        }
        self.vars = merged;
        self.pc.extend(guarded(c, &then_facts));
        self.pc.extend(guarded(&format!("(not {c})"), &else_facts));
        self.merge(c, &tv, &ev, ty)
    }

    /// `ite(c, a, b)`. A large merged term is bound to a fresh constant so
    /// that later merges refer to it instead of copying it: copying doubles
    /// the term at every sequential `if`.
    fn merge(&mut self, c: &str, a: &Val, b: &Val, t: &TypeKind) -> Val {
        // A term's size in atoms, not characters: a size in characters
        // counted the length of the names in it, so renaming a definition
        // or local changed which merges were bound (ADR-0063 §2).
        const BIND_ABOVE: usize = 24;
        fn size(term: &str) -> usize {
            term.split(|c: char| c == '(' || c == ')' || c.is_whitespace())
                .filter(|w| !w.is_empty())
                .count()
        }
        match (a, b) {
            (Val::S(x), Val::S(y)) => {
                let term = ite(c, x, y);
                if size(&term) > BIND_ABOVE
                    && !matches!(t, TypeKind::Error | TypeKind::Unit)
                    && !is_array(t)
                {
                    let v = self.fresh("merge", &sort_of(t));
                    self.pc.push(format!("(= {v} {term})"));
                    Val::S(v)
                } else {
                    Val::S(term)
                }
            }
            (Val::Struct(xs), Val::Struct(ys)) => {
                let tys: Vec<TypeKind> = match flat_fields(t, self.prog.t) {
                    Some(fs) => fs.iter().map(|(_, ft)| ft.clone()).collect(),
                    None => vec![TypeKind::Error; xs.len()],
                };
                Val::Struct(
                    xs.iter()
                        .zip(ys)
                        .zip(&tys)
                        .map(|((x, y), ft)| {
                            let ft = if x == y { TypeKind::Error } else { ft.clone() };
                            self.merge(c, x, y, &ft)
                        })
                        .collect(),
                )
            }
            (Val::Arr { .. }, Val::Arr { .. }) => ite_val(c, a, b),
            (Val::A { elems: e1, len: l1 }, Val::A { elems: e2, len: l2 }) => {
                let mut elems = ite(c, e1, e2);
                if size(&elems) > BIND_ABOVE && is_array(t) {
                    let v = self.fresh("merge", &format!("(Array Int {})", sort_of(&elem_ty(t))));
                    self.pc.push(format!("(= {v} {elems})"));
                    elems = v;
                }
                Val::A {
                    elems,
                    len: ite(c, l1, l2),
                }
            }
            _ => a.clone(),
        }
    }

    /// The postconditions of the function at a point where it returns
    /// `result` (the end of the body, or a `return`, ADR-0049 §3).
    fn post_check(&mut self, result: Val, at: Span, how: &str) {
        let f = self.prog.defs[&self.path].f;
        let (mut env, old) = self.cur_env();
        if let Some(n) = &f.ret.name {
            env.insert(n.name.clone(), result.clone());
        }
        for en in &f.ensures {
            let g = self.spec(en, &env, &old).s();
            self.oblige(
                "E0802",
                en.span,
                format!("postcondition `{}` may not hold", pred_name(en)),
                g,
            );
        }
        // What the function lets go is valid (ADR-0060 §2).
        self.exit_valid(&result, at, how);
    }

    fn block(&mut self, b: &Block) -> Val {
        // What follows a `return` on this path does not run.
        for s in &b.stmts {
            if self.dead {
                return Val::Unit;
            }
            self.stmt(s);
        }
        match &b.tail {
            Some(t) if !self.dead => self.eval(t),
            _ => Val::Unit,
        }
    }

    fn cur_env(&self) -> (BTreeMap<String, Val>, BTreeMap<String, Val>) {
        (self.vars.clone(), self.old.clone())
    }

    /// The entry state of the executable function `f` (this encoder's
    /// definition), the one encoding of it: the proof of the body, a
    /// contract comparison, the satisfiability checks (W0901, W0918) and
    /// the examples of a contract (`examples`) all start here. Each
    /// parameter is a fresh value in its type's range, valid (ADR-0060 §2:
    /// its caller proved it) and, where it is text, valid UTF-8 (ADR-0050
    /// §3); the value behind a `&mut` parameter is also its
    /// `old`. The parameters are `inputs`, in order.
    fn entry_params(&mut self, f: &FnDef) {
        let path = self.path.clone();
        for (i, prm) in f.params.iter().enumerate() {
            let ty = self.local_ty(&prm.name.name);
            let v = match self.captured.take() {
                Some(v) => v,
                None => self.fresh_val(&prm.name.name, &ty),
            };
            self.assume_valid(&v, &ty);
            if self.text_at(&path, Some(i)) {
                self.assume_text(&v);
            }
            if let TypeKind::Ref { mutable: true, .. } = prm.ty.kind {
                self.old.insert(prm.name.name.clone(), v.clone());
            }
            self.inputs.push((prm.name.name.clone(), v.clone(), ty));
            self.bind_var(prm.name.name.clone(), v);
        }
    }

    /// The `requires` clauses of `f` on the entry state (`entry_params`),
    /// one term per clause.
    fn entry_requires(&mut self, f: &FnDef) -> Vec<String> {
        let (env, old) = self.cur_env();
        f.requires
            .iter()
            .map(|r| self.spec(r, &env, &old).s())
            .collect()
    }

    /// The obligations of the executable function `f` (this encoder's
    /// definition): on the entry state, the refinement of its trait's
    /// contract, then the body under its `requires` and the postconditions
    /// where it ends.
    fn exec_body(&mut self, f: &FnDef) {
        self.entry_params(f);
        if let Some((decl, rsub)) = refinement_of(self.prog.t, &self.path) {
            self.refines(f, &decl, rsub, RefineAt::Trait);
        }
        let req = self.entry_requires(f);
        self.pc.extend(req);
        let (env, old) = self.cur_env();
        if let Some(dec) = &f.decreases {
            self.entry_measure = Some(self.measure(dec, &env, &old));
        }
        let result = self.block(&f.body);
        if !self.dead {
            self.mark_reach(f.name.span, "end of the body");
            let at = f.body.tail.as_ref().map_or(f.name.span, |t| t.span);
            self.post_check(result, at, "at the end of the body");
        }
    }

    /// The obligations of the proof fn `f` (this encoder's definition): its
    /// body is ghost code, proved against its contract. Each parameter
    /// satisfies what every call proves of its argument (`type_facts`), and
    /// nothing more.
    fn proof_body(&mut self, f: &FnDef) {
        for prm in &f.params {
            let (v, ty) = self.proof_param(&prm.name.name);
            self.inputs.push((prm.name.name.clone(), v.clone(), ty));
            self.bind_var(prm.name.name.clone(), v);
        }
        let (env, old) = self.cur_env();
        for r in &f.requires {
            let g = self.spec(r, &env, &old).s();
            self.pc.push(g);
        }
        if let Some(dec) = &f.decreases {
            self.entry_measure = Some(self.measure(dec, &env, &old));
        }
        self.ghost = true;
        self.block(&f.body);
        self.ghost = false;
        self.mark_reach(f.name.span, "end of the body");
        self.post_check(Val::Unit, f.name.span, "at the end of the body");
    }

    /// The value behind a `&mut` parameter after the function: the callee
    /// may change the place, the elements of a slice but never its length;
    /// a `&mut Vec<T>` or a `&mut String` also its length (text is bytes
    /// here: `Tables::lowered`). `before` is the value on
    /// entry, `ty` the parameter's type and `grows` whether it is growable.
    fn behind_mut_after(&mut self, base: &str, before: &Val, ty: &TypeKind, grows: bool) -> Val {
        let e = elem_ty(ty);
        let new_len = |s: &mut Self, len: &String| {
            if !grows {
                return len.clone();
            }
            let l = s.fresh(&format!("{base}.len"), "Int");
            s.pc.push(format!("(and (<= 0 {l}) (<= {l} {}))", len_max(&e)));
            l
        };
        match before {
            Val::A { len, .. } => Val::A {
                elems: self.fresh_elems(base, &e, false),
                len: new_len(self, len),
            },
            Val::Arr { len, .. } => Val::Arr {
                elem: Box::new(self.fresh_struct_elems(base, &e)),
                len: new_len(self, len),
            },
            _ => self.fresh_val(base, ty),
        }
    }

    /// Ghost code (ADR-0062 §2): `if` and `match` branch on specifications
    /// (the facts proved on a side hold under its condition), a `proof fn`
    /// call proves its preconditions and assumes its `ensures`, and any
    /// other expression is a specification with no effect.
    fn ghost_expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::If { cond, then, els } => {
                let (env, old) = self.cur_env();
                let c = self.spec(cond, &env, &old).s();
                self.branch(
                    &c,
                    &TypeKind::Unit,
                    |s| s.block(then),
                    |s| match els {
                        Some(x) => s.eval(x),
                        None => Val::Unit,
                    },
                );
            }
            ExprKind::Match { scrut, arms } => {
                let (env, old) = self.cur_env();
                let sv = self.spec(scrut, &env, &old).s();
                let st = value_ty(&self.ty(scrut)).clone();
                let coded = coded_place(scrut, &self.coded);
                // What a parameter of the lemma holds: every call proves
                // the payload ranges `type_facts` states.
                let typed = coded_place(scrut, &self.typed)
                    && !holds_itself(&st, self.prog.t)
                    && (!has_index(scrut) || !open_enum(&st, self.prog.t));
                self.match_arms(&sv, &st, arms, 0, &TypeKind::Unit, None, (coded, typed));
            }
            ExprKind::Block(b) => {
                self.block(b);
            }
            ExprKind::Call { path, args, .. } => {
                let target = self.resolve(path, &self.mod_path.clone());
                if self
                    .prog
                    .t
                    .fns
                    .get(&target)
                    .is_some_and(|s| s.kind == FnKind::Proof)
                {
                    self.call(path, args, e.span);
                }
            }
            _ => {}
        }
    }

    /// A `proof { .. }` block in executable code: its facts hold from here
    /// on; its `let`s end with it.
    fn proof_block(&mut self, body: &Block) {
        let before: BTreeSet<String> = self.vars.keys().cloned().collect();
        let ghost = std::mem::replace(&mut self.ghost, true);
        if !ghost {
            self.coded = before.clone();
        }
        self.block(body);
        self.ghost = ghost;
        self.coded.retain(|_| ghost);
        self.vars.retain(|k, _| before.contains(k));
    }

    /// `assert(e) by (bit_vector)` (ADR-0048 §4): `e` is
    /// proved in a query of its own (`subproof::bit_vector`) that sees its
    /// free variables only, each over its whole type, and none of the path's
    /// facts (Verus's rule; a needed fact is written as `p ==> q`). The
    /// query translates the very term the enclosing query then assumes,
    /// under the free variables' ranges and the guards of unfolded spec fns
    /// (true of every value of code: a variable of code is in its type).
    /// Code, a `proof` block and a `proof fn` body treat it alike.
    fn sub_proof(&mut self, _prover: Prover, cond: &Expr, span: Span) {
        // Elements, fields and the like are variables of the sub-proof: it proves the fact for every value of them, and
        // the assumed fact is the original term, so instantiating them is
        // the only step between the two.
        let mut reads = Vec::new();
        let bv_cond = self.abstract_reads(cond, &mut Vec::new(), &mut reads);
        let mut free = BTreeMap::new();
        self.free_scalars(&bv_cond, &mut Vec::new(), &mut free);
        let (mut env, old) = self.cur_env();
        for (name, read) in &reads {
            let v = self.spec(read, &env, &old);
            env.insert(name.clone(), v);
        }
        let fresh: BTreeMap<String, Val> =
            free.keys().map(|n| (n.clone(), Val::S(sym(n)))).collect();
        let term = self.spec(&bv_cond, &fresh, &BTreeMap::new()).s();
        let fact = self.spec(cond, &env, &old).s();
        let vars: Vec<(String, crate::subproof::Sort)> =
            free.iter().map(|(n, s)| (sym(n), *s)).collect();
        let revealed: BTreeSet<String> = self
            .prog
            .revealed(&self.path, self.prog.defs[&self.path].f, &self.mod_path)
            .into_iter()
            .collect();
        let mut hidden = Vec::new();
        let query = match smt::parse(&term) {
            Some(t) => crate::subproof::bit_vector(&t, &vars, &mut |f, ps| {
                self.unfold_spec(f, ps, &revealed, &mut hidden)
            }),
            None => Err("the assertion has no SMT term".to_string()),
        }
        .map_err(|why| (why, hidden));
        // The variables' values here, for the assumed fact.
        let real: BTreeMap<String, smt::Sexp> = free
            .keys()
            .filter_map(|n| Some((sym(n), smt::parse(&env.get(n)?.s())?)))
            .collect();
        let mut ante: Vec<String> = free
            .iter()
            .filter_map(|(n, s)| match s {
                crate::subproof::Sort::Int(i) => Some(range_int(*i, &env.get(n)?.s())),
                crate::subproof::Sort::Bool | crate::subproof::Sort::F64 => None,
            })
            .collect();
        if let Ok(q) = &query {
            for g in &q.guards {
                if let Some(g) = smt::parse(g) {
                    ante.push(smt::print(&subst_atoms(&g, &real)));
                }
            }
        }
        let goal = query
            .as_ref()
            .map_or("false".to_string(), |q| q.goal.clone());
        self.obls.push(Obl {
            code: "E0818",
            span,
            msg: "bit-vector assertion may not hold".into(),
            assumptions: Vec::new(),
            goal,
            sub: Some(query),
            shown: None,
        });
        self.pc.push(if ante.is_empty() {
            fact
        } else {
            format!("(=> {} {fact})", and(&ante))
        });
    }

    /// `e` with each scalar read of another value (an element, a field, a
    /// value behind a reference, a method of a non-scalar receiver) that
    /// names no `let` of the assertion replaced by a variable, one per
    /// distinct read (by its text), listed in `reads` with the read
    /// (`check::bit_vector_terms`). The variable keeps the
    /// read's span, so it has the read's type.
    fn abstract_reads(
        &self,
        e: &Expr,
        bound: &mut Vec<String>,
        reads: &mut Vec<(String, Expr)>,
    ) -> Expr {
        let read = match &e.kind {
            ExprKind::Index { .. } | ExprKind::Field { .. } | ExprKind::Deref(_) => true,
            // A widening conversion is its operand's own value.
            ExprKind::Method { recv, .. } => {
                crate::check::conv_call(recv).is_none() && !crate::check::is_scalar(&self.ty(recv))
            }
            _ => false,
        };
        if read
            && crate::check::is_scalar(&self.ty(e))
            && !bound.iter().any(|b| crate::check::mentions(e, b))
        {
            let text = crate::fmt::expr_text(e);
            let k = match reads
                .iter()
                .position(|(_, x)| crate::fmt::expr_text(x) == text)
            {
                Some(k) => k,
                None => {
                    // The read's text, which no local's name can be (it
                    // holds `[`, `.`, `*` or `(`), names it in a
                    // counterexample; an SMT quoted symbol cannot hold `|`.
                    let name = if text.contains(['|', '\\']) {
                        format!("read#{}", reads.len())
                    } else {
                        text.clone()
                    };
                    reads.push((name, e.clone()));
                    reads.len() - 1
                }
            };
            return Expr {
                kind: ExprKind::Var(Ident {
                    name: reads[k].0.clone(),
                    span: e.span,
                }),
                span: e.span,
            };
        }
        let mut out = e.clone();
        match &mut out.kind {
            ExprKind::Unary(_, x) => **x = self.abstract_reads(x, bound, reads),
            ExprKind::Binary(_, a, b) => {
                **a = self.abstract_reads(a, bound, reads);
                **b = self.abstract_reads(b, bound, reads);
            }
            ExprKind::If { cond, then, els } => {
                **cond = self.abstract_reads(cond, bound, reads);
                *then = self.abstract_block(then, bound, reads);
                if let Some(x) = els {
                    **x = self.abstract_reads(x, bound, reads);
                }
            }
            ExprKind::Block(b) => *b = self.abstract_block(b, bound, reads),
            ExprKind::Call { args, .. } => {
                for a in args.iter_mut() {
                    *a = self.abstract_reads(a, bound, reads);
                }
            }
            ExprKind::Method { recv, args, .. } => {
                **recv = self.abstract_reads(recv, bound, reads);
                for a in args.iter_mut() {
                    *a = self.abstract_reads(a, bound, reads);
                }
            }
            _ => {}
        }
        out
    }

    fn abstract_block(
        &self,
        b: &Block,
        bound: &mut Vec<String>,
        reads: &mut Vec<(String, Expr)>,
    ) -> Block {
        let n = bound.len();
        let mut out = b.clone();
        for s in out.stmts.iter_mut() {
            if let Stmt::Let { name, init, .. } = s {
                *init = self.abstract_reads(init, bound, reads);
                bound.push(name.name.clone());
            }
        }
        if let Some(t) = &mut out.tail {
            **t = self.abstract_reads(t, bound, reads);
        }
        bound.truncate(n);
        out
    }

    /// The free variables of a `by (bit_vector)` assertion (integers and
    /// `bool`s, E0515) with their sorts; `bound` are the `let`s around.
    fn free_scalars(
        &self,
        e: &Expr,
        bound: &mut Vec<String>,
        out: &mut BTreeMap<String, crate::subproof::Sort>,
    ) {
        match &e.kind {
            ExprKind::Var(id) if !bound.contains(&id.name) => {
                let sort = match self.ty(e) {
                    TypeKind::Int(i) => crate::subproof::Sort::Int(i),
                    TypeKind::F64 => crate::subproof::Sort::F64,
                    _ => crate::subproof::Sort::Bool,
                };
                out.insert(id.name.clone(), sort);
            }
            ExprKind::Unary(_, x) => self.free_scalars(x, bound, out),
            ExprKind::Binary(_, a, b) => {
                self.free_scalars(a, bound, out);
                self.free_scalars(b, bound, out);
            }
            ExprKind::If { cond, then, els } => {
                self.free_scalars(cond, bound, out);
                self.free_block(then, bound, out);
                if let Some(x) = els {
                    self.free_scalars(x, bound, out);
                }
            }
            ExprKind::Block(b) => self.free_block(b, bound, out),
            ExprKind::Call { args, .. } => {
                args.iter().for_each(|a| self.free_scalars(a, bound, out));
            }
            ExprKind::Method { recv, args, .. } => {
                self.free_scalars(recv, bound, out);
                args.iter().for_each(|a| self.free_scalars(a, bound, out));
            }
            _ => {}
        }
    }

    fn free_block(
        &self,
        b: &Block,
        bound: &mut Vec<String>,
        out: &mut BTreeMap<String, crate::subproof::Sort>,
    ) {
        let n = bound.len();
        for s in &b.stmts {
            if let Stmt::Let { name, init, .. } = s {
                self.free_scalars(init, bound, out);
                bound.push(name.name.clone());
            }
        }
        if let Some(t) = &b.tail {
            self.free_scalars(t, bound, out);
        }
        bound.truncate(n);
    }

    /// The body of the spec fn whose SMT symbol is `f`, over the
    /// placeholders `ps` for its parameters, for a sub-proof. Only a
    /// non-recursive, non-generic spec fn of integers and `bool`s that the
    /// definition reveals (`#[uses]`) unfolds; its body is translated as the
    /// encoder translates it everywhere (`spec_block`).
    fn unfold_spec(
        &mut self,
        f: &str,
        ps: &[String],
        revealed: &BTreeSet<String>,
        hidden: &mut Vec<String>,
    ) -> Result<Option<crate::subproof::Unfolded>, String> {
        use crate::subproof::Sort;
        let prog = self.prog;
        let Some((path, d)) = prog
            .defs
            .iter()
            .find(|(p, d)| d.f.kind == FnKind::Spec && sym(p) == f)
        else {
            return Ok(None);
        };
        let sig = &prog.t.fns[path];
        if d.inst || !sig.generics.is_empty() {
            return Err(format!(
                "`{path}` is generic: a bit-vector sub-proof unfolds spec fns of integers, `f64`s and `bool`s"
            ));
        }
        if !revealed.contains(path) {
            // As `hidden_predicates` names it: local in its own unit.
            let local = path
                .strip_prefix(&format!("{}::", self.mod_path))
                .filter(|l| !l.contains("::"));
            hidden.push(local.unwrap_or(path).to_string());
            return Err(format!(
                "`{path}` is not revealed (the sub-proof unfolds the spec fns the assertion calls)"
            ));
        }
        if prog.t.recursive.contains_key(path) {
            return Err(format!(
                "`{path}` is recursive: a bit-vector sub-proof unfolds only non-recursive spec fns"
            ));
        }
        let sort = |t: &TypeKind| match t {
            TypeKind::Int(i) => Some(Sort::Int(*i)),
            TypeKind::Bool => Some(Sort::Bool),
            TypeKind::F64 => Some(Sort::F64),
            _ => None,
        };
        let params: Option<Vec<Sort>> = sig.params.iter().map(sort).collect();
        let (Some(params), Some(_)) = (params, sort(&sig.ret)) else {
            return Err(format!(
                "`{path}` takes or returns a value that is not an integer, `f64` or `bool`"
            ));
        };
        // The application holds the parameters the spec fn reads
        // (`Prog::project`; each parameter here is one leaf): those take
        // the placeholders in order. One it does not read is bound to its
        // own name, as in the definition (`Prog::axiom`), and is in no
        // term of the body.
        let reads: Vec<bool> = match prog.spec_reads.borrow().get(path) {
            Some(m) => m.clone(),
            None => vec![true; params.len()],
        };
        let mut held = ps.iter();
        let mut env: BTreeMap<String, Val> = BTreeMap::new();
        for (p, read) in d.f.params.iter().zip(&reads) {
            let s = match read.then(|| held.next()).flatten() {
                Some(s) => s.clone(),
                None => sym(&format!("{}!p", p.name.name)),
            };
            env.insert(p.name.name.clone(), Val::S(s));
        }
        let params: Vec<Sort> = prog.project(path, params);
        let body = self
            .in_def(&d.mod_path, BTreeMap::new(), |s| {
                s.spec_block(&d.f.body, &env, &BTreeMap::new())
            })
            .s();
        let body = smt::parse(&body).ok_or_else(|| format!("`{path}` has no SMT term"))?;
        Ok(Some(crate::subproof::Unfolded { body, params }))
    }

    fn stmt(&mut self, s: &Stmt) {
        match s {
            Stmt::LetFields { .. } => unreachable!("rejected by the checker (E0230)"),
            // A ghost `let` binds a specification value.
            Stmt::Let { name, init, .. } if self.ghost => {
                let (env, old) = self.cur_env();
                let v = self.spec(init, &env, &old);
                self.coded.remove(&name.name);
                self.typed.remove(&name.name);
                self.bind_var(name.name.clone(), v);
            }
            Stmt::Let { name, init, .. } => {
                let v = self.eval(init);
                self.bind_var(name.name.clone(), v);
            }
            Stmt::Proof { body, .. } => self.proof_block(body),
            Stmt::Assign { target, value, .. } => {
                // Rust evaluates the value, then the place (and its bounds).
                let v = self.eval(value);
                let mut steps = Vec::new();
                let root = self.place(target, &mut steps, true);
                let cur = self.vars[&root].clone();
                let nv = self.set_at(cur, &steps, v);
                self.bind_var(root, nv);
            }
            Stmt::Assert {
                cond,
                by: Some(p),
                span,
            } => self.sub_proof(*p, cond, *span),
            Stmt::Assert { cond, span, .. } => {
                let (env, old) = self.cur_env();
                let g = self.spec(cond, &env, &old).s();
                self.oblige("E0810", *span, "assertion may not hold", g);
            }
            // A trusted fact (ADR-0029 §2): only in a pass that trusts.
            Stmt::Assume { cond, .. } => {
                if trusts_assumptions() {
                    let (env, old) = self.cur_env();
                    let g = self.spec(cond, &env, &old).s();
                    self.pc.push(g);
                }
            }
            Stmt::Expr(e) => {
                self.eval(e);
            }
            Stmt::While {
                label,
                cond,
                invariants,
                decreases,
                body,
                span,
            } => {
                self.loop_core(
                    label.as_ref(),
                    Some(cond),
                    invariants,
                    decreases.as_ref(),
                    body,
                    None,
                    *span,
                );
            }
            // `let mut i = lo; while i < hi invariant lo <= i && (i <= hi
            // || i == lo), .. decreases hi - i { body; i = i + 1; }` with
            // the bounds evaluated once (ADR-0049 §2, §3): the encoding is
            // that expansion's, query for query.
            Stmt::For {
                label,
                var,
                lo,
                hi,
                inclusive,
                invariants,
                body,
                span,
            } => {
                let lo = self.eval(lo).s();
                let hi = self.eval(hi).s();
                let ty = self.local_ty(&var.name);
                self.bind_var(var.name.clone(), Val::S(lo.clone()));
                let step = ForStep {
                    var: var.name.clone(),
                    ty,
                    lo,
                    hi,
                    inclusive: *inclusive,
                    span: *span,
                };
                self.loop_core(
                    label.as_ref(),
                    None,
                    invariants,
                    None,
                    body,
                    Some(step),
                    *span,
                );
                self.vars.remove(&var.name);
            }
        }
    }

    /// A `while` (with `cond`), a range `for` (with `step`) or a `loop`
    /// (with neither): its value is that of the `break e` that leaves a
    /// `loop` (ADR-0049 §3).
    #[allow(clippy::too_many_arguments)]
    fn loop_core(
        &mut self,
        label: Option<&Ident>,
        cond: Option<&Expr>,
        invariants: &[Expr],
        decreases: Option<&Expr>,
        body: &Block,
        step: Option<ForStep>,
        span: Span,
    ) -> Val {
        // A `while` and a `for` also leave when their condition is false.
        let exits = cond.is_some() || step.is_some();
        if let Some(st) = &step {
            let g = for_bounds(st, &st.lo);
            self.oblige("E0806", st.span, "loop invariant may not hold on entry", g);
        }
        for inv in invariants {
            let (env, old) = self.cur_env();
            let g = self.spec(inv, &env, &old).s();
            self.oblige("E0806", inv.span, "loop invariant may not hold on entry", g);
        }
        // Havoc everything the loop may change, then assume the invariants.
        let mut modified = BTreeSet::new();
        assigned_in_block(body, &mut modified);
        if let Some(cond) = cond {
            assigned_in_expr(cond, &mut modified);
        }
        if let Some(st) = &step {
            modified.insert(st.var.clone());
        }
        let mut_params: BTreeSet<String> = self.prog.defs[&self.path]
            .f
            .params
            .iter()
            .filter(|p| matches!(p.ty.kind, TypeKind::Ref { mutable: true, .. }))
            .map(|p| p.name.name.clone())
            .collect();
        let modified: BTreeSet<String> = modified
            .into_iter()
            .filter_map(|v| match v.strip_prefix('?') {
                Some(n) => mut_params.contains(n).then(|| n.to_string()),
                None => Some(v),
            })
            .collect();
        // The values the loop havocs are valid on entry, and assumed valid
        // at the head (ADR-0060 §2).
        let valid_vars = self.loop_valid_vars(&modified);
        for (v, ty) in &valid_vars {
            let cur = self.vars[v].clone();
            self.oblige_valid(span, Boundary::LoopEntry(v), &cur, ty);
        }
        for v in &self.in_binding_order(&modified) {
            let Some(cur) = self.vars.get(v).cloned() else {
                continue;
            };
            let fresh = match cur {
                Val::S(_) => {
                    let ty = self.local_ty(v);
                    self.fresh_val(v, &ty)
                }
                Val::A { len, .. } => {
                    let ty = self.local_ty(v);
                    let e = elem_ty(&ty);
                    Val::A {
                        elems: self.fresh_elems(v, &e, false),
                        len: self.loop_len(v, len, &e),
                    }
                }
                Val::Struct(_) => {
                    let ty = self.local_ty(v);
                    self.fresh_val(v, &ty)
                }
                // The elements may change; the length only of a `Vec`.
                Val::Arr { len, .. } => {
                    let e = elem_ty(&self.local_ty(v));
                    Val::Arr {
                        elem: Box::new(self.fresh_struct_elems(v, &e)),
                        len: self.loop_len(v, len, &e),
                    }
                }
                Val::Unit => Val::Unit,
            };
            self.bind_var(v.clone(), fresh);
        }
        for (v, ty) in &valid_vars {
            let cur = self.vars[v].clone();
            self.assume_valid(&cur, ty);
        }
        // Earlier facts mention only earlier constants, so they stay valid.
        if let Some(st) = &step {
            let i = self.vars[&st.var].s();
            self.pc.push(for_bounds(st, &i));
        }
        for inv in invariants {
            let (env, old) = self.cur_env();
            let g = self.spec(inv, &env, &old).s();
            self.pc.push(g);
        }
        let c = match (cond, &step) {
            (Some(cond), _) => self.eval(cond).s(),
            (None, Some(st)) => {
                let op = if st.inclusive { BinOp::Le } else { BinOp::Lt };
                ord_term(op, &st.ty, &self.vars[&st.var].s(), &st.hi)
            }
            (None, None) => "true".to_string(),
        };
        let after_cond_vars = self.vars.clone();
        let n = self.pc.len();
        // One arbitrary iteration.
        self.pc.push(c.clone());
        let measure = match &step {
            Some(st) => Some(format!("(- {} {})", st.hi, self.vars[&st.var].s())),
            None => decreases.map(|d| {
                let (env, old) = self.cur_env();
                self.spec(d, &env, &old).s()
            }),
        };
        self.loops.push(VLoop {
            label: label.map(|l| l.name.clone()),
            start: n,
            invariants: invariants.to_vec(),
            decreases: decreases.cloned(),
            measure,
            breaks: Vec::new(),
            step,
            backs: self.backs.len(),
            span,
            valid_vars,
        });
        self.block(body);
        // A body that left (`return`, `break`, `continue`) does not come
        // back to the head from its end.
        if !self.dead {
            self.end_iteration(self.loops.len() - 1);
        }
        self.dead = false;
        let lp = self.loops.pop().expect("pushed");
        // Exit: the head with the condition false, or the state at a
        // `break` (the conditions are exclusive: a `break` runs in an
        // iteration, under the condition).
        self.pc.truncate(n);
        let conds: Vec<String> = lp.breaks.iter().map(|(pc, _, _)| and(pc)).collect();
        let mut alts: Vec<String> = conds.clone();
        if exits {
            alts.insert(0, format!("(not {c})"));
        }
        // A `loop` without a `break` does not finish.
        if alts.is_empty() {
            self.vars = after_cond_vars;
            self.dead = true;
            return Val::Unit;
        }
        self.pc.push(if alts.len() == 1 {
            alts[0].clone()
        } else {
            format!("(or {})", alts.join(" "))
        });
        let mut vars = BTreeMap::new();
        for k in &self.in_binding_order(after_cond_vars.keys()) {
            let v0 = &after_cond_vars[k];
            let mut v = if exits {
                v0.clone()
            } else {
                lp.breaks.last().map_or(v0, |b| &b.1[k]).clone()
            };
            let n_breaks = lp.breaks.len() - usize::from(!exits);
            for i in (0..n_breaks).rev() {
                let b = &lp.breaks[i].1[k];
                if *b != v {
                    let t = self.local_ty(k);
                    v = self.merge(&conds[i], b, &v, &t);
                }
            }
            vars.insert(k.clone(), v);
        }
        self.vars = vars;
        if let Some(cond) = cond {
            self.mark_reach(cond.span, "exit of the loop");
        }
        if let Some(st) = &lp.step {
            self.mark_reach(st.span, "exit of the loop");
        }
        // The value of a `loop`: its `break`s'.
        let Some((_, _, last)) = lp.breaks.last() else {
            return Val::Unit;
        };
        let mut v = last.clone();
        for i in (0..lp.breaks.len() - 1).rev() {
            let b = lp.breaks[i].2.clone();
            v = ite_val(&conds[i], &b, &v);
        }
        v
    }

    /// The state goes to loop `k`'s exit with value `v`; the path ends.
    fn record_break(&mut self, k: usize, v: Val) {
        let pc = self.pc[self.loops[k].start..].to_vec();
        let vars = self.vars.clone();
        self.loops[k].breaks.push((pc, vars, v));
        self.dead = true;
    }

    /// The end of an iteration of loop `k` (its body's end, or a
    /// `continue`): a `for` steps its variable as `if i == hi { break; } i
    /// = i + 1;` (the test only for `lo..=hi`) would, then the path goes
    /// back to the head.
    fn end_iteration(&mut self, k: usize) {
        if let Some(st) = self.loops[k].step.clone() {
            let i = self.vars[&st.var].s();
            if st.inclusive {
                let at_end = format!("(= {i} {})", st.hi);
                self.branch(
                    &at_end,
                    &TypeKind::Unit,
                    |s| {
                        s.record_break(k, Val::Unit);
                        Val::Unit
                    },
                    |_| Val::Unit,
                );
                if self.dead {
                    return;
                }
            }
            let next = format!("(+ {i} 1)");
            if let Some(rg) = range(&st.ty, &next) {
                let msg = format!("`+` may overflow `{}`", crate::check::ty_str(&st.ty));
                self.oblige("E0803", st.span, msg, rg);
            }
            self.bind_var(st.var.clone(), Val::S(next));
        }
        self.back_to_head(k);
    }

    /// The obligations of going back to the head of loop `k` from here (the
    /// end of its body, or a `continue`): its invariants hold, its measure
    /// decreased.
    fn back_to_head(&mut self, k: usize) {
        let span = self.loops[k].span;
        for (v, ty) in self.loops[k].valid_vars.clone() {
            if let Some(cur) = self.vars.get(&v).cloned() {
                self.oblige_valid(span, Boundary::LoopBack(&v), &cur, &ty);
            }
        }
        if let Some(st) = self.loops[k].step.clone() {
            let g = for_bounds(&st, &self.vars[&st.var].s());
            self.oblige("E0807", st.span, "loop invariant may not be preserved", g);
        }
        let invariants = self.loops[k].invariants.clone();
        for inv in &invariants {
            let (env, old) = self.cur_env();
            let g = self.spec(inv, &env, &old).s();
            self.oblige("E0807", inv.span, "loop invariant may not be preserved", g);
        }
        // The measure here: a `for`'s is `hi - i` (ADR-0049 §2).
        let (step, decreases) = (self.loops[k].step.clone(), self.loops[k].decreases.clone());
        let d1 = match (&step, &decreases) {
            (Some(st), _) => Some((st.span, format!("(- {} {})", st.hi, self.vars[&st.var].s()))),
            (None, Some(d)) => {
                let (env, old) = self.cur_env();
                Some((d.span, self.spec(d, &env, &old).s()))
            }
            (None, None) => None,
        };
        if let (Some(d0), Some((span, d1))) = (self.loops[k].measure.clone(), d1) {
            self.oblige(
                "E0808",
                span,
                "`decreases` may not decrease or may be negative",
                format!("(and (<= 0 {d0}) (< {d1} {d0}))"),
            );
        }
    }

    /// The loop a `break`/`continue` leaves: by label, or the innermost.
    fn jump_target(&self, label: &Option<Ident>) -> usize {
        match label {
            Some(l) => self
                .loops
                .iter()
                .rposition(|c| c.label.as_deref() == Some(l.name.as_str()))
                .expect("checked label"),
            None => self.loops.len() - 1,
        }
    }

    /// The length of `v` after a loop that changes it: an array's or a
    /// slice's stays, a `Vec`'s is any value in its range (keeping it made the code after a `push` loop unreachable).
    fn loop_len(&mut self, v: &str, len: String, e: &TypeKind) -> String {
        if !self.is_vec_local(v) {
            return len;
        }
        let l = self.fresh(&format!("{v}.len"), "Int");
        self.pc
            .push(format!("(and (<= 0 {l}) (<= {l} {}))", len_max(e)));
        l
    }

    /// Whether local or parameter `name` is a `Vec` or a `String`, or a reference to one
    /// (the encoder's tables show them as slices; the program text does not).
    fn is_vec_local(&self, name: &str) -> bool {
        fn surface(t: &TypeKind) -> bool {
            match t {
                TypeKind::Ref { inner, .. } => surface(&inner.kind),
                t => growable(t),
            }
        }
        let def = &self.prog.defs[&self.path];
        if let Some(p) = def.f.params.iter().find(|p| p.name.name == name) {
            return surface(&p.ty.kind);
        }
        let mut found = None;
        find_let(&def.f.body, name, &mut found);
        found.is_some_and(|t| surface(&t))
    }

    /// `push`, `pop` and `truncate` on a `Vec` (ADR-0031 §3): the new pair
    /// is written back to the receiver's place; `push` may not pass the
    /// maximum length (a fact, ADR-0124); `pop` is `None` exactly on an empty `Vec`.
    fn vec_change(&mut self, e: &Expr, recv: &Expr, rv: Val, m: &str, args: &[Expr]) -> Val {
        let el = elem_ty(&self.ty(recv));
        let (len, elems) = seq_parts(rv);
        let (result, new_len, new_elems) = match m {
            "push" => {
                let x = self.eval(&args[0]);
                // A `push` that returns left the length within the maximum:
                // the growth ends the program otherwise (ADR-0124).
                self.pc.push(format!("(< {len} {})", len_max(&el)));
                let stored = store_val(&elems, &len, &x);
                (Val::Unit, format!("(+ {len} 1)"), stored)
            }
            "extend_from_slice" => {
                let s = self.eval(&args[0]);
                // An argument that does not finish (`return`) ended the path.
                if !matches!(s, Val::A { .. } | Val::Arr { .. }) {
                    return Val::Unit;
                }
                let (n, src) = seq_parts(s);
                let new_len = format!("(+ {len} {n})");
                self.pc.push(format!("(<= {new_len} {})", len_max(&el)));
                let new = self.appended(m, &el, &elems, &len, n.parse().ok(), &|i| {
                    select_val(&src, i)
                });
                (Val::Unit, new_len, new)
            }
            "extend_from_within" => {
                let ExprKind::Range { lo, hi, .. } = &args[0].kind else {
                    unreachable!("checked: `extend_from_within(lo..hi)`")
                };
                let (lo, hi) = (self.eval(lo).s(), self.eval(hi).s());
                self.oblige(
                    "E0805",
                    e.span,
                    "`extend_from_within` range may be out of bounds",
                    format!("(and (<= {lo} {hi}) (<= {hi} {len}))"),
                );
                let new_len = format!("(+ {len} (- {hi} {lo}))");
                self.pc.push(format!("(<= {new_len} {})", len_max(&el)));
                let new = self.appended(m, &el, &elems, &len, span_of(&lo, &hi), &|i| {
                    select_val(&elems, &format!("(+ {i} {lo})"))
                });
                (Val::Unit, new_len, new)
            }
            "resize" => {
                let n = self.eval(&args[0]).s();
                let x = self.eval(&args[1]);
                self.pc.push(format!("(<= {n} {})", len_max(&el)));
                let new = self.appended(m, &el, &elems, &len, span_of(&len, &n), &|_| x.clone());
                (Val::Unit, n, new)
            }
            "pop" => {
                let empty = format!("(= {len} 0)");
                let last = select_val(&elems, &format!("(- {len} 1)"));
                let opt = self.ty(e);
                let some = self.variant_value(&opt, "Some", &[last]).s();
                let none = self.variant_value(&opt, "None", &[]).s();
                (
                    Val::S(ite(&empty, &none, &some)),
                    ite(&empty, "0", &format!("(- {len} 1)")),
                    elems,
                )
            }
            _ => {
                let n = self.eval(&args[0]).s();
                (Val::Unit, ite(&format!("(< {n} {len})"), &n, &len), elems)
            }
        };
        self.put_seq(recv, new_elems, new_len);
        result
    }

    /// The elements `new_elems` and the length `len` written to the place
    /// `recv` of a `Vec`, an array or a slice.
    fn put_seq(&mut self, recv: &Expr, new_elems: Val, len: String) {
        let new = match new_elems {
            Val::S(elems) => Val::A { elems, len },
            elem => Val::Arr {
                elem: Box::new(elem),
                len,
            },
        };
        let mut steps = Vec::new();
        let root = self.place(recv, &mut steps, false);
        let cur = self.vars[&root].clone();
        let nv = self.set_at(cur, &steps, new);
        self.bind_var(root, nv);
    }

    /// The elements `old` with `item(0)`, `item(1)`, .. from index `at` on
    /// (ADR-0199): stores when their number `n` is a small constant, else a
    /// fresh array per leaf and one quantified fact, as for `copy_within`.
    fn appended(
        &mut self,
        m: &str,
        el: &TypeKind,
        old: &Val,
        at: &str,
        n: Option<u64>,
        item: &dyn Fn(&str) -> Val,
    ) -> Val {
        if let Some(n) = n.filter(|n| *n <= COPY_UNROLL) {
            return (0..n).fold(old.clone(), |cur, k| {
                store_val(&cur, &format!("(+ {at} {k})"), &item(&k.to_string()))
            });
        }
        let new = self.fresh_like(m, el, old);
        let (mut olds, mut items) = (Vec::new(), Vec::new());
        let read = select_val(&new, "k");
        leaf_pairs(&read, &select_val(old, "k"), &mut olds);
        leaf_pairs(&read, &item(&format!("(- k {at})")), &mut items);
        for ((r, o), (_, x)) in olds.into_iter().zip(items) {
            self.pc.push(format!(
                "(forall ((k Int)) (! (= {r} (ite (< k {at}) {o} {x})) :pattern ({r})))"
            ));
        }
        new
    }

    /// Fresh element arrays of the shape of `old`, elements of type `el`.
    fn fresh_like(&mut self, base: &str, el: &TypeKind, old: &Val) -> Val {
        match old {
            Val::S(_) => Val::S(self.fresh(base, &format!("(Array Int {})", sort_of(el)))),
            _ => self.fresh_struct_elems(base, el),
        }
    }

    /// `a.copy_within(lo..hi, dest)` (ADR-0083): the source range and the
    /// destination range lie in the array (E0805), and the new elements are
    /// fresh arrays equal to the old ones shifted on `[dest, dest + hi - lo)`
    /// and the old ones elsewhere (one quantified fact per leaf array,
    /// triggered by a read of the new array). The length stays.
    fn copy_within(&mut self, e: &Expr, recv: &Expr, rv: Val, args: &[Expr]) -> Val {
        let ExprKind::Range { lo, hi, .. } = &args[0].kind else {
            unreachable!("checked: `copy_within(lo..hi, dest)`")
        };
        let (lo, hi) = (self.eval(lo).s(), self.eval(hi).s());
        let dest = self.eval(&args[1]).s();
        let el = elem_ty(&self.ty(recv));
        let (len, old) = seq_parts(rv);
        self.oblige(
            "E0805",
            e.span,
            "`copy_within` source range may be out of bounds",
            format!("(and (<= {lo} {hi}) (<= {hi} {len}))"),
        );
        self.oblige(
            "E0805",
            e.span,
            "`copy_within` destination may be out of bounds",
            format!("(<= (+ {dest} (- {hi} {lo})) {len})"),
        );
        // Constant bounds (a short copy): stores of the old values, which a
        // model of the query can satisfy without instantiating anything
        // (the reachability checks decide them). Otherwise a fresh
        // array per leaf and one quantified fact.
        let constant = match (lo.parse::<u64>(), hi.parse::<u64>(), dest.parse::<u64>()) {
            (Ok(l), Ok(h), Ok(d)) if l <= h && h - l <= COPY_UNROLL => Some((l, h, d)),
            _ => None,
        };
        let new = if let Some((l, h, d)) = constant {
            let mut cur = old.clone();
            for k in 0..h - l {
                let x = select_val(&old, &(l + k).to_string());
                cur = store_val(&cur, &(d + k).to_string(), &x);
            }
            cur
        } else {
            let new = self.fresh_like("copy_within", &el, &old);
            let mut pairs = Vec::new();
            leaf_pairs(&new, &old, &mut pairs);
            let inside = format!("(and (<= {dest} k) (< k (+ {dest} (- {hi} {lo}))))");
            for (n, o) in pairs {
                self.pc.push(format!(
                    "(forall ((k Int)) (! (= (select {n} k) (ite {inside} (select {o} (+ (- k {dest}) {lo})) (select {o} k))) :pattern ((select {n} k))))"
                ));
            }
            new
        };
        self.put_seq(recv, new, len);
        Val::Unit
    }

    /// `std::mem::replace(&mut p, v)`: the old value of `p`, which now
    /// holds `v`; `std::mem::swap(&mut a, &mut b)` exchanges the values of
    /// two places of different variables (ADR-0047 §2).
    fn mem_call(&mut self, op: &str, args: &[Expr]) -> Val {
        let inner = |a: &Expr| match &a.kind {
            ExprKind::Ref { expr, .. } => (**expr).clone(),
            _ => a.clone(),
        };
        let (p0, p1) = (inner(&args[0]), inner(&args[1]));
        let old = self.eval(&p0);
        let new = self.eval(if op == "replace" { &args[1] } else { &p1 });
        let mut steps = Vec::new();
        let root = self.place(&p0, &mut steps, true);
        let cur = self.vars[&root].clone();
        let nv = self.set_at(cur, &steps, new);
        self.bind_var(root, nv);
        if op == "replace" {
            return old;
        }
        let mut steps = Vec::new();
        let root = self.place(&p1, &mut steps, true);
        let cur = self.vars[&root].clone();
        let nv = self.set_at(cur, &steps, old);
        self.bind_var(root, nv);
        Val::Unit
    }

    /// `Vec::new()` / `Vec::with_capacity(n)`: length 0, elements unknown;
    /// a capacity above the maximum length is E0816 (Rust panics).
    fn vec_new(&mut self, e: &Expr, path: &[Ident], args: &[Expr]) -> Val {
        let el = elem_ty(&self.ty(e));
        if path[1].name == "with_capacity" {
            let n = self.eval(&args[0]).s();
            self.oblige(
                "E0816",
                e.span,
                "the capacity may exceed the maximum length of a `Vec`",
                format!("(<= {n} {})", len_max(&el)),
            );
        }
        if agg_elem(&el, self.prog.t) {
            Val::Arr {
                elem: Box::new(self.fresh_struct_elems("vec", &el)),
                len: "0".into(),
            }
        } else {
            Val::A {
                elems: self.fresh_elems("vec", &el, false),
                len: "0".into(),
            }
        }
    }

    /// Whether a checked call builds a variant: `Some(x)`, `Ok(x)`, `Err(e)`
    /// or `E::V(..)` (a path that names no function).
    fn is_variant(&self, path: &[Ident]) -> bool {
        if path.len() == 1 {
            return matches!(path[0].name.as_str(), "Some" | "Ok" | "Err")
                && !self
                    .prog
                    .t
                    .fns
                    .contains_key(&format!("{}::{}", self.spec_mod, path[0].name));
        }
        !self
            .prog
            .t
            .fns
            .contains_key(&self.resolve(path, &self.spec_mod.clone()))
    }

    /// Variant `v` of enum `t` holding `payload`.
    fn variant_value(&self, t: &TypeKind, v: &str, payload: &[Val]) -> Val {
        let mut leaves = Vec::new();
        for p in payload {
            flatten(p, &mut leaves);
        }
        let c = ctor(t, v);
        Val::S(if leaves.is_empty() {
            c
        } else {
            format!("({c} {})", leaves.join(" "))
        })
    }

    /// The payload of `sv`, read as variant `v` of enum `t`: one value per
    /// position, and the range facts of its leaves (true when `sv` is a `v`,
    /// ADR-0027 §5).
    fn payload(&self, t: &TypeKind, v: &str, sv: &str) -> (Vec<Val>, Vec<String>) {
        let vs = variants(t, self.prog.t).expect("match on an enum");
        let ps = &vs.iter().find(|(n, _)| n == v).expect("checked variant").1;
        let mut vals = Vec::new();
        let mut facts = Vec::new();
        for (k, pt) in ps.iter().enumerate() {
            let ls = payload_leaves(t, v, k, pt, self.prog.t);
            let terms: Vec<String> = ls
                .iter()
                .map(|(n, _)| format!("({} {sv})", sym(n)))
                .collect();
            for ((_, leaf), x) in ls.iter().zip(&terms) {
                facts.extend(leaf.fact(x));
            }
            vals.push(build(pt, self.prog.t, &mut terms.into_iter()));
        }
        (vals, facts)
    }

    /// The ranges of the payloads inside the payloads of `sv`, which `fresh_val`
    /// leaves out (it states one level): `Err(E::Bad(b))` with `b` a `u8`.
    fn inner_ranges(&mut self, t: &TypeKind, sv: &Val) {
        let Val::S(c) = sv else { return };
        for (v, ps) in enum_variants(t, self.prog.t).unwrap_or_default() {
            for (x, pt) in self.payload(t, &v, c).0.iter().zip(&ps) {
                let (Val::S(x), Some(ws)) = (x, enum_variants(pt, self.prog.t)) else {
                    continue;
                };
                for (w, _) in ws {
                    let facts = and(&self.payload(pt, &w, x).1);
                    let (a, b) = (ctor(t, &v), ctor(pt, &w));
                    self.pc.push(format!(
                        "(=> (and ((_ is {a}) {c}) ((_ is {b}) {x})) {facts})"
                    ));
                }
            }
        }
    }

    /// Rust `==` on values `a`, `b` of type `t`: SMT
    /// equality for scalars and enums without arrays; field by field for
    /// structs; equal lengths and elements below the length for arrays;
    /// for an enum with an array in a payload, the same variant with equal
    /// payloads (the SMT equality of its datatype would compare the array
    /// elements past the length).
    fn ext_eq(&mut self, a: &Val, b: &Val, t: &TypeKind) -> String {
        let tb = self.prog.t;
        if let TypeKind::Ref { inner, .. } = t
            && !is_array(t)
        {
            return self.ext_eq(a, b, &inner.kind.clone());
        }
        if let Some(fs) = flat_fields(t, tb) {
            let fs = fs.to_vec();
            let (Val::Struct(xs), Val::Struct(ys)) = (a, b) else {
                panic!("struct values expected")
            };
            let parts: Vec<String> = fs
                .iter()
                .zip(xs.iter().zip(ys))
                .map(|((_, ft), (x, y))| self.ext_eq(x, y, ft))
                .collect();
            return and(&parts);
        }
        // A recursive type is left to the SMT equality: no specification
        // compares one (the checker refuses it), and W0918 may then call two equal
        // results different, never two different ones equal.
        if let Some(vs) = variants(t, tb)
            && has_array(t, tb)
            && !holds_itself(t, tb)
        {
            let (sa, sb) = (a.s(), b.s());
            let mut alts = Vec::new();
            for (v, ps) in &vs {
                let c = ctor(t, v);
                let (pa, _) = self.payload(t, v, &sa);
                let (pb, _) = self.payload(t, v, &sb);
                let mut parts = vec![format!("((_ is {c}) {sa})"), format!("((_ is {c}) {sb})")];
                for ((x, y), pt) in pa.iter().zip(&pb).zip(ps) {
                    parts.push(self.ext_eq(x, y, pt));
                }
                alts.push(and(&parts));
            }
            return format!("(or {})", alts.join(" "));
        }
        if is_array(t) {
            let e = elem_ty(t);
            // A fixed length up to UNROLL_EQ: element by element, without a
            // quantifier (the solver decides it, and a counterexample shows it).
            let fixed = match value_ty(t) {
                TypeKind::Array(_, n) => usize::try_from(*n).ok(),
                _ => None,
            };
            if let Some(n) = fixed.filter(|n| *n <= UNROLL_EQ) {
                let mut parts = Vec::new();
                for k in 0..n {
                    let (x, y) = match (a, b) {
                        (Val::A { elems: e1, .. }, Val::A { elems: e2, .. }) => (
                            Val::S(format!("(select {e1} {k})")),
                            Val::S(format!("(select {e2} {k})")),
                        ),
                        (Val::Arr { elem: e1, .. }, Val::Arr { elem: e2, .. }) => (
                            select_val(e1, &k.to_string()),
                            select_val(e2, &k.to_string()),
                        ),
                        _ => panic!("array values expected"),
                    };
                    parts.push(self.ext_eq(&x, &y, &e));
                }
                // Both lengths are the type's `n`.
                return and(&parts);
            }
            let k = sym(&format!("eq!{}", self.bound));
            self.bound += 1;
            let (len_a, len_b, body, pat) = match (a, b) {
                (Val::A { elems: e1, len: l1 }, Val::A { elems: e2, len: l2 }) => {
                    let x = Val::S(format!("(select {e1} {k})"));
                    let y = Val::S(format!("(select {e2} {k})"));
                    let body = self.ext_eq(&x, &y, &e);
                    (l1, l2, body, format!("({}) :pattern ({})", x.s(), y.s()))
                }
                (Val::Arr { elem: e1, len: l1 }, Val::Arr { elem: e2, len: l2 }) => {
                    let x = select_val(e1, &k);
                    let y = select_val(e2, &k);
                    let body = self.ext_eq(&x, &y, &e);
                    let (mut ts, mut us) = (Vec::new(), Vec::new());
                    flatten_elem(&x, &mut ts);
                    flatten_elem(&y, &mut us);
                    let pat = format!("({}) :pattern ({})", ts[0], us[0]);
                    (l1, l2, body, pat)
                }
                _ => panic!("array values expected"),
            };
            return format!(
                "(and (= {len_a} {len_b}) (forall (({k} Int)) (! (=> (and (<= 0 {k}) (< {k} {len_a})) {body}) :pattern {pat})))"
            );
        }
        if *t == TypeKind::Unit {
            return "true".into();
        }
        format!("(= {} {})", a.s(), b.s())
    }

    /// Arms `i..` of an executable `match` on `sv`: each arm runs under its
    /// tester (the last one under the others' negations: arms are
    /// exhaustive), with its bindings and, for a value of code (`coded`),
    /// their range facts.
    #[allow(clippy::too_many_arguments)]
    fn match_arms(
        &mut self,
        sv: &str,
        st: &TypeKind,
        arms: &[Arm],
        i: usize,
        t: &TypeKind,
        back: Option<&Expr>,
        known: (bool, bool),
    ) -> Val {
        let arm = &arms[i];
        let v = arm.pat.path.last().unwrap().name.clone();
        let run = |s: &mut Self| {
            let (vals, facts) = s.payload(st, &v, sv);
            if known.0 || known.1 {
                s.pc.extend(facts);
            }
            for (b, val) in arm.pat.binds.iter().zip(&vals) {
                if let Some(id) = b {
                    s.coded.remove(&id.name);
                    s.typed.remove(&id.name);
                    if known.0 {
                        s.coded.insert(id.name.clone());
                    } else if known.1 {
                        s.typed.insert(id.name.clone());
                    }
                    s.bind_var(id.name.clone(), val.clone());
                }
            }
            let Some(place) = back else {
                return s.eval(&arm.body);
            };
            let n = s.backs.len();
            let binds = arm.pat.binds.clone();
            s.backs
                .push((place.clone(), st.clone(), v.clone(), binds, vals));
            let r = s.eval(&arm.body);
            if !s.dead {
                s.write_backs(n);
            }
            s.backs.truncate(n);
            r
        };
        if i + 1 == arms.len() {
            return run(self);
        }
        let c = format!("((_ is {}) {sv})", ctor(st, &v));
        self.branch(&c, t, run, |s| {
            s.match_arms(sv, st, arms, i + 1, t, back, known)
        })
    }

    /// Writes the bindings of the `&mut` match arms entered since `from`
    /// to the places matched, innermost first (ADR-0055): at the end of an
    /// arm, and wherever the path leaves one (`return`, `?`, `break`,
    /// `continue`).
    fn write_backs(&mut self, from: usize) {
        let backs = self.backs[from..].to_vec();
        for (place, st, v, binds, vals) in backs.into_iter().rev() {
            let now: Vec<Val> = binds
                .iter()
                .zip(vals)
                .map(|(b, val)| match b {
                    Some(id) => self.vars[&id.name].clone(),
                    None => val,
                })
                .collect();
            let new = self.variant_value(&st, &v, &now);
            let mut steps = Vec::new();
            let root = self.place(&place, &mut steps, false);
            let cur = self.vars[&root].clone();
            let nv = self.set_at(cur, &steps, new);
            self.bind_var(root, nv);
        }
    }

    /// A `match` in a specification: an `ite` over the testers.
    fn spec_match(
        &mut self,
        scrut: &Expr,
        arms: &[Arm],
        env: &BTreeMap<String, Val>,
        old: &BTreeMap<String, Val>,
    ) -> Val {
        let sv = self.spec(scrut, env, old).s();
        let st = self.ty(scrut);
        let mut parts = Vec::new();
        for arm in arms {
            let v = arm.pat.path.last().unwrap().name.clone();
            let c = format!("((_ is {}) {sv})", ctor(&st, &v));
            let (vals, _) = self.payload(&st, &v, &sv);
            let mut env2 = env.clone();
            for (b, val) in arm.pat.binds.iter().zip(vals) {
                if let Some(id) = b {
                    env2.insert(id.name.clone(), val);
                }
            }
            self.spec_pc.push(c.clone());
            let x = self.spec(&arm.body, &env2, old);
            self.spec_pc.pop();
            parts.push((c, x));
        }
        let (_, mut out) = parts.pop().expect("a match has arms");
        while let Some((c, x)) = parts.pop() {
            out = ite_val(&c, &x, &out);
        }
        out
    }

    /// The variable a place expression writes, and the steps from it to the
    /// place: fields, `*p` (the reference is its value) and array elements,
    /// whose index is checked against the length when `check` is set.
    fn place(&mut self, e: &Expr, steps: &mut Vec<Step>, check: bool) -> String {
        match &e.kind {
            ExprKind::Var(id) => id.name.clone(),
            ExprKind::Deref(x) | ExprKind::Ref { expr: x, .. } => self.place(x, steps, check),
            ExprKind::Method { recv, .. } => self.place(recv, steps, check),
            ExprKind::Field { base, name } => {
                let root = self.place(base, steps, check);
                let bt = self.place_ty(base);
                let k = field_index(&bt, self.prog.t, &name.name);
                steps.push(if dt_struct(&bt, self.prog.t) {
                    Step::DtField(k, value_ty(&bt).clone())
                } else {
                    Step::Field(k)
                });
                root
            }
            ExprKind::Index { base, index } => {
                let root = self.place(base, steps, check);
                let (Val::A { len, .. } | Val::Arr { len, .. }) = self.eval(base) else {
                    panic!("index of non-array")
                };
                let i = self.eval(index).s();
                if check {
                    self.oblige(
                        "E0805",
                        e.span,
                        "index may be out of bounds",
                        format!("(and (<= 0 {i}) (< {i} {len}))"),
                    );
                }
                steps.push(Step::Index(i));
                root
            }
            _ => panic!("not a place"),
        }
    }

    /// The ranges of the integers and lengths that `v` of the type `t` holds.
    fn leaf_facts(&self, t: &TypeKind, v: &Val) -> Vec<String> {
        let (mut ls, mut terms) = (Vec::new(), Vec::new());
        leaves(t, self.prog.t, "", &mut ls);
        flatten(v, &mut terms);
        (ls.iter().zip(&terms))
            .filter_map(|((_, l), x)| l.fact(x))
            .collect()
    }

    /// Whether `e` is a value of code or a lemma's parameter, or a part of
    /// one: an integer in it is in its type, as it is where code reads it.
    fn typed_place(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Var(id) => self.coded.contains(&id.name) || self.typed.contains(&id.name),
            ExprKind::Ref { expr: x, .. }
            | ExprKind::Deref(x)
            | ExprKind::Old(x)
            | ExprKind::Field { base: x, .. } => self.typed_place(x),
            // A subslice computes its length: that is asked.
            ExprKind::Index { base: x, index } => {
                !matches!(index.kind, ExprKind::Range { .. }) && self.typed_place(x)
            }
            ExprKind::Method { recv, name, .. } => {
                name.name == "as_slice" && self.typed_place(recv)
            }
            _ => false,
        }
    }

    /// The type of a place expression (the checker does not record them).
    fn place_ty(&self, e: &Expr) -> TypeKind {
        match &e.kind {
            ExprKind::Var(id) => self.local_ty(&id.name),
            ExprKind::Deref(x) | ExprKind::Ref { expr: x, .. } => match self.place_ty(x) {
                TypeKind::Ref { inner, .. } => inner.kind,
                t => t,
            },
            ExprKind::Field { base, name } => {
                let bt = self.place_ty(base);
                let fs = struct_fields(&bt, self.prog.t).expect("field of non-struct");
                fs[field_index(&bt, self.prog.t, &name.name)].1.clone()
            }
            ExprKind::Index { base, .. } => elem_ty(&self.place_ty(base)),
            _ => self.ty(e),
        }
    }

    fn local_ty(&self, name: &str) -> TypeKind {
        let base = self
            .prog
            .t
            .insts
            .get(&self.path)
            .map_or(&self.path, |(b, _)| b);
        if let Some(t) = self.prog.t.locals.get(base).and_then(|m| m.get(name)) {
            return crate::check::subst(t, &self.tsub);
        }
        let def = &self.prog.defs[&self.path];
        if let Some(p) = def.f.params.iter().find(|p| p.name.name == name) {
            return p.ty.kind.clone();
        }
        let mut found = None;
        find_let(&def.f.body, name, &mut found);
        found.unwrap_or(TypeKind::Error)
    }

    /// Translates a specification written in another unit.
    fn in_unit<T>(&mut self, unit: &str, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.spec_mod, unit.to_string());
        let r = f(self);
        self.spec_mod = saved;
        r
    }

    /// Translates a specification of another definition: its unit, and its
    /// type parameters substituted by `tsub`.
    fn in_def<T>(
        &mut self,
        unit: &str,
        tsub: BTreeMap<String, TypeKind>,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let saved = std::mem::replace(&mut self.tsub, tsub);
        let r = self.in_unit(unit, f);
        self.tsub = saved;
        r
    }

    /// The refinement obligations of trait impl function `f` (ADR-0046
    /// §4, E0817), on its entry values: the trait method `decl`'s
    /// `requires` imply each of `f`'s, and the trait's `requires` with
    /// `f`'s `ensures` imply each of the trait's `ensures` (on a new
    /// result and new values behind `&mut` parameters). Parameters match
    /// by position; `tsub` states the trait's contract for `f`. Nothing
    /// is assumed afterwards. `at` says where the obligations stand
    /// (`RefineAt`).
    fn refines(&mut self, f: &FnDef, decl: &str, tsub: BTreeMap<String, TypeKind>, at: RefineAt) {
        let Some(td) = self.prog.defs.get(decl) else {
            return;
        };
        let (tf, tunit) = (td.f, td.mod_path.clone());
        if tf.requires.is_empty() && tf.ensures.is_empty() && f.requires.is_empty() {
            return;
        }
        let saved = self.pc.clone();
        let (env, old) = self.cur_env();
        let by_trait = |m: &BTreeMap<String, Val>| -> BTreeMap<String, Val> {
            tf.params
                .iter()
                .zip(&f.params)
                .filter_map(|(tp, ip)| {
                    m.get(&ip.name.name)
                        .map(|v| (tp.name.name.clone(), v.clone()))
                })
                .collect()
        };
        let (tenv, told) = (by_trait(&env), by_trait(&old));
        let treq: Vec<String> = tf
            .requires
            .iter()
            .map(|r| self.in_def(&tunit, tsub.clone(), |s| s.spec(r, &tenv, &told).s()))
            .collect();
        let pre = and(&treq);
        for r in &f.requires {
            let g = self.spec(r, &env, &old).s();
            self.oblige(
                "E0817",
                r.span,
                format!(
                    "precondition `{}` is not implied by the preconditions of `{decl}`",
                    pred_name(r)
                ),
                format!("(=> {pre} {g})"),
            );
            self.pc = saved.clone();
        }
        if !tf.ensures.is_empty() {
            // The state after the call: a new result, new values behind
            // `&mut` parameters (their entry values are `old`).
            let mut post = env.clone();
            for p in &f.params {
                if let TypeKind::Ref { mutable: true, .. } = p.ty.kind {
                    let ty = self.local_ty(&p.name.name);
                    let v = self.fresh_val(&format!("{}.post", p.name.name), &ty);
                    post.insert(p.name.name.clone(), v);
                }
            }
            let ret = self.prog.t.fns[&self.path].ret.clone();
            let ret = crate::check::subst(&ret, &self.tsub);
            let result = self.fresh_val("result.post", &ret);
            let mut ipost = post.clone();
            if let Some(n) = &f.ret.name {
                ipost.insert(n.name.clone(), result.clone());
            }
            // The domain the `ensures` are compared on: `decl`'s
            // `requires`, or `f`'s own (the backward direction of a version
            // comparison, `RefineJob::own_domain`).
            let mut assumed = match at {
                RefineAt::Version { own_domain: true } => f
                    .requires
                    .iter()
                    .map(|r| self.spec(r, &env, &old).s())
                    .collect(),
                _ => treq.clone(),
            };
            for en in &f.ensures {
                assumed.push(self.spec(en, &ipost, &old).s());
            }
            let mut tpost = by_trait(&post);
            if let Some(n) = &tf.ret.name {
                tpost.insert(n.name.clone(), result.clone());
            }
            let hyp = and(&assumed);
            // With the range facts of the new values.
            let base = self.pc.clone();
            for en in &tf.ensures {
                let g = self.in_def(&tunit, tsub.clone(), |s| s.spec(en, &tpost, &told).s());
                // A version comparison tells the clauses apart by their
                // spans and shows the result in a counterexample.
                let span = match at {
                    RefineAt::Trait => f.name.span,
                    RefineAt::Version { .. } => en.span,
                };
                let n = self.obls.len();
                self.oblige(
                    "E0817",
                    span,
                    format!("postcondition `{}` of `{decl}` may not hold", pred_name(en)),
                    format!("(=> {hyp} {g})"),
                );
                // The result, or for a `()` function the new value behind
                // its first `&mut` parameter.
                if let RefineAt::Version { .. } = at
                    && self.obls.len() > n
                {
                    let after = f.params.iter().find(|p| {
                        ret == TypeKind::Unit
                            && matches!(p.ty.kind, TypeKind::Ref { mutable: true, .. })
                    });
                    self.obls[n].shown = match after {
                        Some(p) => Some((
                            format!("{} after", p.name.name),
                            post[&p.name.name].clone(),
                            self.local_ty(&p.name.name),
                        )),
                        None => {
                            let name = f.ret.name.as_ref().map_or("result", |r| r.name.as_str());
                            Some((name.to_string(), result.clone(), ret.clone()))
                        }
                    };
                }
                self.pc = base.clone();
            }
        }
        self.pc = saved;
    }

    fn call(&mut self, path: &[Ident], args: &[Expr], span: Span) -> Val {
        let mut target = self.resolve(path, &self.mod_path.clone());
        // A generic callee's contract under the call's type arguments; a
        // trait method's is its impl's when `Self` is known.
        let mut csub = self.call_subst(&target, span);
        if let Some(sig) = self.prog.t.fns.get(&target)
            && sig.trait_of.is_some()
        {
            let targs: Vec<TypeKind> = sig.generics.iter().map(|g| csub[&g.name].clone()).collect();
            let (t, a) = dispatched(self.prog.t, target, targs);
            csub = self.prog.t.fns[&t]
                .generics
                .iter()
                .map(|g| g.name.clone())
                .zip(a)
                .collect();
            target = t;
        }
        let mut argv = Vec::new();
        for a in args {
            // A lemma's arguments are specifications (ADR-0062 §2).
            let v = if self.ghost {
                let (env, old) = self.cur_env();
                self.spec(a, &env, &old)
            } else {
                self.eval(a)
            };
            argv.push(v);
        }
        let Some(def) = self.prog.defs.get(&target) else {
            // The built-in functions have no contract but `print_f64`'s
            // precision bound (Rust panics above it); anything else
            // unresolved would drop a callee's effects.
            assert!(
                matches!(
                    target.as_str(),
                    "print_i64"
                        | "print_u64"
                        | "print_bytes"
                        | "print_str"
                        | "print_f64"
                        | "eprint_str"
                        | "std::process::exit"
                        | "std::env::args"
                        | "std::io::read_line"
                        | "std::io::read_to_end"
                        | "std::io::read"
                        | "std::io::flush"
                        | "std::fs::read"
                        | "std::fs::read_to_string"
                        | "std::fs::write"
                        | "std::fs::rename"
                        | "std::fs::remove_file"
                        | "std::fs::remove_dir"
                        | "std::fs::create_dir_all"
                        | "std::fs::read_dir"
                        | "std::fs::metadata"
                        | "std::fs::symlink_metadata"
                        | "std::fs::write_new"
                        | "std::env::var"
                        | "std::time::monotonic_ms"
                        | "std::process::run"
                        | "std::process::spawn"
                        | "std::process::Child::write_all"
                        | "std::process::Child::read_line"
                        | "std::process::Child::id"
                        | "std::process::Child::wait"
                ),
                "unresolved call in {}",
                self.path
            );
            // The process ends here (ADR-0091): nothing after it runs and
            // the postconditions are not owed on this path, as after a
            // `return` they would be.
            if target == "std::process::exit" && !self.ghost {
                self.dead = true;
            }
            // A value from outside (ADR-0091 §3): only its type's facts.
            if matches!(
                target.as_str(),
                "std::env::args" | "std::env::var" | "std::time::monotonic_ms"
            ) {
                let t = self.prog.t.fns[&target].ret.clone();
                let v = self.fresh_val(&format!("{target}.result"), &t);
                self.assume_valid(&v, &t);
                return v;
            }
            // Input and output (ADR-0091 §3): a buffer changes to a value
            // of its type (any length, valid as the callee would leave it),
            // as after a call with a `&mut` argument, and the result is any
            // value of its type.
            if target.starts_with("std::io::")
                || target.starts_with("std::fs::")
                || target.starts_with("std::process::")
            {
                let ptys = self.prog.t.fns[&target].params.clone();
                for (i, pt) in ptys.iter().enumerate() {
                    if let TypeKind::Ref { mutable: true, .. } = pt
                        && root_var(&args[i]).is_some()
                    {
                        let mut steps = Vec::new();
                        let root = self.place(&args[i], &mut steps, false);
                        let nv = self.fresh_val(&root, pt);
                        self.assume_valid(&nv, pt);
                        // `read_line` appends text (ADR-0091 §1).
                        if self.text_at(&target, Some(i)) {
                            self.assume_text(&nv);
                        }
                        let cur = self.vars[&root].clone();
                        let whole = self.set_at(cur, &steps, nv);
                        self.bind_var(root, whole);
                    }
                }
                let rt = self.prog.t.fns[&target].ret.clone();
                let r = self.fresh_val(&format!("{target}.result"), &rt);
                self.assume_valid(&r, &rt);
                return r;
            }
            if target == "print_f64" && !self.ghost {
                let d = argv[1].s();
                self.oblige(
                    "E0801",
                    span,
                    "`print_f64` may get more than 65535 decimals (Rust panics)",
                    format!("(<= {d} 65535)"),
                );
            }
            return Val::Unit;
        };
        let f = def.f;
        let pre_env = bind_params(f, &argv);
        let unit = def.mod_path.clone();
        let param_tys: Vec<TypeKind> = self.prog.t.fns[&target]
            .params
            .iter()
            .map(|t| crate::check::subst(t, &csub))
            .collect();
        // Every argument leaves the caller's hands valid (ADR-0060 §2).
        for ((v, t), a) in argv.iter().zip(&param_tys).zip(args) {
            self.oblige_valid(a.span, Boundary::Arg(a, &target), v, t);
        }
        // The lemma is proved for values of its parameter types; ghost
        // arithmetic is mathematical, so an argument may lie outside
        // (E0819, ADR-0062 §2).
        if f.kind == FnKind::Proof {
            let tys: Vec<TypeKind> = self.prog.t.fns[&target]
                .params
                .iter()
                .map(|t| crate::check::subst(t, &csub))
                .collect();
            // One obligation per argument: the facts of a struct's leaves
            // are asked together (each alone sent the whole context again,
            // nine times for a struct of nine integers).
            for ((v, t), a) in argv.iter().zip(&tys).zip(args) {
                // What a typed value holds is in its own type.
                let own = self.typed_place(a)
                    && (coded_place(a, &self.coded) || !has_index(a) || !open_enum(t, self.prog.t))
                    && {
                        let at = self.place_ty(a);
                        match is_array(t) {
                            true => elem_ty(&at) == elem_ty(t),
                            false => value_ty(&at) == value_ty(t),
                        }
                    };
                let mut goals: Vec<String> = Vec::new();
                for g in self.type_facts(v, t, !own) {
                    if !self.pc.contains(&g) && !goals.contains(&g) {
                        goals.push(g);
                    }
                }
                if own {
                    self.pc.extend(goals);
                    continue;
                }
                if goals.is_empty() {
                    continue;
                }
                self.oblige(
                    "E0819",
                    a.span,
                    format!(
                        "argument `{}` of `{target}` may be outside `{}`",
                        crate::fmt::expr_text(a),
                        crate::check::ty_str(t)
                    ),
                    and(&goals),
                );
                // Each fact by itself too: a later call with the same
                // argument finds it.
                if goals.len() > 1 && self.term_check.is_none() {
                    self.pc.extend(goals);
                }
            }
        }
        for r in &f.requires {
            let g = self.in_def(&unit, csub.clone(), |s| {
                s.spec(r, &pre_env, &BTreeMap::new()).s()
            });
            self.oblige(
                "E0801",
                span,
                format!("precondition `{}` of `{target}` may not hold", pred_name(r)),
                g,
            );
        }
        if let (Some(cc), Some(d)) = (self.prog.t.recursive.get(&target), &f.decreases)
            && self.prog.t.recursive.get(&self.path) == Some(cc)
            && let Some(m0) = self.entry_measure.clone()
        {
            let m1 = self.in_def(&unit, csub.clone(), |s| {
                s.measure(d, &pre_env, &BTreeMap::new())
            });
            self.oblige(
                "E0809",
                span,
                format!("recursive call to `{target}` may not decrease its measure"),
                self.decrease_goal(&m0, &m1),
            );
        }
        // `&mut` arguments: the callee may change the place, the elements
        // of a slice but never its length; a `&mut Vec<T>` also its length,
        // and so a `&mut T` at a `Vec` or `String` (seen here as `&[T]`).
        let mut post_args = argv.clone();
        let mut old_env = BTreeMap::new();
        for (i, p) in f.params.iter().enumerate() {
            if let TypeKind::Ref { mutable: true, .. } = p.ty.kind
                && root_var(&args[i]).is_some()
            {
                let mut steps = Vec::new();
                let root = self.place(&args[i], &mut steps, false);
                let grows = matches!(&p.ty.kind, TypeKind::Ref { inner, .. } if growable(&inner.kind))
                    || matches!(&param_tys[i], TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Ref { .. }));
                let nv = self.behind_mut_after(&root, &argv[i], &param_tys[i], grows);
                old_env.insert(p.name.name.clone(), argv[i].clone());
                // The callee left it valid, if it is proved to.
                if trusts_callee(&target) {
                    self.assume_valid(&nv, &param_tys[i]);
                }
                if self.text_at(&target, Some(i)) {
                    self.assume_text(&nv);
                }
                let cur = self.vars[&root].clone();
                let whole = self.set_at(cur, &steps, nv.clone());
                self.bind_var(root, whole);
                post_args[i] = nv;
            }
        }
        let mut post_env = bind_params(f, &post_args);
        let ret_ty = crate::check::subst(&self.prog.t.fns[&target].ret, &csub);
        let result = self.fresh_val(&format!("{target}.result"), &ret_ty);
        if trusts_callee(&target) {
            self.assume_valid(&result, &ret_ty);
        }
        if self.text_at(&target, None) {
            self.assume_text(&result);
        }
        if let Some(n) = &f.ret.name {
            post_env.insert(n.name.clone(), result.clone());
        }
        // The `ensures` of a callee that is not `proved`, and the validity of
        // what it returns or leaves behind `&mut`, are trusted facts
        // (ADR-0029 §2): assumed only in a pass that trusts.
        if trusts_callee(&target) {
            for en in &f.ensures {
                let g = self.in_def(&unit, csub.clone(), |s| s.spec(en, &post_env, &old_env).s());
                self.pc.push(g);
            }
        }
        // ADR-0177 decision 3: the result is the function's result symbol
        // at these arguments, where a specification the proof sees names it.
        if f.kind == FnKind::Exec && self.names_result(&target) {
            let mut flat = Vec::new();
            for v in &argv {
                flatten(v, &mut flat);
            }
            let named = self.result_app(&target, &flat);
            let (mut a, mut b) = (Vec::new(), Vec::new());
            flatten(&result, &mut a);
            flatten(&named, &mut b);
            for (x, y) in a.iter().zip(&b) {
                self.pc.push(format!("(= {x} {y})"));
            }
        }
        result
    }
}

pub fn default_of(t: &TypeKind) -> &'static str {
    match t {
        TypeKind::Bool => "false",
        TypeKind::F64 => "(_ +zero 11 53)",
        _ => "0",
    }
}

fn bind_params(f: &FnDef, args: &[Val]) -> BTreeMap<String, Val> {
    f.params
        .iter()
        .zip(args)
        .map(|(p, v)| (p.name.name.clone(), v.clone()))
        .collect()
}

/// A contract clause in a message: the predicate's name, or the clause's
/// own text when it is an expression (ADR-0095 A2).
fn pred_name(e: &Expr) -> String {
    match &e.kind {
        // A function value's contract (ADR-0053, `closures::lower`): as it
        // was written, `f.requires(x)`.
        ExprKind::Call { path, args, .. }
            if path.len() >= 2
                && path[path.len() - 2].name.starts_with("__fn$")
                && matches!(path[path.len() - 1].name.as_str(), "pre" | "post")
                && !args.is_empty() =>
        {
            let recv = crate::fmt::expr_text(&args[0]);
            let rest: Vec<String> = args[1..].iter().map(crate::fmt::expr_text).collect();
            let which = if path[path.len() - 1].name == "pre" {
                "requires"
            } else {
                "ensures"
            };
            format!(
                "{}.{which}({})",
                recv.trim_start_matches('&'),
                rest.join(", ")
            )
        }
        ExprKind::Call { path, .. } => path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::"),
        _ => crate::fmt::expr_text(e),
    }
}

fn root_var(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Var(id) => Some(id.name.clone()),
        // `v.as_mut_slice()` / `v.as_slice()` as an argument.
        ExprKind::Method { recv, name, .. }
            if matches!(name.name.as_str(), "as_mut_slice" | "as_slice") =>
        {
            root_var(recv)
        }
        ExprKind::Ref { expr: x, .. }
        | ExprKind::Deref(x)
        | ExprKind::Field { base: x, .. }
        | ExprKind::Index { base: x, .. } => root_var(x),
        _ => None,
    }
}

/// Whether `e` is a variable of `coded` or a field of one.
fn coded_place(e: &Expr, coded: &BTreeSet<String>) -> bool {
    match &e.kind {
        ExprKind::Var(id) => coded.contains(&id.name),
        ExprKind::Ref { expr: x, .. } | ExprKind::Deref(x) | ExprKind::Field { base: x, .. } => {
            coded_place(x, coded)
        }
        _ => false,
    }
}

/// Whether the place `e` is an element, or a part of one.
fn has_index(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Index { .. } => true,
        ExprKind::Ref { expr: x, .. }
        | ExprKind::Deref(x)
        | ExprKind::Old(x)
        | ExprKind::Field { base: x, .. }
        | ExprKind::Method { recv: x, .. } => has_index(x),
        _ => false,
    }
}

/// The declared type of local `name`, wherever its `let` is: names are
/// unique within a function (no shadowing), so the first match is the one.
fn find_let(b: &Block, name: &str, out: &mut Option<TypeKind>) {
    for s in &b.stmts {
        if out.is_some() {
            return;
        }
        match s {
            Stmt::Let {
                name: n, ty, init, ..
            } => {
                if n.name == name {
                    *out = Some(ty.kind.clone());
                    return;
                }
                find_let_expr(init, name, out);
            }
            Stmt::Assign { target, value, .. } => {
                find_let_expr(target, name, out);
                find_let_expr(value, name, out);
            }
            Stmt::While {
                cond,
                invariants,
                decreases,
                body,
                ..
            } => {
                find_let_expr(cond, name, out);
                invariants.iter().for_each(|e| find_let_expr(e, name, out));
                if let Some(d) = decreases {
                    find_let_expr(d, name, out);
                }
                find_let(body, name, out);
            }
            // The variable's type is in the checker's table of locals.
            Stmt::For {
                lo,
                hi,
                invariants,
                body,
                ..
            } => {
                find_let_expr(lo, name, out);
                find_let_expr(hi, name, out);
                invariants.iter().for_each(|e| find_let_expr(e, name, out));
                find_let(body, name, out);
            }
            Stmt::Assert { cond, .. } | Stmt::Assume { cond, .. } => find_let_expr(cond, name, out),
            Stmt::LetFields { init, .. } => find_let_expr(init, name, out),
            Stmt::Expr(e) => find_let_expr(e, name, out),
            Stmt::Proof { body, .. } => find_let(body, name, out),
        }
    }
    if let Some(t) = &b.tail {
        find_let_expr(t, name, out);
    }
}

fn find_let_expr(e: &Expr, name: &str, out: &mut Option<TypeKind>) {
    if out.is_some() {
        return;
    }
    match &e.kind {
        ExprKind::Closure(_) => {}
        ExprKind::If { cond, then, els } => {
            find_let_expr(cond, name, out);
            find_let(then, name, out);
            if let Some(x) = els {
                find_let_expr(x, name, out);
            }
        }
        ExprKind::Block(b) => find_let(b, name, out),
        ExprKind::Call { args, .. } => args.iter().for_each(|a| find_let_expr(a, name, out)),
        ExprKind::Method { recv, args, .. } => {
            find_let_expr(recv, name, out);
            args.iter().for_each(|a| find_let_expr(a, name, out));
        }
        ExprKind::Index { base, index } => {
            find_let_expr(base, name, out);
            find_let_expr(index, name, out);
        }
        ExprKind::Range { lo: l, hi: r, .. } => {
            find_let_expr(l, name, out);
            find_let_expr(r, name, out);
        }
        ExprKind::Binary(_, l, r) => {
            find_let_expr(l, name, out);
            find_let_expr(r, name, out);
        }
        ExprKind::Unary(_, x)
        | ExprKind::Ref { expr: x, .. }
        | ExprKind::Old(x)
        | ExprKind::Trigger(x) => find_let_expr(x, name, out),
        ExprKind::Repeat { value, .. } => find_let_expr(value, name, out),
        ExprKind::Array(items) => items.iter().for_each(|a| find_let_expr(a, name, out)),
        ExprKind::Quant { body, .. } => find_let_expr(body, name, out),
        ExprKind::Field { base, .. } | ExprKind::Deref(base) | ExprKind::Try(base) => {
            find_let_expr(base, name, out)
        }
        ExprKind::StructLit { fields, .. } => {
            fields.iter().for_each(|(_, x)| find_let_expr(x, name, out))
        }
        ExprKind::Match { scrut, arms } => {
            find_let_expr(scrut, name, out);
            arms.iter().for_each(|a| find_let_expr(&a.body, name, out));
        }
        ExprKind::Return(x) | ExprKind::Break { value: x, .. } => {
            x.iter().for_each(|x| find_let_expr(x, name, out))
        }
        ExprKind::Loop { body, .. } => find_let(body, name, out),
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

fn assigned_in_block(b: &Block, out: &mut BTreeSet<String>) {
    for s in &b.stmts {
        match s {
            Stmt::Assign { target, value, .. } => {
                if let Some(r) = root_var(match &target.kind {
                    ExprKind::Index { base, .. } => base,
                    _ => target,
                }) {
                    out.insert(r);
                }
                assigned_in_expr(value, out);
            }
            Stmt::Let { init, .. } | Stmt::LetFields { init, .. } => assigned_in_expr(init, out),
            Stmt::While { cond, body, .. } => {
                assigned_in_expr(cond, out);
                assigned_in_block(body, out);
            }
            // The loop variable is local to the loop (and stepped by it).
            Stmt::For {
                var, lo, hi, body, ..
            } => {
                assigned_in_expr(lo, out);
                assigned_in_expr(hi, out);
                assigned_in_block(body, out);
                out.insert(var.name.clone());
            }
            Stmt::Expr(e) => assigned_in_expr(e, out),
            // Ghost code assigns nothing (E0257).
            Stmt::Assert { .. } | Stmt::Assume { .. } | Stmt::Proof { .. } => {}
        }
    }
    if let Some(t) = &b.tail {
        assigned_in_expr(t, out);
    }
}

pub(crate) fn assigned_in_expr(e: &Expr, out: &mut BTreeSet<String>) {
    match &e.kind {
        ExprKind::Call { args, .. } => {
            for a in args {
                if let ExprKind::Ref {
                    mutable: true,
                    expr,
                } = &a.kind
                    && let Some(r) = root_var(expr)
                {
                    out.insert(r);
                }
                // A reference parameter passed on may be modified by the callee;
                // `?name` marks it until the caller knows which names are `&mut`.
                if let ExprKind::Var(id) = &a.kind {
                    out.insert(format!("?{}", id.name));
                }
                assigned_in_expr(a, out);
            }
        }
        ExprKind::If { cond, then, els } => {
            assigned_in_expr(cond, out);
            assigned_in_block(then, out);
            if let Some(x) = els {
                assigned_in_expr(x, out);
            }
        }
        ExprKind::Block(b) => assigned_in_block(b, out),
        ExprKind::Binary(_, l, r) => {
            assigned_in_expr(l, out);
            assigned_in_expr(r, out);
        }
        ExprKind::Unary(_, x) | ExprKind::Ref { expr: x, .. } => assigned_in_expr(x, out),
        ExprKind::Index { base, index } => {
            assigned_in_expr(base, out);
            assigned_in_expr(index, out);
        }
        ExprKind::Method { recv, name, args } => {
            if crate::check::RECEIVER_MUT_METHODS.contains(&name.name.as_str())
                && let Some(r) = root_var(recv)
            {
                out.insert(r);
            }
            assigned_in_expr(recv, out);
            args.iter().for_each(|a| assigned_in_expr(a, out));
        }
        // A `&mut` match writes its scrutinee's place through the bindings
        // (ADR-0055); the arms may assign anything.
        ExprKind::Match { scrut, arms } => {
            if let ExprKind::Ref {
                mutable: true,
                expr,
            } = &scrut.kind
                && let Some(r) = root_var(expr)
            {
                out.insert(r);
            }
            // `match e` on a `&mut` parameter (`?e`: kept when it is one).
            if let ExprKind::Var(id) = &scrut.kind {
                out.insert(format!("?{}", id.name));
            }
            assigned_in_expr(scrut, out);
            arms.iter().for_each(|a| assigned_in_expr(&a.body, out));
        }
        ExprKind::Loop { body, .. } => assigned_in_block(body, out),
        ExprKind::Return(Some(x))
        | ExprKind::Break { value: Some(x), .. }
        | ExprKind::Field { base: x, .. }
        | ExprKind::Deref(x)
        | ExprKind::Try(x)
        | ExprKind::Repeat { value: x, .. } => assigned_in_expr(x, out),
        ExprKind::Array(items) => items.iter().for_each(|a| assigned_in_expr(a, out)),
        ExprKind::StructLit { fields, .. } => {
            fields.iter().for_each(|(_, a)| assigned_in_expr(a, out))
        }
        ExprKind::Range { lo, hi, .. } => {
            assigned_in_expr(lo, out);
            assigned_in_expr(hi, out);
        }
        _ => {}
    }
}

// ---------- program-level driver ----------

/// The definitions of `p` by path (a later duplicate is dropped), and the
/// trait method declarations, which are declared, not proved (ADR-0046 §4).
fn collect<'p>(p: &'p Program, t: &Tables) -> BTreeMap<String, Def<'p>> {
    let mut out = BTreeMap::new();
    for (path, mod_path, f) in crate::check::defs_of(p, &t.fns) {
        out.entry(path).or_insert(Def {
            f,
            mod_path,
            tsub: BTreeMap::new(),
            inst: false,
        });
    }
    for (path, mod_path, f) in crate::check::trait_decls(p) {
        out.entry(path).or_insert(Def {
            f,
            mod_path,
            tsub: BTreeMap::new(),
            inst: true,
        });
    }
    out
}

fn param_sorts(params: &[TypeKind], tb: &Tables) -> Vec<String> {
    let mut ls = Vec::new();
    for t in params {
        leaves(t, tb, "", &mut ls);
    }
    ls.iter().map(|(_, l)| l.sort()).collect()
}

/// Facts about truncating division, instantiated at every `/` and `%` so the
/// solver needs no nonlinear reasoning for range obligations. Each is proved
/// from the `PRELUDE` definitions by `tests/lemmas.rs`. Placeholders: `{a}`,
/// `{b}` operands, `{q}` quotient term, `{r}` remainder term.
pub const SIGNED_DIV_LEMMAS: &[&str] = &[
    "(=> (= {b} 1) (= {q} {a}))",
    "(=> (= {b} (- 1)) (= {q} (- {a})))",
    "(=> (> (bmb_abs {b}) 1) (<= (* 2 (bmb_abs {q})) (bmb_abs {a})))",
    "(=> (not (= {b} 0)) (< (bmb_abs {r}) (bmb_abs {b})))",
    "(=> (not (= {b} 0)) (or (= {r} 0) (= (>= {r} 0) (>= {a} 0))))",
    // The quotient's sign: without it, `a / (x / g) >= 0`
    // for positive operands took the solver past its limit.
    "(=> (not (= {b} 0)) (or (= {q} 0) (= (> {q} 0) (= (> {a} 0) (> {b} 0)))))",
    // Nonnegative operands divide as SMT `div` and `mod` do, which `u64`
    // specifications use (`a % b` against `gcd(b, a % b)`).
    "(=> (and (>= {a} 0) (> {b} 0)) (and (= {q} (div {a} {b})) (= {r} (mod {a} {b}))))",
];

/// The same for unsigned operands, where `/` and `%` are SMT `div` and `mod`.
pub const UNSIGNED_DIV_LEMMAS: &[&str] = &[
    "(=> (and (>= {a} 0) (> {b} 0)) (and (<= 0 {q}) (<= {q} {a})))",
    "(=> (> {b} 0) (and (<= 0 {r}) (< {r} {b})))",
];

/// Facts about a product `{p}` of `{a}` and `{b}`, proved by
/// `tests/lemmas.rs`.
pub const MUL_LEMMAS: &[&str] = &[
    "(= (= {p} 0) (or (= {a} 0) (= {b} 0)))",
    "(=> (and (not (= {a} 0)) (not (= {b} 0))) (= (> {p} 0) (= (> {a} 0) (> {b} 0))))",
];

/// A nonnegative product is at most the product of upper bounds `{x}` of
/// `{a}` and `{y}` of `{b}` (monotonicity).
pub const MUL_BOUND_LEMMA: &str =
    "(=> (and (<= 0 {a}) (<= {a} {x}) (<= 0 {b}) (<= {b} {y})) (<= {p} (* {x} {y})))";

pub fn instantiate_mul(template: &str, a: &str, b: &str, p: &str, x: &str, y: &str) -> String {
    template
        .replace("{a}", a)
        .replace("{b}", b)
        .replace("{p}", p)
        .replace("{x}", x)
        .replace("{y}", y)
}

/// The most upper bounds of one term `mul_facts` takes from the path condition.
const MAX_BOUNDS: usize = 2;

/// Upper bounds of `term` that top-level conjuncts of the path condition
/// state (`term < t`, `term <= t`, `t > term`, `t >= term`), newest first.
pub fn upper_bounds(pc: &[String], term: &str) -> Vec<String> {
    fn walk(e: &smt::Sexp, term: &str, out: &mut Vec<String>) {
        let smt::Sexp::List(xs) = e else { return };
        let head = match xs.first() {
            Some(smt::Sexp::Atom(h)) => h.as_str(),
            _ => return,
        };
        match (head, xs.len()) {
            ("and", _) => xs[1..].iter().for_each(|x| walk(x, term, out)),
            ("<" | "<=", 3) if smt::print(&xs[1]) == term => out.push(smt::print(&xs[2])),
            (">" | ">=", 3) if smt::print(&xs[2]) == term => out.push(smt::print(&xs[1])),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for f in pc.iter().rev() {
        if let Some(e) = smt::parse(f) {
            walk(&e, term, &mut out);
        }
        if out.len() >= MAX_BOUNDS {
            break;
        }
    }
    out.truncate(MAX_BOUNDS);
    out.dedup();
    out
}

pub fn is_numeral(t: &str) -> bool {
    let t = t
        .strip_prefix("(- ")
        .and_then(|x| x.strip_suffix(')'))
        .unwrap_or(t);
    !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit())
}

pub fn instantiate(template: &str, a: &str, b: &str, q: &str, r: &str) -> String {
    template
        .replace("{a}", a)
        .replace("{b}", b)
        .replace("{q}", q)
        .replace("{r}", r)
}

/// Truncating `/` and `%` from one Euclidean `div` and `mod` of the same
/// operands (ADR-0085): the solver introduces one quotient and remainder per
/// pair, and `%` needs no product with the divisor. For `b != 0` these are
/// ADR-0017's `sign(a)·sign(b)·div(|a|,|b|)` and `a − b·tdiv(a,b)`; at
/// `b = 0` both are left unconstrained.
pub const PRELUDE: &str = "(define-fun bmb_abs ((x Int)) Int (ite (>= x 0) x (- x)))
(define-fun bmb_tdiv ((a Int) (b Int)) Int (ite (or (>= a 0) (= (mod a b) 0)) (div a b) (ite (> b 0) (+ (div a b) 1) (- (div a b) 1))))
(define-fun bmb_trem ((a Int) (b Int)) Int (ite (or (>= a 0) (= (mod a b) 0)) (mod a b) (- (mod a b) (bmb_abs b))))";

impl<'p> Prog<'p> {
    /// The datatype declarations of the program (`datatypes` of its
    /// tables), from the walk `prog_of` made.
    fn datatypes(&self) -> Dts {
        Dts::of(datatypes_of(&self.enums.0, &self.enums.1))
    }

    fn payload_types(&self) -> BTreeMap<String, TypeKind> {
        if let Some(m) = self.payloads.borrow().as_ref() {
            return m.clone();
        }
        let m: BTreeMap<String, TypeKind> = self
            .enums
            .1
            .values()
            .flat_map(|d| d.payloads.iter().cloned())
            .collect();
        *self.payloads.borrow_mut() = Some(m.clone());
        m
    }

    fn param_roots(&self) -> ParamTypes {
        if let Some(m) = self.param_types.borrow().as_ref() {
            return m.clone();
        }
        let m = self.param_roots_of(|_| true);
        *self.param_types.borrow_mut() = Some(m.clone());
        m
    }

    /// Touch audit: `param_roots` over the spec fns that `script` names
    /// alone. A bound leaf `x!p.f` is a parameter of a spec fn whose
    /// definition the script holds, so these are the parameters it can be
    /// a leaf of; the key keeps the wider answer of `param_roots`.
    fn param_roots_in(&self, script: &str) -> ParamTypes {
        self.param_roots_of(|path| {
            self.defs[path].f.kind == FnKind::Spec
                && self.t.fns.contains_key(path)
                && script.contains(&spec_key(path, self.t))
        })
    }

    fn param_roots_of(&self, of: impl Fn(&str) -> bool) -> ParamTypes {
        let mut m: ParamTypes = BTreeMap::new();
        for (path, d) in &self.defs {
            if !of(path) {
                continue;
            }
            // An instance's signature is taken both as written and with
            // its type arguments: more candidates only widen what is read.
            let known = self
                .t
                .fns
                .get(path)
                .filter(|s| s.params.len() == d.f.params.len());
            for (k, prm) in d.f.params.iter().enumerate() {
                let e = m
                    .entry(prm.name.name.clone())
                    .or_insert_with(|| Some(Vec::new()));
                match (known, e.as_mut()) {
                    (Some(s), Some(v)) => {
                        for ty in [
                            s.params[k].clone(),
                            crate::check::subst(&s.params[k], &d.tsub),
                        ] {
                            if !v.contains(&ty) {
                                v.push(ty);
                            }
                        }
                    }
                    _ => *e = None,
                }
            }
        }
        m
    }

    /// The facts of the recursive struct fields `text` reads outside a
    /// quantifier: each selector application's range or
    /// length bounds, which every program value meets. Ground, so the
    /// queries stay quantifier-free. `text` is an obligation's path
    /// condition and goal, never the definitions of the values `mk_struct`
    /// made (`decls`): those include values made later or on another path,
    /// and the facts of their fields would assume what the obligations on
    /// those fields prove (a soundness fault the owned-data fuzzer found).
    /// A term of the path condition denotes a value that exists on the path,
    /// whose fields the obligations before it checked.
    fn struct_facts(&self, text: &str) -> String {
        assertions(&self.struct_fact_set(text))
    }

    /// The facts `struct_facts` asserts, as terms.
    fn struct_fact_set(&self, text: &str) -> BTreeSet<String> {
        fn walk(e: &smt::Sexp, sels: &BTreeMap<String, Leaf>, out: &mut BTreeSet<String>) {
            if let smt::Sexp::List(xs) = e {
                if let [smt::Sexp::Atom(h), _] = xs.as_slice()
                    && let Some(leaf) = sels.get(h)
                    && let Some(f) = leaf.fact(&smt::print(e))
                {
                    out.insert(f);
                }
                if !matches!(xs.first(), Some(smt::Sexp::Atom(q)) if q == "forall" || q == "exists")
                {
                    xs.iter().for_each(|x| walk(x, sels, out));
                }
            }
        }
        let mut facts = BTreeSet::new();
        if self.struct_sels.is_empty() {
            return facts;
        }
        for cmd in smt::split_commands(text) {
            if let Some(e) = smt::parse(&cmd) {
                walk(&e, &self.struct_sels, &mut facts);
            }
        }
        facts
    }

    /// `xs`, one per parameter leaf of spec fn `path`, without the leaves
    /// the spec fn does not read.
    fn project<T>(&self, path: &str, xs: Vec<T>) -> Vec<T> {
        match self.spec_reads.borrow().get(path) {
            Some(m) => {
                crate::touch::named("spec-leaves", path);
                assert_eq!(m.len(), xs.len(), "parameter leaves of `{path}`");
                xs.into_iter()
                    .zip(m)
                    .filter_map(|(x, k)| k.then_some(x))
                    .collect()
            }
            None => xs,
        }
    }

    /// Per SMT symbol of a spec fn, its declared parameters: the type of
    /// each and, per leaf of that type, whether an application holds it
    /// (`project` leaves the others out). What shows an application as the
    /// call it was written as groups the arguments by these.
    fn spec_layouts(&self) -> BTreeMap<String, Vec<(TypeKind, Vec<bool>)>> {
        let reads = self.spec_reads.borrow();
        let mut out = BTreeMap::new();
        for (path, d) in &self.defs {
            if d.f.kind != FnKind::Spec {
                continue;
            }
            let Some(sig) = self.t.fns.get(path) else {
                continue;
            };
            if !sig.generics.is_empty() {
                continue;
            }
            let held = reads.get(path);
            let mut at = 0;
            let mut params = Vec::new();
            for t in &sig.params {
                let n = param_sorts(std::slice::from_ref(t), self.t).len();
                let m = match held {
                    Some(r) => r[at..at + n].to_vec(),
                    None => vec![true; n],
                };
                at += n;
                params.push((t.clone(), m));
            }
            out.insert(sym(path), params);
        }
        out
    }

    /// The parameter leaves every spec fn reads: the ones its value or its
    /// measure names,
    /// and the ones read by the spec fns it passes them to (the least such
    /// sets).
    fn project_specs(&self) {
        let paths: Vec<String> = self
            .defs
            .iter()
            .filter(|(p, d)| d.f.kind == FnKind::Spec && self.t.fns[*p].generics.is_empty())
            .map(|(p, _)| p.clone())
            .collect();
        // A trait's own spec method has its value from an impl the proof
        // may not know (a bare type parameter's), or from none: it reads
        // every parameter, as written.
        let paths: Vec<String> = paths
            .into_iter()
            .filter(|p| {
                let base = self.t.insts.get(p).map_or(p.as_str(), |(b, _)| b.as_str());
                self.t.fns[base].trait_of.is_none()
            })
            // A spec fn some `#[trigger]` term applies takes every
            // parameter, as written: a pattern is matched against the
            // applications in the query, and an application without the
            // argument that holds the bound variable is a pattern that
            // binds nothing.
            .filter(|p| {
                let base = self.t.insts.get(p).map_or(p.as_str(), |(b, _)| b.as_str());
                !self.t.trigger_fns.contains(base)
            })
            .collect();
        for p in &paths {
            let n = param_sorts(&self.t.fns[p].params, self.t).len();
            self.spec_reads
                .borrow_mut()
                .insert(p.clone(), vec![false; n]);
        }
        loop {
            let mut changed = false;
            for path in &paths {
                let d = &self.defs[path];
                let mut enc = Enc::new(self, path, &d.mod_path);
                let mut env = BTreeMap::new();
                let mut all = Vec::new();
                for (p, t) in d.f.params.iter().zip(&self.t.fns[path].params) {
                    let mut ls = Vec::new();
                    leaves(t, self.t, &format!("{}!p", p.name.name), &mut ls);
                    let names: Vec<String> = ls.iter().map(|(n, _)| sym(n)).collect();
                    all.extend(names.iter().cloned());
                    env.insert(
                        p.name.name.clone(),
                        build(t, self.t, &mut names.into_iter()),
                    );
                }
                let value = enc.spec_block(&d.f.body, &env, &BTreeMap::new());
                let mut bodies = Vec::new();
                flatten(&value, &mut bodies);
                // Its termination rests on the ranges the measure reads, so
                // the guard must ask them (ADR-0203).
                if let Some(dec) = &d.f.decreases {
                    bodies.push(enc.measure(dec, &env, &BTreeMap::new()).0);
                }
                let reads: Vec<bool> = all
                    .iter()
                    .map(|s| bodies.iter().any(|b| b.contains(s.as_str())))
                    .collect();
                if self.spec_reads.borrow()[path] != reads {
                    self.spec_reads.borrow_mut().insert(path.clone(), reads);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Declarations of every spec fn, as (path, SMT symbol, declaration).
    fn spec_decls(&self) -> Vec<(String, String, String)> {
        self.defs
            .iter()
            .filter(|(p, d)| d.f.kind == FnKind::Spec && self.t.fns[*p].generics.is_empty())
            .map(|(path, _)| {
                let sig = &self.t.fns[path];
                let params = self
                    .project(path, param_sorts(&sig.params, self.t))
                    .join(" ");
                let decl = spec_funs(path, self.t)
                    .iter()
                    .map(|(f, sort)| format!("(declare-fun {f} ({params}) {sort})"))
                    .collect::<Vec<_>>()
                    .join("\n");
                (path.clone(), spec_key(path, self.t), decl)
            })
            // The result symbols specifications name (ADR-0177).
            .chain({
                let (a, b) = &self.t.result_names;
                let named: BTreeSet<&String> = a.values().chain(b.values()).flatten().collect();
                named
                    .into_iter()
                    .flat_map(|p| {
                        result_decls(p, self.t)
                            .into_iter()
                            .map(move |(f, decl)| (format!("{p}!r"), f, decl))
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The spec fns `f`'s `#[uses]` reveals: a generic one by each of its
    /// instances.
    fn revealed(&self, path: &str, f: &FnDef, mod_path: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut named = Vec::new();
        for u in context_of(path, f, mod_path, self.t) {
            // A trait's spec method: every impl's definition of it.
            match &self.t.fns[&u].trait_of {
                Some(tr) => {
                    let m = u.rsplit("::").next().unwrap_or_default();
                    named.extend(
                        self.t
                            .trait_impls
                            .iter()
                            .filter(|i| &i.trait_path == tr)
                            .map(|i| i.fn_path(m))
                            .filter(|p| self.t.fns.contains_key(p)),
                    );
                    // The default body, for each `Self` whose impl leaves it
                    // out (`Wrap<T>` too; never a bare type parameter: no
                    // impl is known for it, and its impl may define it).
                    let sig = &self.t.fns[&u];
                    out.extend(
                        self.t
                            .insts
                            .iter()
                            .filter(|(_, (b, _))| *b == u)
                            .filter(|(_, (_, sub))| {
                                let args: Vec<TypeKind> =
                                    sig.generics.iter().map(|g| sub[&g.name].clone()).collect();
                                crate::check::dispatch(&self.t.fns, &self.t.trait_impls, &u, &args)
                                    .is_some_and(|(p, _)| p == u)
                            })
                            .map(|(k, _)| k.clone()),
                    );
                }
                None => named.push(u),
            }
        }
        for u in named {
            if self.t.fns[&u].generics.is_empty() {
                out.push(u);
            } else {
                out.extend(
                    self.t
                        .insts
                        .iter()
                        .filter(|(_, (b, _))| *b == u)
                        .map(|(k, _)| k.clone()),
                );
            }
        }
        // Once each: an impl's spec method named both by its own path and
        // through its trait's is one definition. Two copies of one macro
        // each waited for the other in the probe's order, which then left
        // the definition out and answered `sat`.
        let mut seen = BTreeSet::new();
        out.retain(|u| seen.insert(u.clone()));
        out
    }

    /// Definition of a revealed spec fn (ADR-0017 §4). A recursive one is a
    /// quantified axiom with its application as the pattern. A leaf (a body
    /// that names no other spec fn) also has a macro form,
    /// `(define-fun f (..) (ite guard body (f!ext ..)))`: the same meaning
    /// (the body where the parameters are in their types, an unconstrained
    /// value elsewhere) with no quantifier, so a satisfiable query needs no
    /// model search over it (a quantified definition over an
    /// `(Array Int Float64)` parameter kept Z3 from ending a satisfiable
    /// query, `incomplete (theory array)`). `relevant_axioms` picks the form
    /// (ADR-0064, ADR-0067). A non-recursive definition that is not a leaf
    /// has a macro form for the probe of a satisfiability check (ADR-0072).
    fn axiom(&self, path: &str) -> (String, Vec<AxiomParts>) {
        let d = &self.defs[path];
        let mut enc = Enc::new(self, path, &d.mod_path);
        let mut binders = Vec::new();
        let mut facts = Vec::new();
        let mut env = BTreeMap::new();
        let mut app_args = Vec::new();
        let sig = &self.t.fns[path];
        for (p, t) in d.f.params.iter().zip(&sig.params) {
            let mut ls = Vec::new();
            leaves(t, self.t, &format!("{}!p", p.name.name), &mut ls);
            let mut names = Vec::new();
            for (name, leaf) in &ls {
                let s = sym(name);
                binders.push(format!("({s} {})", leaf.sort()));
                facts.push(leaf.fact(&s));
                app_args.push(s.clone());
                names.push(s);
            }
            env.insert(
                p.name.name.clone(),
                build(t, self.t, &mut names.into_iter()),
            );
        }
        let value = enc.spec_block(&d.f.body, &env, &BTreeMap::new());
        let mut bodies = Vec::new();
        flatten(&value, &mut bodies);
        // Only the leaves the definition reads are parameters.
        let binders = self.project(path, binders);
        let app_args = self.project(path, app_args);
        let facts: Vec<String> = self.project(path, facts).into_iter().flatten().collect();
        let guard = and(&facts);
        // An instance of a generic spec fn is recursive when its generic is.
        let base = self.t.insts.get(path).map_or(path, |(b, _)| b.as_str());
        let recursive = self.t.recursive.contains_key(base);
        // Only a leaf (a body that names no other spec fn) becomes a macro
        // in the proofs: Z3 expands every macro use in place, so nested
        // macros multiply the term size (SHA-256's round functions over its
        // sigma functions). A satisfiability check's probe takes the others
        // too (ADR-0072).
        let leaf = !bodies.iter().any(|b| {
            self.t.fns.iter().any(|(q, sig)| {
                q != path && sig.kind == FnKind::Spec && {
                    // Touch audit: a scan of every spec fn of the program
                    // touches the ones the body names.
                    let named = b.contains(&crate::touch::muted(|| spec_key(q, self.t)));
                    if named && crate::touch::on() {
                        spec_key(q, self.t);
                    }
                    named
                }
            })
        });
        // One definition per SMT function: a struct result has one per leaf.
        let mut quant = Vec::new();
        let mut mac = Vec::new();
        for ((f, sort), body) in spec_funs(path, self.t).iter().zip(&bodies) {
            let app = if app_args.is_empty() {
                f.clone()
            } else {
                format!("({f} {})", app_args.join(" "))
            };
            if binders.is_empty() {
                quant.push(format!("(assert (= {app} {body}))"));
                continue;
            }
            quant.push(format!(
                "(assert (forall ({}) (! (=> {guard} (= {app} {body})) :pattern ({app}))))",
                binders.join(" "),
            ));
            let value = if guard == "true" {
                body.clone()
            } else {
                let ext = macro_ext(f);
                let sorts: Vec<&str> = binders
                    .iter()
                    .map(|b| b[1..b.len() - 1].split_once(' ').map_or("", |(_, s)| s))
                    .collect();
                mac.push(format!("(declare-fun {ext} ({}) {sort})", sorts.join(" ")));
                format!("(ite {guard} {body} ({ext} {}))", app_args.join(" "))
            };
            mac.push(format!(
                "(define-fun {f} ({}) {sort} {value})",
                binders.join(" ")
            ));
        }
        // The macro form, a marker, the quantified form (`relevant_axioms`
        // chooses). A definition that binds an array (a slice or `Vec`
        // parameter) is a macro in every query: Z3's model search fails on
        // quantifiers over array sorts (`incomplete (theory array)`). One over
        // scalars is a macro only in an obligation's probe (ADR-0067): in the
        // full query its quantified form leaves nonlinear proofs the search
        // they had.
        // A definition that names other spec fns is a macro only in the
        // probe of a satisfiability check (ADR-0072), and only where every
        // definition it names is a macro there too (`axioms_in_forms`).
        let binds_array = binders.iter().any(|b| b.contains("(Array "));
        let text = if !recursive && !mac.is_empty() {
            let marker = if !leaf {
                SAT_QUANTIFIED
            } else if binds_array {
                QUANTIFIED
            } else {
                PROBE_QUANTIFIED
            };
            format!("{}{marker}{}", mac.join("\n"), quant.join("\n"))
        } else {
            quant.join("\n")
        };
        // Ground instances (ADR-0023): one definition per SMT function, so a
        // struct result's fields are instantiated too. With the first field
        // only, applications of the others had no instance and the instances
        // were still called complete.
        let parts = spec_funs(path, self.t)
            .iter()
            .zip(&bodies)
            .map(|((f, sort), body)| AxiomParts {
                sym: f.clone(),
                params: app_args.clone(),
                binders: binders.clone(),
                guard: guard.clone(),
                body: body.clone(),
                sort: sort.to_string(),
                recursive,
            })
            .collect();
        (text, parts)
    }
}

/// The default proof context of each definition (ADR-0095 A1, as
/// implemented: the rule without the closure over bodies, "r2"): the spec
/// fns its own clauses, loop invariants, assertions and proof code name,
/// and those its callees' `requires` and `ensures` name. Like a written
/// `#[uses]`, it does not reach into their bodies: the closure (r2c) broke
/// four of the standard library's proofs that keep a bit-level predicate
/// opaque behind its user (`crc32::byte` behind `byte_result`: library
/// cost +384%), the direct rule costs +0.6% there and changes no verdict
/// (ADR-0095, implementation notes). Names are resolved as the checker
/// resolved them (`p` is the checked program, method calls already calls
/// by path, ADR-0051). `#[uses(..)]` adds to this (`context_of`).
pub fn default_contexts(p: &Program, t: &Tables) -> BTreeMap<String, BTreeSet<String>> {
    let defs = crate::check::defs_of(p, &t.fns);
    let by_path: BTreeMap<&str, (&str, &FnDef)> = defs
        .iter()
        .map(|(q, u, f)| (q.as_str(), (u.as_str(), *f)))
        .collect();
    let calls = |f: &FnDef, unit: &str, clauses_only: bool| -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut g = f.clone();
        let mut visit = |e: &mut Expr| {
            if let ExprKind::Call { path, .. } = &e.kind {
                let q = resolve_in(t, path, unit);
                if t.fns.contains_key(&q) {
                    out.insert(q);
                }
            }
        };
        if clauses_only {
            for e in g.requires.iter_mut().chain(g.ensures.iter_mut()) {
                crate::ast::expr_walk(e, &mut visit);
            }
        } else {
            crate::ast::fn_exprs_mut(&mut g, &mut visit);
        }
        out
    };
    let is_spec = |q: &str| t.fns.get(q).is_some_and(|s| s.kind == FnKind::Spec);
    let mut out = BTreeMap::new();
    for (q, (u, f)) in &by_path {
        let mut ctx: BTreeSet<String> = BTreeSet::new();
        // A spec fn's body is its definition, not a clause of a proof: only
        // its own contract counts.
        for c in calls(f, u, f.kind == FnKind::Spec) {
            if is_spec(&c) {
                ctx.insert(c);
            } else if let Some((cu, cf)) = by_path.get(c.as_str()) {
                ctx.extend(calls(cf, cu, true).into_iter().filter(|s| is_spec(s)));
            }
        }
        // A function value's `call` (`closures::lower`): the clauses the
        // closure was written with are the bodies of its generated `pre` and
        // `post`, and they count as its own clauses (ADR-0114).
        if let Some(head) = q.strip_suffix(">::call").filter(|h| h.contains('$')) {
            for m in ["pre", "post"] {
                if let Some((mu, mf)) = by_path.get(format!("{head}>::{m}").as_str()) {
                    ctx.extend(calls(mf, mu, false).into_iter().filter(|s| is_spec(s)));
                }
            }
        }
        ctx.remove(*q);
        out.insert(q.to_string(), ctx);
    }
    // A closure's proof starts in its function's: what that reveals too.
    for q in by_path.keys() {
        for o in t.owners_of(q) {
            let of = out.get(o).cloned().unwrap_or_default();
            out.entry(q.to_string()).or_default().extend(of);
        }
    }
    out
}

/// The spec fns the `requires` and `ensures` of definition `path` name: what
/// every caller's default context reveals of it (ADR-0095 A1).
pub(crate) fn contract_specs(p: &Program, t: &Tables, path: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (q, unit, f) in crate::check::defs_of(p, &t.fns) {
        if q != path {
            continue;
        }
        let mut g = f.clone();
        for e in g.requires.iter_mut().chain(g.ensures.iter_mut()) {
            crate::ast::expr_walk(e, &mut |x: &mut Expr| {
                if let ExprKind::Call { path, .. } = &x.kind {
                    let r = resolve_in(t, path, &unit);
                    if t.fns.get(&r).is_some_and(|s| s.kind == FnKind::Spec) {
                        out.insert(r);
                    }
                }
            });
        }
    }
    out
}

/// The name of a type as a value of it is written: no unit, no arguments.
fn short_name(ty: &str) -> &str {
    let head = ty.split('<').next().unwrap_or(ty);
    head.rsplit("::").next().unwrap_or(head)
}

/// The generic definition of an instance (`unit::f<i64>` is `unit::f`), or
/// the path itself.
fn generic_of(path: &str) -> &str {
    let mut deep = 0;
    for (i, c) in path.char_indices().rev() {
        deep += i32::from(c == '>') - i32::from(c == '<');
        if deep == 0 {
            return if c == '<' { &path[..i] } else { path };
        }
    }
    path
}

/// The spec fns definition `path` reveals: its default context (ADR-0095
/// A1, `Tables::context`) and its `#[uses(..)]`.
pub(crate) fn context_of(path: &str, f: &FnDef, mod_path: &str, t: &Tables) -> Vec<String> {
    let mut out: BTreeSet<String> = uses_of(f, mod_path, &t.fns).into_iter().collect();
    // An instance (`unit::f<i64>`) has its generic definition's context.
    let generic = generic_of(path);
    let ctx = t.context.get(path).or_else(|| t.context.get(generic));
    out.extend(ctx.into_iter().flatten().cloned());
    out.into_iter().collect()
}

pub(crate) fn uses_of(f: &FnDef, mod_path: &str, fns: &BTreeMap<String, FnSig>) -> Vec<String> {
    let mut out = BTreeSet::new();
    for a in &f.attrs {
        if a.name.name == "uses" {
            for arg in &a.args {
                if let AttrArg::Ident(i) = arg
                    && let Some(full) = crate::check::uses_target(&i.name, mod_path, fns)
                {
                    out.insert(full);
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Proves a program under a solver seed. Seed 0 is the pinned
/// configuration; other seeds exist to measure proof stability: a proof whose verdict depends on the seed is brittle.
pub fn verify_program_seeded(p: &Program, t: &Tables, diags: &mut Diags, seed: u64) -> Outcome {
    verify_program_with(p, t, diags, seed, None)
}

/// As `verify_program_seeded`, skipping obligations the proof cache already
/// holds as proved. Output is the same with or without it.
pub fn verify_program_with(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    seed: u64,
    cache: Option<&mut ProofCache>,
) -> Outcome {
    verify_impl(p, t, diags, seed, cache, None, false, None)
}

/// As `verify_program_with` (seed 0), reusing the stored result of every
/// definition whose incremental key is unchanged: such a
/// definition is not encoded at all. Its obligations count as proof cache
/// hits. Output is the same as without it, except that `scripts` holds only
/// the definitions that were encoded.
pub fn verify_program_incremental(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    cache: Option<&mut ProofCache>,
    incr: &mut crate::incremental::Session,
) -> Outcome {
    verify_impl(p, t, diags, 0, cache, None, false, Some(incr))
}

/// Every solver query starts with this text: options (seed 0, the pinned
/// `rlimit` of a query asked now, `smt::query_rlimit`); the datatypes the
/// query names, the prelude and the declarations of the spec fns it
/// mentions follow (`needed_decls`).
pub fn query_header() -> String {
    format!("{}\n{PRELUDE}", header(0).join("\n"))
}

/// The SMT declaration of every spec fn of a program, by full path. A query
/// holds the declarations of exactly the spec fns its text mentions, so the incremental key takes these for the spec fns a definition
/// can reach.
pub fn spec_decl_map(p: &Program, t: &Tables) -> SpecDecls {
    let view = prepare(p, t);
    prog_of(p, &view).spec_decl_map()
}

impl Prog<'_> {
    /// `spec_decl_map` of the program this is the encoder's view of
    /// (`prog_of` over `prepare`): a run that proves has it already.
    fn spec_decl_map(&self) -> SpecDecls {
        let reads: BTreeMap<String, String> = self
            .spec_reads
            .borrow()
            .iter()
            .map(|(path, m)| {
                let bits = m.iter().map(|k| if *k { '1' } else { '0' }).collect();
                (path.clone(), bits)
            })
            .collect();
        let decls = self
            .spec_decls()
            .into_iter()
            .map(|(path, _, decl)| match reads.get(&path) {
                Some(bits) => (path, format!("{decl}\n; reads {bits}")),
                None => (path, decl),
            })
            .collect();
        SpecDecls { decls, reads }
    }
}

/// What a query that names a spec fn reads of it without its body
/// (`spec_decl_map`).
pub struct SpecDecls {
    /// By path: the SMT declaration, and under it the leaves kept when
    /// there is a row in `reads`.
    pub decls: BTreeMap<String, String>,
    /// By path, for a spec fn whose SMT function takes the parameter
    /// leaves its value reads (`Prog::project_specs`, ADR-0164): one
    /// character per leaf in order, `1` for a leaf it takes. A query
    /// passes those leaves and no others, so a caller's query changes with
    /// this row even where the spec fn is seen only by name.
    pub reads: BTreeMap<String, String>,
}

/// As `verify_program_with` (seed 0), proving only the definitions in
/// `only` (full paths). Every other definition is still seen through its
/// contract and `#[uses]`, exactly as in a whole-program run, so a listed
/// definition gets the same verdict as there. Used by `bmb lint` to
/// re-verify one definition or its callers after a contract change. Lint only asks whether every listed definition verifies
/// completely, so the run stops at the first obligation that fails: after a failure, statuses and diagnostics cover only
/// what ran.
pub fn verify_defs(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    only: &BTreeSet<String>,
    cache: Option<&mut ProofCache>,
) -> Outcome {
    verify_impl(p, t, diags, 0, cache, Some(only), true, None)
}

/// Proves only the definitions in `only` (full paths), through the
/// incremental cache when given, without stopping at a failure. Each listed definition gets the status and proved obligations
/// of a whole-program run (`verify_program_incremental` with the same
/// caches): a definition's queries are built from its own text and what it
/// sees of other definitions (contracts, `#[uses]`), never from another
/// definition's proof, and every obligation runs on a reset solver.
pub fn verify_only(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    only: &BTreeSet<String>,
    cache: Option<&mut ProofCache>,
    incr: Option<&mut crate::incremental::Session>,
) -> Outcome {
    verify_impl(p, t, diags, 0, cache, Some(only), false, incr)
}

fn header(seed: u64) -> Vec<String> {
    let mut h = vec![
        "(set-option :produce-models true)".to_string(),
        format!("(set-option :smt.random_seed {seed})"),
        format!("(set-option :sat.random_seed {seed})"),
        format!("(set-option :rlimit {})", smt::query_rlimit()),
    ];
    // Part of every proof key: a run with the search and one without do
    // not share cached results (their diagnostics differ).
    if bounded_search() {
        h.push(format!(
            "; bounded search |x| <= {BOUND}, lengths <= {BOUND_LEN}"
        ));
    }
    // As for the search: the two ways of writing a query do not share
    // cached results.
    if whole_queries() {
        h.push("; whole queries".to_string());
    }
    h
}

/// Queries as written before a query held only what it reads (ADR-0164):
/// every local constant with the facts of its own, and every parameter of
/// a spec fn. Off unless asked (`bmb verify --whole-queries`): the check
/// that the two ways give the same verdicts (scripts/query_equiv.py) is
/// what asks.
static WHOLE_QUERIES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_whole_queries(on: bool) {
    WHOLE_QUERIES.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn whole_queries() -> bool {
    WHOLE_QUERIES.load(std::sync::atomic::Ordering::Relaxed)
}

/// The search within small bounds for undecided obligations (ADR-0108
/// §1), off unless asked (`bmb verify --bounded-search`, `bmb mcp
/// --undecided-info`) until its measurement decides the
/// default, as for the compact view (ADR-0068 §5).
static BOUNDED_SEARCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_bounded_search(on: bool) {
    BOUNDED_SEARCH.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn bounded_search() -> bool {
    BOUNDED_SEARCH.load(std::sync::atomic::Ordering::Relaxed)
}

/// A text by its pieces between bars, for the searches of `needed_decls`:
/// `find` and `defines` answer as `str::find` and `str::contains` over the
/// text, without reading it again for a symbol `|..|` or a prefix `|..`.
struct Pieces<'a> {
    text: &'a str,
    /// For every bar, the text from it through the next bar (to the end
    /// after the last), with where that text first starts.
    first: BTreeMap<&'a str, usize>,
    /// Where the text goes on after each `(define-fun `.
    defs: Vec<usize>,
}

impl<'a> Pieces<'a> {
    fn of(text: &'a str) -> Pieces<'a> {
        const DEFINE: &str = "(define-fun ";
        let bytes = text.as_bytes();
        let mut first: BTreeMap<&'a str, usize> = BTreeMap::new();
        let mut defs = Vec::new();
        let mut bar: Option<usize> = None;
        for (i, c) in bytes.iter().enumerate() {
            if *c == b'|' {
                if let Some(b) = bar {
                    first.entry(&text[b..=i]).or_insert(b);
                }
                bar = Some(i);
            } else if *c == b'(' && bytes[i..].starts_with(DEFINE.as_bytes()) {
                defs.push(i + DEFINE.len());
            }
        }
        if let Some(b) = bar {
            first.entry(&text[b..]).or_insert(b);
        }
        Pieces { text, first, defs }
    }

    /// `self.text.find(key)`. A key `|..|` with no bar between the two
    /// occurs exactly where a piece is the key. A key `|..` with no other
    /// bar occurs exactly where a piece starts with it. Any other key is
    /// searched in the text.
    fn find(&self, key: &str) -> Option<usize> {
        if let Some(rest) = key.strip_prefix('|') {
            match rest.find('|') {
                Some(k) if k + 1 == rest.len() => return self.first.get(key).copied(),
                Some(_) => {}
                None => {
                    return self
                        .first
                        .range::<str, _>((
                            std::ops::Bound::Included(key),
                            std::ops::Bound::Unbounded,
                        ))
                        .take_while(|(piece, _)| piece.starts_with(key))
                        .map(|(_, at)| *at)
                        .min();
                }
            }
        }
        self.text.find(key)
    }

    /// `self.text.contains(&format!("(define-fun {key}"))`.
    fn defines(&self, key: &str) -> bool {
        self.defs.iter().any(|at| self.text[*at..].starts_with(key))
    }
}

/// The declarations of the spec fns whose symbol occurs in `text`, one per
/// line, in path order. `text` is everything the query
/// asserts after them (revealed definitions, local declarations, ground
/// instances, assumptions and goal); revealed definitions are already closed
/// over the spec fns their bodies name (`relevant_axioms`), so no symbol of
/// the query is left undeclared. Symbols are `|path|`, delimited, so a
/// substring test cannot confuse two of them.
fn needed_decls(spec_decls: &[(String, String, String)], dts: &Dts, text: &str) -> String {
    let mut out = String::new();
    // The program has hundreds of spec fns and datatypes and a definition
    // has hundreds of queries: `text` is read once, and each symbol is
    // looked up in what was read (`Pieces`).
    let ix = Pieces::of(text);
    // In order of first use in `text`, not by name (ADR-0063 §2): a renamed
    // spec fn keeps its place, so the canonical query text stays the same.
    let mut used: Vec<(usize, &String)> = spec_decls
        .iter()
        // A revealed non-recursive spec fn is defined by its macro instead.
        .filter(|(_, s, _)| !ix.defines(s))
        .filter_map(|(path, s, decl)| {
            ix.find(s).map(|at| {
                crate::touch::named("spec-leaves", path);
                (at, decl)
            })
        })
        .collect();
    used.sort_by_key(|(at, _)| *at);
    for (_, decl) in used {
        out.push_str(decl);
        out.push('\n');
    }
    // The datatypes the query or those declarations name, with the ones
    // their constructors name; `dts` lists dependencies first.
    let mut wanted: Vec<bool> = dts
        .iter()
        .map(|(pre, sort, _)| {
            ix.find(sort).is_some() || ix.find(pre).is_some() || out.contains(sort.as_str())
        })
        .collect();
    for i in (0..dts.len()).rev() {
        if wanted[i] {
            for &j in &dts.names[i] {
                wanted[j] = true;
            }
        }
    }
    let mut head = String::new();
    for ((_, sort, decl), w) in dts.iter().zip(wanted) {
        if w {
            if crate::touch::on() {
                // The declaration holds every variant: `|path<args>|`.
                let ty = sort.trim_matches('|');
                crate::touch::named("datatype", ty.split('<').next().unwrap_or(ty));
            }
            head.push_str(decl);
            head.push('\n');
        }
    }
    // The prelude after the datatypes: Z3 4.15.4 does not end a satisfiable
    // query (and ignores `rlimit`) when a datatype nested in an array is
    // declared after the prelude's `div` macros.
    // The bit-vector functions of the bit methods the query applies (none
    // in a query without them: its text is unchanged).
    // The `f64` operations the query applies, uninterpreted (ADR-0061 §5;
    // none in a query without them).
    format!(
        "{head}{PRELUDE}\n{}{}{}{out}",
        crate::subproof::helper_defs(text),
        f64_decls(text, false),
        text::text_decls(text)
    )
}

/// Whether the `requires` clauses of every executable function that has
/// any can hold together. The query is the prover's own
/// encoding of the function's entry state: parameter range facts and type
/// invariants (ADR-0060), the definitions its `#[uses]` reveals, and the
/// clauses, under the pinned seed
/// and `rlimit`. Per function with clauses, in path order: its path, the
/// span from the first to the last clause, and `Some(true)` (satisfiable),
/// `Some(false)` (unsatisfiable: the function can never be called and every
/// proof about it is vacuous) or `None` (undecided, unsupported construct,
/// or the solver could not run). With it, what the queries cost (`SatCost`).
pub fn preconditions_satisfiable(
    p: &Program,
    t: &Tables,
) -> (Vec<(String, Span, Option<bool>)>, SatCost) {
    let view = prepare(p, t);
    let t = &view;
    let prog = prog_of(p, t);
    let spec_decls = prog.spec_decls();
    let dts = prog.datatypes();
    let mut solver: Option<Solver> = None;
    let mut solver_down = crate::toolchain::check_z3().is_err();
    let mut out = Vec::new();
    let mut spent = 0u64;
    for (path, d) in &prog.defs {
        if d.inst
            || d.f.kind != FnKind::Exec
            || d.f.requires.is_empty()
            || crate::stdlib::in_std(path)
        {
            continue;
        }
        let span = d.f.requires[0]
            .span
            .to(d.f.requires[d.f.requires.len() - 1].span);
        let mut enc = Enc::new(&prog, path, &d.mod_path);
        let mut axioms: Vec<(String, String)> = Vec::new();
        let mut axiom_parts: Vec<AxiomParts> = Vec::new();
        for u in prog.revealed(path, d.f, &d.mod_path) {
            let (ax, parts) = prog.axiom(&u);
            axioms.push((spec_key(&u, t), ax));
            axiom_parts.extend(parts);
        }
        // The entry state the prover assumes: valid parameters too.
        enc.entry_params(d.f);
        let req = enc.entry_requires(d.f);
        enc.pc.extend(req);
        if solver_down {
            out.push((path.clone(), span, None));
            continue;
        }
        let verdict = sat_of(&mut SatRun {
            prog: &prog,
            t,
            path,
            enc: &enc,
            axioms: &axioms,
            axiom_parts: &axiom_parts,
            rec: true,
            spec_decls: &spec_decls,
            dts: &dts,
            solver: &mut solver,
            solver_down: &mut solver_down,
            spent: &mut spent,
        });
        out.push((path.clone(), span, verdict));
    }
    let cost = SatCost {
        rlimit: spent,
        undecided: out.iter().filter(|(_, _, v)| v.is_none()).count(),
    };
    (out, cost)
}

/// What a function's contract says of what it gives back (W0918).
pub enum Determinacy {
    /// Nothing: it has no `ensures`.
    Unsaid,
    /// One result for every input the `requires` admit.
    One,
    /// An input with two results the `ensures` both allow: the input and
    /// each result, as a counterexample shows them.
    Two {
        input: String,
        first: String,
        second: String,
    },
}

/// The disjunction of `parts`.
fn any_of(parts: &[String]) -> String {
    match parts {
        [] => "false".to_string(),
        [one] => one.clone(),
        _ => format!("(or {})", parts.join(" ")),
    }
}

/// Whether each executable function's contract fixes what it gives back (AI-user feedback P7): without the body, can
/// `requires(x) ∧ ensures(x, r1) ∧ ensures(x, r2) ∧ r1 ≠ r2` hold? The
/// query is W0901's (the entry state, the revealed definitions, the pinned
/// seed and `rlimit`) with two results: the value returned and the new value
/// behind each `&mut` parameter. Per function that gives something back, in
/// path order: its path, the span of its `ensures`, and `Some(Unsaid)` (it
/// has none), `Some(One)`, `Some(Two {..})` or `None` (undecided, or the
/// solver could not run).
pub fn results_determined(
    p: &Program,
    t: &Tables,
) -> (Vec<(String, Span, Option<Determinacy>)>, SatCost) {
    let view = prepare(p, t);
    let t = &view;
    let prog = prog_of(p, t);
    let spec_decls = prog.spec_decls();
    let dts = prog.datatypes();
    let mut solver: Option<Solver> = None;
    let mut solver_down = crate::toolchain::check_z3().is_err();
    let mut out = Vec::new();
    let mut spent = 0u64;
    let spec_syms: Vec<(String, String)> = prog
        .defs
        .iter()
        .filter(|(p, d)| d.f.kind == FnKind::Spec && t.fns[*p].trait_of.is_none())
        .map(|(p, _)| (generic_of(p).to_string(), spec_key(p, t)))
        .collect();
    for (path, d) in &prog.defs {
        let f = d.f;
        let ret = &t.fns[path].ret;
        let muts: Vec<usize> = (0..f.params.len())
            .filter(|&i| matches!(f.params[i].ty.kind, TypeKind::Ref { mutable: true, .. }))
            .collect();
        if d.inst || f.kind != FnKind::Exec || (*ret == TypeKind::Unit && muts.is_empty()) {
            continue;
        }
        if f.ensures.is_empty() {
            out.push((path.clone(), f.span, Some(Determinacy::Unsaid)));
            continue;
        }
        let span = f.ensures[0].span.to(f.ensures[f.ensures.len() - 1].span);
        let mut enc = Enc::new(&prog, path, &d.mod_path);
        let mut axioms: Vec<(String, String)> = Vec::new();
        let mut axiom_parts: Vec<AxiomParts> = Vec::new();
        for u in prog.revealed(path, f, &d.mod_path) {
            let (ax, parts) = prog.axiom(&u);
            axioms.push((spec_key(&u, t), ax));
            axiom_parts.extend(parts);
        }
        enc.entry_params(f);
        let inputs = enc.inputs.clone();
        let req = enc.entry_requires(f);
        enc.pc.extend(req);
        let (env, old) = enc.cur_env();
        let ret = crate::check::subst(ret, &enc.tsub);
        let mut results: [Vec<(String, Val, TypeKind)>; 2] = Default::default();
        for (given, which) in results.iter_mut().zip(["one", "two"]) {
            let mut e = env.clone();
            for &i in &muts {
                let n = f.params[i].name.name.clone();
                let (ty, grows) = (enc.local_ty(&n), enc.is_vec_local(&n));
                let v = enc.behind_mut_after(&format!("{n}.{which}"), &env[&n], &ty, grows);
                enc.assume_valid(&v, &ty);
                if enc.text_at(path, Some(i)) {
                    enc.assume_text(&v);
                }
                e.insert(n.clone(), v.clone());
                given.push((n, v, ty));
            }
            let r = enc.fresh_val(&format!("result.{which}"), &ret);
            enc.assume_valid(&r, &ret);
            enc.inner_ranges(&ret, &r);
            if enc.text_at(path, None) {
                enc.assume_text(&r);
            }
            let n = f.ret.name.as_ref().map(|n| n.name.clone());
            if let Some(n) = &n {
                e.insert(n.clone(), r.clone());
            }
            given.push((n.unwrap_or("result".to_string()), r, ret.clone()));
            for en in &f.ensures {
                let g = enc.spec(en, &e, &old).s();
                enc.pc.push(g);
            }
        }
        let [one, two] = &results;
        let parts: Vec<String> = (one.iter().zip(two))
            .map(|(a, b)| format!("(not {})", enc.ext_eq(&a.1, &b.1, &a.2)))
            .collect();
        enc.pc.push(any_of(&parts));
        // A clause through a spec fn seen by name only allows any result
        // of it: two results would be the uninterpreted symbol's, not the
        // contract's, and are not judged; one for any value of it is one.
        // The revealed definitions' bodies count: a spec fn they name is not
        // revealed with them (ADR-0096).
        let mut text = enc.pc.join("\n");
        for (_, ax) in &axioms {
            text.push_str(ax);
        }
        let hidden = !hidden_predicates(&spec_syms, &axioms, &text, &d.mod_path).is_empty();
        if solver_down {
            out.push((path.clone(), span, None));
            continue;
        }
        let verdict = sat_of(&mut SatRun {
            prog: &prog,
            t,
            path,
            enc: &enc,
            axioms: &axioms,
            axiom_parts: &axiom_parts,
            rec: true,
            spec_decls: &spec_decls,
            dts: &dts,
            solver: &mut solver,
            solver_down: &mut solver_down,
            spent: &mut spent,
        });
        let det = match verdict {
            Some(false) => Some(Determinacy::One),
            Some(true) if hidden => None,
            Some(true) => solver
                .as_mut()
                .map(|sol| Determinacy::Two {
                    input: counterexample(sol, &inputs, t),
                    first: counterexample(sol, one, t),
                    second: counterexample(sol, two, t),
                })
                // Two that read the same show no freedom (a type that holds itself).
                .filter(
                    |d| !matches!(d, Determinacy::Two { first, second, .. } if first == second),
                ),
            None => None,
        };
        out.push((path.clone(), span, det));
    }
    let cost = SatCost {
        rlimit: spent,
        undecided: out.iter().filter(|(_, _, v)| v.is_none()).count(),
    };
    (out, cost)
}

/// What one satisfiability check needs (`sat_of`).
struct SatRun<'a, 'p> {
    prog: &'a Prog<'p>,
    t: &'a Tables,
    path: &'a str,
    enc: &'a Enc<'a, 'p>,
    axioms: &'a [(String, String)],
    axiom_parts: &'a [AxiomParts],
    /// Whether the check may write recursive definitions as recursive
    /// functions (`rec_base`).
    rec: bool,
    spec_decls: &'a [(String, String, String)],
    dts: &'a Dts,
    solver: &'a mut Option<Solver>,
    solver_down: &'a mut bool,
    spent: &'a mut u64,
}

/// By parameter name, the types of the parameters of that name; `None`
/// when one of them is not known here (an instance's).
type ParamTypes = BTreeMap<String, Option<Vec<TypeKind>>>;

/// What a base that constants are named from holds (`Enc::roots`).
#[derive(Clone, PartialEq)]
enum Root {
    /// A value of this type: its constants are `base`, or `base` and the
    /// path of a leaf.
    Val(TypeKind),
    /// The element arrays of a slice of this type: `base.e` and the path
    /// of an element's leaf.
    Elems(TypeKind),
}

/// The paths of the types that the types of `roots` name (through
/// references, elements, `Box` contents and type arguments), of the bases
/// `script` names a constant from (`base@n`, `base.f@n`): the types the
/// constants of a definition's queries start from. A proof key must reach
/// each of them that the program declares (`incremental::Keyer::full`). A
/// base the encoder made constants for that no query reads is left out: a
/// value's constants are made for every leaf, read or not.
fn root_types(roots: &BTreeMap<String, Vec<Root>>, script: &str) -> BTreeSet<String> {
    fn named(t: &TypeKind, out: &mut BTreeSet<String>) {
        match t {
            TypeKind::Named { path, args } => {
                out.insert(path.join("::"));
                args.iter().for_each(|a| named(&a.kind, out));
            }
            TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
                named(&e.kind, out)
            }
            TypeKind::Ref { inner, .. } => named(&inner.kind, out),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    // A definition has hundreds of bases and its script is all of its
    // queries: the script is read once, and each base is looked up in
    // what was read (`Pieces`).
    let ix = Pieces::of(script);
    for (base, rs) in roots {
        if ix.find(&format!("|{base}.")).is_some() || ix.find(&format!("|{base}@")).is_some() {
            for r in rs {
                let (Root::Val(t) | Root::Elems(t)) = r;
                named(t, &mut out);
            }
        }
    }
    out
}

/// The fields of structs that the queries of a definition read
/// (ADR-0164 decision 3): by struct path, the declaration positions.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldReads {
    /// Not known: every struct is taken as read whole.
    All,
    Fields(BTreeMap<String, BTreeSet<usize>>),
}

/// In a struct's set of `FieldReads`: the declaration is read whole.
pub const WHOLE: usize = usize::MAX;

/// Follows the leaf path `segs` from a value of type `t`, adding the
/// fields of flat structs it goes through to `out`. False when the path is
/// not one the encoder names from such a value.
fn walk_fields(t: &TypeKind, segs: &[&str], tb: &Tables, out: &mut Vec<(String, usize)>) -> bool {
    let mut t = t.clone();
    let mut k = 0;
    while k < segs.len() {
        while let TypeKind::Ref { inner, .. } = &t {
            if is_array(&t) {
                break;
            }
            t = inner.kind.clone();
        }
        if let Some(fs) = flat_fields(&t, tb) {
            let Some(at) = fs.iter().position(|(n, _)| n == segs[k]) else {
                return false;
            };
            let TypeKind::Named { path, .. } = &t else {
                return false;
            };
            out.push((path.join("::"), at));
            t = fs[at].1.clone();
        } else if is_array(&t) {
            match segs[k] {
                "len" => return k + 1 == segs.len(),
                "e" => t = elem_ty(&t),
                _ => return false,
            }
        } else {
            // A value the encoder holds as elements and a length without
            // this type saying so (a `Vec` behind a reference): its last
            // segment names no field.
            return k + 1 == segs.len() && matches!(segs[k], "len" | "e");
        }
        k += 1;
    }
    true
}

/// The fields that the symbols of `script` (the queries of one definition,
/// as sent) name: every constant and every bound or declared leaf is
/// followed back from its base through the types (`walk_fields`). A dotted
/// symbol that cannot be followed gives `All`. A selector of a datatype
/// (`T::V.0` and a path) is a leaf of that payload. Symbols of type
/// parameters (`'K.le`) name no field.
fn fields_read(script: &str, roots: &BTreeMap<String, Vec<Root>>, prog: &Prog) -> FieldReads {
    fields_read_by(script, roots, prog, prog.param_roots())
}

/// `fields_read` with the parameters a bound leaf is tried from.
fn fields_read_by(
    script: &str,
    roots: &BTreeMap<String, Vec<Root>>,
    prog: &Prog,
    params: ParamTypes,
) -> FieldReads {
    let tb = prog.t;
    let mut syms: BTreeSet<&str> = BTreeSet::new();
    let mut rest = script;
    while let Some(a) = rest.find('|') {
        let Some(b) = rest[a + 1..].find('|') else {
            break;
        };
        let s = &rest[a + 1..a + 1 + b];
        if s.contains('.') {
            syms.insert(s);
        }
        rest = &rest[a + b + 2..];
    }
    let mut out: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let payloads = prog.payload_types();
    for s in syms {
        let s = s.strip_suffix("!ext").unwrap_or(s);
        if s.starts_with('\'') {
            continue;
        }
        // The validity of a type (`T.'valid`): the type is read whole.
        if let Some((ty, _)) = s.split_once(".'") {
            let ty = ty.split('<').next().unwrap_or(ty);
            if tb.adts.contains_key(ty) {
                out.entry(ty.to_string()).or_default().insert(WHOLE);
                continue;
            }
        }
        // The candidates: (type, the segments after the base).
        let mut found = false;
        let mut tries: Vec<(Root, &str)> = Vec::new();
        let constant = s
            .rsplit_once('@')
            .filter(|(_, n)| n.bytes().all(|c| c.is_ascii_digit()));
        if let Some((name, _)) = constant {
            for (base, rs) in roots {
                if let Some(tail) = name.strip_prefix(base.as_str())
                    && (tail.is_empty() || tail.starts_with('.'))
                {
                    tries.extend(rs.iter().map(|r| (r.clone(), tail)));
                }
            }
        } else if let Some(k) = s.find("!p") {
            let tail = &s[k + 2..];
            if tail.is_empty() || tail.starts_with('.') {
                match params.get(&s[..k]) {
                    Some(Some(ts)) => {
                        tries.extend(ts.iter().map(|t| (Root::Val(t.clone()), tail)));
                    }
                    _ => return FieldReads::All,
                }
            }
        } else {
            // A leaf of a spec fn's struct result: the longest path.
            let mut cut = s.len();
            let mut any = false;
            loop {
                if let Some(sig) = tb.fns.get(&s[..cut]) {
                    tries.push((Root::Val(sig.ret.clone()), &s[cut..]));
                    any = true;
                    break;
                }
                match s[..cut].rfind('.') {
                    Some(d) => cut = d,
                    None => break,
                }
            }
            // A selector of a datatype (`T::V.k` and a leaf's path): a
            // leaf of that payload. A datatype is declared with every
            // selector, so every field of a struct inside it is read.
            if !any
                && let Some((head, tail)) = s.split_once('.')
                && head.contains("::")
            {
                let n = tail.split('.').next().unwrap_or_default();
                let base = &s[..head.len() + 1 + n.len()];
                match payloads.get(base) {
                    Some(pt) => tries.push((Root::Val(pt.clone()), &s[base.len()..])),
                    None => return FieldReads::All,
                }
            }
        }
        let matched = !tries.is_empty();
        for (root, tail) in tries {
            let segs: Vec<&str> = tail.split('.').skip(1).collect();
            let mut steps = Vec::new();
            let ok = match &root {
                Root::Val(t) => walk_fields(t, &segs, tb, &mut steps),
                // The length that goes with the element arrays names no
                // field; element arrays of a scalar have no further path.
                Root::Elems(e) => {
                    segs == ["len"]
                        || segs.first() == Some(&"e")
                            && (segs.len() == 1 || walk_fields(e, &segs[1..], tb, &mut steps))
                }
            };
            if ok {
                found = true;
                for (path, at) in steps {
                    out.entry(path).or_default().insert(at);
                }
            }
        }
        // A constant no base explains is one of the encoder's own, which
        // name no field: a length, or a fixed name (`Enc::fresh`'s callers).
        if !found
            && !matched
            && let Some((name, _)) = constant
            && (name.ends_with(".len") || ["arr.e", "utf8.lead", "utf8.cont"].contains(&name))
        {
            continue;
        }
        if !found {
            return FieldReads::All;
        }
    }
    // Every field read: the value may have been read as a whole (an
    // element taken out of a slice brings the facts of all its leaves), and
    // then a field added later would be read too.
    for (path, set) in out.iter_mut() {
        if let Some(crate::check::Adt {
            kind: crate::check::AdtKind::Struct(fs),
            ..
        }) = tb.adts.get(path)
            && (0..fs.len()).all(|k| set.contains(&k))
        {
            set.insert(WHOLE);
        }
    }
    FieldReads::Fields(out)
}

/// The declarations and the assumptions of obligation `o` without the
/// constants it does not read: a constant that only its declaration and
/// the facts of its own type name (`leaf_facts`) is left out with them.
fn read_only<'a>(
    decls: &[String],
    own: &BTreeSet<String>,
    o: &'a Obl,
) -> (String, Vec<&'a String>, String) {
    fn names<'t>(text: &'t str, out: &mut BTreeSet<&'t str>) {
        let mut rest = text;
        while let Some(a) = rest.find('|') {
            let Some(b) = rest[a + 1..].find('|') else {
                break;
            };
            out.insert(&rest[a..a + b + 2]);
            rest = &rest[a + b + 2..];
        }
    }
    let declared = |d: &'_ str| -> Option<String> {
        let r = d.strip_prefix("(declare-const |")?;
        r.find('|').map(|k| format!("|{}|", &r[..k]))
    };
    if whole_queries() {
        return (
            decls.join("\n"),
            o.assumptions.iter().collect(),
            String::new(),
        );
    }
    let consts: BTreeSet<String> = decls.iter().filter_map(|d| declared(d)).collect();
    let mut read = BTreeSet::new();
    for d in decls {
        if declared(d).is_none() {
            names(d, &mut read);
        }
    }
    // The facts a value has by its type or its validity: read with a
    // constant they name, left out with all of them.
    let mut waiting: Vec<(usize, BTreeSet<&str>)> = Vec::new();
    for (k, a) in o.assumptions.iter().enumerate() {
        if own.contains(a) {
            let mut ns = BTreeSet::new();
            names(a, &mut ns);
            if ns.iter().any(|n| consts.contains(*n)) {
                waiting.push((k, ns));
                continue;
            }
        }
        names(a, &mut read);
    }
    names(&o.goal, &mut read);
    loop {
        let before = waiting.len();
        let mut rest = Vec::new();
        for (k, ns) in waiting {
            if ns.iter().any(|n| consts.contains(*n) && read.contains(n)) {
                read.extend(ns);
            } else {
                rest.push((k, ns));
            }
        }
        waiting = rest;
        if waiting.len() == before {
            break;
        }
    }
    let out: BTreeSet<usize> = waiting.into_iter().map(|(k, _)| k).collect();
    let is_read = |d: &String| declared(d).is_none_or(|c| read.contains(c.as_str()));
    // What was left out, for the model of a failed obligation: a
    // counterexample shows every input, read or not.
    let left_out = decls
        .iter()
        .filter(|d| !is_read(d))
        .cloned()
        .chain(
            o.assumptions
                .iter()
                .enumerate()
                .filter(|(k, _)| out.contains(k))
                .map(|(_, a)| format!("(assert {a})")),
        )
        .collect::<Vec<_>>()
        .join("\n");
    let decls = decls
        .iter()
        .filter(|d| is_read(d))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let assumptions = o
        .assumptions
        .iter()
        .enumerate()
        .filter(|(k, _)| !out.contains(k))
        .map(|(_, a)| a)
        .collect();
    (decls, assumptions, left_out)
}

/// Whether `text` names one of `names` (symbols between bars).
fn names_any(text: &str, names: &[String]) -> bool {
    names.iter().any(|n| text.contains(n.as_str()))
}

/// Whether the query text `answered` already has the declaration `line`:
/// the line itself, or a function it names (declared, or defined as a
/// macro or a recursive function).
fn declared_in(answered: &str, line: &str) -> bool {
    if answered.contains(line) {
        return true;
    }
    line.strip_prefix("(declare-fun ")
        .or_else(|| line.strip_prefix("(define-fun "))
        .and_then(|r| r.split_once("| "))
        .is_some_and(|(sym, _)| answered.contains(&format!("{sym}|")))
}

/// The model of a failed obligation with the constants its query left out
/// (`read_only`), and the query text the solver then holds: the answered
/// text is asked again from a `(reset)` with them declared and the facts
/// of their own (`left_out`, after the declarations and definitions `more`
/// those need), so a counterexample shows whole inputs with values their
/// types allow. When
/// the solver does not decide those facts, the constants are declared
/// without them. `candidate`: the answer was `unknown`, and so may this
/// one be.
///
/// With `decide`, the second result is true when the facts left out cannot
/// hold with the model (`unsat`, ADR-0191): the text asked is then the
/// whole query, so the obligation holds, and the solver is left without a
/// model.
fn whole_model(
    sol: &mut Solver,
    answered: &str,
    more: &str,
    left_out: &str,
    candidate: bool,
    decide: bool,
) -> (String, bool) {
    if left_out.is_empty() {
        return (answered.to_string(), false);
    }
    // Asked from the start, not after the answer: a second `check-sat` on
    // the state the first one left is not held by the rlimit (a query
    // answered in 0.05 s ran to the process's hard limit when asked on),
    // and the same text after a `(reset)` is. At the limit of a full
    // query: the answer may have come at the probe's share, which the
    // facts left out need not fit in.
    let a = sol
        .run("(reset)")
        .and_then(|_| sol.run(answered))
        .and_then(|_| sol.run(&format!("(set-option :rlimit {})", smt::query_rlimit())))
        .and_then(|_| sol.run(more))
        .and_then(|_| sol.run(left_out))
        .and_then(|_| sol.check_sat());
    if matches!(a, Ok(Answer::Sat)) || (candidate && matches!(a, Ok(Answer::Unknown(_)))) {
        return (format!("{answered}\n{more}\n{left_out}"), false);
    }
    if decide && matches!(a, Ok(Answer::Unsat)) {
        return (format!("{answered}\n{more}\n{left_out}"), true);
    }
    if let Some(text) = left_alone(sol, answered, more, left_out) {
        return (text, false);
    }
    let bare: Vec<&str> = left_out
        .lines()
        .filter(|l| l.starts_with("(declare-const "))
        .collect();
    let text = format!("{answered}\n{more}\n{}", bare.join("\n"));
    let _ = sol
        .run("(reset)")
        .and_then(|_| sol.run(&text))
        .and_then(|_| sol.check_sat());
    (text, false)
}

/// The whole query with the constants left out pinned to a model of their
/// own facts, when the solver did not decide the two together: those facts
/// name no constant the query read, so they are asked alone (under the
/// answered text's declarations and quantified definitions), and with
/// their values pinned the whole text has nothing left to search for them.
/// `None` when either question is not `sat`.
fn left_alone(sol: &mut Solver, answered: &str, more: &str, left_out: &str) -> Option<String> {
    let head: Vec<&str> = answered
        .lines()
        .filter(|l| !l.starts_with("(assert ") || l.starts_with("(assert (forall "))
        .collect();
    let consts: Vec<String> = left_out
        .lines()
        .filter_map(|l| l.strip_prefix("(declare-const |"))
        .filter_map(|r| r.find('|').map(|k| format!("|{}|", &r[..k])))
        .collect();
    let limit = format!("(set-option :rlimit {})", smt::query_rlimit());
    let alone = sol
        .run("(reset)")
        .and_then(|_| sol.run(&head.join("\n")))
        .and_then(|_| sol.run(&limit))
        .and_then(|_| sol.run(more))
        .and_then(|_| sol.run(left_out))
        .and_then(|_| sol.check_sat());
    if !matches!(alone, Ok(Answer::Sat)) {
        return None;
    }
    let values = sol.get_value_terms(&consts).ok()?;
    let pins: Vec<String> = consts
        .iter()
        .zip(&values)
        .map(|(c, v)| format!("(assert (= {c} {}))", smt::print(v)))
        .collect();
    // Without the quantified definitions: the values are a model of them
    // already, and a quantifier more can leave the answered text undecided.
    let ground: Vec<&str> = more
        .lines()
        .filter(|l| !l.starts_with("(assert (forall "))
        .collect();
    let facts = format!("{}\n{left_out}\n{}", ground.join("\n"), pins.join("\n"));
    let whole = sol
        .run("(reset)")
        .and_then(|_| sol.run(answered))
        .and_then(|_| sol.run(&limit))
        .and_then(|_| sol.run(&facts))
        .and_then(|_| sol.check_sat());
    matches!(whole, Ok(Answer::Sat)).then(|| format!("{answered}\n{facts}"))
}

/// Whether the facts of `enc` (its path condition) can hold together, as
/// W0901 asks and the determinacy check (W0918): the probe
/// first in the forms of a satisfiability check (ADR-0072), then the full
/// query, then ground instances (ADR-0075). `Some(true)` leaves the solver
/// at that model. `None`: undecided, or the solver could not run.
fn sat_of(r: &mut SatRun) -> Option<bool> {
    let decls = r.enc.decls.join("\n");
    let q = r
        .enc
        .pc
        .iter()
        .map(|a| format!("(assert {a})"))
        .collect::<Vec<_>>()
        .join("\n");
    let q = valid_instances(&r.enc.valid_defs, q);
    let q = format!("{q}\n{}", r.prog.struct_facts(&q));
    let relevant = relevant_axioms(r.axioms, &q);
    let mut base = header(0).join("\n");
    base.push('\n');
    base.push_str(&sort_decls(&r.t.fns[r.path]));
    let used = needed_decls(r.spec_decls, r.dts, &format!("{relevant}{decls}\n{q}"));
    let full = format!("{base}{used}{relevant}{decls}");
    if r.solver.as_ref().is_some_and(|s| !s.reusable()) {
        *r.solver = None;
    }
    if r.solver.is_none() {
        match Solver::start() {
            Ok(s) => *r.solver = Some(s),
            Err(_) => {
                *r.solver_down = true;
                return None;
            }
        }
    }
    let sol = r.solver.as_mut().expect("solver started");
    // The probe first, as for an obligation (ADR-0069), in the forms of a
    // satisfiability check (ADR-0072): the same meaning,
    // so its `sat` is a model of the clauses and its `unsat` refutes them.
    let probe = probe_base(
        r.axioms,
        &q,
        &relevant,
        r.spec_decls,
        r.dts,
        &base,
        &decls,
        Forms::SatProbe,
    );
    let probed = probe.and_then(|pb| {
        let a = sol
            .run("(reset)")
            .and_then(|_| sol.run(&pb))
            .and_then(|_| sol.run(&probe_limit()))
            .and_then(|_| sol.run(&q))
            .and_then(|_| check_sat_counted(sol, r.spent));
        matches!(a, Ok(Answer::Unsat | Answer::Sat)).then_some(a)
    });
    // Recursive definitions as recursive functions, at the probe's share: the same meaning.
    let probed = probed.or_else(|| {
        if !r.rec {
            return None;
        }
        let rb = rec_base(r.axiom_parts, &q, r.spec_decls, r.dts, &base, &decls)?;
        let a = sol
            .run("(reset)")
            .and_then(|_| sol.run(&rb))
            .and_then(|_| sol.run(&probe_limit()))
            .and_then(|_| sol.run(&q))
            .and_then(|_| check_sat_counted(sol, r.spent));
        matches!(a, Ok(Answer::Unsat | Answer::Sat)).then_some(a)
    });
    let mut answer = probed.unwrap_or_else(|| {
        sol.run("(reset)")
            .and_then(|_| sol.run(&full))
            .and_then(|_| sol.run(&q))
            .and_then(|_| check_sat_counted(sol, r.spent))
    });
    // Undecided with quantified definitions: ground instances follow from
    // the definitions, so `unsat` with them is `unsat` (as in the prover),
    // and `sat` with an instance for every application is `sat` (ADR-0075).
    if undecided(&answer) && !r.axiom_parts.is_empty() {
        let (inst, complete) = ground_instances(r.axiom_parts, &q, 3);
        let inst = format!("{inst}{}", r.prog.struct_facts(&inst));
        if !inst.is_empty() {
            let used = needed_decls(r.spec_decls, r.dts, &format!("{decls}\n{inst}{q}"));
            let head = format!("{base}{used}{decls}");
            let retry = sol
                .run("(reset)")
                .and_then(|_| sol.run(&head))
                .and_then(|_| sol.run(&format!("{inst}{q}")))
                .and_then(|_| check_sat_counted(sol, r.spent));
            match retry {
                Ok(Answer::Unsat) => answer = retry,
                Ok(Answer::Sat) if complete => answer = retry,
                _ => {}
            }
        }
    }
    match answer {
        Ok(Answer::Unsat) => Some(false),
        Ok(Answer::Sat) => Some(true),
        Ok(Answer::Unknown(_)) => None,
        // A limit ended the query: undecided.
        Err(e) if smt::limit_reason(&e).is_some() => None,
        // The solver cannot be read: undecided, and the next check starts a
        // new one.
        Err(_) => {
            *r.solver = None;
            None
        }
    }
}

/// Proves the program's definitions (or `only` those). With an escape in
/// the program (ADR-0029), `verify_trusting` separates trusted facts;
/// without, one pass as before.
#[allow(clippy::too_many_arguments)]
fn verify_impl(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    seed: u64,
    cache: Option<&mut ProofCache>,
    only: Option<&BTreeSet<String>>,
    stop_at_failure: bool,
    incr: Option<&mut crate::incremental::Session>,
) -> Outcome {
    let from = diags.items.len();
    let out = if t.may_untrusted.is_empty() {
        verify_pass(p, t, diags, seed, cache, only, stop_at_failure, incr)
    } else {
        verify_trusting(p, t, diags, seed, cache, only, stop_at_failure, incr)
    };
    // Generated items by the names a reader knows.
    for d in &mut diags.items[from..] {
        d.message = t.shown(&d.message);
        // The hint's words too; a replacement is program text, untouched.
        if let Some(f) = &mut d.fix {
            f.message = t.shown(&f.message);
        }
    }
    out
}

/// What one pass decided for one definition.
struct DefResult {
    status: FnStatus,
    diags: Vec<Diag>,
    proven: BTreeSet<ObKey>,
    script: Option<String>,
}

/// Splits a pass's outcome and diagnostics by definition (by span); the
/// diagnostics outside every definition come back apart.
fn split_pass(
    o: Outcome,
    d: Diags,
    spans: &BTreeMap<String, Span>,
) -> (BTreeMap<String, DefResult>, Vec<Diag>) {
    let within =
        |sp: &Span, file: u32, lo: u32, hi: u32| sp.file == file && sp.lo <= lo && hi <= sp.hi;
    let mut out: BTreeMap<String, DefResult> = BTreeMap::new();
    let mut scripts = o.scripts;
    for st in o.statuses {
        let path = st.path.clone();
        out.insert(
            path.clone(),
            DefResult {
                status: st,
                diags: Vec::new(),
                proven: BTreeSet::new(),
                script: scripts.remove(&path),
            },
        );
    }
    for k in o.proven {
        if let Some((p, _)) = spans
            .iter()
            .find(|(p, sp)| out.contains_key(*p) && within(sp, k.1, k.2, k.3))
        {
            out.get_mut(p).unwrap().proven.insert(k);
        }
    }
    let mut rest = Vec::new();
    for x in d.items {
        let s = x.span;
        match spans
            .iter()
            .find(|(p, sp)| out.contains_key(*p) && within(sp, s.file, s.lo, s.hi))
        {
            Some((p, _)) => out.get_mut(p).unwrap().diags.push(x),
            None => rest.push(x),
        }
    }
    (out, rest)
}

/// The proof gate with trusted facts (ADR-0029 §2). Pass A proves every
/// definition without them: no `assume`, no `ensures` of a callee that is
/// not `proved` (at first the `#[external_body]` ones). A definition that
/// fails there and can reach an escape (`Tables::may_untrusted`) is proved
/// again in pass B with every fact: `assumed` if that proves it, failed
/// otherwise (its diagnostics are pass B's). The `assumed` ones join the
/// untrusted callees and the definitions they make fail pass A are proved
/// again, until nothing changes (the set only grows). An `#[external_body]`
/// function has no obligations. Code generation (§4) keeps every check of
/// the definitions that are not `proved` and of every definition they
/// reach: `proven` holds only the obligations of the others.
fn close(set: &BTreeSet<String>) -> BTreeSet<String> {
    let decls = set.iter().filter_map(|p| crate::check::trait_decl(p));
    set.iter().cloned().chain(decls).collect()
}

#[allow(clippy::too_many_arguments)]
fn verify_trusting(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    seed: u64,
    mut cache: Option<&mut ProofCache>,
    only: Option<&BTreeSet<String>>,
    stop_at_failure: bool,
    mut incr: Option<&mut crate::incremental::Session>,
) -> Outcome {
    let spans: BTreeMap<String, Span> = crate::check::defs_of(p, &t.fns)
        .into_iter()
        .map(|(path, _, f)| (path, f.span))
        .collect();
    let pass =
        |trusted: bool, untrusted: &BTreeSet<String>, run: &mut dyn FnMut() -> (Outcome, Diags)| {
            TRUST.with(|x| {
                *x.borrow_mut() = Some(TrustPass {
                    trusted,
                    untrusted: untrusted.clone(),
                })
            });
            let r = run();
            TRUST.with(|x| *x.borrow_mut() = None);
            r
        };
    let mut untrusted = close(&t.external);
    let (a, da) = pass(false, &untrusted, &mut || {
        let mut d = Diags::default();
        let o = verify_pass(
            p,
            t,
            &mut d,
            seed,
            cache.as_deref_mut(),
            only,
            stop_at_failure,
            incr.as_deref_mut(),
        );
        (o, d)
    });
    let vacuous = a.vacuous.clone();
    let reach_cost = a.reach_cost;
    let (mut result, rest) = split_pass(a, da, &spans);
    // Definitions whose current result comes from pass B.
    let mut trusted_pass: BTreeSet<String> = BTreeSet::new();
    let mut assumed_obligations: BTreeMap<String, usize> = BTreeMap::new();
    loop {
        let cands: BTreeSet<String> = result
            .iter()
            .filter(|(p, r)| {
                r.status.failed > 0 && t.may_untrusted.contains(*p) && !trusted_pass.contains(*p)
            })
            .map(|(p, _)| p.clone())
            .collect();
        if !cands.is_empty() {
            let (b, db) = pass(true, &untrusted, &mut || {
                let mut d = Diags::default();
                let o = verify_pass(
                    p,
                    t,
                    &mut d,
                    seed,
                    cache.as_deref_mut(),
                    Some(&cands),
                    stop_at_failure,
                    None,
                );
                (o, d)
            });
            let (rb, _) = split_pass(b, db, &spans);
            for (path, mut r) in rb {
                if r.status.failed == 0 {
                    r.status.trust = Trust::Assumed;
                    let before = result.get(&path).map_or(0, |a| a.status.failed);
                    assumed_obligations.insert(path.clone(), before);
                }
                trusted_pass.insert(path.clone());
                result.insert(path, r);
            }
        }
        let not_proved: BTreeSet<String> = result
            .iter()
            .filter(|(_, r)| r.status.failed == 0 && r.status.trust != Trust::Proved)
            .map(|(p, _)| p.clone())
            .chain(t.external.iter().cloned())
            .collect();
        let grown = close(&not_proved);
        if grown.is_subset(&untrusted) {
            break;
        }
        untrusted.extend(grown);
        // Proved before, possibly with a callee's `ensures` no longer trusted.
        let again: BTreeSet<String> = result
            .iter()
            .filter(|(p, r)| {
                r.status.failed == 0
                    && r.status.trust == Trust::Proved
                    && t.may_untrusted.contains(*p)
                    && !t.external.contains(*p)
            })
            .map(|(p, _)| p.clone())
            .collect();
        if again.is_empty() {
            break;
        }
        let (a2, da2) = pass(false, &untrusted, &mut || {
            let mut d = Diags::default();
            let o = verify_pass(
                p,
                t,
                &mut d,
                seed,
                cache.as_deref_mut(),
                Some(&again),
                stop_at_failure,
                None,
            );
            (o, d)
        });
        let (ra, _) = split_pass(a2, da2, &spans);
        for (path, r) in ra {
            result.insert(path, r);
        }
    }
    // Code generation keeps the checks below every definition that is not
    // `proved` (ADR-0029 §4, downward). A call through a bound names the
    // trait's method: it may run the function of any impl.
    let mut impls: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for p in t.fns.keys() {
        if let Some(decl) = crate::check::trait_decl(p) {
            impls.entry(decl).or_default().push(p);
        }
    }
    let mut checked: BTreeSet<String> = result
        .iter()
        .filter(|(_, r)| r.status.trust != Trust::Proved || r.status.failed > 0)
        .map(|(p, _)| p.clone())
        .collect();
    let mut todo: Vec<String> = checked.iter().cloned().collect();
    while let Some(f) = todo.pop() {
        let through = impls.get(&f).into_iter().flatten().copied();
        for c in t.calls.get(&f).into_iter().flatten().chain(through) {
            if checked.insert(c.clone()) {
                todo.push(c.clone());
            }
        }
    }
    let mut out = Outcome {
        statuses: Vec::new(),
        proven: BTreeSet::new(),
        scripts: BTreeMap::new(),
        vacuous,
        reach_cost,
        checked: BTreeSet::new(),
        assumed_obligations,
    };
    for x in rest {
        diags.push(x);
    }
    for (path, r) in result {
        for x in r.diags {
            diags.push(x);
        }
        if !checked.contains(&path) {
            out.proven.extend(r.proven);
        }
        if let Some(s) = r.script {
            out.scripts.insert(path.clone(), s);
        }
        out.statuses.push(r.status);
    }
    out.checked = checked;
    out
}

#[allow(clippy::too_many_arguments)]
fn verify_pass(
    p: &Program,
    t: &Tables,
    diags: &mut Diags,
    seed: u64,
    mut cache: Option<&mut ProofCache>,
    only: Option<&BTreeSet<String>>,
    stop_at_failure: bool,
    mut incr: Option<&mut crate::incremental::Session>,
) -> Outcome {
    // The keys are of the program as written (`incremental::Keyer`). The
    // touch audit compares each definition's touches with its key. The
    // keyer reads the declarations of the spec fns off the view this pass
    // encodes from: the view is prepared once for both.
    let view = prepare(p, t);
    let prog = prog_of(p, &view);
    let keyer = (incr.is_some() || crate::touch::file().is_some())
        .then(|| crate::incremental::Keyer::with_specs(p, t, prog.spec_decl_map()));
    let t = &view;
    let mut statuses = Vec::new();
    let mut scripts = BTreeMap::new();
    let mut proved_keys: BTreeSet<ObKey> = BTreeSet::new();
    let mut failed_keys: BTreeSet<ObKey> = BTreeSet::new();
    let mut vacuous = Vec::new();
    let mut reach_cost = SatCost::default();
    let spec_decls = prog.spec_decls();
    let dts = prog.datatypes();
    let first_span = prog
        .defs
        .values()
        .next()
        .map(|d| d.f.name.span)
        .unwrap_or_default();

    let first = FIRST.with(|f| f.get());
    if !first && let Err(e) = crate::toolchain::check_z3() {
        diags.push(Diag::new(
            "E0812",
            first_span,
            format!("proof gate cannot run: {e}"),
        ));
    }

    // Every spec fn by SMT symbol, an instance by its generic name, for
    // proof-context suggestions; not a trait's own, which may have no body.
    let spec_syms: Vec<(String, String)> = prog
        .defs
        .iter()
        .filter(|(p, d)| d.f.kind == FnKind::Spec && t.fns[*p].trait_of.is_none())
        .map(|(p, _)| (generic_of(p).to_string(), spec_key(p, t)))
        .collect();
    let layouts = prog.spec_layouts();
    let result_syms: Vec<(String, String)> = {
        let (a, b) = &t.result_names;
        let named: BTreeSet<&String> = a.values().chain(b.values()).flatten().collect();
        named
            .into_iter()
            .map(|p| (p.clone(), result_key(p)))
            .collect()
    };
    // One solver process serves every definition: each
    // obligation starts with `(reset)` and re-sends its whole base, options
    // included (ADR-0018 §1), so nothing carries over between obligations.
    // Started on the first obligation the cache does not hold, replaced when
    // too old to take on another definition (`Solver::reusable`).
    let mut solver: Option<Solver> = None;
    let mut stopped = false;
    for (path, d) in &prog.defs {
        if stopped {
            break;
        }
        if d.inst {
            continue;
        }
        if only.is_some_and(|o| !o.contains(path)) {
            continue;
        }
        // `#[external_body]` (ADR-0029 §2): checked, not proved.
        if t.external.contains(path) {
            statuses.push(FnStatus {
                path: path.clone(),
                obligations: 0,
                failed: 0,
                trust: Trust::External,
                rlimit_total: 0,
                rlimit_max: 0,
                backstop: 0,
            });
            continue;
        }
        // Incremental build: an unchanged, fully proved
        // definition is not encoded again. One that may rest on trusted
        // facts (ADR-0029) is neither looked up nor stored: its result
        // depends on how its callees' proofs stand.
        let hit = if t.may_untrusted.contains(path) {
            None
        } else {
            incr.as_mut()
                .zip(keyer.as_ref())
                .and_then(|(s, k)| s.proof_lookup(path, d.f, k))
        };
        if let Some(h) = &hit
            && !incr.as_ref().is_some_and(|s| s.audit())
        {
            if let Some(c) = cache.as_mut() {
                c.hits += h.status.obligations;
            }
            proved_keys.extend(h.proved.iter().cloned());
            statuses.push(h.status.clone());
            if let Some(s) = incr.as_mut() {
                s.stats.reused.push(path.clone());
            }
            continue;
        }
        crate::touch::begin();
        let mut enc = Enc::new(&prog, path, &d.mod_path);
        let header = header(seed);
        // Definitional axioms of revealed spec fns, filtered per obligation.
        let mut axioms: Vec<(String, String)> = Vec::new();
        let mut axiom_parts: Vec<AxiomParts> = Vec::new();
        let mut reveal = |recursive: bool| {
            for u in prog.revealed(path, d.f, &d.mod_path) {
                let base = t.insts.get(&u).map_or(&u, |(b, _)| b);
                if recursive || !t.recursive.contains_key(base) {
                    let key = spec_key(&u, t);
                    let (ax, parts) = crate::touch::deferred(&key, || prog.axiom(&u));
                    axioms.push((key, ax));
                    axiom_parts.extend(parts);
                }
            }
        };

        let job = REFINE.with(|r| r.borrow().as_ref().map(|x| x.jobs.get(path).cloned()));
        match (job, d.f.kind) {
            // Under `contract_refinements`: only the listed definitions,
            // each its comparison on the entry state of its parameters (as
            // an executable function's), no body.
            (Some(None), _) => continue,
            (Some(Some(job)), _) => {
                reveal(true);
                enc.entry_params(d.f);
                let at = RefineAt::Version {
                    own_domain: job.own_domain,
                };
                enc.refines(d.f, &job.decl, job.tsub, at);
                let made = enc.obls.iter().map(|o| (o.code, o.span)).collect();
                REFINE.with(|r| {
                    if let Some(x) = r.borrow_mut().as_mut() {
                        x.made.push((path.clone(), made));
                    }
                });
            }
            (None, FnKind::Spec) => {
                // Only recursive spec fns carry obligations (termination).
                let Some(comp) = t.recursive.get(path).copied() else {
                    continue;
                };
                let Some(dec) = &d.f.decreases else { continue };
                // A recursive definition is sound only once its own
                // termination is proved, which may rest on this one.
                reveal(false);
                enc.termination(d.f, comp, dec);
            }
            // A lemma (ADR-0062 §2): its body is ghost code, proved like an
            // executable function's against its contract.
            (None, FnKind::Proof) => {
                reveal(true);
                enc.proof_body(d.f);
            }
            (None, FnKind::Exec) => {
                reveal(true);
                enc = Enc::in_place(&prog, path, &d.mod_path);
                enc.exec_body(d.f);
            }
        }

        if REACH.with(|r| r.get()) {
            // The library's own gate asks its points: a program that uses it pays only for its own.
            if !first && crate::stdlib::in_std(path) {
                continue;
            }
            let mut prefix = header.join("\n");
            prefix.push('\n');
            prefix.push_str(&enc.sorts);
            let decls = enc.decls.join("\n");
            let mut reached = String::new();
            for (k, (span, what, pc)) in enc.reach.iter().enumerate() {
                // A small budget (`REACH_LIMIT`); undecided is not reported.
                let q = pc
                    .iter()
                    .map(|a| format!("(assert {a})"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let q = valid_instances(&enc.valid_defs, q);
                let q = format!("{q}\n{}", prog.struct_facts(&q));
                let relevant = relevant_axioms(&axioms, &q);
                let used = needed_decls(&spec_decls, &dts, &format!("{relevant}{decls}\n{q}"));
                let base = format!("{prefix}{used}{relevant}{decls}");
                // The probe first, as for an obligation (ADR-0069), in the forms
                // of a satisfiability check (ADR-0072): the same
                // meaning, so its `unsat` refutes the point and its `sat`
                // reaches it.
                let probe = probe_base(
                    &axioms,
                    &q,
                    &relevant,
                    &spec_decls,
                    &dts,
                    &prefix,
                    &decls,
                    Forms::SatProbe,
                );
                if first {
                    // Every form the point may be asked in; which of them
                    // are sent after the first depends on the answers.
                    let limit = probe_limit();
                    let bv = bv_reach(&decls, &q).map(|b| {
                        let exact = if b.exact { "exact " } else { "" };
                        let text = format!("{}\n{}\n{limit}", header.join("\n"), b.script);
                        (format!("{exact}bit-vector form"), text)
                    });
                    let rb = rec_base(&axiom_parts, &q, &spec_decls, &dts, &prefix, &decls);
                    let with = |b: String| format!("{b}\n{limit}\n{q}");
                    let forms = [
                        probe.map(|b| ("probe".to_string(), with(b))),
                        bv,
                        rb.map(|b| ("recursive form".to_string(), with(b))),
                        Some(("full query".into(), format!("{base}\n{REACH_LIMIT}\n{q}"))),
                    ];
                    for (form, text) in forms.into_iter().flatten() {
                        reached += &format!(
                            "; {form} of reach point {k}: {what} {} {}\n(reset)\n{text}\n(check-sat)\n",
                            span.lo, span.hi
                        );
                    }
                    continue;
                }
                if solver.as_ref().is_some_and(|s| !s.reusable()) {
                    solver = None;
                }
                if solver.is_none() {
                    solver = Solver::start().ok();
                }
                let Some(sol) = solver.as_mut() else {
                    // No solver: this point and the rest are undecided.
                    reach_cost.undecided += enc.reach.len() - k;
                    break;
                };
                let spent = &mut reach_cost.rlimit;
                let probed = probe.and_then(|pb| {
                    let a = sol
                        .run("(reset)")
                        .and_then(|_| sol.run(&pb))
                        .and_then(|_| sol.run(&probe_limit()))
                        .and_then(|_| sol.run(&q))
                        .and_then(|_| check_sat_counted(sol, spent));
                    matches!(a, Ok(Answer::Unsat | Answer::Sat)).then_some(a)
                });
                // A query of bounded integers and bit-vectors alone, which
                // the integer form leaves undecided when it mixes `bv2nat`
                // with linear arithmetic: its exact bit-vector form at the
                // probe's share before the full limit.
                let probed = probed.or_else(|| {
                    let bq = bv_reach(&decls, &q)?;
                    let a = sol
                        .run("(reset)")
                        .and_then(|_| sol.run(&format!("{}\n{}", header.join("\n"), bq.script)))
                        .and_then(|_| sol.run(&probe_limit()))
                        .and_then(|_| check_sat_counted(sol, spent));
                    match a {
                        Ok(Answer::Sat) => Some(a),
                        Ok(Answer::Unsat) if bq.exact => Some(a),
                        _ => None,
                    }
                });
                // Recursive definitions as recursive functions, at the
                // probe's share: the same meaning.
                let probed = probed.or_else(|| {
                    let rb = rec_base(&axiom_parts, &q, &spec_decls, &dts, &prefix, &decls)?;
                    let a = sol
                        .run("(reset)")
                        .and_then(|_| sol.run(&rb))
                        .and_then(|_| sol.run(&probe_limit()))
                        .and_then(|_| sol.run(&q))
                        .and_then(|_| check_sat_counted(sol, spent));
                    matches!(a, Ok(Answer::Unsat | Answer::Sat)).then_some(a)
                });
                let mut answer = probed.unwrap_or_else(|| {
                    sol.run("(reset)")
                        .and_then(|_| sol.run(&base))
                        .and_then(|_| sol.run(REACH_LIMIT))
                        .and_then(|_| sol.run(&q))
                        .and_then(|_| check_sat_counted(sol, spent))
                });
                // The ground-instance retry, as for a precondition check: its
                // `unsat` refutes the point, its complete `sat` reaches it.
                if undecided(&answer) && !axiom_parts.is_empty() {
                    let (inst, complete) = ground_instances(&axiom_parts, &q, 3);
                    let inst = format!("{inst}{}", prog.struct_facts(&inst));
                    if !inst.is_empty() {
                        let used = needed_decls(&spec_decls, &dts, &format!("{decls}\n{inst}{q}"));
                        let retry = sol
                            .run("(reset)")
                            .and_then(|_| sol.run(&format!("{prefix}{used}{decls}")))
                            .and_then(|_| sol.run(&probe_limit()))
                            .and_then(|_| sol.run(&format!("{inst}{q}")))
                            .and_then(|_| check_sat_counted(sol, spent));
                        match retry {
                            Ok(Answer::Unsat) => answer = retry,
                            Ok(Answer::Sat) if complete => answer = retry,
                            _ => {}
                        }
                    }
                }
                match answer {
                    Ok(Answer::Unsat) => vacuous.push((path.clone(), *span, *what)),
                    Ok(Answer::Sat) => {}
                    Ok(Answer::Unknown(_)) => reach_cost.undecided += 1,
                    // A limit ended the query: undecided.
                    Err(e) if smt::limit_reason(&e).is_some() => reach_cost.undecided += 1,
                    // The solver cannot be read: this point is undecided and
                    // the next one starts a new solver, as in `sat_of`.
                    Err(_) => {
                        reach_cost.undecided += 1;
                        solver = None;
                    }
                }
            }
            if first {
                scripts.insert(path.clone(), reached);
            }
            continue;
        }

        // Assemble and solve. Every obligation runs on a reset solver holding only
        // the definition's base (options, prelude, axioms, declarations), so one
        // obligation's result never depends on another's (ADR-0017 §5).
        let mut prefix = header.join("\n");
        prefix.push('\n');
        prefix.push_str(&enc.sorts);
        let mut script = String::new();
        let mut failed = 0usize;
        let (mut rlimit_total, mut rlimit_max) = (0u64, 0u64);
        if solver.as_ref().is_some_and(|s| !s.reusable()) {
            solver = None;
        }
        let mut solver_down = first;
        let mut def_proved: Vec<ObKey> = Vec::new();
        for (code, span) in &enc.trivial {
            let key = (*code, span.file, span.lo, span.hi);
            proved_keys.insert(key);
            def_proved.push(key);
        }
        for (k, o) in enc.obls.iter().enumerate() {
            if stop_at_failure && failed > 0 {
                break;
            }
            if let Some(sub) = &o.sub {
                let key = (o.code, o.span.file, o.span.lo, o.span.hi);
                let q = match sub {
                    Ok(q) => q,
                    Err((why, hidden)) => {
                        failed += 1;
                        failed_keys.insert(key);
                        let d = Diag::new(
                            "E0818",
                            o.span,
                            format!(
                                "the assertion has no bit-vector translation in `{path}`: {why}"
                            ),
                        );
                        // An unrevealed spec fn: the hint `bmb uses` reads.
                        diags.push(if hidden.is_empty() {
                            d.fix(
                                "a bit-vector sub-proof takes integers, `f64`s and `bool`s, bit operations, `+`, `-`, `*`, `/` and `%` (integers; a divisor that may be zero becomes an antecedent), the `f64` operations, comparisons, and calls of non-recursive spec fns named in `#[uses(..)]`",
                                None,
                            )
                        } else {
                            with_hint(d, hidden, false)
                        });
                        continue;
                    }
                };
                let base = format!("{}\n{}", header.join("\n"), q.base());
                let neg = q.negated_goal();
                script.push_str(&format!(
                    "; obligation {k}: {} {} (sub-proof)\n(reset)\n{base}{neg}\n(check-sat)\n",
                    o.code, o.msg
                ));
                let cache_key = cache
                    .as_ref()
                    .map(|_| ProofCache::key(&format!("{base}\n{neg}")));
                if let (Some(c), Some(ck)) = (cache.as_mut(), cache_key.as_ref())
                    && let Some((total, max, _)) = c.get(ck)
                {
                    rlimit_total += total;
                    rlimit_max = rlimit_max.max(max);
                    proved_keys.insert(key);
                    def_proved.push(key);
                    continue;
                }
                if solver.is_none() && !solver_down {
                    match Solver::start_over(cache.as_deref()) {
                        Ok(s) => solver = Some(s),
                        Err(e) => {
                            diags.push(Diag::new(
                                "E0812",
                                d.f.name.span,
                                format!("solver error: {e}"),
                            ));
                            solver_down = true;
                        }
                    }
                }
                let Some(sol) = solver.as_mut() else {
                    failed += 1;
                    continue;
                };
                let answer = sol
                    .run("(reset)")
                    .and_then(|_| sol.run(&base))
                    .and_then(|_| sol.run(&neg))
                    .and_then(|_| sol.check_sat());
                let mut used = 0;
                if answer.is_ok()
                    && let Ok(u) = sol.rlimit_used()
                {
                    used = u;
                    rlimit_total += u;
                    rlimit_max = rlimit_max.max(u);
                }
                match answer {
                    Ok(Answer::Unsat) => {
                        proved_keys.insert(key);
                        def_proved.push(key);
                        if let (Some(c), Some(ck)) = (cache.as_mut(), cache_key) {
                            c.insert(ck, used, used, 0);
                        }
                        continue;
                    }
                    Ok(Answer::Sat) => {
                        // `f64` operations are defined here, but `min` and
                        // `max` of zeros of both signs are not (G1).
                        let checked = f64_model_check(sol, &format!("{base}{neg}"));
                        let cex = match checked {
                            Ok(()) => sub_counterexample(sol, q),
                            Err(_) => String::new(),
                        };
                        let mut msg = format!("{} in `{path}`", o.msg);
                        if !cex.is_empty() {
                            msg.push_str(&format!("; counterexample: {cex}"));
                        }
                        diags.push(Diag::new("E0818", o.span, msg).fix(
                            "the sub-proof sees only the assertion's variables, each over its whole type, and no fact of the path: write what it needs into the assertion as `p ==> e`",
                            None,
                        ));
                    }
                    Ok(Answer::Unknown(why)) => {
                        let why = smt::unknown_reason(&why);
                        diags.push(
                            Diag::new(
                                "E0811",
                                o.span,
                                format!("{} in `{path}`: solver could not decide ({why})", o.msg),
                            )
                            .of_obligation(o.code),
                        );
                    }
                    Err(e) if smt::limit_reason(&e).is_some() => {
                        let why = smt::limit_reason(&e).unwrap();
                        diags.push(
                            Diag::new(
                                "E0811",
                                o.span,
                                format!("{} in `{path}`: solver could not decide ({why})", o.msg),
                            )
                            .of_obligation(o.code),
                        );
                    }
                    Err(e) => {
                        diags.push(Diag::new("E0812", o.span, format!("solver error: {e}")));
                        solver = None;
                        solver_down = true;
                    }
                }
                failed += 1;
                failed_keys.insert(key);
                continue;
            }
            let (decls, assumptions, left_out) = read_only(&enc.decls, &enc.leaf_facts, o);
            let left_names: Vec<String> = left_out
                .lines()
                .filter_map(|l| l.strip_prefix("(declare-const |"))
                .filter_map(|r| r.find('|').map(|k| format!("|{}|", &r[..k])))
                .collect();
            // The model of a failure with the constants left out
            // (`whole_model`): their facts with what those name (validity
            // instances, struct facts, revealed definitions, declarations),
            // less what the answered query already has.
            let whole =
                |sol: &mut Solver, answered: &str, more: &str, candidate: bool, decide: bool| {
                    if left_out.is_empty() {
                        return (answered.to_string(), false);
                    }
                    let lo = valid_instances(&enc.valid_defs, format!("{left_out}\n{more}"));
                    let lo = format!("{lo}\n{}", prog.struct_facts(&lo));
                    let rel = relevant_axioms(&axioms, &lo);
                    let more = format!(
                        "{}{rel}",
                        needed_decls(&spec_decls, &dts, &format!("{rel}{lo}"))
                    );
                    let more: Vec<&str> =
                        more.lines().filter(|l| !declared_in(answered, l)).collect();
                    whole_model(sol, answered, &more.join("\n"), &lo, candidate, decide)
                };
            let q = format!(
                "{}\n(assert (not {}))",
                assumptions
                    .iter()
                    .map(|a| format!("(assert {a})"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                o.goal
            );
            let q = valid_instances(&enc.valid_defs, q);
            let q = format!("{q}\n{}", prog.struct_facts(&q));
            // Only definitions the obligation can reach (DESIGN.md §4.1:
            // unrelated context is the main source of solver instability).
            let relevant = relevant_axioms(&axioms, &q);
            let relevant_text = relevant.clone();
            // Only a diagnostic names them: an obligation that is proved
            // does not have its text searched for every spec fn of the
            // program.
            let hidden_of = || {
                hidden_predicates(
                    &spec_syms,
                    &axioms,
                    &format!("{q}{relevant_text}"),
                    &d.mod_path,
                )
            };
            // The definitions in the query that hold a table.
            let tables_of = || {
                let held = |(k, ax): &&(String, String)| {
                    relevant_text.contains(k.as_str()) && ax.matches("(store ").count() >= 256
                };
                let held = spec_syms
                    .iter()
                    .filter(|(_, s)| axioms.iter().filter(held).any(|(k, _)| k.starts_with(s)));
                held.map(|(p, _)| format!("`{p}`")).collect::<Vec<_>>()
            };
            // One name for the instances of a generic spec fn.
            let hint_of = |hidden: &[(String, String)]| {
                let mut names: Vec<String> = hidden.iter().map(|(n, _)| n.clone()).collect();
                names.dedup();
                names
            };
            // Those to add to `#[uses]`: a termination proof sees no recursive
            // definition, named there or not.
            let advised = || {
                let unseen = |n: &String| {
                    d.f.kind == FnKind::Spec
                        && (t.recursive.contains_key(n)
                            || t.recursive.contains_key(&format!("{}::{n}", d.mod_path)))
                };
                let mut names = hint_of(&hidden_of());
                names.retain(|n| !unseen(n));
                names
            };
            // The executable functions whose result symbol the query holds
            // (ADR-0177): unknown but for "equal arguments, equal results".
            let results: Vec<String> = result_syms
                .iter()
                .filter(|(_, k)| q.contains(k.as_str()) || relevant.contains(k.as_str()))
                .map(
                    |(p, _)| match p.strip_prefix(&format!("{}::", d.mod_path)) {
                        Some(local) if !local.contains("::") => local.to_string(),
                        _ => p.clone(),
                    },
                )
                .collect();
            // Only the spec fns the query mentions are declared: an unrelated spec fn does not change the query text.
            let used = needed_decls(&spec_decls, &dts, &format!("{relevant}{decls}\n{q}"));
            let base = format!("{prefix}{used}{relevant}{decls}");
            // The probe (ADR-0067): every leaf definition a macro, under a
            // small share of the limit. The same meaning, so its `unsat` is a
            // proof and its `sat` a model; undecided, the full query decides.
            let probe = probe_base(
                &axioms,
                &q,
                &relevant_text,
                &spec_decls,
                &dts,
                &prefix,
                &decls,
                Forms::Probe,
            );
            let probe_limit = probe_limit();
            // In the script, the probe comes just before the full query.
            let probe_script = probe.as_ref().map_or(String::new(), |pb| {
                format!(
                    "; probe of obligation {k}: {} {}\n(reset)\n{pb}\n{probe_limit}\n{q}\n(check-sat)\n",
                    o.code, o.msg
                )
            });
            let key = (o.code, o.span.file, o.span.lo, o.span.hi);
            let cache_key = cache
                .as_ref()
                .map(|_| ProofCache::key(&format!("{base}\n{q}")));
            // The ground-instance retry of an obligation: the same text
            // whether it runs or comes from the proof cache.
            let ground = |parts: &[AxiomParts], q: &str| {
                let (inst, complete) = ground_instances(parts, q, 3);
                let inst = format!("{inst}{}", prog.struct_facts(&inst));
                if inst.is_empty() {
                    return None;
                }
                let used = needed_decls(&spec_decls, &dts, &format!("{decls}\n{inst}{q}"));
                Some((format!("{prefix}{used}{decls}"), inst, complete))
            };
            let retry_script = |q: &str| ground(&axiom_parts, q);
            // Bit operations abstracted (ADR-0048 §4): their range facts
            // decide most obligations, and the solver does not bit-blast a
            // definition it does not need. It is tried first; proved there is
            // proved, anything else goes on to the exact query. With
            // quantified definitions their ground instances stand in for them
            // (as in the retry, sound for a proof): Z3's model-based
            // instantiation did not finish there.
            let abstracted = if q.contains("(bv2nat ") {
                let (head, body) = match retry_script(&q) {
                    Some((head, inst, _)) if !axiom_parts.is_empty() => {
                        (head, format!("{inst}{q}"))
                    }
                    _ => (base.clone(), q.clone()),
                };
                abstract_bits(&head, &body).map(|aq| (head, aq))
            } else {
                None
            };
            match &abstracted {
                Some((head, aq)) => script.push_str(&format!(
                    "; obligation {k}: {} {} (bit operations abstracted)\n(reset)\n{head}\n{aq}\n(check-sat)\n{probe_script}; exact query of obligation {k}\n(reset)\n{base}\n{q}\n(check-sat)\n",
                    o.code, o.msg
                )),
                None => script.push_str(&format!(
                    "{probe_script}; obligation {k}: {} {}\n(reset)\n{base}\n{q}\n(check-sat)\n",
                    o.code, o.msg
                )),
            }
            if let (Some(c), Some(ck)) = (cache.as_mut(), cache_key.as_ref())
                && let Some((total, max, stages)) = c.get(ck)
            {
                rlimit_total += total;
                rlimit_max = rlimit_max.max(max);
                if stages != 0
                    && let Some((head, inst, _)) = retry_script(&q)
                {
                    if stages & cache::EARLY_RETRY != 0 {
                        script.push_str(&early_retry_text(k, &head, &probe_limit, &inst, &q));
                    }
                    if stages & cache::LATE_RETRY != 0 {
                        script.push_str(&format!(
                            "; retry of obligation {k} with ground instances\n(reset)\n{head}\n{inst}{q}\n(check-sat)\n"
                        ));
                    }
                }
                proved_keys.insert(key);
                def_proved.push(key);
                continue;
            }
            if solver.is_none() && !solver_down {
                match Solver::start_over(cache.as_deref()) {
                    Ok(s) => solver = Some(s),
                    Err(e) => {
                        diags.push(Diag::new(
                            "E0812",
                            d.f.name.span,
                            format!("solver error: {e}"),
                        ));
                        solver_down = true;
                    }
                }
            }
            let Some(sol) = solver.as_mut() else {
                failed += 1;
                continue;
            };
            let total_before = rlimit_total;
            // A proof the backstop shaped (a query it ended) is not stored.
            let ended = sol.timeouts();
            // The largest single run of this obligation (`rlimit_max`).
            let mut ob_max = 0;
            // The retries that ran (`cache::EARLY_RETRY`, `cache::LATE_RETRY`).
            let mut stages = 0u8;
            let mut proved_abstract = None;
            if let Some((head, aq)) = &abstracted {
                let a = sol
                    .run("(reset)")
                    .and_then(|_| sol.run(head))
                    .and_then(|_| sol.run(aq))
                    .and_then(|_| sol.check_sat());
                if a.is_ok()
                    && let Ok(used) = sol.rlimit_used()
                {
                    rlimit_total += used;
                    rlimit_max = rlimit_max.max(used);
                    ob_max = ob_max.max(used);
                }
                if matches!(a, Ok(Answer::Unsat)) {
                    proved_abstract = Some(a);
                }
            }
            // What the solver holds when it answers (the model's query).
            let mut answered = format!("{base}\n{q}");
            let mut probed = None;
            if proved_abstract.is_none()
                && let Some(pb) = &probe
            {
                let a = sol
                    .run("(reset)")
                    .and_then(|_| sol.run(pb))
                    .and_then(|_| sol.run(&probe_limit))
                    .and_then(|_| sol.run(&q))
                    .and_then(|_| sol.check_sat());
                if a.is_ok()
                    && let Ok(used) = sol.rlimit_used()
                {
                    rlimit_total += used;
                    rlimit_max = rlimit_max.max(used);
                    ob_max = ob_max.max(used);
                }
                if matches!(a, Ok(Answer::Unsat | Answer::Sat)) {
                    answered = format!("{pb}\n{q}");
                    probed = Some(a);
                }
            }
            // The probe undecided with quantified definitions: the
            // ground-instance retry at the probe's share before the full query. Its answers count as in the late retry below
            // (`unsat` proves, `sat` refutes when the instances are complete);
            // a false obligation's cheap counterexample no longer waits for
            // the full query to exhaust its limit.
            if proved_abstract.is_none()
                && probed.is_none()
                && probe.is_some()
                && !axiom_parts.is_empty()
                && let Some((head, inst, complete)) = retry_script(&q)
            {
                stages |= cache::EARLY_RETRY;
                script.push_str(&early_retry_text(k, &head, &probe_limit, &inst, &q));
                let a = sol
                    .run("(reset)")
                    .and_then(|_| sol.run(&head))
                    .and_then(|_| sol.run(&probe_limit))
                    .and_then(|_| sol.run(&format!("{inst}{q}")))
                    .and_then(|_| sol.check_sat());
                if a.is_ok()
                    && let Ok(used) = sol.rlimit_used()
                {
                    rlimit_total += used;
                }
                match a {
                    Ok(Answer::Unsat) => probed = Some(a),
                    Ok(Answer::Sat) if complete => {
                        answered = format!("{head}\n{inst}{q}");
                        probed = Some(a);
                    }
                    _ => {}
                }
            }
            // The full query of an obligation with a ground-instance retry
            // stops at a share of the limit (`FULL_SHARE`): the retry comes
            // next, and the full query at the whole limit after it.
            let mut lowered = false;
            let mut answer = match proved_abstract.or(probed) {
                Some(a) => a,
                None => {
                    lowered = !axiom_parts.is_empty() && retry_script(&q).is_some();
                    let limit = if lowered { full_limit() } else { String::new() };
                    let answer = sol
                        .run("(reset)")
                        .and_then(|_| sol.run(&base))
                        .and_then(|_| sol.run(&limit))
                        .and_then(|_| sol.run(&q))
                        .and_then(|_| sol.check_sat());
                    if answer.is_ok()
                        && let Ok(used) = sol.rlimit_used()
                    {
                        rlimit_total += used;
                        rlimit_max = rlimit_max.max(used);
                        ob_max = ob_max.max(used);
                    }
                    answer
                }
            };
            // Undecided with quantified definitions: retry quantifier-free with
            // ground instances (sound for both answers, see `ground_instances`).
            if undecided(&answer)
                && !axiom_parts.is_empty()
                && let Some((head, inst, complete)) = retry_script(&q)
            {
                script.push_str(&format!(
                        "; retry of obligation {k} with ground instances\n(reset)\n{head}\n{inst}{q}\n(check-sat)\n"
                    ));
                stages |= cache::LATE_RETRY;
                let ask = |sol: &mut Solver| {
                    sol.run("(reset)")
                        .and_then(|_| sol.run(&head))
                        .and_then(|_| sol.run(&format!("{inst}{q}")))
                        .and_then(|_| sol.check_sat())
                };
                let mut retry = ask(sol);
                if retry.is_ok()
                    && let Ok(used) = sol.rlimit_used()
                {
                    rlimit_total += used;
                }
                // The full query stopped at its share and the retry is
                // undecided: the full query at the whole limit (one that
                // answered `unknown` below its share answers the same
                // there). Still undecided, the retry
                // is asked again when it had answered, so the solver holds
                // what a diagnostic reads of it (a candidate model).
                if lowered
                    && at_rlimit(&answer)
                    && !matches!(retry, Ok(Answer::Unsat))
                    && !(complete && matches!(retry, Ok(Answer::Sat)))
                {
                    let again = sol
                        .run("(reset)")
                        .and_then(|_| sol.run(&base))
                        .and_then(|_| sol.run(&q))
                        .and_then(|_| sol.check_sat());
                    if again.is_ok()
                        && let Ok(used) = sol.rlimit_used()
                    {
                        rlimit_total += used;
                        rlimit_max = rlimit_max.max(used);
                        ob_max = ob_max.max(used);
                    }
                    answer = again;
                    if undecided(&answer) && retry.is_ok() {
                        retry = ask(sol);
                        if retry.is_ok()
                            && let Ok(used) = sol.rlimit_used()
                        {
                            rlimit_total += used;
                        }
                    }
                }
                match retry {
                    _ if !undecided(&answer) => {}
                    Ok(Answer::Unsat) => answer = retry,
                    Ok(Answer::Sat) if complete => {
                        answer = retry;
                        answered = format!("{head}\n{inst}{q}");
                    }
                    // After `unknown` the solver held a candidate model
                    // and now holds this one; after a limit ended the query
                    // the limit stays the reason.
                    Ok(Answer::Sat) if answer.is_ok() => {
                        answer = Ok(Answer::Unknown(
                            "a model exists for the instantiated definitions only".into(),
                        ))
                    }
                    _ => {}
                }
            }
            // Undecided: a search within small bounds (ADR-0108 §1). Its
            // model is a counterexample of the obligation itself; without
            // one, the diagnostic says how far it looked.
            let mut bounded_none = false;
            let mut bounded_found = false;
            let mut left_bounds = String::new();
            if undecided(&answer) && bounded_search() {
                // The bounds of the constants the query declares; those of
                // the constants left out go to the model with them.
                let all = bound_terms(&shown_inputs(&enc.inputs, o));
                let (inside, outside): (Vec<String>, Vec<String>) =
                    all.into_iter().partition(|b| !names_any(b, &left_names));
                let bounds: String = inside.iter().map(|t| format!("(assert {t})\n")).collect();
                left_bounds = outside.iter().map(|t| format!("(assert {t})\n")).collect();
                if !bounds.is_empty() {
                    script.push_str(&format!(
                        "; bounded search of obligation {k}\n(reset)\n{base}\n{}\n{q}\n{bounds}(check-sat)\n",
                        bounded_limit()
                    ));
                    let b = sol
                        .run("(reset)")
                        .and_then(|_| sol.run(&base))
                        .and_then(|_| sol.run(&bounded_limit()))
                        .and_then(|_| sol.run(&format!("{q}\n{bounds}")))
                        .and_then(|_| sol.check_sat());
                    if b.is_ok()
                        && let Ok(used) = sol.rlimit_used()
                    {
                        rlimit_total += used;
                    }
                    match b {
                        Ok(Answer::Sat) => {
                            answer = b;
                            answered = format!("{base}\n{q}\n{bounds}");
                            bounded_found = true;
                        }
                        Ok(Answer::Unsat) => {
                            // "No counterexample within the bounds" only when
                            // some input within them reaches the obligation:
                            // the assumptions and the bounds, without the
                            // goal, must be satisfiable (else it is vacuous).
                            let dom = assumptions
                                .iter()
                                .map(|a| format!("(assert {a})"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            let dom = valid_instances(&enc.valid_defs, dom);
                            let dom = format!("{dom}\n{}", prog.struct_facts(&dom));
                            // Only the definitions the assumptions reach, in
                            // the forms of a satisfiability check (ADR-0072):
                            // the goal's quantified definitions would leave a
                            // model search undecided.
                            let dom_rel = relevant_axioms(&axioms, &dom);
                            let dom_base = probe_base(
                                &axioms,
                                &dom,
                                &dom_rel,
                                &spec_decls,
                                &dts,
                                &prefix,
                                &decls,
                                Forms::SatProbe,
                            )
                            .unwrap_or_else(|| {
                                let used = needed_decls(
                                    &spec_decls,
                                    &dts,
                                    &format!("{dom_rel}{decls}\n{dom}"),
                                );
                                format!("{prefix}{used}{dom_rel}{decls}")
                            });
                            script.push_str(&format!(
                                "; bounded domain of obligation {k}\n(reset)\n{dom_base}\n{}\n{dom}\n{bounds}(check-sat)\n",
                                bounded_limit()
                            ));
                            let reach = sol
                                .run("(reset)")
                                .and_then(|_| sol.run(&dom_base))
                                .and_then(|_| sol.run(&bounded_limit()))
                                .and_then(|_| sol.run(&format!("{dom}\n{bounds}")))
                                .and_then(|_| sol.check_sat());
                            if reach.is_ok()
                                && let Ok(used) = sol.rlimit_used()
                            {
                                rlimit_total += used;
                            }
                            bounded_none = matches!(reach, Ok(Answer::Sat));
                        }
                        _ => {}
                    }
                }
            }
            // A model of the query is a counterexample when the facts the
            // query left out can hold with it. When they cannot, the whole
            // query is unsatisfiable and the obligation holds (ADR-0191).
            // The model of a search within bounds is under those bounds,
            // which says nothing of the whole query.
            let mut whole_text = None;
            let mut by_left_out = false;
            if matches!(answer, Ok(Answer::Sat)) && !bounded_found && !left_out.is_empty() {
                let (text, refuted) = whole(sol, &answered, "", false, true);
                if refuted {
                    if let Ok(used) = sol.rlimit_used() {
                        rlimit_total += used;
                        rlimit_max = rlimit_max.max(used);
                        ob_max = ob_max.max(used);
                    }
                    script.push_str(&format!(
                        "; whole query of obligation {k}\n(reset)\n{text}\n(check-sat)\n"
                    ));
                    answer = Ok(Answer::Unsat);
                    by_left_out = true;
                } else {
                    whole_text = Some(text);
                }
            }
            failed += 1;
            if matches!(answer, Ok(Answer::Unsat)) {
                proved_keys.insert(key);
                def_proved.push(key);
                // The key of the proof cache is the text of the query, which
                // does not hold the facts left out.
                if let (Some(c), Some(ck)) = (cache.as_mut(), cache_key)
                    && sol.timeouts() == ended
                    && !by_left_out
                {
                    c.insert(ck, rlimit_total - total_before, ob_max, stages);
                }
            } else {
                failed_keys.insert(key);
            }
            match answer {
                Ok(Answer::Unsat) => failed -= 1,
                Ok(Answer::Sat) => {
                    let answered = match whole_text {
                        Some(text) => text,
                        None => {
                            whole(
                                sol,
                                &answered,
                                if bounded_found { &left_bounds } else { "" },
                                false,
                                false,
                            )
                            .0
                        }
                    };
                    // An `f64` model is shown only when IEEE arithmetic
                    // agrees with it (G1), else one is searched for with
                    // IEEE arithmetic (ADR-0061 §5).
                    let confirmed = match f64_model_check(sol, &answered) {
                        Ok(()) => Ok(()),
                        Err(why) => {
                            let exact = f64_interpreted(&answered);
                            let a = sol
                                .run("(reset)")
                                .and_then(|_| sol.run(&exact))
                                .and_then(|_| sol.check_sat());
                            match a {
                                Ok(Answer::Sat) => f64_model_check(sol, &exact),
                                Ok(Answer::Unsat) => Err(
                                    "it holds with IEEE 754 arithmetic, which only `by (bit_vector)` uses"
                                        .to_string(),
                                ),
                                _ => Err(why),
                            }
                        }
                    };
                    match confirmed {
                        Ok(()) => {
                            let hidden = hidden_of();
                            let hint: Vec<String> = hint_of(&hidden);
                            let shown = shown_inputs(&enc.inputs, o);
                            let cex = counterexample(sol, &shown, t);
                            let mut msg = format!("{} in `{path}`", o.msg);
                            // A spec fn seen only by name has the values the
                            // model gives it: the inputs are a counterexample
                            // under those (ADR-0161). A contract comparison
                            // says it in its own words.
                            let refining = REFINE.with(|r| r.borrow().is_some());
                            if !cex.is_empty()
                                && (!hidden.is_empty() || !results.is_empty())
                                && !refining
                            {
                                let ticked: Vec<String> = hint
                                    .iter()
                                    .map(|h| format!("`{h}`"))
                                    .chain(results.iter().map(|r| format!("the result of `{r}`")))
                                    .collect();
                                msg.push_str(&format!(
                                    "; counterexample with {} unknown: {cex}",
                                    ticked.join(", ")
                                ));
                                let inst = retry_script(&q).map(|r| r.1).unwrap_or_default();
                                let assumed = assumed_values(
                                    sol, &answered, &inst, &hidden, &layouts, &shown, t,
                                );
                                if !assumed.is_empty() {
                                    msg.push_str(&format!(", assuming {}", assumed.join(", ")));
                                }
                            } else if !cex.is_empty() {
                                msg.push_str(&format!("; counterexample: {cex}"));
                            }
                            if !cex.is_empty() && !bounded_found && !refining {
                                msg.push_str(&outside(sol, &axiom_parts, &q, ground, &prog, false));
                            }
                            if bounded_found {
                                msg.push_str(&format!(
                                    " (found by the search within |integers| <= {BOUND}, lengths <= {BOUND_LEN}, after the solver could not decide)"
                                ));
                            }
                            let d = with_hint(Diag::new(o.code, o.span, msg), &advised(), false);
                            let d = with_range(with_results(d, &results), o.code);
                            // A slice off the boundaries (ADR-0050 §2): the guard that proves it.
                            diags.push(if d.fix.is_none() && o.code == "E0820" {
                                d.fix(
                                    "check `s.is_char_boundary(a) && s.is_char_boundary(b) && a <= b` before `&s[a..b]`, or require it",
                                    None,
                                )
                            } else if d.fix.is_none() && cex.is_empty() {
                                d.fix(no_inputs_help(o.code), None)
                            } else {
                                d
                            });
                        }
                        Err(why) => diags.push(f64_undecided(o, path, &why)),
                    }
                }
                Ok(Answer::Unknown(why)) => {
                    let why = smt::unknown_reason(&why);
                    let mut msg = format!("{} in `{path}`: solver could not decide ({why})", o.msg);
                    let answered = whole(sol, &answered, "", true, false).0;
                    // Z3 often keeps a candidate model; show it, marked as
                    // unconfirmed (and only when its `f64` values are IEEE's).
                    let cex = match f64_model_check(sol, &answered) {
                        Ok(()) => counterexample(sol, &shown_inputs(&enc.inputs, o), t),
                        Err(_) => String::new(),
                    };
                    if !cex.is_empty() {
                        msg.push_str(&format!("; unconfirmed counterexample: {cex}"));
                    }
                    if !REFINE.with(|r| r.borrow().is_some()) {
                        msg.push_str(&outside(sol, &axiom_parts, &q, ground, &prog, true));
                    }
                    let mut d = Diag::new("E0811", o.span, msg).of_obligation(o.code);
                    if bounded_none {
                        d.bounded = Some((BOUND, BOUND_LEN));
                    }
                    let nonlinear = has_nonlinear_product(&format!("{q}{relevant_text}"));
                    let d = with_range(with_hint(d, &advised(), nonlinear), o.code);
                    diags.push(with_tables(d, &tables_of()));
                }
                // The resource limit can also stop a command before `check-sat`.
                Err(e) if smt::limit_reason(&e).is_some() => {
                    let why = smt::limit_reason(&e).unwrap();
                    let mut d = Diag::new(
                        "E0811",
                        o.span,
                        format!("{} in `{path}`: solver could not decide ({why})", o.msg),
                    )
                    .of_obligation(o.code);
                    if bounded_none {
                        d.bounded = Some((BOUND, BOUND_LEN));
                    }
                    diags.push(with_tables(d, &tables_of()));
                }
                Err(e) => {
                    diags.push(Diag::new("E0812", o.span, format!("solver error: {e}")));
                    solver = None;
                    solver_down = true;
                }
            }
        }
        stopped = stop_at_failure && failed > 0;
        let backstop = solver.as_mut().map_or(0, |s| s.take_timeouts());
        let status = FnStatus {
            path: path.clone(),
            obligations: enc.obls.len(),
            failed,
            trust: Trust::Proved,
            rlimit_total,
            rlimit_max,
            backstop,
        };
        let touches = crate::touch::end(&script);
        let field_reads = fields_read(&script, &enc.roots, &prog);
        let root_types = root_types(&enc.roots, &script);
        if let (Some(rec), Some(k)) = (&touches, &keyer) {
            // What the script's symbols can go through, with a bound leaf
            // tried from the spec fns the script names alone.
            let named = fields_read_by(&script, &enc.roots, &prog, prog.param_roots_in(&script));
            crate::touch::write(path, rec, k, &field_reads, &named, &root_types, t);
        }
        if let Some(s) = incr.as_mut() {
            s.stats.encoded.push(path.clone());
            if let Some(h) = &hit {
                s.proof_audit(h, &status, &def_proved, &script);
            }
            if !t.may_untrusted.contains(path)
                && let Some(k) = &keyer
            {
                s.proof_record(
                    &status,
                    d.f,
                    &def_proved,
                    &script,
                    k,
                    &field_reads,
                    &root_types,
                );
            }
        }
        statuses.push(status);
        scripts.insert(path.clone(), script);
    }
    let proven = proved_keys.difference(&failed_keys).cloned().collect();
    Outcome {
        statuses,
        proven,
        scripts,
        vacuous,
        reach_cost,
        checked: BTreeSet::new(),
        assumed_obligations: BTreeMap::new(),
    }
}

/// Query `q` (assertions) with each ground bit operation term
/// `(bv2nat ..)` replaced by an integer constant `|bv#n|` (the same term by
/// the same constant), declared first; `None` when `q` has none. Facts about
/// a term stay as facts about its constant, and only its bitvector
/// definition is dropped, so the abstracted query is weaker: unsatisfiable
/// means the obligation holds (ADR-0048 §4). A term under a quantifier that
/// mentions a bound variable is kept as it is (a constant cannot stand for
/// it). Terms that compute the same thing in different notation are related
/// by congruence facts (`bit_congruences`; `head` declares the constants).
fn abstract_bits(head: &str, q: &str) -> Option<String> {
    use smt::Sexp::{Atom, List};
    fn mentions(e: &smt::Sexp, bound: &[String]) -> bool {
        match e {
            Atom(a) => bound.contains(a),
            List(xs) => xs.iter().any(|x| mentions(x, bound)),
        }
    }
    fn walk(e: &smt::Sexp, bound: &mut Vec<String>, names: &mut Vec<String>) -> smt::Sexp {
        let List(xs) = e else { return e.clone() };
        let head = match xs.first() {
            Some(Atom(h)) => h.as_str(),
            _ => "",
        };
        match head {
            "bv2nat" if !mentions(e, bound) => {
                let text = smt::print(e);
                let k = match names.iter().position(|n| *n == text) {
                    Some(k) => k,
                    None => {
                        names.push(text);
                        names.len() - 1
                    }
                };
                Atom(format!("|bv#{k}|"))
            }
            "forall" | "exists" | "let" if xs.len() == 3 => {
                let List(bs) = &xs[1] else { return e.clone() };
                let vars: Vec<String> = bs
                    .iter()
                    .filter_map(|b| match b {
                        List(p) => match p.first() {
                            Some(Atom(v)) => Some(v.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                // `let` binds over its body only.
                let binders = if head == "let" {
                    List(
                        bs.iter()
                            .map(|b| match b {
                                List(p) if p.len() == 2 => {
                                    List(vec![p[0].clone(), walk(&p[1], bound, names)])
                                }
                                other => other.clone(),
                            })
                            .collect(),
                    )
                } else {
                    xs[1].clone()
                };
                let n = bound.len();
                bound.extend(vars);
                let body = walk(&xs[2], bound, names);
                bound.truncate(n);
                List(vec![xs[0].clone(), binders, body])
            }
            _ => List(xs.iter().map(|x| walk(x, bound, names)).collect()),
        }
    }
    if !q.contains("(bv2nat ") {
        return None;
    }
    let mut names = Vec::new();
    let mut out = String::new();
    let mut cmds = Vec::new();
    for c in smt::split_commands(q) {
        let e = smt::parse(&c)?;
        out.push_str(&smt::print(&walk(&e, &mut Vec::new(), &mut names)));
        out.push('\n');
        cmds.push(e);
    }
    if names.is_empty() {
        return None;
    }
    // The congruences go through the same abstraction: their terms are
    // among `names`, and their leaf values may add more.
    let terms = names.clone();
    for fact in bit_congruences(head, &cmds, &terms) {
        let e = smt::parse(&fact)?;
        out.push_str(&smt::print(&walk(&e, &mut Vec::new(), &mut names)));
        out.push('\n');
    }
    let decls: String = (0..names.len())
        .map(|k| format!("(declare-const |bv#{k}| Int)\n"))
        .collect();
    Some(format!("{decls}{out}"))
}

/// Congruence facts (assertions) between the abstracted ground terms
/// `terms` (each a `(bv2nat ..)`) of the query `cmds` that apply the same
/// operations to the same values written differently. Code
/// names each operand of a bit operation by a bitvector constant with a
/// stated value (`Enc::operand_bv`: `(= (bv2nat |'bv@k|) v)` on its path), a
/// specification converts its operand (`((_ int2bv w) v)`), and a literal is
/// a bitvector numeral. Without these facts the abstraction gives the
/// code's `x ^ k` and a specification's `x ^ k` two unrelated constants,
/// and only the exact query relates them, through `int2bv`, which Z3 did not
/// finish for one 32-bit `^` (rlimit 5000000).
///
/// Two terms whose trees agree once each leaf is read as its width and its
/// value (a constant's stated value; in a value, terms are read the same
/// way) get `(=> (and (= a1 b1) ..) (= t1 t2))` over the leaves that
/// differ. A leaf's side is `(bv2nat c)` for a constant `c`, `v` for
/// `((_ int2bv w) v)` (`(mod v 2^w)` against a constant whose stated value
/// is the two's complement form, `bv_value`) and `n` for a numeral. Each
/// fact holds in every model: `bv2nat` is one-to-one on a width, a value
/// equal to a `bv2nat` is in range, where `int2bv` inverts it, and
/// `(mod v 2^w)` is the `bv2nat` of `((_ int2bv w) v)`. So the abstracted
/// query with them stays weaker than the exact query (ADR-0048 §4).
fn bit_congruences(head: &str, cmds: &[smt::Sexp], terms: &[String]) -> Vec<String> {
    use smt::Sexp::{Atom, List};
    let mut width: BTreeMap<String, u32> = BTreeMap::new();
    for c in smt::split_commands(head) {
        if let Some(List(xs)) = smt::parse(&c)
            && let [Atom(d), Atom(name), List(sort)] = xs.as_slice()
            && d == "declare-const"
            && name.starts_with("|'bv@")
            && let [Atom(u), Atom(bv), Atom(w)] = sort.as_slice()
            && u == "_"
            && bv == "BitVec"
            && let Ok(w) = w.parse()
        {
            width.insert(name.clone(), w);
        }
    }
    // The stated value of each constant (one per constant, `operand_bv`).
    fn defs(e: &smt::Sexp, out: &mut BTreeMap<String, smt::Sexp>) {
        let List(xs) = e else { return };
        if let [Atom(eq), List(l), v] = xs.as_slice()
            && eq == "="
            && let [Atom(b), Atom(c)] = l.as_slice()
            && b == "bv2nat"
            && c.starts_with("|'bv@")
        {
            out.entry(c.clone()).or_insert_with(|| v.clone());
        }
        for x in xs {
            defs(x, out);
        }
    }
    let mut value: BTreeMap<String, smt::Sexp> = BTreeMap::new();
    for c in cmds {
        defs(c, &mut value);
    }
    let cx = Congr { width, value };
    // The terms and the terms nested in them (a specification's `(a ^ b) |
    // c` converts the inner term's value), inner ones first.
    fn nested(e: &smt::Sexp, seen: &mut BTreeSet<String>, out: &mut Vec<smt::Sexp>) {
        let List(xs) = e else { return };
        for x in xs {
            nested(x, seen, out);
        }
        if matches!(xs.first(), Some(Atom(h)) if h == "bv2nat") && seen.insert(smt::print(e)) {
            out.push(e.clone());
        }
    }
    let mut all = Vec::new();
    let mut seen = BTreeSet::new();
    for t in terms {
        if let Some(e) = smt::parse(t) {
            nested(&e, &mut seen, &mut all);
        }
    }
    // Terms by their reading; the first of each reading is the one the
    // others are equated with. The firsts of different readings of one
    // shape (the tree with each leaf read as its width only) are related
    // pairwise, under the equality of the leaves that differ
    // (a table entry `t[i]` and the spec fn value it equals,
    // `byte(i, 0)`, are different leaves of one `^`).
    let mut first: BTreeMap<String, smt::Sexp> = BTreeMap::new();
    let mut shapes: BTreeMap<String, Vec<smt::Sexp>> = BTreeMap::new();
    let mut facts = Vec::new();
    let fact = |a: &smt::Sexp, b: &smt::Sexp, facts: &mut Vec<String>| {
        let mut eqs = Vec::new();
        if !cx.leaf_pairs(a, b, &mut eqs) {
            return;
        }
        let ante = match eqs.len() {
            0 => "true".to_string(),
            1 => eqs[0].clone(),
            _ => format!("(and {})", eqs.join(" ")),
        };
        facts.push(format!(
            "(assert (=> {ante} (= {} {})))",
            smt::print(a),
            smt::print(b)
        ));
    };
    for e in all {
        let List(xs) = &e else { continue };
        let Some(bv) = xs.get(1) else { continue };
        // A constant's own `bv2nat` is a leaf's value, not an operation.
        if cx.leaf(bv).is_some() {
            continue;
        }
        let Some(key) = cx.read(&e, true) else {
            continue;
        };
        match first.get(&key) {
            None => {
                if let Some(shape) = cx.read(&e, false) {
                    let reps = shapes.entry(shape).or_default();
                    if reps.len() < MAX_SHAPE_PAIRS {
                        for r in reps.iter() {
                            fact(r, &e, &mut facts);
                        }
                        reps.push(e.clone());
                    }
                }
                first.insert(key, e);
            }
            Some(f) => fact(f, &e, &mut facts),
        }
    }
    facts
}

/// The most terms of one shape `bit_congruences` relates pairwise.
const MAX_SHAPE_PAIRS: usize = 64;

/// The reading of bitvector terms behind `bit_congruences`.
struct Congr {
    /// Width of each operand constant.
    width: BTreeMap<String, u32>,
    /// Stated value of each operand constant.
    value: BTreeMap<String, smt::Sexp>,
}

/// The kind of a bitvector leaf.
enum BvLeaf {
    /// A code operand constant; `signed` when its stated value is the two's
    /// complement form `(ite (< v 0) (+ v 2^w) v)` (the leaf's value is `v`).
    Const { name: String, signed: bool },
    /// `((_ int2bv w) v)`.
    Conv,
    /// `(_ bvN w)`.
    Num,
}

impl Congr {
    /// `e` as a leaf: its kind, width and value.
    fn leaf(&self, e: &smt::Sexp) -> Option<(BvLeaf, u32, smt::Sexp)> {
        use smt::Sexp::{Atom, List};
        let is = |e: &smt::Sexp, s: &str| matches!(e, Atom(a) if a == s);
        match e {
            Atom(a) if a.starts_with("|'bv@") => {
                let w = *self.width.get(a)?;
                let v = self.value.get(a)?;
                // `bv_value` of a signed operand.
                if let List(xs) = v
                    && let [ite, List(c), List(p), x] = xs.as_slice()
                    && is(ite, "ite")
                    && c.len() == 3
                    && is(&c[0], "<")
                    && c[1] == *x
                    && is(&c[2], "0")
                    && p.len() == 3
                    && is(&p[0], "+")
                    && p[1] == *x
                    && is(&p[2], &num(1i128 << w))
                {
                    let name = a.clone();
                    return Some((BvLeaf::Const { name, signed: true }, w, x.clone()));
                }
                let name = a.clone();
                Some((
                    BvLeaf::Const {
                        name,
                        signed: false,
                    },
                    w,
                    v.clone(),
                ))
            }
            List(xs) => match xs.as_slice() {
                [List(f), v] if f.len() == 3 && is(&f[0], "_") && is(&f[1], "int2bv") => {
                    let Atom(w) = &f[2] else { return None };
                    Some((BvLeaf::Conv, w.parse().ok()?, v.clone()))
                }
                [u, Atom(n), Atom(w)] if is(u, "_") && n.starts_with("bv") => {
                    let n: i128 = n[2..].parse().ok()?;
                    Some((BvLeaf::Num, w.parse().ok()?, Atom(num(n))))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The reading of a bitvector term: leaves as width and read value (as
    /// width alone without `values`: the term's shape), operations as they
    /// are. `None` for a form this does not know.
    fn read_bv(&self, e: &smt::Sexp, values: bool) -> Option<String> {
        use smt::Sexp::{Atom, List};
        if let Some((_, w, v)) = self.leaf(e) {
            if !values {
                return Some(format!("[{w}]"));
            }
            return Some(format!("[{w} {}]", self.read(&v, true)?));
        }
        let List(xs) = e else { return None };
        let Some(Atom(op)) = xs.first() else {
            return None;
        };
        // A bit-vector operation, or a bit method's named function
        // (`subproof::helper_def`).
        if !(op.starts_with("bv") || op.starts_with("bmb_")) || xs.len() < 2 {
            return None;
        }
        let args: Option<Vec<String>> = xs[1..].iter().map(|x| self.read_bv(x, values)).collect();
        Some(format!("({op} {})", args?.join(" ")))
    }

    /// The reading of an integer term: each `(bv2nat t)` in it by the
    /// reading of `t`, everything else as it is.
    fn read(&self, e: &smt::Sexp, values: bool) -> Option<String> {
        use smt::Sexp::{Atom, List};
        match e {
            Atom(a) => Some(a.clone()),
            List(xs) => {
                if let [Atom(b), t] = xs.as_slice()
                    && b == "bv2nat"
                {
                    return Some(format!("(bv2nat {})", self.read_bv(t, values)?));
                }
                let parts: Option<Vec<String>> = xs.iter().map(|x| self.read(x, values)).collect();
                Some(format!("({})", parts?.join(" ")))
            }
        }
    }

    /// The integer side of a leaf against the leaf `other` it is paired with.
    fn side(mine: &(BvLeaf, u32, smt::Sexp), other: &BvLeaf) -> String {
        match (mine, other) {
            ((BvLeaf::Const { name, .. }, _, _), _) => format!("(bv2nat {name})"),
            ((_, w, v), BvLeaf::Const { signed: true, .. }) => {
                format!("(mod {} {})", smt::print(v), num(1i128 << w))
            }
            ((_, _, v), _) => smt::print(v),
        }
    }

    /// The equalities of the leaves where two terms of the same reading
    /// differ; false when their shapes do not match.
    fn leaf_pairs(&self, a: &smt::Sexp, b: &smt::Sexp, eqs: &mut Vec<String>) -> bool {
        use smt::Sexp::List;
        if a == b {
            return true;
        }
        match (self.leaf(a), self.leaf(b)) {
            (Some(la), Some(lb)) => {
                let x = Self::side(&la, &lb.0);
                let y = Self::side(&lb, &la.0);
                if x != y {
                    eqs.push(format!("(= {x} {y})"));
                }
                true
            }
            (None, None) => match (a, b) {
                (List(xs), List(ys))
                    if xs.len() == ys.len() && !xs.is_empty() && xs[0] == ys[0] =>
                {
                    xs[1..]
                        .iter()
                        .zip(&ys[1..])
                        .all(|(x, y)| self.leaf_pairs(x, y, eqs))
                }
                _ => false,
            },
            _ => false,
        }
    }
}

/// A spec fn's definition, kept apart for ground instantiation.
#[derive(Clone)]
struct AxiomParts {
    sym: String,
    /// Bound parameter symbols, in application order.
    params: Vec<String>,
    /// Their binders `(p sort)`, in the same order.
    binders: Vec<String>,
    guard: String,
    body: String,
    /// The sort of the function's value.
    sort: String,
    /// A recursive definition is instantiated at applications outside
    /// quantifiers only (ADR-0075).
    recursive: bool,
}

/// The bounds a definition's guard puts on its parameters, each a comparison
/// with the name of the parameter. None of a recursive definition, which
/// need not have a meaning outside its types.
fn param_bounds(p: &AxiomParts) -> Vec<(String, String)> {
    fn walk(e: &smt::Sexp, out: &mut Vec<(String, String)>) {
        let smt::Sexp::List(xs) = e else { return };
        let text = smt::print(e);
        match &xs[0] {
            smt::Sexp::Atom(a) if a == "and" => xs.iter().for_each(|x| walk(x, out)),
            smt::Sexp::Atom(a) if a == "<=" => {
                if let Some((name, _)) = text.split_once("!p") {
                    out.push((name.rsplit('|').next().unwrap().to_string(), text));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(e) = smt::parse(&p.guard).filter(|_| !p.recursive) {
        walk(&e, &mut out);
    }
    out
}

/// What a counterexample does not show by its inputs: outside the type of a
/// parameter nothing is known of a spec fn. When the obligation `q` is
/// proved once the bounds of some parameters are dropped from the
/// definitions, so that these hold for every integer, the failure rests on
/// an application out there. The text names a least set of such parameters
/// and of their bounds. A proof does not know either that the value of a
/// spec fn is in its type: when an undecided one is proved once the values
/// have theirs, the text names a least set of such functions. It is empty
/// when neither proves it.
fn outside(
    sol: &mut Solver,
    parts: &[AxiomParts],
    q: &str,
    ground: impl Fn(&[AxiomParts], &str) -> Option<(String, String, bool)>,
    prog: &Prog,
    undecided: bool,
) -> String {
    let owner = |p: &AxiomParts| {
        let name = p.sym.trim_matches('|').split('.').next();
        name.unwrap().to_string()
    };
    // Each definition's function and its bounds.
    let of: Vec<_> = parts.iter().map(|p| (owner(p), param_bounds(p))).collect();
    // What is open is a parameter, by its name, a single bound, or that the
    // values of a spec fn are in its type, as the assertions that say it.
    let mut proves = |open: &[(String, String)]| {
        let typed = open.iter().filter(|(_, x)| x.starts_with("(assert"));
        let q = &(typed.map(|(_, x)| x.as_str()).collect::<String>() + q);
        let mut parts = parts.to_vec();
        for (p, (f, bounds)) in parts.iter_mut().zip(&of) {
            let dropped =
                |(n, b): &(String, String)| open.iter().any(|(g, x)| g == f && (x == n || x == b));
            if bounds.iter().any(dropped) {
                let kept = bounds.iter().filter(|b| !dropped(b));
                p.guard = and(&kept.map(|(_, b)| b.clone()).collect::<Vec<_>>());
            }
        }
        ground(&parts, q).is_some_and(|(head, inst, _)| {
            let a = sol
                .run("(reset)")
                .and_then(|_| sol.run(&format!("{head}\n{}\n{inst}{q}", probe_limit())))
                .and_then(|_| sol.check_sat());
            matches!(a, Ok(Answer::Unsat))
        })
    };
    let put = |to: &mut Vec<(String, String)>, f: &String, x: &String| {
        let x = (f.clone(), x.clone());
        if !to.contains(&x) {
            to.push(x);
        }
    };
    let (mut open, mut sides, mut apps) = (Vec::new(), Vec::new(), Vec::new());
    for (f, bounds) in &of {
        bounds.iter().for_each(|(n, _)| put(&mut open, f, n));
    }
    let valued = open.is_empty() || !proves(&open);
    if valued {
        let (_, inst, _) = ground(parts, q).unwrap_or_default();
        let e = smt::parse(&format!("({inst}{q})")).unwrap_or(smt::Sexp::List(vec![]));
        collect_apps(&e, parts, &BTreeSet::new(), &mut apps);
        apps.retain(|(_, v, b)| !v.is_empty() && !v.iter().any(|a| mentions_any(a, b)));
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for (p, args, _) in apps {
            let value = smt::Sexp::List([vec![smt::Sexp::Atom(p.sym.clone())], args].concat());
            if let Some(TypeKind::Int(t)) = prog.t.fns.get(&owner(p)).map(|sig| &sig.ret) {
                let typed = format!("(assert {})", range_int(*t, &smt::print(&value)));
                values.entry(owner(p)).or_default().push_str(&typed);
            }
        }
        open = values.into_iter().collect();
        if !undecided || open.is_empty() || !proves(&open) {
            return String::new();
        }
    }
    let mut least = |mut open: Vec<(String, String)>| {
        for x in open.clone() {
            let less: Vec<_> = open.iter().filter(|y| **y != x).cloned().collect();
            if !less.is_empty() && proves(&less) {
                open = less;
            }
        }
        open
    };
    let open = least(open);
    for (f, bounds) in &of {
        let within = |(n, _): &&(String, String)| open.contains(&(f.clone(), n.clone()));
        let bounds = bounds.iter().filter(within);
        bounds.for_each(|(_, b)| put(&mut sides, f, b));
    }
    let sides = least(sides);
    let each: Vec<String> = open
        .iter()
        .map(|(f, x)| {
            let missing: Vec<String> = sides
                .iter()
                .filter(|(g, b)| g == f && b.contains(&format!("|{x}!p")))
                .map(|(_, b)| b[4..].replace("(- ", "-").replace("!p", ""))
                .map(|b| b.replace(['|', ')'], "").replacen(' ', " <= ", 1))
                .map(|b| format!("`{b}`"))
                .collect();
            let named = prog
                .defs
                .get(f)
                .zip(prog.t.fns.get(f))
                .and_then(|(d, sig)| {
                    let i = d.f.params.iter().position(|p| p.name.name == *x)?;
                    Some(crate::check::ty_str(&sig.params[i]))
                });
            if valued {
                return format!("the value of `{f}`");
            }
            format!(
                "`{f}` applied outside the type of its parameter `{x}: {}` (not known: {})",
                named.unwrap_or_default(),
                missing.join(", ")
            )
        })
        .collect();
    let why = [
        "where its value is unknown: state the bounds of what is passed",
        "not known to be in its type: state its bounds by a lemma that ensures them",
    ][valued as usize];
    format!("; the failure rests on {}, {why}", each.join(" and on "))
}

/// Instances of the definitions for the applications occurring in `text`, to
/// `depth` levels of nesting (ADR-0023). An application outside
/// quantifiers gets the ground instance of its definition. One under a
/// quantifier whose arguments mention the variables bound there gets, for a
/// non-recursive definition, the definition specialized to the arguments that
/// do not: the other parameters stay quantified, with that application as the
/// pattern (ADR-0075). Every instance follows from the
/// quantified definition, so a proof with them is a proof. The second result
/// is true when every application, under quantifiers too, got its instance
/// and none was cut at `depth`: a model of the instances then extends to a
/// model of the definitions (each definition evaluated where no instance
/// fixes it), so it is a counterexample.
fn ground_instances(axioms: &[AxiomParts], text: &str, depth: usize) -> (String, bool) {
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    let mut frontier: Vec<smt::Sexp> = smt::split_commands(text)
        .iter()
        .filter_map(|c| smt::parse(c))
        .collect();
    let mut complete = true;
    for level in 0..=depth {
        let mut next = Vec::new();
        let mut apps = Vec::new();
        for e in &frontier {
            collect_apps(e, axioms, &BTreeSet::new(), &mut apps);
        }
        for (ax, args, bound) in apps {
            // Definitions that apply each other grow without end in size; the
            // longest the library, the port and the packages ask is 1.3 MB.
            if out.len() > 4 << 20 {
                return (out, false);
            }
            let Some((inst, body)) = instance(ax, &args, &bound) else {
                complete = false;
                continue;
            };
            if !seen.insert(inst.clone()) {
                continue;
            }
            if level == depth {
                complete = false;
                break;
            }
            out.push_str(&inst);
            out.push('\n');
            next.push(body);
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    (out, complete)
}

/// The instance of `ax` for an application with `args` under the variables
/// `bound`, and its body (under the quantifier the instance keeps) for the
/// next level. `None` when there is none: a recursive definition applied to
/// bound variables, or a definition whose text does not parse.
fn instance(
    ax: &AxiomParts,
    args: &[smt::Sexp],
    bound: &BTreeSet<String>,
) -> Option<(String, smt::Sexp)> {
    let mut sub = BTreeMap::new();
    let mut rest = Vec::new();
    for ((p, b), a) in ax.params.iter().zip(&ax.binders).zip(args) {
        if bound.is_empty() || !mentions_any(a, bound) {
            sub.insert(p.clone(), a.clone());
        } else {
            rest.push(b.as_str());
        }
    }
    if !rest.is_empty() && ax.recursive {
        return None;
    }
    let guard = smt::print(&subst_atoms(&smt::parse(&ax.guard)?, &sub));
    let body = subst_atoms(&smt::parse(&ax.body)?, &sub);
    let app = if ax.params.is_empty() {
        ax.sym.clone()
    } else {
        let args: Vec<String> = ax
            .params
            .iter()
            .map(|p| sub.get(p).map_or_else(|| p.clone(), smt::print))
            .collect();
        format!("({} {})", ax.sym, args.join(" "))
    };
    let eq = format!("(=> {guard} (= {app} {}))", smt::print(&body));
    if rest.is_empty() {
        return Some((format!("(assert {eq})"), body));
    }
    let rest = rest.join(" ");
    let inst = format!("(assert (forall ({rest}) (! {eq} :pattern ({app}))))");
    let body = smt::parse(&format!("(forall ({rest}) {})", smt::print(&body)))?;
    Some((inst, body))
}

/// True if `e` mentions one of the symbols `names`.
fn mentions_any(e: &smt::Sexp, names: &BTreeSet<String>) -> bool {
    match e {
        smt::Sexp::Atom(a) => names.contains(a),
        smt::Sexp::List(xs) => xs.iter().any(|x| mentions_any(x, names)),
    }
}

/// The applications of the definitions `axioms` in `e`, each with its
/// arguments and the variables bound where it occurs (by `forall`, `exists`
/// or `let`, inside `bound`).
fn collect_apps<'a>(
    e: &smt::Sexp,
    axioms: &'a [AxiomParts],
    bound: &BTreeSet<String>,
    out: &mut Vec<(&'a AxiomParts, Vec<smt::Sexp>, BTreeSet<String>)>,
) {
    use smt::Sexp::{Atom, List};
    let xs = match e {
        // Zero-arity definitions appear as bare symbols.
        Atom(a) => {
            if let Some(ax) = axioms.iter().find(|x| x.params.is_empty() && &x.sym == a) {
                out.push((ax, Vec::new(), bound.clone()));
            }
            return;
        }
        List(xs) => xs,
    };
    if let [Atom(q), List(bs), body] = xs.as_slice()
        && matches!(q.as_str(), "forall" | "exists" | "let")
    {
        let mut inner = bound.clone();
        for b in bs {
            if let List(p) = b
                && let Some(Atom(v)) = p.first()
            {
                inner.insert(v.clone());
                // A `let` binds over its body only, not its own terms.
                if q == "let" {
                    p[1..]
                        .iter()
                        .for_each(|t| collect_apps(t, axioms, bound, out));
                }
            }
        }
        collect_apps(body, axioms, &inner, out);
        return;
    }
    if let Some(Atom(head)) = xs.first()
        && let Some(ax) = axioms
            .iter()
            .find(|a| &a.sym == head && !a.params.is_empty() && a.params.len() == xs.len() - 1)
    {
        out.push((ax, xs[1..].to_vec(), bound.clone()));
    }
    xs.iter().for_each(|x| collect_apps(x, axioms, bound, out));
}

/// Spec fns the obligation mentions by name but whose definition the proof
/// cannot see (not in `#[uses]`), as names to add to `#[uses(..)]`.
fn hidden_predicates(
    spec_syms: &[(String, String)],
    revealed: &[(String, String)],
    text: &str,
    unit: &str,
) -> Vec<(String, String)> {
    spec_syms
        .iter()
        .filter(|(_, s)| {
            text.contains(s.as_str()) && !revealed.iter().any(|(r, _)| r.starts_with(s.as_str()))
        })
        .map(|(p, s)| match p.strip_prefix(&format!("{unit}::")) {
            Some(local) if !local.contains("::") => (local.to_string(), s.clone()),
            _ => (p.clone(), s.clone()),
        })
        .collect()
}

/// What a model assumed of the spec fns its query sees only by name
/// (ADR-0161): up to three applications of the symbols `hidden` outside
/// quantifiers in the asserted facts of `script`, inner ones first, once
/// each, as `off(x, n) = -1`; then those of the ground instances of the
/// query's definitions (`instances`, ADR-0023) whose symbols the query
/// has, where a quantified definition applies them. An argument that is
/// an input is shown by its name (a slice by its name alone), any other by
/// its value. Empty when the facts apply none or the model cannot be read.
fn assumed_values(
    sol: &mut Solver,
    script: &str,
    instances: &str,
    hidden: &[(String, String)],
    layouts: &BTreeMap<String, Vec<(TypeKind, Vec<bool>)>>,
    inputs: &[(String, Val, TypeKind)],
    tb: &Tables,
) -> Vec<String> {
    use smt::Sexp::{Atom, List};
    fn apps(e: &smt::Sexp, hidden: &[(String, String)], out: &mut Vec<smt::Sexp>) {
        let List(xs) = e else { return };
        match xs.first() {
            Some(Atom(q)) if q == "forall" || q == "exists" || q == "lambda" || q == "let" => {}
            Some(Atom(h)) if hidden.iter().any(|(_, s)| s == h) => {
                xs[1..].iter().for_each(|x| apps(x, hidden, out));
                if !out.contains(e) {
                    out.push(e.clone());
                }
            }
            _ => xs.iter().for_each(|x| apps(x, hidden, out)),
        }
    }
    fn known(e: &smt::Sexp, script: &str) -> bool {
        match e {
            Atom(a) => !a.starts_with('|') || script.contains(a.as_str()),
            List(xs) => xs.iter().all(|x| known(x, script)),
        }
    }
    let mut found = Vec::new();
    for (text, own) in [(script, true), (instances, false)] {
        let mut more = Vec::new();
        for cmd in smt::split_commands(text) {
            if let Some(List(xs)) = smt::parse(&cmd)
                && matches!(xs.first(), Some(Atom(a)) if a == "assert")
                && let Some(x) = xs.get(1)
            {
                apps(x, hidden, &mut more);
            }
        }
        for a in more {
            if (own || known(&a, script)) && !found.contains(&a) {
                found.push(a);
            }
        }
    }
    found.truncate(3);
    // Each input by name with the terms of its leaves, in the order an
    // application holds a parameter of its type.
    let names: Vec<(String, Vec<String>)> = inputs
        .iter()
        .map(|(n, v, _)| {
            let mut ls = Vec::new();
            flatten(v, &mut ls);
            (n.clone(), ls)
        })
        .filter(|(_, ls)| !ls.is_empty())
        .collect();
    let mut terms = Vec::new();
    for a in &found {
        let List(xs) = a else { continue };
        terms.push(smt::print(a));
        terms.extend(xs[1..].iter().map(smt::print));
    }
    let Ok(vals) = sol.get_value_terms(&terms) else {
        return Vec::new();
    };
    let scalar = |v: &smt::Sexp| {
        let r = smt::render_value(v);
        let digits = r.strip_prefix('-').unwrap_or(&r);
        let plain = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        if plain || r == "true" || r == "false" {
            r
        } else {
            "..".to_string()
        }
    };
    let mut it = vals.iter();
    let mut out = Vec::new();
    for a in &found {
        let List(xs) = a else { continue };
        let (Some(Atom(h)), Some(got)) = (xs.first(), it.next()) else {
            return Vec::new();
        };
        let shown = hidden.iter().find(|(_, s)| s == h).map_or("", |(n, _)| n);
        let mut held = Vec::new();
        for x in &xs[1..] {
            let Some(v) = it.next() else {
                return Vec::new();
            };
            held.push((smt::print(x), scalar(v)));
        }
        // The arguments grouped by the declared parameters (a struct is
        // one argument of the call, a leaf per field of the application;
        // a parameter the spec fn does not read is in no application,
        // ADR-0164). An application that is not of that shape (a symbol
        // with no declaration here) is shown argument by argument.
        let params = layouts.get(h).filter(|ps| {
            ps.iter()
                .map(|(_, m)| m.iter().filter(|k| **k).count())
                .sum::<usize>()
                == held.len()
        });
        let args: Vec<String> = match params {
            Some(ps) => {
                let mut rest = held.iter();
                ps.iter()
                    .filter(|(_, m)| !m.is_empty())
                    .map(|(t, m)| shown_argument(t, m, &mut rest, &names, tb))
                    .collect()
            }
            None => held
                .iter()
                .map(
                    |(t, v)| match names.iter().find(|(_, ls)| ls.len() == 1 && ls[0] == *t) {
                        Some((n, _)) => n.clone(),
                        None => v.clone(),
                    },
                )
                .collect(),
        };
        out.push(format!("{shown}({}) = {}", args.join(", "), scalar(got)));
    }
    out
}

/// One argument of a spec fn's application as the call has it: `t` is the
/// declared parameter, `mask` says per leaf of `t` whether the application
/// holds it, `rest` gives the held leaves in order (term, shown value). `_`
/// when it holds none; the name of the input whose leaves these are; a
/// struct that is no input field by field; any other value as the model
/// has it, `..` when that is not a number or a boolean.
fn shown_argument<'a>(
    t: &TypeKind,
    mask: &[bool],
    rest: &mut impl Iterator<Item = &'a (String, String)>,
    names: &[(String, Vec<String>)],
    tb: &Tables,
) -> String {
    let n = mask.iter().filter(|k| **k).count();
    let held: Vec<&(String, String)> = rest.take(n).collect();
    shown_leaves(t, mask, &held, names, tb)
}

fn shown_leaves(
    t: &TypeKind,
    mask: &[bool],
    held: &[&(String, String)],
    names: &[(String, Vec<String>)],
    tb: &Tables,
) -> String {
    if held.is_empty() {
        return "_".to_string();
    }
    // The input whose leaves stand where the application holds them.
    let is_input = |ls: &[String]| {
        ls.len() == mask.len()
            && ls
                .iter()
                .zip(mask)
                .filter(|(_, k)| **k)
                .map(|(l, _)| l)
                .eq(held.iter().map(|(term, _)| term))
    };
    if let Some((name, _)) = names.iter().find(|(_, ls)| is_input(ls)) {
        return name.clone();
    }
    if let Some(fs) = flat_fields(t, tb) {
        let name = crate::check::ty_str(value_ty(t));
        let short = short_name(&name).to_string();
        let (mut at, mut took) = (0, 0);
        let mut parts = Vec::new();
        for (f, ft) in &fs {
            let k = param_sorts(std::slice::from_ref(ft), tb).len();
            let m = &mask[at..at + k];
            let h = m.iter().filter(|x| **x).count();
            if k > 0 {
                parts.push(format!(
                    "{f}: {}",
                    shown_leaves(ft, m, &held[took..took + h], names, tb)
                ));
            }
            at += k;
            took += h;
        }
        return format!("{short} {{ {} }}", parts.join(", "));
    }
    match held {
        [(_, v)] if mask.len() == 1 => v.clone(),
        _ => "..".to_string(),
    }
}

/// Attaches the deterministic hints that apply to a failed obligation.
/// What helps with a refuted obligation that has no inputs to show (a
/// definition without parameters, or one whose failure the inputs do not
/// decide): where the prover lost the fact.
fn no_inputs_help(code: &str) -> &'static str {
    match code {
        "E0813" => {
            "the recursive call's `decreases` value must be below this call's and not below 0; with the same arguments it is the same"
        }
        _ => {
            "there is no input to show: it fails for the definition's own values or for values a loop or call left open; after a loop the prover knows only its invariants and after a call only the callee's `ensures`, so state there what this needs, or correct the claim"
        }
    }
}

/// The hint for a failure whose query holds result symbols (ADR-0177).
fn with_results(d: Diag, results: &[String]) -> Diag {
    if results.is_empty() {
        return d;
    }
    let names = results
        .iter()
        .map(|r| format!("`{r}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let part = format!(
        "of the result of executable {names} a proof knows only that equal arguments give equal results, and what an `ensures` it sees says; if the failure depends on the value, state it there"
    );
    let msg = match &d.fix {
        Some(f) => format!("{}; also, {part}", f.message),
        None => part,
    };
    d.fix(msg, None)
}

/// The hint for a question left open that holds the whole of a table.
fn with_tables(d: Diag, tables: &[String]) -> Diag {
    if tables.is_empty() {
        return d;
    }
    let before = d.fix.as_ref().map(|f| format!("{}; also, ", f.message));
    let before = before.unwrap_or_default();
    d.fix(format!("{before}the question holds every element of the table in {}: a contract that names a `spec fn` whose body calls it keeps the table out of its callers' proofs", tables.join(", ")), None)
}

/// The hint for an argument of a lemma outside its type (E0819), after the
/// fix `d` has.
fn with_range(d: Diag, code: &str) -> Diag {
    if code != "E0819" {
        return d;
    }
    let before = d.fix.as_ref().map(|f| format!("{}; also, ", f.message));
    let before = before.unwrap_or_default();
    d.fix(format!("{before}a proof computes without limits, so a value built in it (by arithmetic or a `spec fn`) is in a machine type only once that is proved: state its range before this call, for a `spec fn` by a lemma whose `ensures` bounds the result"), None)
}

fn with_hint(d: Diag, hidden: &[String], nonlinear: bool) -> Diag {
    let mut parts = Vec::new();
    if !hidden.is_empty() {
        parts.push(format!(
            "the proof sees {} only by name; if the failure depends on {}, add to #[uses({})]",
            hidden
                .iter()
                .map(|h| format!("`{h}`"))
                .collect::<Vec<_>>()
                .join(", "),
            if hidden.len() == 1 {
                "its definition"
            } else {
                "their definitions"
            },
            hidden.join(", ")
        ));
    }
    if nonlinear {
        parts.push(
            "the obligation multiplies variables (nonlinear arithmetic), which the solver cannot \
             always decide; state the needed fact as a precondition or as the postcondition of a \
             helper, or bound the operands"
                .to_string(),
        );
    }
    if parts.is_empty() {
        d
    } else {
        d.fix(parts.join("; also, "), None)
    }
}

/// True if some term multiplies two non-constant factors.
pub fn has_nonlinear_product(text: &str) -> bool {
    fn constant(e: &smt::Sexp) -> bool {
        match e {
            smt::Sexp::Atom(a) => a.chars().all(|c| c.is_ascii_digit()),
            smt::Sexp::List(xs) => {
                xs.len() == 2 && xs[0] == smt::Sexp::Atom("-".into()) && constant(&xs[1])
            }
        }
    }
    fn walk(e: &smt::Sexp) -> bool {
        match e {
            smt::Sexp::Atom(_) => false,
            smt::Sexp::List(xs) => {
                let product = xs.first() == Some(&smt::Sexp::Atom("*".into()))
                    && xs[1..].iter().filter(|x| !constant(x)).count() >= 2;
                product || xs.iter().any(walk)
            }
        }
    }
    smt::split_commands(text)
        .iter()
        .filter_map(|c| smt::parse(c))
        .any(|e| walk(&e))
}

/// Axioms whose symbol occurs in `text`, closed over the axioms' own bodies,
/// in the full query's forms (ADR-0064).
fn relevant_axioms(axioms: &[(String, String)], text: &str) -> String {
    axioms_in_forms(axioms, text, Forms::Full)
}

/// Which query the definitions are written for (`axioms_in_forms`).
#[derive(Clone, Copy, PartialEq)]
enum Forms {
    /// The full query: only leaves that bind an array are macros (ADR-0064).
    Full,
    /// An obligation's probe: every leaf is a macro (ADR-0067).
    Probe,
    /// The probe of a satisfiability check (reach points, preconditions):
    /// every definition outside recursion is a macro (ADR-0072).
    SatProbe,
}

/// As `relevant_axioms`, in the forms of query `forms`.
fn axioms_in_forms(axioms: &[(String, String)], text: &str, forms_of: Forms) -> String {
    // The definitions the text reaches, in order of first use: first those
    // the query names, by where it first names them, then those their
    // bodies name, and so on (ADR-0063 §2: not by name, so a renamed
    // definition keeps its place and the canonical query text its bytes).
    let mut chosen = vec![false; axioms.len()];
    let mut order: Vec<usize> = Vec::new();
    let mut haystack = text.to_string();
    loop {
        let mut found: Vec<(usize, usize)> = axioms
            .iter()
            .enumerate()
            .filter(|(k, _)| !chosen[*k])
            .filter_map(|(k, (symbol, _))| haystack.find(symbol.as_str()).map(|at| (at, k)))
            .collect();
        if found.is_empty() {
            break;
        }
        found.sort();
        for (_, k) in found {
            chosen[k] = true;
            order.push(k);
            haystack.push_str(&axioms[k].1);
        }
    }
    // A spec fn named in a pattern must stay uninterpreted: Z3 expands a
    // macro inside a pattern, which leaves no usable trigger (ADR-0064). The
    // patterns are those of the query and of the chosen definitions' bodies.
    let mut seen = text.to_string();
    for (k, (_, ax)) in axioms.iter().enumerate() {
        if chosen[k] {
            seen.push_str(macro_form(ax, forms_of).map_or_else(|| quantified(ax), |(mac, _)| mac));
        }
    }
    let patterns = pattern_terms(&seen);
    let mut forms: Vec<&str> = axioms
        .iter()
        .map(|(symbol, ax)| match macro_form(ax, forms_of) {
            Some((_, quant)) if patterns.iter().any(|p| p.contains(symbol.as_str())) => quant,
            Some((mac, _)) => mac,
            None => quantified(ax),
        })
        .collect();
    // A macro that names a quantified definition (a recursive one, or one
    // a pattern names) is quantified too: Z3 would expand it into that
    // definition's quantifier, where its model search failed (ADR-0072).
    // Leaves name none; this settles the definitions above them.
    loop {
        let quantified_now: Vec<&str> = axioms
            .iter()
            .zip(&forms)
            .enumerate()
            .filter(|(k, ((_, ax), form))| chosen[*k] && **form == quantified(ax))
            .map(|(_, ((symbol, _), _))| symbol.as_str())
            .collect();
        let mut changed = false;
        for (k, (symbol, ax)) in axioms.iter().enumerate() {
            if chosen[k]
                && forms[k] != quantified(ax)
                && quantified_now
                    .iter()
                    .any(|q| *q != symbol.as_str() && forms[k].contains(q))
            {
                forms[k] = quantified(ax);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // A macro (`define-fun`) must come before every definition that names it.
    let is_macro: Vec<bool> = axioms
        .iter()
        .zip(&forms)
        .map(|((symbol, _), form)| form.contains(&format!("(define-fun {symbol}")))
        .collect();
    let mut done = vec![false; axioms.len()];
    let mut out = String::new();
    loop {
        let mut progressed = false;
        for &k in &order {
            if done[k] {
                continue;
            }
            let waits = (0..axioms.len()).any(|j| {
                j != k
                    && chosen[j]
                    && !done[j]
                    && is_macro[j]
                    && forms[k].contains(axioms[j].0.as_str())
            });
            if !waits {
                done[k] = true;
                out.push_str(forms[k]);
                out.push('\n');
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    // Macros that wait for each other cannot be ordered: they go in their
    // quantified form, which names the others as declared symbols. Left
    // out, the query lacked their definitions and a probe's `sat` was taken
    // for a counterexample.
    for &k in &order {
        if !done[k] {
            out.push_str(quantified(&axioms[k].1));
            out.push('\n');
        }
    }
    out
}

/// Separates a macro definition from its quantified form in an axiom text
/// (`Prog::axiom`): the macro serves every query.
const QUANTIFIED: &str = "\n; quantified form\n";

/// As `QUANTIFIED`, but the macro serves only a probe (an obligation's or a
/// satisfiability check's).
const PROBE_QUANTIFIED: &str = "\n; quantified form outside the probe\n";

/// As `QUANTIFIED`, but the macro serves only a satisfiability check's probe
/// (ADR-0072).
const SAT_QUANTIFIED: &str = "\n; quantified form outside the satisfiability probe\n";

/// The macro and quantified forms of an axiom text that has both, when its
/// macro serves query `forms`.
fn macro_form(ax: &str, forms: Forms) -> Option<(&str, &str)> {
    ax.split_once(QUANTIFIED)
        .or_else(|| {
            ax.split_once(PROBE_QUANTIFIED)
                .filter(|_| forms != Forms::Full)
        })
        .or_else(|| {
            ax.split_once(SAT_QUANTIFIED)
                .filter(|_| forms == Forms::SatProbe)
        })
}

/// The quantified form of an axiom text: the part after a marker, or all of
/// it.
fn quantified(ax: &str) -> &str {
    ax.split_once(QUANTIFIED)
        .or_else(|| ax.split_once(PROBE_QUANTIFIED))
        .or_else(|| ax.split_once(SAT_QUANTIFIED))
        .map_or(ax, |(_, quant)| quant)
}

/// The share of the solver limit an obligation's probe may use (ADR-0067):
/// 1%, so a probe that does not decide adds at most that to the full query.
/// The vacuity and precondition checks' probes use the same (ADR-0069).
/// A share of the gate's limit (`smt::rlimit`) for every query: an advisory
/// query's probe has the number the gate's has (ADR-0131), 5% of its own
/// smaller limit.
const PROBE_SHARE: u64 = 100;

/// The script text of the ground-instance retry at the probe's share: a stage of obligation `k` as the stability measure
/// reads it (`; retry of obligation k`), with the probe's limit.
fn early_retry_text(k: usize, head: &str, limit: &str, inst: &str, q: &str) -> String {
    format!(
        "; retry of obligation {k} with ground instances at the probe's share\n(reset)\n{head}\n{limit}\n{inst}{q}\n(check-sat)\n"
    )
}

/// The probe's limit command (`PROBE_SHARE`), sent after its base.
/// The bounds of the counterexample search an undecided obligation gets
/// (ADR-0108 §1): integers in `-BOUND..=BOUND`, unfixed lengths up to
/// `BOUND_LEN`, at a tenth of the gate's `rlimit`.
const BOUND: i64 = 8;
const BOUND_LEN: usize = 4;
const BOUND_SHARE: u64 = 10;

fn bounded_limit() -> String {
    format!("(set-option :rlimit {})", share_of(BOUND_SHARE))
}

/// Terms that keep `inputs` within the search bounds (ADR-0108 §1), one per
/// assertion: each integer leaf, each unfixed length, and the integer
/// elements below that length. A model of the bounded query is a model of
/// the query (the bounds only narrow it), so its `sat` is a counterexample.
fn bound_terms(inputs: &[(String, Val, TypeKind)]) -> Vec<String> {
    fn int_leaf(t: &TypeKind) -> bool {
        match t {
            TypeKind::Int(_) => true,
            TypeKind::Ref { inner, .. } => int_leaf(&inner.kind),
            _ => false,
        }
    }
    fn elem_int(t: &TypeKind) -> bool {
        match t {
            TypeKind::Array(e, _) | TypeKind::Slice(e) => int_leaf(&e.kind),
            TypeKind::Ref { inner, .. } => elem_int(&inner.kind),
            TypeKind::Named { path, args } if path.len() == 1 && path[0] == "Vec" => {
                args.first().is_some_and(|a| int_leaf(&a.kind))
            }
            _ => false,
        }
    }
    let mut out = Vec::new();
    let num = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    for (_, v, t) in inputs {
        match v {
            Val::S(x) if int_leaf(t) => {
                out.push(format!("(and (<= (- {BOUND}) {x}) (<= {x} {BOUND}))"));
            }
            Val::A { elems, len } => {
                if !num(len) {
                    out.push(format!("(<= {len} {BOUND_LEN})"));
                }
                if elem_int(t) {
                    for i in 0..BOUND_LEN {
                        out.push(format!(
                            "(=> (< {i} {len}) (and (<= (- {BOUND}) (select {elems} {i})) (<= (select {elems} {i}) {BOUND})))"
                        ));
                    }
                }
            }
            Val::Arr { len, .. } if !num(len) => {
                out.push(format!("(<= {len} {BOUND_LEN})"));
            }
            _ => {}
        }
    }
    out
}

fn probe_limit() -> String {
    format!("(set-option :rlimit {})", share_of(PROBE_SHARE))
}

/// The share of the limit the full query of an obligation with a
/// ground-instance retry gets before that retry: a tenth. A query
/// that the ground instances decide often spends its whole limit on the
/// quantified definitions first; one the share ends is asked again at the
/// whole limit after the retry, so no proof is lost.
const FULL_SHARE: u64 = 10;

fn full_limit() -> String {
    format!("(set-option :rlimit {})", share_of(FULL_SHARE))
}

/// One `share`th of the gate's `rlimit`, and at least 1: Z3 reads 0 as no
/// limit, so under a limit lowered below `share` the query ran without one.
fn share_of(share: u64) -> u64 {
    (smt::rlimit() / share).max(1)
}

/// The base of a satisfiability check's query with the definitions `q`
/// reaches written as recursive functions: one
/// `define-funs-rec` of them all, each its body inside its parameters' types
/// and its uninterpreted `!ext` outside, which is what the quantified
/// definition says. Z3 unfolds such a definition at the applications its
/// model search meets, where a quantified recursive definition leaves the
/// search `unknown` (`incomplete`). `None` when `q` reaches no recursive
/// definition: the probe's macros already define the others.
fn rec_base(
    parts: &[AxiomParts],
    q: &str,
    spec_decls: &[(String, String, String)],
    dts: &Dts,
    prefix: &str,
    decls: &str,
) -> Option<String> {
    // The definitions `q` reaches, in order of first use (ADR-0063 §2).
    let mut chosen = vec![false; parts.len()];
    let mut order: Vec<usize> = Vec::new();
    let mut haystack = q.to_string();
    loop {
        let mut found: Vec<(usize, usize)> = parts
            .iter()
            .enumerate()
            .filter(|(k, _)| !chosen[*k])
            .filter_map(|(k, a)| haystack.find(a.sym.as_str()).map(|at| (at, k)))
            .collect();
        if found.is_empty() {
            break;
        }
        found.sort();
        for (_, k) in found {
            chosen[k] = true;
            order.push(k);
            haystack.push_str(&parts[k].body);
        }
    }
    if !order.iter().any(|&k| parts[k].recursive) {
        return None;
    }
    let mut exts = String::new();
    let mut sigs = Vec::new();
    let mut bodies = Vec::new();
    for &k in &order {
        let a = &parts[k];
        sigs.push(format!("({} ({}) {})", a.sym, a.binders.join(" "), a.sort));
        if a.guard == "true" || a.binders.is_empty() {
            bodies.push(a.body.clone());
            continue;
        }
        let ext = macro_ext(&a.sym);
        let sorts: Vec<&str> = a
            .binders
            .iter()
            .map(|b| b[1..b.len() - 1].split_once(' ').map_or("", |(_, s)| s))
            .collect();
        exts.push_str(&format!(
            "(declare-fun {ext} ({}) {})\n",
            sorts.join(" "),
            a.sort
        ));
        bodies.push(format!(
            "(ite {} {} ({ext} {}))",
            a.guard,
            a.body,
            a.params.join(" ")
        ));
    }
    let defs = format!(
        "{exts}(define-funs-rec ({}) ({}))\n",
        sigs.join(" "),
        bodies.join(" ")
    );
    // The declarations of the other spec fns the query names; the defined
    // ones are not declared again.
    let used = needed_decls(spec_decls, dts, &format!("{defs}{decls}\n{q}"));
    let used: String = used
        .lines()
        .filter(|l| {
            !order
                .iter()
                .any(|&k| l.starts_with(&format!("(declare-fun {} ", parts[k].sym)))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    Some(format!("{prefix}{used}{defs}{decls}"))
}

/// The base of a query's probe (ADR-0067): `prefix`, the declarations the
/// probe needs, the definitions `q` reaches in the probe's forms (`Probe`:
/// every leaf a macro; `SatProbe`, for the satisfiability checks: every
/// definition outside recursion, ADR-0072), and `decls`. `None` when that is
/// the full query's base (`relevant` is the full query's definitions), so
/// there is no probe.
#[allow(clippy::too_many_arguments)]
fn probe_base(
    axioms: &[(String, String)],
    q: &str,
    relevant: &str,
    spec_decls: &[(String, String, String)],
    dts: &Dts,
    prefix: &str,
    decls: &str,
    forms_of: Forms,
) -> Option<String> {
    let forms = axioms_in_forms(axioms, q, forms_of);
    (forms != relevant).then(|| {
        let used = needed_decls(spec_decls, dts, &format!("{forms}{decls}\n{q}"));
        format!("{prefix}{used}{forms}{decls}")
    })
}

/// The terms of every `:pattern (..)` in `text`.
fn pattern_terms(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(":pattern (") {
        let start = i + ":pattern ".len();
        let mut depth = 0usize;
        let mut end = start;
        for (j, c) in rest[start..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + j + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push(&rest[start..end]);
        rest = &rest[end.max(start)..];
    }
    out
}

/// The uninterpreted part of spec fn symbol `f`'s macro: its value outside
/// the parameters' types (`|m::f|` → `|m::f!ext|`).
fn macro_ext(f: &str) -> String {
    match f.strip_suffix('|') {
        Some(head) => format!("{head}!ext|"),
        None => format!("{f}!ext"),
    }
}

/// Query `q` with the ground instances of the validity functions of
/// recursive types (ADR-0060 §2) for the applications it holds, two levels
/// deep; `q` itself when there are none.
fn valid_instances(defs: &[AxiomParts], q: String) -> String {
    if defs.is_empty() {
        return q;
    }
    let (inst, _) = ground_instances(defs, &q, 2);
    format!("{q}\n{inst}")
}

/// The values a counterexample of `o` shows: the inputs, and the value an
/// invariant obligation is about.
fn shown_inputs(inputs: &[(String, Val, TypeKind)], o: &Obl) -> Vec<(String, Val, TypeKind)> {
    let mut out = inputs.to_vec();
    out.extend(o.shown.iter().cloned());
    out
}

/// The free variables of a failed sub-proof in its model, as values of
/// their types (`x = 4294967295, b = -1`).
fn sub_counterexample(sol: &mut Solver, q: &crate::subproof::Query) -> String {
    let terms: Vec<String> = q.vars.iter().map(|(s, _)| s.clone()).collect();
    sol.get_values(&terms)
        .map_or(String::new(), |vals| sub_values(&q.vars, vals))
}

/// The text of `sub_counterexample`: `vars` with the values `vals` a model
/// gives them, an integer as a value of its type.
pub fn sub_values(vars: &[(String, crate::subproof::Sort)], vals: Vec<String>) -> String {
    vars.iter()
        .zip(vals)
        .map(|((s, sort), v)| {
            let name = s.trim_matches('|');
            let shown = match sort {
                crate::subproof::Sort::Int(i) => {
                    crate::subproof::model_int(&v, *i).map_or(v.clone(), |x| x.to_string())
                }
                crate::subproof::Sort::Bool | crate::subproof::Sort::F64 => v,
            };
            format!("{name} = {shown}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether the current model gives every `f64` operation of the query
/// (`script`: what was asserted) the value IEEE 754 gives its operands'
/// values (ADR-0061 §5). In an ordinary query the operations
/// are uninterpreted, so a model may make `x < 1.0` false at `x = 0.0`: a
/// counterexample read from it would be false (G1). Each application
/// outside a quantifier is recomputed with Rust's `f64` arithmetic on the
/// model's values of its operands and compared with the model's value of
/// the application (NaN with NaN, anything else bit for bit). `Err` names
/// why the model is not confirmed: a mismatch, an application under a
/// quantifier or in a definition's body (its operands are not values), or
/// `min`/`max` of zeros of both signs (Rust leaves the sign unspecified).
fn f64_model_check(sol: &mut Solver, script: &str) -> Result<(), String> {
    use smt::Sexp::{Atom, List};
    if !script.contains("(f64.") {
        return Ok(());
    }
    fn mentions_f64(e: &smt::Sexp) -> bool {
        match e {
            Atom(a) => a.starts_with("f64."),
            List(xs) => xs.iter().any(mentions_f64),
        }
    }
    fn apps(e: &smt::Sexp, out: &mut Vec<smt::Sexp>) -> Result<(), String> {
        let List(xs) = e else { return Ok(()) };
        match xs.first() {
            Some(Atom(q)) if (q == "forall" || q == "exists") && mentions_f64(e) => {
                Err("an `f64` operation under a quantifier".into())
            }
            Some(Atom(h)) if h.starts_with("f64.") => {
                for x in &xs[1..] {
                    apps(x, out)?;
                }
                if !out.contains(e) {
                    out.push(e.clone());
                }
                Ok(())
            }
            _ => xs.iter().try_for_each(|x| apps(x, out)),
        }
    }
    let mut found = Vec::new();
    for cmd in smt::split_commands(script) {
        let Some(c) = smt::parse(&cmd) else { continue };
        let List(xs) = &c else { continue };
        match xs.first() {
            Some(Atom(a)) if a == "assert" => {
                if let Some(x) = xs.get(1) {
                    apps(x, &mut found)?;
                }
            }
            // A defined symbol of the query (not an `f64` operation's own
            // definition) whose body applies one.
            Some(Atom(a)) if a == "define-fun" => {
                let named_f64 = matches!(xs.get(1), Some(Atom(n)) if n.starts_with("f64."));
                if !named_f64 && xs.get(4).is_some_and(mentions_f64) {
                    return Err("an `f64` operation in a definition".into());
                }
            }
            _ => {}
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let mut terms = Vec::new();
    for a in &found {
        let List(xs) = a else { unreachable!() };
        terms.push(smt::print(a));
        terms.extend(xs[1..].iter().map(smt::print));
    }
    let vals = sol.get_value_terms(&terms)?;
    let mut it = vals.into_iter();
    for a in &found {
        let List(xs) = a else { unreachable!() };
        let Atom(h) = &xs[0] else { unreachable!() };
        let got = it.next().ok_or("missing model value")?;
        let ops: Vec<smt::Sexp> = (1..xs.len()).filter_map(|_| it.next()).collect();
        if !f64_agrees(h, &ops, &got)? {
            return Err(format!(
                "the model gives `{}` a value IEEE 754 does not",
                smt::print(a)
            ));
        }
    }
    Ok(())
}

/// Whether `got` is the IEEE 754 value (rounding to nearest even) of the
/// `f64` operation `h` on the model values `ops` (`f64_model_check`).
fn f64_agrees(h: &str, ops: &[smt::Sexp], got: &smt::Sexp) -> Result<bool, String> {
    let fp = |k: usize| -> Result<f64, String> {
        ops.get(k)
            .and_then(smt::fp_value)
            .ok_or_else(|| "a model value that is not an `f64`".to_string())
    };
    let same = |x: f64, y: f64| (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits();
    let boolean = |b: bool| -> Result<bool, String> {
        match got {
            smt::Sexp::Atom(a) if a == "true" || a == "false" => Ok((a == "true") == b),
            _ => Err("a model value that is not a `bool`".into()),
        }
    };
    let value = |x: f64| -> Result<bool, String> {
        let y = smt::fp_value(got).ok_or("a model value that is not an `f64`")?;
        Ok(same(x, y))
    };
    match h {
        "f64.add" => value(fp(0)? + fp(1)?),
        "f64.sub" => value(fp(0)? - fp(1)?),
        "f64.mul" => value(fp(0)? * fp(1)?),
        "f64.div" => value(fp(0)? / fp(1)?),
        "f64.neg" => value(-fp(0)?),
        "f64.sqrt" => value(fp(0)?.sqrt()),
        "f64.abs" => value(fp(0)?.abs()),
        "f64.min" | "f64.max" => {
            let (a, b) = (fp(0)?, fp(1)?);
            if a == 0.0 && b == 0.0 && a.to_bits() != b.to_bits() {
                return Err("`min`/`max` of zeros of both signs".into());
            }
            value(if h == "f64.min" { a.min(b) } else { a.max(b) })
        }
        "f64.from" => {
            let n: i128 = smt::render_value(&ops[0])
                .parse()
                .map_err(|_| "an integer model value out of range")?;
            value(n as f64)
        }
        "f64.lt" => boolean(fp(0)? < fp(1)?),
        "f64.le" => boolean(fp(0)? <= fp(1)?),
        "f64.eq" => boolean(fp(0)? == fp(1)?),
        "f64.is_nan" => boolean(fp(0)?.is_nan()),
        "f64.is_finite" => boolean(fp(0)?.is_finite()),
        _ => Err(format!("unknown `f64` operation `{h}`")),
    }
}

/// `script` with each `f64` operation declared uninterpreted replaced by
/// its IEEE 754 definition (`f64_decls`): a model of it is a model of the
/// program's arithmetic. It runs under the same pinned `rlimit` (bit-precise
/// queries spend resource units fast but cheaply: `x + y == y + x` takes
/// 2.8M units in half a second).
fn f64_interpreted(script: &str) -> String {
    let opaque = f64_decls(script, false);
    let exact = f64_decls(script, true);
    let mut s = script.to_string();
    for (o, x) in opaque.lines().zip(exact.lines()) {
        s = s.replace(o, x);
    }
    s
}

/// E0811 for an obligation whose `f64` counterexample IEEE 754 arithmetic
/// does not confirm (`f64_model_check`): undecided, no counterexample.
fn f64_undecided(o: &Obl, path: &str, why: &str) -> Diag {
    Diag::new(
        "E0811",
        o.span,
        format!(
            "{} in `{path}`: solver could not decide (`f64` operations are uninterpreted here; no IEEE 754 counterexample: {why})",
            o.msg
        ),
    ).of_obligation(o.code)
    .fix(
        "outside `by (bit_vector)` the `f64` operations are uninterpreted (ADR-0061 §5): prove the `f64` fact the obligation needs with `assert(e) by (bit_vector);` before it",
        None,
    )
}

/// `x = 5, a = [1, 2] (len 2), p = Point { x: 1, y: 2 }` from the current
/// model.
fn counterexample(sol: &mut Solver, inputs: &[(String, Val, TypeKind)], tb: &Tables) -> String {
    model_values(sol, inputs, tb)
        .unwrap_or_default()
        .iter()
        .map(|(name, v)| format!("{name} = {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Each of `inputs` by name with its value in the current model, as a
/// counterexample shows it: the one printer of model values (diagnostics,
/// W0918, `examples`). `None` when the model cannot be read.
fn model_values(
    sol: &mut Solver,
    inputs: &[(String, Val, TypeKind)],
    tb: &Tables,
) -> Option<Vec<(String, String)>> {
    // A recursive struct is shown by its fields, one level deep: its own model value is an element of an uninterpreted sort.
    let inputs: Vec<(String, Val, TypeKind)> = inputs
        .iter()
        .map(|(n, v, t)| match v {
            Val::S(x) if dt_struct(t, tb) => (
                n.clone(),
                Val::Struct(dt_fields(value_ty(t), x, tb)),
                t.clone(),
            ),
            _ => (n.clone(), v.clone(), t.clone()),
        })
        .collect();
    // A closure's or function item's `self` (`closures::lower`) is the
    // closure's captures, each by its own name; its
    // placeholder field `item` and the struct are not shown.
    let inputs: Vec<(String, Val, TypeKind)> = inputs
        .into_iter()
        .flat_map(|(n, v, t)| {
            let path = match value_ty(&t) {
                TypeKind::Named { path, .. } => path.join("::"),
                _ => String::new(),
            };
            match (&v, struct_fields(&t, tb)) {
                (Val::Struct(vs), Some(fs)) if n == "self" && tb.names.contains_key(&path) => fs
                    .into_iter()
                    .zip(vs.iter().cloned())
                    .filter(|((f, _), _)| f != "item")
                    .map(|((f, ft), fv)| (f, fv, ft))
                    .collect::<Vec<_>>(),
                _ => vec![(n, v, t)],
            }
        })
        .collect();
    let inputs = &inputs;
    let mut terms = Vec::new();
    for (_, v, _) in inputs {
        model_terms(v, &mut terms);
    }
    let vals = sol.get_values(&terms).ok()?;
    let mut it = vals.into_iter();
    let mut parts = Vec::new();
    for (name, v, t) in inputs {
        if *v != Val::Unit {
            parts.push((name.clone(), show(v, t, tb, &mut it)));
        }
    }
    Some(parts)
}

/// Elements of an array shown in a counterexample.
const SHOW: usize = 4;

/// A datatype value from the model in Rust notation: `Some(992)`,
/// `Shape::Rect(Point { x: 1, y: 2 }, ..)` (ADR-0026 §4).
fn show_variant(x: &smt::Sexp, t: &TypeKind, tb: &Tables) -> String {
    let x = &unlet(x, &BTreeMap::new());
    let (head, args) = match x {
        smt::Sexp::Atom(a) => (a.clone(), &[][..]),
        smt::Sexp::List(xs) if !xs.is_empty() => match &xs[0] {
            smt::Sexp::Atom(a) => (a.clone(), &xs[1..]),
            _ => return smt::render_value(x),
        },
        _ => return smt::render_value(x),
    };
    let ts = crate::check::ty_str(value_ty(t));
    let Some(v) = head
        .strip_prefix(&format!("|{ts}::"))
        .and_then(|r| r.strip_suffix('|'))
    else {
        return smt::render_value(x);
    };
    let vs = variants(t, tb).unwrap_or_default();
    let ps = vs
        .iter()
        .find(|(n, _)| n == v)
        .map(|(_, ps)| ps.clone())
        .unwrap_or_default();
    let name = if matches!(ts.split('<').next(), Some("Option" | "Result")) {
        v.to_string()
    } else {
        format!("{}::{v}", short_name(&ts))
    };
    if ps.is_empty() {
        return name;
    }
    let mut it = args.iter();
    let shown: Vec<String> = ps.iter().map(|pt| show_leaves(pt, tb, &mut it)).collect();
    format!("{name}({})", shown.join(", "))
}

/// `x` with Z3's `let` bindings substituted (a model value may share
/// subterms, as with a datatype nested in an array).
fn unlet(x: &smt::Sexp, env: &BTreeMap<String, smt::Sexp>) -> smt::Sexp {
    use smt::Sexp::{Atom, List};
    match x {
        Atom(a) => env.get(a).cloned().unwrap_or_else(|| x.clone()),
        List(xs) => {
            if let [Atom(l), List(binds), body] = xs.as_slice()
                && l == "let"
            {
                let mut inner = env.clone();
                for b in binds {
                    if let List(p) = b
                        && let [Atom(n), v] = p.as_slice()
                    {
                        let v = unlet(v, env);
                        inner.insert(n.clone(), v);
                    }
                }
                return unlet(body, &inner);
            }
            List(xs.iter().map(|y| unlet(y, env)).collect())
        }
    }
}

/// A value of type `t` from its model leaves (constructor arguments).
fn show_leaves<'a>(
    t: &TypeKind,
    tb: &Tables,
    it: &mut impl Iterator<Item = &'a smt::Sexp>,
) -> String {
    if let Some(fs) = flat_fields(t, tb) {
        let short = short_name(&crate::check::ty_str(value_ty(t))).to_string();
        let shown: Vec<String> = fs
            .iter()
            .map(|(n, ft)| format!("{n}: {}", show_leaves(ft, tb, it)))
            .collect();
        return format!("{short} {{ {} }}", shown.join(", "));
    }
    if is_array(t) {
        // A payload array of scalars: its elements read from the model's
        // array value; anything else is elided.
        let (elems, len) = (it.next(), it.next());
        let e = elem_ty(t);
        let n = len
            .map(smt::render_value)
            .and_then(|l| l.parse::<i64>().ok());
        if let (Some(a), Some(n)) = (elems, n)
            && (is_scalar_ty(&e) || variants(&e, tb).is_some())
        {
            let shown: Option<Vec<String>> = (0..n.min(SHOW as i64))
                .map(|k| {
                    model_select(a, k).map(|x| match variants(&e, tb) {
                        Some(_) => show_variant(&x, &e, tb),
                        None => smt::render_value(&x),
                    })
                })
                .collect();
            if let Some(xs) = shown {
                let more = if n > SHOW as i64 { ", .." } else { "" };
                return format!("[{}{more}]", xs.join(", "));
            }
        }
        return "[..]".into();
    }
    match it.next() {
        Some(_) if dt_struct(t, tb) => format!("{} {{ .. }}", dt_ctor_name(t)),
        Some(x) if variants(t, tb).is_some() => show_variant(x, t, tb),
        Some(x) => smt::render_value(x),
        None => String::new(),
    }
}

/// `u32::from(c)` of a `char` (ADR-0050 §2): its scalar value. The
/// checker allows `u32::from` only for a `char` (E0212).
fn is_char_value(path: &[Ident]) -> bool {
    path.len() == 2 && path[0].name == "u32" && path[1].name == "from"
}

fn is_scalar_ty(t: &TypeKind) -> bool {
    matches!(t, TypeKind::Int(_) | TypeKind::Bool)
}

/// Element `k` of an array value as Z3 prints it in a model: a constant
/// array, `store`s over one, or a `lambda` whose body is an `ite` chain on
/// the index. `None` for any other form.
fn model_select(a: &smt::Sexp, k: i64) -> Option<smt::Sexp> {
    use smt::Sexp::{Atom, List};
    let num = |x: &smt::Sexp| smt::render_value(x).parse::<i64>().ok();
    let List(xs) = a else { return None };
    match xs.as_slice() {
        // ((as const (Array Int T)) v)
        [List(h), v] if matches!(h.first(), Some(Atom(x)) if x == "as") => Some(v.clone()),
        [Atom(s), arr, i, v] if s == "store" => {
            if num(i)? == k {
                Some(v.clone())
            } else {
                model_select(arr, k)
            }
        }
        [Atom(l), List(params), body] if l == "lambda" => {
            let List(p) = params.first()? else {
                return None;
            };
            let Atom(x) = p.first()? else { return None };
            let mut e = body.clone();
            loop {
                match &e {
                    List(ys) if ys.len() == 4 && ys[0] == Atom("ite".into()) => {
                        let List(c) = &ys[1] else { return None };
                        let hit = c.len() == 3
                            && c[0] == Atom("=".into())
                            && ((c[1] == Atom(x.clone()) && num(&c[2]) == Some(k))
                                || (c[2] == Atom(x.clone()) && num(&c[1]) == Some(k)));
                        e = if hit { ys[2].clone() } else { ys[3].clone() };
                    }
                    other => return Some(other.clone()),
                }
            }
        }
        _ => None,
    }
}

/// The terms whose model values show `v`, in the order `show` reads them.
fn model_terms(v: &Val, terms: &mut Vec<String>) {
    match v {
        Val::S(t) => terms.push(t.clone()),
        Val::A { elems, len } => {
            terms.push(len.clone());
            for k in 0..SHOW {
                terms.push(format!("(select {elems} {k})"));
            }
        }
        Val::Struct(fs) => fs.iter().for_each(|f| model_terms(f, terms)),
        Val::Arr { elem, len } => {
            terms.push(len.clone());
            for k in 0..SHOW {
                model_terms(&select_val(elem, &k.to_string()), terms);
            }
        }
        Val::Unit => {}
    }
}

/// `v` in Rust notation from its model values.
fn show(v: &Val, t: &TypeKind, tb: &Tables, it: &mut impl Iterator<Item = String>) -> String {
    match v {
        Val::S(_) if dt_struct(t, tb) => {
            it.next();
            format!("{} {{ .. }}", dt_ctor_name(t))
        }
        Val::S(_) if variants(t, tb).is_some() => {
            let raw = it.next().unwrap_or_default();
            match smt::parse(&raw) {
                Some(x) => show_variant(&x, t, tb),
                None => raw,
            }
        }
        Val::S(_) => it.next().unwrap_or_default(),
        Val::A { .. } => {
            let len = it.next().unwrap_or_default();
            let n: usize = len.parse().unwrap_or(SHOW).min(SHOW);
            // Consume all SHOW values even when fewer are shown: the ones
            // after belong to the next input.
            let shown: Vec<String> = (0..SHOW).filter_map(|_| it.next()).collect();
            let e = elem_ty(t);
            let elems: Vec<String> = shown
                .into_iter()
                .take(n)
                .map(|x| match smt::parse(&x) {
                    _ if dt_struct(&e, tb) => format!("{} {{ .. }}", dt_ctor_name(&e)),
                    Some(v) if variants(&e, tb).is_some() => show_variant(&v, &e, tb),
                    _ => x,
                })
                .collect();
            let more = if len.parse::<usize>().map(|l| l > SHOW).unwrap_or(false) {
                ", .."
            } else {
                ""
            };
            format!("[{}{more}] (len {len})", elems.join(", "))
        }
        Val::Struct(fs) => {
            let decl = struct_fields(t, tb).map(|f| f.to_vec()).unwrap_or_default();
            let name = match t {
                TypeKind::Ref { inner, .. } => crate::check::ty_str(&inner.kind),
                t => crate::check::ty_str(t),
            };
            let short = short_name(&name).to_string();
            let shown: Vec<String> = fs
                .iter()
                .zip(&decl)
                .map(|(f, (n, ft))| format!("{n}: {}", show(f, ft, tb, it)))
                .collect();
            format!("{short} {{ {} }}", shown.join(", "))
        }
        Val::Arr { elem, .. } => {
            let len = it.next().unwrap_or_default();
            let n: usize = len.parse().unwrap_or(SHOW).min(SHOW);
            let e = elem_ty(t);
            let shown: Vec<String> = (0..SHOW)
                .map(|k| show(&select_val(elem, &k.to_string()), &e, tb, it))
                .take(SHOW)
                .collect();
            let more = if len.parse::<usize>().map(|l| l > SHOW).unwrap_or(false) {
                ", .."
            } else {
                ""
            };
            let elems: Vec<String> = shown.into_iter().take(n).collect();
            format!("[{}{more}] (len {len})", elems.join(", "))
        }
        Val::Unit => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pieces of a text answer as a search of the text does, for every
    /// key: also where a symbol's closing bar opens the next piece, in a
    /// text with a bar left open, for a key that is no symbol, and for the
    /// declarations a query gets from them.
    #[test]
    fn the_pieces_of_a_text_answer_as_a_search_of_it() {
        let texts = [
            "",
            "(assert (= |a| 1))",
            "(define-fun |f| ((x Int)) Int x)\n(assert (|g| (|f| 1) |a::B| |a|))",
            "(assert (|a||b| |a::C|))(define-fun |b|",
            "|a| (define-fun  |a| |open",
            "(define-fun |a::f|) |a::| |a| |a",
            "x|y|z|y|x| |z| |",
        ];
        let keys = [
            "|a|",
            "|b|",
            "|f|",
            "|g|",
            "|y|",
            "|z|",
            "|x|",
            "| |",
            "||",
            "|",
            "|a",
            "|a::",
            "|a::B|",
            "|a::f|",
            "|b",
            "|open",
            "|ope",
            "|z| |",
            "|y|z",
            "a",
            "",
            "(define-fun",
            "|q|",
            "|q::",
        ];
        for text in texts {
            let ix = Pieces::of(text);
            for key in keys {
                assert_eq!(ix.find(key), text.find(key), "{key:?} in {text:?}");
                assert_eq!(
                    ix.defines(key),
                    text.contains(&format!("(define-fun {key}")),
                    "{key:?} defined in {text:?}"
                );
            }
        }
        let specs = vec![
            (
                "m::g".to_string(),
                "|m::g|".to_string(),
                "(declare-fun |m::g| (Int) |m::E|)".to_string(),
            ),
            (
                "m::f".to_string(),
                "|m::f|".to_string(),
                "(declare-fun |m::f| (Int) Int)".to_string(),
            ),
            (
                "m::h".to_string(),
                "|m::h|".to_string(),
                "(declare-fun |m::h| (Int) Int)".to_string(),
            ),
        ];
        let dts = Dts::of(vec![
            (
                "|m::D::".to_string(),
                "|m::D|".to_string(),
                "(declare-datatypes ((|m::D| 0)) (((|m::D::A|))))".to_string(),
            ),
            (
                "|m::E::".to_string(),
                "|m::E|".to_string(),
                "(declare-datatypes ((|m::E| 0)) (((|m::E::A| (|m::E::A.0| |m::D|)))))".to_string(),
            ),
            (
                "|m::F::".to_string(),
                "|m::F|".to_string(),
                "(declare-datatypes ((|m::F| 0)) (((|m::F::A|))))".to_string(),
            ),
            (
                "|m::G::".to_string(),
                "|m::G|".to_string(),
                "(declare-datatypes ((|m::G| 0)) (((|m::G::A|))))".to_string(),
            ),
        ]);
        // `f` before `g` by first use, `h` defined by the text; `E` by
        // `g`'s declaration, `D` by `E`'s constructor, `G` by a constructor
        // in the text, `F` by nothing.
        let text = "(define-fun |m::h| ((x Int)) Int x)\n(assert (= (|m::f| 1) (|m::h| 2)))\n(assert (= (|m::g| 1) |m::G::A|))";
        let got = needed_decls(&specs, &dts, text);
        let want = format!(
            "{}\n{}\n{}\n{PRELUDE}\n{}\n{}\n",
            dts[0].2, dts[1].2, dts[3].2, specs[1].2, specs[0].2
        );
        assert_eq!(got, want);
    }

    /// Two macros that wait for each other (one definition
    /// revealed twice) are still in the query, in their quantified
    /// form; left out, a probe's `sat` was a false counterexample.
    #[test]
    fn macros_that_wait_for_each_other_stay_in_the_query() {
        let ax = format!(
            "(define-fun |p| ((x Int)) Bool (> x 0)){QUANTIFIED}(declare-fun |p| (Int) Bool)\n(assert (forall ((x Int)) (! (= (|p| x) (> x 0)) :pattern ((|p| x)))))"
        );
        let axioms = vec![("|p|".to_string(), ax.clone()), ("|p|".to_string(), ax)];
        for forms in [Forms::Full, Forms::Probe] {
            let out = axioms_in_forms(&axioms, "(assert (not (|p| 1)))", forms);
            assert!(out.contains("(forall ((x Int))"), "{out}");
            assert!(!out.contains("define-fun |p|"), "{out}");
        }
        // One copy alone is a macro, as before.
        let one = &axioms[..1];
        assert!(
            axioms_in_forms(one, "(assert (not (|p| 1)))", Forms::Full).contains("define-fun |p|")
        );
    }

    /// Congruence facts of the abstracted query relate a
    /// code term and a specification term of the same operation, unsigned
    /// and in two's complement, through nested terms, and every fact holds
    /// without the path condition: Z3 refutes its negation at edge and
    /// interior values of the operands (at symbolic values Z3 does not
    /// decide `int2bv` at 16 bits in a minute).
    #[test]
    fn bit_congruences_relate_notations_and_hold() {
        let head = "(declare-const |'bv@0| (_ BitVec 32))\n(declare-const |'bv@1| (_ BitVec 16))\n(declare-const |'bv@2| (_ BitVec 32))\n";
        // Code: `x ^ 5`, `(x ^ 5) | 1` and `y & 7` (y: i16), on a path `p`.
        let q = "(assert (=> p (= (bv2nat |'bv@0|) x)))
(assert (=> p (= (bv2nat |'bv@1|) (ite (< y 0) (+ y 65536) y))))
(assert (=> p (= (bv2nat |'bv@2|) (bv2nat (bvxor |'bv@0| (_ bv5 32))))))
(assert (= a (bv2nat (bvor |'bv@2| (_ bv1 32)))))
(assert (= b (bv2nat (bvor ((_ int2bv 32) (bv2nat (bvxor ((_ int2bv 32) x) ((_ int2bv 32) 5)))) ((_ int2bv 32) 1)))))
(assert (= c (bv2nat (bvand |'bv@1| (_ bv7 16)))))
(assert (= d (bv2nat (bvand ((_ int2bv 16) y) ((_ int2bv 16) 7)))))
";
        let cmds: Vec<smt::Sexp> = smt::split_commands(q)
            .iter()
            .map(|c| smt::parse(c).unwrap())
            .collect();
        let terms = [
            "(bv2nat (bvor |'bv@2| (_ bv1 32)))",
            "(bv2nat (bvor ((_ int2bv 32) (bv2nat (bvxor ((_ int2bv 32) x) ((_ int2bv 32) 5)))) ((_ int2bv 32) 1)))",
            "(bv2nat (bvand |'bv@1| (_ bv7 16)))",
            "(bv2nat (bvand ((_ int2bv 16) y) ((_ int2bv 16) 7)))",
            "(bv2nat |'bv@2|)",
            "(bv2nat (bvxor |'bv@0| (_ bv5 32)))",
        ]
        .map(String::from);
        let facts = bit_congruences(head, &cmds, &terms);
        assert_eq!(
            facts,
            [
                "(assert (=> (= (bv2nat |'bv@2|) (bv2nat (bvxor ((_ int2bv 32) x) ((_ int2bv 32) 5)))) (= (bv2nat (bvor |'bv@2| (_ bv1 32))) (bv2nat (bvor ((_ int2bv 32) (bv2nat (bvxor ((_ int2bv 32) x) ((_ int2bv 32) 5)))) ((_ int2bv 32) 1))))))",
                "(assert (=> (= (bv2nat |'bv@1|) (mod y 65536)) (= (bv2nat (bvand |'bv@1| (_ bv7 16))) (bv2nat (bvand ((_ int2bv 16) y) ((_ int2bv 16) 7))))))",
                "(assert (=> (= x (bv2nat |'bv@0|)) (= (bv2nat (bvxor ((_ int2bv 32) x) ((_ int2bv 32) 5))) (bv2nat (bvxor |'bv@0| (_ bv5 32))))))",
            ]
        );
        // With the facts, the abstracted query is unsatisfiable under `p`
        // for `a = b` and `c = d`: check that each fact holds everywhere.
        let xs = ["0", "5", "4294967295", "2147483648", "123456789"];
        let ys = ["0", "7", "(- 1)", "(- 32768)", "32767", "(- 1000)"];
        for fact in &facts {
            for x in xs {
                for y in ys {
                    let body = fact.strip_prefix("(assert ").unwrap();
                    let body = &body[..body.len() - 1];
                    let script = format!(
                        "{head}(declare-const x Int)\n(declare-const y Int)\n(assert (= x {x}))\n(assert (= y {y}))\n(assert (not {body}))\n"
                    );
                    let mut s = smt::Solver::start().expect("z3 must be installed");
                    s.run(&script).unwrap();
                    let answer = s.check_sat().unwrap();
                    assert!(
                        matches!(answer, smt::Answer::Unsat),
                        "{fact} at x = {x}, y = {y}"
                    );
                }
            }
        }
    }

    /// Ground instances (ADR-0023) take datatype terms as arguments: the
    /// applications are found and substituted whole.
    /// The precondition check probes like an obligation (ADR-0069). With the quantified definition of the scalar leaf `le` Z3
    /// found no model of `le(a, b)` over `u64` (`unknown`, the function was
    /// undecided: `arith_ok::sub_guarded` in the pass corpus); the probe
    /// with `le` a macro finds one.
    #[test]
    fn precondition_check_probes_scalar_leaves() {
        let src = r#"#[summary("t")]
mod m {
    spec fn le(a: u64, b: u64) -> bool { b <= a }

    spec fn lt(a: u64, b: u64) -> bool { a < b }

    #[effects(pure)]
    #[uses(le)]
    fn sub(a: u64, b: u64) -> u64
        requires le(a, b),
    {
        a - b
    }

    #[effects(pure)]
    #[uses(le, lt)]
    fn never(a: u64, b: u64) -> u64
        requires le(a, b), lt(a, b),
    {
        a
    }
}
"#;
        let mut diags = crate::diag::Diags::default();
        let toks = crate::lexer::lex(0, src, &mut diags);
        let program = crate::parser::Parser::new(toks, &mut diags, src).parse_program();
        let mut c = crate::check::Checker::new(&mut diags);
        c.check_program(&program);
        let tables = c.into_tables();
        assert!(!diags.has_errors());
        let got: Vec<(String, Option<bool>)> = preconditions_satisfiable(&program, &tables)
            .0
            .into_iter()
            .map(|(p, _, v)| (p, v))
            .collect();
        assert_eq!(
            got,
            [
                ("m::never".into(), Some(false)),
                ("m::sub".into(), Some(true))
            ]
        );
    }

    /// The satisfiability probe writes every definition outside recursion
    /// as a macro (ADR-0072). `is_parity` names `parity`, so it is no leaf:
    /// in the obligations' probe its quantified definition kept Z3 from
    /// finding a model and the check ran to the limit undecided
    /// (`pass/recursion.bmb`'s reach points).
    #[test]
    fn satisfiability_probe_unfolds_definitions_outside_recursion() {
        let src = r#"#[summary("t")]
mod m {
    spec fn parity(n: u64) -> u64 { n % 2 }

    spec fn is_parity(n: u64, r: u64) -> bool { r == parity(n) }

    spec fn is_three(r: u64) -> bool { r == 3 }

    #[effects(pure)]
    #[uses(is_parity, parity)]
    fn odd(n: u64, r: u64) -> u64
        requires is_parity(n, r),
    {
        r
    }

    #[effects(pure)]
    #[uses(is_parity, parity, is_three)]
    fn three(n: u64, r: u64) -> u64
        requires is_parity(n, r), is_three(r),
    {
        r
    }
}
"#;
        let mut diags = crate::diag::Diags::default();
        let toks = crate::lexer::lex(0, src, &mut diags);
        let program = crate::parser::Parser::new(toks, &mut diags, src).parse_program();
        let mut c = crate::check::Checker::new(&mut diags);
        c.check_program(&program);
        let tables = c.into_tables();
        assert!(!diags.has_errors());
        let got: Vec<(String, Option<bool>)> = preconditions_satisfiable(&program, &tables)
            .0
            .into_iter()
            .map(|(p, _, v)| (p, v))
            .collect();
        assert_eq!(
            got,
            [
                ("m::odd".into(), Some(true)),
                ("m::three".into(), Some(false))
            ]
        );
    }

    /// A definition that names a recursive one stays quantified in the
    /// satisfiability probe, and so does every definition above it.
    #[test]
    fn satisfiability_probe_keeps_recursion_quantified() {
        let leaf = "(define-fun |m::leaf| ((x Int)) Int x)\n; quantified form outside the probe\n(assert (forall ((x Int)) (= (|m::leaf| x) x)))".to_string();
        let mid = "(define-fun |m::mid| ((x Int)) Int (|m::leaf| x))\n; quantified form outside the satisfiability probe\n(assert (forall ((x Int)) (! (= (|m::mid| x) (|m::leaf| x)) :pattern ((|m::mid| x)))))".to_string();
        let rec = "(assert (forall ((x Int)) (! (= (|m::rec| x) (|m::rec| (- x 1))) :pattern ((|m::rec| x)))))".to_string();
        let top = "(define-fun |m::top| ((x Int)) Int (|m::rec| x))\n; quantified form outside the satisfiability probe\n(assert (forall ((x Int)) (! (= (|m::top| x) (|m::rec| x)) :pattern ((|m::top| x)))))".to_string();
        let up = "(define-fun |m::up| ((x Int)) Int (|m::top| x))\n; quantified form outside the satisfiability probe\n(assert (forall ((x Int)) (! (= (|m::up| x) (|m::top| x)) :pattern ((|m::up| x)))))".to_string();
        let axioms = vec![
            ("|m::leaf|".to_string(), leaf),
            ("|m::mid|".to_string(), mid),
            ("|m::rec|".to_string(), rec),
            ("|m::top|".to_string(), top),
            ("|m::up|".to_string(), up),
        ];
        let q = "(assert (= (|m::mid| 1) (|m::up| 2)))";
        let sat = axioms_in_forms(&axioms, q, Forms::SatProbe);
        assert!(sat.contains("(define-fun |m::mid|") && sat.contains("(define-fun |m::leaf|"));
        assert!(!sat.contains("(define-fun |m::top|") && !sat.contains("(define-fun |m::up|"));
        // The obligations' probe and the full query are as before.
        let probe = axioms_in_forms(&axioms, q, Forms::Probe);
        assert!(probe.contains("(define-fun |m::leaf|") && !probe.contains("(define-fun |m::mid|"));
        assert!(!relevant_axioms(&axioms, q).contains("define-fun"));
    }

    /// Branch facts keep their text unless an implication among them nests
    /// `LIFT_DEPTH` connectives deep; then it is lifted with
    /// the guard conjoined, the same meaning without the nesting.
    #[test]
    fn guarded_lifts_only_deep_implications() {
        let shallow = vec![
            "(> x 0)".to_string(),
            "(=> (> y 0) (and (> z 0) (< z 9)))".to_string(),
        ];
        assert_eq!(
            guarded("c", &shallow),
            ["(=> c (and (> x 0) (=> (> y 0) (and (> z 0) (< z 9)))))"]
        );
        let deep = vec![
            "(> x 0)".to_string(),
            "(=> (> |a b| 0) (and (> z 0) (=> d (and e f))))".to_string(),
        ];
        assert_eq!(
            guarded("c", &deep),
            [
                "(=> c (> x 0))",
                "(=> (and c (> |a b| 0)) (and (> z 0) (=> d (and e f))))"
            ]
        );
        assert_eq!(bool_depth("(=> (> |a (b| 0) (and x (or y z)))"), 3);
        assert_eq!(implication("(=> |p)| q)"), Some(("|p)|", "q")));
        assert_eq!(implication("(=> p q r)"), None);
        assert_eq!(implication("(and p q)"), None);
    }

    /// `hit_at(a, k, j)`: `j < len a && a[j] == k`, over an array and two scalars.
    fn hit_at(recursive: bool) -> AxiomParts {
        AxiomParts {
            sym: "|m::hit_at|".into(),
            params: vec!["|a!p|".into(), "|k!p|".into(), "|j!p|".into()],
            binders: vec![
                "(|a!p| (Array Int Int))".into(),
                "(|k!p| Int)".into(),
                "(|j!p| Int)".into(),
            ],
            guard: "(<= 0 |j!p|)".into(),
            body: "(= (select |a!p| |j!p|) |k!p|)".into(),
            sort: "Bool".into(),
            recursive,
        }
    }

    #[test]
    fn applications_under_quantifiers_get_specialized_instances() {
        // ADR-0075: the arguments that do not mention the bound `j` are
        // substituted, `j`'s parameter stays quantified with the application
        // as its pattern.
        let text = "(assert (forall ((j Int)) (! (not (|m::hit_at| arr k j)) :pattern ((|m::hit_at| arr k j)))))";
        let (inst, complete) = ground_instances(&[hit_at(false)], text, 3);
        assert!(complete, "{inst}");
        assert_eq!(
            inst,
            "(assert (forall ((|j!p| Int)) (! (=> (<= 0 |j!p|) (= (|m::hit_at| arr k |j!p|) (= (select arr |j!p|) k))) :pattern ((|m::hit_at| arr k |j!p|)))))\n"
        );
        // An argument built from the bound variable keeps its parameter
        // quantified too; one built from `let`-bound names as well.
        let text = "(assert (forall ((j Int)) (|m::hit_at| arr (+ j 1) j)))";
        let (inst, _) = ground_instances(&[hit_at(false)], text, 3);
        assert!(
            inst.starts_with("(assert (forall ((|k!p| Int) (|j!p| Int)) "),
            "{inst}"
        );
        let text = "(assert (let ((x 3)) (|m::hit_at| arr x 0)))";
        let (inst, _) = ground_instances(&[hit_at(false)], text, 3);
        assert!(inst.starts_with("(assert (forall ((|k!p| Int)) "), "{inst}");
        // Outside quantifiers, and under one when no argument mentions its
        // variables, the instance is ground as before.
        let text = "(assert (forall ((j Int)) (=> (> j 0) (|m::hit_at| arr k 2))))";
        let (inst, complete) = ground_instances(&[hit_at(false)], text, 3);
        assert!(complete, "{inst}");
        assert_eq!(
            inst,
            "(assert (=> (<= 0 2) (= (|m::hit_at| arr k 2) (= (select arr 2) k))))\n"
        );
    }

    #[test]
    fn recursive_definitions_under_quantifiers_leave_the_instances_incomplete() {
        let text = "(assert (forall ((j Int)) (! (not (|m::hit_at| arr k j)) :pattern ((|m::hit_at| arr k j)))))";
        let (inst, complete) = ground_instances(&[hit_at(true)], text, 3);
        assert!(!complete);
        assert_eq!(inst, "");
    }

    #[test]
    fn a_quantifier_in_a_body_keeps_the_instances_complete() {
        // ADR-0075: completeness is about applications, not quantifiers. A
        // body's own quantifier with no application under it is part of
        // the model Z3 checks (ADR-0023 counted it as incomplete).
        let none_at = AxiomParts {
            sym: "|m::none|".into(),
            params: vec!["|a!p|".into(), "|n!p|".into()],
            binders: vec!["(|a!p| (Array Int Int))".into(), "(|n!p| Int)".into()],
            guard: "true".into(),
            body: "(forall ((i Int)) (=> (< i |n!p|) (distinct (select |a!p| i) 7)))".into(),
            sort: "Bool".into(),
            recursive: false,
        };
        let text = "(assert (not (|m::none| arr 3)))";
        let (inst, complete) = ground_instances(&[none_at], text, 3);
        assert!(complete, "{inst}");
        assert_eq!(
            inst,
            "(assert (=> true (= (|m::none| arr 3) (forall ((i Int)) (=> (< i 3) (distinct (select arr i) 7))))))\n"
        );
    }

    /// A struct-valued spec fn has one SMT function per field, and each gets
    /// its ground instance. With the first field's definition only, an
    /// application of another field had none and the instances were still
    /// called complete: a confirmed counterexample that was not one
    /// (`lib/std/sha256.bmb`'s `chain`).
    #[test]
    fn every_field_of_a_struct_result_has_ground_instances() {
        let src = r#"#[summary("t")]
mod m {
    struct P { a: i64, b: i64 }

    spec fn pair(x: i64) -> P { P { a: x, b: x + 1 } }
}
"#;
        let mut diags = crate::diag::Diags::default();
        let toks = crate::lexer::lex(0, src, &mut diags);
        let program = crate::parser::Parser::new(toks, &mut diags, src).parse_program();
        let mut c = crate::check::Checker::new(&mut diags);
        c.check_program(&program);
        let tables = c.into_tables();
        assert!(!diags.has_errors());
        let prog = prog_of(&program, &tables);
        let (_, parts) = prog.axiom("m::pair");
        let syms: Vec<&str> = parts.iter().map(|p| p.sym.as_str()).collect();
        assert_eq!(syms.len(), 2, "{syms:?}");
        let second = syms[1];
        let text = format!("(assert (not (= ({second} 5) 6)))");
        let (inst, complete) = ground_instances(&parts, &text, 3);
        assert!(complete);
        assert!(inst.contains(&format!("(= ({second} 5)")), "{inst}");
    }

    /// The definitions a satisfiability query reaches as
    /// one group of recursive functions, each its body inside its
    /// parameters' types and `!ext` outside; none without recursion.
    #[test]
    fn recursive_definitions_as_recursive_functions() {
        let part = |sym: &str, guard: &str, body: &str, sort: &str, recursive| AxiomParts {
            sym: sym.into(),
            params: vec!["|n!p|".into()],
            binders: vec!["(|n!p| Int)".into()],
            guard: guard.into(),
            body: body.into(),
            sort: sort.into(),
            recursive,
        };
        let parts = [
            part("|m::other|", "true", "(> |n!p| 9)", "Bool", false),
            part(
                "|m::even|",
                "true",
                "(= (|m::count| |n!p|) 2)",
                "Bool",
                false,
            ),
            part(
                "|m::count|",
                "(<= 0 |n!p|)",
                "(ite (= |n!p| 0) 0 (+ (|m::count| (- |n!p| 1)) 1))",
                "Int",
                true,
            ),
        ];
        let decls = [
            (
                "m::other".to_string(),
                "|m::other|".to_string(),
                "(declare-fun |m::other| (Int) Bool)".to_string(),
            ),
            (
                "m::even".to_string(),
                "|m::even|".to_string(),
                "(declare-fun |m::even| (Int) Bool)".to_string(),
            ),
            (
                "m::count".to_string(),
                "|m::count|".to_string(),
                "(declare-fun |m::count| (Int) Int)".to_string(),
            ),
            (
                "m::free".to_string(),
                "|m::free|".to_string(),
                "(declare-fun |m::free| (Int) Bool)".to_string(),
            ),
        ];
        let q = "(assert (and (|m::even| x) (|m::free| x)))";
        let base = rec_base(
            &parts,
            q,
            &decls,
            &Dts::of(Vec::new()),
            "",
            "(declare-const x Int)",
        )
        .unwrap();
        // The opaque spec fn is declared, the defined ones are not, and the
        // one the query does not reach is absent.
        assert!(
            base.contains("(declare-fun |m::free| (Int) Bool)"),
            "{base}"
        );
        assert!(!base.contains("(declare-fun |m::even|"), "{base}");
        assert!(!base.contains("(declare-fun |m::count| "), "{base}");
        assert!(!base.contains("m::other"), "{base}");
        assert!(
            base.contains(
                "(declare-fun |m::count!ext| (Int) Int)\n(define-funs-rec ((|m::even| ((|n!p| Int)) Bool) (|m::count| ((|n!p| Int)) Int)) ((= (|m::count| |n!p|) 2) (ite (<= 0 |n!p|) (ite (= |n!p| 0) 0 (+ (|m::count| (- |n!p| 1)) 1)) (|m::count!ext| |n!p|))))"
            ),
            "{base}"
        );
        // A query that reaches no recursive definition has no such form.
        assert!(
            rec_base(
                &parts,
                "(assert (|m::other| x))",
                &decls,
                &Dts::of(Vec::new()),
                "",
                ""
            )
            .is_none()
        );
    }

    #[test]
    fn ground_instances_take_datatype_arguments() {
        let ax = AxiomParts {
            sym: "|m::is_some|".into(),
            params: vec!["|o!p|".into()],
            binders: vec!["(|o!p| |Option<i64>|)".into()],
            guard: "true".into(),
            body: "((_ is |Option<i64>::Some|) |o!p|)".into(),
            sort: "Bool".into(),
            recursive: false,
        };
        let text = "(assert (not (|m::is_some| (|Option<i64>::Some| (- 5)))))";
        let (inst, complete) = ground_instances(&[ax], text, 3);
        assert!(complete, "{inst}");
        assert_eq!(
            inst,
            "(assert (=> true (= (|m::is_some| (|Option<i64>::Some| (- 5))) ((_ is |Option<i64>::Some|) (|Option<i64>::Some| (- 5))))))\n"
        );
    }
}

#[cfg(test)]
mod nonlinear_tests {
    use super::has_nonlinear_product;

    /// The syntactic test behind the nonlinear hint (moved from
    /// `tests/verify.rs`: it tests a function of this file).
    #[test]
    fn nonlinear_detection() {
        assert!(has_nonlinear_product("(assert (= r (* x y)))"));
        assert!(has_nonlinear_product("(assert (> (+ 1 (* x x x)) 0))"));
        assert!(!has_nonlinear_product("(assert (= r (* 2 x)))"));
        assert!(!has_nonlinear_product("(assert (= r (* x (- 3))))"));
        assert!(!has_nonlinear_product("(assert (|f| x y))"));
    }
}
