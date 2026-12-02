//! Touch audit (a prototype, audit only): what the proof encoder reads of
//! type declarations and hidden spec fns while it encodes one definition,
//! against what that definition's proof key holds.
//!
//! Switched on by the environment variable `BMB_TOUCH_AUDIT=FILE`. Without
//! it nothing is recorded and nothing is written: every hook below starts
//! with one thread-local flag that is never set.
//!
//! The proof key (`incremental::Keyer`) is a second implementation that
//! predicts what the encoder reads of a type. The fields are traced back
//! from the script (`verify::fields_read`); the other properties are rules
//! written by hand in the key. Here the encoder's helpers that reach
//! `Tables::adts` record, per definition being encoded, the type and the
//! property read:
//!
//! - `variants`: the variants of an enum or the one constructor of a
//!   recursive struct (`verify::variants`, `enum_variants`);
//! - `datatype`: a query of the definition declares the type's datatype,
//!   with every variant and selector (`verify::needed_decls`);
//! - `recursive`: whether a struct is a datatype (`verify::dt_struct`,
//!   `check::struct_cycle`);
//! - `invariants`: the validity of a type (`needs_valid`,
//!   `invariants_reached`, `inv_target`, `instances`), for every type the
//!   walk goes through;
//! - `spec-leaves`: the parameter leaves a spec fn takes
//!   (`Prog::spec_reads` through `Prog::project`, and the spec fn
//!   declarations a query holds);
//! - `fields`: the field list of a struct (`struct_fields`, `flat_fields`),
//!   with the function that asked;
//! - `field`: one field of a struct, found by its name (`field_index`: a
//!   read, a write, a literal's field).
//!
//! The touches made while the definition of a revealed spec fn is built
//! (`Prog::axiom`) count only when a query of the definition names that
//! spec fn: a generic one is built for each of its instances, and a query
//! takes the definitions it names (`relevant_axioms`).
//!
//! After the definition's full key is computed, each touch is compared with
//! what the key holds of the type (`Keyer::holds`), and one JSON line per
//! definition goes to FILE: the touches, the key's view, the touches the key
//! does not cover (`uncovered`), the fields found by name that the key does
//! not hold (`fields_unheld`: the script names no constant of them), and
//! the types the key holds whole by its static rule that the encoder asked
//! nothing of but fields (`whole_untouched`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::Location;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Where a `fields` touch was asked from: file and line of the call.
type Site = (&'static str, u32);

/// The touches of one definition: by kind, site (`fields` only) and path,
/// how many times.
#[derive(Default)]
pub struct Rec {
    touches: BTreeMap<(&'static str, Option<Site>), BTreeMap<String, u64>>,
}

impl Rec {
    fn add(&mut self, kind: &'static str, site: Option<Site>, path: &str, n: u64) {
        let m = self.touches.entry((kind, site)).or_default();
        match m.get_mut(path) {
            Some(k) => *k += n,
            None => {
                m.insert(path.to_string(), n);
            }
        }
    }

    fn merge(&mut self, other: &Rec) {
        for ((kind, site), m) in &other.touches {
            for (path, n) in m {
                self.add(kind, *site, path, *n);
            }
        }
    }
}

thread_local! {
    /// A definition is being encoded and its touches are recorded.
    static ON: Cell<bool> = const { Cell::new(false) };
    /// The property the helper at the top of the call stack reads: a
    /// helper it calls reads for it.
    static KIND: Cell<Option<&'static str>> = const { Cell::new(None) };
    static CUR: RefCell<Rec> = RefCell::new(Rec::default());
    /// The touches made while a revealed spec fn's definition was built, by
    /// the symbol that marks it in a query (`deferred`).
    static DEFERRED: RefCell<Vec<(String, Rec)>> = const { RefCell::new(Vec::new()) };
    /// The questions of this definition already recorded (`first`).
    static ASKED: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    /// The lines of the compiler's sources, to name a site's function.
    static SOURCES: RefCell<BTreeMap<&'static str, Option<Vec<String>>>> =
        const { RefCell::new(BTreeMap::new()) };
    static FUNCTIONS: RefCell<BTreeMap<Site, String>> = const { RefCell::new(BTreeMap::new()) };
}

/// The file the rows go to, when the audit is on.
pub fn file() -> Option<&'static PathBuf> {
    static FILE: OnceLock<Option<PathBuf>> = OnceLock::new();
    FILE.get_or_init(|| {
        std::env::var_os("BMB_TOUCH_AUDIT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
    .as_ref()
}

/// Whether touches are being recorded.
#[inline]
pub fn on() -> bool {
    ON.with(|o| o.get())
}

/// Starts recording a definition's touches (when the audit is on).
pub fn begin() {
    if file().is_some() {
        ON.with(|o| o.set(true));
        KIND.with(|k| k.set(None));
        CUR.with(|c| *c.borrow_mut() = Rec::default());
        DEFERRED.with(|d| d.borrow_mut().clear());
        ASKED.with(|a| a.borrow_mut().clear());
    }
}

/// Stops recording; when the audit is on, the touches since `begin`, with
/// those of the revealed definitions that `script` (the definition's
/// queries) names, and how many revealed definitions it does not name.
pub fn end(script: &str) -> Option<(Rec, usize)> {
    if !on() {
        return None;
    }
    ON.with(|o| o.set(false));
    KIND.with(|k| k.set(None));
    let mut rec = CUR.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let mut unnamed = 0;
    for (symbol, r) in DEFERRED.with(|d| std::mem::take(&mut *d.borrow_mut())) {
        if script.contains(&symbol) {
            rec.merge(&r);
        } else {
            unnamed += 1;
        }
    }
    Some((rec, unnamed))
}

/// Runs `f`, the building of the definition that `symbol` marks in a query:
/// its touches count when the definition's script names the symbol (`end`).
pub fn deferred<T>(symbol: &str, f: impl FnOnce() -> T) -> T {
    if !on() {
        return f();
    }
    let mut out = None;
    let rec = collect(|| out = Some(f()));
    DEFERRED.with(|d| d.borrow_mut().push((symbol.to_string(), rec)));
    out.expect("ran")
}

/// Runs `f` without recording: a scan over the whole program, of which
/// the caller touches again what it keeps.
pub fn muted<T>(f: impl FnOnce() -> T) -> T {
    if !on() {
        return f();
    }
    ON.with(|o| o.set(false));
    let r = f();
    ON.with(|o| o.set(true));
    r
}

/// Whether touches are recorded and `question` is asked for the first
/// time in this definition (a memoized helper replays once per definition).
pub fn first(question: &str) -> bool {
    on() && ASKED.with(|a| a.borrow_mut().insert(question.to_string()))
}

/// Records that field `at` of struct `path` was found by its name.
pub fn field(path: &str, at: usize) {
    if on() {
        CUR.with(|c| {
            c.borrow_mut()
                .add("field", None, &format!("{path}#{at}"), 1)
        });
    }
}

/// Restores the property of the enclosing helper.
pub struct Scope(Option<Option<&'static str>>);

impl Drop for Scope {
    fn drop(&mut self) {
        if let Some(prev) = self.0 {
            KIND.with(|k| k.set(prev));
        }
    }
}

/// The helpers called until the guard is dropped read for `kind`, unless
/// an enclosing helper already reads for a property.
pub fn scope(kind: &'static str) -> Scope {
    if !on() {
        return Scope(None);
    }
    let prev = KIND.with(|k| k.get());
    if prev.is_none() {
        KIND.with(|k| k.set(Some(kind)));
    }
    Scope(Some(prev))
}

/// As `scope`, whatever the enclosing helper reads for.
pub fn force(kind: &'static str) -> Scope {
    if !on() {
        return Scope(None);
    }
    Scope(Some(KIND.with(|k| k.replace(Some(kind)))))
}

/// Records that the property `kind` of `path` (a type, or a spec fn) was
/// read; inside a helper that reads for another property, that one.
/// `site` is kept for a `fields` touch alone.
pub fn touch(kind: &'static str, path: &str, site: &'static Location<'static>) {
    if !on() {
        return;
    }
    let kind = KIND.with(|k| k.get()).unwrap_or(kind);
    let site = (kind == "fields").then(|| (site.file(), site.line()));
    CUR.with(|c| c.borrow_mut().add(kind, site, path, 1));
}

/// As `touch`, without a site: `kind` is not `fields`.
pub fn named(kind: &'static str, path: &str) {
    if !on() {
        return;
    }
    let kind = KIND.with(|k| k.get()).unwrap_or(kind);
    CUR.with(|c| c.borrow_mut().add(kind, None, path, 1));
}

/// Runs `f` and gives the touches it made instead of recording them: a
/// memoized helper records them at every later question too (`replay`).
pub fn collect(f: impl FnOnce()) -> Rec {
    let outer = CUR.with(|c| std::mem::take(&mut *c.borrow_mut()));
    f();
    CUR.with(|c| std::mem::replace(&mut *c.borrow_mut(), outer))
}

/// Records the touches of `rec` again.
pub fn replay(rec: &Rec) {
    if on() {
        CUR.with(|c| c.borrow_mut().merge(rec));
    }
}

/// The function a site is in: the nearest `fn` above the line whose body
/// is still open there (indented less than every line in between), read
/// from the compiler's own sources (a prototype: the build tree must be
/// there; `file:line` otherwise).
fn function_of(site: Site) -> String {
    if let Some(f) = FUNCTIONS.with(|m| m.borrow().get(&site).cloned()) {
        return f;
    }
    let (file, line) = site;
    let lines = SOURCES.with(|s| {
        s.borrow_mut()
            .entry(file)
            .or_insert_with(|| {
                let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                [root.join(file), root.join("..").join(file)]
                    .iter()
                    .find_map(|p| std::fs::read_to_string(p).ok())
                    .map(|t| t.lines().map(String::from).collect())
            })
            .clone()
    });
    let short = file.rsplit('/').next().unwrap_or(file);
    let indent = |l: &str| l.len() - l.trim_start().len();
    let found = lines.as_ref().and_then(|ls| {
        let mut open = indent(ls.get(line as usize - 1)?);
        for l in ls[..line as usize - 1].iter().rev() {
            if l.trim().is_empty() {
                continue;
            }
            let t = l.trim_start();
            let t = t.strip_prefix("pub(crate) ").unwrap_or(t);
            let t = t.strip_prefix("pub(super) ").unwrap_or(t);
            let t = t.strip_prefix("pub ").unwrap_or(t);
            if let Some(name) = t.strip_prefix("fn ")
                && indent(l) < open
            {
                let name = name.split(|c: char| !(c.is_alphanumeric() || c == '_'));
                return name.into_iter().next().map(str::to_string);
            }
            open = open.min(indent(l));
        }
        None
    });
    let name = match found {
        Some(f) => format!("{short}:{f}"),
        None => format!("{short}:{line}"),
    };
    FUNCTIONS.with(|m| m.borrow_mut().insert(site, name.clone()));
    name
}

/// What the key and the queries of one definition say besides what the
/// key holds of the touched item itself.
struct Cx<'a> {
    /// The types whose datatype a query declares.
    declared: BTreeSet<&'a str>,
    /// The structs a constant of the script may go through
    /// (`verify::fields_read_by`, with a bound leaf `x!p.f` tried from the
    /// parameters named `x` of the spec fns the script names: the key's own
    /// trace tries every parameter of that name in the program, which is
    /// wider and would name structs no query reads); `None`: not known,
    /// every struct whole.
    read: Option<BTreeSet<&'a str>>,
    /// The types below a struct the key holds by fields, with that struct:
    /// its `valid` row stands for the validity of all of them.
    below: BTreeMap<String, &'a str>,
}

/// Whether a key that holds `held` of a type (or of a spec fn) covers a
/// touch of `kind` of `path`: `Ok` with the reason when the key does not
/// hold the item itself, `Err` with why not.
fn covered(kind: &str, path: &str, held: &str, cx: &Cx) -> Result<Option<String>, &'static str> {
    let absent = held == "absent";
    match kind {
        // A query that declares a datatype holds every variant, payload
        // and selector of it: only the whole declaration covers that.
        "datatype" if held.starts_with("whole") => Ok(None),
        "datatype" if absent => Err("a query declares its datatype and the key does not reach it"),
        "datatype" => Err("a query declares its datatype and the key holds fields of it"),
        "variants" if held.starts_with("whole") => Ok(None),
        // Asked while encoding, and in no query: a use of a variant in a
        // query is a constructor, a tester, a selector or a constant of the
        // sort, and each brings the declaration (`needed_decls`).
        "variants" if absent && !cx.declared.contains(path) => {
            Ok(Some("no query declares its datatype".into()))
        }
        "variants" if absent => Err("the key does not reach it"),
        "variants" => Err("the key holds fields of it, not its variants"),
        // A struct read by fields is written in a form of its own, which
        // says it is outside `Keyer::whole`: not on a cycle.
        "recursive" if !absent => Ok(None),
        // Whether it is a tuple of leaves or a datatype shapes the
        // constants below it and its declaration: a query has neither.
        "recursive"
            if !cx.declared.contains(path)
                && cx.read.as_ref().is_some_and(|r| !r.contains(path)) =>
        {
            Ok(Some(
                "no query names a constant below it or declares it".into(),
            ))
        }
        "recursive" => Err("the key does not reach it"),
        // Whole: the `#[invariant]` attribute and every field's type are in
        // the text. By fields: the `valid` row of the whole declaration
        // (ADR-0172; no row when its validity is `true`), checked against
        // the encoder's in `write`.
        "invariants" if !absent => Ok(None),
        "invariants" => match cx.below.get(path) {
            Some(by) => Ok(Some(format!("valid row of {by}"))),
            None => Err("the key does not reach it"),
        },
        // A trait's own spec method takes every leaf (`project_specs`
        // leaves it out): its declaration says all.
        "spec-leaves" if held == "body" || held == "method" => Ok(None),
        "spec-leaves" if held.starts_with("decl reads ") => Ok(None),
        "spec-leaves" if absent => Err("the key does not reach it"),
        "spec-leaves" => Err("the key holds its declaration without the leaves it takes"),
        _ => Ok(None),
    }
}

/// Writes the row of definition `def`: its touches `rec` against `keyer`'s
/// full key for the fields `reads` (`verify::fields_read`) and the types
/// `roots` its constants start from. `named`: the structs the script's
/// symbols can go through (`Cx::read`). `unnamed`: the revealed definitions
/// built that no query names (`end`).
pub fn write(
    def: &str,
    (rec, unnamed): &(Rec, usize),
    keyer: &crate::incremental::Keyer,
    reads: &crate::verify::FieldReads,
    named: &crate::verify::FieldReads,
    roots: &BTreeSet<String>,
    t: &crate::verify::Tables,
) {
    let Some(file) = file() else { return };
    let q = crate::diag::json_str;
    // No key (`Keyer::full`): nothing is stored for the definition, so
    // nothing of it can be reused. Its row says so and compares nothing.
    let Some(holds) = keyer.holds(def, reads, roots) else {
        let line = format!("{{\"def\":{},\"no_key\":true}}\n", q(def));
        append(file, &line);
        return;
    };
    let mut cx = Cx {
        declared: rec
            .touches
            .get(&("datatype", None))
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default(),
        read: match named {
            crate::verify::FieldReads::All => None,
            crate::verify::FieldReads::Fields(m) => Some(m.keys().map(String::as_str).collect()),
        },
        below: BTreeMap::new(),
    };
    let mut touches = Vec::new();
    let mut uncovered = Vec::new();
    for (p, h) in &holds.types {
        if !h.starts_with("fields") {
            continue;
        }
        for b in keyer.below(p) {
            cx.below.entry(b).or_insert(p);
        }
        // The `valid` row the key writes for the struct must be the
        // validity the encoder gives its values.
        let (key, enc) = keyer.validity(p, t);
        // In the same order: the key writes the predicates as first met.
        if key != enc {
            let show = |(preds, param): &(Vec<String>, bool)| {
                format!(
                    "[{}]{}",
                    preds.join(", "),
                    if *param { " param" } else { "" }
                )
            };
            uncovered.push(format!(
                "{{\"kind\":\"invariants\",\"type\":{},\"key\":{},\"why\":{}}}",
                q(p),
                q(h),
                q(&format!(
                    "its valid row holds {}; the encoder's validity of the declaration holds {}",
                    show(&key),
                    show(&enc)
                ))
            ));
        }
    }
    let mut fields_absent = Vec::new();
    let mut fields_unheld = Vec::new();
    let mut asked: BTreeSet<&str> = BTreeSet::new();
    for ((kind, site), m) in &rec.touches {
        for (path, n) in m {
            if *kind == "field" {
                // Found by name: the key holds the struct whole or that
                // position.
                let Some((ty, at)) = path.rsplit_once('#') else {
                    continue;
                };
                // A system type's declaration is the compiler's.
                if !keyer.declares(ty) {
                    continue;
                }
                let held = holds.types.get(ty).map_or("absent", String::as_str);
                let has = held.starts_with("whole")
                    || held
                        .strip_prefix("fields ")
                        .map(|r| r.strip_suffix(" valid").unwrap_or(r))
                        .is_some_and(|r| r.split('.').any(|k| k == at));
                if !has {
                    fields_unheld.push(format!(
                        "{{\"type\":{},\"field\":{at},\"key\":{}}}",
                        q(ty),
                        q(held)
                    ));
                }
                continue;
            }
            let (what, held) = if *kind == "spec-leaves" {
                // An instance of a generic spec fn is read as its generic,
                // a trait's method by its trait and name.
                let base = t.insts.get(path).map_or(path.as_str(), |(b, _)| b.as_str());
                let method = t.fns.get(base).and_then(|s| s.trait_of.as_ref());
                let held = match (holds.defs.get(base), method) {
                    (Some(h), _) => Some(h.as_str()),
                    (None, Some(tr)) => {
                        let m = base.rsplit("::").next().unwrap_or_default();
                        holds
                            .methods
                            .contains(&format!("{tr}::{m}"))
                            .then_some("method")
                    }
                    (None, None) => None,
                };
                ("spec", held)
            } else {
                // A built-in (`Option`, `Result`) has no declaration, and
                // a system type's (`std::io::Error`) is the compiler's: no
                // program changes it, and a cache file is read only by the
                // build that wrote it.
                if !t.adts.contains_key(path) || !keyer.declares(path) {
                    continue;
                }
                ("type", holds.types.get(path).map(String::as_str))
            };
            let held = held.unwrap_or("absent");
            let caller = site.map(function_of);
            let mut row = format!("{{\"kind\":{},{}:{}", q(kind), q(what), q(path));
            if let Some(c) = &caller {
                row += &format!(",\"caller\":{}", q(c));
            }
            row += &format!(",\"n\":{n},\"key\":{}", q(held));
            if matches!(*kind, "variants" | "datatype" | "recursive" | "invariants") {
                asked.insert(path);
            }
            if *kind == "fields" {
                if held == "absent" {
                    fields_absent.push(format!(
                        "{{\"type\":{},\"caller\":{}}}",
                        q(path),
                        q(caller.as_deref().unwrap_or_default())
                    ));
                }
            } else {
                match covered(kind, path, held, &cx) {
                    Ok(None) => {}
                    Ok(Some(by)) => row += &format!(",\"by\":{}", q(&by)),
                    Err(why) => uncovered.push(format!(
                        "{{\"kind\":{},{}:{},\"key\":{},\"why\":{}}}",
                        q(kind),
                        q(what),
                        q(path),
                        q(held),
                        q(why)
                    )),
                }
            }
            touches.push(row + "}");
        }
    }
    // Whole by the static rule, with nothing asked of the type but fields.
    let whole_untouched: Vec<String> = holds
        .types
        .iter()
        .filter(|(p, h)| h.starts_with("whole rule") && !asked.contains(p.as_str()))
        .map(|(p, h)| format!("{{\"type\":{},\"key\":{}}}", q(p), q(h)))
        .collect();
    let key: Vec<String> = holds
        .types
        .iter()
        .map(|(p, h)| format!("{}:{}", q(p), q(h)))
        .collect();
    let line = format!(
        "{{\"def\":{},\"touches\":[{}],\"key\":{{{}}},\"uncovered\":[{}],\"fields_absent\":[{}],\"fields_unheld\":[{}],\"whole_untouched\":[{}],\"unnamed_revealed\":{unnamed},\"widened\":{}}}\n",
        q(def),
        touches.join(","),
        key.join(","),
        uncovered.join(","),
        fields_absent.join(","),
        fields_unheld.join(","),
        whole_untouched.join(","),
        holds.widened
    );
    append(file, &line);
}

fn append(file: &std::path::Path, line: &str) {
    use std::io::Write;
    let done = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = done {
        eprintln!("bmb: cannot write touch audit {}: {e}", file.display());
    }
}
