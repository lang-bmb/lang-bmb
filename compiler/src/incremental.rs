//! Contract-firewall incremental build (DESIGN.md §8.1).
//!
//! The proof cache (`cache.rs`) skips the solver, but every run would still
//! encode every definition and lower all of it to IR. This cache keeps, per
//! definition, the result of proving it (status line numbers and the proved
//! obligations) and its IR, under a key built from everything that encoding
//! or lowering reads. A definition whose key is unchanged is neither encoded
//! nor lowered again.
//!
//! **Proof key.** Encoding a definition `D` (`verify::verify_impl`) reads:
//!
//! - the query header: solver options (seed, `rlimit`: the gate's, or an
//!   advisory query's own, `smt::query_rlimit`, ADR-0131) and the prelude
//!   (`verify::query_header`), and the solver's memory limit
//!   (`smt::query_memory_mb`);
//! - the declarations of the `spec fn`s its queries mention (a query declares only those). The key takes the declaration of every
//!   `spec fn` reachable from `D`'s qualified text through executable
//!   callees' contracts and `spec fn` texts, which covers every symbol a
//!   query of `D` can contain: its assumptions and goals come from `D`, the
//!   callee contracts and the revealed `spec fn` bodies, and those name
//!   only what they name. An unrelated `spec fn` therefore changes no key;
//! - `D` itself: its qualified normal form with the body (ADR-0019 §2:
//!   names resolved to full paths, so a new definition that changes what a
//!   short name means changes the key). Not its source text: the proved
//!   obligations are stored as positions of syntax nodes (`node_spans`, in
//!   tree order) and relocated to the current text on a hit, so layout and
//!   comments change no proof key (ADR-0059 §4);
//!
//! **No names in the proof key (ADR-0063 §4).** The key
//! does not hold the rows above as named text: it holds `D`'s nameless
//! text and, for each item that text reaches, a number of the key's own
//! (`@k`, in order of first reference) and the nameless text of what `D`'s
//! queries read of it (`nameless_reads`): an executable callee's caller
//! surface, a revealed `spec fn`'s body (by `#[uses]`, in the recursive
//! component, or a type's invariant, and of a generic `spec fn` always:
//! its instances take different leaves; with a mark when it is recursive,
//! which another body can make it, and one when a `#[trigger]`
//! anywhere applies it: it then takes every leaf, ADR-0189), any other
//! `spec fn`'s declaration
//! with the parameter leaves its SMT function takes (`verify::SpecDecls`:
//! a query passes those leaves and no others, ADR-0164, so a hidden body
//! that comes to read another field changes its callers' keys, ADR-0165), a
//! type's declaration (of a struct, the fields the queries read and the
//! fields the key's own texts name: `Keyer`, ADR-0170, ADR-0174), a trait
//! method's declaration and the functions that
//! define it. Nameless texts are the identity printer's (`identity::Ids`:
//! binders by position, fields and variants by declaration position,
//! built-ins by name), so two versions give `D` the same key exactly when
//! its read set is the same up to a renaming. A renaming changes no query
//! (canonical symbols, ADR-0063 §1, §2): the stored verdict, `rlimit` and
//! script digest (of the canonical script) are the ones a fresh run gives.
//! The store is looked up by key, so a renamed definition finds the entry
//! its old name stored, and two definitions that are the same up to names
//! share one. The named rows remain the read set that `bmb reads` reports
//! (`proof_reads`): the same rows give the same key; a rename keeps the key
//! and changes the rows. What the key takes, by row:
//!
//! - each definition `D`'s qualified text names: an executable callee through
//!   its contract, signature and effects (`fmt::caller_text`: the iface
//!   without `#[uses]`, which reveals bodies only in the callee's own
//!   queries), a `spec fn` revealed by
//!   `#[uses]` or in `D`'s recursive component through its whole text (body
//!   hash), any other `spec fn` only through its declaration (above);
//! - `D`'s recursive component (`decreases` obligations at calls inside it);
//! - the pinned Z3.
//!
//! Not the compiler: the file's header names the build that wrote it
//! (`compiler_id`), and a file of another build is not read at all, so an
//! entry never meets another compiler. The entries themselves are then the
//! same for two builds that compute the same keys, and two compilers can be
//! compared on them.
//!
//! These include the edges of `query impact` (map.rs): `calls` (callee
//! contract), `uses` (revealed body), `names` (spec signature, through the
//! declarations). So two runs with the same key
//! send the same query text, and the stored verdict is the one the solver
//! (and the proof cache, keyed by that text) would give. `with_audit` re-runs
//! a hit anyway and compares the script digest, status and proved set;
//! `tests/incremental.rs` runs it across edits.
//!
//! Only fully proved definitions are stored: a failure always runs again,
//! with its diagnostics. A component with a failed definition keeps its
//! runtime checks; the IR key therefore includes the proved
//! obligations that code generation may use for `D` (relative spans), so the
//! IR follows any change of verification state elsewhere in the component.
//!
//! **IR key.** `D`'s source text and qualified text, the signature and
//! contract of each executable callee (call types and return types), the
//! types of its syntax nodes, their type arguments and its locals, the
//! declarations of the data types those name, and the usable proved
//! obligations inside `D` (the compiler as for the proof key: by the file's
//! header). The callees and the types are those of the checker's tables,
//! which code generation reads (`Session::ir_keys_of`): the text of a method
//! call or of a closure names neither.
//! An instance of a generic definition is stored under its
//! own key: the definition's IR key, the instance's text and the data types
//! its type arguments name. A stored fragment carries the instances it calls
//! and the instance types it uses, so a hit still lowers those.
//!
//! **Rows (ADR-0175, in its shadow stage).** Writing a key gives, for each
//! text written, a *row*: the item, the branch taken for it (`Keyer::take`)
//! and a digest of the branch, of the text with each reference by kind and
//! full path (`ByPath`), and of what the printer asked for. Before them
//! comes the *context row* (`Keyer::context_row`: the key's head, what the
//! definition's context reveals, its recursive component). An entry holds
//! the rows of the last writing of its full key in a line of kind `R`
//! beside its `P` line: the rows digest and each row's item and branch. A
//! lookup compares them first (`Session::entry_keys`): a definition whose
//! rows are unchanged is *clean*, and the key of a clean definition is the
//! one its entry holds: it is taken from the entry and not written. A
//! dirty definition's keys are written as before and its entry is found
//! by them. `--recompute-keys` writes every key and counts a clean
//! definition whose key written now is another one
//! (`Stats::key_mismatches`). The IR key has no rows yet.
//!
//! **File.** `DIR/defs` next to the proof cache, one entry per (kind,
//! definition): the newest. Every line carries a SHA-256 of its fields; a
//! line that does not parse or whose digest does not match is ignored, as is
//! a file with another format version or compiler identity. Ignored entries
//! only cost a rebuild. Like the proof cache, the file is trusted as much as
//! the source tree.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::ast::{FnDef, FnKind, Program, TypeKind};
use crate::fmt::Resolve;
use crate::identity::Key;
use crate::source::{SourceMap, Span};
use crate::verify::{FnStatus, ObKey, Tables};

pub const FILE: &str = "defs";
const MAGIC: &str = "bmb incremental cache v5";

thread_local! {
    static ID_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
    static AUDIT: Cell<bool> = const { Cell::new(false) };
    static RECOMPUTE: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with every key written again (this thread, `--recompute-keys`,
/// ADR-0175 decision 5): the key of a definition whose rows are those of
/// its entry is not taken from the entry but written as for any other
/// definition and compared with it (`Stats::key_mismatches`).
pub fn with_recompute<T>(f: impl FnOnce() -> T) -> T {
    let prev = RECOMPUTE.with(|a| a.replace(true));
    let r = f();
    RECOMPUTE.with(|a| a.set(prev));
    r
}

/// Identity of this compiler build: package version and a digest of its
/// sources and pinned toolchain file (`build.rs`).
pub fn compiler_id() -> String {
    ID_OVERRIDE.with(|o| o.borrow().clone()).unwrap_or_else(|| {
        format!(
            "{}+{}",
            env!("CARGO_PKG_VERSION"),
            env!("BMB_SOURCE_DIGEST")
        )
    })
}

/// Test hook: runs `f` as if the compiler identity were `id` (on this
/// thread), to show that a compiler change invalidates every entry.
#[doc(hidden)]
pub fn with_compiler_id<T>(id: &str, f: impl FnOnce() -> T) -> T {
    let prev = ID_OVERRIDE.with(|o| o.replace(Some(id.to_string())));
    let r = f();
    ID_OVERRIDE.with(|o| *o.borrow_mut() = prev);
    r
}

/// Test hook: runs `f` with auditing on (this thread). A cache hit is then
/// recomputed anyway and compared with the stored result; differences are
/// reported in `Stats::audit_mismatches` and the recomputed result is used.
#[doc(hidden)]
pub fn with_audit<T>(f: impl FnOnce() -> T) -> T {
    let prev = AUDIT.with(|a| a.replace(true));
    let r = f();
    AUDIT.with(|a| a.set(prev));
    r
}

/// What the incremental cache did in one run. Paths are in processing order.
#[derive(Default, Clone, Debug)]
pub struct Stats {
    /// Definitions whose obligations were encoded (and solved or looked up
    /// in the proof cache).
    pub encoded: Vec<String>,
    /// Definitions whose proof result came from this cache.
    pub reused: Vec<String>,
    /// Definitions lowered to IR.
    pub lowered: Vec<String>,
    /// Definitions whose IR came from this cache.
    pub ir_reused: Vec<String>,
    /// Lines of the cache file ignored because they were damaged.
    pub damaged: usize,
    /// Audit only: definitions whose stored result differs from the recomputed one.
    pub audit_mismatches: Vec<String>,
    /// Definitions looked up whose rows are those of their entry (ADR-0175
    /// decision 3): *clean*. Their keys are taken from the entry and not
    /// written, except under `--recompute-keys`, which writes and compares
    /// them.
    pub clean: usize,
    /// Definitions judged dirty whose entry was found under their own path
    /// by the keys written now: the rows changed and the key did not (a
    /// renamed item it reads; an entry that has no rows yet).
    pub dirty_unchanged: usize,
    /// Clean definitions whose key written now is not the one of their
    /// entry (`--recompute-keys` writes the keys, lists them and fails):
    /// equal rows did not give the equal key.
    pub key_mismatches: Vec<String>,
}

/// One row of a definition's proof key that is not the same for every
/// definition (ADR-0065 §2): what it is (`self` the
/// definition's qualified text, `component` its recursive component,
/// `callee` an executable callee's contract, `spec` a revealed `spec fn`'s
/// text, `names` a `spec fn` named only, `decl` a `spec fn`'s SMT
/// declaration, `type` a data type's declaration, `invariant` a type
/// invariant's predicate text), the definition or type it is about, and a
/// digest of the row (empty for `names`, which only says the name is there).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRead {
    pub kind: &'static str,
    pub path: String,
    pub digest: String,
}

/// A definition's proof key as rows: the read set of its proof, by name.
/// Two versions of a program with the same rows give a definition the same
/// proof key (the other rows of the key, compiler, solver and query header,
/// are the same for every definition); the key itself names nothing, so a
/// rename keeps it.
#[derive(Clone, Debug)]
pub struct DefReads {
    pub kind: FnKind,
    pub key: String,
    /// What its `#[uses]` reveals (full paths, a trait method's with every
    /// impl's).
    pub uses: Vec<String>,
    pub reads: Vec<KeyRead>,
    /// What another definition's key takes of this one: as a callee, its
    /// contract (`callee` row digest; a spec fn's `spec` row is its `self`
    /// row), and a spec fn's declaration (`decl` row digest).
    pub contract: String,
    pub decl: Option<String>,
}

/// The read set of every definition's proof, from the incremental proof
/// keys (`bmb reads`), and each data type's digest (the row
/// a reader's key takes of it).
pub fn proof_reads(
    p: &Program,
    t: &Tables,
) -> (BTreeMap<String, DefReads>, BTreeMap<String, String>) {
    let rows = Session::rows(p, t);
    let types = t
        .adts
        .iter()
        .map(|(path, a)| (path.clone(), crate::sha256::hex(adt_line(a).as_bytes())))
        .collect();
    (rows, types)
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

/// A path field of a line: escaped, and a space (a trait impl function,
/// `<unit::Sq as unit::Shape>::area`) as `\s` so fields stay separated.
pub(crate) fn escape_path(s: &str) -> String {
    escape(s).replace(' ', "\\s")
}

pub(crate) fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next()? {
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                's' => out.push(' '),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn line_digest(kind: &str, path: &str, key: &str, payload: &str) -> String {
    crate::sha256::hex(format!("{kind}\n{path}\n{key}\n{payload}").as_bytes())
}

/// A line of the cache file not checked yet: (key, digest, escaped payload).
type RawLine = (String, String, String);

/// The cache file: (kind, definition path) -> (key, payload).
#[derive(Default)]
struct Store {
    entries: BTreeMap<(String, String), (String, String)>,
    /// Lazy load only (`Store::load_lazy`): lines not checked yet, by slot,
    /// in file order. A slot's value is its last line whose digest holds,
    /// as in an eager load; it is checked when looked up, written or saved.
    pending: BTreeMap<(String, String), Vec<RawLine>>,
    changed: bool,
    damaged: usize,
    /// The slots by (kind, key), for `find`: made at the first search and
    /// kept up from then on. A run in which every definition finds its
    /// entry under its own path never makes it.
    by_key: Option<ByKey>,
}

/// The paths of the slots that hold a key, by (kind, key).
#[derive(Default)]
struct ByKey {
    /// Of `Store::entries`: the paths whose entry has the key.
    entries: BTreeMap<(String, String), BTreeSet<String>>,
    /// Of `Store::pending`: the paths one of whose lines has the key. A
    /// slot settled since is still listed (`find` passes over it).
    pending: BTreeMap<(String, String), BTreeSet<String>>,
}

/// Checks one line's digest; the payload when it holds.
fn check_line(kind: &str, path: &str, (key, sum, payload): &RawLine) -> Option<(String, String)> {
    let payload = unescape(payload)?;
    (line_digest(kind, path, key, &payload) == *sum).then(|| (key.clone(), payload))
}

impl Store {
    /// Loads and checks every line.
    fn load(dir: &Path, id: &str) -> Store {
        let mut s = Store::load_lazy(dir, id);
        for (slot, lines) in std::mem::take(&mut s.pending) {
            s.settle(slot, lines);
        }
        s
    }

    /// Loads the lines without checking their digests: a
    /// session that proves a few definitions checks only the lines it
    /// reads, and the rest when it saves.
    fn load_lazy(dir: &Path, id: &str) -> Store {
        let mut s = Store::default();
        let Ok(text) = std::fs::read_to_string(dir.join(FILE)) else {
            return s;
        };
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) || lines.next() != Some(&format!("id {id}")) {
            // Another format or another compiler: nothing is usable.
            s.changed = true;
            return s;
        }
        for line in lines {
            let mut it = line.splitn(5, ' ');
            match (it.next(), it.next(), it.next(), it.next(), it.next()) {
                (Some(kind), Some(path), Some(key), Some(sum), Some(payload))
                    if let Some(path) = unescape(path) =>
                {
                    s.pending
                        .entry((kind.to_string(), path))
                        .or_default()
                        .push((key.to_string(), sum.to_string(), payload.to_string()))
                }
                _ => {
                    s.damaged += 1;
                    s.changed = true;
                }
            }
        }
        s
    }

    /// Checks the pending lines of `slot` into `entries`.
    fn settle(&mut self, slot: (String, String), lines: Vec<RawLine>) {
        for raw in &lines {
            match check_line(&slot.0, &slot.1, raw) {
                Some(v) => self.set(slot.clone(), v),
                None => {
                    self.damaged += 1;
                    self.changed = true;
                }
            }
        }
    }

    /// Sets the entry of `slot`, keeping the index by key.
    fn set(&mut self, slot: (String, String), value: (String, String)) {
        let key = value.0.clone();
        let old = self.entries.insert(slot.clone(), value);
        let Some(ix) = &mut self.by_key else { return };
        let (kind, path) = slot;
        if let Some((old, _)) = old {
            if old == key {
                return;
            }
            let at = (kind.clone(), old);
            if let Some(paths) = ix.entries.get_mut(&at) {
                paths.remove(&path);
                if paths.is_empty() {
                    ix.entries.remove(&at);
                }
            }
        }
        ix.entries.entry((kind, key)).or_default().insert(path);
    }

    fn get(&self, kind: &str, path: &str, key: &str) -> Option<String> {
        let slot = (kind.to_string(), path.to_string());
        let (k, p) = match self.entries.get(&slot) {
            Some(v) => v.clone(),
            None => self
                .pending
                .get(&slot)?
                .iter()
                .rev()
                .find_map(|raw| check_line(kind, path, raw))?,
        };
        (k == key).then_some(p)
    }

    /// The key and payload of slot (`kind`, `path`), whatever its key: the
    /// rows of an entry are compared before any key is written (`get`
    /// answers under a key).
    fn slot(&self, kind: &str, path: &str) -> Option<(String, String)> {
        let slot = (kind.to_string(), path.to_string());
        match self.entries.get(&slot) {
            Some(v) => Some(v.clone()),
            None => self
                .pending
                .get(&slot)?
                .iter()
                .rev()
                .find_map(|raw| check_line(kind, path, raw)),
        }
    }

    /// Any entry of `kind` stored under `key`, whatever its path: proof
    /// keys name nothing, so a renamed definition finds the
    /// entry its old name stored. Of several, the first by path among the
    /// checked entries, then among the slots not checked yet; they are
    /// found through the index by key, not by going through the store.
    fn find(&mut self, kind: &str, key: &str) -> Option<String> {
        if self.by_key.is_none() {
            let mut ix = ByKey::default();
            for ((k, path), (stored, _)) in &self.entries {
                ix.entries
                    .entry((k.clone(), stored.clone()))
                    .or_default()
                    .insert(path.clone());
            }
            for ((k, path), lines) in &self.pending {
                for (stored, _, _) in lines {
                    ix.pending
                        .entry((k.clone(), stored.clone()))
                        .or_default()
                        .insert(path.clone());
                }
            }
            self.by_key = Some(ix);
        }
        let ix = self.by_key.as_ref()?;
        let at = (kind.to_string(), key.to_string());
        if let Some(path) = ix.entries.get(&at).and_then(|paths| paths.first()) {
            return self
                .entries
                .get(&(at.0, path.clone()))
                .map(|(_, p)| p.clone());
        }
        ix.pending.get(&at)?.iter().find_map(|path| {
            // A slot's value is its last line whose digest holds (`get`).
            let (k, p) = self
                .pending
                .get(&(at.0.clone(), path.clone()))?
                .iter()
                .rev()
                .find_map(|raw| check_line(kind, path, raw))?;
            (k == key).then_some(p)
        })
    }

    fn put(&mut self, kind: &str, path: &str, key: String, payload: String) {
        let slot = (kind.to_string(), path.to_string());
        if let Some(lines) = self.pending.remove(&slot) {
            self.settle(slot.clone(), lines);
        }
        if self.entries.get(&slot) != Some(&(key.clone(), payload.clone())) {
            self.set(slot, (key, payload));
            self.changed = true;
        }
    }

    fn save(&mut self, dir: &Path, id: &str) -> std::io::Result<()> {
        for (slot, lines) in std::mem::take(&mut self.pending) {
            self.settle(slot, lines);
        }
        if !self.changed {
            return Ok(());
        }
        std::fs::create_dir_all(dir)?;
        let mut out = format!("{MAGIC}\nid {id}\n");
        for ((kind, path), (key, payload)) in &self.entries {
            out.push_str(&format!(
                "{kind} {} {key} {} {}\n",
                escape_path(path),
                line_digest(kind, path, key, payload),
                escape(payload)
            ));
        }
        let tmp = dir.join(format!("{FILE}.tmp"));
        crate::workspace::write_new(&tmp, &out)?;
        std::fs::rename(tmp, dir.join(FILE))
    }
}

/// The payload of a line of kind `P`: the obligations, the resource units
/// in all and at most, the digest of the script, the proved obligations as
/// node positions, the full key and the fields read of each struct
/// (`masks_text`), split at single spaces.
struct ProofEntry<'a> {
    obligations: usize,
    rlimit_total: u64,
    rlimit_max: u64,
    script_sha: &'a str,
    nodes: &'a str,
    full: &'a str,
    masks: BTreeMap<usize, Mask>,
}

impl<'a> ProofEntry<'a> {
    fn parse(payload: &'a str) -> Option<ProofEntry<'a>> {
        let mut it = payload.split(' ');
        let entry = ProofEntry {
            obligations: it.next()?.parse().ok()?,
            rlimit_total: it.next()?.parse().ok()?,
            rlimit_max: it.next()?.parse().ok()?,
            script_sha: it.next()?,
            nodes: it.next()?,
            full: it.next()?,
            masks: parse_masks(it.next()?)?,
        };
        it.next().is_none().then_some(entry)
    }
}

/// A stored proof result, relocated to the definition's current span.
pub struct ProofHit {
    pub status: FnStatus,
    pub proved: Vec<ObKey>,
    script_sha: String,
}

/// Obligation keys inside `span`, relative to its start. `None` when one
/// lies outside (then nothing is stored).
fn relative(keys: &[ObKey], span: Span) -> Option<Vec<(&'static str, u32, u32)>> {
    let mut v = Vec::new();
    for &(code, file, lo, hi) in keys {
        if file != span.file || lo < span.lo || hi > span.hi || lo > hi {
            return None;
        }
        v.push((code, lo - span.lo, hi - span.lo));
    }
    v.sort();
    v.dedup();
    Some(v)
}

fn rel_text(rel: &[(&'static str, u32, u32)]) -> String {
    if rel.is_empty() {
        return "-".into();
    }
    rel.iter()
        .map(|(c, a, b)| format!("{c}:{a}:{b}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn code_static(code: &str) -> Option<&'static str> {
    crate::diag::CODES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(c, _)| *c)
}

/// The spans of a definition's syntax nodes in a fixed order: its name,
/// parameters, result, contract, then its body, depth first (ADR-0059 §4).
/// The order follows the tree, not the text: two texts with the same
/// qualified normal form (which the proof key holds) list the same nodes,
/// whatever their layout, comments or (with T1-ID-02b) names. Attributes are
/// left out: their order in the source is not the normal form's, and no
/// obligation lies on one. A path is one node whatever its length: `f(x)`
/// inside unit `u` and `u::f(x)` elsewhere have the same qualified text, and
/// a proof stored under one is found for the other.
fn node_spans(f: &FnDef) -> Vec<Span> {
    use crate::ast::*;
    fn path(p: &[Ident], out: &mut Vec<Span>) {
        if let (Some(a), Some(b)) = (p.first(), p.last()) {
            out.push(a.span.to(b.span));
        }
    }
    fn ty(t: &Type, out: &mut Vec<Span>) {
        out.push(t.span);
        match &t.kind {
            TypeKind::Named { args, .. } => args.iter().for_each(|a| ty(a, out)),
            TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
                ty(e, out)
            }
            TypeKind::Ref { inner, .. } => ty(inner, out),
            _ => {}
        }
    }
    fn block(b: &Block, out: &mut Vec<Span>) {
        out.push(b.span);
        for s in &b.stmts {
            stmt(s, out);
        }
        if let Some(t) = &b.tail {
            expr(t, out);
        }
    }
    fn stmt(s: &Stmt, out: &mut Vec<Span>) {
        match s {
            Stmt::Let {
                name,
                ty: t,
                init,
                span,
                ..
            } => {
                out.push(*span);
                out.push(name.span);
                ty(t, out);
                expr(init, out);
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                out.push(*span);
                expr(target, out);
                expr(value, out);
            }
            Stmt::While {
                label,
                cond,
                invariants,
                decreases,
                body,
                span,
            } => {
                out.push(*span);
                out.extend(label.iter().map(|l| l.span));
                expr(cond, out);
                invariants.iter().for_each(|e| expr(e, out));
                decreases.iter().for_each(|e| expr(e, out));
                block(body, out);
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
                out.push(*span);
                out.extend(label.iter().map(|l| l.span));
                out.push(var.span);
                expr(lo, out);
                expr(hi, out);
                invariants.iter().for_each(|e| expr(e, out));
                block(body, out);
            }
            Stmt::Assert { cond, span, .. } | Stmt::Assume { cond, span, .. } => {
                out.push(*span);
                expr(cond, out);
            }
            Stmt::Proof { body, span } => {
                out.push(*span);
                block(body, out);
            }
            Stmt::LetFields {
                path: p,
                fields,
                init,
                span,
            } => {
                out.push(*span);
                path(p, out);
                out.extend(fields.iter().map(|i| i.span));
                expr(init, out);
            }
            Stmt::Expr(e) => expr(e, out),
        }
    }
    fn expr(e: &Expr, out: &mut Vec<Span>) {
        out.push(e.span);
        match &e.kind {
            ExprKind::Closure(_) => {}
            ExprKind::Call {
                path: p,
                targs,
                args,
                ..
            } => {
                path(p, out);
                for t in targs {
                    out.push(t.span);
                    t.args.iter().for_each(|a| ty(a, out));
                }
                args.iter().for_each(|a| expr(a, out));
            }
            ExprKind::Method { recv, name, args } => {
                expr(recv, out);
                out.push(name.span);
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
            | ExprKind::Try(x) => expr(x, out),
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
            ExprKind::Array(xs) => xs.iter().for_each(|x| expr(x, out)),
            ExprKind::Repeat {
                value, count_span, ..
            } => {
                expr(value, out);
                out.push(*count_span);
            }
            ExprKind::Quant {
                q: _,
                binders,
                body,
            } => {
                for b in binders {
                    out.push(b.name.span);
                    ty(&b.ty, out);
                }
                expr(body, out);
            }
            ExprKind::StructLit {
                path: p,
                fields,
                rest,
            } => {
                path(p, out);
                for (n, x) in fields {
                    out.push(n.span);
                    expr(x, out);
                }
                rest.iter().for_each(|r| expr(r, out));
            }
            ExprKind::Path(p) => path(p, out),
            ExprKind::Var(i) => out.push(i.span),
            ExprKind::Field { base, name } => {
                expr(base, out);
                out.push(name.span);
            }
            ExprKind::Match { scrut, arms } => {
                expr(scrut, out);
                for a in arms {
                    out.push(a.span);
                    out.push(a.pat.span);
                    path(&a.pat.path, out);
                    out.extend(a.pat.binds.iter().flatten().map(|i| i.span));
                    expr(&a.body, out);
                }
            }
            ExprKind::Return(x) => x.iter().for_each(|x| expr(x, out)),
            ExprKind::Loop {
                label,
                invariants,
                decreases,
                body,
            } => {
                out.extend(label.iter().map(|l| l.span));
                invariants.iter().for_each(|e| expr(e, out));
                decreases.iter().for_each(|e| expr(e, out));
                block(body, out);
            }
            ExprKind::Break { label, value } => {
                out.extend(label.iter().map(|l| l.span));
                value.iter().for_each(|x| expr(x, out));
            }
            ExprKind::Continue { label } => out.extend(label.iter().map(|l| l.span)),
            ExprKind::Int(..)
            | ExprKind::ByteLit(_)
            | ExprKind::Float(_)
            | ExprKind::ByteStr(_)
            | ExprKind::StrLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::Bool(_)
            | ExprKind::Unit
            | ExprKind::Error => {}
        }
    }
    let mut out = vec![f.span, f.name.span];
    for p in &f.params {
        out.push(p.name.span);
        ty(&p.ty, &mut out);
    }
    out.extend(f.ret.name.iter().map(|n| n.span));
    ty(&f.ret.ty, &mut out);
    for e in f.requires.iter().chain(&f.ensures).chain(&f.decreases) {
        expr(e, &mut out);
    }
    block(&f.body, &mut out);
    out
}

/// Obligation keys as node positions in `f` (`node_spans`): the code and
/// the index of every node with the key's span, since nodes that share a
/// span in one text have spans of their own in another: the place written
/// and the place read are one in `a[i] += 1` and two in `a[i] = a[i] + 1`.
/// `None` when a key is no node of `f` (then nothing is stored).
fn to_nodes(keys: &[ObKey], f: &FnDef) -> Option<Vec<(&'static str, usize)>> {
    let nodes = node_spans(f);
    let mut at: BTreeMap<(u32, u32, u32), Vec<usize>> = BTreeMap::new();
    for (i, s) in nodes.iter().enumerate() {
        at.entry((s.file, s.lo, s.hi)).or_default().push(i);
    }
    let mut v = Vec::new();
    for &(code, file, lo, hi) in keys {
        v.extend(at.get(&(file, lo, hi))?.iter().map(|&i| (code, i)));
    }
    v.sort();
    v.dedup();
    Some(v)
}

fn nodes_text(v: &[(&'static str, usize)]) -> String {
    if v.is_empty() {
        return "-".into();
    }
    v.iter()
        .map(|(c, i)| format!("{c}@{i}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Parses a node position list and relocates it to `f`'s current spans.
fn from_nodes(text: &str, f: &FnDef) -> Option<Vec<ObKey>> {
    if text == "-" {
        return Some(Vec::new());
    }
    let nodes = node_spans(f);
    let mut v = Vec::new();
    for item in text.split(',') {
        let (code, i) = item.split_once('@')?;
        let s = nodes.get(i.parse::<usize>().ok()?)?;
        v.push((code_static(code)?, s.file, s.lo, s.hi));
    }
    Some(v)
}

/// One run's view of the cache: per-definition keys of the current program,
/// the stored entries, and counters.
pub struct Session {
    /// `None`: in memory only, never saved (`bmb lint`, `bmb uses`).
    dir: Option<PathBuf>,
    id: String,
    store: Store,
    audit: bool,
    /// A session that proves only these definitions (`new_for`): no other
    /// one is looked up or stored. The proof key of a definition is written
    /// when it is looked up, by the run's keyer (`Keyer::bucket_of`).
    only: Option<BTreeSet<String>>,
    /// The IR keys, in a run that generates code (`with_ir`); none before.
    ir_keys: BTreeMap<String, String>,
    /// Each data type's key line and the types it names, for the keys of
    /// instances (`with_ir`).
    adts: BTreeMap<String, (String, Vec<String>)>,
    pub stats: Stats,
}

/// What a lowered fragment needs besides its text: the
/// instances it calls (key, generic definition, substitution of its type
/// parameters) and the instance types it uses (their LLVM declarations).
#[derive(Default, Clone)]
pub struct IrDeps {
    pub wants: Vec<(String, String, BTreeMap<String, TypeKind>)>,
    pub used: Vec<TypeKind>,
}

/// A stored fragment: its IR, its run-time checks and its dependencies.
pub struct IrHit {
    pub ir: String,
    pub checks: u32,
    pub deps: IrDeps,
}

/// The instance a fragment is: its key and its type arguments.
pub type Instance<'a> = Option<(&'a str, &'a [TypeKind])>;

/// `deps` as payload lines (fields split by `\x1f`, types as `ty_str`).
fn deps_text(deps: &IrDeps) -> String {
    let mut out = format!("{}\n", deps.wants.len());
    for (key, callee, sub) in &deps.wants {
        out.push_str(&format!("{key}\x1f{callee}"));
        for (n, t) in sub {
            out.push_str(&format!("\x1f{n}\x1f{}", crate::check::ty_str(t)));
        }
        out.push('\n');
    }
    out.push_str(&format!("{}\n", deps.used.len()));
    for t in &deps.used {
        out.push_str(&format!("{}\n", crate::check::ty_str(t)));
    }
    out
}

/// The dependencies at the start of `text` and the rest.
fn parse_deps(text: &str) -> Option<(IrDeps, &str)> {
    let mut rest = text;
    let mut line = || -> Option<&str> {
        let (l, r) = rest.split_once('\n')?;
        rest = r;
        Some(l)
    };
    let mut deps = IrDeps::default();
    let w: usize = line()?.parse().ok()?;
    for _ in 0..w {
        let l = line()?;
        let mut it = l.split('\x1f');
        let key = it.next()?.to_string();
        let callee = it.next()?.to_string();
        let mut sub = BTreeMap::new();
        while let Some(n) = it.next() {
            sub.insert(n.to_string(), crate::check::parse_ty(it.next()?)?);
        }
        deps.wants.push((key, callee, sub));
    }
    let u: usize = line()?.parse().ok()?;
    for _ in 0..u {
        deps.used.push(crate::check::parse_ty(line()?)?);
    }
    Some((deps, rest))
}

/// The digest of a definition's script as the solver receives it
/// (canonical symbols, ADR-0063): the same for a renamed definition. A
/// comment line is no command, though its text (a message that quotes the
/// source) can hold parentheses, which `canonical` reads as one.
fn script_digest(script: &str) -> String {
    let lines: Vec<&str> = script.lines().filter(|l| !l.starts_with(';')).collect();
    crate::sha256::hex(crate::smt::canonical(&lines.join("\n")).as_bytes())
}

fn section(out: &mut String, tag: &str, text: &str) {
    out.push_str(&format!("{tag} {}\n{text}\n", text.len()));
}

/// A reference in a nameless proof key (ADR-0063 §4): an item, or a trait
/// method (its trait's path and its name).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Ref {
    Item(Key),
    Method(String, String),
}

impl Ref {
    /// The item as a row names it (ADR-0175 decision 1): its kind (`0` a
    /// definition, `1` a type, `2` a trait, `m` a trait method) and its
    /// full path, a method by its trait's path, a space and its name.
    fn item(&self) -> String {
        match self {
            Ref::Item(Key::Def(p)) => format!("0:{p}"),
            Ref::Item(Key::Type(p)) => format!("1:{p}"),
            Ref::Item(Key::Trait(p)) => format!("2:{p}"),
            Ref::Method(tr, m) => format!("m:{tr} {m}"),
        }
    }

    /// The inverse of `item`.
    fn of_item(text: &str) -> Option<Ref> {
        let (kind, path) = text.split_once(':')?;
        Some(match kind {
            "0" => Ref::Item(Key::Def(path.to_string())),
            "1" => Ref::Item(Key::Type(path.to_string())),
            "2" => Ref::Item(Key::Trait(path.to_string())),
            "m" => {
                let (tr, m) = path.split_once(' ')?;
                Ref::Method(tr.to_string(), m.to_string())
            }
            _ => return None,
        })
    }
}

/// Numbers what a proof key reads, `@0`, `@1`, .., in order of first
/// reference: the key's own positions, so no name is written.
#[derive(Default)]
struct Numbering {
    at: RefCell<BTreeMap<Ref, usize>>,
    order: RefCell<Vec<Ref>>,
    /// The fields the texts written so far name by position, by struct
    /// path (`Resolve::field`).
    named: RefCell<Fields>,
    /// A text names a field of a struct that is not known
    /// (`Resolve::field_unknown`).
    unknown: Cell<bool>,
}

/// Fields of structs, by struct path: the declaration positions.
type Fields = BTreeMap<String, BTreeSet<usize>>;

impl Numbering {
    fn number(&self, r: Ref) -> usize {
        if let Some(&k) = self.at.borrow().get(&r) {
            return k;
        }
        let k = self.order.borrow().len();
        self.order.borrow_mut().push(r.clone());
        self.at.borrow_mut().insert(r, k);
        k
    }

    fn has(&self, r: &Ref) -> bool {
        self.at.borrow().contains_key(r)
    }
}

impl Resolve for Numbering {
    fn entity(&self, key: &Key) -> String {
        format!("@{}", self.number(Ref::Item(key.clone())))
    }
    fn method(&self, trait_path: &str, name: &str) -> String {
        format!(
            "@{}",
            self.number(Ref::Method(trait_path.into(), name.into()))
        )
    }
    fn field(&self, ty: &str, at: usize) {
        let mut named = self.named.borrow_mut();
        match named.get_mut(ty) {
            Some(s) => {
                s.insert(at);
            }
            None => {
                named.insert(ty.to_string(), BTreeSet::from([at]));
            }
        }
    }
    fn field_unknown(&self) {
        self.unknown.set(true);
    }
}

/// References erased: orders the members of a recursive component that a
/// key reaches no other way.
struct Erased;

impl Resolve for Erased {
    fn entity(&self, _: &Key) -> String {
        "@?".into()
    }
    fn method(&self, _: &str, _: &str) -> String {
        "@?".into()
    }
}

/// References by kind and full path (`Ref::item`): the text a row's
/// digest is of (ADR-0175 decision 1). It is the third way of writing the
/// one text, beside the key's numbers (`Numbering`) and the erased form
/// (`Erased`): no number of any key is in it, so the digest is the same in
/// every key that takes this branch for the item. `asked` holds what the
/// printer asked for, each once, in the order asked: `r` and a reference,
/// `f`, a struct's path and a field's position, `u` for a field of a
/// struct that is not known.
#[derive(Default)]
struct ByPath {
    seen: RefCell<BTreeSet<String>>,
    asked: RefCell<String>,
}

impl ByPath {
    fn ask(&self, what: String) {
        if !self.seen.borrow().contains(&what) {
            let mut asked = self.asked.borrow_mut();
            asked.push_str(&what);
            asked.push('\n');
            self.seen.borrow_mut().insert(what);
        }
    }
}

impl Resolve for ByPath {
    fn entity(&self, key: &Key) -> String {
        let item = Ref::Item(key.clone()).item();
        self.ask(format!("r {item}"));
        format!("@{item}")
    }
    fn method(&self, trait_path: &str, name: &str) -> String {
        let item = Ref::Method(trait_path.into(), name.into()).item();
        self.ask(format!("r {item}"));
        format!("@{item}")
    }
    fn field(&self, ty: &str, at: usize) {
        self.ask(format!("f {ty} {at}"));
    }
    fn field_unknown(&self) {
        self.ask("u".to_string());
    }
}

/// A struct's fields that a definition's queries read, by declaration
/// position; `None`: the declaration whole.
type Mask = Option<BTreeSet<usize>>;

/// The definition a key is written for, as the reads of its key depend on
/// it: its path and those of the functions its proof starts in
/// (`verify::Tables::owners_of`), the recursive component of each, and what
/// its context reveals.
struct Context<'a> {
    paths: Vec<&'a str>,
    comps: Vec<&'a [&'a str]>,
    uses: BTreeSet<String>,
}

impl Context<'_> {
    fn members(&self) -> impl Iterator<Item = &&str> {
        self.comps.iter().copied().flatten()
    }
}

/// How a key reads one item it reaches (`Keyer::take`).
enum How {
    /// A definition: its whole text, its caller surface or its
    /// declaration.
    Def(crate::identity::Read),
    /// A struct read by fields, left as a mark (the bucket).
    Mark,
    /// A struct read by fields: those fields, or whole (`None`).
    Struct(Mask),
    /// A type every key reads whole, or a trait.
    Whole,
    /// A trait method.
    Method,
}

/// The branch a key takes for one item, by the name a row holds
/// (ADR-0175 decision 1), and how the item is read there.
struct Taken {
    branch: String,
    how: How,
}

/// One row of a key (ADR-0175 decision 1): the item, the branch taken for
/// it, and the digest of what was read of it.
struct Row {
    item: Ref,
    branch: String,
    digest: String,
}

/// The rows digest of an entry (ADR-0175 decision 2): over the context
/// row's digest and the digests of the rows in the key's order.
fn rows_digest(context: &str, rows: &[String]) -> String {
    let mut text = format!("rows\n{context}\n");
    for d in rows {
        text.push_str(d);
        text.push('\n');
    }
    crate::sha256::hex(text.as_bytes())
}

/// The payload of a line of kind `R`: the rows digest, then one line per
/// row with its item and its branch, split by the unit separator.
fn rows_text(context: &str, rows: &[Row]) -> String {
    let digests: Vec<String> = rows.iter().map(|r| r.digest.clone()).collect();
    let mut out = rows_digest(context, &digests);
    for r in rows {
        out.push_str(&format!("\n{}\x1f{}", r.item.item(), r.branch));
    }
    out
}

/// The rows digest and the rows (item, branch) of an `R` payload.
fn parse_rows(payload: &str) -> Option<(&str, Vec<(Ref, &str)>)> {
    let mut lines = payload.split('\n');
    let digest = lines.next()?;
    let mut rows = Vec::new();
    for l in lines {
        let (item, branch) = l.split_once('\x1f')?;
        rows.push((Ref::of_item(item)?, branch));
    }
    Some((digest, rows))
}

/// How a key reads the structs it may read by fields (ADR-0164 decision 3).
enum Masks<'a> {
    /// No field: the key a stored entry is found by.
    Bucket,
    /// The fields an encoding read, by struct path.
    Found(&'a crate::verify::FieldReads),
    /// The fields a stored entry names, by the number its key gave the
    /// struct.
    Stored(&'a BTreeMap<usize, Mask>),
}

/// The structs a key may read by fields, and what it reads of each one it
/// reaches (`used`: by the key's number).
struct ByFields<'a> {
    /// Structs every key reads whole (`Keyer::whole`).
    whole: &'a BTreeSet<String>,
    masks: Masks<'a>,
    used: RefCell<BTreeMap<usize, Mask>>,
    /// Whether a struct was written as a mark (`struct ?`): with none, the
    /// key is the same text whatever the masks (`Keyer::bucket_of`).
    marked: Cell<bool>,
    /// Touch audit only (`Keyer::holds`): what the key holds of each item
    /// it reaches.
    held: Option<RefCell<Holds>>,
    /// With `Masks::Found`: the fields the key's own texts name, found by
    /// an earlier pass over them (`Keyer::full`); the key holds them with
    /// the fields the encoding read.
    named: &'a Fields,
    /// With `Masks::Found`: every struct whole.
    all: bool,
    /// What this pass found (`Pass`).
    found: RefCell<Pass>,
    /// The rows of the key, when they are asked for (`Keyer::write`): one
    /// for each text written, in the key's order.
    rows: Option<RefCell<Vec<Row>>>,
}

/// What one writing of a key's texts found: the fields they name, whether
/// one names a field of a struct that is not known, and the data types the
/// key reaches.
#[derive(Default)]
struct Pass {
    named: Fields,
    unknown: bool,
    reached: BTreeSet<String>,
}

/// The validity of a declaration (`verify::invariants_reached`): the
/// invariant predicates its fields hold, and whether a type parameter is
/// among them.
pub type ValidRow = (Vec<String>, bool);

/// What a definition's full key holds of the items it reaches, by path
/// (`crate::touch`). Of a type: `whole rule` (`Keyer::whole`), `whole enum`,
/// `whole read` (a struct read by fields whose every field was read),
/// `fields` and the positions, with `valid` when the key writes the row of
/// its validity. Of a definition: `body`, `caller`, `decl`, or `decl reads`
/// and the leaves its SMT function takes.
#[derive(Default)]
pub struct Holds {
    pub types: BTreeMap<String, String>,
    pub defs: BTreeMap<String, String>,
    /// The trait methods it reaches, `trait::name`.
    pub methods: BTreeSet<String>,
    /// Every struct is whole because a type the proof read was not among
    /// the types the key reached by fields (`Keyer::full`).
    pub widened: bool,
}

/// What the queries of definition `path` read, without names (ADR-0063 §4): `@0` is the definition's whole nameless text
/// (`identity::Ids`: binders by position, fields and variants by
/// declaration position, built-ins by name), and each item it reaches gets
/// the next number at its first reference and, once, the text its queries
/// read of it, the same reads as the named rows (`proof_reads`):
///
/// - an executable or proof function: its caller surface;
/// - a `spec fn` revealed by `#[uses]`, in the recursive component, or a
///   type's invariant: its whole text; any other `spec fn`: its
///   declaration;
/// - a data type: its declaration (fields and payloads, ADR-0027);
/// - a trait method: its declaration and the functions that define it.
///
/// Members of the component that nothing reaches come last, ordered by
/// their text with references erased (then path; a tie that remains costs
/// at most a rebuild after a rename). That order is the component's, the
/// same in the key of each member: it is written once
/// (`Keyer::unreached_order`). Two programs give a definition the
/// same text exactly when its read set is the same up to a renaming, and a
/// renaming changes no query (canonical symbols, ADR-0063 §1, §2).
fn nameless_reads(k: &Keyer, cx: &Context, fields: &ByFields) -> String {
    let n = Numbering::default();
    for p in &cx.paths {
        n.number(Ref::Item(Key::Def(p.to_string())));
    }
    // The numbers given to members that nothing reached: their rows say so.
    let mut unreached: BTreeSet<usize> = BTreeSet::new();
    let mut out = String::new();
    let mut i = 0;
    loop {
        while i < n.order.borrow().len() {
            let r = n.order.borrow()[i].clone();
            let taken = k.take(cx, fields, &r, Some(i), unreached.contains(&i));
            match &taken.how {
                How::Mark => fields.marked.set(true),
                How::Struct(mask) => {
                    fields.used.borrow_mut().insert(i, mask.clone());
                }
                _ => {}
            }
            if let Some(h) = &fields.held {
                k.hold(&mut h.borrow_mut(), fields, &r, &taken.how);
            }
            let text = k.text(&r, &taken.how, &n);
            out.push_str(&format!("@{i}\n{text}"));
            if let Some(rows) = &fields.rows {
                let digest = k.row(&r, &taken);
                rows.borrow_mut().push(Row {
                    item: r,
                    branch: taken.branch,
                    digest,
                });
            }
            i += 1;
        }
        // The first member nothing has reached, in the component's order
        // (`Keyer::unreached_order`), which no key changes.
        let reached = |q: &&str| n.has(&Ref::Item(Key::Def(q.to_string())));
        if cx.members().all(&reached) {
            break;
        }
        let orders = cx.paths.iter().map(|p| k.unreached_order(p));
        match orders.flat_map(|o| o.to_vec()).find(|q| !reached(q)) {
            Some(q) => unreached.insert(n.number(Ref::Item(Key::Def(q.to_string())))),
            None => break,
        };
    }
    for comp in &cx.comps {
        let mut members: Vec<usize> = comp
            .iter()
            .map(|q| n.number(Ref::Item(Key::Def(q.to_string()))))
            .collect();
        members.sort();
        let members: Vec<String> = members.iter().map(|k| format!("@{k}")).collect();
        out.push_str(&format!("component {}\n", members.join(" ")));
    }
    *fields.found.borrow_mut() = Pass {
        named: n.named.take(),
        unknown: n.unknown.get(),
        reached: n
            .order
            .borrow()
            .iter()
            .filter_map(|r| match r {
                Ref::Item(Key::Type(p)) => Some(p.clone()),
                _ => None,
            })
            .collect(),
    };
    out
}

/// The validity of a struct read by fields, as its key text ends
/// (ADR-0172): `valid` and the invariant predicates its declaration's
/// fields hold, by the key's numbers, and `param` when a type parameter is
/// among them; nothing when its values' validity is `true`, so the key of
/// a struct without one is as before.
fn valid_line(v: Option<&(Vec<String>, bool)>, res: &dyn Resolve) -> String {
    let Some((preds, param)) = v else {
        return String::new();
    };
    if preds.is_empty() && !param {
        return String::new();
    }
    let mut row = String::from("valid");
    for p in preds {
        row.push(' ');
        row.push_str(&res.entity(&Key::Def(p.clone())));
    }
    if *param {
        row.push_str(" param");
    }
    row + "\n"
}

/// What a proof key is computed from, for one program: the key of a
/// definition is its bucket (`bucket`), and under it the key with the
/// fields an encoding read (`with_fields`).
///
/// **Structs read by fields (ADR-0164 decision 3).** A query holds a
/// struct's field only when it reads it, so a key need not hold the
/// others. Which fields an encoding reads is known after it ran
/// (`verify::fields_read`: the symbols of the script, followed back through
/// the types). An entry is therefore stored under the *bucket*: the key with
/// every such struct left as a mark. The entry holds the fields read of
/// each struct the key reaches, by the key's own number of the struct, and
/// the *full* key: the key again with those fields (position and type) in
/// place of the mark. A lookup finds the entry by the bucket, computes the
/// full key of the current program from the entry's fields, and reuses the
/// entry when the two are the same. A field that was not read is in neither
/// key: adding one, or changing its type, reuses the proof. A field the
/// key's own texts name is read, in the script or not: an obligation can be
/// decided from its declared type alone (`Keyer::full`, ADR-0174). Read whole, as
/// before: recursive structs, structs with an invariant, and the types
/// those name. A struct inside an enum is read whole where a query declares
/// the enum's datatype, which comes with every selector
/// (`verify::fields_read`), not wherever the program has such an enum: an
/// enum added elsewhere then changes no other key (ADR-0171).
pub struct Keyer<'p> {
    t: &'p Tables,
    ids: crate::identity::Ids<'p>,
    defs: BTreeMap<String, (String, &'p FnDef)>,
    kinds: BTreeMap<String, FnKind>,
    invariants: BTreeSet<String>,
    leaf_reads: BTreeMap<String, String>,
    /// The SMT declaration of each spec fn (`verify::spec_decl_map`), the
    /// row `decl` of a key.
    decls: BTreeMap<String, String>,
    generic: BTreeSet<String>,
    whole: BTreeSet<String>,
    /// Of each struct read by fields, the validity of its whole
    /// declaration (`verify::invariants_reached` of its field types): the
    /// invariant predicates its fields hold, and whether a type parameter
    /// is among them (ADR-0172).
    valid: BTreeMap<String, (Vec<String>, bool)>,
    /// Of each struct read by fields, the facts its values bring whether
    /// a field is read or not (`verify::fact_leaves` of its field types),
    /// as the line its key text ends with (ADR-0176); no line without one.
    facts: BTreeMap<String, String>,
    head: String,
    /// The definitions that have a key: those with a body
    /// (`check::defs_of`). `defs` holds the declarations of trait methods
    /// too.
    keyed: BTreeSet<String>,
    /// The members of each recursive component, by path.
    members: BTreeMap<usize, Vec<&'p str>>,
    /// Of a component, its members by their text with references erased,
    /// then by path (`unreached_order`), written at the first key that
    /// needs it.
    erased: RefCell<BTreeMap<usize, std::rc::Rc<Vec<&'p str>>>>,
    /// The bucket of each definition asked for and whether it is its full
    /// key (`bucket_of`).
    buckets: RefCell<BTreeMap<String, (String, bool)>>,
    /// The digest of each row asked for, by item and branch (`row`): a
    /// row's text is written once in a run (ADR-0175 decision 3).
    rows: RefCell<BTreeMap<(Ref, String), String>>,
}

impl<'p> Keyer<'p> {
    /// The keyer of a checked program. It encodes nothing, but reads the
    /// declarations of the spec fns off the encoder's view of the program
    /// (`verify::spec_decl_map`); a run that has that view passes its own
    /// (`with_specs`).
    pub fn new(p: &'p Program, t: &'p Tables) -> Keyer<'p> {
        Keyer::with_specs(p, t, crate::verify::spec_decl_map(p, t))
    }

    /// `new` with the declarations of the spec fns `spec`, which are
    /// `verify::spec_decl_map` of the same program.
    pub fn with_specs(p: &'p Program, t: &'p Tables, spec: crate::verify::SpecDecls) -> Keyer<'p> {
        let defs = crate::check::defs_of(p, &t.fns);
        let decls_of_traits = crate::check::trait_decls(p);
        let kinds = defs
            .iter()
            .chain(&decls_of_traits)
            .map(|(p, _, f)| (p.clone(), f.kind))
            .collect();
        let generic = defs
            .iter()
            .filter(|(q, _, f)| {
                f.kind == FnKind::Spec && t.fns.get(q).is_some_and(|s| !s.generics.is_empty())
            })
            .map(|(q, _, _)| q.clone())
            .collect();
        // Whole: a struct with an invariant, a struct that reaches
        // itself, and every type one of those names. Not the types an enum
        // names: those are read whole by the queries that declare the
        // enum's datatype (ADR-0171).
        let refs: BTreeMap<&str, Vec<String>> = t
            .adts
            .iter()
            .map(|(p, a)| (p.as_str(), adt_refs(a)))
            .collect();
        let reach = |from: &str| -> BTreeSet<String> {
            let mut seen = BTreeSet::new();
            let mut todo: Vec<String> = refs.get(from).cloned().unwrap_or_default();
            while let Some(x) = todo.pop() {
                if seen.insert(x.clone()) {
                    todo.extend(refs.get(x.as_str()).cloned().unwrap_or_default());
                }
            }
            seen
        };
        let mut whole = BTreeSet::new();
        for (path, a) in &t.adts {
            let below = reach(path);
            if a.inv.is_some() || below.contains(path) {
                whole.insert(path.clone());
                whole.extend(below);
            }
        }
        // A struct read by fields still brings the validity of every field
        // to each boundary its values cross (a `&mut` parameter at an exit,
        // a call's argument): the key holds that validity of the whole
        // declaration, the fields read or not (ADR-0172).
        let valid = t
            .adts
            .iter()
            .filter(|(p, _)| !whole.contains(*p))
            .filter_map(|(p, a)| match &a.kind {
                crate::check::AdtKind::Struct(fs) => Some((
                    p.clone(),
                    crate::verify::invariants_reached(
                        fs.iter().map(|(_, ft)| ft.clone()).collect(),
                        t,
                    ),
                )),
                crate::check::AdtKind::Enum(_) => None,
            })
            .collect();
        // A read of one leaf of an element brings the range of every
        // integer leaf and the bound of every length of the element, the
        // fields read or not: the key holds them for the whole declaration
        // (ADR-0176).
        let facts = t
            .adts
            .iter()
            .filter(|(p, _)| !whole.contains(*p))
            .filter_map(|(p, a)| match &a.kind {
                crate::check::AdtKind::Struct(fs) => {
                    let mut out = Vec::new();
                    for (_, ft) in fs {
                        crate::verify::fact_leaves(ft, t, 0, &mut out);
                    }
                    (!out.is_empty()).then(|| (p.clone(), format!("facts {}\n", out.join(" "))))
                }
                crate::check::AdtKind::Enum(_) => None,
            })
            .collect();
        // Each recursive component's definitions, by path.
        let known: BTreeSet<&str> = defs
            .iter()
            .chain(&decls_of_traits)
            .map(|(p, _, _)| p.as_str())
            .collect();
        let mut members: BTreeMap<usize, Vec<&'p str>> = BTreeMap::new();
        for (q, c) in &t.recursive {
            if known.contains(q.as_str()) {
                members.entry(*c).or_default().push(q.as_str());
            }
        }
        let mut head = String::from("proof\n");
        section(&mut head, "z3", crate::toolchain::z3_version());
        // Not in the header's text: the limit a proof was found under.
        section(
            &mut head,
            "memory",
            &crate::smt::query_memory_mb().to_string(),
        );
        section(
            &mut head,
            "header",
            &crate::sha256::hex(crate::verify::query_header().as_bytes()),
        );
        Keyer {
            t,
            ids: crate::identity::Ids::new(p, t),
            kinds,
            invariants: t.adts.values().filter_map(|a| a.inv.clone()).collect(),
            leaf_reads: spec.reads,
            decls: spec.decls,
            generic,
            whole,
            valid,
            facts,
            head,
            keyed: defs.iter().map(|(p, _, _)| p.clone()).collect(),
            members,
            erased: RefCell::default(),
            buckets: RefCell::default(),
            rows: RefCell::default(),
            defs: defs
                .into_iter()
                .chain(decls_of_traits)
                .map(|(p, u, f)| (p, (u, f)))
                .collect(),
        }
    }

    /// What the queries of a definition read of another definition `p`
    /// (`nameless_reads`); `revealed`: `p` is in its `#[uses]` or in its
    /// recursive component.
    fn read_of_def(&self, p: &str, revealed: bool) -> crate::identity::Read {
        use crate::identity::Read;
        match self.kinds.get(p) {
            Some(FnKind::Spec)
                if revealed || self.invariants.contains(p) || self.generic.contains(p) =>
            {
                Read::Body
            }
            Some(FnKind::Spec) => Read::Decl,
            _ => Read::Caller,
        }
    }

    /// The branch a key of the definition `cx` takes for item `r`
    /// (ADR-0175 decision 1), and how it reads the item there; `at` is the
    /// key's number of the item (`None`: it has none, a struct read by
    /// fields is a mark), `unreached` whether it got its number as a member
    /// of the component that nothing had reached. Nothing is written here:
    /// `text` writes what is read. A writing of a key and the comparison of
    /// an entry's rows (`rows_now`) both ask this one function.
    ///
    /// What the queries read of the item:
    ///
    /// - a definition: `body` (the definition itself; a `spec fn` revealed
    ///   by `#[uses]`, in the recursive component, a type's invariant, or
    ///   generic), `caller` (an executable or proof function), `decl` (any
    ///   other `spec fn`), `decl reads` (one whose SMT function takes
    ///   leaves of its parameters, `leaf_reads`), `member` (numbered as an
    ///   unreached member, read as one of the above);
    /// - a struct read by fields: `mark` (the bucket), `whole read`, or
    ///   `fields` and the positions joined by `.` (`-` for none);
    /// - any other type: `whole rule` (`Keyer::whole`) or `whole enum`;
    /// - a trait: `trait`; a trait method: `method`.
    fn take(
        &self,
        cx: &Context,
        fields: &ByFields,
        r: &Ref,
        at: Option<usize>,
        unreached: bool,
    ) -> Taken {
        use crate::identity::Read;
        let taken = |branch: &str, how: How| Taken {
            branch: branch.to_string(),
            how,
        };
        match r {
            Ref::Item(Key::Def(p)) => {
                let read = if cx.paths.contains(&p.as_str()) {
                    Read::Body
                } else {
                    self.read_of_def(p, cx.uses.contains(p) || cx.members().any(|q| q == p))
                };
                let branch = match (read, self.leaf_reads.get(p)) {
                    _ if unreached => "member",
                    (Read::Body, _) => "body",
                    (Read::Caller, _) => "caller",
                    (Read::Decl, Some(_)) => "decl reads",
                    (Read::Decl, None) => "decl",
                };
                taken(branch, How::Def(read))
            }
            Ref::Item(Key::Type(p)) if self.ids.is_struct(p) && !fields.whole.contains(p) => {
                let mask: Mask = match (&fields.masks, at) {
                    (Masks::Bucket, _) | (_, None) => return taken("mark", How::Mark),
                    (Masks::Found(crate::verify::FieldReads::All), _) => None,
                    (Masks::Found(crate::verify::FieldReads::Fields(_)), _) if fields.all => None,
                    (Masks::Found(crate::verify::FieldReads::Fields(m)), _) => {
                        // The fields the script reads and the fields the
                        // key's texts name (ADR-0174). Every field: the
                        // declaration whole, as where the script reads
                        // every field (`verify::fields_read`).
                        let mut s = m.get(p).cloned().unwrap_or_default();
                        s.extend(fields.named.get(p).into_iter().flatten().copied());
                        if s.contains(&crate::verify::WHOLE) || self.every_field(p, &s) {
                            None
                        } else {
                            Some(s)
                        }
                    }
                    (Masks::Stored(m), Some(at)) => {
                        m.get(&at).cloned().unwrap_or(Some(BTreeSet::new()))
                    }
                };
                let branch = match &mask {
                    None => "whole read".to_string(),
                    Some(s) if s.is_empty() => "fields -".to_string(),
                    Some(s) => {
                        let at: Vec<String> = s.iter().map(usize::to_string).collect();
                        format!("fields {}", at.join("."))
                    }
                };
                Taken {
                    branch,
                    how: How::Struct(mask),
                }
            }
            Ref::Item(Key::Type(p)) if fields.whole.contains(p) => taken("whole rule", How::Whole),
            Ref::Item(Key::Type(_)) => taken("whole enum", How::Whole),
            Ref::Item(Key::Trait(_)) => taken("trait", How::Whole),
            Ref::Method(..) => taken("method", How::Method),
        }
    }

    /// The text a key reads of item `r` read as `how` (`take`), references
    /// written by `res`: by the key's numbers in a key, by path in a row.
    fn text(&self, r: &Ref, how: &How, res: &dyn Resolve) -> String {
        use crate::identity::Read;
        match (r, how) {
            (Ref::Item(Key::Def(p)), How::Def(read)) => {
                let mut text = self.def_text(p, res, *read);
                // Another body can make it recursive: its definition then
                // has no instance under a bound variable (ADR-0075).
                if *read == Read::Body && self.t.recursive.contains_key(p) {
                    text += "recursive\n";
                }
                // Seen by name only, its SMT function still takes the
                // leaves its hidden value reads: a query of the definition
                // passes exactly those.
                match (read, self.leaf_reads.get(p)) {
                    (Read::Decl, Some(bits)) => format!("{text}reads {bits}\n"),
                    // Its body tells which leaves it takes, unless a
                    // trigger anywhere keeps them all (ADR-0189).
                    (Read::Body, _) if self.t.trigger_fns.contains(p) => text + "reads all\n",
                    _ => text,
                }
            }
            (Ref::Item(Key::Type(_)), How::Mark) => "struct ?\n".into(),
            (Ref::Item(Key::Type(p)), How::Struct(Some(s))) => {
                let text = self
                    .ids
                    .struct_fields_text(p, res, s)
                    .unwrap_or_else(|| format!("? {p}\n"));
                format!(
                    "{text}{}{}",
                    valid_line(self.valid.get(p), res),
                    self.facts.get(p).map_or("", String::as_str)
                )
            }
            (Ref::Item(k), _) => self
                .ids
                .read_text(k, res, Read::Body)
                .unwrap_or_else(|| format!("? {}\n", k.path())),
            (Ref::Method(tr, m), _) => self
                .ids
                .method_read(tr, m, res)
                .unwrap_or_else(|| format!("? {tr}::{m}\n")),
        }
    }

    /// Touch audit (`holds`): writes down what a key holds of item `r` read
    /// as `how`.
    fn hold(&self, h: &mut Holds, fields: &ByFields, r: &Ref, how: &How) {
        use crate::identity::Read;
        match (r, how) {
            (Ref::Item(Key::Def(p)), How::Def(read)) => {
                let held = match (read, self.leaf_reads.get(p)) {
                    (Read::Body, _) => "body".to_string(),
                    (Read::Caller, _) => "caller".to_string(),
                    (Read::Decl, Some(bits)) => format!("decl reads {bits}"),
                    (Read::Decl, None) => "decl".to_string(),
                };
                h.defs.insert(p.clone(), held);
            }
            (Ref::Item(Key::Type(p)), How::Struct(None)) => {
                h.types.insert(p.clone(), "whole read".to_string());
            }
            (Ref::Item(Key::Type(p)), How::Struct(Some(s))) => {
                let valid = valid_line(self.valid.get(p), &Erased);
                let at: Vec<String> = s.iter().map(usize::to_string).collect();
                let row = if valid.is_empty() { "" } else { " valid" };
                h.types
                    .insert(p.clone(), format!("fields {}{row}", at.join(".")));
            }
            (Ref::Item(Key::Type(p)), How::Whole) => {
                let held = if fields.whole.contains(p) {
                    "whole rule"
                } else {
                    "whole enum"
                };
                let kind = if self.ids.is_struct(p) {
                    "struct"
                } else {
                    "enum"
                };
                h.types.insert(p.clone(), format!("{held} ({kind})"));
            }
            (Ref::Method(tr, m), _) => {
                h.methods.insert(format!("{tr}::{m}"));
            }
            _ => {}
        }
    }

    /// The digest of the row of item `r` on the branch `taken` (ADR-0175
    /// decision 1), computed at its first use in the run and kept by item
    /// and branch (decision 3): the positions of a struct read by fields
    /// are in the branch, and nothing else of a key is in the text.
    fn row(&self, r: &Ref, taken: &Taken) -> String {
        let at = (r.clone(), taken.branch.clone());
        if let Some(d) = self.rows.borrow().get(&at) {
            return d.clone();
        }
        let d = self.row_written(r, taken);
        self.rows.borrow_mut().insert(at, d.clone());
        d
    }

    /// A row's digest, written: SHA-256 over the branch, the text `text`
    /// writes with each reference by kind and full path, and the
    /// references and fields the printer asked for, in the order asked
    /// (`ByPath`).
    #[inline(never)]
    fn row_written(&self, r: &Ref, taken: &Taken) -> String {
        let res = ByPath::default();
        let text = self.text(r, &taken.how, &res);
        let mut row = String::from("row\n");
        section(&mut row, "branch", &taken.branch);
        section(&mut row, "text", &text);
        section(&mut row, "asked", &res.asked.borrow());
        crate::sha256::hex(row.as_bytes())
    }

    /// The context row of a definition (ADR-0175 decision 1): a digest of
    /// what its key holds that is no text of an item: the key's head
    /// (solver version, memory limit, query header), the paths its context
    /// reveals, and the member paths of its recursive component. A body
    /// edit elsewhere can bring a definition into a component while no
    /// text its key reads changes: an executable member is read by its
    /// caller surface.
    fn context_row(&self, cx: &Context) -> String {
        let mut row = String::from("context\n");
        section(&mut row, "head", &self.head);
        let uses: Vec<&str> = cx.uses.iter().map(String::as_str).collect();
        section(&mut row, "uses", &uses.join("\n"));
        for comp in &cx.comps {
            section(&mut row, "component", &comp.join("\n"));
        }
        crate::sha256::hex(row.as_bytes())
    }

    /// The rows digest the stored rows `rows` (item and branch, in the
    /// key's order) of an entry of `path` give in this program, read with
    /// the entry's fields `masks` (ADR-0175 decision 3): for each row,
    /// `take` is asked for its item in this definition's context. `None`
    /// when a branch is not the stored one.
    #[inline(never)]
    fn rows_now(
        &self,
        path: &str,
        rows: &[(Ref, &str)],
        masks: &BTreeMap<usize, Mask>,
    ) -> Option<String> {
        let cx = self.context(path);
        let none = Fields::new();
        let fields = self.by_fields(Masks::Stored(masks), &none, false, false, false);
        let mut digests = Vec::with_capacity(rows.len());
        for (i, (r, branch)) in rows.iter().enumerate() {
            let taken = self.take(&cx, &fields, r, Some(i), *branch == "member");
            if taken.branch != *branch {
                return None;
            }
            digests.push(self.row(r, &taken));
        }
        Some(rows_digest(&self.context_row(&cx), &digests))
    }

    /// The payload of the `R` line of `path` (`rows_text`): the rows of
    /// its full key written with the fields `masks` of its entry.
    fn rows_of(&self, path: &str, masks: &BTreeMap<usize, Mask>) -> String {
        let none = Fields::new();
        let (_, fields) = self.write(path, Masks::Stored(masks), &none, false, false, true);
        let rows = fields.rows.as_ref().map(RefCell::take).unwrap_or_default();
        self.rows_payload(path, &rows)
    }

    /// The `R` payload of the rows `rows` a writing of `path`'s key
    /// collected.
    fn rows_payload(&self, path: &str, rows: &[Row]) -> String {
        let cx = self.context(path);
        rows_text(&self.context_row(&cx), rows)
    }

    /// The text a key reads of definition `p`, references written by `res`.
    fn def_text(&self, p: &str, res: &dyn Resolve, read: crate::identity::Read) -> String {
        self.ids
            .read_text(&Key::Def(p.to_string()), res, read)
            .unwrap_or_else(|| format!("? {p}\n"))
    }

    /// The members of `path`'s recursive component in the order a key
    /// numbers the ones nothing in it reaches: by the text another
    /// member's queries read of each, references erased, then by path.
    /// Neither depends on the member whose key is written (a member is
    /// revealed to every other one), so the order is one per component.
    fn unreached_order(&self, path: &str) -> std::rc::Rc<Vec<&'p str>> {
        let Some(c) = self.t.recursive.get(path) else {
            return Default::default();
        };
        if let Some(order) = self.erased.borrow().get(c) {
            return order.clone();
        }
        let mut rest: Vec<(String, &'p str)> = self
            .members
            .get(c)
            .into_iter()
            .flatten()
            .map(|q| (self.def_text(q, &Erased, self.read_of_def(q, true)), *q))
            .collect();
        rest.sort();
        let order = std::rc::Rc::new(rest.into_iter().map(|(_, q)| q).collect::<Vec<_>>());
        self.erased.borrow_mut().insert(*c, order.clone());
        order
    }

    /// A trait method names every impl's function too: a call with a
    /// known `Self` reads that impl's contract (ADR-0046 §4).
    fn impls_of(&self, w: &str) -> Vec<String> {
        let Some(tr) = self.t.fns.get(w).and_then(|s| s.trait_of.as_ref()) else {
            return Vec::new();
        };
        let m = w.rsplit("::").next().unwrap_or_default();
        self.t
            .trait_impls
            .iter()
            .filter(|i| &i.trait_path == tr)
            .map(|i| i.fn_path(m))
            .filter(|q| self.defs.contains_key(q.as_str()))
            .collect()
    }

    /// `#[uses(Trait::m)]` reveals every impl's definition of it.
    fn uses(&self, path: &str) -> BTreeSet<String> {
        let Some((unit, f)) = self.defs.get(path) else {
            return BTreeSet::new();
        };
        crate::verify::context_of(path, f, unit, self.t)
            .into_iter()
            .flat_map(|u| {
                let impls = self.impls_of(&u);
                std::iter::once(u).chain(impls)
            })
            .collect()
    }

    fn context<'a>(&'a self, path: &'a str) -> Context<'a> {
        let owners = self.t.owners_of(path).map(String::as_str);
        let paths: Vec<&str> = std::iter::once(path).chain(owners).collect();
        Context {
            comps: paths.iter().map(|p| self.comp(p)).collect(),
            uses: self.uses(path),
            paths,
        }
    }

    fn comp(&self, path: &str) -> &[&'p str] {
        self.t
            .recursive
            .get(path)
            .and_then(|c| self.members.get(c))
            .map_or(&[], Vec::as_slice)
    }

    fn key(&self, path: &str, masks: Masks) -> (String, BTreeMap<usize, Mask>) {
        let (key, used, _) = self.key_marked(path, masks);
        (key, used)
    }

    /// `key`, and whether a struct was written as a mark.
    fn key_marked(&self, path: &str, masks: Masks) -> (String, BTreeMap<usize, Mask>, bool) {
        let none = Fields::new();
        let (key, fields) = self.write(path, masks, &none, false, false, false);
        (key, fields.used.into_inner(), fields.marked.get())
    }

    /// The key of `path` written once: its digest and what the writing
    /// used and found; with `rows`, also the rows of the key
    /// (`ByFields::rows`). Not inlined, as `rows_now` and `row_written`
    /// are not: a profile then tells writing keys, comparing rows and
    /// writing rows apart.
    #[inline(never)]
    fn write<'a>(
        &'a self,
        path: &str,
        masks: Masks<'a>,
        named: &'a Fields,
        all: bool,
        held: bool,
        rows: bool,
    ) -> (String, ByFields<'a>) {
        let fields = self.by_fields(masks, named, all, held, rows);
        let cx = self.context(path);
        let mut pk = self.head.clone();
        section(&mut pk, "reads", &nameless_reads(self, &cx, &fields));
        (crate::sha256::hex(pk.as_bytes()), fields)
    }

    /// How one writing of a key, or one comparison of rows, reads the
    /// structs it may read by fields.
    fn by_fields<'a>(
        &'a self,
        masks: Masks<'a>,
        named: &'a Fields,
        all: bool,
        held: bool,
        rows: bool,
    ) -> ByFields<'a> {
        ByFields {
            whole: &self.whole,
            masks,
            used: RefCell::default(),
            marked: Cell::new(false),
            held: held.then(RefCell::default),
            named,
            all,
            found: RefCell::default(),
            rows: rows.then(RefCell::default),
        }
    }

    /// Whether `s` holds every field of struct `ty` (and the struct has
    /// one).
    fn every_field(&self, ty: &str, s: &BTreeSet<usize>) -> bool {
        match self.t.adts.get(ty).map(|a| &a.kind) {
            Some(crate::check::AdtKind::Struct(fs)) => {
                !fs.is_empty() && (0..fs.len()).all(|k| s.contains(&k))
            }
            _ => false,
        }
    }

    /// The full key of `path` for the fields `reads` of an encoding, with
    /// the fields read of each struct it reaches (by the key's numbers);
    /// `held`: also what it holds, by path (the touch audit).
    ///
    /// **The fields a key's texts name (ADR-0174).** The key's texts name
    /// fields by declaration position: the definition's own text, its
    /// callees' contracts, the bodies of the spec fns revealed to it. The
    /// encoder decides obligations from the declared type of such a field
    /// (an index against an array's length, a shift against a width, a
    /// conversion against a range) without a constant of the field in the
    /// script, so the script alone does not say the field was read. The
    /// printer that writes a position reports the struct and the position
    /// (`fmt::Resolve::field`, from the checker's expression types, which
    /// the encoder reads too), and the key holds those fields with the
    /// ones the script names. Naming a field brings its type's text, which
    /// may reach further types and texts, so the texts are written until
    /// nothing new is named.
    ///
    /// **Where that is not enough, wider.** When a type a constant of the
    /// script starts from (`roots`, `verify::root_types`) or a struct with a
    /// named field is a type of the program and not among the types the key
    /// reaches, every struct is whole. `None` when such a type is not
    /// reached even then, or when a text names a field of a struct the
    /// expression types do not give: the definition has no key that holds
    /// what its proof read, and nothing is stored for it.
    fn full_held(
        &self,
        path: &str,
        reads: &crate::verify::FieldReads,
        roots: &BTreeSet<String>,
        held: bool,
    ) -> Option<(String, BTreeMap<usize, Mask>, Holds, String)> {
        let mut named = Fields::new();
        let mut all = false;
        loop {
            let (key, fields) = self.write(path, Masks::Found(reads), &named, all, held, true);
            let found = fields.found.take();
            let used = fields.used.take();
            let rows = fields.rows.as_ref().map(RefCell::take).unwrap_or_default();
            let mut holds = fields.held.as_ref().map(RefCell::take).unwrap_or_default();
            holds.widened = all;
            if found.unknown {
                return None;
            }
            let mut grew = false;
            for (ty, at) in &found.named {
                let s = named.entry(ty.clone()).or_default();
                for k in at {
                    grew |= s.insert(*k);
                }
            }
            if grew && !all {
                continue;
            }
            let reached = |ty: &String| !self.ids.has_type(ty) || found.reached.contains(ty);
            if roots.iter().all(reached) && named.keys().all(reached) {
                // The rows of the last writing (ADR-0175 decision 2).
                let rows = self.rows_payload(path, &rows);
                return Some((key, used, holds, rows));
            }
            if all {
                return None;
            }
            all = true;
        }
    }

    /// `full_held` without what the key holds by path: the key, the
    /// fields read of each struct, and the payload of the `R` line (the
    /// rows of the last writing, `rows_text`).
    pub fn full(
        &self,
        path: &str,
        reads: &crate::verify::FieldReads,
        roots: &BTreeSet<String>,
    ) -> Option<(String, BTreeMap<usize, Mask>, String)> {
        self.full_held(path, reads, roots, false)
            .map(|(key, used, _, rows)| (key, used, rows))
    }

    /// Touch audit (`crate::touch`): what the full key of `path`, for the
    /// fields `reads` of an encoding and the types `roots` its constants
    /// start from, holds of each item it reaches; `None` when the
    /// definition has no key (`full`).
    pub fn holds(
        &self,
        path: &str,
        reads: &crate::verify::FieldReads,
        roots: &BTreeSet<String>,
    ) -> Option<Holds> {
        self.full_held(path, reads, roots, true).map(|x| x.2)
    }

    /// Touch audit: whether `ty` is a data type of the program, which a key
    /// reads the declaration of. A system type (`std::io::Error`) is
    /// declared by the compiler: no program changes it, and a cache file is
    /// read only by the build that wrote it.
    pub fn declares(&self, ty: &str) -> bool {
        self.ids.has_type(ty)
    }

    /// Touch audit: every type the declaration of `ty` reaches through
    /// fields, payloads and type arguments.
    pub fn below(&self, ty: &str) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![ty.to_string()];
        while let Some(x) = todo.pop() {
            for n in self.t.adts.get(&x).map(adt_refs).unwrap_or_default() {
                if self.t.adts.contains_key(&n) && seen.insert(n.clone()) {
                    todo.push(n);
                }
            }
        }
        seen
    }

    /// Touch audit: the validity the key writes for struct `ty` read by
    /// fields (its `valid` row), and the validity the encoder gives the
    /// same declaration in its own view of the types `view`
    /// (`verify::prepare`: a `Vec` is a slice, a `Box` its value).
    pub fn validity(&self, ty: &str, view: &Tables) -> (ValidRow, ValidRow) {
        let fields = |t: &Tables| match t.adts.get(ty).map(|a| &a.kind) {
            Some(crate::check::AdtKind::Struct(fs)) => {
                fs.iter().map(|(_, ft)| ft.clone()).collect()
            }
            _ => Vec::new(),
        };
        let key = self.valid.get(ty).cloned().unwrap_or_default();
        (key, crate::verify::invariants_reached(fields(view), view))
    }

    /// The key a definition's entry is stored and found by.
    pub fn bucket(&self, path: &str) -> String {
        self.key(path, Masks::Bucket).0
    }

    /// The bucket, and whether it is also every full key of the
    /// definition: when its key reaches no struct read by fields, no mark
    /// is written and the fields of an entry change nothing in its text.
    /// Written once for each definition asked for. `None` for a path that
    /// has no key (`keyed`).
    fn bucket_of(&self, path: &str) -> Option<(String, bool)> {
        if let Some(b) = self.buckets.borrow().get(path) {
            return Some(b.clone());
        }
        if !self.keyed.contains(path) {
            return None;
        }
        let (key, _, marked) = self.key_marked(path, Masks::Bucket);
        self.buckets
            .borrow_mut()
            .insert(path.to_string(), (key.clone(), !marked));
        Some((key, !marked))
    }
}

/// The fields of an entry as text: `-` for none, else `k:*` (whole) or
/// `k:` and the positions joined by `.`, for each struct, joined by `,`.
fn masks_text(m: &BTreeMap<usize, Mask>) -> String {
    if m.is_empty() {
        return "-".into();
    }
    m.iter()
        .map(|(k, v)| match v {
            None => format!("{k}:*"),
            Some(s) => format!(
                "{k}:{}",
                s.iter().map(usize::to_string).collect::<Vec<_>>().join(".")
            ),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_masks(text: &str) -> Option<BTreeMap<usize, Mask>> {
    let mut out = BTreeMap::new();
    if text == "-" {
        return Some(out);
    }
    for part in text.split(',') {
        let (k, v) = part.split_once(':')?;
        let mask = match v {
            "*" => None,
            "" => Some(BTreeSet::new()),
            v => Some(
                v.split('.')
                    .map(|x| x.parse().ok())
                    .collect::<Option<_>>()?,
            ),
        };
        out.insert(k.parse().ok()?, mask);
    }
    Some(out)
}

impl Session {
    /// Loads the cache in `dir`. The proof key of a definition is written
    /// when it is looked up, by the keyer of the run (`proof_lookup`); the
    /// IR keys only in a run that generates code (`with_ir`).
    pub fn new(dir: &Path) -> Session {
        let id = compiler_id();
        let store = Store::load(dir, &id);
        Session::with_store(Some(dir.to_path_buf()), id, store, None)
    }

    /// As `new`, for the definitions in `only` alone: a session that proves just those. Each key is the
    /// one a session over the whole program gives; the work follows what the definitions can read,
    /// not the size of the program.
    pub fn new_for(dir: &Path, only: &BTreeSet<String>) -> Session {
        let id = compiler_id();
        let store = Store::load_lazy(dir, &id);
        Session::with_store(Some(dir.to_path_buf()), id, store, Some(only))
    }

    /// A session that starts empty and keeps its entries in memory only: tools that verify a program several times with
    /// small edits (`bmb uses`, `bmb lint`) reuse the unchanged definitions
    /// between their own runs: the keys are those of each run's program, so
    /// a definition whose key is unchanged is reused as in a new session
    /// over the same cache.
    pub fn in_memory() -> Session {
        Session::with_store(None, compiler_id(), Store::default(), None)
    }

    /// Computes the IR keys of the program, for a run that generates code:
    /// `ir_lookup` and `ir_record` find and store nothing without them. A
    /// run that only proves does not call it.
    pub fn with_ir(&mut self, p: &Program, t: &Tables, sm: &SourceMap) {
        self.ir_keys = Session::ir_keys_of(p, t, sm, self.only.as_ref());
        self.adts = t
            .adts
            .iter()
            .map(|(p, a)| (p.clone(), (adt_line(a), adt_refs(a))))
            .collect();
    }

    fn with_store(
        dir: Option<PathBuf>,
        id: String,
        store: Store,
        only: Option<&BTreeSet<String>>,
    ) -> Session {
        let stats = Stats {
            damaged: store.damaged,
            ..Stats::default()
        };
        Session {
            dir,
            id,
            store,
            audit: AUDIT.with(|a| a.get()),
            only: only.cloned(),
            ir_keys: BTreeMap::new(),
            adts: BTreeMap::new(),
            stats,
        }
    }

    /// The key the entry of `path` is stored and found by, and whether it
    /// is also its full key (`Keyer::bucket_of`); `None` for a definition
    /// this session does not prove.
    fn proof_key(&self, path: &str, keyer: &Keyer) -> Option<(String, bool)> {
        if self.only.as_ref().is_some_and(|o| !o.contains(path)) {
            return None;
        }
        keyer.bucket_of(path)
    }

    /// The IR key of each definition, or of each of those in `only`, by
    /// path (see the module comment). What lowering a definition reads of
    /// others it reads from the checker's tables, and so does its key: the
    /// functions it calls (`Tables::calls`: a call written `x.f()` names
    /// its function nowhere in the text), the type of each of its syntax
    /// nodes and locals, the type arguments of its calls, and the
    /// declarations of the data types those name, closed over their fields
    /// and payloads.
    fn ir_keys_of(
        p: &Program,
        t: &Tables,
        sm: &SourceMap,
        only: Option<&BTreeSet<String>>,
    ) -> BTreeMap<String, String> {
        use crate::check::ty_str;
        let defs = crate::check::defs_of(p, &t.fns);
        let decls = crate::check::trait_decls(p);
        let all = defs.iter().chain(&decls);
        let by_path: BTreeMap<&str, (&str, &FnDef)> = all
            .map(|(p, u, f)| (p.as_str(), (u.as_str(), *f)))
            .collect();
        let sigs = crate::fmt::SigsBySpan::new(&t.fns);
        // Each callee's caller text, digested once.
        let mut callers: BTreeMap<String, String> = BTreeMap::new();
        let mut keys = BTreeMap::new();
        for (path, unit, f) in &defs {
            if only.is_some_and(|o| !o.contains(path)) {
                continue;
            }
            let src = &sm.file(f.span.file).text;
            let slice = src.get(f.span.lo as usize..f.span.hi as usize);
            let qual = crate::fmt::qualified_text_at(f, unit, t, sigs.get(f), true);
            let mut ik = String::from("ir\n");
            section(&mut ik, "path", path);
            section(&mut ik, "unit", unit);
            section(&mut ik, "qualified", &qual);
            section(&mut ik, "source", slice.unwrap_or_default());
            let mut tys: Vec<&TypeKind> = Vec::new();
            // A trait method stands for each impl's function too: the
            // instance of the caller decides which one runs.
            let called = t.calls.get(path).into_iter().flatten();
            let called: BTreeSet<String> = called
                .flat_map(|c| std::iter::once(c.clone()).chain(impls_of(t, c)))
                .collect();
            for c in &called {
                let (Some(&(u, g)), Some(sig)) = (by_path.get(c.as_str()), t.fns.get(c)) else {
                    continue;
                };
                let hash = callers.entry(c.clone()).or_insert_with(|| {
                    let text = crate::fmt::caller_text_at(g, u, t, sigs.get(g));
                    crate::sha256::hex(text.as_bytes())
                });
                section(&mut ik, "callee", &format!("{c} {hash}"));
                tys.extend(sig.params.iter().chain([&sig.ret]));
            }
            for s in node_spans(f) {
                let at = (s.file, s.lo, s.hi);
                tys.extend(t.types.get(&at));
                tys.extend(t.targs.get(&at).into_iter().flatten());
            }
            tys.extend(t.locals.get(path).into_iter().flat_map(|m| m.values()));
            // The types as they are at the uses: another order of a generic
            // type's parameters shows in them alone.
            let texts: Vec<String> = tys.iter().map(|x| ty_str(x)).collect();
            section(&mut ik, "types", &texts.join("\n"));
            let mut todo: Vec<String> = Vec::new();
            tys.iter().for_each(|x| named_types(x, &mut todo));
            let mut named: BTreeSet<String> = BTreeSet::new();
            while let Some(ty) = todo.pop() {
                if let Some(a) = t.adts.get(&ty)
                    && named.insert(ty)
                {
                    todo.extend(adt_refs(a));
                }
            }
            for ty in &named {
                section(&mut ik, "type", &adt_line(&t.adts[ty]));
            }
            keys.insert(path.clone(), crate::sha256::hex(ik.as_bytes()));
        }
        keys
    }

    /// The proof key of each definition as rows (`proof_reads`): what it
    /// reads of the others, by name. The proof key itself is the keyer's
    /// (`Keyer::bucket_of`).
    fn rows(p: &Program, t: &Tables) -> BTreeMap<String, DefReads> {
        let mut defs = crate::check::defs_of(p, &t.fns);
        defs.sort_by(|a, b| a.0.cmp(&b.0));
        let decls_of_traits = crate::check::trait_decls(p);
        // By path; a later duplicate wins, as in `fmt::hashes` collected
        // into a map (a checked program has none). Trait method
        // declarations are read like executable callees (their signature).
        let by_path: BTreeMap<&str, (&str, &FnDef)> = defs
            .iter()
            .chain(&decls_of_traits)
            .map(|(p, u, f)| (p.as_str(), (u.as_str(), *f)))
            .collect();
        // A trait method names every impl's function too: a call with a
        // known `Self` reads that impl's contract (ADR-0046 §4).
        let impls_of = |w: &str| -> Vec<String> {
            let mut fs = impls_of(t, w);
            fs.retain(|q| by_path.contains_key(q.as_str()));
            fs
        };
        // (qualified text, caller text) of each definition, written once:
        // every definition that reaches another reads one of them (a spec
        // fn's whole text, an executable function's surface).
        let sigs = crate::fmt::SigsBySpan::new(&t.fns);
        let text_memo: RefCell<BTreeMap<&str, std::rc::Rc<(String, String)>>> = RefCell::default();
        let texts_of = |r: &str| -> std::rc::Rc<(String, String)> {
            let (unit, f) = by_path[r];
            text_memo
                .borrow_mut()
                .entry(by_path.get_key_value(r).unwrap().0)
                .or_insert_with(|| {
                    let sig = sigs.get(f);
                    std::rc::Rc::new((
                        crate::fmt::qualified_text_at(f, unit, t, sig, true),
                        crate::fmt::caller_text_at(f, unit, t, sig),
                    ))
                })
                .clone()
        };
        // The body hash and the caller hash: what another definition's
        // keys take of a spec fn (its whole text) and of an executable
        // function. Each is computed when a key or a row takes it.
        let body_memo: RefCell<BTreeMap<&str, String>> = RefCell::default();
        let body_hash = |r: &str| -> String {
            body_memo
                .borrow_mut()
                .entry(by_path.get_key_value(r).unwrap().0)
                .or_insert_with(|| crate::sha256::hex(texts_of(r).0.as_bytes()))
                .clone()
        };
        let caller_memo: RefCell<BTreeMap<&str, String>> = RefCell::default();
        let caller_hash = |r: &str| -> String {
            caller_memo
                .borrow_mut()
                .entry(by_path.get_key_value(r).unwrap().0)
                .or_insert_with(|| crate::sha256::hex(texts_of(r).1.as_bytes()))
                .clone()
        };
        let kinds: BTreeMap<&str, FnKind> = defs
            .iter()
            .chain(&decls_of_traits)
            .map(|(p, _, f)| (p.as_str(), f.kind))
            .collect();
        let keyer = Keyer::new(p, t);
        // Definitions a text names (full paths).
        let names = |text: &str| -> BTreeSet<String> {
            text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .filter(|w| w.contains("::") && kinds.contains_key(w))
                .flat_map(|w| std::iter::once(w.to_string()).chain(impls_of(w)))
                .collect()
        };
        // What another definition's query can read of each definition: a
        // spec fn's whole text, an executable function's surface without
        // `#[uses]` (`fmt::caller_text`).
        let reads_memo: RefCell<BTreeMap<String, BTreeSet<String>>> = RefCell::default();
        let reads = |r: &str| -> BTreeSet<String> {
            let Some(&(_, f)) = by_path.get(r) else {
                return BTreeSet::new();
            };
            reads_memo
                .borrow_mut()
                .entry(r.to_string())
                .or_insert_with(|| {
                    let x = texts_of(r);
                    names(if f.kind == FnKind::Spec { &x.0 } else { &x.1 })
                })
                .clone()
        };
        let mut rows = BTreeMap::new();
        for (path, unit, f) in &defs {
            // The rows of a closure's `call` are also those of the functions
            // its proof starts in (`Context`).
            let mut paths = vec![path];
            paths.extend(t.owners_of(path));
            let qual: String = paths.iter().map(|p| texts_of(p).0.clone()).collect();
            // Every definition the qualified text names (full paths).
            // A trait impl's function is proved against the trait method's
            // contract too (its refinement obligations).
            let refines: Vec<String> = paths
                .iter()
                .filter_map(|p| crate::verify::refinement_of(t, p).map(|(decl, _)| decl))
                .collect();
            let refs: BTreeSet<String> = qual
                .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .filter(|w| w.contains("::") && *w != path && kinds.contains_key(w))
                .map(str::to_string)
                .chain(refines.clone())
                .flat_map(|w| {
                    let impls = impls_of(&w);
                    std::iter::once(w).chain(impls)
                })
                .filter(|w| w != path)
                .collect();
            // `#[uses(Trait::m)]` reveals every impl's definition of it.
            let uses: BTreeSet<String> = crate::verify::context_of(path, f, unit, t)
                .into_iter()
                .flat_map(|u| {
                    let impls = impls_of(&u);
                    std::iter::once(u).chain(impls)
                })
                .collect();
            let comps: Vec<_> = paths.iter().filter_map(|p| t.recursive.get(*p)).collect();
            let comp: Vec<&str> = defs
                .iter()
                .filter(|(q, _, _)| t.recursive.get(q).is_some_and(|c| comps.contains(&c)))
                .map(|(q, _, _)| q.as_str())
                .collect();
            // The rows of the proof key that differ between definitions
            // (`proof_reads`): (kind, what it is about, digest).
            let mut read: Vec<KeyRead> = Vec::new();
            let mut row = |kind: &'static str, path: &str, digest: String| {
                let path = path.to_string();
                read.push(KeyRead { kind, path, digest });
            };
            let digest = |text: &str| crate::sha256::hex(text.as_bytes());
            row("self", path, digest(&qual));
            row("component", path, digest(&comp.join(" ")));
            for r in &refs {
                let r = r.as_str();
                match kinds[r] {
                    FnKind::Exec | FnKind::Proof => {
                        row("callee", r, caller_hash(r));
                    }
                    FnKind::Spec if uses.contains(r) || comp.contains(&r) => {
                        row("spec", r, body_hash(r));
                    }
                    // Named only: the query reads its declaration (below).
                    FnKind::Spec => {
                        row("names", r, String::new());
                    }
                }
            }
            // Spec fns the context reveals that the text does not name (a
            // callee's contract names them, ADR-0095 A1): the key reads
            // their bodies too.
            for r in uses.iter().filter(|u| !refs.contains(*u)) {
                if kinds.get(r.as_str()) == Some(&FnKind::Spec) {
                    row("spec", r, body_hash(r));
                }
            }
            // Declarations the queries can contain: a query
            // declares only the spec fns it mentions, and every symbol it
            // mentions comes from `D`'s text, a callee's contract or a spec
            // fn's text (a revealed body, a measure in the component), so
            // the spec fns reachable along those texts cover it.
            let mut reach: BTreeSet<String> = names(&qual);
            reach.insert(path.clone());
            reach.extend(refines);
            let mut todo: Vec<String> = reach.iter().cloned().collect();
            while let Some(r) = todo.pop() {
                for n in reads(&r) {
                    if reach.insert(n.clone()) {
                        todo.push(n);
                    }
                }
            }
            for r in &reach {
                if let Some(decl) = keyer.decls.get(r) {
                    row("decl", r, digest(decl));
                }
            }
            // Data types the queries read (fields, payloads: ADR-0027):
            // named in `D`'s text or a text it reaches, closed over their
            // field and payload types.
            let mut texts = vec![(qual.clone(), unit.as_str())];
            for r in &reach {
                if let Some(&(u, g)) = by_path.get(r.as_str()) {
                    let x = texts_of(r);
                    texts.push((
                        if g.kind == FnKind::Spec {
                            x.0.clone()
                        } else {
                            x.1.clone()
                        },
                        u,
                    ));
                }
            }
            // A type is written by full path or, in its own unit, by name.
            let mut tys: BTreeSet<String> = BTreeSet::new();
            for (x, u) in &texts {
                for w in x.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':')) {
                    let local = format!("{u}::{w}");
                    if t.adts.contains_key(&local) {
                        tys.insert(local);
                    } else if t.adts.contains_key(w) {
                        tys.insert(w.to_string());
                    }
                }
            }
            let mut todo: Vec<String> = tys.iter().cloned().collect();
            while let Some(ty) = todo.pop() {
                for n in adt_refs(&t.adts[&ty]) {
                    if t.adts.contains_key(&n) && tys.insert(n.clone()) {
                        todo.push(n);
                    }
                }
            }
            for ty in &tys {
                let line = adt_line(&t.adts[ty]);
                row("type", ty, digest(&line));
                // A type invariant is assumed and proved wherever a value
                // of the type crosses a boundary (ADR-0060 §3): its
                // predicate's text and declaration.
                if let Some(inv) = &t.adts[ty].inv
                    && by_path.contains_key(inv.as_str())
                {
                    row("invariant", inv, body_hash(inv));
                    if let Some(decl) = keyer.decls.get(inv) {
                        row("decl", inv, digest(decl));
                    }
                }
            }
            rows.insert(
                path.clone(),
                DefReads {
                    kind: f.kind,
                    // The rows hold each type whole: so does their key.
                    key: keyer
                        .key(path, Masks::Found(&crate::verify::FieldReads::All))
                        .0,
                    uses: uses.iter().cloned().collect(),
                    reads: read,
                    contract: caller_hash(path),
                    decl: keyer.decls.get(path).map(|d| digest(d)),
                },
            );
        }
        rows
    }

    pub fn audit(&self) -> bool {
        self.audit
    }

    /// The keys of the entry of `path` when its rows are unchanged
    /// (ADR-0175 decision 3): the definition is *clean*. Its `R` line
    /// holds the rows its full key was last written from; under the same
    /// bucket its `P` line holds the fields and the full key. For each
    /// stored row the keyer is asked for that item in this definition's
    /// context with the entry's fields (`Keyer::rows_now`); the branches
    /// are the stored ones and the digests give the stored rows digest.
    /// The bucket is then the key of the lines and the full key the one in
    /// the `P` line. `None`: *dirty* (no `R` line, another bucket in the
    /// two lines, a payload that does not read, a row that differs).
    fn entry_keys(&self, path: &str, keyer: &Keyer) -> Option<(String, String)> {
        let (bucket, rows) = self.store.slot("R", path)?;
        let (stored, payload) = self.store.slot("P", path)?;
        if stored != bucket {
            return None;
        }
        let entry = ProofEntry::parse(&payload)?;
        let (digest, rows) = parse_rows(&rows)?;
        (keyer.rows_now(path, &rows, &entry.masks)? == digest)
            .then(|| (bucket, entry.full.to_string()))
    }

    /// The stored proof result of `path`, relocated into `span`.
    ///
    /// Whether the definition is clean is decided first (`entry_keys`,
    /// ADR-0175 decision 3). A clean definition's keys are its entry's:
    /// neither its bucket nor its full key is written, and the entry under
    /// its path is the hit. A dirty definition's keys are written and the
    /// entry is found by them; when it is found, its `R` line is written
    /// again from the program as it is (a renamed item it reads, or an
    /// entry without rows, is clean at the next run).
    ///
    /// Under `--recompute-keys` (`with_recompute`) a clean definition goes
    /// the dirty way too, and a key written that is not its entry's is
    /// counted (`Stats::key_mismatches`): there, equal rows did not give
    /// the equal key.
    pub fn proof_lookup(&mut self, path: &str, f: &FnDef, keyer: &Keyer) -> Option<ProofHit> {
        if self.only.as_ref().is_some_and(|o| !o.contains(path)) {
            return None;
        }
        let clean = self.entry_keys(path, keyer);
        if clean.is_some() {
            self.stats.clean += 1;
        }
        if let Some((bucket, _)) = &clean
            && !RECOMPUTE.with(|r| r.get())
        {
            let payload = self.store.get("P", path, bucket)?;
            return Self::hit(path, f, &ProofEntry::parse(&payload)?);
        }
        let (key, plain) = self.proof_key(path, keyer)?;
        if clean.as_ref().is_some_and(|(bucket, _)| *bucket != key) {
            self.stats.key_mismatches.push(path.to_string());
        }
        let (payload, own) = match self.store.get("P", path, &key) {
            Some(p) => (p, true),
            // Another definition's entry with the same key (a rename, or a
            // definition equal up to names): kept under this path too, so
            // it stays when the other one changes.
            None => {
                let p = self.store.find("P", &key)?;
                self.store.put("P", path, key.clone(), p.clone());
                (p, false)
            }
        };
        let entry = ProofEntry::parse(&payload)?;
        // The entry's fields, read of this program, must give its key.
        // A key that reaches no struct read by fields is its bucket, whatever
        // the entry's fields (`Keyer::bucket_of`).
        let now = if plain {
            key.clone()
        } else {
            keyer.key(path, Masks::Stored(&entry.masks)).0
        };
        if now != entry.full {
            // Its bucket is the entry's (compared above): the full key is
            // the other one.
            if clean.is_some_and(|(bucket, _)| bucket == key) {
                self.stats.key_mismatches.push(path.to_string());
            }
            return None;
        }
        if clean.is_none() {
            if own {
                self.stats.dirty_unchanged += 1;
            }
            // The rows of the entry that is used, as the program is now.
            let rows = keyer.rows_of(path, &entry.masks);
            self.store.put("R", path, key.clone(), rows);
        }
        Self::hit(path, f, &entry)
    }

    /// The hit an entry gives for definition `path`, relocated into `f`.
    fn hit(path: &str, f: &FnDef, entry: &ProofEntry) -> Option<ProofHit> {
        let proved = from_nodes(entry.nodes, f)?;
        Some(ProofHit {
            status: FnStatus {
                path: path.to_string(),
                obligations: entry.obligations,
                failed: 0,
                trust: crate::verify::Trust::Proved,
                rlimit_total: entry.rlimit_total,
                rlimit_max: entry.rlimit_max,
                backstop: 0,
            },
            proved,
            script_sha: entry.script_sha.to_string(),
        })
    }

    /// Stores the result of a fully proved definition.
    #[allow(clippy::too_many_arguments)]
    pub fn proof_record(
        &mut self,
        status: &FnStatus,
        f: &FnDef,
        proved: &[ObKey],
        script: &str,
        keyer: &Keyer,
        reads: &crate::verify::FieldReads,
        roots: &BTreeSet<String>,
    ) {
        // A result the backstop shaped is the machine's, not the program's: proved again next time.
        if status.failed != 0 || status.backstop != 0 {
            return;
        }
        let (Some((key, _)), Some(rel)) =
            (self.proof_key(&status.path, keyer), to_nodes(proved, f))
        else {
            return;
        };
        // No key holds what this proof read: proved again next time.
        let Some((full, masks, rows)) = keyer.full(&status.path, reads, roots) else {
            return;
        };
        let payload = format!(
            "{} {} {} {} {} {full} {}",
            status.obligations,
            status.rlimit_total,
            status.rlimit_max,
            script_digest(script),
            nodes_text(&rel),
            masks_text(&masks)
        );
        self.store.put("P", &status.path, key.clone(), payload);
        // The rows the full key was written from (ADR-0175 decision 2).
        self.store.put("R", &status.path, key, rows);
    }

    /// Audit: compares a hit with the recomputed result.
    pub fn proof_audit(
        &mut self,
        hit: &ProofHit,
        status: &FnStatus,
        proved: &[ObKey],
        script: &str,
    ) {
        let mut a: Vec<ObKey> = hit.proved.clone();
        let mut b: Vec<ObKey> = proved.to_vec();
        a.sort();
        a.dedup();
        b.sort();
        b.dedup();
        let same = hit.script_sha == script_digest(script)
            && status.failed == 0
            && hit.status.obligations == status.obligations
            && hit.status.rlimit_total == status.rlimit_total
            && hit.status.rlimit_max == status.rlimit_max
            && a == b;
        if !same {
            self.stats.audit_mismatches.push(status.path.clone());
        }
    }

    /// The IR key of definition `path` (or of its instance `inst`) lowered
    /// with the proved obligations `rel`. An instance's key adds its text
    /// and the data types its type arguments name (closed over their
    /// fields): its definition's key covers the rest, since the callees it
    /// reaches through bounds are named there (`impls_of`).
    fn ir_key(
        &self,
        path: &str,
        inst: Instance,
        rel: &[(&'static str, u32, u32)],
    ) -> Option<String> {
        let base = self.ir_keys.get(path)?;
        let mut text = format!("{base}\n{}", rel_text(rel));
        if let Some((key, args)) = inst {
            text.push_str(&format!("\ninstance {key}"));
            let mut tys: BTreeSet<String> = BTreeSet::new();
            let mut todo: Vec<String> = Vec::new();
            args.iter().for_each(|a| named_types(a, &mut todo));
            while let Some(ty) = todo.pop() {
                if let Some((_, refs)) = self.adts.get(&ty)
                    && tys.insert(ty)
                {
                    todo.extend(refs.iter().cloned());
                }
            }
            for ty in &tys {
                text.push_str(&format!("\ntype {}", self.adts[ty].0));
            }
        }
        Some(crate::sha256::hex(text.as_bytes()))
    }

    /// The stored IR of `path` (or of its instance `inst`), lowered with
    /// the usable proved obligations `usable` (those inside `span`).
    pub fn ir_lookup(
        &self,
        path: &str,
        inst: Instance,
        span: Span,
        usable: &[ObKey],
    ) -> Option<IrHit> {
        let key = self.ir_key(path, inst, &relative(usable, span)?)?;
        let slot = inst.map_or(path, |(k, _)| k);
        let payload = self.store.get("I", slot, &key)?;
        let (checks, rest) = payload.split_once('\n')?;
        let (deps, ir) = parse_deps(rest)?;
        Some(IrHit {
            ir: ir.to_string(),
            checks: checks.parse().ok()?,
            deps,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ir_record(
        &mut self,
        path: &str,
        inst: Instance,
        span: Span,
        usable: &[ObKey],
        ir: &str,
        checks: u32,
        deps: &IrDeps,
    ) {
        let Some(key) = relative(usable, span).and_then(|rel| self.ir_key(path, inst, &rel)) else {
            return;
        };
        let slot = inst.map_or(path, |(k, _)| k);
        self.store
            .put("I", slot, key, format!("{checks}\n{}{ir}", deps_text(deps)));
    }

    /// Writes the cache back when something changed.
    pub fn save(&mut self) {
        let Some(dir) = &self.dir else { return };
        if let Err(e) = self.store.save(dir, &self.id) {
            eprintln!(
                "bmb: cannot write incremental cache in {}: {e}",
                dir.display()
            );
        }
    }
}

/// The functions of the program's impls that trait method `w` names: for
/// each impl of its trait, the function of its name, defined there or not.
fn impls_of(t: &Tables, w: &str) -> Vec<String> {
    let Some(tr) = t.fns.get(w).and_then(|s| s.trait_of.as_ref()) else {
        return Vec::new();
    };
    let m = w.rsplit("::").next().unwrap_or_default();
    let of = t.trait_impls.iter().filter(|i| &i.trait_path == tr);
    of.map(|i| i.fn_path(m)).collect()
}

/// The data types `t` names.
fn named_types(t: &TypeKind, out: &mut Vec<String>) {
    match t {
        TypeKind::Named { path, args } => {
            out.push(path.join("::"));
            args.iter().for_each(|a| named_types(&a.kind, out));
        }
        TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
            named_types(&e.kind, out)
        }
        TypeKind::Ref { inner, .. } => named_types(&inner.kind, out),
        _ => {}
    }
}

/// The data types a type declaration's fields and payloads name.
fn adt_refs(a: &crate::check::Adt) -> Vec<String> {
    let mut out = Vec::new();
    match &a.kind {
        crate::check::AdtKind::Struct(fs) => fs.iter().for_each(|(_, t)| named_types(t, &mut out)),
        crate::check::AdtKind::Enum(vs) => vs
            .iter()
            .flat_map(|(_, ps)| ps.iter())
            .for_each(|t| named_types(t, &mut out)),
    }
    out
}

/// A type declaration as a key line: its path, fields or variants, and
/// their resolved types.
fn adt_line(a: &crate::check::Adt) -> String {
    use crate::check::ty_str;
    let body: Vec<String> = match &a.kind {
        crate::check::AdtKind::Struct(fs) => fs
            .iter()
            .map(|(n, t)| format!("{n}: {}", ty_str(t)))
            .collect(),
        crate::check::AdtKind::Enum(vs) => vs
            .iter()
            .map(|(n, ps)| {
                let ps: Vec<String> = ps.iter().map(ty_str).collect();
                format!("{n}({})", ps.join(", "))
            })
            .collect(),
    };
    // Its invariant (ADR-0060 §3); the predicate's text goes in a section
    // of its own.
    let inv = a
        .inv
        .as_ref()
        .map_or(String::new(), |p| format!("#[invariant({p})] "));
    format!("{inv}{} {{ {} }}", a.path, body.join(", "))
}

#[cfg(test)]
mod tests {
    /// `Store::find` answers from its index what going through the store
    /// answers: of the entries under a key the first by path, then of the
    /// slots of a lazy load not checked yet, each by its last line whose
    /// digest holds; an entry put or replaced after the first search is
    /// found under its new key and no longer under the old one.
    #[test]
    fn find_by_key_follows_the_store() {
        use super::{FILE, MAGIC, Store, line_digest};
        let mut s = Store::default();
        s.put("P", "u::b", "k1".into(), "pb".into());
        s.put("P", "u::a", "k1".into(), "pa".into());
        s.put("I", "u::0", "k1".into(), "ir".into());
        assert_eq!(s.find("P", "k1").as_deref(), Some("pa"));
        assert_eq!(s.find("I", "k1").as_deref(), Some("ir"));
        assert_eq!(s.find("P", "k2"), None);
        s.put("P", "u::a", "k2".into(), "pa2".into());
        s.put("P", "u::c", "k3".into(), "pc".into());
        assert_eq!(s.find("P", "k1").as_deref(), Some("pb"));
        assert_eq!(s.find("P", "k2").as_deref(), Some("pa2"));
        assert_eq!(s.find("P", "k3").as_deref(), Some("pc"));
        s.put("P", "u::b", "k3".into(), "pb3".into());
        assert_eq!(s.find("P", "k1"), None);
        assert_eq!(s.find("P", "k3").as_deref(), Some("pb3"));

        // A lazy load: `u::x` has two lines (the last one counts), the
        // last line of `u::y` is damaged (the one before counts), and
        // `u::w` and `u::z` hold the same key.
        let dir = std::env::temp_dir().join(format!("bmb-incr-find-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let line = |path: &str, key: &str, payload: &str| {
            format!(
                "P {path} {key} {} {payload}\n",
                line_digest("P", path, key, payload)
            )
        };
        let mut text = format!("{MAGIC}\nid one\n");
        text += &line("u::x", "k1", "x1");
        text += &line("u::x", "k2", "x2");
        text += &line("u::y", "k1", "y1");
        text += "P u::y k2 sha256:0 y2\n";
        text += &line("u::z", "k4", "z4");
        text += &line("u::w", "k4", "w4");
        std::fs::write(dir.join(FILE), text).unwrap();
        let mut s = Store::load_lazy(&dir, "one");
        assert_eq!(s.find("P", "k1").as_deref(), Some("y1"));
        assert_eq!(s.find("P", "k2").as_deref(), Some("x2"));
        assert_eq!(s.find("P", "k4").as_deref(), Some("w4"));
        assert_eq!(s.find("P", "k5"), None);
        // A checked entry comes before a slot not checked yet, and a slot
        // that was checked since is found among the entries.
        s.put("P", "u::zz", "k4".into(), "zz4".into());
        assert_eq!(s.find("P", "k4").as_deref(), Some("zz4"));
        s.put("P", "u::x", "k2".into(), "x2".into());
        assert_eq!(s.find("P", "k2").as_deref(), Some("x2"));
        s.put("P", "u::x", "k6".into(), "x6".into());
        assert_eq!(s.find("P", "k2"), None);
        assert_eq!(s.damaged, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The entries do not depend on the compiler identity: two builds that
    /// compute the same keys write the same lines under their headers, and
    /// neither reads the other's file.
    #[test]
    fn entries_do_not_depend_on_the_compiler_identity() {
        let text = "#[summary(\"u\")]\nmod u {\n    #[effects(pure)]\n    fn f(x: i64) -> (r: i64)\n        requires x >= 0 && x < 100,\n        ensures r > x,\n    {\n        x + 1\n    }\n}\n";
        let files = vec![("u.bmb".to_string(), text.to_string())];
        let base = std::env::temp_dir().join(format!("bmb-incr-identity-{}", std::process::id()));
        let (one, two) = (base.join("one"), base.join("two"));
        let run = |id: &str, dir: &std::path::Path| {
            super::with_compiler_id(id, || crate::verify_sources_opts(&files, Some(dir), true))
        };
        assert!(run("first", &one).ok);
        assert!(run("second", &two).ok);
        let read = |dir: &std::path::Path| std::fs::read_to_string(dir.join(super::FILE)).unwrap();
        let (a, b) = (read(&one), read(&two));
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let (a, b) = (lines(&a), lines(&b));
        // The header, and the definition's lines of kind `P` and `R`.
        assert_eq!(a.len(), 4, "{a:?}");
        assert_eq!((a[1].as_str(), b[1].as_str()), ("id first", "id second"));
        assert_eq!((&a[0], &a[2..]), (&b[0], &b[2..]));
        // The second build over the first one's file: nothing is reused.
        std::fs::copy(one.join(super::FILE), two.join(super::FILE)).unwrap();
        let again = run("second", &two);
        assert_eq!(again.incr.encoded, ["u::f"]);
        assert!(again.incr.reused.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
