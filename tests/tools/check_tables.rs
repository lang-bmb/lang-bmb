//! Which of the checker's tables an edit changes for a definition whose own
//! text it leaves alone (`scripts/key_audit.py`).
//!
//! `check_tables` reads lines `BASE<TAB>EDITED` (paths of one-file
//! programs) and prints, for each, the names of the fields of
//! `verify::Tables` with a changed row, separated by spaces. A row belongs
//! to a definition, or to an item others read:
//!
//! - of a definition (its locals, its calls, the types of its expressions
//!   in the order of their places): compared for every definition both
//!   programs have with the same text. A closure's text is its own, not that of
//!   the function around it;
//! - of an item (a signature, a data type, a `const`, the impls of a
//!   trait): compared for every item both programs have, whatever its text:
//!   its readers' texts do not hold it.
//!
//! Places are written from the start of the definition, so that text moved
//! by an edit above it is no change. The pattern in `rows` names every
//! field of `Tables`: a field added to the compiler does not compile here
//! until it has rows.
//!
//! An example of the `bmb` crate (`compiler/Cargo.toml`).

use bmb::source::{SourceMap, Span};
use bmb::verify::{Tables, closure_of};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::BufRead;

type Key = (u32, u32, u32);

/// A definition: its text and where it starts.
struct Def {
    text: String,
    span: Span,
}

/// Per field: the rows of definitions and the rows of items.
#[derive(Default)]
struct Rows {
    defs: BTreeMap<String, Def>,
    of_defs: BTreeMap<&'static str, BTreeMap<String, String>>,
    of_items: BTreeMap<&'static str, BTreeMap<String, String>>,
}

/// `{x:?}` with each key `(file, lo, hi)`, the only triples of numbers a
/// table holds, written from `lo`, and each `Span` left out: it says where
/// a type or an item was written, not what it is.
fn placed(x: &impl Debug, lo: u32) -> String {
    let text = format!("{x:?}");
    let shift = |n: &str| n.parse::<u32>().ok().map(|n| i64::from(n) - i64::from(lo));
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find(['(', 'S']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with("Span { ") {
            rest = rest.split_once('}').map_or("", |(_, after)| after);
            continue;
        }
        let inside = rest[1..].split(')').next().unwrap_or("");
        let parts: Vec<Option<i64>> = inside.split(", ").map(shift).collect();
        if let [Some(_), Some(lo), Some(hi)] = parts[..] {
            out.push_str(&format!("<{lo}..{hi}>"));
            rest = &rest[inside.len() + 2..];
        } else {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    out + rest
}

fn rows(path: &str) -> Option<Rows> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut sm = SourceMap::default();
    let mut diags = bmb::diag::Diags::default();
    let id = sm.add("a.bmb".to_string(), text.clone());
    let toks = bmb::lexer::lex(id, &text, &mut diags);
    let mut program = bmb::parser::Parser::new(toks, &mut diags, &text).parse_program();
    bmb::stdlib::add(&mut sm, &mut program, &mut diags);
    let (p, tables) = bmb::check::check_resolved(program, &mut diags);
    if diags.has_errors() {
        return None;
    }
    let view = bmb::verify::prepare(&p, &tables);
    let mut r = Rows::default();
    for (path, _, f) in bmb::check::defs_of(&p, &tables.fns) {
        let made = closure_of(&path).and_then(|s| tables.at.get(s));
        let span = *made.unwrap_or(&f.span);
        let src = &sm.file(span.file).text;
        let text = src.get(span.lo as usize..span.hi as usize);
        // An item the function-value lowering made has no text of its own.
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            continue;
        };
        let text = text.to_string();
        r.defs.insert(path, Def { text, span });
    }
    let Tables {
        fns,
        types,
        recursive,
        trigger_fns,
        adts,
        locals,
        moves,
        const_types,
        targs,
        trait_impls,
        insts: _,
        inst_types: _,
        effect_needs,
        may_untrusted,
        external,
        calls,
        result_names,
        context,
        text,
        text_sigs,
        consts,
        const_reads,
        names,
        passes,
        at: places,
        owners,
    } = &tables;
    // Filled for the encoder.
    let Tables {
        insts, inst_types, ..
    } = &view;

    let mut of_defs: BTreeMap<&'static str, BTreeMap<String, String>> = BTreeMap::new();
    for (path, d) in &r.defs {
        let lo = d.span.lo;
        let within = |k: &&Key| {
            k.0 & !bmb::source::CAPTURE == d.span.file && d.span.lo <= k.1 && k.2 <= d.span.hi
        };
        let mut put = |field: &'static str, row: String| {
            of_defs.entry(field).or_default().insert(path.clone(), row);
        };
        fn spanned<T: Debug>(
            m: &BTreeMap<Key, T>,
            within: impl Fn(&&Key) -> bool,
            lo: u32,
        ) -> String {
            let xs: Vec<(&Key, &T)> = m.iter().filter(|(k, _)| within(k)).collect();
            placed(&xs, lo)
        }
        put("types", spanned(types, within, lo));
        put("const_types", spanned(const_types, within, lo));
        put("targs", spanned(targs, within, lo));
        put(
            "text",
            placed(&text.iter().filter(within).collect::<Vec<_>>(), lo),
        );
        let comp = recursive.get(path);
        let mates = recursive.iter().filter(|(_, c)| Some(*c) == comp);
        put(
            "recursive",
            placed(&mates.map(|(p, _)| p).collect::<Vec<_>>(), lo),
        );
        put("trigger_fns", trigger_fns.contains(path).to_string());
        put("locals", placed(&locals.get(path), lo));
        put("moves", placed(&moves.get(path), lo));
        put("effect_needs", placed(&effect_needs.get(path), lo));
        put("may_untrusted", may_untrusted.contains(path).to_string());
        put("calls", placed(&calls.get(path), lo));
        put(
            "result_names",
            placed(&(result_names.0.get(path), result_names.1.get(path)), lo),
        );
        put("context", placed(&context.get(path), lo));
        put("const_reads", placed(&const_reads.get(path), lo));
        put(
            "owners",
            placed(&closure_of(path).and_then(|s| owners.get(s)), lo),
        );
        let head = closure_of(path).unwrap_or(path);
        put("names", placed(&names.get(head), lo));
        put("at", placed(&places.get(head), lo));
        let inside = |s: &Span| within(&&(s.file, s.lo, s.hi));
        let passed: Vec<_> = passes.iter().filter(|(s, _)| inside(s)).collect();
        put("passes", placed(&passed, lo));
        let of: Vec<_> = insts.iter().filter(|(_, (g, _))| g == path).collect();
        put("insts", placed(&of, lo));
    }
    r.of_defs = of_defs;
    let mut item = |field: &'static str, name: &str, row: String| {
        let rows = r.of_items.entry(field).or_default();
        rows.entry(name.to_string()).or_default().push_str(&row);
    };
    fns.iter().for_each(|(p, s)| item("fns", p, placed(s, 0)));
    adts.iter().for_each(|(p, a)| item("adts", p, placed(a, 0)));
    consts
        .iter()
        .for_each(|(p, c)| item("consts", p, placed(c, 0)));
    for p in fns.keys() {
        item("text_sigs", p, placed(&text_sigs.get(p), 0));
        item("external", p, external.contains(p).to_string());
    }
    for i in trait_impls {
        item("trait_impls", &i.trait_path, placed(i, 0));
    }
    let mut named: Vec<String> = inst_types.iter().map(|t| placed(t, 0)).collect();
    named.sort();
    named.dedup();
    item("inst_types", "", named.join(" "));
    Some(r)
}

fn changed(a: &Rows, b: &Rows) -> Vec<&'static str> {
    let same = |p: &String| match (a.defs.get(p), b.defs.get(p)) {
        (Some(x), Some(y)) => x.text == y.text,
        _ => false,
    };
    let mut out = Vec::new();
    for (field, rows) in &a.of_defs {
        let other = b.of_defs.get(field);
        let row = |p: &String| other.and_then(|m| m.get(p));
        if rows.iter().any(|(p, x)| same(p) && row(p) != Some(x)) {
            out.push(*field);
        }
    }
    for (field, rows) in &a.of_items {
        let other = b.of_items.get(field);
        let row = |p: &String| other.and_then(|m| m.get(p));
        if rows.iter().any(|(p, x)| row(p).is_some_and(|y| y != x)) {
            out.push(*field);
        }
    }
    out
}

fn main() {
    bmb::with_stack(|| {
        let mut last: Option<(String, Option<Rows>)> = None;
        for line in std::io::stdin().lock().lines() {
            let line = line.expect("a line");
            let (base, edited) = line.split_once('\t').expect("BASE<TAB>EDITED");
            if last.as_ref().is_none_or(|(p, _)| p != base) {
                last = Some((base.to_string(), rows(base)));
            }
            let base = last.as_ref().and_then(|(_, r)| r.as_ref());
            match (base, rows(edited)) {
                (Some(a), Some(b)) => println!("{}", changed(a, &b).join(" ")),
                _ => println!("!"),
            }
        }
    });
}
