//! Recursive-descent parser for the milestone-1 subset. Recovers at item and
//! statement boundaries so that one run reports every syntax error it can.

use crate::ast::*;
use crate::diag::{Diag, Diags};
use crate::lexer::{Tok, Token};
use crate::source::Span;

type PResult<T> = Result<T, ()>;

pub struct Parser<'a> {
    toks: Vec<Token>,
    pos: usize,
    diags: &'a mut Diags,
    /// Source text, for fixes that copy part of it (e.g. `x as T` -> `T::try_from(x).unwrap()`).
    text: &'a str,
    /// Current syntactic nesting (see `MAX_NESTING`).
    depth: usize,
    /// How far below the operand at work its deepest chain goes, and the
    /// level that operand began at (see `MAX_DEPTH`).
    height: usize,
    base: usize,
    /// Inside an `if`/`while` condition or a `match` scrutinee, where `T {`
    /// opens the body, not a struct literal (as in Rust).
    no_struct: bool,
    /// The type of the `impl` block being read (for the receiver fix).
    impl_ty: Option<String>,
    /// Reading a trait method: its signature may end with `;`. Cleared when
    /// a body is read instead.
    decl_ok: bool,
    /// The span of the last type parameter list read, `<` to `>`.
    generics_span: Option<Span>,
    /// The units being read, outermost first (for the fix of a `super::`
    /// path).
    units: Vec<String>,
    /// Array lengths and repeat counts written as a name (`Mod::lens`).
    lens: Vec<(Span, Vec<Ident>)>,
    /// Reading a function's result type (a returned `impl Fn` is E0264).
    in_ret: bool,
}

/// An `impl` block: inherent or of a trait.
enum ImplItem {
    Inherent(Impl),
    Trait(TraitImpl),
}

/// Maximum syntactic nesting (parenthesised and unary expressions, blocks,
/// `else if` chains, `==>` chains, `while` loops, types, units). Deeper input
/// is rejected with E0107 instead of overflowing the stack.
pub const MAX_NESTING: usize = 256;

/// Maximum depth of chains of operators below one another. Nesting alone
/// does not bound the tree: a chain is read at one level and its tree is as
/// deep as the chain is long, so chains inside the first operands of chains
/// add up. A link is one level of the tree, and two where it is a conversion
/// (`e as T`), so with this limit no tree is deeper than
/// `2 * MAX_DEPTH + MAX_NESTING`.
pub const MAX_DEPTH: usize = 512;

/// Rust constructs recognised only to be rejected with a precise message.
const UNSUPPORTED_ITEMS: &[&str] = &["static", "type", "extern", "unsafe", "macro_rules", "union"];

const RESERVED: &[&str] = &[
    "fn",
    "spec",
    "proof",
    "mod",
    "let",
    "mut",
    "while",
    "if",
    "else",
    "true",
    "false",
    "requires",
    "ensures",
    "decreases",
    "invariant",
    "forall",
    "exists",
    "old",
    "assert",
    "assume",
    "return",
    "for",
    "loop",
    "match",
    "break",
    "continue",
    "as",
    "pub",
    "struct",
    "enum",
    "impl",
    "trait",
    "use",
    "const",
    "static",
    "type",
    "unsafe",
    "self",
    "Self",
    "crate",
    "super",
    "where",
    "ref",
    "move",
    "dyn",
    "in",
    "async",
    "await",
];

/// Whether `name` is a name the parser accepts for a unit or definition: the
/// lexer's identifier rule (`[A-Za-z_][A-Za-z0-9_]*`) minus reserved words.
pub fn is_ident(name: &str) -> bool {
    let mut cs = name.chars();
    cs.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.contains(&name)
}

impl<'a> Parser<'a> {
    pub fn new(toks: Vec<Token>, diags: &'a mut Diags, text: &'a str) -> Self {
        Parser {
            text,
            toks,
            pos: 0,
            diags,
            depth: 0,
            height: 0,
            base: 0,
            no_struct: false,
            impl_ty: None,
            decl_ok: false,
            generics_span: None,
            units: Vec::new(),
            lens: Vec::new(),
            in_ret: false,
        }
    }

    /// E0107: nesting or chains deeper than `limit`.
    fn too_deep<T>(&mut self, limit: usize) -> PResult<T> {
        let text = format!("nesting deeper than {limit} levels");
        let fix = "split the expression with `let` bindings or helper functions";
        self.diags
            .push(Diag::new("E0107", self.span(), text).fix(fix, None));
        Err(())
    }

    /// Enters one nesting level, or reports E0107 at the limit.
    fn enter(&mut self) -> PResult<()> {
        if self.depth >= MAX_NESTING {
            return self.too_deep(MAX_NESTING);
        }
        self.depth += 1;
        Ok(())
    }

    /// Enters the level of one more link of a chain: its operand begins.
    fn link(&mut self) -> PResult<()> {
        self.enter()?;
        self.base = self.depth;
        Ok(())
    }

    /// Runs `f`, which may enter one level per link of a left-nested chain
    /// (`a + b + c`, `x[i][j]`), and restores the depth afterwards. The
    /// tree of a chain of `k` links is `k` levels deep above its first
    /// operand, which was read at the chain's own level: the chain's height
    /// is `k` more than what its operands hold, and from its level it stays
    /// within `MAX_DEPTH` (E0107).
    fn chain<T>(&mut self, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        let (d, held, base) = (self.depth, self.height, self.base);
        (self.height, self.base) = (0, d);
        let r = f(self);
        let h = self.height + (self.depth - d);
        self.depth = d;
        if r.is_ok() {
            if d + h > MAX_DEPTH {
                return self.too_deep(MAX_DEPTH);
            }
            self.base = base;
            self.height = held.max(d.saturating_sub(base) + h);
        }
        r
    }

    /// Runs `f` one nesting level deeper.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        self.enter()?;
        let r = f(self);
        self.depth -= 1;
        r
    }

    // ---------- token helpers ----------

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    fn peek_at(&self, n: usize) -> &Tok {
        let i = (self.pos + n).min(self.toks.len() - 1);
        &self.toks[i].tok
    }
    fn span(&self) -> Span {
        self.toks[self.pos].span
    }
    fn prev_span(&self) -> Span {
        self.toks[self.pos.saturating_sub(1)].span
    }
    fn bump(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn is_p(&self, p: &str) -> bool {
        matches!(self.peek(), Tok::P(q) if *q == p)
    }
    fn is_kw(&self, k: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == k)
    }
    fn eat_p(&mut self, p: &str) -> bool {
        if self.is_p(p) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn eat_kw(&mut self, k: &str) -> bool {
        if self.is_kw(k) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn describe(t: &Tok) -> String {
        match t {
            Tok::Ident(s) => format!("`{s}`"),
            Tok::Int(v, r) => format!("`{}`", r.text(*v)),
            Tok::Float(b) => format!("`{}`", crate::lexer::float_text(*b)),
            Tok::Str(_) => "string literal".into(),
            Tok::Char(_) => "character literal".into(),
            Tok::Byte(_) => "byte literal".into(),
            Tok::Bytes(_) => "byte string literal".into(),
            Tok::P(p) => format!("`{p}`"),
            Tok::Label(l) => format!("`'{l}`"),
            Tok::Eof => "end of file".into(),
        }
    }
    fn err_expected(&mut self, what: &str) {
        // Where the nesting limit stopped a type, what the callers miss
        // there is not a second finding.
        let here = self.span();
        if matches!(self.diags.items.last(), Some(d) if d.code == "E0107" && d.span == here) {
            return;
        }
        let found = Self::describe(self.peek());
        let mut d = Diag::new(
            "E0103",
            self.span(),
            format!("expected {what}, found {found}"),
        );
        // A single expected token (`;`, `)`, ..) can be inserted.
        if what.starts_with('`') && what.ends_with('`') && !what.contains(' ') {
            d = d.fix(format!("insert {what} before {found}"), None);
        }
        self.diags.push(d);
    }
    fn expect_p(&mut self, p: &str) -> PResult<Span> {
        if self.is_p(p) {
            Ok(self.bump().span)
        } else {
            self.err_expected(&format!("`{p}`"));
            Err(())
        }
    }
    fn ident(&mut self, what: &str) -> PResult<Ident> {
        match self.peek().clone() {
            Tok::Ident(name) if !RESERVED.contains(&name.as_str()) => {
                let span = self.bump().span;
                Ok(Ident { name, span })
            }
            _ => {
                self.err_expected(what);
                Err(())
            }
        }
    }

    /// Skip a balanced delimited group starting at the current token, if any.
    fn skip_group(&mut self) {
        let (open, close) = match self.peek() {
            Tok::P("(") => ("(", ")"),
            Tok::P("[") => ("[", "]"),
            Tok::P("{") => ("{", "}"),
            _ => return,
        };
        let mut depth = 0i32;
        loop {
            if self.is_p(open) {
                depth += 1;
            } else if self.is_p(close) {
                depth -= 1;
                if depth == 0 {
                    self.bump();
                    return;
                }
            } else if matches!(self.peek(), Tok::Eof) {
                return;
            }
            self.bump();
        }
    }

    /// Recover inside a block: stop after `;` or before `}` at the current depth.
    fn recover_stmt(&mut self) {
        let mut depth = 0i32;
        loop {
            match self.peek() {
                Tok::Eof => return,
                Tok::P("{") | Tok::P("(") | Tok::P("[") => depth += 1,
                Tok::P("}") => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
                // Unbalanced `)` / `]` left over from the failed statement: skip.
                Tok::P(")") | Tok::P("]") => depth = (depth - 1).max(0),
                Tok::P(";") if depth == 0 => {
                    self.bump();
                    return;
                }
                _ => {}
            }
            self.bump();
        }
    }

    /// Recover inside a mod: stop before the next item start or the closing `}`.
    /// `use a::b::c;`: a single name is kept for the
    /// checker to rewrite; a glob, a group or a rename is E0214 without a
    /// fix (the ledger has one name per definition).
    fn parse_use(&mut self) -> Option<UseItem> {
        let lo = self.span();
        self.bump();
        let mut path = Vec::new();
        while let Tok::Ident(n) = self.peek().clone() {
            path.push(Ident {
                name: n,
                span: self.span(),
            });
            self.bump();
            if self.peek() == &Tok::P("::") {
                self.bump();
            } else {
                break;
            }
        }
        if self.peek() == &Tok::P(";") && path.len() >= 2 {
            let hi = self.span();
            self.bump();
            return Some(UseItem {
                path,
                span: lo.to(hi),
            });
        }
        self.diags.push(
            Diag::new(
                "E0214",
                lo,
                "only a single name can be imported, and names are written in full",
            )
            .fix(
                "write every name of another unit by its full path, e.g. `unit::f(..)`",
                None,
            ),
        );
        // Skip to the item's `;` (a group `{a, b}` included).
        let mut depth = 0i32;
        loop {
            match self.peek() {
                Tok::Eof => return None,
                Tok::P("{") => depth += 1,
                Tok::P("}") if depth == 0 => return None,
                Tok::P("}") => depth -= 1,
                Tok::P(";") if depth == 0 => {
                    self.bump();
                    return None;
                }
                _ => {}
            }
            self.bump();
        }
    }

    fn recover_item(&mut self) {
        let mut depth = 0i32;
        loop {
            match self.peek() {
                Tok::Eof => return,
                Tok::P("{") => depth += 1,
                Tok::P("}") => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                    if depth == 0 {
                        self.bump();
                        if self.starts_item() || self.is_p("}") {
                            return;
                        }
                        continue;
                    }
                }
                _ if depth == 0 && self.starts_item() => return,
                _ => {}
            }
            self.bump();
        }
    }

    fn starts_item(&self) -> bool {
        match self.peek() {
            Tok::P("#") => true,
            Tok::Ident(s) => {
                matches!(
                    s.as_str(),
                    "fn" | "spec" | "proof" | "mod" | "pub" | "struct" | "enum" | "impl" | "trait"
                ) || UNSUPPORTED_ITEMS.contains(&s.as_str())
            }
            _ => false,
        }
    }

    // ---------- items ----------

    pub fn parse_program(&mut self) -> Program {
        let mut mods = Vec::new();
        while !matches!(self.peek(), Tok::Eof) {
            let start = self.pos;
            let attrs = self.attrs();
            if self.is_kw("mod") {
                if let Ok(m) = self.parse_mod(attrs) {
                    mods.push(m);
                } else {
                    self.recover_item();
                }
            } else {
                if self.is_kw("fn") || self.is_kw("spec") || self.is_kw("proof") {
                    self.diags.push(
                        Diag::new(
                            "E0703",
                            self.span(),
                            "items must be declared inside a `mod`",
                        )
                        .fix(
                            "wrap the item in `#[summary(\"..\")] mod name { .. }`",
                            None,
                        ),
                    );
                } else {
                    self.err_expected("`mod`");
                }
                self.bump();
                self.recover_item();
            }
            if self.pos == start {
                self.bump();
            }
        }
        Program { mods }
    }

    fn attrs(&mut self) -> Vec<Attr> {
        let mut out = Vec::new();
        while self.is_p("#") && matches!(self.peek_at(1), Tok::P("[")) {
            let lo = self.bump().span;
            self.bump();
            // Attribute names are their own namespace: `#[invariant(p)]`
            // (ADR-0060 §1) uses the loop clause's keyword.
            let name = match self.peek().clone() {
                Tok::Ident(n) if n == "invariant" => {
                    let span = self.bump().span;
                    Ok(Ident { name: n, span })
                }
                _ => self.ident("attribute name"),
            };
            let name = match name {
                Ok(n) => n,
                Err(_) => {
                    self.recover_attr();
                    continue;
                }
            };
            // Verus's `#[verifier::external_body]` (ADR-0029 §7, E0216).
            let mut verus_path = None;
            if name.name == "verifier"
                && self.is_p("::")
                && let Tok::Ident(seg) = self.peek_at(1).clone()
            {
                self.bump();
                verus_path = Some(Ident {
                    name: seg,
                    span: self.bump().span,
                });
            }
            let mut args = Vec::new();
            if self.eat_p("(") {
                while !self.is_p(")") && !matches!(self.peek(), Tok::Eof) {
                    match self.peek().clone() {
                        Tok::Ident(s) if matches!(self.peek_at(1), Tok::P("=")) => {
                            // `key = value` (ADR-0029 §1).
                            let key = Ident {
                                name: s,
                                span: self.bump().span,
                            };
                            self.bump();
                            let value = match self.peek().clone() {
                                Tok::Ident(v) => AttrArg::Ident(Ident {
                                    name: v,
                                    span: self.bump().span,
                                }),
                                Tok::Str(v) => AttrArg::Str(v, self.bump().span),
                                _ => {
                                    self.err_expected("a name or a string");
                                    self.bump();
                                    continue;
                                }
                            };
                            args.push(AttrArg::Pair(key, Box::new(value)));
                        }
                        Tok::Ident(s) => {
                            // A path argument `unit::name` is kept as one name.
                            let mut name = s;
                            let mut sp = self.bump().span;
                            while self.is_p("::") && matches!(self.peek_at(1), Tok::Ident(_)) {
                                self.bump();
                                if let Tok::Ident(seg) = self.peek().clone() {
                                    sp = sp.to(self.bump().span);
                                    name = format!("{name}::{seg}");
                                }
                            }
                            args.push(AttrArg::Ident(Ident { name, span: sp }));
                        }
                        Tok::P("<") => {
                            // A trait impl's method, `<unit::T as unit::Tr>::name`
                            // (the path diagnostics and the canonical form
                            // print), kept as one name.
                            match self.attr_impl_path() {
                                Some(i) => args.push(AttrArg::Ident(i)),
                                None => self.err_expected("`<Type as Trait>::name`"),
                            }
                        }
                        Tok::Str(s) => {
                            let sp = self.bump().span;
                            args.push(AttrArg::Str(s, sp));
                        }
                        _ => {
                            self.err_expected("attribute argument");
                            self.bump();
                        }
                    }
                    if !self.eat_p(",") {
                        break;
                    }
                }
                if self.expect_p(")").is_err() {
                    self.recover_attr();
                    continue;
                }
            }
            let hi = match self.expect_p("]") {
                Ok(s) => s,
                Err(_) => {
                    self.recover_attr();
                    continue;
                }
            };
            let span = lo.to(hi);
            // `#[verifier::external_body]`, `#[verifier(external_body)]`.
            let verus = match (&verus_path, args.as_slice()) {
                (Some(seg), []) => Some(seg.name.clone()),
                (None, [AttrArg::Ident(i)]) if name.name == "verifier" => Some(i.name.clone()),
                _ => None,
            };
            if verus.as_deref() == Some("external_body") {
                self.diags.push(
                    Diag::new(
                        "E0216",
                        span,
                        "Verus's `verifier` attribute: BMB writes `#[external_body]`",
                    )
                    .fix(
                        "write `#[external_body]` (with a `#[rationale(..)]` before it)",
                        Some("#[external_body]".into()),
                    ),
                );
                out.push(Attr {
                    name: Ident {
                        name: "external_body".into(),
                        span: name.span,
                    },
                    args: Vec::new(),
                    span,
                });
                continue;
            }
            if let Some(seg) = verus_path {
                self.diags.push(Diag::new(
                    "E0216",
                    span,
                    format!("Verus's `verifier::{}` attribute is not used", seg.name),
                ));
                continue;
            }
            out.push(Attr { name, args, span });
        }
        out
    }

    fn recover_attr(&mut self) {
        while !self.is_p("]") && !matches!(self.peek(), Tok::Eof) {
            self.bump();
        }
        self.eat_p("]");
    }

    fn parse_mod(&mut self, attrs: Vec<Attr>) -> PResult<Mod> {
        let depth = self.units.len();
        // The lengths written so far are the enclosing unit's: the nested
        // unit takes only its own.
        let outer = std::mem::take(&mut self.lens);
        let m = self.nested(|p| p.parse_mod_inner(attrs));
        self.lens = outer;
        self.units.truncate(depth);
        m
    }

    fn parse_mod_inner(&mut self, attrs: Vec<Attr>) -> PResult<Mod> {
        let lo = self.bump().span; // `mod`
        let name = self.ident("module name")?;
        self.units.push(name.name.clone());
        self.expect_p("{")?;
        let mut fns = Vec::new();
        let mut mods = Vec::new();
        let mut types = Vec::new();
        let mut impls = Vec::new();
        let mut traits = Vec::new();
        let mut trait_impls = Vec::new();
        let mut uses = Vec::new();
        let mut consts = Vec::new();
        while !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            let start = self.pos;
            let attrs = self.attrs();
            self.no_pub();
            if self.is_kw("const") {
                match self.parse_const(attrs) {
                    Ok(c) => consts.push(c),
                    Err(_) => self.recover_item(),
                }
            } else if self.is_kw("mod") {
                if let Ok(m) = self.parse_mod(attrs) {
                    mods.push(m);
                } else {
                    self.recover_item();
                }
            } else if self.is_kw("fn")
                || ((self.is_kw("spec") || self.is_kw("proof"))
                    && matches!(self.peek_at(1), Tok::Ident(s) if s == "fn"))
            {
                match self.parse_fn(attrs) {
                    Ok(f) => fns.push(f),
                    Err(_) => self.recover_item(),
                }
            } else if self.is_kw("struct") || self.is_kw("enum") {
                match self.parse_type_def(attrs) {
                    Ok(t) => types.push(t),
                    Err(_) => self.recover_item(),
                }
            } else if self.is_kw("impl") {
                // An `impl` block is no definition: its attributes would
                // be read by nothing.
                for a in &attrs {
                    self.diags.push(
                        Diag::new(
                            "E0605",
                            a.span,
                            format!("unknown attribute `{}` on an `impl` block", a.name.name),
                        )
                        .fix(
                            "an `impl` block takes no attributes: write it on the functions inside",
                            Some(String::new()),
                        ),
                    );
                }
                match self.parse_impl() {
                    Ok(ImplItem::Inherent(i)) => impls.push(i),
                    Ok(ImplItem::Trait(i)) => trait_impls.push(i),
                    Err(_) => self.recover_item(),
                }
            } else if self.is_kw("trait") {
                match self.parse_trait(attrs) {
                    Ok(t) => traits.push(t),
                    Err(_) => self.recover_item(),
                }
            } else if self.is_kw("use") {
                if let Some(u) = self.parse_use() {
                    uses.push(u);
                }
            } else if let Tok::Ident(s) = self.peek().clone()
                && UNSUPPORTED_ITEMS.contains(&s.as_str())
            {
                let sp = self.span();
                if s == "unsafe" {
                    self.diags.push(unsafe_habit(sp));
                } else if s == "static" {
                    // ADR-0052 §7: an immutable `static` is a `const`; a
                    // `static mut` is global state, which BMB passes as an
                    // argument (DESIGN §4.1 "Effects").
                    let mutable = matches!(self.peek_at(1), Tok::Ident(m) if m == "mut");
                    let d = Diag::new("E0261", sp, "`static` items are not used");
                    self.diags.push(if mutable {
                        d.fix(
                            "global mutable state is passed as an argument (DESIGN §4.1 \"Effects\")",
                            None,
                        )
                    } else {
                        d.fix("write `const`", Some("const".into()))
                    });
                } else {
                    let fix =
                        "units hold `fn`, `spec fn`, `const`, `struct`, `enum`, `trait` and `impl`";
                    self.diags.push(
                        Diag::new(
                            "E0207",
                            sp,
                            format!("`{s}` items are not supported in milestone 1"),
                        )
                        .fix(fix, None),
                    );
                }
                self.bump();
                self.recover_item();
            } else {
                self.err_expected("`fn`, `spec fn` or `mod`");
                // Attributes or `///` with no item after them: the `}`
                // still closes the unit.
                if !self.is_p("}") {
                    self.bump();
                    self.recover_item();
                }
            }
            if self.pos == start {
                self.bump();
            }
        }
        let hi = self.expect_p("}")?;
        Ok(Mod {
            name,
            attrs,
            fns,
            mods,
            types,
            impls,
            traits,
            trait_impls,
            uses,
            consts,
            // The enclosing unit's are set aside while this one is read
            // (`parse_mod`), so these are this unit's.
            lens: std::mem::take(&mut self.lens),
            span: lo.to(hi),
        })
    }

    /// `const NAME: T = e;` (ADR-0052 §1): the type is written.
    fn parse_const(&mut self, attrs: Vec<Attr>) -> PResult<ConstDef> {
        let lo = self.bump().span; // `const`
        let name = self.ident("constant name")?;
        self.expect_p(":")?;
        let ty = self.parse_type();
        self.expect_p("=")?;
        let value = self.parse_expr()?;
        let hi = self.expect_p(";")?;
        Ok(ConstDef {
            attrs,
            name,
            ty,
            value,
            span: lo.to(hi),
        })
    }

    /// An array length or repeat count written as a `const`'s name (`N`,
    /// `unit::N`), recorded at `at` (`Mod::lens`).
    fn length_name(&mut self, at: Span) -> Option<()> {
        let mut path = Vec::new();
        while let Tok::Ident(s) = self.peek().clone() {
            let sp = self.bump().span;
            path.push(Ident { name: s, span: sp });
            if !self.eat_p("::") {
                break;
            }
        }
        if path.is_empty() {
            return None;
        }
        self.lens.push((at, path));
        Some(())
    }

    /// `<T, U: Copy + geo::Shape>` (ADR-0046 §1), or nothing. Const
    /// parameters are outside the language.
    fn parse_generics(&mut self) -> Vec<TypeParam> {
        let mut out = Vec::new();
        self.generics_span = None;
        if !self.is_p("<") {
            return out;
        }
        let lo = self.bump().span;
        while !self.is_p(">") && !matches!(self.peek(), Tok::Eof) {
            // A lifetime is reported by the lexer (E0208) and leaves its comma.
            if self.eat_p(",") {
                continue;
            }
            if self.is_kw("const") {
                self.diags.push(
                    Diag::new(
                        "E0207",
                        self.span(),
                        "const generic parameters are not supported (ADR-0046 open question 1)",
                    )
                    .fix(
                        "take the length as a value: a slice `&[T]` and its `len()`",
                        None,
                    ),
                );
                self.skip_angle_from();
                return out;
            }
            let Ok(name) = self.ident("type parameter") else {
                self.skip_angle_from();
                return out;
            };
            let mut bounds = Vec::new();
            let mut fn_bound = None;
            if self.eat_p(":") {
                loop {
                    // `Fn(A, B) -> R` (ADR-0053 §1).
                    if let Tok::Ident(n) = self.peek().clone()
                        && matches!(n.as_str(), "Fn" | "FnMut" | "FnOnce")
                        && matches!(self.peek_at(1), Tok::P("("))
                    {
                        let at = self.bump().span;
                        let kind = match n.as_str() {
                            "Fn" => FnTrait::Fn,
                            "FnMut" => FnTrait::FnMut,
                            _ => FnTrait::FnOnce,
                        };
                        self.bump(); // `(`
                        let mut params = Vec::new();
                        while !self.is_p(")") && !matches!(self.peek(), Tok::Eof) {
                            params.push(self.parse_type());
                            if !self.eat_p(",") {
                                break;
                            }
                        }
                        let _ = self.expect_p(")");
                        let ret = if self.eat_p("->") {
                            self.parse_type()
                        } else {
                            Type {
                                kind: TypeKind::Unit,
                                span: self.prev_span(),
                            }
                        };
                        fn_bound = Some(FnBound {
                            kind,
                            params,
                            ret,
                            span: at.to(self.prev_span()),
                        });
                        if !self.eat_p("+") {
                            break;
                        }
                        continue;
                    }
                    let mut path = Vec::new();
                    while let Tok::Ident(n) = self.peek().clone() {
                        path.push(Ident {
                            name: n,
                            span: self.span(),
                        });
                        self.bump();
                        if !(self.is_p("::") && matches!(self.peek_at(1), Tok::Ident(_))) {
                            break;
                        }
                        self.bump();
                    }
                    if path.is_empty() {
                        self.err_expected("trait bound");
                        self.skip_angle_from();
                        return out;
                    }
                    bounds.push(path);
                    if !self.eat_p("+") {
                        break;
                    }
                }
            }
            let span = name.span.to(self.prev_span());
            out.push(TypeParam {
                name,
                bounds,
                fn_bound,
                span,
            });
            if !self.eat_p(",") {
                break;
            }
        }
        if let Ok(hi) = self.expect_p(">") {
            self.generics_span = Some(lo.to(hi));
        }
        out
    }

    /// A `where` clause (Rust habit, E0240): its bounds join the type
    /// parameters they name, and the fix writes them there (the normal
    /// form). `gs` are the parameters read before; the fix
    /// rewrites the text from their `<` to the clause's end.
    fn parse_where(&mut self, gs: &mut [TypeParam], gspan: Option<Span>) {
        if !self.is_kw("where") {
            return;
        }
        let lo = self.bump().span;
        let mut ok = true;
        loop {
            if self.is_p("{")
                || self.is_p(";")
                || ["requires", "ensures", "decreases"]
                    .iter()
                    .any(|k| self.is_kw(k))
            {
                break;
            }
            let ty = self.parse_type();
            let name = match &ty.kind {
                TypeKind::Named { path, args } if path.len() == 1 && args.is_empty() => {
                    Some(path[0].clone())
                }
                _ => None,
            };
            let mut bounds = Vec::new();
            if self.expect_p(":").is_err() {
                return;
            }
            loop {
                let mut path = Vec::new();
                while let Tok::Ident(n) = self.peek().clone() {
                    path.push(Ident {
                        name: n,
                        span: self.span(),
                    });
                    self.bump();
                    if !(self.is_p("::") && matches!(self.peek_at(1), Tok::Ident(_))) {
                        break;
                    }
                    self.bump();
                }
                if path.is_empty() {
                    self.err_expected("trait bound");
                    return;
                }
                bounds.push(path);
                if !self.eat_p("+") {
                    break;
                }
            }
            match name.and_then(|n| gs.iter_mut().find(|g| g.name.name == n)) {
                Some(g) => {
                    for b in bounds {
                        let text = |p: &[Ident]| {
                            p.iter()
                                .map(|i| i.name.as_str())
                                .collect::<Vec<_>>()
                                .join("::")
                        };
                        if !g.bounds.iter().any(|x| text(x) == text(&b)) {
                            g.bounds.push(b);
                        }
                    }
                }
                None => ok = false,
            }
            if !self.eat_p(",") {
                break;
            }
        }
        let span = lo.to(self.prev_span());
        let d = Diag::new(
            "E0240",
            span,
            "a `where` clause is not used: bounds are written next to the type parameter",
        );
        // The parameters with their bounds, then the text up to `where`.
        let fix = gspan.filter(|_| ok).map(|g| {
            let between = self
                .text
                .get(g.hi as usize..lo.lo as usize)
                .unwrap_or_default()
                .trim_end();
            let r = format!("{}{between}", crate::fmt::generics_str(gs));
            (g.to(span), r)
        });
        self.diags.push(match fix {
            Some((sp, r)) => Diag {
                span: sp,
                ..d.fix("write each bound next to its type parameter", Some(r))
            },
            None => d.fix(
                "write each bound next to its type parameter: `<T: Copy + Ord>`; bounds on other types are not supported",
                None,
            ),
        });
    }

    /// Skips to the `>` closing a parameter list already opened.
    fn skip_angle_from(&mut self) {
        let mut depth = 1;
        loop {
            match self.peek() {
                Tok::P("<") => depth += 1,
                Tok::P(">") => {
                    depth -= 1;
                    if depth == 0 {
                        self.bump();
                        return;
                    }
                }
                Tok::Eof | Tok::P("{") | Tok::P(";") | Tok::P("(") => return,
                _ => {}
            }
            self.bump();
        }
    }

    /// `<A, B>` after `::` in an expression path.
    fn parse_type_args(&mut self) -> Vec<Type> {
        let mut args = Vec::new();
        self.bump(); // `<`
        while !self.is_p(">") && !matches!(self.peek(), Tok::Eof) {
            args.push(self.parse_type());
            if !self.eat_p(",") {
                break;
            }
        }
        let _ = self.expect_p(">");
        args
    }

    /// `struct T { f: U, .. }` or `enum T { A, B(U, V), .. }` (ADR-0026 §1).
    fn parse_type_def(&mut self, attrs: Vec<Attr>) -> PResult<TypeDef> {
        let lo = self.span();
        let is_struct = matches!(self.bump().tok, Tok::Ident(ref k) if k == "struct");
        let name = self.ident("type name")?;
        let mut generics = self.parse_generics();
        let gspan = self.generics_span;
        self.parse_where(&mut generics, gspan);
        if is_struct && self.is_p("(") {
            let sp = self.span();
            self.skip_group();
            self.eat_p(";");
            self.diags.push(
                Diag::new(
                    "E0233",
                    sp.to(self.prev_span()),
                    "tuple structs are not allowed",
                )
                .fix("name the fields: `struct P { a: T, b: U }`", None),
            );
            return Err(());
        }
        self.expect_p("{")?;
        let kind = if is_struct {
            let mut fields = Vec::new();
            while !self.is_p("}") {
                let fname = self.ident("field name")?;
                self.expect_p(":")?;
                let ty = self.parse_type();
                fields.push(Field { name: fname, ty });
                if !self.eat_p(",") {
                    break;
                }
            }
            TypeDefKind::Struct(fields)
        } else {
            let mut variants = Vec::new();
            while !self.is_p("}") {
                let vname = self.ident("variant name")?;
                let mut payload = Vec::new();
                if self.is_p("{") {
                    self.diags.push(
                        Diag::new("E0233", self.span(), "struct-like variants are not allowed")
                            .fix("wrap a struct with named fields: `V(Data)`", None),
                    );
                    self.skip_group();
                } else if self.eat_p("(") {
                    while !self.is_p(")") {
                        payload.push(self.parse_type());
                        if !self.eat_p(",") {
                            break;
                        }
                    }
                    self.expect_p(")")?;
                }
                let span = vname.span.to(self.prev_span());
                variants.push(Variant {
                    name: vname,
                    payload,
                    span,
                });
                if !self.eat_p(",") {
                    break;
                }
            }
            TypeDefKind::Enum(variants)
        };
        let hi = self.expect_p("}")?;
        Ok(TypeDef {
            name,
            generics,
            attrs,
            kind,
            span: lo.to(hi),
        })
    }

    /// `impl T { fn .. }` (ADR-0026 §3).
    /// `impl T { .. }` (ADR-0026), or `impl Trait for T { .. }` (ADR-0046 §2).
    fn parse_impl(&mut self) -> PResult<ImplItem> {
        let lo = self.bump().span; // `impl`
        let mut generics = self.parse_generics();
        let gspan = self.generics_span;
        let first = self.parse_type();
        if self.eat_kw("for") {
            let trait_path = match &first.kind {
                TypeKind::Named { path, args } if args.is_empty() => {
                    let mut out = Vec::new();
                    let mut sp = first.span;
                    // Segment spans: the path is written without spaces.
                    for seg in path {
                        let hi = sp.lo + seg.len() as u32;
                        out.push(Ident {
                            name: seg.clone(),
                            span: Span { hi, ..sp },
                        });
                        sp.lo = hi + 2;
                    }
                    out
                }
                _ => {
                    self.diags.push(
                        Diag::new("E0103", first.span, "expected a trait name before `for`")
                            .fix("write `impl Trait for T { .. }`", None),
                    );
                    return Err(());
                }
            };
            let self_ty = self.parse_type();
            self.parse_where(&mut generics, gspan);
            let (fns, hi) = self.impl_body(Self::type_text(&self_ty))?;
            return Ok(ImplItem::Trait(TraitImpl {
                generics,
                trait_path,
                self_ty,
                fns,
                span: lo.to(hi),
            }));
        }
        let (ty, ty_args) = match first.kind {
            TypeKind::Named { path, args } if path.len() == 1 => (
                Ident {
                    name: path[0].clone(),
                    span: Span {
                        hi: first.span.lo + path[0].len() as u32,
                        ..first.span
                    },
                },
                args,
            ),
            _ => {
                self.diags.push(
                    Diag::new(
                        "E0308",
                        first.span,
                        "`impl T { .. }` names a struct or enum of this unit",
                    )
                    .fix(
                        "declare the functions in the unit of the type, or implement a trait: `impl Trait for T { .. }`",
                        None,
                    ),
                );
                return Err(());
            }
        };
        self.parse_where(&mut generics, gspan);
        let (fns, hi) = self.impl_body(Some(ty.name.clone()))?;
        Ok(ImplItem::Inherent(Impl {
            generics,
            ty,
            ty_args,
            fns,
            span: lo.to(hi),
        }))
    }

    /// The text of a written type for the receiver fix, when simple.
    fn type_text(t: &Type) -> Option<String> {
        Some(match &t.kind {
            TypeKind::Named { path, args } if args.is_empty() => path.join("::"),
            TypeKind::Named { path, args } => {
                let a: Option<Vec<String>> = args.iter().map(Self::type_text).collect();
                format!("{}<{}>", path.join("::"), a?.join(", "))
            }
            TypeKind::Int(i) => i.name().into(),
            TypeKind::Bool => "bool".into(),
            _ => return None,
        })
    }

    /// The functions of an `impl` block from its `{`, and the span of `}`.
    fn impl_body(&mut self, impl_ty: Option<String>) -> PResult<(Vec<FnDef>, Span)> {
        self.expect_p("{")?;
        let mut fns = Vec::new();
        let outer = std::mem::replace(&mut self.impl_ty, impl_ty);
        while !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            let start = self.pos;
            let attrs = self.attrs();
            self.no_pub();
            if self.is_kw("fn")
                || (self.is_kw("spec") && matches!(self.peek_at(1), Tok::Ident(s) if s == "fn"))
            {
                match self.parse_fn(attrs) {
                    Ok(f) => fns.push(f),
                    Err(_) => self.recover_item(),
                }
            } else {
                self.err_expected("`fn` or `spec fn`");
                self.bump();
                self.recover_item();
            }
            if self.pos == start {
                self.bump();
            }
        }
        self.impl_ty = outer;
        let hi = self.expect_p("}")?;
        Ok((fns, hi))
    }

    /// E0207 for a `pub` before an item.
    fn no_pub(&mut self) {
        if self.is_kw("pub") {
            let sp = self.bump().span;
            self.diags.push(
                Diag::new(
                    "E0207",
                    sp,
                    "`pub` is not used; every definition of a unit is part of its surface",
                )
                .fix("remove `pub`", Some(String::new())),
            );
        }
    }

    /// `trait Name { fn m(self: &Self) -> T; .. }` (ADR-0046 §1). A method
    /// ends with `;`, or with a body (a default body).
    fn parse_trait(&mut self, attrs: Vec<Attr>) -> PResult<TraitDef> {
        let lo = self.bump().span; // `trait`
        let name = self.ident("trait name")?;
        if self.is_p("<") {
            let sp = self.span();
            self.diags.push(
                Diag::new(
                    "E0207",
                    sp,
                    "generic traits are not supported (ADR-0046 §1)",
                )
                .fix("put the type parameters on the methods", None),
            );
            self.skip_angle();
        }
        if self.is_p(":") {
            let sp = self.span();
            self.diags.push(
                Diag::new("E0207", sp, "supertraits are not supported (ADR-0046 §1)")
                    .fix("bound the type parameters by each trait: `T: A + B`", None),
            );
            while !self.is_p("{") && !matches!(self.peek(), Tok::Eof) {
                self.bump();
            }
        }
        self.expect_p("{")?;
        let mut fns = Vec::new();
        let outer = self.impl_ty.replace("Self".into());
        while !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            let start = self.pos;
            let attrs = self.attrs();
            self.no_pub();
            if self.is_kw("fn")
                || (self.is_kw("spec") && matches!(self.peek_at(1), Tok::Ident(s) if s == "fn"))
            {
                self.decl_ok = true;
                let r = self.parse_fn(attrs);
                let has_body = !std::mem::take(&mut self.decl_ok);
                match r {
                    Ok(f) => fns.push(TraitFn { f, has_body }),
                    Err(_) => self.recover_item(),
                }
            } else {
                self.err_expected("`fn` or `spec fn`");
                self.bump();
                self.recover_item();
            }
            if self.pos == start {
                self.bump();
            }
        }
        self.impl_ty = outer;
        let hi = self.expect_p("}")?;
        Ok(TraitDef {
            name,
            attrs,
            fns,
            span: lo.to(hi),
        })
    }

    fn parse_fn(&mut self, attrs: Vec<Attr>) -> PResult<FnDef> {
        let lo = self.span();
        let kind = if self.eat_kw("spec") {
            FnKind::Spec
        } else if self.eat_kw("proof") {
            FnKind::Proof
        } else {
            FnKind::Exec
        };
        self.bump(); // `fn`
        let name = self.ident("function name")?;
        let generics = self.parse_generics();
        self.expect_p("(")?;
        let mut params = Vec::new();
        while !self.is_p(")") {
            if self.is_kw("mut") {
                let sp = self.bump().span;
                self.diags.push(
                    Diag::new("E0210", sp, "`mut` parameters are not allowed").fix(
                        "copy into a `let mut` local inside the body",
                        Some(String::new()),
                    ),
                );
            }
            // `self: &T` names the receiver (ADR-0026); `&self`, `&mut self` and
            // a bare `self` leave the type out.
            let short = match (self.peek(), self.peek_at(1), self.peek_at(2)) {
                (Tok::P("&"), Tok::Ident(s), _) if s == "self" => true,
                (Tok::P("&"), Tok::Ident(m), Tok::Ident(s)) if m == "mut" && s == "self" => true,
                (Tok::Ident(s), next, _) => s == "self" && !matches!(next, Tok::P(":")),
                _ => false,
            };
            if short {
                let lo = self.span();
                let form = match (self.peek(), self.peek_at(1)) {
                    (Tok::P("&"), Tok::Ident(m)) if m == "mut" => "&mut ",
                    (Tok::P("&"), _) => "&",
                    _ => "",
                };
                while !self.is_kw("self") {
                    self.bump();
                }
                let sp = lo.to(self.bump().span);
                let mut d = Diag::new("E0228", sp, "the receiver needs its type");
                let mut kind = TypeKind::Error;
                d = match &self.impl_ty {
                    Some(t) => {
                        let named = Type {
                            kind: TypeKind::Named {
                                path: vec![t.clone()],
                                args: Vec::new(),
                            },
                            span: sp,
                        };
                        kind = match form {
                            "" => named.kind,
                            f => TypeKind::Ref {
                                mutable: f == "&mut ",
                                inner: Box::new(named),
                            },
                        };
                        let r = format!("self: {form}{t}");
                        d.fix(format!("write `{r}`"), Some(r))
                    }
                    None => d.fix(
                        "write `self: &T`, `self: &mut T` or `self: T` with the `impl` type",
                        None,
                    ),
                };
                self.diags.push(d);
                params.push(Param {
                    name: Ident {
                        name: "self".into(),
                        span: sp,
                    },
                    ty: Type { kind, span: sp },
                });
                if !self.eat_p(",") {
                    break;
                }
                continue;
            }
            let pname = if self.is_kw("self") {
                let span = self.bump().span;
                Ident {
                    name: "self".into(),
                    span,
                }
            } else {
                self.ident("parameter name")?
            };
            self.expect_p(":")?;
            let ty = self.parse_type();
            params.push(Param { name: pname, ty });
            if !self.eat_p(",") {
                break;
            }
        }
        self.expect_p(")")?;
        let gspan = self.generics_span;
        let mut generics = generics;
        let ret = if kind == FnKind::Proof {
            // A proof fn returns nothing and writes no return type (ADR-0062
            // §1, E0256).
            let unit = Ret {
                name: None,
                ty: Type {
                    kind: TypeKind::Unit,
                    span: self.prev_span(),
                },
            };
            if self.is_p("->") {
                let lo = self.span();
                self.bump();
                self.parse_ret()?;
                let sp = lo.to(self.prev_span());
                self.diags.push(
                    Diag::new(
                        "E0256",
                        sp,
                        "a `proof fn` has no return type: what it proves is its `ensures`",
                    )
                    .fix("remove the return type", Some(String::new())),
                );
            }
            unit
        } else if self.eat_p("->") {
            self.parse_ret()?
        } else {
            let sp = self.prev_span();
            self.diags.push(
                Diag::new("E0209", sp, "function return type is required")
                    .fix("add `-> ()`", Some(") -> ()".into())),
            );
            Ret {
                name: None,
                ty: Type {
                    kind: TypeKind::Unit,
                    span: sp,
                },
            }
        };
        self.parse_where(&mut generics, gspan);
        let (requires, ensures, decreases) = self.parse_clauses()?;
        // A trait method without a default body ends with `;`.
        let body = if self.decl_ok && self.is_p(";") {
            let sp = self.bump().span;
            Block {
                stmts: Vec::new(),
                tail: None,
                span: sp,
            }
        } else {
            self.decl_ok = false;
            self.parse_block()?
        };
        let span = lo.to(body.span);
        Ok(FnDef {
            kind,
            name,
            generics,
            attrs,
            params,
            ret,
            requires,
            ensures,
            decreases,
            body,
            span,
        })
    }

    fn skip_angle(&mut self) {
        let mut depth = 0;
        loop {
            match self.peek() {
                Tok::P("<") => depth += 1,
                Tok::P(">") => {
                    depth -= 1;
                    if depth == 0 {
                        self.bump();
                        return;
                    }
                }
                Tok::Eof | Tok::P("{") | Tok::P(";") => return,
                _ => {}
            }
            self.bump();
        }
    }

    /// `[move] |x: T, ..| -> R requires .., ensures .., { body }` (ADR-0053
    /// §1, §2): the parameters' and result's types are written (E0263).
    fn parse_closure(&mut self, is_move: bool, lo: Span) -> PResult<Expr> {
        let mut params = Vec::new();
        if !self.eat_p("||") {
            self.expect_p("|")?;
            while !self.is_p("|") && !matches!(self.peek(), Tok::Eof) {
                let name = self.ident("closure parameter")?;
                if !self.eat_p(":") {
                    self.diags.push(
                        Diag::new(
                            "E0263",
                            name.span,
                            format!("closure parameter `{}` needs its type", name.name),
                        )
                        .fix("write `x: T` (types are written, DESIGN §4.1)", None),
                    );
                    return Err(());
                }
                let ty = self.parse_type();
                params.push(Param { name, ty });
                if !self.eat_p(",") {
                    break;
                }
            }
            self.expect_p("|")?;
        }
        if !self.eat_p("->") {
            self.diags.push(
                Diag::new(
                    "E0263",
                    lo.to(self.prev_span()),
                    "a closure needs its result type",
                )
                .fix("write `-> T` or `-> (r: T)` after the parameters", None),
            );
            return Err(());
        }
        let ret = self.parse_ret()?;
        let (requires, ensures, _) = self.parse_clauses()?;
        let body = self.parse_block()?;
        let span = lo.to(self.prev_span());
        Ok(Expr {
            kind: ExprKind::Closure(Box::new(Closure {
                is_move,
                params,
                ret,
                requires,
                ensures,
                body,
                span,
            })),
            span,
        })
    }

    fn parse_ret(&mut self) -> PResult<Ret> {
        let was = std::mem::replace(&mut self.in_ret, true);
        let r = self.parse_ret_inner();
        self.in_ret = was;
        r
    }

    fn parse_ret_inner(&mut self) -> PResult<Ret> {
        if self.is_p("(") {
            if matches!(self.peek_at(1), Tok::P(")")) {
                let lo = self.bump().span;
                let hi = self.bump().span;
                return Ok(Ret {
                    name: None,
                    ty: Type {
                        kind: TypeKind::Unit,
                        span: lo.to(hi),
                    },
                });
            }
            if matches!(self.peek_at(1), Tok::Ident(_)) && matches!(self.peek_at(2), Tok::P(":")) {
                self.bump();
                let name = self.ident("result name")?;
                self.bump(); // `:`
                let ty = self.parse_type();
                self.expect_p(")")?;
                return Ok(Ret {
                    name: Some(name),
                    ty,
                });
            }
        }
        Ok(Ret {
            name: None,
            ty: self.parse_type(),
        })
    }

    fn parse_clauses(&mut self) -> PResult<(Vec<Expr>, Vec<Expr>, Option<Expr>)> {
        let order = ["requires", "ensures", "decreases"];
        let mut stage = 0usize;
        let mut requires = Vec::new();
        let mut ensures = Vec::new();
        let mut decreases = None;
        while let Some(k) = order.iter().position(|k| self.is_kw(k)) {
            if k + 1 == stage && k < 2 {
                self.repeated_keyword();
            } else if k < stage {
                self.diags.push(Diag::new(
                    "E0103",
                    self.span(),
                    "clauses must appear in the order `requires`, `ensures`, `decreases`",
                ));
            }
            stage = k + 1;
            self.bump();
            match k {
                0 => requires.extend(self.clause_list()?),
                1 => ensures.extend(self.clause_list()?),
                _ => {
                    let e = self.parse_expr()?;
                    self.eat_p(",");
                    decreases = Some(e);
                }
            }
        }
        Ok((requires, ensures, decreases))
    }

    fn clause_list(&mut self) -> PResult<Vec<Expr>> {
        let mut out = Vec::new();
        loop {
            out.push(self.parse_expr()?);
            if !self.eat_p(",") {
                break;
            }
            if self.is_p("{")
                || self.is_p(";")
                || ["requires", "ensures", "decreases", "invariant"]
                    .iter()
                    .any(|k| self.is_kw(k))
            {
                break;
            }
        }
        Ok(out)
    }

    /// The clause keyword at the cursor repeats the one before its list
    /// (`invariant a, invariant b,`, Dafny's form): the list goes on (an
    /// input alias, ADR-0095 B5). The fix deletes the keyword and writes
    /// the comma the list needs: `a, b`.
    fn repeated_keyword(&mut self) {
        let kw = self.span();
        let prev = self.prev_span();
        let comma = self.pos > 0 && matches!(self.toks[self.pos - 1].tok, Tok::P(","));
        let span = Span {
            file: kw.file,
            lo: prev.hi,
            hi: kw.hi,
        };
        let name = Self::describe(self.peek());
        self.diags.aliases.push(
            Diag::new(
                "W0912",
                span,
                format!("{name} repeated: one keyword lists the clauses"),
            )
            .fix(
                "list the clauses after one keyword",
                Some(if comma { "" } else { "," }.into()),
            ),
        );
    }

    /// `invariant ..,` lists, the keyword repeated or not (ADR-0095 B5).
    /// `more` when the loop already has clauses written before this list
    /// (in its head, for the clauses at the start of its body).
    fn invariant_lists(&mut self, out: &mut Vec<Expr>, mut more: bool) -> PResult<()> {
        while self.is_kw("invariant") {
            if more {
                self.repeated_keyword();
            }
            more = true;
            self.bump();
            out.extend(self.clause_list()?);
        }
        Ok(())
    }

    /// The clauses of a loop written at the start of its body (`while c {
    /// invariant a, decreases d, .. }`): read as the head's (an input
    /// alias, ADR-0095 B6). At `{` followed by `invariant` or `decreases`,
    /// it reads `{` and the clauses and gives the span of `{`; the caller
    /// reads the rest of the block. The fix moves the clauses before the
    /// body, in the normal form's layout. `loop_lo` is where the loop starts.
    fn body_clauses(
        &mut self,
        loop_lo: Span,
        invariants: &mut Vec<Expr>,
        decreases: &mut Option<Expr>,
    ) -> PResult<Option<Span>> {
        if self.is_kw("invariant") {
            let order = "clauses must appear in the order `invariant`, `decreases`";
            let d = Diag::new("E0103", self.span(), order);
            let d = d.fix("move `invariant` and its clauses before `decreases`", None);
            self.diags.push(d);
            self.invariant_lists(invariants, false)?;
        }
        let lead = matches!(self.peek_at(1), Tok::Ident(k) if k == "invariant" || k == "decreases");
        if !self.is_p("{") || !lead {
            return Ok(None);
        }
        let before = self.prev_span();
        let open = self.bump().span;
        let first = self.span();
        let had = !invariants.is_empty();
        self.invariant_lists(invariants, had)?;
        if self.is_kw("decreases") {
            let sp = self.bump().span;
            let e = self.parse_expr()?;
            self.eat_p(",");
            if decreases.is_some() {
                self.diags.push(Diag::new(
                    "E0103",
                    sp,
                    "the loop has a `decreases` clause already",
                ));
            } else {
                *decreases = Some(e);
            }
        }
        let last = self.prev_span();
        let text = self.text;
        let at = |i: u32| text.get(..i as usize).unwrap_or_default();
        let line = at(loop_lo.lo).rfind('\n').map_or(0, |i| i + 1);
        let indent: String = text[line..].chars().take_while(|c| *c == ' ').collect();
        let clauses = text
            .get(first.lo as usize..last.hi as usize)
            .unwrap_or_default();
        let r = format!("\n{indent}    {clauses}\n{indent}{{");
        self.diags.aliases.push(
            Diag::new(
                "W0913",
                Span {
                    file: open.file,
                    lo: before.hi,
                    hi: last.hi,
                },
                "the loop's clauses are written at the start of its body",
            )
            .fix("write the clauses before the body", Some(r)),
        );
        Ok(Some(open))
    }

    // ---------- types ----------

    fn parse_type(&mut self) -> Type {
        if self.enter().is_err() {
            return Type {
                kind: TypeKind::Error,
                span: self.span(),
            };
        }
        let t = self.parse_type_inner();
        self.depth -= 1;
        t
    }

    fn parse_type_inner(&mut self) -> Type {
        // Function pointer types and `impl Fn(..)` (ADR-0053 §1): a function
        // value is a type parameter with an `Fn` bound.
        let lo = self.span();
        let fn_ptr = matches!(self.peek(), Tok::Ident(k) if k == "fn")
            && matches!(self.peek_at(1), Tok::P("("));
        let impl_fn = matches!(self.peek(), Tok::Ident(k) if k == "impl")
            && matches!(self.peek_at(1), Tok::Ident(k) if matches!(k.as_str(), "Fn" | "FnMut" | "FnOnce"));
        if fn_ptr || impl_fn {
            self.bump();
            if impl_fn {
                self.bump();
            }
            self.bump(); // `(`
            while !self.is_p(")") && !matches!(self.peek(), Tok::Eof) {
                self.parse_type();
                if !self.eat_p(",") {
                    break;
                }
            }
            let _ = self.expect_p(")");
            if self.eat_p("->") {
                self.parse_type();
            }
            let span = lo.to(self.prev_span());
            let d = if fn_ptr || self.in_ret {
                Diag::new(
                    "E0264",
                    span,
                    if fn_ptr {
                        "function pointer types are not used"
                    } else {
                        "a closure is not returned: it does not leave the function that makes it"
                    },
                )
                .fix(
                    "take a type parameter `F: Fn(..) -> R` and pass the function or closure as its value (ADR-0053 §1, §3)",
                    None,
                )
            } else {
                Diag::new("E0265", span, "an argument-position `impl Fn(..)` is a type parameter")
                    .fix(
                        "declare `<F: Fn(..) -> R>` on the function and take `f: F` (one form, ADR-0053 §1)",
                        None,
                    )
            };
            self.diags.push(d);
            return Type {
                kind: TypeKind::Error,
                span,
            };
        }
        let lo = self.span();
        match self.peek().clone() {
            Tok::Ident(s) if s == "Self" => {
                self.bump();
                Type {
                    kind: TypeKind::Named {
                        path: vec![s],
                        args: Vec::new(),
                    },
                    span: lo,
                }
            }
            Tok::Ident(s) if s == "dyn" => {
                self.bump();
                let inner = self.parse_type();
                let span = lo.to(inner.span);
                self.diags.push(
                    Diag::new("E0236", span, "trait objects (`dyn Trait`) are not used")
                        .fix(
                            "calls are static: take a type parameter bounded by the trait, or an enum of the closed set of variants",
                            None,
                        ),
                );
                Type {
                    kind: TypeKind::Error,
                    span,
                }
            }
            Tok::P("&") => {
                self.bump();
                let mutable = self.eat_kw("mut");
                let inner = self.parse_type();
                let span = lo.to(inner.span);
                Type {
                    kind: TypeKind::Ref {
                        mutable,
                        inner: Box::new(inner),
                    },
                    span,
                }
            }
            Tok::P("(") if matches!(self.peek_at(1), Tok::P(")")) => {
                self.bump();
                let hi = self.bump().span;
                Type {
                    kind: TypeKind::Unit,
                    span: lo.to(hi),
                }
            }
            // A tuple type (E0233, as the tuple value).
            Tok::P("(") => {
                self.bump();
                let mut depth = 1usize;
                while depth > 0 && !matches!(self.peek(), Tok::Eof) {
                    if self.is_p("(") {
                        depth += 1;
                    } else if self.is_p(")") {
                        depth -= 1;
                    }
                    self.bump();
                }
                let span = lo.to(self.prev_span());
                self.diags.push(
                    Diag::new("E0233", span, "tuple types are not allowed")
                        .fix("use a struct with named fields", None),
                );
                Type {
                    kind: TypeKind::Error,
                    span,
                }
            }
            Tok::P("[") => {
                self.bump();
                let elem = self.parse_type();
                if self.eat_p(";") {
                    let n = match self.peek().clone() {
                        Tok::Int(v, _) => {
                            let sp = self.bump().span;
                            // Same limit as `[v; N]` literals.
                            if v > u32::MAX as u128 {
                                self.diags.push(Diag::new(
                                    "E0406",
                                    sp,
                                    "array length is too large",
                                ));
                                u64::MAX
                            } else {
                                v as u64
                            }
                        }
                        // A `const`'s name (ADR-0052 §4), recorded at the
                        // type's span below.
                        Tok::Ident(_) => {
                            let mut path = Vec::new();
                            while let Tok::Ident(s) = self.peek().clone() {
                                self.bump();
                                path.push(s);
                                if !self.eat_p("::") {
                                    break;
                                }
                            }
                            let hi = self.span();
                            let _ = self.expect_p("]");
                            return Type {
                                kind: TypeKind::ArrayN(Box::new(elem), path),
                                span: lo.to(hi),
                            };
                        }
                        _ => {
                            self.err_expected("array length");
                            0
                        }
                    };
                    let hi = self.span();
                    let _ = self.expect_p("]");
                    return Type {
                        // Too large (reported above): no follow-on type errors.
                        kind: if n == u64::MAX {
                            TypeKind::Error
                        } else {
                            TypeKind::Array(Box::new(elem), n)
                        },
                        span: lo.to(hi),
                    };
                }
                let hi = self.span();
                let _ = self.expect_p("]");
                Type {
                    kind: TypeKind::Slice(Box::new(elem)),
                    span: lo.to(hi),
                }
            }
            Tok::Ident(s)
                if !matches!(
                    s.as_str(),
                    "i64"
                        | "u64"
                        | "usize"
                        | "bool"
                        | "i8"
                        | "i16"
                        | "i32"
                        | "i128"
                        | "isize"
                        | "u8"
                        | "u16"
                        | "u32"
                        | "u128"
                        | "f32"
                        | "f64"
                        | "char"
                        | "str"
                ) && !RESERVED.contains(&s.as_str()) =>
            {
                // A named type (ADR-0026): `Point`, `geo::Point`, `Option<T>`.
                let mut path = vec![s];
                self.bump();
                while self.is_p("::") && matches!(self.peek_at(1), Tok::Ident(_)) {
                    self.bump();
                    if let Tok::Ident(seg) = self.bump().tok {
                        path.push(seg);
                    }
                }
                let mut args = Vec::new();
                if self.eat_p("<") {
                    while !self.is_p(">") {
                        args.push(self.parse_type());
                        if !self.eat_p(",") {
                            break;
                        }
                    }
                    let _ = self.expect_p(">");
                }
                Type {
                    kind: TypeKind::Named { path, args },
                    span: lo.to(self.prev_span()),
                }
            }
            Tok::Ident(s) => {
                self.bump();
                let kind = match s.as_str() {
                    "bool" => TypeKind::Bool,
                    "f64" => TypeKind::F64,
                    "char" => TypeKind::Char,
                    "str" => TypeKind::Str,
                    n if IntTy::from_name(n).is_some() => {
                        TypeKind::Int(IntTy::from_name(n).unwrap())
                    }
                    _ => {
                        let fix = match s.as_str() {
                            // ADR-0048, open question 1.
                            "i128" => Some("i64"),
                            "u128" => Some("u64"),
                            // ADR-0061 §1, open question 3.
                            "f32" => Some("f64"),
                            _ => None,
                        };
                        let mut d = Diag::new(
                            "E0402",
                            lo,
                            format!("type `{s}` is not supported in milestone 1"),
                        );
                        d = match fix {
                            Some(f) => d.fix(format!("use `{f}`"), Some(f.to_string())),
                            None => d.fix("types: the integers i8..i64, isize, u8..u64, usize; f64, bool, char, (), [T; N], &[T], &mut [T], &str, String, Vec<T>, Box<T>, Option<T>, Result<T, E>, structs and enums", None),
                        };
                        self.diags.push(d);
                        if self.is_p("<") {
                            self.skip_angle();
                        }
                        TypeKind::Error
                    }
                };
                Type {
                    kind,
                    span: lo.to(self.prev_span()),
                }
            }
            _ => {
                self.err_expected("type");
                Type {
                    kind: TypeKind::Error,
                    span: lo,
                }
            }
        }
    }

    // ---------- blocks and statements ----------

    fn parse_block(&mut self) -> PResult<Block> {
        let lo = self.expect_p("{")?;
        self.parse_block_rest(lo)
    }

    /// A block after its `{` (at `lo`).
    fn parse_block_rest(&mut self, lo: Span) -> PResult<Block> {
        let mut stmts = Vec::new();
        let mut tail: Option<Box<Expr>> = None;
        let mut had_err = false;
        while !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            if let Some(t) = tail.take() {
                // A block-like expression followed by more statements is a statement.
                stmts.push(Stmt::Expr(*t));
            }
            let start = self.pos;
            match self.parse_stmt() {
                Ok(StmtOrTail::Stmt(s)) => stmts.push(*s),
                Ok(StmtOrTail::Tail(e)) => tail = Some(Box::new(e)),
                Err(_) => {
                    had_err = true;
                    self.recover_stmt();
                }
            }
            if self.pos == start {
                self.bump();
            }
        }
        let hi = self.expect_p("}")?;
        if had_err && tail.is_none() {
            // The block's value is unknown after a syntax error; avoid a cascade.
            tail = Some(Box::new(Expr {
                kind: ExprKind::Error,
                span: hi,
            }));
        }
        Ok(Block {
            stmts,
            tail,
            span: lo.to(hi),
        })
    }

    /// `by (bit_vector)` after `assert(..)` (ADR-0048 §4). Another prover
    /// name, or Verus's `by { .. }`, is E0516; the assertion stays a plain
    /// one (the fix drops an unknown `by (..)`).
    fn parse_by(&mut self, close: Span) -> Option<Prover> {
        if !self.is_kw("by") {
            return None;
        }
        let by = self.bump().span;
        if self.is_p("{") {
            self.skip_group();
            self.diags.push(
                Diag::new(
                    "E0516",
                    by.to(self.prev_span()),
                    "`assert(..) by { .. }` is not available",
                )
                .fix(
                    "prove the steps in a `proof { .. }` block before the `assert`, or write `assert(e) by (bit_vector);`",
                    None,
                ),
            );
            return None;
        }
        if !self.is_p("(") {
            self.err_expected("`(bit_vector)`");
            return None;
        }
        let name = match self.peek_at(1) {
            Tok::Ident(n) if matches!(self.peek_at(2), Tok::P(")")) => Some(n.clone()),
            _ => None,
        };
        self.skip_group();
        let after = Span {
            file: close.file,
            lo: close.hi,
            hi: self.prev_span().hi,
        };
        match name.as_deref().and_then(Prover::from_name) {
            Some(p) => Some(p),
            None => {
                let shown = name.unwrap_or_else(|| "..".to_string());
                self.diags.push(
                    Diag::new(
                        "E0516",
                        after,
                        format!("unknown prover `{shown}` in `assert(..) by (..)`"),
                    )
                    .fix(
                        "the one prover is `bit_vector` (ADR-0048 §4); any other assertion is proved by the gate itself: drop `by (..)`",
                        Some(String::new()),
                    ),
                );
                None
            }
        }
    }

    /// `assume(p(..));` (ADR-0029 §1), at `assume`.
    fn parse_assume(&mut self, lo: Span, rationale: Option<Attr>) -> PResult<StmtOrTail> {
        self.bump();
        self.bump();
        let cond = self.parse_expr()?;
        self.expect_p(")")?;
        let hi = self.expect_p(";")?;
        Ok(stmt(Stmt::Assume {
            cond,
            rationale,
            span: lo.to(hi),
        }))
    }

    fn parse_stmt(&mut self) -> PResult<StmtOrTail> {
        let lo = self.span();
        // Attributes before a statement: only `#[rationale(..)]` before
        // `assume` (ADR-0029 §1); anything else is E1002 and is dropped.
        // `#[trigger]` starts an expression (a quantifier's term).
        if self.is_p("#")
            && matches!(self.peek_at(1), Tok::P("["))
            && !matches!(self.peek_at(2), Tok::Ident(n) if n == "trigger")
        {
            let attrs = self.attrs();
            let before_assume = self.is_kw("assume") && matches!(self.peek_at(1), Tok::P("("));
            let mut rationale = None;
            for a in attrs {
                if a.name.name == "rationale" && before_assume && rationale.is_none() {
                    rationale = Some(a);
                } else {
                    self.diags.push(
                        Diag::new(
                            "E1002",
                            a.span,
                            format!(
                                "`#[{}]` is not allowed here: before a statement, only \
                                 `#[rationale(..)]` before `assume(..)`",
                                a.name.name
                            ),
                        )
                        .fix("remove the attribute", Some(String::new())),
                    );
                }
            }
            if before_assume {
                return self.parse_assume(lo, rationale);
            }
        }
        if let Tok::Ident(s) = self.peek().clone() {
            match s.as_str() {
                "assume" if matches!(self.peek_at(1), Tok::P("(")) => {
                    return self.parse_assume(lo, None);
                }
                // Verus's `admit()` (ADR-0029 §7).
                "admit" if matches!(self.peek_at(1), Tok::P("(")) => {
                    self.bump();
                    self.bump();
                    let close = self.expect_p(")")?;
                    let hi = if self.is_p(";") {
                        self.expect_p(";")?
                    } else {
                        close
                    };
                    self.diags.push(
                        Diag::new("E0217", lo.to(hi), "Verus's `admit()` is not used").fix(
                            "state what you take as given: `assume(p(..));` with a \
                                 `#[rationale(kind = .., \"why\")]` before it, or prove it",
                            None,
                        ),
                    );
                    return Ok(stmt(Stmt::Expr(Expr {
                        kind: ExprKind::Block(Block {
                            stmts: Vec::new(),
                            tail: None,
                            span: lo.to(hi),
                        }),
                        span: lo.to(hi),
                    })));
                }

                "let" => return self.parse_let().map(stmt),
                "while" => return self.parse_while().map(stmt),
                "assert" if matches!(self.peek_at(1), Tok::P("(")) => {
                    self.bump();
                    self.bump();
                    let cond = self.parse_expr()?;
                    let close = self.expect_p(")")?;
                    let block = self.is_kw("by") && matches!(self.peek_at(1), Tok::P("{"));
                    let by = self.parse_by(close);
                    // Verus's `by { .. }` ends without `;` (E0516 above).
                    let hi = if block && !self.is_p(";") {
                        self.prev_span()
                    } else {
                        self.expect_p(";")?
                    };
                    return Ok(stmt(Stmt::Assert {
                        cond,
                        by,
                        span: lo.to(hi),
                    }));
                }
                "for" => return self.nested(|p| p.parse_for(None)).map(stmt),
                // `proof { .. }` (ADR-0062 §1): a statement, never a value. A
                // `;` after it is read and dropped (the normal form has none;
                // the E0258 fix wraps a call statement in a block).
                "proof" if matches!(self.peek_at(1), Tok::P("{")) => {
                    self.bump();
                    let body = self.nested(Self::parse_block)?;
                    let span = lo.to(body.span);
                    self.eat_p(";");
                    return Ok(stmt(Stmt::Proof { body, span }));
                }
                _ => {}
            }
        }
        // `'outer: while ..` / `'outer: loop ..` (ADR-0049 §1).
        if let Tok::Label(name) = self.peek().clone()
            && matches!(self.peek_at(1), Tok::P(":"))
            && matches!(self.peek_at(2), Tok::Ident(k) if k == "while" || k == "for")
        {
            let span = self.bump().span;
            self.bump();
            let label = Ident { name, span };
            if self.is_kw("for") {
                return self.nested(|p| p.parse_for(Some(label))).map(stmt);
            }
            return self.nested(|p| p.parse_while_inner(Some(label))).map(stmt);
        }
        // A block-like expression statement ends at its `}` when what follows
        // would otherwise read as an operand (Rust): `if c { return; } *x =
        // 1;` is two statements. A binary operator or a method call after
        // it keeps the expression going (`match a { .. } == 3`).
        let labeled_loop = matches!(self.peek(), Tok::Label(_))
            && matches!(self.peek_at(1), Tok::P(":"))
            && matches!(self.peek_at(2), Tok::Ident(k) if k == "loop");
        if self.is_kw("if") || self.is_kw("match") || self.is_kw("loop") || labeled_loop {
            let (pos, nd) = (self.pos, self.diags.items.len());
            let e = if self.is_kw("if") {
                self.nested(Self::parse_if)?
            } else if self.is_kw("match") {
                self.nested(Self::parse_match)?
            } else {
                self.nested(Self::parse_loop)?
            };
            let ends = match self.peek() {
                Tok::P(p) => matches!(*p, "*" | "-" | "&" | "!" | "(" | "[" | ";" | "}" | "{"),
                Tok::Ident(k) => k != "as",
                _ => true,
            };
            if ends {
                if self.eat_p(";") {
                    return Ok(stmt(Stmt::Expr(e)));
                }
                return Ok(StmtOrTail::Tail(e));
            }
            self.pos = pos;
            self.diags.items.truncate(nd);
        }
        if let Some(s) = self.compound_assign(lo)? {
            return Ok(stmt(s));
        }
        let e = self.parse_expr()?;
        if self.eat_p("=") {
            let value = self.parse_expr()?;
            let hi = self.expect_p(";")?;
            return Ok(stmt(Stmt::Assign {
                target: e,
                value,
                span: lo.to(hi),
            }));
        }
        if self.eat_p(";") {
            return Ok(stmt(Stmt::Expr(e)));
        }
        if self.is_p("}")
            || matches!(
                e.kind,
                ExprKind::If { .. } | ExprKind::Block(_) | ExprKind::Match { .. }
            )
        {
            return Ok(StmtOrTail::Tail(e));
        }
        self.err_expected("`;`");
        Err(())
    }

    /// After `for`/`loop`/`match`, skip up to and including the body block.
    fn recover_loop_body(&mut self) {
        while !self.is_p("{") && !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            self.bump();
        }
        if self.is_p("{") {
            self.skip_group();
        }
    }

    fn parse_let(&mut self) -> PResult<Stmt> {
        let lo = self.bump().span;
        let mutable = self.eat_kw("mut");
        // Rust habit: `let Point { x, y } = p;` (the checker writes the fix).
        if matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_at(1), Tok::P("{") | Tok::P("::"))
        {
            let mut path = vec![self.ident("type name")?];
            while self.eat_p("::") {
                path.push(self.ident("type name")?);
            }
            self.expect_p("{")?;
            let mut fields = Vec::new();
            while !self.is_p("}") && !self.is_p("..") {
                fields.push(self.ident("field name")?);
                if !self.eat_p(",") {
                    break;
                }
            }
            self.eat_p("..");
            self.expect_p("}")?;
            self.expect_p("=")?;
            let init = self.parse_expr()?;
            let hi = self.expect_p(";")?;
            return Ok(Stmt::LetFields {
                path,
                fields,
                init,
                span: lo.to(hi),
            });
        }
        // Rust habit: a refutable pattern (`let Some(x) = o else { .. };`).
        if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::P("(")) {
            while !self.is_p(";") && !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
                if self.is_p("{") || self.is_p("(") || self.is_p("[") {
                    self.skip_group();
                } else {
                    self.bump();
                }
            }
            self.diags.push(
                Diag::new(
                    "E0226",
                    lo.to(self.prev_span()),
                    "a pattern `let` is not allowed",
                )
                .fix("`match` the value, one arm per variant", None),
            );
            self.eat_p(";");
            return Err(());
        }
        let name = self.ident("variable name")?;
        // A missing type is reported by the checker, which can infer it for the fix.
        let ty_missing = !self.is_p(":");
        let ty = if self.eat_p(":") {
            self.parse_type()
        } else {
            Type {
                kind: TypeKind::Error,
                span: name.span,
            }
        };
        self.expect_p("=")?;
        let init = self.parse_expr()?;
        if self.is_kw("else") {
            let sp = self.bump().span;
            self.skip_group();
            self.diags.push(
                Diag::new(
                    "E0226",
                    sp.to(self.prev_span()),
                    "`let .. else` is not allowed",
                )
                .fix("`match` the value, one arm per variant", None),
            );
        }
        let hi = self.expect_p(";")?;
        Ok(Stmt::Let {
            mutable,
            name,
            ty,
            ty_missing,
            init,
            span: lo.to(hi),
        })
    }

    fn parse_while(&mut self) -> PResult<Stmt> {
        self.nested(|p| p.parse_while_inner(None))
    }

    /// `for i in lo..hi [invariant ..,] { .. }` / `lo..=hi` (ADR-0049 §2).
    /// An iterator (`for x in v.iter()`, `for x in &v`) is E0252.
    fn parse_for(&mut self, label: Option<Ident>) -> PResult<Stmt> {
        let lo_span = label.as_ref().map_or(self.span(), |l| l.span);
        self.bump();
        let var = self.ident("loop variable")?;
        if !self.eat_kw("in") {
            self.err_expected("`in`");
            return Err(());
        }
        let start = self.span();
        let lo = self.range_bound()?;
        let inclusive = if self.eat_p("..=") {
            true
        } else if self.eat_p("..") {
            false
        } else {
            self.diags.push(
                Diag::new(
                    "E0252",
                    start.to(lo.span),
                    "`for` runs over a range of integers only",
                )
                .fix(
                    "iterate over the indices: `for i in 0..v.len()` and read `v[i]`",
                    None,
                ),
            );
            self.recover_loop_body();
            return Err(());
        };
        let hi = self.range_bound()?;
        let mut invariants = Vec::new();
        self.invariant_lists(&mut invariants, false)?;
        if self.is_kw("decreases") {
            let sp = self.bump().span;
            self.diags.push(
                Diag::new("E0253", sp, "a `for` loop's measure is automatic").fix(
                    "remove the `decreases` clause: the range bounds the loop",
                    None,
                ),
            );
            let _ = self.parse_expr();
            self.eat_p(",");
        }
        let mut measure = None;
        let body = match self.body_clauses(lo_span, &mut invariants, &mut measure)? {
            Some(open) => self.parse_block_rest(open)?,
            None => self.parse_block()?,
        };
        if let Some(m) = measure {
            self.diags.push(
                Diag::new("E0253", m.span, "a `for` loop's measure is automatic").fix(
                    "remove the `decreases` clause: the range bounds the loop",
                    None,
                ),
            );
        }
        let span = lo_span.to(body.span);
        Ok(Stmt::For {
            label,
            var,
            lo,
            hi,
            inclusive,
            invariants,
            body,
            span,
        })
    }

    /// `['l:] loop [invariant ..,] [decreases ..,] { .. }` (ADR-0049 §1).
    fn parse_loop(&mut self) -> PResult<Expr> {
        let mut label = None;
        let lo = self.span();
        if let Tok::Label(name) = self.peek().clone() {
            let span = self.bump().span;
            self.expect_p(":")?;
            label = Some(Ident { name, span });
        }
        self.bump();
        let mut invariants = Vec::new();
        let mut decreases = None;
        self.invariant_lists(&mut invariants, false)?;
        if self.eat_kw("decreases") {
            decreases = Some(self.parse_expr()?);
            self.eat_p(",");
        }
        let body = match self.body_clauses(lo, &mut invariants, &mut decreases)? {
            Some(open) => self.parse_block_rest(open)?,
            None => self.parse_block()?,
        };
        let span = lo.to(body.span);
        Ok(Expr {
            kind: ExprKind::Loop {
                label,
                invariants,
                decreases: decreases.map(Box::new),
                body,
            },
            span,
        })
    }

    fn parse_while_inner(&mut self, label: Option<Ident>) -> PResult<Stmt> {
        let lo = self.bump().span;
        if self.is_kw("let") {
            self.diags.push(
                Diag::new("E0226", lo.to(self.span()), "`while let` is not allowed").fix(
                    "loop with `while` on a condition and `match` the value inside",
                    None,
                ),
            );
            self.recover_loop_body();
            return Err(());
        }
        let cond = self.cond_expr()?;
        let mut invariants = Vec::new();
        let mut decreases = None;
        self.invariant_lists(&mut invariants, false)?;
        if self.eat_kw("decreases") {
            decreases = Some(self.parse_expr()?);
            self.eat_p(",");
        }
        let body = match self.body_clauses(lo, &mut invariants, &mut decreases)? {
            Some(open) => self.parse_block_rest(open)?,
            None => self.parse_block()?,
        };
        let span = lo.to(body.span);
        Ok(Stmt::While {
            label,
            cond,
            invariants,
            decreases,
            body,
            span,
        })
    }

    // ---------- expressions ----------

    /// An expression, or a range `lo..hi` of two. A range is written
    /// wherever an expression is, so that the checker names the places it
    /// has a meaning in (E0435) instead of the parser stopping at `..`.
    fn parse_expr(&mut self) -> PResult<Expr> {
        let lo = self.parse_no_range()?;
        let inclusive = self.is_p("..=");
        if !inclusive && !self.is_p("..") {
            return Ok(lo);
        }
        self.bump();
        let hi = self.parse_no_range()?;
        let span = lo.span.to(hi.span);
        // `lo..=hi` is a `for` loop's (ADR-0049 §2), which reads its range
        // itself. Anywhere else it is reported here, once, and the range is
        // kept so that what holds it is checked as with `lo..hi`.
        if inclusive {
            self.diags.push(
                Diag::new(
                    "E0438",
                    span,
                    "an inclusive range `lo..=hi` is only the range of a `for` loop",
                )
                .fix(
                    "where a range is taken (`copy_within`, `&s[lo..hi]`) write the end excluded, `lo..hi + 1`; to go over the values write `for i in lo..=hi { .. }`",
                    None,
                ),
            );
        }
        Ok(Expr {
            kind: ExprKind::Range {
                lo: Box::new(lo),
                hi: Box::new(hi),
                inclusive,
            },
            span,
        })
    }

    fn parse_no_range(&mut self) -> PResult<Expr> {
        // `return e` binds loosest, as in Rust (ADR-0049 §1).
        if self.is_kw("return") {
            let lo = self.bump().span;
            let ends = matches!(
                self.peek(),
                Tok::P(";") | Tok::P("}") | Tok::P(")") | Tok::P(",") | Tok::P("]") | Tok::Eof
            );
            if ends {
                return Ok(Expr {
                    kind: ExprKind::Return(None),
                    span: lo,
                });
            }
            let v = self.nested(Self::parse_expr)?;
            let span = lo.to(v.span);
            return Ok(Expr {
                kind: ExprKind::Return(Some(Box::new(v))),
                span,
            });
        }
        // `break ['l] [e]` and `continue ['l]` bind like `return`.
        if self.is_kw("break") || self.is_kw("continue") {
            let brk = self.is_kw("break");
            let lo = self.bump().span;
            let mut span = lo;
            let label = match self.peek().clone() {
                Tok::Label(name) => {
                    let sp = self.bump().span;
                    span = lo.to(sp);
                    Some(Ident { name, span: sp })
                }
                _ => None,
            };
            if !brk {
                return Ok(Expr {
                    kind: ExprKind::Continue { label },
                    span,
                });
            }
            let ends = matches!(
                self.peek(),
                Tok::P(";") | Tok::P("}") | Tok::P(")") | Tok::P(",") | Tok::P("]") | Tok::Eof
            );
            let value = if ends {
                None
            } else {
                let v = self.nested(Self::parse_expr)?;
                span = lo.to(v.span);
                Some(Box::new(v))
            };
            return Ok(Expr {
                kind: ExprKind::Break { label, value },
                span,
            });
        }
        let lhs = self.parse_or()?;
        if self.eat_p("==>") {
            let rhs = self.nested(Self::parse_expr)?;
            let span = lhs.span.to(rhs.span);
            return Ok(Expr {
                kind: ExprKind::Binary(BinOp::Implies, Box::new(lhs), Box::new(rhs)),
                span,
            });
        }
        Ok(lhs)
    }

    fn parse_or(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_or_inner)
    }

    fn parse_or_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_and()?;
        while self.eat_p("||") {
            self.link()?;
            let rhs = self.parse_and()?;
            lhs = bin(BinOp::Or, lhs, rhs);
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_and_inner)
    }

    fn parse_and_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_cmp()?;
        while self.eat_p("&&") {
            self.link()?;
            let rhs = self.parse_cmp()?;
            lhs = bin(BinOp::And, lhs, rhs);
        }
        Ok(lhs)
    }

    fn cmp_op(&self) -> Option<BinOp> {
        Some(match self.peek() {
            Tok::P("==") => BinOp::Eq,
            Tok::P("!=") => BinOp::Ne,
            Tok::P("<") => BinOp::Lt,
            Tok::P("<=") => BinOp::Le,
            Tok::P(">") => BinOp::Gt,
            Tok::P(">=") => BinOp::Ge,
            _ => return None,
        })
    }

    fn parse_cmp(&mut self) -> PResult<Expr> {
        let lhs = self.parse_bitor()?;
        let Some(op) = self.cmp_op() else {
            return Ok(lhs);
        };
        self.bump();
        let rhs = self.parse_bitor()?;
        let e = bin(op, lhs, rhs);
        if self.cmp_op().is_some() {
            let sp = self.span();
            self.diags.push(
                Diag::new("E0211", sp, "comparison operators cannot be chained")
                    .fix("split into two comparisons joined by `&&`", None),
            );
            self.bump();
            let _ = self.parse_bitor()?;
        }
        Ok(e)
    }

    // Bit operations bind tighter than comparisons and looser than `+`, as
    // in Rust (ADR-0048 §2): `|` < `^` < `&` < `<<`/`>>` < `+`.

    fn parse_bitor(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_bitor_inner)
    }

    fn parse_bitor_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_bitxor()?;
        while self.eat_p("|") {
            self.link()?;
            let rhs = self.parse_bitxor()?;
            lhs = bin(BinOp::BitOr, lhs, rhs);
        }
        Ok(lhs)
    }

    fn parse_bitxor(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_bitxor_inner)
    }

    fn parse_bitxor_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_bitand()?;
        while self.eat_p("^") {
            self.link()?;
            let rhs = self.parse_bitand()?;
            lhs = bin(BinOp::BitXor, lhs, rhs);
        }
        Ok(lhs)
    }

    fn parse_bitand(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_bitand_inner)
    }

    fn parse_bitand_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_shift()?;
        while self.eat_p("&") {
            self.link()?;
            let rhs = self.parse_shift()?;
            lhs = bin(BinOp::BitAnd, lhs, rhs);
        }
        Ok(lhs)
    }

    /// A compound assignment operator here (`+=`, `<<=`, ..): its operator
    /// and how many tokens it spans. The lexer has no such tokens: `+=` is
    /// `+` and `=` adjacent, `<<=` is `<` and `<=`, `>>=` is `>` and `>=`.
    fn compound_op(&self) -> Option<BinOp> {
        let a = &self.toks[self.pos];
        let b = &self.toks[(self.pos + 1).min(self.toks.len() - 1)];
        if a.span.hi != b.span.lo {
            return None;
        }
        match (&a.tok, &b.tok) {
            (Tok::P("<"), Tok::P("<=")) => Some(BinOp::Shl),
            (Tok::P(">"), Tok::P(">=")) => Some(BinOp::Shr),
            (Tok::P(o), Tok::P("=")) => Some(match *o {
                "+" => BinOp::Add,
                "-" => BinOp::Sub,
                "*" => BinOp::Mul,
                "/" => BinOp::Div,
                "%" => BinOp::Rem,
                "^" => BinOp::BitXor,
                "|" => BinOp::BitOr,
                "&" => BinOp::BitAnd,
                _ => return None,
            }),
            _ => None,
        }
    }

    /// `t op= e;`: read as `t = t op e;`, an input alias
    /// (ADR-0095, "the meaning of an input alias"; W0914). The place is
    /// read twice in that form, so it must not call anything (Rust reads
    /// it once): a variable, a field, a dereference, or an index by an
    /// expression without calls. Any other is E0103 with the advice. At
    /// anything else it reads nothing and gives `None`.
    fn compound_assign(&mut self, lo: Span) -> PResult<Option<Stmt>> {
        // A token scan first: reading the statement twice would cost twice
        // per nesting level (blocks inside expressions).
        if !self.compound_ahead() {
            return Ok(None);
        }
        let (pos, nd, na) = (self.pos, self.diags.items.len(), self.diags.aliases.len());
        let target = self.parse_unary();
        let op = match (&target, self.compound_op()) {
            (Ok(_), Some(op)) => op,
            _ => {
                self.pos = pos;
                self.diags.items.truncate(nd);
                self.diags.aliases.truncate(na);
                return Ok(None);
            }
        };
        let target = target?;
        let op_lo = self.span();
        self.bump();
        self.bump();
        let value = self.parse_expr()?;
        let end = self.prev_span();
        let hi = self.expect_p(";")?;
        let sym = op.symbol();
        if !plain_place(&target) {
            self.diags.push(
                Diag::new(
                    "E0103",
                    op_lo.to(self.prev_span()),
                    format!("compound assignment `{sym}=` to a place that calls a function"),
                )
                .fix(
                    "compute the index into a local first, then write `t = t op e;`",
                    None,
                ),
            );
            return Err(());
        }
        let text = self.text;
        let slice = |e: &Expr| {
            text.get(e.span.lo as usize..e.span.hi as usize)
                .unwrap_or_default()
        };
        let t = slice(&target);
        let v = slice(&value);
        let bin = Expr {
            kind: ExprKind::Binary(op, Box::new(target.clone()), Box::new(value)),
            span: target.span.to(end),
        };
        let ExprKind::Binary(_, _, value) = &bin.kind else {
            unreachable!()
        };
        let v = if crate::fmt::prec(value) <= crate::fmt::prec(&bin) {
            format!("({v})")
        } else {
            v.to_string()
        };
        self.diags.aliases.push(
            Diag::new(
                "W0914",
                Span {
                    file: lo.file,
                    lo: target.span.lo,
                    hi: value.span.hi,
                },
                format!("compound assignment `{sym}=`: the canonical form is `{t} = {t} {sym} ..`"),
            )
            .fix(
                "write the assignment out",
                Some(format!("{t} = {t} {sym} {v}")),
            ),
        );
        Ok(Some(Stmt::Assign {
            target,
            value: bin,
            span: lo.to(hi),
        }))
    }

    /// Whether a compound assignment operator comes before the end of the
    /// statement (`;`, or a `{`, `}` or `=` outside brackets).
    fn compound_ahead(&mut self) -> bool {
        let start = self.pos;
        let mut depth = 0usize;
        let mut found = false;
        while self.pos < self.toks.len() - 1 {
            match self.peek() {
                Tok::P("(" | "[") => depth += 1,
                Tok::P(")" | "]") if depth == 0 => break,
                Tok::P(")" | "]") => depth -= 1,
                Tok::P(";" | "{" | "}" | "=") if depth == 0 => break,
                Tok::Eof => break,
                _ if depth == 0 && self.compound_op().is_some() => {
                    found = true;
                    break;
                }
                _ => {}
            }
            self.pos += 1;
        }
        self.pos = start;
        found
    }

    /// `<<` or `>>` here: two adjacent `<` or `>` tokens. The lexer leaves
    /// them apart so `Vec<Vec<i64>>` closes two type argument lists (rustc's
    /// parser splits such tokens instead).
    fn shift_op(&self) -> Option<BinOp> {
        let a = &self.toks[self.pos];
        let b = &self.toks[(self.pos + 1).min(self.toks.len() - 1)];
        if a.span.hi != b.span.lo {
            return None;
        }
        match (&a.tok, &b.tok) {
            (Tok::P("<"), Tok::P("<")) => Some(BinOp::Shl),
            (Tok::P(">"), Tok::P(">")) => Some(BinOp::Shr),
            _ => None,
        }
    }

    fn parse_shift(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_shift_inner)
    }

    fn parse_shift_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_add()?;
        while let Some(op) = self.shift_op() {
            self.bump();
            self.bump();
            self.link()?;
            let rhs = self.parse_add()?;
            lhs = bin(op, lhs, rhs);
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_add_inner)
    }

    fn parse_add_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = if self.is_p("+") {
                BinOp::Add
            } else if self.is_p("-") {
                BinOp::Sub
            } else {
                break;
            };
            self.bump();
            self.link()?;
            let rhs = self.parse_mul()?;
            lhs = bin(op, lhs, rhs);
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_mul_inner)
    }

    fn parse_mul_inner(&mut self) -> PResult<Expr> {
        let mut lhs = self.parse_cast()?;
        loop {
            let op = if self.is_p("*") {
                BinOp::Mul
            } else if self.is_p("/") {
                BinOp::Div
            } else if self.is_p("%") {
                BinOp::Rem
            } else {
                break;
            };
            self.bump();
            self.link()?;
            let rhs = self.parse_cast()?;
            lhs = bin(op, lhs, rhs);
        }
        Ok(lhs)
    }

    /// `e as T` after the prefix operators and before `*`, as in Rust
    /// (`-x as u64` is `(-x) as u64`; ADR-0095 A4).
    fn parse_cast(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_cast_inner)
    }

    fn parse_cast_inner(&mut self) -> PResult<Expr> {
        let mut e = self.parse_unary()?;
        while self.is_kw("as") {
            self.bump();
            let ty = self.parse_type();
            self.link()?;
            let span = e.span.to(ty.span);
            let target = ty.kind.int().map(IntTy::name);
            let d = Diag::new("E0205", span, "`as` converts between integer types only");
            match target {
                // An integer cast is a checked conversion (ADR-0028 §8,
                // the canonical form by ADR-0095 A4): the value is kept,
                // its range is a proof obligation. The tree is the one
                // of `T::try_from(x).unwrap()` (its input alias).
                Some(t) => {
                    let ident = |name: &str| Ident {
                        name: name.into(),
                        span,
                    };
                    e = Expr {
                        kind: ExprKind::Method {
                            recv: Box::new(Expr {
                                kind: ExprKind::Call {
                                    path: vec![ident(t), ident("try_from")],
                                    targs: Vec::new(),
                                    args: vec![e],
                                    method: None,
                                },
                                span,
                            }),
                            name: ident("unwrap"),
                            args: Vec::new(),
                        },
                        span,
                    };
                }
                // An integer to `f64` (ADR-0061 §4): `f64::from(x)`, exact
                // or with an exactness obligation.
                None if ty.kind == TypeKind::F64 => {
                    let x = self
                        .text
                        .get(e.span.lo as usize..e.span.hi as usize)
                        .unwrap_or_default()
                        .to_string();
                    let r = format!("f64::from({})", unparen(&x));
                    self.diags.push(d.fix(
                        "an integer converts to `f64` with `f64::from(x)` (ADR-0061)",
                        Some(r),
                    ));
                    let ident = |name: &str| Ident {
                        name: name.into(),
                        span,
                    };
                    e = Expr {
                        kind: ExprKind::Call {
                            path: vec![ident("f64"), ident("from")],
                            targs: Vec::new(),
                            args: vec![e],
                            method: None,
                        },
                        span,
                    };
                }
                None => {
                    self.diags.push(d.fix(
                        "integer types convert with `x as T`, integers to `f64` with `f64::from(x)`; `f64` does not convert to integers",
                        None,
                    ));
                    e = Expr {
                        kind: ExprKind::Error,
                        span,
                    };
                }
            }
        }
        Ok(e)
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        self.nested(Self::parse_unary_inner)
    }

    fn parse_unary_inner(&mut self) -> PResult<Expr> {
        let lo = self.span();
        if self.eat_p("-") {
            let e = self.parse_unary()?;
            let span = lo.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Unary(UnOp::Neg, Box::new(e)),
                span,
            });
        }
        if self.eat_p("!") {
            let e = self.parse_unary()?;
            let span = lo.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Unary(UnOp::Not, Box::new(e)),
                span,
            });
        }
        if self.eat_p("*") {
            let e = self.parse_unary()?;
            let span = lo.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Deref(Box::new(e)),
                span,
            });
        }
        if self.eat_p("&") {
            let mutable = self.eat_kw("mut");
            let e = self.parse_unary()?;
            let span = lo.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Ref {
                    mutable,
                    expr: Box::new(e),
                },
                span,
            });
        }
        if self.is_p("#")
            && matches!(self.peek_at(1), Tok::P("["))
            && matches!(self.peek_at(2), Tok::Ident(s) if s == "trigger")
        {
            self.bump();
            self.bump();
            self.bump();
            self.expect_p("]")?;
            let e = self.parse_unary()?;
            let span = lo.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Trigger(Box::new(e)),
                span,
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> PResult<Expr> {
        self.chain(Self::parse_postfix_inner)
    }

    fn parse_postfix_inner(&mut self) -> PResult<Expr> {
        let mut e = self.parse_primary()?;
        loop {
            if self.is_p(".") || self.is_p("[") || self.is_kw("as") {
                self.link()?;
            }
            if self.is_p(".") {
                self.bump();
                // A function value's contract: `f.requires(..)`,
                // `f.ensures(..)` (ADR-0053 §1).
                let name = match self.peek().clone() {
                    Tok::Ident(k) if k == "requires" || k == "ensures" => Ident {
                        name: k,
                        span: self.bump().span,
                    },
                    _ => self.ident("field or method name")?,
                };
                // `.expect("..")`: the message is dropped; the checker
                // rejects or rewrites `expect` (E0213, E0229).
                if name.name == "expect"
                    && self.is_p("(")
                    && matches!(self.peek_at(1), Tok::Str(_))
                    && matches!(self.peek_at(2), Tok::P(")"))
                {
                    self.bump();
                    self.bump();
                    let hi = self.bump().span;
                    let span = e.span.to(hi);
                    e = Expr {
                        kind: ExprKind::Method {
                            recv: Box::new(e),
                            name,
                            args: Vec::new(),
                        },
                        span,
                    };
                    continue;
                }
                if !self.is_p("(") {
                    let span = e.span.to(name.span);
                    e = Expr {
                        kind: ExprKind::Field {
                            base: Box::new(e),
                            name,
                        },
                        span,
                    };
                    continue;
                }
                let args = self.parse_args()?;
                let span = e.span.to(self.prev_span());
                e = Expr {
                    kind: ExprKind::Method {
                        recv: Box::new(e),
                        name,
                        args,
                    },
                    span,
                };
            } else if self.is_p("[") {
                self.bump();
                // `s[a..b]` (ADR-0050 §2: `&s[a..b]` of text, as an
                // argument; the checker refuses it elsewhere).
                let index = self.parse_expr()?;
                let hi = self.expect_p("]")?;
                let span = e.span.to(hi);
                e = Expr {
                    kind: ExprKind::Index {
                        base: Box::new(e),
                        index: Box::new(index),
                    },
                    span,
                };
            } else if self.is_p("?") {
                let sp = self.bump().span;
                let span = e.span.to(sp);
                e = Expr {
                    kind: ExprKind::Try(Box::new(e)),
                    span,
                };
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn parse_args(&mut self) -> PResult<Vec<Expr>> {
        self.expect_p("(")?;
        let mut args = Vec::new();
        while !self.is_p(")") {
            // `lo..hi` (ADR-0083: `copy_within`'s source; the checker
            // refuses it in any other argument, E0435).
            args.push(self.parse_expr()?);
            if !self.eat_p(",") {
                break;
            }
        }
        self.expect_p(")")?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        let lo = self.span();
        match self.peek().clone() {
            Tok::Int(v, r) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Int(v, r),
                    span: lo,
                })
            }
            Tok::Float(v) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Float(v),
                    span: lo,
                })
            }
            Tok::Byte(v) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::ByteLit(v),
                    span: lo,
                })
            }
            Tok::Bytes(v) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::ByteStr(v),
                    span: lo,
                })
            }
            // A `&str` (ADR-0050 §1).
            Tok::Str(s) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::StrLit(s),
                    span: lo,
                })
            }
            Tok::Char(c) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::CharLit(c),
                    span: lo,
                })
            }
            Tok::P("(") => {
                self.bump();
                if self.eat_p(")") {
                    return Ok(Expr {
                        kind: ExprKind::Unit,
                        span: lo.to(self.prev_span()),
                    });
                }
                let e = self.parse_expr()?;
                if self.is_p(",") {
                    self.diags.push(
                        Diag::new("E0233", self.span(), "tuples are not allowed")
                            .fix("use a struct with named fields", None),
                    );
                    // Skip to the closing `)`: the tuple stands for an error value.
                    while !self.is_p(")") && !matches!(self.peek(), Tok::Eof) {
                        if self.is_p("(") || self.is_p("[") || self.is_p("{") {
                            self.skip_group();
                        } else {
                            self.bump();
                        }
                    }
                    let hi = self.expect_p(")")?;
                    return Ok(Expr {
                        kind: ExprKind::Error,
                        span: lo.to(hi),
                    });
                }
                let hi = self.expect_p(")")?;
                Ok(Expr {
                    kind: e.kind,
                    span: lo.to(hi),
                })
            }
            Tok::P("[") => {
                self.bump();
                if self.eat_p("]") {
                    return Ok(Expr {
                        kind: ExprKind::Array(Vec::new()),
                        span: lo.to(self.prev_span()),
                    });
                }
                let first = self.parse_expr()?;
                if self.eat_p(";") {
                    let (count, count_span) = match self.peek().clone() {
                        Tok::Int(v, _) => (v, self.bump().span),
                        // A `const`'s name (ADR-0052 §4).
                        Tok::Ident(_) => {
                            let at = self.span();
                            self.length_name(at);
                            let sp = at.to(self.prev_span());
                            if let Some(last) = self.lens.last_mut() {
                                last.0 = sp;
                            }
                            (0, sp)
                        }
                        _ => {
                            self.err_expected("array length literal");
                            return Err(());
                        }
                    };
                    let hi = self.expect_p("]")?;
                    return Ok(Expr {
                        kind: ExprKind::Repeat {
                            value: Box::new(first),
                            count,
                            count_span,
                        },
                        span: lo.to(hi),
                    });
                }
                let mut items = vec![first];
                while self.eat_p(",") {
                    if self.is_p("]") {
                        break;
                    }
                    items.push(self.parse_expr()?);
                }
                let hi = self.expect_p("]")?;
                Ok(Expr {
                    kind: ExprKind::Array(items),
                    span: lo.to(hi),
                })
            }
            Tok::P("{") => {
                let b = self.parse_block()?;
                let span = b.span;
                Ok(Expr {
                    kind: ExprKind::Block(b),
                    span,
                })
            }
            Tok::P("|") | Tok::P("||") => self.parse_closure(false, lo),
            Tok::Ident(k)
                if k == "move" && matches!(self.peek_at(1), Tok::P("|") | Tok::P("||")) =>
            {
                self.bump();
                self.parse_closure(true, lo)
            }
            Tok::Label(_)
                if matches!(self.peek_at(1), Tok::P(":"))
                    && matches!(self.peek_at(2), Tok::Ident(k) if k == "loop") =>
            {
                self.parse_loop()
            }
            Tok::Ident(s) => match s.as_str() {
                "true" | "false" => {
                    self.bump();
                    Ok(Expr {
                        kind: ExprKind::Bool(s == "true"),
                        span: lo,
                    })
                }
                "if" => self.parse_if(),
                "loop" => self.parse_loop(),
                "old" if matches!(self.peek_at(1), Tok::P("(")) => {
                    self.bump();
                    self.bump();
                    let e = self.parse_expr()?;
                    let hi = self.expect_p(")")?;
                    Ok(Expr {
                        kind: ExprKind::Old(Box::new(e)),
                        span: lo.to(hi),
                    })
                }
                "forall" => self.parse_quant(Quantifier::Forall),
                "exists" => self.parse_quant(Quantifier::Exists),
                "match" => self.parse_match(),
                // Rust's `unsafe { .. }` (ADR-0029 §7): read as a block.
                "unsafe" if matches!(self.peek_at(1), Tok::P("{")) => {
                    self.diags.push(unsafe_habit(self.span()));
                    self.bump();
                    let body = self.nested(Self::parse_block)?;
                    let span = body.span;
                    Ok(Expr {
                        kind: ExprKind::Block(body),
                        span,
                    })
                }
                // `self::f` is a Rust path (E0242), not the receiver.
                "self" if matches!(self.peek_at(1), Tok::P("::")) => self.parse_path_expr(),
                "self" => {
                    let span = self.bump().span;
                    Ok(Expr {
                        kind: ExprKind::Var(Ident {
                            name: "self".into(),
                            span,
                        }),
                        span,
                    })
                }
                _ => self.parse_path_expr(),
            },
            _ => {
                self.err_expected("expression");
                Err(())
            }
        }
    }

    /// An `if`/`while` condition or `match` scrutinee: `T {` opens the body.
    fn cond_expr(&mut self) -> PResult<Expr> {
        let outer = std::mem::replace(&mut self.no_struct, true);
        let r = self.parse_expr();
        self.no_struct = outer;
        r
    }

    /// A bound of a `for` range: the `..` after it belongs to the loop.
    fn range_bound(&mut self) -> PResult<Expr> {
        let outer = std::mem::replace(&mut self.no_struct, true);
        let r = self.parse_no_range();
        self.no_struct = outer;
        r
    }

    fn parse_if(&mut self) -> PResult<Expr> {
        let lo = self.bump().span;
        if self.is_kw("let") {
            return self.parse_if_let(lo);
        }
        let cond = self.cond_expr()?;
        let then = self.parse_block()?;
        let mut hi = then.span;
        let els = if self.eat_kw("else") {
            let e = if self.is_kw("if") {
                self.nested(Self::parse_if)?
            } else {
                let b = self.parse_block()?;
                let span = b.span;
                Expr {
                    kind: ExprKind::Block(b),
                    span,
                }
            };
            hi = e.span;
            Some(Box::new(e))
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then,
                els,
            },
            span: lo.to(hi),
        })
    }

    /// Rust habit: `if let P = e { a } else { b }`, read as the `match` it
    /// stands for (`P => a`, the rest `=> b`); the checker reports E0225 with
    /// that `match` as the fix.
    fn parse_if_let(&mut self, lo: Span) -> PResult<Expr> {
        self.bump(); // `let`
        let pat = self.parse_pat()?;
        self.expect_p("=")?;
        let scrut = self.cond_expr()?;
        let then = self.parse_block()?;
        let then_span = then.span;
        let els = if self.eat_kw("else") {
            if self.is_kw("if") {
                self.nested(Self::parse_if)?
            } else {
                let b = self.parse_block()?;
                let span = b.span;
                Expr {
                    kind: ExprKind::Block(b),
                    span,
                }
            }
        } else {
            Expr {
                kind: ExprKind::Unit,
                span: then_span,
            }
        };
        let else_pat = Pat {
            path: vec![Ident {
                name: "_".into(),
                span: els.span,
            }],
            binds: Vec::new(),
            parens: false,
            origin: PatOrigin::IfLetElse,
            span: els.span,
        };
        let span = lo.to(els.span);
        let arms = vec![
            Arm {
                span: pat.span.to(then_span),
                pat,
                body: Expr {
                    kind: ExprKind::Block(then),
                    span: then_span,
                },
            },
            Arm {
                span: els.span,
                pat: else_pat,
                body: els,
            },
        ];
        Ok(Expr {
            kind: ExprKind::Match {
                scrut: Box::new(scrut),
                arms,
            },
            span,
        })
    }

    /// `match e { P => e, .. }` (ADR-0026 §3).
    fn parse_match(&mut self) -> PResult<Expr> {
        let lo = self.bump().span; // `match`
        let scrut = self.cond_expr()?;
        self.expect_p("{")?;
        let mut arms = Vec::new();
        while !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            let pat = self.parse_pat()?;
            self.expect_p("=>")?;
            let body = self.parse_expr()?;
            let span = pat.span.to(body.span);
            let block = matches!(body.kind, ExprKind::Block(_));
            arms.push(Arm { pat, body, span });
            if !self.eat_p(",") && !block {
                break;
            }
        }
        let hi = self.expect_p("}")?;
        Ok(Expr {
            kind: ExprKind::Match {
                scrut: Box::new(scrut),
                arms,
            },
            span: lo.to(hi),
        })
    }

    /// A variant pattern: `T::V`, `T::V(a, _)`, `Some(x)`, `None`, or `_`
    /// (a wildcard arm, which the checker rejects with the arms it stands for).
    fn parse_pat(&mut self) -> PResult<Pat> {
        let lo = self.span();
        let literal = matches!(
            self.peek(),
            Tok::Int(..)
                | Tok::Float(_)
                | Tok::Str(_)
                | Tok::Char(_)
                | Tok::Byte(_)
                | Tok::Bytes(_)
                | Tok::P("-")
        ) || self.is_kw("true")
            || self.is_kw("false");
        if literal || self.is_p("(") || self.is_p("[") || self.is_p("&") {
            return Ok(self.rejected_pat(
                lo,
                "literal, tuple and reference patterns are not allowed",
                "`match` an enum value; compare other values with `if`",
            ));
        }
        let mut path = vec![self.ident("variant")?];
        while self.eat_p("::") {
            path.push(self.ident("variant")?);
        }
        if self.is_p("{") {
            return Ok(self.rejected_pat(
                lo,
                "struct patterns are not allowed",
                "bind the value and read its fields: `p.x`",
            ));
        }
        let mut binds = Vec::new();
        let parens = self.eat_p("(");
        if parens {
            while !self.is_p(")") {
                let nested = !matches!(self.peek(), Tok::Ident(_))
                    || matches!(self.peek_at(1), Tok::P("::") | Tok::P("(") | Tok::P("{"));
                if nested {
                    return Ok(self.rejected_pat(
                        lo,
                        "nested patterns are not allowed",
                        "bind a name and `match` it in the arm body",
                    ));
                }
                let b = self.ident("binding or `_`")?;
                binds.push((b.name != "_").then_some(b));
                if !self.eat_p(",") {
                    break;
                }
            }
            self.expect_p(")")?;
        }
        let mut pat = Pat {
            path,
            binds,
            parens,
            origin: PatOrigin::Written,
            span: lo.to(self.prev_span()),
        };
        // An or-pattern or a guard: the arm keeps its first pattern's
        // bindings, and covers the rest so no second error follows.
        let extra = if self.is_p("|") {
            Some((
                "or-patterns are not allowed",
                "one arm per variant, with the same body",
            ))
        } else if self.is_kw("if") {
            Some((
                "guards are not allowed",
                "test the condition in the arm body: `V(x) => if c { .. } else { .. }`",
            ))
        } else {
            None
        };
        if let Some((msg, fix)) = extra {
            let sp = self.span();
            self.skip_to_arrow();
            self.diags
                .push(Diag::new("E0232", sp.to(self.prev_span()), msg).fix(fix, None));
            pat.origin = PatOrigin::Rejected;
        }
        Ok(pat)
    }

    /// Skips the rest of a pattern, up to the arm's `=>`.
    fn skip_to_arrow(&mut self) {
        while !self.is_p("=>") && !self.is_p("}") && !matches!(self.peek(), Tok::Eof) {
            if self.is_p("(") || self.is_p("[") || self.is_p("{") {
                self.skip_group();
            } else {
                self.bump();
            }
        }
    }

    /// E0232 for a pattern form BMB has no place for; the arm covers the
    /// remaining variants so the `match` reports nothing else.
    fn rejected_pat(&mut self, lo: Span, msg: &str, fix: &str) -> Pat {
        self.skip_to_arrow();
        let span = lo.to(self.prev_span());
        self.diags
            .push(Diag::new("E0232", span, msg).fix(fix, None));
        Pat {
            path: vec![Ident {
                name: "_".into(),
                span,
            }],
            binds: Vec::new(),
            parens: false,
            origin: PatOrigin::Rejected,
            span,
        }
    }

    /// `forall|x: T, ..| e` and `exists|x: T, ..| e` (ADR-0079).
    fn parse_quant(&mut self, q: Quantifier) -> PResult<Expr> {
        let lo = self.bump().span;
        self.expect_p("|")?;
        let mut binders = Vec::new();
        while !self.is_p("|") {
            let name = self.ident("bound variable")?;
            self.expect_p(":")?;
            let ty = self.parse_type();
            binders.push(Param { name, ty });
            if !self.eat_p(",") {
                break;
            }
        }
        self.expect_p("|")?;
        let body = self.parse_expr()?;
        let span = lo.to(body.span);
        Ok(Expr {
            kind: ExprKind::Quant {
                q,
                binders,
                body: Box::new(body),
            },
            span,
        })
    }

    /// Rust habit: `crate::q::g`, `super::q::g`, `self::g`.
    /// A path names a unit from the root (`q::g`), so the prefix is E0242
    /// with the root path as its replacement; the path is read on as the
    /// replacement would make it (the units it names come first).
    /// `<a::T as b::Tr>::name` in an attribute argument, as one name with
    /// single spaces around `as`. Nothing is consumed past a token that
    /// does not fit.
    fn attr_impl_path(&mut self) -> Option<Ident> {
        let lo = self.bump().span; // `<`
        let plain = |me: &mut Self| -> Option<String> {
            let Tok::Ident(first) = me.peek().clone() else {
                return None;
            };
            me.bump();
            let mut name = first;
            while me.is_p("::") && matches!(me.peek_at(1), Tok::Ident(_)) {
                me.bump();
                if let Tok::Ident(seg) = me.peek().clone() {
                    me.bump();
                    name = format!("{name}::{seg}");
                }
            }
            Some(name)
        };
        let ty = plain(self)?;
        if !self.is_kw("as") {
            return None;
        }
        self.bump();
        let tr = plain(self)?;
        if !self.eat_p(">") || !self.eat_p("::") {
            return None;
        }
        let Tok::Ident(m) = self.peek().clone() else {
            return None;
        };
        let hi = self.bump().span;
        Some(Ident {
            name: format!("<{ty} as {tr}>::{m}"),
            span: lo.to(hi),
        })
    }

    fn relative_path_prefix(&mut self) -> Vec<Ident> {
        let Tok::Ident(kw) = self.peek().clone() else {
            return Vec::new();
        };
        if !matches!(kw.as_str(), "crate" | "super" | "self")
            || !matches!(self.peek_at(1), Tok::P("::"))
        {
            return Vec::new();
        }
        let at = self.bump().span;
        self.bump(); // `::`
        let unit_of = |units: &[String]| {
            if units.is_empty() {
                String::new()
            } else {
                format!("{}::", units.join("::"))
            }
        };
        let units: Vec<String> = match kw.as_str() {
            "crate" => Vec::new(),
            "super" => self.units[..self.units.len().saturating_sub(1)].to_vec(),
            _ => self.units.clone(),
        };
        let replacement = unit_of(&units);
        let shown = if replacement.is_empty() {
            "nothing".to_string()
        } else {
            format!("`{replacement}`")
        };
        self.diags.push(
            Diag::new(
                "E0242",
                at.to(self.prev_span()),
                format!("`{kw}::` is not used: a path names a unit from the root (`unit::f`)"),
            )
            .fix(format!("replace `{kw}::` with {shown}"), Some(replacement)),
        );
        let span = at.to(self.prev_span());
        units.into_iter().map(|name| Ident { name, span }).collect()
    }

    fn parse_path_expr(&mut self) -> PResult<Expr> {
        let lo = self.span();
        // Macro invocation: `name!(..)` / `name![..]` / `name!{..}`.
        if let (Tok::Ident(name), Tok::P("!")) = (self.peek().clone(), self.peek_at(1).clone()) {
            self.bump();
            self.bump();
            self.skip_group();
            // `vec![..]` has no mechanical fix: `[..]` is a fixed array, a
            // `Vec` is built with `push` (ADR-0031 §7).
            let fix = match name.as_str() {
                "println" | "print" | "eprintln" => {
                    "call `print_i64(x)` from an `#[effects(io)]` function"
                }
                "vec" => {
                    "a fixed array is `[a, b]` or `[v; N]`; a `Vec` is `Vec::with_capacity(n)` and `push`"
                }
                "assert" | "assert_eq" | "debug_assert" => {
                    "use `assert(cond);` (a proof obligation, not a runtime check)"
                }
                "panic" | "unreachable" | "todo" | "unimplemented" => {
                    "panics are not allowed; prove the case impossible"
                }
                _ => "write the expansion out explicitly",
            };
            self.diags.push(
                Diag::new(
                    "E0202",
                    lo.to(self.prev_span()),
                    format!("macro `{name}!` is not allowed"),
                )
                .fix(fix, None),
            );
            return Ok(Expr {
                kind: ExprKind::Error,
                span: lo.to(self.prev_span()),
            });
        }
        let mut path = self.relative_path_prefix();
        path.push(self.ident("name")?);
        let mut targs = Vec::new();
        while self.is_p("::") {
            let colons = self.bump().span;
            if self.is_p("<") {
                let args = self.parse_type_args();
                targs.push(TArgs {
                    seg: path.len() - 1,
                    args,
                    span: colons.to(self.prev_span()),
                });
                if !self.is_p("::") {
                    break;
                }
                continue;
            }
            path.push(self.ident("path segment")?);
        }
        if !targs.is_empty() && !self.is_p("(") {
            self.diags.push(Diag::new(
                "E0301",
                targs[0].span,
                "type arguments are written only on calls: `f::<T>(..)`",
            ));
        }
        if self.is_p("(") {
            let args = self.parse_args()?;
            return Ok(Expr {
                kind: ExprKind::Call {
                    path,
                    targs,
                    args,
                    method: None,
                },
                span: lo.to(self.prev_span()),
            });
        }
        // `T { f: e, .. }`: a struct literal starts with `{ name :`, which a
        // block (`while k < n { x = 1; }`) never does. Outside conditions a
        // capitalized `T {` also opens one for the Rust habits `T { x, y }`
        // (field shorthand) and `T { x: 1, ..p }` (update syntax).
        let capital = path
            .last()
            .is_some_and(|i| i.name.starts_with(|c: char| c.is_ascii_uppercase()));
        let habit = !self.no_struct
            && capital
            && (matches!(self.peek_at(1), Tok::P(".."))
                || (matches!(self.peek_at(1), Tok::Ident(_))
                    && matches!(self.peek_at(2), Tok::P(",") | Tok::P("}"))));
        if self.is_p("{")
            && (habit
                || (matches!(self.peek_at(1), Tok::Ident(_))
                    && matches!(self.peek_at(2), Tok::P(":"))))
        {
            self.bump();
            let mut fields = Vec::new();
            let mut rest = None;
            while !self.is_p("}") {
                if self.eat_p("..") {
                    rest = Some(Box::new(self.parse_expr()?));
                    break;
                }
                let fname = self.ident("field name")?;
                let value = if self.eat_p(":") {
                    self.parse_expr()?
                } else {
                    // Rust habit: field shorthand.
                    let r = format!("{0}: {0}", fname.name);
                    self.diags.push(
                        Diag::new(
                            "E0222",
                            fname.span,
                            format!("field shorthand `{}` is not allowed", fname.name),
                        )
                        .fix(format!("write `{r}`"), Some(r)),
                    );
                    Expr {
                        kind: ExprKind::Var(fname.clone()),
                        span: fname.span,
                    }
                };
                fields.push((fname, value));
                if !self.eat_p(",") {
                    break;
                }
            }
            let hi = self.expect_p("}")?;
            return Ok(Expr {
                kind: ExprKind::StructLit { path, fields, rest },
                span: lo.to(hi),
            });
        }
        if path.len() > 1 {
            // A unit variant (`Shape::Dot`); the checker rejects other paths.
            let span = lo.to(self.prev_span());
            return Ok(Expr {
                kind: ExprKind::Path(path),
                span,
            });
        }
        let id = path.pop().unwrap();
        let span = id.span;
        Ok(Expr {
            kind: ExprKind::Var(id),
            span,
        })
    }
}

/// A statement, boxed (it is much larger than an expression).
/// Rust's `unsafe` (ADR-0029 §7): a body that cannot be proved is an
/// `#[external_body]` function with a rationale.
fn unsafe_habit(sp: Span) -> Diag {
    Diag::new("E0215", sp, "`unsafe` is not used: BMB code is proved").fix(
        "a body that cannot be proved goes in its own function marked \
         `#[external_body]`, with a `#[rationale(kind = .., \"why\")]` before it",
        None,
    )
}

fn stmt(s: Stmt) -> StmtOrTail {
    StmtOrTail::Stmt(Box::new(s))
}

enum StmtOrTail {
    Stmt(Box<Stmt>),
    Tail(Expr),
}

fn bin(op: BinOp, l: Expr, r: Expr) -> Expr {
    let span = l.span.to(r.span);
    Expr {
        kind: ExprKind::Binary(op, Box::new(l), Box::new(r)),
        span,
    }
}

/// `(e)` without its outer parentheses when they enclose the whole text: the
/// argument of a call needs none.
fn unparen(x: &str) -> &str {
    let Some(inner) = x.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
        return x;
    };
    let mut depth = 0i32;
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return x;
        }
    }
    inner
}

/// A place a compound assignment may name twice (`Parser::compound_assign`):
/// no calls in it.
fn plain_place(e: &Expr) -> bool {
    fn pure(e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Int(..) | ExprKind::Bool(_) | ExprKind::ByteLit(_) | ExprKind::CharLit(_) => {
                true
            }
            ExprKind::Var(_) | ExprKind::Path(_) => true,
            ExprKind::Unary(_, a) | ExprKind::Deref(a) => pure(a),
            ExprKind::Binary(_, a, b) => pure(a) && pure(b),
            ExprKind::Field { base, .. } => pure(base),
            ExprKind::Index { base, index } => pure(base) && pure(index),
            _ => false,
        }
    }
    match &e.kind {
        ExprKind::Var(_) => true,
        ExprKind::Deref(a) => plain_place(a),
        ExprKind::Field { base, .. } => plain_place(base),
        ExprKind::Index { base, index } => plain_place(base) && pure(index),
        _ => false,
    }
}
