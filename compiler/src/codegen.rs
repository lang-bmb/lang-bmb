//! LLVM text IR generation.
//!
//! Every implicit proof obligation (overflow, division, bounds) has a runtime
//! check here unless the proof gate proved that very obligation. Proved
//! arithmetic carries `nsw`/`nuw`, proved indexing uses `inbounds` without a
//! check, and every `&mut` parameter is `noalias` (ADR-0015). Structs and
//! enums (ADR-0026) live in memory as named LLVM types and are copied where
//! Rust copies them. A `Vec` (ADR-0031 §4) is a header
//! `{ptr, len, cap}` in memory that moves like a data value (copying the
//! header is the move); its buffer is freed where `moves.rs` says, and a
//! temporary `Vec` read but not moved at the end of its statement. Unproved
//! obligations keep a check that traps; `bmb build` refuses such programs
//! anyway, so this matters only for `bmb emit-llvm` on partial proofs.

mod sys;
mod text;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use crate::ast::*;
use crate::check::ty_str;
use crate::source::Span;
use crate::verify::{ObKey, Tables, enum_variants, struct_fields, value_ty};

#[derive(Clone)]
enum CVal {
    Imm(String),
    Arr {
        ptr: String,
        len: String,
    },
    Unit,
    /// A struct or enum value in memory: its address and type. Whoever keeps
    /// it copies it, where Rust copies (arguments, fields, payloads, `let`,
    /// `=`), so a later write to the source does not reach the copy.
    Ptr {
        ptr: String,
        ty: TypeKind,
    },
    /// The value of an expression that does not finish (`return`): the
    /// code after it is unreachable, so it stands for any value.
    Never,
}

impl CVal {
    fn imm(&self) -> String {
        match self {
            CVal::Imm(s) => s.clone(),
            CVal::Unit => "0".into(),
            CVal::Never => "undef".into(),
            CVal::Arr { .. } | CVal::Ptr { .. } => panic!("aggregate used as scalar"),
        }
    }
}

/// Where a scalar reference argument's temporary is copied back after the
/// call: a place in memory form, or an element of a scalar
/// slice (its element kind and address).
enum Back {
    Mem(String),
    Elem(&'static str, String),
}

#[derive(Clone)]
enum Slot {
    Scalar {
        ptr: String,
        ty: &'static str,
    },
    Arr {
        ptr: String,
        len: String,
        elem: &'static str,
        /// The element type (a struct or enum for slices of them).
        ety: TypeKind,
    },
    /// A struct or enum local or parameter.
    Data {
        ptr: String,
        ty: TypeKind,
    },
}

/// Whether `e` is a place: fields, elements and `*` from a variable.
fn rooted(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Var(_) => true,
        ExprKind::Deref(x) | ExprKind::Ref { expr: x, .. } => rooted(x),
        ExprKind::Field { base, .. } | ExprKind::Index { base, .. } => rooted(base),
        _ => false,
    }
}

/// Whether `t` is a slice reference.
fn is_array(t: &TypeKind) -> bool {
    matches!(t, TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Slice(_)))
}

/// Whether `t` is a reference to a slice or to text: an address and a
/// length.
fn is_fat(t: &TypeKind) -> bool {
    is_array(t) || matches!(t, TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Str))
}

/// Whether `t` is a reference to a value in memory.
fn is_mem_ref(t: &TypeKind) -> bool {
    matches!(t, TypeKind::Ref { .. }) && is_mem(t)
}

/// Whether `t` is a struct or enum (through a reference).
fn is_data(t: &TypeKind) -> bool {
    matches!(value_ty(t), TypeKind::Named { .. })
}

/// Whether an array element of type `t` lives in memory as an aggregate:
/// a struct, an enum or a fixed-size array.
fn is_mem_elem(t: &TypeKind) -> bool {
    is_mem(t) || matches!(value_ty(t), TypeKind::Array(..))
}

/// Whether `t` is a `Vec` (through a reference).
fn is_vec(t: &TypeKind) -> bool {
    matches!(value_ty(t), TypeKind::Vec(_))
}

/// Whether `t` is a `Box` (through a reference).
fn is_box(t: &TypeKind) -> bool {
    matches!(value_ty(t), TypeKind::Box(_))
}

/// Whether a value of type `t` lives in memory and is passed by address:
/// a struct, an enum, a `Vec` header or a `Box` (its heap address).
fn is_mem(t: &TypeKind) -> bool {
    is_data(t) || is_vec(t) || is_box(t)
}

/// The drop glue of type `t` (ADR-0047 §4).
fn glue(t: &TypeKind) -> String {
    format!("@\"bmb_drop.{}\"", ty_str(t))
}

/// The element type of a `Vec`.
fn vec_elem(t: &TypeKind) -> TypeKind {
    match value_ty(t) {
        TypeKind::Vec(e) => e.kind.clone(),
        other => unreachable!("not a Vec: {other:?}"),
    }
}

/// The maximum length of a `Vec<T>` (ADR-0017 §3, as the prover's).
fn vec_len_max(e: &TypeKind) -> &'static str {
    if matches!(e, TypeKind::Bool | TypeKind::Named { .. }) {
        "9223372036854775807"
    } else {
        "1152921504606846975"
    }
}

/// `print_f64` (ADR-0061 §6): Rust's `println!("{:.N}", x)`. glibc's
/// `printf("%.*f")` writes the exact decimal value rounded to `N` digits,
/// ties to even, as Rust does, and `inf`/`-inf` as Rust; a NaN is printed
/// `NaN` as Rust prints it. `N` is at most 65535 (the call's precondition).
const PRINT_F64: &str = "@bmb.fmtf = private unnamed_addr constant [6 x i8] c\"%.*f\\0A\\00\"
@bmb.nan = private unnamed_addr constant [5 x i8] c\"NaN\\0A\\00\"
define internal void @bmb_print_f64(double %x, i64 %d) {
  %nan = fcmp uno double %x, %x
  br i1 %nan, label %n, label %f
n:
  %rn = call i32 (ptr, ...) @printf(ptr @bmb.nan)
  %badn = icmp slt i32 %rn, 0
  call void @bmb_out_check(i1 %badn)
  ret void
f:
  %p = trunc i64 %d to i32
  %rf = call i32 (ptr, ...) @printf(ptr @bmb.fmtf, i32 %p, double %x)
  %badf = icmp slt i32 %rf, 0
  call void @bmb_out_check(i1 %badf)
  ret void
}
";

/// The run-time support of `Vec` (ADR-0031 §4): allocation through libc,
/// growth to twice the capacity (at least 4), and `abort` when a size does
/// not fit in `isize` or the allocator fails.
const VEC_RUNTIME: &str = "declare ptr @realloc(ptr, i64)
define internal i64 @bmb_vec_bytes(i64 %n, i64 %size) {
entry:
  %p = call {i64, i1} @llvm.umul.with.overflow.i64(i64 %n, i64 %size)
  %b = extractvalue {i64, i1} %p, 0
  %o = extractvalue {i64, i1} %p, 1
  %big = icmp ugt i64 %b, 9223372036854775807
  %bad = or i1 %o, %big
  br i1 %bad, label %fail, label %ok
fail:
  call void @abort()
  unreachable
ok:
  ret i64 %b
}
define internal void @bmb_vec_alloc(ptr %h, i64 %n, i64 %size) {
entry:
  %lp = getelementptr inbounds %bmb.vec, ptr %h, i32 0, i32 1
  %cp = getelementptr inbounds %bmb.vec, ptr %h, i32 0, i32 2
  store i64 0, ptr %lp
  %z = icmp eq i64 %n, 0
  br i1 %z, label %empty, label %some
empty:
  store ptr null, ptr %h
  store i64 0, ptr %cp
  ret void
some:
  %b = call i64 @bmb_vec_bytes(i64 %n, i64 %size)
  %p = call ptr @malloc(i64 %b)
  %null = icmp eq ptr %p, null
  br i1 %null, label %fail, label %ok
fail:
  call void @abort()
  unreachable
ok:
  store ptr %p, ptr %h
  store i64 %n, ptr %cp
  ret void
}
define internal void @bmb_vec_grow(ptr %h, i64 %size) {
entry:
  %cp = getelementptr inbounds %bmb.vec, ptr %h, i32 0, i32 2
  %cap = load i64, ptr %cp
  %z = icmp eq i64 %cap, 0
  %d = shl i64 %cap, 1
  %byte = icmp eq i64 %size, 1
  %first = select i1 %byte, i64 8, i64 4
  %new = select i1 %z, i64 %first, i64 %d
  %b = call i64 @bmb_vec_bytes(i64 %new, i64 %size)
  %buf = load ptr, ptr %h
  %p = call ptr @realloc(ptr %buf, i64 %b)
  %null = icmp eq ptr %p, null
  br i1 %null, label %fail, label %ok
fail:
  call void @abort()
  unreachable
ok:
  store ptr %p, ptr %h
  store i64 %new, ptr %cp
  ret void
}
define internal void @bmb_vec_clone(ptr %dst, ptr %src, i64 %size) {
entry:
  %slp = getelementptr inbounds %bmb.vec, ptr %src, i32 0, i32 1
  %len = load i64, ptr %slp
  call void @bmb_vec_alloc(ptr %dst, i64 %len, i64 %size)
  %db = load ptr, ptr %dst
  %sb = load ptr, ptr %src
  %bytes = mul nuw i64 %len, %size
  call void @llvm.memcpy.p0.p0.i64(ptr %db, ptr %sb, i64 %bytes, i1 false)
  %dlp = getelementptr inbounds %bmb.vec, ptr %dst, i32 0, i32 1
  store i64 %len, ptr %dlp
  ret void
}
";

/// `n` more elements of `size` bytes at the end of a `Vec` (ADR-0199): the
/// address of the first, not written yet. The capacity grows to what is
/// needed, and at least to twice what it was.
const VEC_MORE: &str = "define internal ptr @bmb_vec_more(ptr %h, i64 %n, i64 %size) {
entry:
  %lp = getelementptr inbounds %bmb.vec, ptr %h, i32 0, i32 1
  %cp = getelementptr inbounds %bmb.vec, ptr %h, i32 0, i32 2
  %len = load i64, ptr %lp
  %cap = load i64, ptr %cp
  %need = add nuw i64 %len, %n
  %fits = icmp ule i64 %need, %cap
  br i1 %fits, label %done, label %grow
grow:
  %d = shl nuw i64 %cap, 1
  %big = icmp ugt i64 %need, %d
  %w = select i1 %big, i64 %need, i64 %d
  %byte = icmp eq i64 %size, 1
  %first = select i1 %byte, i64 8, i64 4
  %small = icmp ult i64 %w, %first
  %new = select i1 %small, i64 %first, i64 %w
  %b = call i64 @bmb_vec_bytes(i64 %new, i64 %size)
  %old = load ptr, ptr %h
  %p = call ptr @realloc(ptr %old, i64 %b)
  %null = icmp eq ptr %p, null
  br i1 %null, label %fail, label %grown
fail:
  call void @abort()
  unreachable
grown:
  store ptr %p, ptr %h
  store i64 %new, ptr %cp
  br label %done
done:
  store i64 %need, ptr %lp
  %buf = load ptr, ptr %h
  %off = mul nuw i64 %len, %size
  %at = getelementptr inbounds i8, ptr %buf, i64 %off
  ret ptr %at
}
";

/// The allocator, for `Vec` and `Box` (ADR-0047 §4): `bmb_box_alloc`
/// aborts when `malloc` fails (a zero size never occurs: `Box<()>` is not
/// a type).
const HEAP_RUNTIME: &str = "declare ptr @malloc(i64)
declare void @free(ptr)
declare void @abort() noreturn nounwind
define internal ptr @bmb_box_alloc(i64 %size) {
entry:
  %p = call ptr @malloc(i64 %size)
  %null = icmp eq ptr %p, null
  br i1 %null, label %fail, label %ok
fail:
  call void @abort()
  unreachable
ok:
  ret ptr %p
}
";

/// The LLVM type of a struct or enum: `%"geo::Point"` (ADR-0026 §6 paths).
fn data_ty(t: &TypeKind) -> String {
    format!("%\"{}\"", ty_str(value_ty(t)))
}

/// The view of variant `v` of enum `t`: its tag and payload.
fn view_ty(t: &TypeKind, v: &str) -> String {
    format!("%\"{}::{v}\"", ty_str(value_ty(t)))
}

/// The in-memory LLVM type of a value of type `t` (`bool` is a byte).
fn mem_ty(t: &TypeKind) -> String {
    match value_ty(t) {
        TypeKind::Vec(_) => "%bmb.vec".into(),
        TypeKind::Box(_) => "ptr".into(),
        TypeKind::Bool => "i8".into(),
        TypeKind::Int(i) => format!("i{}", i.bits()),
        TypeKind::F64 => "double".into(),
        TypeKind::Named { .. } => data_ty(t),
        TypeKind::Array(e, n) => format!("[{n} x {}]", mem_ty(&e.kind)),
        _ => "i64".into(),
    }
}

/// The size of `t` in memory as a constant expression (LLVM's own layout).
fn size_of(t: &TypeKind) -> String {
    format!(
        "ptrtoint (ptr getelementptr ({}, ptr null, i32 1) to i64)",
        mem_ty(t)
    )
}

/// Size and alignment of `t` in memory under the C layout LLVM uses
/// (x86-64): used only to size an enum's payload area.
fn layout(t: &TypeKind, tb: &Tables) -> (u64, u64) {
    fn fields<'a>(fs: impl Iterator<Item = &'a TypeKind>, tb: &Tables) -> (u64, u64) {
        let (mut size, mut align) = (0u64, 1u64);
        for f in fs {
            let (s, a) = layout(f, tb);
            size = size.div_ceil(a) * a + s;
            align = align.max(a);
        }
        (size.div_ceil(align) * align, align)
    }
    match value_ty(t) {
        TypeKind::Bool => (1, 1),
        TypeKind::Unit => (0, 1),
        // `{ptr, len, cap}`.
        TypeKind::Vec(_) => (24, 8),
        TypeKind::Array(e, n) => {
            let (s, a) = layout(&e.kind, tb);
            (s * n, a)
        }
        TypeKind::Named { .. } => {
            if let Some(fs) = struct_fields(t, tb) {
                return fields(fs.iter().map(|(_, ft)| ft), tb);
            }
            let vs = enum_variants(t, tb).unwrap_or_default();
            let tag = TypeKind::Int(IntTy::I64);
            let size = vs
                .iter()
                .map(|(_, ps)| fields(std::iter::once(&tag).chain(ps.iter()), tb).0)
                .max()
                .unwrap_or(8)
                .max(8);
            (size.div_ceil(8) * 8, 8)
        }
        _ => (8, 8),
    }
}

/// LLVM type definitions of every struct and enum (instance) the program
/// uses: a struct's fields in declaration order; an enum as its tag and a
/// payload area, with one view type per variant that has a payload.
fn type_defs(tb: &Tables, extra: &[TypeKind]) -> String {
    fn visit(t: &TypeKind, tb: &Tables, seen: &mut BTreeSet<String>, out: &mut String) {
        // A generic definition's own types: only instances are lowered.
        if crate::check::has_param(t) {
            return;
        }
        match t {
            TypeKind::Array(e, _) | TypeKind::Slice(e) | TypeKind::Vec(e) | TypeKind::Box(e) => {
                return visit(&e.kind, tb, seen, out);
            }
            TypeKind::Ref { inner, .. } => return visit(&inner.kind, tb, seen, out),
            TypeKind::Named { .. } => {}
            _ => return,
        }
        if !seen.insert(ty_str(t)) {
            return;
        }
        if let Some(fs) = struct_fields(t, tb) {
            let parts: Vec<String> = fs.iter().map(|(_, ft)| mem_ty(ft)).collect();
            let _ = writeln!(out, "{} = type {{ {} }}", data_ty(t), parts.join(", "));
            for (_, ft) in &fs {
                visit(ft, tb, seen, out);
            }
            return;
        }
        let Some(vs) = enum_variants(t, tb) else {
            return;
        };
        let words = (layout(t, tb).0 - 8) / 8;
        let _ = writeln!(out, "{} = type {{ i64, [{words} x i64] }}", data_ty(t));
        for (v, ps) in &vs {
            if !ps.is_empty() {
                let parts: Vec<String> = ps.iter().map(mem_ty).collect();
                let _ = writeln!(
                    out,
                    "{} = type {{ i64, {} }}",
                    view_ty(t, v),
                    parts.join(", ")
                );
            }
            for p in ps {
                visit(p, tb, seen, out);
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for t in all_types(tb, extra) {
        visit(t, tb, &mut seen, &mut out);
    }
    out
}

/// `bmb dump layout`: how the code generator lays the
/// program's types out, for a program that checks. Per distinct type of
/// `all_types` (by its text): its register and in-memory LLVM types, its
/// size and alignment under `layout`, the predicates that hold of it, and
/// as an element its kind, in-memory type and alignment. Then what the
/// module's head depends on (whether the program holds a `Vec`, whether it
/// owns heap values, its entry point), a line `---`, and the LLVM type
/// definitions (`type_defs`).
pub fn dump_layout(p: &Program, t: &Tables) -> String {
    let q = crate::diag::json_str;
    let lowered = t.lowered();
    let t = &lowered;
    let shapes: Vec<(String, &TypeKind)> = all_types(t, &[])
        .into_iter()
        .map(|x| (ty_str(x), x))
        .collect();
    let mut out = String::new();
    for (text, x) in &shapes {
        let (size, al) = layout(x, t);
        let is: Vec<&str> = [
            ("array", is_array(x)),
            ("data", is_data(x)),
            ("mem_elem", is_mem_elem(x)),
            ("vec", is_vec(x)),
            ("box", is_box(x)),
            ("mem", is_mem(x)),
            ("scalar", is_scalar_ty(x)),
            ("holds_vec", holds_vec(x, t)),
            ("move", crate::check::is_move(value_ty(x), &t.adts)),
            ("param", crate::check::has_param(x)),
        ]
        .iter()
        .filter(|(_, on)| *on)
        .map(|(n, _)| *n)
        .collect();
        let kind = elem_kind(x);
        let _ = writeln!(
            out,
            "{{\"of\":{},\"reg\":\"{}\",\"mem\":{},\"size\":{size},\"align\":{al},\"is\":{},\"elem_of\":{},\"elem\":{{\"kind\":\"{kind}\",\"mem\":\"{}\",\"align\":{}}}}}",
            q(text),
            llty(x),
            q(&mem_ty(x)),
            q(&is.join(" ")),
            q(&ty_str(&elem_of(x))),
            mem(kind),
            align(kind)
        );
    }
    let uses_vec = shapes.iter().any(|(_, x)| holds_vec(x, t));
    // As `emit_with` asks: signatures do not count for the heap.
    let owns = |x: &TypeKind| crate::check::is_move(value_ty(x), &t.adts);
    let uses_heap =
        uses_vec || t.types.values().any(owns) || t.locals.values().any(|m| m.values().any(owns));
    let main = crate::check::defs_of(p, &t.fns)
        .into_iter()
        .filter(|(path, m, f)| {
            f.kind == FnKind::Exec
                && t.fns[path].generics.is_empty()
                && f.name.name == "main"
                && *path == format!("{m}::main")
        })
        .map(|(path, _, _)| path)
        .max();
    let _ = writeln!(
        out,
        "{{\"uses_vec\":{uses_vec},\"uses_heap\":{uses_heap},\"main\":{}}}",
        main.map_or("null".to_string(), |m| q(&m))
    );
    out.push_str("---\n");
    out.push_str(&type_defs(t, &[]));
    out
}

/// The types of the program's values: its expressions, locals and
/// signatures, and the instance types `extra`, each once in the order of
/// their texts.
fn all_types<'a>(tb: &'a Tables, extra: &'a [TypeKind]) -> Vec<&'a TypeKind> {
    let mut all: Vec<&TypeKind> = tb.types.values().collect();
    all.extend(tb.locals.values().flat_map(|m| m.values()));
    // A built-in's types count when it is called (the call's types are in
    // `types`): `std::env::args` returns a `Vec<String>` that a program
    // without it does not hold (ADR-0091 §4, only what is used).
    for sig in tb.fns.values().filter(|s| !s.builtin) {
        all.extend(sig.params.iter());
        all.push(&sig.ret);
    }
    all.extend(extra);
    // In the order of their texts, each once: the order of the type
    // definitions and the glue is then the program's, not its layout's
    // (the spans of `types` follow the source order, which `fmt` changes;
    // IR was once found to differ after `fmt`).
    let by_text: BTreeMap<String, &TypeKind> = all.into_iter().map(|x| (ty_str(x), x)).collect();
    by_text.into_values().collect()
}

/// Whether a value of type `t` holds a `Vec` anywhere (through references,
/// fields, payloads, `Box`es, arrays and type arguments).
fn holds_vec(t: &TypeKind, tb: &Tables) -> bool {
    fn go(t: &TypeKind, tb: &Tables, seen: &mut BTreeSet<String>) -> bool {
        match t {
            TypeKind::Vec(_) => true,
            TypeKind::Ref { inner: e, .. }
            | TypeKind::Box(e)
            | TypeKind::Array(e, _)
            | TypeKind::Slice(e) => go(&e.kind, tb, seen),
            TypeKind::Named { args, .. } => {
                if args.iter().any(|a| go(&a.kind, tb, seen)) {
                    return true;
                }
                if !seen.insert(ty_str(t)) {
                    return false;
                }
                if let Some(fs) = struct_fields(t, tb) {
                    return fs.iter().any(|(_, ft)| go(ft, tb, seen));
                }
                enum_variants(t, tb)
                    .is_some_and(|vs| vs.iter().any(|(_, ps)| ps.iter().any(|p| go(p, tb, seen))))
            }
            _ => false,
        }
    }
    go(t, tb, &mut BTreeSet::new())
}

/// The drop glue of every type that owns heap memory (ADR-0047 §4):
/// `@"bmb_drop.<type>"(ptr %p)` drops the value at `%p`. A `Vec` frees
/// its buffer (its elements own nothing yet), a `Box`
/// drops its value and frees it, a struct drops its fields in
/// declaration order, an enum the payloads of its variant in order.
fn drop_glue(tb: &Tables, extra: &[TypeKind]) -> String {
    fn visit(t: &TypeKind, tb: &Tables, seen: &mut BTreeSet<String>, out: &mut String) {
        if crate::check::has_param(t) {
            return;
        }
        match t {
            TypeKind::Slice(e) => return visit(&e.kind, tb, seen, out),
            TypeKind::Ref { inner, .. } => return visit(&inner.kind, tb, seen, out),
            TypeKind::Vec(_) | TypeKind::Box(_) | TypeKind::Named { .. } | TypeKind::Array(..) => {}
            _ => return,
        }
        if !crate::check::is_move(t, &tb.adts) || !seen.insert(ty_str(t)) {
            return;
        }
        let owns = |x: &TypeKind| crate::check::is_move(x, &tb.adts);
        let mut body = String::new();
        let mut inner: Vec<TypeKind> = Vec::new();
        match t {
            // Each element, in order.
            TypeKind::Array(e, n) => {
                let _ = write!(
                    body,
                    "  br label %head\nhead:\n  %i = phi i64 [ 0, %entry ], [ %j, %body ]\n  %more = icmp ult i64 %i, {n}\n  br i1 %more, label %body, label %done\nbody:\n  %ep = getelementptr inbounds {}, ptr %p, i64 0, i64 %i\n  call void {}(ptr %ep)\n  %j = add nuw i64 %i, 1\n  br label %head\ndone:\n",
                    mem_ty(t),
                    glue(&e.kind)
                );
                inner.push(e.kind.clone());
            }
            TypeKind::Vec(e) => {
                // Each element, in order, then the buffer (ADR-0047 §4).
                if owns(&e.kind) {
                    let _ = write!(
                        body,
                        "  %b0 = load ptr, ptr %p\n  %lp = getelementptr inbounds %bmb.vec, ptr %p, i32 0, i32 1\n  %n = load i64, ptr %lp\n  br label %head\nhead:\n  %i = phi i64 [ 0, %entry ], [ %j, %body ]\n  %more = icmp ult i64 %i, %n\n  br i1 %more, label %body, label %done\nbody:\n  %ep = getelementptr inbounds {}, ptr %b0, i64 %i\n  call void {}(ptr %ep)\n  %j = add nuw i64 %i, 1\n  br label %head\ndone:\n",
                        mem_ty(&e.kind),
                        glue(&e.kind)
                    );
                    inner.push(e.kind.clone());
                }
                body.push_str("  %b = load ptr, ptr %p\n  call void @free(ptr %b)\n");
            }
            TypeKind::Box(e) => {
                body.push_str("  %h = load ptr, ptr %p\n");
                if owns(&e.kind) {
                    let _ = writeln!(body, "  call void {}(ptr %h)", glue(&e.kind));
                    inner.push(e.kind.clone());
                }
                body.push_str("  call void @free(ptr %h)\n");
            }
            // A child process (ADR-0091 §2): its pipes are closed, the
            // process is not waited for (Rust's `Drop`).
            _ if crate::check::is_child(t) => {
                body.push_str("  call void @bmb_rt_child_drop(ptr %p)\n");
            }
            _ => {
                if let Some(fs) = struct_fields(t, tb) {
                    for (k, (_, ft)) in fs.iter().enumerate() {
                        if owns(ft) {
                            let _ = writeln!(
                                body,
                                "  %f{k} = getelementptr inbounds {}, ptr %p, i32 0, i32 {k}\n  call void {}(ptr %f{k})",
                                data_ty(t),
                                glue(ft)
                            );
                            inner.push(ft.clone());
                        }
                    }
                } else {
                    let vs = enum_variants(t, tb).unwrap_or_default();
                    let _ = writeln!(body, "  %tag = load i64, ptr %p");
                    let mut cases = String::new();
                    let mut arms = String::new();
                    for (k, (v, ps)) in vs.iter().enumerate() {
                        if !ps.iter().any(owns) {
                            continue;
                        }
                        let _ = write!(cases, " i64 {k}, label %v{k}");
                        let _ = writeln!(arms, "v{k}:");
                        for (j, pt) in ps.iter().enumerate() {
                            if owns(pt) {
                                let _ = writeln!(
                                    arms,
                                    "  %v{k}.{j} = getelementptr inbounds {}, ptr %p, i32 0, i32 {}\n  call void {}(ptr %v{k}.{j})",
                                    view_ty(t, v),
                                    j + 1,
                                    glue(pt)
                                );
                                inner.push(pt.clone());
                            }
                        }
                        let _ = writeln!(arms, "  br label %done");
                    }
                    let _ = write!(
                        body,
                        "  switch i64 %tag, label %done [{cases} ]\n{arms}done:\n"
                    );
                }
            }
        }
        let _ = writeln!(
            out,
            "define internal void {}(ptr %p) {{\nentry:\n{body}  ret void\n}}",
            glue(t)
        );
        for x in &inner {
            visit(x, tb, seen, out);
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for t in all_types(tb, extra) {
        visit(t, tb, &mut seen, &mut out);
    }
    out
}

/// The copy glue of type `t` (ADR-0141 §4).
fn clone_glue_name(t: &TypeKind) -> String {
    format!("@\"bmb_clone.{}\"", ty_str(t))
}

/// The copy glue of the types `ir` copies and of the types those hold
/// (ADR-0141 §4): `@"bmb_clone.<type>"(ptr %dst, ptr %src)` builds at
/// `%dst` a value equal to the one at `%src` that owns its own memory.
/// The bytes are copied first, then each part that owns memory is built
/// again: a `Vec`'s buffer and its elements, a `Box`'s value, a struct's
/// fields, the payloads of an enum's variant.
fn clone_glue(tb: &Tables, extra: &[TypeKind], ir: &str) -> String {
    fn visit(t: &TypeKind, tb: &Tables, seen: &mut BTreeSet<String>, out: &mut String) {
        if !crate::check::is_move(t, &tb.adts) || !seen.insert(ty_str(t)) {
            return;
        }
        let owns = |x: &TypeKind| crate::check::is_move(x, &tb.adts);
        let copy = format!(
            "  call void @llvm.memcpy.p0.p0.i64(ptr %dst, ptr %src, i64 {}, i1 false)\n",
            size_of(t)
        );
        let each = |n: &str, dp: &str, sp: &str, e: &TypeKind| {
            format!(
                "  br label %head\nhead:\n  %i = phi i64 [ 0, %entry ], [ %j, %body ]\n  %more = icmp ult i64 %i, {n}\n  br i1 %more, label %body, label %done\nbody:\n  %de = getelementptr inbounds {dp}, i64 %i\n  %se = getelementptr inbounds {sp}, i64 %i\n  call void {}(ptr %de, ptr %se)\n  %j = add nuw i64 %i, 1\n  br label %head\ndone:\n",
                clone_glue_name(e)
            )
        };
        let mut body = String::new();
        let mut inner: Vec<TypeKind> = Vec::new();
        match t {
            TypeKind::Array(e, n) => {
                let m = mem_ty(t);
                body.push_str(&each(
                    &n.to_string(),
                    &format!("{m}, ptr %dst, i64 0"),
                    &format!("{m}, ptr %src, i64 0"),
                    &e.kind,
                ));
                inner.push(e.kind.clone());
            }
            TypeKind::Vec(e) => {
                let _ = writeln!(
                    body,
                    "  call void @bmb_vec_clone(ptr %dst, ptr %src, i64 {})",
                    size_of(&e.kind)
                );
                if owns(&e.kind) {
                    let m = mem_ty(&e.kind);
                    body.push_str("  %db = load ptr, ptr %dst\n  %sb = load ptr, ptr %src\n  %lp = getelementptr inbounds %bmb.vec, ptr %src, i32 0, i32 1\n  %n = load i64, ptr %lp\n");
                    body.push_str(&each(
                        "%n",
                        &format!("{m}, ptr %db"),
                        &format!("{m}, ptr %sb"),
                        &e.kind,
                    ));
                    inner.push(e.kind.clone());
                }
            }
            TypeKind::Box(e) => {
                let _ = writeln!(
                    body,
                    "  %h = load ptr, ptr %src\n  %n = call ptr @bmb_box_alloc(i64 {})",
                    size_of(&e.kind)
                );
                if owns(&e.kind) {
                    let _ = writeln!(
                        body,
                        "  call void {}(ptr %n, ptr %h)",
                        clone_glue_name(&e.kind)
                    );
                    inner.push(e.kind.clone());
                } else {
                    let _ = writeln!(
                        body,
                        "  call void @llvm.memcpy.p0.p0.i64(ptr %n, ptr %h, i64 {}, i1 false)",
                        size_of(&e.kind)
                    );
                }
                body.push_str("  store ptr %n, ptr %dst\n");
            }
            _ => {
                body.push_str(&copy);
                if let Some(fs) = struct_fields(t, tb) {
                    for (k, (_, ft)) in fs.iter().enumerate() {
                        if owns(ft) {
                            let d = data_ty(t);
                            let _ = writeln!(
                                body,
                                "  %d{k} = getelementptr inbounds {d}, ptr %dst, i32 0, i32 {k}\n  %s{k} = getelementptr inbounds {d}, ptr %src, i32 0, i32 {k}\n  call void {}(ptr %d{k}, ptr %s{k})",
                                clone_glue_name(ft)
                            );
                            inner.push(ft.clone());
                        }
                    }
                } else {
                    let vs = enum_variants(t, tb).unwrap_or_default();
                    let _ = writeln!(body, "  %tag = load i64, ptr %src");
                    let mut cases = String::new();
                    let mut arms = String::new();
                    for (k, (v, ps)) in vs.iter().enumerate() {
                        if !ps.iter().any(owns) {
                            continue;
                        }
                        let _ = write!(cases, " i64 {k}, label %v{k}");
                        let _ = writeln!(arms, "v{k}:");
                        for (j, pt) in ps.iter().enumerate() {
                            if owns(pt) {
                                let w = view_ty(t, v);
                                let _ = writeln!(
                                    arms,
                                    "  %d{k}.{j} = getelementptr inbounds {w}, ptr %dst, i32 0, i32 {f}\n  %s{k}.{j} = getelementptr inbounds {w}, ptr %src, i32 0, i32 {f}\n  call void {}(ptr %d{k}.{j}, ptr %s{k}.{j})",
                                    clone_glue_name(pt),
                                    f = j + 1
                                );
                                inner.push(pt.clone());
                            }
                        }
                        let _ = writeln!(arms, "  br label %done");
                    }
                    let _ = write!(
                        body,
                        "  switch i64 %tag, label %done [{cases} ]\n{arms}done:\n"
                    );
                }
            }
        }
        let _ = writeln!(
            out,
            "define internal void {}(ptr %dst, ptr %src) {{\nentry:\n{body}  ret void\n}}",
            clone_glue_name(t)
        );
        for x in &inner {
            visit(x, tb, seen, out);
        }
    }
    // The types the IR copies, read off its calls in one pass (a search
    // of the whole IR for each type is quadratic in the program).
    const CALL: &str = "call void @\"bmb_clone.";
    let called: BTreeSet<&str> = ir
        .match_indices(CALL)
        .filter_map(|(at, _)| {
            let name = &ir[at + CALL.len()..];
            name.find("\"(").map(|end| &name[..end])
        })
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    if called.is_empty() {
        return out;
    }
    for t in all_types(tb, extra) {
        let t = value_ty(t);
        if called.contains(ty_str(t).as_str()) {
            visit(t, tb, &mut seen, &mut out);
        }
    }
    out
}

/// Whether `t` is an integer type, `f64` or `bool`.
fn is_scalar_ty(t: &TypeKind) -> bool {
    matches!(t, TypeKind::Int(_) | TypeKind::Bool | TypeKind::F64)
}

/// The register type of a scalar: `f64` is a `double`, a slot kind of its
/// own beside the `i64` registers of the integers (ADR-0061 §6).
fn llty(t: &TypeKind) -> &'static str {
    match t {
        TypeKind::Bool => "i1",
        TypeKind::F64 => "double",
        TypeKind::Unit => "void",
        _ => "i64",
    }
}

/// An `f64` constant in LLVM's exact hexadecimal form.
fn f64_const(bits: u64) -> String {
    format!("0x{bits:016X}")
}

fn elem_of(t: &TypeKind) -> TypeKind {
    match t {
        TypeKind::Array(e, _) | TypeKind::Vec(e) => e.kind.clone(),
        TypeKind::Ref { inner, .. } => match &inner.kind {
            TypeKind::Slice(e) | TypeKind::Vec(e) => e.kind.clone(),
            o => o.clone(),
        },
        o => o.clone(),
    }
}

/// The element kind of an array, slice or `Vec` of `t`: its register type,
/// or the name of an integer narrower than 64 bits (an `i64` in registers,
/// its own width in memory: ADR-0044 for `u8`, ADR-0048 §5).
fn elem_kind(t: &TypeKind) -> &'static str {
    match t {
        TypeKind::Int(i) if i.bits() < 64 => i.name(),
        _ => llty(t),
    }
}

/// A `bool` in memory is 0 or 1 (every store is a `zext i1`), said to LLVM.
const BOOL_RANGE: &str = ", !range !{i8 0, i8 2}";

/// The narrow integer an element kind names: its width and signedness.
fn narrow(elem: &str) -> Option<(u32, bool)> {
    IntTy::from_name(elem)
        .filter(|i| i.bits() < 64)
        .map(|i| (i.bits(), i.signed()))
}

/// In-memory type of an array element: `bool` and the narrow integers have
/// their own width, as in Rust and C, so LLVM recognizes fills and
/// vectorizes loads.
fn mem(elem: &str) -> &str {
    match narrow(elem) {
        _ if elem == "i1" => "i8",
        Some((8, _)) => "i8",
        Some((16, _)) => "i16",
        Some((32, _)) => "i32",
        _ => elem,
    }
}

/// ABI alignment of an array element in memory (`&[i64]` is 8-aligned, as in Rust).
fn align(elem: &str) -> u32 {
    match narrow(elem) {
        _ if elem == "i1" => 1,
        Some((bits, _)) => bits / 8,
        None => 8,
    }
}

/// Bytes of one element in memory.
fn width(elem: &str) -> u64 {
    u64::from(align(elem))
}

/// The values of array elements that are all literals (`false` is 0,
/// `true` 1, a `char` its scalar value), or `None`.
fn const_elems(items: &[Expr]) -> Option<Vec<i128>> {
    items
        .iter()
        .map(|it| match &it.kind {
            ExprKind::Int(v, _) => i128::try_from(*v).ok(),
            ExprKind::Unary(UnOp::Neg, x) => match x.kind {
                ExprKind::Int(v, _) => i128::try_from(v).ok().map(|v| -v),
                _ => None,
            },
            ExprKind::Bool(b) => Some(i128::from(*b)),
            ExprKind::CharLit(c) => Some(i128::from(*c)),
            ExprKind::ByteLit(b) => Some(i128::from(*b)),
            _ => None,
        })
        .collect()
}

fn fn_sym(path: &str) -> String {
    format!("@\"{path}\"")
}

struct Gen<'p> {
    t: &'p Tables,
    proven: &'p BTreeSet<ObKey>,
    /// The function being lowered: a definition, or an instance of a
    /// generic one (`path<A, B>`, ADR-0046 §5).
    path: String,
    /// The definition whose tables (local types, drops) it reads.
    base: String,
    /// The instance's type arguments, by parameter name.
    tsub: BTreeMap<String, TypeKind>,
    /// Instances of generic functions it calls: (key, definition, type
    /// arguments by parameter name).
    wants: Vec<(String, String, BTreeMap<String, TypeKind>)>,
    /// The instance types it computes (their LLVM type definitions), by
    /// their text.
    used: BTreeMap<String, TypeKind>,
    mod_path: String,
    out: String,
    allocas: String,
    tmp: u32,
    label: u32,
    slots: BTreeMap<String, Slot>,
    /// Runtime checks emitted (unproved obligations), for reporting.
    checks: u32,
    /// Temporaries that own heap memory (a `Vec` header, a `Box`, a data
    /// value holding one) read but not moved, dropped when their region
    /// (statement, block value, arm, operand, loop condition) ends.
    pending: Vec<(String, TypeKind)>,
    /// The scalar bindings of the `&mut` match arms being lowered: the
    /// register slot, the payload's place and the type (ADR-0055).
    backs: Vec<(String, String, TypeKind)>,
    /// The byte strings of this function as private constants, emitted with
    /// its IR (so a cached fragment carries them).
    globals: String,
    /// The function's result type, in the instance (`return`).
    ret: TypeKind,
    /// The loops around the code being lowered, innermost last.
    loops: Vec<GLoop>,
}

/// A loop a `break` or `continue` may leave.
struct GLoop {
    label: Option<String>,
    /// Where `continue` goes.
    head: String,
    /// Where `break` goes.
    end: String,
    /// The length of `pending` when the loop began: the temporaries after it
    /// belong to regions inside the loop.
    mark: usize,
    /// The length of `backs` when the loop began.
    backs: usize,
    /// Where a `loop`'s `break e` puts its value, and its type.
    slot: Option<String>,
    ty: TypeKind,
}

impl<'p> Gen<'p> {
    fn ty(&mut self, e: &Expr) -> TypeKind {
        let t = self
            .t
            .types
            .get(&(e.span.file, e.span.lo, e.span.hi))
            .cloned()
            .unwrap_or(TypeKind::Error);
        self.inst(&t)
    }

    /// `t` in the instance being lowered.
    fn inst(&mut self, t: &TypeKind) -> TypeKind {
        if self.tsub.is_empty() {
            return t.clone();
        }
        let t = crate::check::subst(t, &self.tsub);
        self.used.insert(ty_str(&t), t.clone());
        t
    }

    /// The type of local `name`, in the instance being lowered.
    fn local_ty(&mut self, name: &str) -> Option<TypeKind> {
        let t = self.t.locals.get(&self.base)?.get(name)?.clone();
        Some(self.inst(&t))
    }

    fn proved(&self, code: &'static str, e: &Expr) -> bool {
        self.proven
            .contains(&(code, e.span.file, e.span.lo, e.span.hi))
    }

    fn t(&mut self) -> String {
        self.tmp += 1;
        format!("%t{}", self.tmp)
    }

    fn l(&mut self, base: &str) -> String {
        self.label += 1;
        format!("{base}{}", self.label)
    }

    fn emit(&mut self, s: impl AsRef<str>) {
        self.out.push_str("  ");
        self.out.push_str(s.as_ref());
        self.out.push('\n');
    }

    fn block(&mut self, label: &str) {
        let _ = writeln!(self.out, "{label}:");
    }

    fn alloca(&mut self, ty: &str) -> String {
        let p = self.t();
        let _ = writeln!(self.allocas, "  {p} = alloca {ty}");
        p
    }

    fn load_elem(&mut self, elem: &str, ptr: &str) -> String {
        let r = self.t();
        let range = if elem == "i1" { BOOL_RANGE } else { "" };
        self.emit(format!(
            "{r} = load {}, ptr {ptr}, align {}{range}",
            mem(elem),
            align(elem)
        ));
        let b = self.t();
        match narrow(elem) {
            _ if elem == "i1" => self.emit(format!("{b} = trunc i8 {r} to i1")),
            Some((bits, signed)) => {
                let ext = if signed { "sext" } else { "zext" };
                self.emit(format!("{b} = {ext} i{bits} {r} to i64"));
            }
            None => return r,
        }
        b
    }

    fn store_elem(&mut self, elem: &str, v: &str, ptr: &str) {
        if elem == "i1" || narrow(elem).is_some() {
            let z = self.t();
            let m = mem(elem);
            let op = if elem == "i1" { "zext i1" } else { "trunc i64" };
            self.emit(format!("{z} = {op} {v} to {m}"));
            self.emit(format!("store {m} {z}, ptr {ptr}, align {}", align(elem)));
        } else {
            self.emit(format!(
                "store {elem} {v}, ptr {ptr}, align {}",
                align(elem)
            ));
        }
    }

    /// Branches to a trap unless `cond` holds.
    fn check(&mut self, cond: &str, what: &str) {
        self.checks += 1;
        let ok = self.l("ok");
        let bad = self.l("trap");
        self.emit(format!(
            "br i1 {cond}, label %{ok}, label %{bad} ; unproved: {what}"
        ));
        self.block(&bad);
        // The output written before the trap reaches stdout first, as Rust's
        // line-buffered `stdout` shows the lines before a panic.
        self.emit("call void @bmb_trap()");
        self.emit("unreachable");
        self.block(&ok);
    }

    /// The function a call names, as the checker resolves it: `f` and
    /// `T::f` (an `impl` function of the unit's type) are local.
    fn resolve(&self, path: &[Ident]) -> String {
        let name = path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        let local = format!("{}::{name}", self.mod_path);
        match self.t.fns.get(&local) {
            Some(sig)
                if path.len() == 1
                    || (path.len() == 2 && (sig.in_impl || sig.trait_of.is_some())) =>
            {
                local
            }
            _ => name,
        }
    }

    /// Whether a call builds a variant (`Some(x)`, `E::V(..)`): it names no
    /// function.
    fn is_variant(&self, path: &[Ident]) -> bool {
        let target = self.resolve(path);
        !self.t.fns.contains_key(&target)
    }

    // ---------- data values in memory ----------

    fn temp(&mut self, t: &TypeKind) -> String {
        self.alloca(&mem_ty(t))
    }

    /// Loads a scalar of type `t` from data memory.
    fn load_mem(&mut self, ptr: &str, t: &TypeKind) -> String {
        let r = self.t();
        if *t == TypeKind::Bool {
            self.emit(format!("{r} = load i8, ptr {ptr}{BOOL_RANGE}"));
            let b = self.t();
            self.emit(format!("{b} = trunc i8 {r} to i1"));
            return b;
        }
        if *t == TypeKind::F64 {
            self.emit(format!("{r} = load double, ptr {ptr}"));
            return r;
        }
        if let Some(i) = t.int().filter(|i| i.bits() < 64) {
            let w = i.bits();
            self.emit(format!("{r} = load i{w}, ptr {ptr}"));
            let b = self.t();
            let ext = if i.signed() { "sext" } else { "zext" };
            self.emit(format!("{b} = {ext} i{w} {r} to i64"));
            return b;
        }
        self.emit(format!("{r} = load i64, ptr {ptr}"));
        r
    }

    /// Copies a value of type `t` (`memmove`: `x = x` is allowed).
    fn copy(&mut self, dst: &str, src: &str, t: &TypeKind) {
        self.emit(format!(
            "call void @llvm.memmove.p0.p0.i64(ptr {dst}, ptr {src}, i64 {}, i1 false)",
            size_of(t)
        ));
    }

    /// Stores value `v` of type `t` into memory at `ptr`.
    fn put(&mut self, v: CVal, ptr: &str, t: &TypeKind) {
        match v {
            CVal::Imm(x) if *value_ty(t) == TypeKind::Bool => {
                let z = self.t();
                self.emit(format!("{z} = zext i1 {x} to i8"));
                self.emit(format!("store i8 {z}, ptr {ptr}"));
            }
            CVal::Imm(x) if value_ty(t).int().is_some_and(|i| i.bits() < 64) => {
                let w = value_ty(t).int().unwrap().bits();
                let z = self.t();
                self.emit(format!("{z} = trunc i64 {x} to i{w}"));
                self.emit(format!("store i{w} {z}, ptr {ptr}"));
            }
            CVal::Imm(x) if *value_ty(t) == TypeKind::F64 => {
                self.emit(format!("store double {x}, ptr {ptr}"))
            }
            CVal::Imm(x) => self.emit(format!("store i64 {x}, ptr {ptr}")),
            CVal::Ptr { ptr: src, .. } | CVal::Arr { ptr: src, .. } => self.copy(ptr, &src, t),
            CVal::Unit | CVal::Never => {}
        }
    }

    /// The value of type `t` at `ptr`: a scalar is loaded, an array or a
    /// data value is its address.
    fn read(&mut self, ptr: &str, t: &TypeKind) -> CVal {
        match value_ty(t) {
            TypeKind::Named { .. } | TypeKind::Vec(_) | TypeKind::Box(_) => CVal::Ptr {
                ptr: ptr.to_string(),
                ty: value_ty(t).clone(),
            },
            TypeKind::Array(_, n) => CVal::Arr {
                ptr: ptr.to_string(),
                len: n.to_string(),
            },
            TypeKind::Unit => CVal::Unit,
            s => CVal::Imm(self.load_mem(ptr, &s.clone())),
        }
    }

    /// Address of field `k` of the struct of type `t` at `base`.
    fn field_ptr(&mut self, base: &str, t: &TypeKind, k: usize) -> String {
        let p = self.t();
        self.emit(format!(
            "{p} = getelementptr inbounds {}, ptr {base}, i32 0, i32 {k}",
            data_ty(t)
        ));
        p
    }

    fn field_of(&self, t: &TypeKind, name: &str) -> (usize, TypeKind) {
        let fs = struct_fields(t, self.t).expect("field of a struct");
        let k = fs
            .iter()
            .position(|(n, _)| n == name)
            .expect("checked field");
        (k, fs[k].1.clone())
    }

    /// Variant `v` of enum `t` built from `args`: each payload is copied
    /// as it is evaluated, in order.
    fn variant(&mut self, t: &TypeKind, v: &str, args: &[Expr]) -> CVal {
        let vs = enum_variants(t, self.t).expect("variant of an enum");
        let k = vs
            .iter()
            .position(|(n, _)| n == v)
            .expect("checked variant");
        let tmp = self.temp(t);
        let tag = self.field_ptr(&tmp, t, 0);
        self.emit(format!("store i64 {k}, ptr {tag}"));
        for (j, (a, pt)) in args.iter().zip(&vs[k].1).enumerate() {
            let val = self.expr(a);
            let p = self.t();
            self.emit(format!(
                "{p} = getelementptr inbounds {}, ptr {tmp}, i32 0, i32 {}",
                view_ty(t, v),
                j + 1
            ));
            self.put(val, &p, pt);
        }
        CVal::Ptr {
            ptr: tmp,
            ty: value_ty(t).clone(),
        }
    }

    /// The address and type of a place: a variable, a field, `*p`, an
    /// element of a slice of data values.
    fn place(&mut self, e: &Expr) -> (String, TypeKind) {
        match &e.kind {
            ExprKind::Var(id) => match self.slots[&id.name].clone() {
                Slot::Data { ptr, ty } => (ptr, ty),
                // An array reached through a reference (a parameter, a
                // binding of an array payload): the array it names.
                Slot::Arr { ptr, .. } => (ptr, self.local_ty(&id.name).expect("a local")),
                _ => unreachable!("a scalar place has its own path"),
            },
            // `*b` of a `Box` is the place at its address; `*r` of a
            // reference (only a parameter is one) is the place it names.
            ExprKind::Deref(x) => {
                let (p, t) = self.place(x);
                let reference = matches!(&x.kind, ExprKind::Var(id)
                    if matches!(self.local_ty(&id.name), Some(TypeKind::Ref { .. })));
                match t {
                    TypeKind::Box(inner) if !reference => (self.unbox(&p), inner.kind),
                    t => (p, t),
                }
            }
            ExprKind::Ref { expr: x, .. } => self.place(x),
            ExprKind::Field { base, name } => {
                let (mut bp, mut bt) = self.place(base);
                while let TypeKind::Box(inner) = bt {
                    bp = self.unbox(&bp);
                    bt = inner.kind;
                }
                let (k, ft) = self.field_of(&bt, &name.name);
                (self.field_ptr(&bp, &bt, k), ft)
            }
            ExprKind::Index { base, index } if !matches!(base.kind, ExprKind::Var(_)) => {
                // An element of an array or `Vec` field.
                let (bp, bt) = self.place(base);
                let (buf, len, el) = match value_ty(&bt).clone() {
                    TypeKind::Array(el, n) => (bp, n.to_string(), el.kind),
                    TypeKind::Vec(el) => {
                        let (b, l) = self.vec_view(&bp);
                        (b, l, el.kind)
                    }
                    _ => unreachable!("indexing an array or Vec field"),
                };
                let i = self.expr(index).imm();
                let p = self.data_elem(e, &buf, &len, &i, &el);
                (p, el)
            }
            ExprKind::Index { base, index } => {
                let ExprKind::Var(id) = &base.kind else {
                    unreachable!("indexing a named slice")
                };
                let (ptr, len, ety) = match self.slots[&id.name].clone() {
                    Slot::Arr { ptr, len, ety, .. } => (ptr, len, ety),
                    Slot::Data { ptr, ty } => {
                        let (b, l) = self.vec_view(&ptr);
                        (b, l, vec_elem(&ty))
                    }
                    Slot::Scalar { .. } => unreachable!(),
                };
                let i = self.expr(index).imm();
                let p = self.data_elem(e, &ptr, &len, &i, &ety);
                (p, ety)
            }
            _ => unreachable!("not a place"),
        }
    }

    /// Address of element `i` of a slice of data values (bounds-checked
    /// unless proved).
    fn data_elem(&mut self, e: &Expr, ptr: &str, len: &str, i: &str, ety: &TypeKind) -> String {
        let note = if self.proved("E0805", e) {
            " ; proved E0805"
        } else {
            let c = self.t();
            self.emit(format!("{c} = icmp ult i64 {i}, {len}"));
            self.check(&c, "index may be out of bounds");
            ""
        };
        let p = self.t();
        self.emit(format!(
            "{p} = getelementptr inbounds {}, ptr {ptr}, i64 {i}{note}",
            mem_ty(ety)
        ));
        p
    }

    /// A `match`: the tag selects the arm; each binding is a copy of its
    /// payload position; the arms' values meet in one slot. A `match` that
    /// moves its scrutinee (`MoveInfo::consumed`) drops the owned payloads
    /// an arm does not bind at its start, and the bindings still owned at
    /// its end; one that only reads a temporary drops it afterwards.
    fn match_expr(&mut self, e: &Expr, scrut: &Expr, arms: &[Arm]) -> CVal {
        let rt = self.ty(e);
        let slot = self.result_slot(&rt);
        let sv = self.expr(scrut);
        let CVal::Ptr { ptr: sp, ty: st } = sv.clone() else {
            unreachable!("match on an enum value")
        };
        let info = self.t.moves.get(&self.base);
        let consumed =
            info.is_some_and(|m| m.consumed.contains(&(e.span.file, e.span.lo, e.span.hi)));
        if !consumed {
            self.read_temp(scrut, &sv, &st);
        }
        let vs = enum_variants(&st, self.t).expect("match on an enum");
        let tagp = self.field_ptr(&sp, &st, 0);
        let tag = self.t();
        self.emit(format!("{tag} = load i64, ptr {tagp}"));
        let labels: Vec<String> = arms.iter().map(|_| self.l("arm")).collect();
        let end = self.l("endmatch");
        let cases: Vec<String> = arms
            .iter()
            .zip(&labels)
            .map(|(a, l)| {
                let v = &a.pat.path.last().unwrap().name;
                let k = vs.iter().position(|(n, _)| n == v).expect("checked arm");
                format!("i64 {k}, label %{l}")
            })
            .collect();
        self.emit(format!(
            "switch i64 {tag}, label %{} [ {} ]",
            labels.last().unwrap(),
            cases.join(" ")
        ));
        for (a, l) in arms.iter().zip(&labels) {
            self.block(l);
            let v = a.pat.path.last().unwrap().name.clone();
            let ps = vs.iter().find(|(n, _)| *n == v).unwrap().1.clone();
            let mark = self.backs.len();
            for (j, (b, pt)) in a.pat.binds.iter().zip(&ps).enumerate() {
                let bound = b.is_some();
                if !bound && !(consumed && crate::check::is_move(pt, &self.t.adts)) {
                    continue;
                }
                let fp = self.t();
                self.emit(format!(
                    "{fp} = getelementptr inbounds {}, ptr {sp}, i32 0, i32 {}",
                    view_ty(&st, &v),
                    j + 1
                ));
                match b {
                    // A binding of a `&mut` match (ADR-0055) is the payload's
                    // place; a scalar is read into a register slot and
                    // written back at the end of the arm and wherever
                    // control leaves it.
                    Some(id)
                        if *value_ty(pt) != TypeKind::Unit
                            && matches!(
                                self.local_ty(&id.name),
                                Some(TypeKind::Ref { mutable: true, .. })
                            ) =>
                    {
                        let slot = match value_ty(pt).clone() {
                            t if is_mem(&t) => Slot::Data { ptr: fp, ty: t },
                            TypeKind::Array(e, n) => Slot::Arr {
                                ptr: fp,
                                len: n.to_string(),
                                elem: elem_kind(&e.kind),
                                ety: e.kind.clone(),
                            },
                            t => {
                                let lt = llty(&t);
                                let tmp = self.alloca(lt);
                                let x = self.load_mem(&fp, &t);
                                self.emit(format!("store {lt} {x}, ptr {tmp}"));
                                self.backs.push((tmp.clone(), fp, t));
                                Slot::Scalar { ptr: tmp, ty: lt }
                            }
                        };
                        self.slots.insert(id.name.clone(), slot);
                    }
                    Some(id) => self.bind(&id.name, &fp, pt),
                    None => self.drop_at(&fp, pt),
                }
            }
            let v = self.region(|g| g.expr(&a.body));
            self.write_backs(mark);
            self.backs.truncate(mark);
            self.store_result(&slot, v, &rt);
            let owned = self
                .t
                .moves
                .get(&self.base)
                .and_then(|m| {
                    m.arm_drops
                        .get(&(a.body.span.file, a.body.span.lo, a.body.span.hi))
                })
                .cloned()
                .unwrap_or_default();
            for n in owned {
                // A path: the binding, or a field it still owns after
                // another was moved out.
                if n.contains('.') {
                    self.drop_path(&n);
                } else if let Some(Slot::Data { ptr, ty }) = self.slots.get(&n).cloned() {
                    self.drop_at(&ptr, &ty);
                }
            }
            self.drop_branch(a.body.span);
            self.emit(format!("br label %{end}"));
        }
        self.block(&end);
        self.load_result(slot, &rt)
    }

    /// A new local `name` holding a copy of the value of type `t` at `src`.
    fn bind(&mut self, name: &str, src: &str, t: &TypeKind) {
        // `()` has no bits to keep: `Ok(u)` of `Result<(), E>` (the result
        // of `std::fs::write`, ADR-0091) binds nothing, and reading `u` is
        // the unit value.
        if *value_ty(t) == TypeKind::Unit {
            return;
        }
        let slot = match value_ty(t) {
            t if is_mem(t) => {
                let ptr = self.temp(t);
                self.copy(&ptr, src, t);
                Slot::Data {
                    ptr,
                    ty: value_ty(t).clone(),
                }
            }
            TypeKind::Array(e, n) => {
                let ptr = self.temp(t);
                self.copy(&ptr, src, t);
                Slot::Arr {
                    ptr,
                    len: n.to_string(),
                    elem: elem_kind(&e.kind),
                    ety: e.kind.clone(),
                }
            }
            s => {
                let s = s.clone();
                let v = self.load_mem(src, &s);
                let lt = llty(&s);
                let ptr = self.alloca(lt);
                self.emit(format!("store {lt} {v}, ptr {ptr}"));
                Slot::Scalar { ptr, ty: lt }
            }
        };
        self.slots.insert(name.to_string(), slot);
    }

    /// Where branches of an `if` or `match` of type `t` leave their value.
    fn result_slot(&mut self, t: &TypeKind) -> Option<String> {
        match t {
            TypeKind::Unit | TypeKind::Error => None,
            // A reference to a value in memory is its address: a copy
            // would be dropped here and again by its owner.
            t if is_mem_ref(t) => Some(self.alloca("ptr")),
            // An array is in memory too (the value of a `loop` or a `match`).
            t if is_mem(t) || matches!(t, TypeKind::Array(..)) => Some(self.temp(t)),
            // A reference to a slice or to text: its address and length.
            t if is_fat(t) => Some(self.alloca("{ ptr, i64 }")),
            // A reference to a scalar is read as the scalar.
            t => Some(self.alloca(llty(value_ty(t)))),
        }
    }

    fn store_result(&mut self, slot: &Option<String>, v: CVal, t: &TypeKind) {
        match slot {
            _ if matches!(v, CVal::Never) => {}
            Some(s) if is_mem_ref(t) => {
                if let CVal::Ptr { ptr, .. } = v {
                    self.emit(format!("store ptr {ptr}, ptr {s}"));
                }
            }
            Some(s) if is_mem(t) || matches!(t, TypeKind::Array(..)) => self.put(v, s, t),
            Some(s) if is_fat(t) => {
                if let CVal::Arr { ptr, len } = v {
                    let at = self.fat_len(s);
                    self.emit(format!("store ptr {ptr}, ptr {s}"));
                    self.emit(format!("store i64 {len}, ptr {at}"));
                }
            }
            Some(s) => self.emit(format!("store {} {}, ptr {s}", llty(value_ty(t)), v.imm())),
            None => {}
        }
    }

    /// Where the length of the fat reference at `slot` is.
    fn fat_len(&mut self, slot: &str) -> String {
        let at = self.t();
        self.emit(format!(
            "{at} = getelementptr {{ ptr, i64 }}, ptr {slot}, i32 0, i32 1"
        ));
        at
    }

    fn load_result(&mut self, slot: Option<String>, t: &TypeKind) -> CVal {
        match (slot, t) {
            (Some(s), TypeKind::Array(_, n)) => CVal::Arr {
                ptr: s,
                len: n.to_string(),
            },
            (Some(s), t) if is_mem_ref(t) => {
                let ptr = self.t();
                self.emit(format!("{ptr} = load ptr, ptr {s}"));
                CVal::Ptr {
                    ptr,
                    ty: value_ty(t).clone(),
                }
            }
            (Some(s), t) if is_fat(t) => {
                let (ptr, len) = (self.t(), self.t());
                let at = self.fat_len(&s);
                self.emit(format!("{ptr} = load ptr, ptr {s}"));
                self.emit(format!("{len} = load i64, ptr {at}"));
                CVal::Arr { ptr, len }
            }
            (slot, _) => self.load_scalar_result(slot, t),
        }
    }

    fn load_scalar_result(&mut self, slot: Option<String>, t: &TypeKind) -> CVal {
        match slot {
            Some(s) if is_mem(t) => CVal::Ptr {
                ptr: s,
                ty: value_ty(t).clone(),
            },
            Some(s) => {
                let r = self.t();
                self.emit(format!("{r} = load {}, ptr {s}", llty(value_ty(t))));
                CVal::Imm(r)
            }
            None => CVal::Unit,
        }
    }

    /// Whether the result is written to the caller's memory (a data or
    /// array result).
    fn ret_in_memory(&self) -> bool {
        is_mem(&self.ret) || matches!(self.ret, TypeKind::Array(..))
    }

    /// Returns `rv` from the function.
    fn emit_return(&mut self, rv: CVal) {
        if self.ret_in_memory() {
            let t = self.ret.clone();
            self.put(rv, "%\"ret.out\"", &t);
            self.emit("ret void");
            return;
        }
        match llty(&self.ret) {
            "void" => self.emit("ret void"),
            ret => {
                let v = rv.imm();
                self.emit(format!("ret {ret} {v}"));
            }
        }
    }

    /// `return e` (ADR-0049 §4, §5): the owned temporaries of the regions
    /// around it and the locals the move check left owned on this exit are
    /// dropped, then the function returns; what follows is unreachable.
    /// Writes the scalar bindings of the `&mut` match arms entered since
    /// `from` back to their payloads.
    fn write_backs(&mut self, from: usize) {
        let backs = self.backs[from..].to_vec();
        for (tmp, fp, t) in backs {
            let x = self.t();
            self.emit(format!("{x} = load {}, ptr {tmp}", llty(&t)));
            self.put(CVal::Imm(x), &fp, &t);
        }
    }

    fn return_expr(&mut self, e: &Expr, x: Option<&Expr>) -> CVal {
        let v = match x {
            Some(x) => self.expr(x),
            None => CVal::Unit,
        };
        self.write_backs(0);
        // The value may point into a buffer dropped here.
        let v = self.detach(v);
        for (h, t) in self.pending.clone() {
            self.drop_at(&h, &t);
        }
        let exits = self
            .t
            .moves
            .get(&self.base)
            .and_then(|m| m.exits.get(&(e.span.file, e.span.lo, e.span.hi)))
            .cloned()
            .unwrap_or_default();
        for p in exits {
            self.drop_path(&p);
        }
        self.emit_return(v);
        let after = self.l("after_return");
        self.block(&after);
        CVal::Never
    }

    /// `x?` (ADR-0049 §5): a tag test; on `None`/`Err` the function
    /// returns `None`/`Err(e)` with the operand's error moved into it, after
    /// the drops of a `return` here; otherwise the value is the payload.
    fn try_expr(&mut self, e: &Expr, x: &Expr) -> CVal {
        let sv = self.expr(x);
        let CVal::Ptr { ptr: sp, ty: st } = sv.clone() else {
            // The operand does not finish (`return`): neither does `?`.
            return CVal::Never;
        };
        let consumed = self
            .t
            .moves
            .get(&self.base)
            .is_some_and(|m| m.consumed.contains(&(e.span.file, e.span.lo, e.span.hi)));
        if !consumed {
            self.read_temp(x, &sv, &st);
        }
        let (ok, bad) = crate::check::try_variants(&st).expect("checked `?`");
        let vs = enum_variants(&st, self.t).expect("an `Option` or a `Result`");
        let k_ok = vs.iter().position(|(n, _)| n == ok).expect("variant");
        let tagp = self.field_ptr(&sp, &st, 0);
        let tag = self.t();
        self.emit(format!("{tag} = load i64, ptr {tagp}"));
        let is_ok = self.t();
        self.emit(format!("{is_ok} = icmp eq i64 {tag}, {k_ok}"));
        let (ok_l, bad_l) = (self.l("try_ok"), self.l("try_out"));
        self.emit(format!("br i1 {is_ok}, label %{ok_l}, label %{bad_l}"));
        // The returned `None` / `Err(e)`.
        self.block(&bad_l);
        let rt = self.ret.clone();
        let rvs = enum_variants(&rt, self.t).expect("an `Option` or a `Result` result");
        let k_bad = rvs.iter().position(|(n, _)| n == bad).expect("variant");
        let out = self.temp(&rt);
        let out_tag = self.field_ptr(&out, &rt, 0);
        self.emit(format!("store i64 {k_bad}, ptr {out_tag}"));
        if let Some((_, ps)) = vs.iter().find(|(n, _)| n == bad)
            && let [pt] = ps.as_slice()
        {
            let (src, dst) = (self.t(), self.t());
            self.emit(format!(
                "{src} = getelementptr inbounds {}, ptr {sp}, i32 0, i32 1",
                view_ty(&st, bad)
            ));
            self.emit(format!(
                "{dst} = getelementptr inbounds {}, ptr {out}, i32 0, i32 1",
                view_ty(&rt, bad)
            ));
            self.copy(&dst, &src, pt);
        }
        self.write_backs(0);
        for (h, t) in self.pending.clone() {
            self.drop_at(&h, &t);
        }
        let exits = self
            .t
            .moves
            .get(&self.base)
            .and_then(|m| m.exits.get(&(e.span.file, e.span.lo, e.span.hi)))
            .cloned()
            .unwrap_or_default();
        for p in exits {
            self.drop_path(&p);
        }
        self.emit_return(CVal::Ptr { ptr: out, ty: rt });
        // The payload.
        self.block(&ok_l);
        let pt = vs[k_ok].1[0].clone();
        let fp = self.t();
        self.emit(format!(
            "{fp} = getelementptr inbounds {}, ptr {sp}, i32 0, i32 1",
            view_ty(&st, ok)
        ));
        match value_ty(&pt).clone() {
            t if is_mem(&t) => {
                let tmp = self.temp(&t);
                self.copy(&tmp, &fp, &t);
                CVal::Ptr { ptr: tmp, ty: t }
            }
            TypeKind::Array(_, n) => {
                let tmp = self.temp(&pt);
                self.copy(&tmp, &fp, &pt);
                CVal::Arr {
                    ptr: tmp,
                    len: n.to_string(),
                }
            }
            t => CVal::Imm(self.load_mem(&fp, &t)),
        }
    }

    /// A `loop` (ADR-0049 §5): its value is the `break e` that leaves it.
    fn loop_expr(&mut self, e: &Expr, label: &Option<Ident>, body: &Block) -> CVal {
        let ty = self.ty(e);
        let slot = if ty == TypeKind::Never {
            None
        } else {
            self.result_slot(&ty)
        };
        let head = self.l("loop");
        let end = self.l("endloop");
        self.emit(format!("br label %{head}"));
        self.block(&head);
        self.loops.push(GLoop {
            label: label.as_ref().map(|l| l.name.clone()),
            head: head.clone(),
            end: end.clone(),
            mark: self.pending.len(),
            backs: self.backs.len(),
            slot: slot.clone(),
            ty: ty.clone(),
        });
        self.block_expr(body);
        self.loops.pop();
        self.emit(format!("br label %{head}"));
        self.block(&end);
        if ty == TypeKind::Never {
            return CVal::Never;
        }
        self.load_result(slot, &ty)
    }

    /// `break` / `continue` (ADR-0049 §4, §5): the temporaries of the
    /// regions inside the loop and the locals the move check left owned on
    /// this exit are dropped, then control goes to the loop's end or head.
    fn jump(&mut self, e: &Expr, label: &Option<Ident>, value: Option<&Expr>, brk: bool) -> CVal {
        let k = match label {
            Some(l) => self
                .loops
                .iter()
                .rposition(|c| c.label.as_deref() == Some(l.name.as_str()))
                .expect("checked label"),
            None => self.loops.len() - 1,
        };
        let v = match value {
            Some(x) => self.expr(x),
            None => CVal::Unit,
        };
        let v = self.detach(v);
        if let (Some(slot), true) = (self.loops[k].slot.clone(), brk) {
            let ty = self.loops[k].ty.clone();
            self.store_result(&Some(slot), v, &ty);
        }
        self.write_backs(self.loops[k].backs);
        let inside: Vec<(String, TypeKind)> = self.pending[self.loops[k].mark..].to_vec();
        for (h, t) in inside {
            self.drop_at(&h, &t);
        }
        let exits = self
            .t
            .moves
            .get(&self.base)
            .and_then(|m| m.exits.get(&(e.span.file, e.span.lo, e.span.hi)))
            .cloned()
            .unwrap_or_default();
        for p in exits {
            self.drop_path(&p);
        }
        let target = if brk {
            self.loops[k].end.clone()
        } else {
            self.loops[k].head.clone()
        };
        self.emit(format!("br label %{target}"));
        let after = self.l("after_jump");
        self.block(&after);
        CVal::Never
    }

    // ---------- expressions ----------

    /// A constant byte string: the global holding `v` and its length.
    fn byte_const(&mut self, v: &[u8]) -> CVal {
        let name = format!("@\"{}.bytes.{}\"", self.path, self.globals.lines().count());
        let body: String = v.iter().map(|b| format!("\\{b:02X}")).collect();
        let _ = writeln!(
            self.globals,
            "{name} = private unnamed_addr constant [{} x i8] c\"{body}\", align 1",
            v.len()
        );
        CVal::Arr {
            ptr: name,
            len: v.len().to_string(),
        }
    }

    /// A block, an `if` or a `match` of type `!` does not finish, so it
    /// stands for any value, whatever its form left (a block's unit, the
    /// slot of an `if` whose branches both return).
    fn expr(&mut self, e: &Expr) -> CVal {
        let v = self.expr_in(e);
        let forms = matches!(
            e.kind,
            ExprKind::Block(_) | ExprKind::If { .. } | ExprKind::Match { .. }
        );
        if forms && self.ty(e) == TypeKind::Never {
            return CVal::Never;
        }
        v
    }

    fn expr_in(&mut self, e: &Expr) -> CVal {
        match &e.kind {
            ExprKind::Closure(_) => unreachable!("lowered before checking"),
            ExprKind::Range { .. } => unreachable!("only as `copy_within`'s argument (E0435)"),
            ExprKind::Return(x) => self.return_expr(e, x.as_deref()),
            ExprKind::Try(x) => self.try_expr(e, x),
            ExprKind::Loop { label, body, .. } => self.loop_expr(e, label, body),
            ExprKind::Break { label, value } => self.jump(e, label, value.as_deref(), true),
            ExprKind::Continue { label } => self.jump(e, label, None, false),
            ExprKind::Int(v, _) => CVal::Imm(v.to_string()),
            ExprKind::Float(b) => CVal::Imm(f64_const(*b)),
            ExprKind::ByteLit(v) => CVal::Imm(v.to_string()),
            ExprKind::ByteStr(v) => self.byte_const(v),
            // A `&str` is its UTF-8 bytes (ADR-0050 §4).
            ExprKind::StrLit(t) => self.byte_const(t.as_bytes()),
            ExprKind::CharLit(c) => CVal::Imm(c.to_string()),
            ExprKind::Bool(b) => CVal::Imm(b.to_string()),
            ExprKind::Unit => CVal::Unit,
            ExprKind::Var(_) if self.ty(e) == TypeKind::Unit => CVal::Unit,
            ExprKind::Deref(x)
                if matches!(x.kind, ExprKind::Var(_)) && self.ty(e) == TypeKind::Unit =>
            {
                CVal::Unit
            }
            ExprKind::Var(id) if id.name == "None" && !self.slots.contains_key("None") => {
                let t = self.ty(e);
                self.variant(&t, "None", &[])
            }
            ExprKind::Var(id) => match self.slots[&id.name].clone() {
                Slot::Scalar { ptr, ty } => {
                    let r = self.t();
                    self.emit(format!("{r} = load {ty}, ptr {ptr}"));
                    CVal::Imm(r)
                }
                Slot::Arr { ptr, len, .. } => CVal::Arr { ptr, len },
                Slot::Data { ptr, ty } => CVal::Ptr { ptr, ty },
            },
            // `f64` negation flips the sign bit (`-0.0` included).
            ExprKind::Unary(UnOp::Neg, x) if self.ty(x) == TypeKind::F64 => {
                if let ExprKind::Float(b) = x.kind {
                    return CVal::Imm(f64_const(b ^ (1u64 << 63)));
                }
                let v = self.expr(x).imm();
                let r = self.t();
                self.emit(format!("{r} = fneg double {v}"));
                CVal::Imm(r)
            }
            ExprKind::Unary(UnOp::Neg, x) => {
                if let ExprKind::Int(v, _) = x.kind {
                    return CVal::Imm(format!("-{v}"));
                }
                let v = self.expr(x).imm();
                match self.ty(e).int().filter(|i| i.bits() < 64) {
                    Some(i) => self.narrow_arith(e, "sub", "0", &v, i),
                    None => self.arith(e, "sub", "0", &v, true),
                }
            }
            ExprKind::Unary(UnOp::Not, x) => {
                let v = self.expr(x).imm();
                let r = self.t();
                match self.ty(x).int() {
                    // Flipping every bit keeps a sign-extended value
                    // sign-extended; an unsigned one flips its own width.
                    Some(i) if i.signed() => self.emit(format!("{r} = xor i64 {v}, -1")),
                    Some(i) => self.emit(format!("{r} = xor i64 {v}, {}", i.max_value())),
                    None => self.emit(format!("{r} = xor i1 {v}, true")),
                }
                CVal::Imm(r)
            }
            ExprKind::Binary(op @ (BinOp::And | BinOp::Or), l, r) => {
                let slot = self.alloca("i1");
                let lv = self.expr(l).imm();
                self.emit(format!("store i1 {lv}, ptr {slot}"));
                let rhs = self.l("rhs");
                let end = self.l("sc");
                if *op == BinOp::And {
                    self.emit(format!("br i1 {lv}, label %{rhs}, label %{end}"));
                } else {
                    self.emit(format!("br i1 {lv}, label %{end}, label %{rhs}"));
                }
                self.block(&rhs);
                let rv = self.region(|g| g.expr(r)).imm();
                self.emit(format!("store i1 {rv}, ptr {slot}"));
                self.emit(format!("br label %{end}"));
                self.block(&end);
                let out = self.t();
                self.emit(format!("{out} = load i1, ptr {slot}"));
                CVal::Imm(out)
            }
            // IEEE 754 with rounding to nearest even (ADR-0061 §6): no
            // fast-math flags, no `contract`; ordered comparisons, `une` for
            // `!=` (true when either side is NaN).
            ExprKind::Binary(op, l, r)
                if op.is_cmp() && (self.is_text_expr(l) || self.is_text_expr(r)) =>
            {
                self.text_cmp(*op, l, r)
            }
            ExprKind::Binary(op, l, r) if self.ty(l) == TypeKind::F64 => {
                let a = self.expr(l).imm();
                let b = self.expr(r).imm();
                let (inst, pred) = match op {
                    BinOp::Add => ("fadd", None),
                    BinOp::Sub => ("fsub", None),
                    BinOp::Mul => ("fmul", None),
                    BinOp::Div => ("fdiv", None),
                    BinOp::Eq => ("fcmp", Some("oeq")),
                    BinOp::Ne => ("fcmp", Some("une")),
                    BinOp::Lt => ("fcmp", Some("olt")),
                    BinOp::Le => ("fcmp", Some("ole")),
                    BinOp::Gt => ("fcmp", Some("ogt")),
                    BinOp::Ge => ("fcmp", Some("oge")),
                    _ => unreachable!("the checker allows no other `f64` operation"),
                };
                let res = self.t();
                match pred {
                    Some(p) => self.emit(format!("{res} = fcmp {p} double {a}, {b}")),
                    None => self.emit(format!("{res} = {inst} double {a}, {b}")),
                }
                CVal::Imm(res)
            }
            ExprKind::Binary(op, l, r) => {
                let lt = self.ty(l);
                let signed = lt.is_signed();
                let a = self.expr(l).imm();
                let b = self.expr(r).imm();
                let ty = llty(&lt);
                let cmp = |o: BinOp| -> Option<&'static str> {
                    Some(match (o, signed) {
                        (BinOp::Eq, _) => "eq",
                        (BinOp::Ne, _) => "ne",
                        (BinOp::Lt, true) => "slt",
                        (BinOp::Lt, false) => "ult",
                        (BinOp::Le, true) => "sle",
                        (BinOp::Le, false) => "ule",
                        (BinOp::Gt, true) => "sgt",
                        (BinOp::Gt, false) => "ugt",
                        (BinOp::Ge, true) => "sge",
                        (BinOp::Ge, false) => "uge",
                        _ => return None,
                    })
                };
                if let Some(c) = cmp(*op) {
                    let res = self.t();
                    self.emit(format!("{res} = icmp {c} {ty} {a}, {b}"));
                    return CVal::Imm(res);
                }
                // `&`, `|`, `^` of two sign- or zero-extended values is
                // extended the same way: no range to check (ADR-0048 §5).
                if op.is_bit() {
                    let inst = match op {
                        BinOp::BitAnd => "and",
                        BinOp::BitOr => "or",
                        _ => "xor",
                    };
                    let res = self.t();
                    self.emit(format!("{res} = {inst} {ty} {a}, {b}"));
                    return CVal::Imm(res);
                }
                if op.is_shift() {
                    return self.shift(e, *op, lt.int().expect("integer operand"), &a, r, &b);
                }
                match op {
                    // Operands narrower than 64 bits never leave 64 bits:
                    // compute there, then the type's range is the obligation.
                    BinOp::Add | BinOp::Sub | BinOp::Mul
                        if lt.int().is_some_and(|i| i.bits() < 64) =>
                    {
                        let inst = match op {
                            BinOp::Add => "add",
                            BinOp::Sub => "sub",
                            _ => "mul",
                        };
                        self.narrow_arith(e, inst, &a, &b, lt.int().unwrap())
                    }
                    BinOp::Add => self.arith(e, "add", &a, &b, signed),
                    BinOp::Sub => self.arith(e, "sub", &a, &b, signed),
                    BinOp::Mul => self.arith(e, "mul", &a, &b, signed),
                    BinOp::Div | BinOp::Rem => {
                        if !self.proved("E0804", r) {
                            let c = self.t();
                            self.emit(format!("{c} = icmp ne i64 {b}, 0"));
                            self.check(&c, "divisor may be zero");
                        }
                        if signed && !self.proved("E0803", e) {
                            let i = lt.int().expect("integer operands");
                            let m = self.t();
                            let n = self.t();
                            let both = self.t();
                            let ok = self.t();
                            self.emit(format!("{m} = icmp eq i64 {a}, {}", i.min_value()));
                            self.emit(format!("{n} = icmp eq i64 {b}, -1"));
                            self.emit(format!("{both} = and i1 {m}, {n}"));
                            self.emit(format!("{ok} = xor i1 {both}, true"));
                            self.check(&ok, &format!("{}::MIN / -1", i.name()));
                        }
                        let inst = match (op, signed) {
                            (BinOp::Div, true) => "sdiv",
                            (BinOp::Div, false) => "udiv",
                            (_, true) => "srem",
                            _ => "urem",
                        };
                        let res = self.t();
                        let note = if self.proved("E0804", r) {
                            " ; proved E0804"
                        } else {
                            ""
                        };
                        self.emit(format!("{res} = {inst} i64 {a}, {b}{note}"));
                        CVal::Imm(res)
                    }
                    _ => unreachable!(),
                }
            }
            // `&s[a..b]` (ADR-0050 §2), `&v[a..b]` of integers.
            ExprKind::Index { base, index } if matches!(index.kind, ExprKind::Range { .. }) => {
                let ExprKind::Range { lo, hi, .. } = &index.kind else {
                    unreachable!("a range")
                };
                if self
                    .t
                    .text
                    .contains(&(base.span.file, base.span.lo, base.span.hi))
                {
                    self.str_slice(e, base, lo, hi)
                } else {
                    self.elem_slice(e, base, lo, hi)
                }
            }
            ExprKind::Index { base, index } if is_mem_elem(&self.ty(e)) => {
                let ety = self.ty(e);
                let CVal::Arr { ptr, len } = self.array_of(base) else {
                    unreachable!()
                };
                // A temporary array of owned elements, read here.
                let bt = self.ty(base);
                if matches!(bt, TypeKind::Array(..))
                    && self.fresh(base)
                    && crate::check::is_move(&bt, &self.t.adts)
                {
                    self.pending.push((ptr.clone(), bt));
                }
                let i = self.expr(index).imm();
                let p = self.data_elem(e, &ptr, &len, &i, &ety);
                self.read(&p, &ety)
            }
            ExprKind::Index { base, index } => {
                let (ptr, ty) = self.elem_ptr(e, base, index);
                if ptr == "undef" {
                    return CVal::Never;
                }
                CVal::Imm(self.load_elem(ty, &ptr))
            }
            // A conversion keeps the 64-bit value: the range check is the
            // sign bit (`i64` -> `u64`/`usize` and back), dropped when proved.
            ExprKind::Method { recv, name, .. } if crate::check::conv_call(recv).is_some() => {
                let (target, args) = crate::check::conv_call(recv).unwrap();
                let st = self.ty(&args[0]);
                let v = self.expr(&args[0]).imm();
                let needs = crate::check::conv_obligation(&st, &target);
                let ti = target.int().expect("integer target");
                let from_signed = st.is_signed();
                let in_range = |g: &mut Self| g.in_range_of(&v, from_signed, ti);
                if name.name == "unwrap" {
                    if needs && self.proved("E0815", e) {
                        self.emit("; proved E0815");
                    } else if needs {
                        let c = in_range(self);
                        self.check(&c, "conversion may be out of range");
                    }
                    return CVal::Imm(v);
                }
                let ok = if needs {
                    in_range(self)
                } else {
                    "true".to_string()
                };
                self.option(e, &ok, &v)
            }
            ExprKind::Method { recv, name, args } if name.name == "copy_within" => {
                self.copy_within(e, recv, args)
            }
            // Text (ADR-0050 §2); `len` and `clone` of a `String` are the
            // `Vec` ones.
            ExprKind::Method { recv, name, args }
                if self.is_text_expr(recv)
                    && matches!(
                        name.name.as_str(),
                        "push_str" | "push" | "as_str" | "as_bytes" | "is_char_boundary"
                    ) =>
            {
                self.text_method(recv, &name.name, args)
            }
            ExprKind::Method { recv, name, .. } if name.name == "len_utf8" => self.len_utf8(recv),
            // The built-in copy of a value that owns memory (ADR-0141);
            // a `Vec` of data values keeps its own path below.
            ExprKind::Method { recv, name, .. }
                if name.name == "clone"
                    && {
                        let t = self.ty(recv);
                        let v = value_ty(&t);
                        crate::check::is_move(v, &self.t.adts)
                            && !matches!(v, TypeKind::Vec(el) if !crate::check::is_move(&el.kind, &self.t.adts))
                    } =>
            {
                let t = value_ty(&self.ty(recv)).clone();
                let src = self.vec_hdr(recv);
                let dst = self.temp(&t);
                self.emit(format!(
                    "call void {}(ptr {dst}, ptr {src})",
                    clone_glue_name(&t)
                ));
                CVal::Ptr { ptr: dst, ty: t }
            }
            ExprKind::Method { recv, name, args } if is_vec(&self.ty(recv)) => {
                self.vec_method(e, recv, &name.name, args)
            }
            ExprKind::Method { recv, name, args } if *value_ty(&self.ty(recv)) == TypeKind::F64 => {
                let a = self.expr(recv).imm();
                let b = args.first().map(|x| self.expr(x).imm());
                self.f64_method(&name.name, &a, b.as_deref())
            }
            ExprKind::Method { recv, name, args } => {
                let rv = self.expr(recv);
                match name.name.as_str() {
                    "len" => match rv {
                        CVal::Arr { len, .. } => CVal::Imm(len),
                        CVal::Never => CVal::Never,
                        _ => unreachable!(),
                    },
                    // An integer's bytes: each byte is the
                    // register shifted right logically and truncated.
                    m @ ("to_be_bytes" | "to_le_bytes") => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = i.bits() / 8;
                        let a = rv.imm();
                        let ptr = self.alloca(&format!("[{n} x i8]"));
                        for k in 0..n {
                            let s = 8 * if m == "to_le_bytes" { k } else { n - 1 - k };
                            let v = if s == 0 {
                                a.clone()
                            } else {
                                let v = self.t();
                                self.emit(format!("{v} = lshr i64 {a}, {s}"));
                                v
                            };
                            let p = self.t();
                            self.emit(format!(
                                "{p} = getelementptr inbounds [{n} x i8], ptr {ptr}, i64 0, i64 {k}"
                            ));
                            self.store_elem("u8", &v, &p);
                        }
                        CVal::Arr {
                            ptr,
                            len: n.to_string(),
                        }
                    }
                    // `Some` of the wrapping shift exactly when the amount is
                    // below the width.
                    m @ ("checked_shl" | "checked_shr") => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = self.expr(&args[0]).imm();
                        let ok = self.t();
                        self.emit(format!("{ok} = icmp ult i64 {n}, {}", i.bits()));
                        let v = self.bit_method(
                            &m.replace("checked", "wrapping"),
                            i,
                            &rv.imm(),
                            Some(&n),
                        );
                        self.option(e, &ok, &v.imm())
                    }
                    "is_power_of_two" => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let c = self.bit_method("count_ones", i, &rv.imm(), None);
                        let r = self.t();
                        self.emit(format!("{r} = icmp eq i64 {}, 1", c.imm()));
                        CVal::Imm(r)
                    }
                    m if crate::check::bit_method_arity(m).is_some() => {
                        let i = self.ty(recv).int().expect("an integer method");
                        let n = args.first().map(|x| self.expr(x).imm());
                        self.bit_method(m, i, &rv.imm(), n.as_deref())
                    }
                    op => {
                        let b = self.expr(&args[0]).imm();
                        let rt = self.ty(recv);
                        let i = rt.int().expect("integer method");
                        let r = self.int_method(e, op, &rv.imm(), &b, i);
                        if i.bits() < 64 {
                            self.narrow_method(e, op, r, i)
                        } else {
                            r
                        }
                    }
                }
            }
            ExprKind::Call { path, args, .. }
                if path.len() == 2
                    && matches!(path[0].name.as_str(), "Vec" | "String")
                    && matches!(path[1].name.as_str(), "new" | "with_capacity") =>
            {
                self.vec_new(e, args)
            }
            ExprKind::Call { path, args, .. } if crate::check::text_builtin(path) => {
                match path[1].name.as_str() {
                    "from" => self.string_from(e, &args[0]),
                    "from_utf8" => self.string_from_utf8(e, &args[0]),
                    _ => self.char_from_u32(e, &args[0]),
                }
            }
            // `u32::from(c)` of a `char`: its scalar value (the checker
            // allows `u32::from` only for a `char`, E0212).
            ExprKind::Call { path, args, .. }
                if path.len() == 2 && path[0].name == "u32" && path[1].name == "from" =>
            {
                self.expr(&args[0])
            }
            ExprKind::Call { path, args, .. } if crate::check::is_box_new(path) => {
                self.box_new(e, args)
            }
            ExprKind::Call { path, args, .. } if crate::check::is_f64_from(path) => {
                self.f64_from(e, &args[0])
            }
            // An integer from its bytes: each byte loaded,
            // shifted to its place and or-ed in; a narrow signed type is the
            // sign extension of its `w` bits.
            ExprKind::Call { path, args, .. } if crate::check::from_bytes_call(path).is_some() => {
                let (i, le) = crate::check::from_bytes_call(path).expect("a byte conversion");
                let ptr = match self.expr(&args[0]) {
                    CVal::Arr { ptr, .. } => ptr,
                    // The argument does not finish (`return`): neither
                    // does the conversion.
                    CVal::Never => return CVal::Never,
                    _ => unreachable!("bytes are an array"),
                };
                let (w, n) = (i.bits(), i.bits() / 8);
                let mut acc = "0".to_string();
                for k in 0..n {
                    let s = 8 * if le { k } else { n - 1 - k };
                    let p = self.t();
                    self.emit(format!(
                        "{p} = getelementptr inbounds [{n} x i8], ptr {ptr}, i64 0, i64 {k}"
                    ));
                    let b = self.load_elem("u8", &p);
                    let b = if s == 0 {
                        b
                    } else {
                        let t = self.t();
                        self.emit(format!("{t} = shl i64 {b}, {s}"));
                        t
                    };
                    let r = self.t();
                    self.emit(format!("{r} = or i64 {acc}, {b}"));
                    acc = r;
                }
                if i.signed() && w < 64 {
                    let (t, x) = (self.t(), self.t());
                    self.emit(format!("{t} = trunc i64 {acc} to i{w}"));
                    self.emit(format!("{x} = sext i{w} {t} to i64"));
                    acc = x;
                }
                CVal::Imm(acc)
            }
            ExprKind::Call { path, args, .. } if crate::check::mem_op(path).is_some() => {
                self.mem_call(crate::check::mem_op(path).expect("checked"), args)
            }
            ExprKind::Call { path, args, .. } if self.is_variant(path) => {
                let t = self.ty(e);
                self.variant(&t, &path.last().unwrap().name, args)
            }
            ExprKind::Call { path, args, .. } => self.call(path, args, e),
            ExprKind::If { cond, then, els } if matches!(self.ty(e), TypeKind::Array(..)) => {
                // An array-valued `if`: each branch copies its array into
                // one buffer.
                let TypeKind::Array(el, n) = self.ty(e) else {
                    unreachable!()
                };
                let elem = elem_kind(&el.kind);
                // Elements in memory (arrays, structs, enums) have the
                // size of their type, not of a scalar.
                let whole = is_mem_elem(&el.kind).then(|| self.ty(e));
                let buf = match &whole {
                    Some(t) => self.temp(t),
                    None => self.alloca(&format!("[{n} x {}]", mem(elem))),
                };
                let bytes = n * width(elem);
                let c = self.cond(cond);
                let lt = self.l("then");
                let le = self.l("else");
                let end = self.l("endif");
                self.emit(format!("br i1 {c}, label %{lt}, label %{le}"));
                for (label, branch) in [(lt, Some(then)), (le, None)] {
                    self.block(&label);
                    let v = match branch {
                        Some(b) => self.block_expr(b),
                        None => self.expr(els.as_ref().expect("array `if` has an else")),
                    };
                    if let Some(t) = &whole {
                        self.put(v, &buf, t);
                    } else if let CVal::Arr { ptr: src, .. } = v {
                        self.emit(format!(
                            "call void @llvm.memcpy.p0.p0.i64(ptr {buf}, ptr {src}, i64 {bytes}, i1 false)"
                        ));
                    }
                    match branch {
                        Some(b) => self.drop_branch(b.span),
                        None => {
                            self.drop_branch(els.as_ref().expect("array `if` has an else").span)
                        }
                    }
                    self.emit(format!("br label %{end}"));
                }
                self.block(&end);
                CVal::Arr {
                    ptr: buf,
                    len: n.to_string(),
                }
            }
            ExprKind::If { cond, then, els } => {
                let ty = self.ty(e);
                let slot = self.result_slot(&ty);
                let c = self.cond(cond);
                let lt = self.l("then");
                let le = self.l("else");
                let end = self.l("endif");
                self.emit(format!("br i1 {c}, label %{lt}, label %{le}"));
                self.block(&lt);
                let tv = self.block_expr(then);
                self.store_result(&slot, tv, &ty);
                self.drop_branch(then.span);
                self.emit(format!("br label %{end}"));
                self.block(&le);
                if let Some(x) = els {
                    let ev = self.expr(x);
                    self.store_result(&slot, ev, &ty);
                    self.drop_branch(x.span);
                }
                self.emit(format!("br label %{end}"));
                self.block(&end);
                self.load_result(slot, &ty)
            }
            ExprKind::Block(b) => self.block_expr(b),
            // `&f()`: the temporary lives to the end of the region.
            ExprKind::Ref { expr, .. } => {
                let v = self.expr(expr);
                let t = self.ty(expr);
                self.read_temp(expr, &v, value_ty(&t));
                v
            }
            ExprKind::Array(_) | ExprKind::Repeat { .. } if matches!(&self.ty(e), TypeKind::Array(el, _) if is_mem_elem(&el.kind)) =>
            {
                let ty = self.ty(e);
                let ptr = self.temp(&ty);
                self.init_data_array(e, &ptr, &ty);
                let TypeKind::Array(_, n) = ty else {
                    unreachable!()
                };
                CVal::Arr {
                    ptr,
                    len: n.to_string(),
                }
            }
            ExprKind::Array(_) | ExprKind::Repeat { .. } => {
                let ty = self.ty(e);
                let TypeKind::Array(el, n) = &ty else {
                    unreachable!()
                };
                // Elements that never arrive: their code is written and no
                // array is. An empty literal has no element to wait for.
                match &e.kind {
                    ExprKind::Array(items) if el.kind == TypeKind::Never && !items.is_empty() => {
                        items.iter().for_each(|it| drop(self.expr(it)));
                        return CVal::Never;
                    }
                    ExprKind::Repeat { value, .. } if el.kind == TypeKind::Never => {
                        self.expr(value);
                        return CVal::Never;
                    }
                    _ => {}
                }
                let elem = elem_kind(&el.kind);
                let ptr = self.alloca(&format!("[{n} x {}]", mem(elem)));
                self.init_array(e, &ptr, elem);
                CVal::Arr {
                    ptr,
                    len: n.to_string(),
                }
            }
            ExprKind::Old(_) | ExprKind::Quant { .. } | ExprKind::Trigger(_) | ExprKind::Error => {
                unreachable!("specification construct in executable code")
            }
            // Fields are evaluated and copied in the written order.
            ExprKind::StructLit { fields, .. } => {
                let t = self.ty(e);
                let tmp = self.temp(&t);
                for (n, x) in fields {
                    let v = self.expr(x);
                    let (k, ft) = self.field_of(&t, &n.name);
                    let p = self.field_ptr(&tmp, &t, k);
                    self.put(v, &p, &ft);
                }
                CVal::Ptr { ptr: tmp, ty: t }
            }
            // Fields project through `Box`es (ADR-0047 §1).
            ExprKind::Field { base, name } => {
                let bv = self.expr(base);
                let CVal::Ptr { mut ptr, mut ty } = bv.clone() else {
                    unreachable!("field of a struct value")
                };
                let temp = self.read_temp(base, &bv, &ty);
                while let TypeKind::Box(inner) = ty {
                    ptr = self.unbox(&ptr);
                    ty = inner.kind;
                }
                let (k, ft) = self.field_of(&ty, &name.name);
                let p = self.field_ptr(&ptr, &ty, k);
                let v = self.read(&p, &ft);
                if temp { self.keep(v, &ft) } else { v }
            }
            // `*b` of a `Box`: the value at its address.
            ExprKind::Deref(x) if matches!(self.ty(x), TypeKind::Box(_)) => {
                let bv = self.expr(x);
                let CVal::Ptr { ptr, ty } = bv.clone() else {
                    unreachable!("a Box value")
                };
                let temp = self.read_temp(x, &bv, &ty);
                let TypeKind::Box(inner) = ty else {
                    unreachable!("a Box value")
                };
                let h = self.unbox(&ptr);
                let v = self.read(&h, &inner.kind);
                if temp { self.keep(v, &inner.kind) } else { v }
            }
            // A reference denotes its value (references are second-class).
            ExprKind::Deref(x) => self.expr(x),
            ExprKind::Path(segs) if crate::check::int_const(segs).is_some() => CVal::Imm(
                crate::check::int_const(segs)
                    .expect("checked")
                    .1
                    .to_string(),
            ),
            ExprKind::Path(segs) if crate::check::f64_const(segs).is_some() => {
                CVal::Imm(f64_const(crate::check::f64_const(segs).expect("checked")))
            }
            ExprKind::Path(segs) => {
                let t = self.ty(e);
                self.variant(&t, &segs.last().unwrap().name, &[])
            }
            ExprKind::Match { scrut, arms } => self.match_expr(e, scrut, arms),
        }
    }

    // ---------- Vec (ADR-0031 §4) ----------

    /// The buffer and length of the `Vec` header at `hdr`, read now (a
    /// `push` may move the buffer).
    fn vec_view(&mut self, hdr: &str) -> (String, String) {
        let buf = self.t();
        self.emit(format!("{buf} = load ptr, ptr {hdr}"));
        let lp = self.vec_field(hdr, 1);
        let len = self.t();
        self.emit(format!("{len} = load i64, ptr {lp}"));
        (buf, len)
    }

    fn vec_field(&mut self, hdr: &str, k: u32) -> String {
        let p = self.t();
        self.emit(format!(
            "{p} = getelementptr inbounds %bmb.vec, ptr {hdr}, i32 0, i32 {k}"
        ));
        p
    }

    /// An array or slice value, or the elements of a `Vec` (a temporary
    /// `Vec` is freed when the region ends).
    fn array_of(&mut self, base: &Expr) -> CVal {
        if !is_vec(&self.ty(base)) && !self.vec_var(base) {
            return self.expr(base);
        }
        let hdr = self.vec_hdr(base);
        let (ptr, len) = self.vec_view(&hdr);
        CVal::Arr { ptr, len }
    }

    /// Whether `e` names a `Vec` local or parameter (assignment targets have
    /// no recorded type).
    fn vec_var(&self, e: &Expr) -> bool {
        matches!(&e.kind, ExprKind::Var(id)
            if matches!(self.slots.get(&id.name), Some(Slot::Data { ty, .. }) if is_vec(ty)))
    }

    /// The header of a `Vec` expression that is read, not moved: a place's
    /// own header, or a temporary freed when the region ends.
    fn vec_hdr(&mut self, e: &Expr) -> String {
        let CVal::Ptr { ptr, .. } = self.expr(e) else {
            unreachable!("a Vec value")
        };
        if self.fresh(e) {
            let t = self.ty(e);
            self.pending.push((ptr.clone(), value_ty(&t).clone()));
        }
        ptr
    }

    /// Whether `e` produces a value of its own (a call, a literal, a block,
    /// `Box::new(..)`), not a place or a part of one. An expression whose
    /// type is a reference (an `if` between two references) is some
    /// owner's value, never its own.
    fn fresh(&mut self, e: &Expr) -> bool {
        !matches!(self.ty(e), TypeKind::Ref { .. })
            && !matches!(
                e.kind,
                ExprKind::Var(_)
                    | ExprKind::Field { .. }
                    | ExprKind::Deref(_)
                    | ExprKind::Index { .. }
                    | ExprKind::Ref { .. }
            )
    }

    /// A temporary `v` of type `t` from expression `e` that is read, not
    /// moved: dropped when the region ends, if it owns heap memory.
    fn read_temp(&mut self, e: &Expr, v: &CVal, t: &TypeKind) -> bool {
        if let CVal::Ptr { ptr, .. } = v
            && self.fresh(e)
            && crate::check::is_move(t, &self.t.adts)
        {
            self.pending.push((ptr.clone(), t.clone()));
            return true;
        }
        false
    }

    /// Drops the value of type `t` at `ptr` if it owns heap memory.
    fn drop_at(&mut self, ptr: &str, t: &TypeKind) {
        let t = value_ty(t);
        if crate::check::is_move(t, &self.t.adts) {
            self.emit(format!("call void {}(ptr {ptr})", glue(t)));
        }
    }

    /// The address of the value in the `Box` whose cell is at `cell`.
    fn unbox(&mut self, cell: &str) -> String {
        let h = self.t();
        self.emit(format!("{h} = load ptr, ptr {cell}"));
        h
    }

    /// `v` read from memory that may be dropped before it is used: an
    /// array is copied out now (data values are copied by `detach`).
    fn keep(&mut self, v: CVal, t: &TypeKind) -> CVal {
        match v {
            CVal::Arr { ptr, len } => {
                let tmp = self.temp(t);
                self.copy(&tmp, &ptr, t);
                let _ = ptr;
                CVal::Arr { ptr: tmp, len }
            }
            v => v,
        }
    }

    /// A place of any type: its address, its type, and the register type
    /// when it is a scalar slot (a scalar local or reference parameter,
    /// held in register form; other scalars are in memory form).
    fn any_place(&mut self, e: &Expr) -> (String, TypeKind, Option<&'static str>) {
        let var = match &e.kind {
            ExprKind::Var(id) => Some(id),
            ExprKind::Deref(x) => match &x.kind {
                ExprKind::Var(id) if matches!(self.slots[&id.name], Slot::Scalar { .. }) => {
                    Some(id)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(id) = var {
            let t = self
                .local_ty(&id.name)
                .map(|t| value_ty(&t).clone())
                .unwrap_or(TypeKind::Error);
            match self.slots[&id.name].clone() {
                Slot::Scalar { ptr, ty } => return (ptr, t, Some(ty)),
                Slot::Arr { ptr, .. } => return (ptr, t, None),
                Slot::Data { ptr, ty } => return (ptr, ty, None),
            }
        }
        let (p, t) = self.place(e);
        (p, t, None)
    }

    /// The value at a place from `any_place`.
    fn read_any(&mut self, p: &str, t: &TypeKind, reg: Option<&'static str>) -> CVal {
        match reg {
            Some(lt) => {
                let r = self.t();
                self.emit(format!("{r} = load {lt}, ptr {p}"));
                CVal::Imm(r)
            }
            None => self.read(p, t),
        }
    }

    /// Stores `v` at a place from `any_place` (an aggregate is copied).
    fn write_any(&mut self, p: &str, t: &TypeKind, reg: Option<&'static str>, v: CVal) {
        match reg {
            Some(lt) => self.emit(format!("store {lt} {}, ptr {p}", v.imm())),
            None => self.put(v, p, t),
        }
    }

    /// `std::mem::replace(&mut p, v)` and `std::mem::swap(&mut a, &mut b)`
    /// (ADR-0047 §2): values move between the places, so nothing is dropped.
    fn mem_call(&mut self, op: &str, args: &[Expr]) -> CVal {
        let inner = |a: &Expr| match &a.kind {
            ExprKind::Ref { expr, .. } => (**expr).clone(),
            _ => a.clone(),
        };
        // A `()` local has no slot: nothing is read or written, and the
        // new value of a `replace` is still evaluated.
        if let ExprKind::Var(id) = &inner(&args[0]).kind
            && !self.slots.contains_key(&id.name)
        {
            if op == "replace" {
                self.expr(&args[1]);
            }
            return CVal::Unit;
        }
        let (p0, t, r0) = self.any_place(&inner(&args[0]));
        // The old value, in its own memory when it is an aggregate.
        let old = match r0 {
            Some(_) => self.read_any(&p0, &t, r0),
            None if is_scalar_ty(value_ty(&t)) => self.read(&p0, &t),
            None => {
                let tmp = self.temp(&t);
                self.copy(&tmp, &p0, &t);
                self.read(&tmp, &t)
            }
        };
        if op == "replace" {
            let v = self.expr(&args[1]);
            self.write_any(&p0, &t, r0, v);
            return old;
        }
        let (p1, t1, r1) = self.any_place(&inner(&args[1]));
        let v1 = self.read_any(&p1, &t1, r1);
        self.write_any(&p0, &t, r0, v1);
        self.write_any(&p1, &t1, r1, old);
        CVal::Unit
    }

    /// `Box::new(v)` (ADR-0047 §4): `v` is evaluated, then copied into
    /// memory from `malloc`; the value is the cell holding its address.
    fn box_new(&mut self, e: &Expr, args: &[Expr]) -> CVal {
        let t = self.ty(e);
        let TypeKind::Box(inner) = &t else {
            unreachable!("Box::new has a Box type")
        };
        let inner = inner.kind.clone();
        let v = self.expr(&args[0]);
        let h = self.t();
        self.emit(format!(
            "{h} = call ptr @bmb_box_alloc(i64 {})",
            size_of(&inner)
        ));
        self.put(v, &h, &inner);
        let cell = self.temp(&t);
        self.emit(format!("store ptr {h}, ptr {cell}"));
        CVal::Ptr { ptr: cell, ty: t }
    }

    /// The value of an `if` condition. Its temporaries are freed here,
    /// before the branch: an `else if` computes its condition only on the
    /// path that reaches it, and a temporary freed after the whole `if`
    /// would be freed on the paths that never made it.
    fn cond(&mut self, cond: &Expr) -> String {
        self.region(|g| g.expr(cond)).imm()
    }

    /// Runs `f` as a region: temporaries it leaves are freed at its end. A
    /// data value pointing into a freed buffer is copied out first.
    fn region(&mut self, f: impl FnOnce(&mut Self) -> CVal) -> CVal {
        let mark = self.pending.len();
        let v = f(self);
        self.release(mark, v)
    }

    fn release(&mut self, mark: usize, v: CVal) -> CVal {
        if self.pending.len() == mark {
            return v;
        }
        let v = self.detach(v);
        for (h, t) in self.pending.split_off(mark) {
            self.drop_at(&h, &t);
        }
        v
    }

    /// A struct or enum value copied into its own memory.
    fn detach(&mut self, v: CVal) -> CVal {
        match v {
            CVal::Ptr { ptr, ty } if is_data(&ty) => {
                let tmp = self.temp(&ty);
                self.copy(&tmp, &ptr, &ty);
                CVal::Ptr { ptr: tmp, ty }
            }
            v => v,
        }
    }

    fn vec_new(&mut self, e: &Expr, args: &[Expr]) -> CVal {
        let t = self.ty(e);
        let el = vec_elem(&t);
        let hdr = self.temp(&t);
        let n = match args.first() {
            Some(a) => {
                let n = self.expr(a).imm();
                if self.proved("E0816", e) {
                    self.emit("; proved E0816");
                } else {
                    let c = self.t();
                    self.emit(format!("{c} = icmp ule i64 {n}, {}", vec_len_max(&el)));
                    self.check(&c, "the capacity may exceed the maximum length");
                }
                n
            }
            None => "0".to_string(),
        };
        self.emit(format!(
            "call void @bmb_vec_alloc(ptr {hdr}, i64 {n}, i64 {})",
            size_of(&el)
        ));
        CVal::Ptr { ptr: hdr, ty: t }
    }

    /// `a.copy_within(lo..hi, dest)` (ADR-0083): one `memmove` (the ranges
    /// may overlap), after the bounds checks the proof did not discharge.
    fn copy_within(&mut self, e: &Expr, recv: &Expr, args: &[Expr]) -> CVal {
        let t = self.ty(recv);
        let el = if is_vec(&t) {
            vec_elem(&t)
        } else {
            elem_of(&t)
        };
        let CVal::Arr { ptr, len } = self.array_of(recv) else {
            unreachable!("an array, a slice or a Vec")
        };
        let ExprKind::Range { lo, hi, .. } = &args[0].kind else {
            unreachable!("checked: `copy_within(lo..hi, dest)`")
        };
        let lo = self.expr(lo).imm();
        let hi = self.expr(hi).imm();
        let dest = self.expr(&args[1]).imm();
        let note = if self.proved("E0805", e) {
            " ; proved E0805"
        } else {
            let (a, b) = (self.t(), self.t());
            self.emit(format!("{a} = icmp ule i64 {lo}, {hi}"));
            self.emit(format!("{b} = icmp ule i64 {hi}, {len}"));
            let src = self.t();
            self.emit(format!("{src} = and i1 {a}, {b}"));
            self.check(&src, "`copy_within` source range may be out of bounds");
            let (n, room, c) = (self.t(), self.t(), self.t());
            self.emit(format!("{n} = sub nuw i64 {hi}, {lo}"));
            self.emit(format!("{room} = sub nuw i64 {len}, {n}"));
            self.emit(format!("{c} = icmp ule i64 {dest}, {room}"));
            self.check(&c, "`copy_within` destination may be out of bounds");
            ""
        };
        let (n, bytes, src, dst) = (self.t(), self.t(), self.t(), self.t());
        let et = mem_ty(&el);
        self.emit(format!("{n} = sub nuw i64 {hi}, {lo}{note}"));
        self.emit(format!("{bytes} = mul nuw i64 {n}, {}", size_of(&el)));
        self.emit(format!(
            "{src} = getelementptr inbounds {et}, ptr {ptr}, i64 {lo}"
        ));
        self.emit(format!(
            "{dst} = getelementptr inbounds {et}, ptr {ptr}, i64 {dest}"
        ));
        self.emit(format!(
            "call void @llvm.memmove.p0.p0.i64(ptr {dst}, ptr {src}, i64 {bytes}, i1 false)"
        ));
        CVal::Unit
    }

    /// The address of `n` more elements at the end of the `Vec` at `hdr`.
    fn vec_more(&mut self, hdr: &str, n: &str, el: &TypeKind) -> String {
        let dst = self.t();
        self.emit(format!(
            "{dst} = call ptr @bmb_vec_more(ptr {hdr}, i64 {n}, i64 {})",
            size_of(el)
        ));
        dst
    }

    /// Copies `n` elements from `src` to `dst`, which do not overlap.
    fn copy_elems(&mut self, dst: &str, src: &str, n: &str, el: &TypeKind) {
        let bytes = self.t();
        self.emit(format!("{bytes} = mul nuw i64 {n}, {}", size_of(el)));
        self.emit(format!(
            "call void @llvm.memcpy.p0.p0.i64(ptr {dst}, ptr {src}, i64 {bytes}, i1 false)"
        ));
    }

    fn vec_method(&mut self, e: &Expr, recv: &Expr, m: &str, args: &[Expr]) -> CVal {
        let vt = self.ty(recv);
        let el = vec_elem(&vt);
        let hdr = self.vec_hdr(recv);
        match m {
            "len" => {
                let lp = self.vec_field(&hdr, 1);
                let r = self.t();
                self.emit(format!("{r} = load i64, ptr {lp}"));
                CVal::Imm(r)
            }
            "as_slice" | "as_mut_slice" => {
                let (ptr, len) = self.vec_view(&hdr);
                CVal::Arr { ptr, len }
            }
            "clone" => {
                let t = value_ty(&vt).clone();
                let dst = self.temp(&t);
                self.emit(format!(
                    "call void @bmb_vec_clone(ptr {dst}, ptr {hdr}, i64 {})",
                    size_of(&el)
                ));
                CVal::Ptr { ptr: dst, ty: t }
            }
            "extend_from_slice" => {
                let (src, n) = self.text_view(&args[0]);
                let dst = self.vec_more(&hdr, &n, &el);
                self.copy_elems(&dst, &src, &n, &el);
                CVal::Unit
            }
            "extend_from_within" => {
                let ExprKind::Range { lo, hi, .. } = &args[0].kind else {
                    unreachable!("checked: `extend_from_within(lo..hi)`")
                };
                let lo = self.expr(lo).imm();
                let hi = self.expr(hi).imm();
                let note = if self.proved("E0805", e) {
                    " ; proved E0805"
                } else {
                    let lp = self.vec_field(&hdr, 1);
                    let (len, a, b, c) = (self.t(), self.t(), self.t(), self.t());
                    self.emit(format!("{len} = load i64, ptr {lp}"));
                    self.emit(format!("{a} = icmp ule i64 {lo}, {hi}"));
                    self.emit(format!("{b} = icmp ule i64 {hi}, {len}"));
                    self.emit(format!("{c} = and i1 {a}, {b}"));
                    self.check(&c, "`extend_from_within` range may be out of bounds");
                    ""
                };
                let n = self.t();
                self.emit(format!("{n} = sub nuw i64 {hi}, {lo}{note}"));
                let dst = self.vec_more(&hdr, &n, &el);
                // The part to copy, where the growth left it.
                let (buf, src) = (self.t(), self.t());
                self.emit(format!("{buf} = load ptr, ptr {hdr}"));
                self.emit(format!(
                    "{src} = getelementptr inbounds {}, ptr {buf}, i64 {lo}",
                    mem_ty(&el)
                ));
                self.copy_elems(&dst, &src, &n, &el);
                CVal::Unit
            }
            "resize" => {
                let m = self.expr(&args[0]).imm();
                // The value may be an element of this `Vec`.
                let x = self.expr(&args[1]);
                let x = self.detach(x);
                let lp = self.vec_field(&hdr, 1);
                let (len, up, n) = (self.t(), self.t(), self.t());
                self.emit(format!("{len} = load i64, ptr {lp}"));
                self.emit(format!("{up} = icmp ugt i64 {m}, {len}"));
                let (grow, cut, end) = (self.l("more"), self.l("less"), self.l("sized"));
                self.emit(format!("br i1 {up}, label %{grow}, label %{cut}"));
                self.block(&grow);
                self.emit(format!("{n} = sub nuw i64 {m}, {len}"));
                let dst = self.vec_more(&hdr, &n, &el);
                let i = self.alloca("i64");
                self.emit(format!("store i64 0, ptr {i}"));
                let fill = self.l("fill");
                self.emit(format!("br label %{fill}"));
                self.block(&fill);
                let (k, p, k2, c) = (self.t(), self.t(), self.t(), self.t());
                self.emit(format!("{k} = load i64, ptr {i}"));
                self.emit(format!(
                    "{p} = getelementptr inbounds {}, ptr {dst}, i64 {k}",
                    mem_ty(&el)
                ));
                self.put(x, &p, &el);
                self.emit(format!("{k2} = add nuw i64 {k}, 1"));
                self.emit(format!("store i64 {k2}, ptr {i}"));
                self.emit(format!("{c} = icmp ult i64 {k2}, {n}"));
                self.emit(format!("br i1 {c}, label %{fill}, label %{end}"));
                self.block(&cut);
                self.emit(format!("store i64 {m}, ptr {lp}"));
                self.emit(format!("br label %{end}"));
                self.block(&end);
                CVal::Unit
            }
            "truncate" => {
                let n = self.expr(&args[0]).imm();
                let lp = self.vec_field(&hdr, 1);
                let (len, r) = (self.t(), self.t());
                self.emit(format!("{len} = load i64, ptr {lp}"));
                self.emit(format!("{r} = call i64 @llvm.umin.i64(i64 {len}, i64 {n})"));
                if crate::check::is_move(&el, &self.t.adts) {
                    // The elements cut off are dropped, in order.
                    let buf = self.t();
                    self.emit(format!("{buf} = load ptr, ptr {hdr}"));
                    let i = self.alloca("i64");
                    self.emit(format!("store i64 {r}, ptr {i}"));
                    let (head, body, end) = (self.l("cut"), self.l("cutb"), self.l("cutd"));
                    self.emit(format!("br label %{head}"));
                    self.block(&head);
                    let (k, c) = (self.t(), self.t());
                    self.emit(format!("{k} = load i64, ptr {i}"));
                    self.emit(format!("{c} = icmp ult i64 {k}, {len}"));
                    self.emit(format!("br i1 {c}, label %{body}, label %{end}"));
                    self.block(&body);
                    let ep = self.t();
                    self.emit(format!(
                        "{ep} = getelementptr inbounds {}, ptr {buf}, i64 {k}",
                        mem_ty(&el)
                    ));
                    self.drop_at(&ep, &el);
                    let k2 = self.t();
                    self.emit(format!("{k2} = add nuw i64 {k}, 1"));
                    self.emit(format!("store i64 {k2}, ptr {i}"));
                    self.emit(format!("br label %{head}"));
                    self.block(&end);
                }
                self.emit(format!("store i64 {r}, ptr {lp}"));
                CVal::Unit
            }
            "push" => {
                // The value first: it may be an element of this `Vec`,
                // whose buffer the growth may move.
                let x = self.expr(&args[0]);
                let x = self.detach(x);
                let lp = self.vec_field(&hdr, 1);
                let cp = self.vec_field(&hdr, 2);
                let (len, cap, full) = (self.t(), self.t(), self.t());
                self.emit(format!("{len} = load i64, ptr {lp}"));
                // No length check: the growth ends the program when the
                // new size does not fit (`bmb_vec_bytes`, ADR-0124).
                self.emit(format!("{cap} = load i64, ptr {cp}"));
                self.emit(format!("{full} = icmp eq i64 {len}, {cap}"));
                let grow = self.l("grow");
                let put = self.l("put");
                self.emit(format!("br i1 {full}, label %{grow}, label %{put}"));
                self.block(&grow);
                self.emit(format!(
                    "call void @bmb_vec_grow(ptr {hdr}, i64 {})",
                    size_of(&el)
                ));
                self.emit(format!("br label %{put}"));
                self.block(&put);
                let buf = self.t();
                self.emit(format!("{buf} = load ptr, ptr {hdr}"));
                let p = self.t();
                self.emit(format!(
                    "{p} = getelementptr inbounds {}, ptr {buf}, i64 {len}",
                    mem_ty(&el)
                ));
                self.put(x, &p, &el);
                let n = self.t();
                self.emit(format!("{n} = add nuw i64 {len}, 1"));
                self.emit(format!("store i64 {n}, ptr {lp}"));
                CVal::Unit
            }
            "pop" => {
                let ot = self.ty(e);
                let out = self.temp(&ot);
                let lp = self.vec_field(&hdr, 1);
                let (len, some) = (self.t(), self.t());
                self.emit(format!("{len} = load i64, ptr {lp}"));
                self.emit(format!("{some} = icmp ne i64 {len}, 0"));
                let tag = self.field_ptr(&out, &ot, 0);
                let k = self.t();
                self.emit(format!("{k} = zext i1 {some} to i64"));
                self.emit(format!("store i64 {k}, ptr {tag}"));
                let take = self.l("pop");
                let done = self.l("popped");
                self.emit(format!("br i1 {some}, label %{take}, label %{done}"));
                self.block(&take);
                let last = self.t();
                self.emit(format!("{last} = sub nuw i64 {len}, 1"));
                self.emit(format!("store i64 {last}, ptr {lp}"));
                let buf = self.t();
                self.emit(format!("{buf} = load ptr, ptr {hdr}"));
                let src = self.t();
                self.emit(format!(
                    "{src} = getelementptr inbounds {}, ptr {buf}, i64 {last}",
                    mem_ty(&el)
                ));
                let dst = self.t();
                self.emit(format!(
                    "{dst} = getelementptr inbounds {}, ptr {out}, i32 0, i32 1",
                    view_ty(&ot, "Some")
                ));
                self.copy(&dst, &src, &el);
                self.emit(format!("br label %{done}"));
                self.block(&done);
                CVal::Ptr { ptr: out, ty: ot }
            }
            _ => unreachable!("checked Vec method {m}"),
        }
    }

    /// Frees the `Vec` locals the move check left owned at the end of `b`.
    fn drop_block(&mut self, b: &Block) {
        let Some(names) = self
            .t
            .moves
            .get(&self.base)
            .and_then(|m| m.drops.get(&(b.span.file, b.span.lo, b.span.hi)))
            .cloned()
        else {
            return;
        };
        for n in names {
            self.drop_path(&n);
        }
    }

    /// Drops what the branch ending at `span` owns but another branch of the
    /// same join moved (ADR-0081).
    fn drop_branch(&mut self, span: Span) {
        let Some(paths) = self
            .t
            .moves
            .get(&self.base)
            .and_then(|m| m.branch_drops.get(&(span.file, span.lo, span.hi)))
            .cloned()
        else {
            return;
        };
        for p in paths {
            self.drop_path(&p);
        }
    }

    /// Drops the local or field path `p` (`s`, `s.buf`).
    fn drop_path(&mut self, p: &str) {
        let mut parts = p.split('.');
        let root = parts.next().unwrap_or(p);
        let (mut ptr, mut ty) = match self.slots.get(root).cloned() {
            Some(Slot::Data { ptr, ty }) => (ptr, ty),
            // An array of owned elements.
            Some(Slot::Arr { ptr, .. }) => match self.local_ty(root) {
                Some(t) => (ptr, value_ty(&t).clone()),
                None => return,
            },
            _ => return,
        };
        for f in parts {
            let (k, ft) = self.field_of(&ty, f);
            ptr = self.field_ptr(&ptr, &ty, k);
            ty = ft;
        }
        self.drop_at(&ptr, &ty);
    }

    /// The field paths still owned that an assignment at `span` drops
    /// (a partially moved place).
    fn partial_replaces(&self, span: Span) -> Vec<String> {
        self.t
            .moves
            .get(&self.base)
            .and_then(|m| m.partial_replaces.get(&(span.file, span.lo, span.hi)))
            .cloned()
            .unwrap_or_default()
    }

    fn replaces(&self, span: Span) -> bool {
        self.t
            .moves
            .get(&self.base)
            .is_some_and(|m| m.replaces.contains(&(span.file, span.lo, span.hi)))
    }

    /// `Some(v)` when `ok` (an `i1`), else `None`, of `e`'s `Option` type.
    fn option(&mut self, e: &Expr, ok: &str, v: &str) -> CVal {
        let t = self.ty(e);
        let tmp = self.temp(&t);
        let tag = self.field_ptr(&tmp, &t, 0);
        let k = self.t();
        self.emit(format!("{k} = zext i1 {ok} to i64"));
        self.emit(format!("store i64 {k}, ptr {tag}"));
        let p = self.t();
        self.emit(format!(
            "{p} = getelementptr inbounds {}, ptr {tmp}, i32 0, i32 1",
            view_ty(&t, "Some")
        ));
        self.emit(format!("store i64 {v}, ptr {p}"));
        CVal::Ptr { ptr: tmp, ty: t }
    }

    /// A method of `f64` (ADR-0061 §6): `sqrt` and `abs` are LLVM's
    /// intrinsics (`sqrt` is correctly rounded, no libm), `min` and `max`
    /// are `minnum`/`maxnum` (Rust's: a NaN operand gives the other one),
    /// `is_nan` is an unordered comparison with itself and `is_finite` an
    /// ordered `|x| < inf`.
    fn f64_method(&mut self, m: &str, a: &str, b: Option<&str>) -> CVal {
        let r = self.t();
        match (m, b) {
            ("sqrt" | "abs", None) => {
                let f = if m == "sqrt" { "sqrt" } else { "fabs" };
                self.emit(format!("{r} = call double @llvm.{f}.f64(double {a})"));
            }
            ("min" | "max", Some(b)) => {
                let f = if m == "min" { "minnum" } else { "maxnum" };
                self.emit(format!(
                    "{r} = call double @llvm.{f}.f64(double {a}, double {b})"
                ));
            }
            ("is_nan", None) => self.emit(format!("{r} = fcmp uno double {a}, {a}")),
            ("is_finite", None) => {
                let x = self.t();
                self.emit(format!("{x} = call double @llvm.fabs.f64(double {a})"));
                self.emit(format!(
                    "{r} = fcmp olt double {x}, {}",
                    f64_const(f64::INFINITY.to_bits())
                ));
            }
            _ => unreachable!("the checker allows no other `f64` method"),
        }
        CVal::Imm(r)
    }

    /// `f64::from(x)` (ADR-0061 §4): `sitofp`/`uitofp` of the 64-bit
    /// register (exact below `2^53`, the obligation of a 64-bit source,
    /// checked here unless proved); an `f64` is itself.
    fn f64_from(&mut self, e: &Expr, x: &Expr) -> CVal {
        let st = self.ty(x);
        let v = self.expr(x).imm();
        let Some(i) = st.int() else {
            return CVal::Imm(v);
        };
        if i.bits() == 64 {
            if self.proved("E0815", e) {
                self.emit("; proved E0815");
            } else {
                let c = self.t();
                if i.signed() {
                    let s = self.t();
                    self.emit(format!("{s} = add i64 {v}, 9007199254740992"));
                    self.emit(format!("{c} = icmp ule i64 {s}, 18014398509481984"));
                } else {
                    self.emit(format!("{c} = icmp ule i64 {v}, 9007199254740992"));
                }
                self.check(&c, "`f64::from` may not be exact");
            }
        }
        let r = self.t();
        let inst = if i.signed() { "sitofp" } else { "uitofp" };
        self.emit(format!("{r} = {inst} i64 {v} to double"));
        CVal::Imm(r)
    }

    /// A built-in integer method `a.op(b)` (ADR-0028 §6): `wrapping_*` is the
    /// plain instruction, `saturating_*` LLVM's saturating intrinsics (`mul`:
    /// the overflow flag selects the bound), `checked_*` the overflow flag or
    /// the divisor test as the `Option` tag. A division whose divisor fails
    /// the test divides by 1 instead, so it never traps.
    fn int_method(&mut self, e: &Expr, op: &str, a: &str, b: &str, i: IntTy) -> CVal {
        let signed = i.signed();
        let (kind, base) = op.split_once('_').expect("integer method");
        let s = if signed { "s" } else { "u" };
        let r = self.t();
        match (kind, base) {
            ("wrapping", _) => {
                self.emit(format!("{r} = {base} i64 {a}, {b}"));
                CVal::Imm(r)
            }
            ("saturating", "add" | "sub") => {
                self.emit(format!(
                    "{r} = call i64 @llvm.{s}{base}.sat.i64(i64 {a}, i64 {b})"
                ));
                CVal::Imm(r)
            }
            ("saturating", _) => {
                let (v, ovf) = self.with_overflow(s, base, a, b);
                let bound = if signed {
                    // The product is negative exactly when the signs differ.
                    let x = self.t();
                    let neg = self.t();
                    let m = self.t();
                    self.emit(format!("{x} = xor i64 {a}, {b}"));
                    self.emit(format!("{neg} = icmp slt i64 {x}, 0"));
                    self.emit(format!(
                        "{m} = select i1 {neg}, i64 -9223372036854775808, i64 9223372036854775807"
                    ));
                    m
                } else {
                    "-1".to_string()
                };
                self.emit(format!("{r} = select i1 {ovf}, i64 {bound}, i64 {v}"));
                CVal::Imm(r)
            }
            (_, "add" | "sub" | "mul") => {
                let (v, ovf) = self.with_overflow(s, base, a, b);
                self.emit(format!("{r} = xor i1 {ovf}, true"));
                self.option(e, &r, &v)
            }
            _ => {
                self.emit(format!("{r} = icmp ne i64 {b}, 0"));
                let ok = if signed {
                    // `T::MIN / -1` overflows; `T::MIN % -1` too, in Rust.
                    let (m, n, both, fine, ok) = (self.t(), self.t(), self.t(), self.t(), self.t());
                    self.emit(format!("{m} = icmp eq i64 {a}, {}", i.min_value()));
                    self.emit(format!("{n} = icmp eq i64 {b}, -1"));
                    self.emit(format!("{both} = and i1 {m}, {n}"));
                    self.emit(format!("{fine} = xor i1 {both}, true"));
                    self.emit(format!("{ok} = and i1 {r}, {fine}"));
                    ok
                } else {
                    r
                };
                let d = self.t();
                let q = self.t();
                let inst = if base == "div" { "div" } else { "rem" };
                self.emit(format!("{d} = select i1 {ok}, i64 {b}, i64 1"));
                self.emit(format!("{q} = {s}{inst} i64 {a}, {d}"));
                self.option(e, &ok, &q)
            }
        }
    }

    /// A method of an integer narrower than 64 bits: the 64-bit result of
    /// `int_method` brought into the range of `i` (ADR-0044 §1, ADR-0048
    /// §1). Operands are in range, so a sum, difference or product never
    /// leaves 64 bits; wrapping keeps the low bits, saturating clamps, and
    /// `checked_*` is `Some` only for a value in range.
    fn narrow_method(&mut self, e: &Expr, op: &str, r: CVal, i: IntTy) -> CVal {
        let (kind, _) = op.split_once('_').expect("integer method");
        match kind {
            "wrapping" => {
                let (t, w) = (self.t(), self.t());
                let ext = if i.signed() { "sext" } else { "zext" };
                self.emit(format!("{t} = trunc i64 {} to i{}", r.imm(), i.bits()));
                self.emit(format!("{w} = {ext} i{} {t} to i64", i.bits()));
                CVal::Imm(w)
            }
            "saturating" => {
                let w = self.t();
                if i.signed() {
                    let lo = self.t();
                    self.emit(format!(
                        "{lo} = call i64 @llvm.smax.i64(i64 {}, i64 {})",
                        r.imm(),
                        i.min_value()
                    ));
                    self.emit(format!(
                        "{w} = call i64 @llvm.smin.i64(i64 {lo}, i64 {})",
                        i.max_value()
                    ));
                } else {
                    self.emit(format!(
                        "{w} = call i64 @llvm.umin.i64(i64 {}, i64 {})",
                        r.imm(),
                        i.max_value()
                    ));
                }
                CVal::Imm(w)
            }
            // `checked_*`: `Some` exactly when the value is in range.
            _ => {
                let CVal::Ptr { ptr, ty } = r else {
                    unreachable!("checked_* is an Option")
                };
                let p = self.t();
                self.emit(format!(
                    "{p} = getelementptr inbounds {}, ptr {ptr}, i32 0, i32 1",
                    view_ty(&ty, "Some")
                ));
                let (v, tagp, tag, ok, k) = (self.t(), self.t(), self.t(), self.t(), self.t());
                self.emit(format!("{v} = load i64, ptr {p}"));
                let fits = self.fits(&v, i);
                self.emit(format!(
                    "{tagp} = getelementptr inbounds {}, ptr {ptr}, i32 0, i32 0",
                    data_ty(&ty)
                ));
                self.emit(format!("{tag} = load i64, ptr {tagp}"));
                self.emit(format!("{ok} = icmp ne i64 {tag}, 0"));
                let both = self.t();
                self.emit(format!("{both} = and i1 {ok}, {fits}"));
                self.emit(format!("{k} = zext i1 {both} to i64"));
                self.emit(format!("store i64 {k}, ptr {tagp}"));
                let _ = e;
                CVal::Ptr { ptr, ty }
            }
        }
    }

    /// Whether the 64-bit value `v` (sign-extended for a signed source, the
    /// bit pattern for an unsigned one: `from_signed`) is in the range of
    /// `i`, as an `i1`.
    fn in_range_of(&mut self, v: &str, from_signed: bool, i: IntTy) -> String {
        let c = self.t();
        let (min, max) = (i.min_value(), i.max_value());
        if !from_signed || min == 0 {
            if from_signed && max > i64::MAX as i128 {
                // A signed value fits `u64`/`usize` when it is not negative.
                self.emit(format!("{c} = icmp sge i64 {v}, 0"));
            } else if !from_signed && max >= i64::MAX as i128 && min < 0 {
                // An unsigned value fits `i64`/`isize` up to `i64::MAX`.
                self.emit(format!("{c} = icmp sge i64 {v}, 0"));
            } else {
                // Unsigned comparison: a negative value is above any bound.
                self.emit(format!("{c} = icmp ule i64 {v}, {}", max as u64));
            }
        } else {
            // `min <= v <= max` as one unsigned comparison of `v - min`.
            let d = self.t();
            self.emit(format!("{d} = sub i64 {v}, {min}"));
            self.emit(format!("{c} = icmp ule i64 {d}, {}", (max - min) as u64));
        }
        c
    }

    /// Whether a value of `i`'s own signedness is in its range.
    fn fits(&mut self, v: &str, i: IntTy) -> String {
        self.in_range_of(v, i.signed(), i)
    }

    /// `+`, `-`, `*` of two values of a type narrower than 64 bits: exact in
    /// 64 bits, then the type's range is checked unless proved (E0803).
    fn narrow_arith(&mut self, e: &Expr, inst: &str, a: &str, b: &str, i: IntTy) -> CVal {
        let r = self.t();
        // The flag states what holds: every result fits in `i64` except a
        // `u32` product, which can exceed `i64::MAX` (`(2^32 - 1)^2`) but
        // never `u64::MAX`; a poison value would make the range check
        // undefined.
        let flag = if inst == "mul" && !i.signed() {
            "nuw"
        } else {
            "nsw"
        };
        self.emit(format!("{r} = {inst} {flag} i64 {a}, {b}"));
        if self.proved("E0803", e) {
            self.emit("; proved E0803");
        } else {
            let c = self.fits(&r, i);
            self.check(&c, &format!("`{inst}` may overflow `{}`", i.name()));
        }
        CVal::Imm(r)
    }

    /// `a << b`, `a >> b` on `i` (ADR-0048 §2, §5): the amount is checked
    /// to be below the width unless proved (E0803) or a literal below it.
    /// `>>` of an extended value is exact in 64 bits (`ashr` keeps the sign
    /// of a signed one, `lshr` the zeros of an unsigned one); `<<` of a
    /// narrow type drops the bits above its width and extends again.
    fn shift(&mut self, e: &Expr, op: BinOp, i: IntTy, a: &str, r: &Expr, b: &str) -> CVal {
        let w = i.bits();
        let literal = matches!(r.kind, ExprKind::Int(k, _) if k < w as u128);
        if !literal {
            if self.proved("E0803", e) {
                self.emit("; proved E0803");
            } else {
                let c = self.t();
                self.emit(format!("{c} = icmp ult i64 {b}, {w}"));
                self.check(&c, &format!("shift amount out of 0..{w}"));
            }
        }
        self.shift_inst(op, i, a, b)
    }

    /// The instructions of `a << b` / `a >> b` on `i` for an amount `b`
    /// in `0..w` (`shift`, and a wrapping shift's masked amount).
    fn shift_inst(&mut self, op: BinOp, i: IntTy, a: &str, b: &str) -> CVal {
        let w = i.bits();
        let res = self.t();
        match op {
            BinOp::Shr => {
                let inst = if i.signed() { "ashr" } else { "lshr" };
                self.emit(format!("{res} = {inst} i64 {a}, {b}"));
            }
            _ if w == 64 => self.emit(format!("{res} = shl i64 {a}, {b}")),
            _ => {
                let (wide, narrow) = (self.t(), self.t());
                self.emit(format!("{wide} = shl i64 {a}, {b}"));
                self.emit(format!("{narrow} = trunc i64 {wide} to i{w}"));
                let ext = if i.signed() { "sext" } else { "zext" };
                self.emit(format!("{res} = {ext} i{w} {narrow} to i64"));
            }
        }
        CVal::Imm(res)
    }

    /// A bit method (ADR-0048 §2, §5) of the register value
    /// `a` of `i` (extended to 64 bits) and its `u32` amount `n`: the
    /// operation at `i`'s width with LLVM's intrinsics (`fshl`/`fshr` for a
    /// rotation, which take the amount modulo the width; `ctpop`; `ctlz`
    /// and `cttz` defined at zero, where they give the width; `bswap`), then
    /// extended back. A wrapping shift masks its amount to `0..w` and is
    /// `<<`/`>>`'s instruction. Nothing is checked: none of them can fail.
    fn bit_method(&mut self, m: &str, i: IntTy, a: &str, n: Option<&str>) -> CVal {
        let w = i.bits();
        let ext = if i.signed() { "sext" } else { "zext" };
        if m == "wrapping_shl" || m == "wrapping_shr" {
            let k = self.t();
            self.emit(format!(
                "{k} = and i64 {}, {}",
                n.expect("an amount"),
                w - 1
            ));
            let op = if m == "wrapping_shl" {
                BinOp::Shl
            } else {
                BinOp::Shr
            };
            return self.shift_inst(op, i, a, &k);
        }
        if m == "swap_bytes" && w == 8 {
            return CVal::Imm(a.to_string());
        }
        let it = format!("i{w}");
        let narrow = |g: &mut Self, v: &str| {
            if w == 64 {
                v.to_string()
            } else {
                let t = g.t();
                g.emit(format!("{t} = trunc i64 {v} to {it}"));
                t
            }
        };
        let x = narrow(self, a);
        let r = self.t();
        match m {
            "rotate_left" | "rotate_right" => {
                let k = narrow(self, n.expect("an amount"));
                let f = if m == "rotate_left" { "fshl" } else { "fshr" };
                self.emit(format!(
                    "{r} = call {it} @llvm.{f}.{it}({it} {x}, {it} {x}, {it} {k})"
                ));
            }
            "count_ones" | "count_zeros" => {
                self.emit(format!("{r} = call {it} @llvm.ctpop.{it}({it} {x})"));
            }
            "leading_zeros" | "trailing_zeros" => {
                let f = if m == "leading_zeros" { "ctlz" } else { "cttz" };
                self.emit(format!(
                    "{r} = call {it} @llvm.{f}.{it}({it} {x}, i1 false)"
                ));
            }
            // The ones counted as the zeros of the complement.
            "leading_ones" | "trailing_ones" => {
                let f = if m == "leading_ones" { "ctlz" } else { "cttz" };
                let n = self.t();
                self.emit(format!("{n} = xor {it} {x}, -1"));
                self.emit(format!(
                    "{r} = call {it} @llvm.{f}.{it}({it} {n}, i1 false)"
                ));
            }
            "reverse_bits" => {
                self.emit(format!("{r} = call {it} @llvm.bitreverse.{it}({it} {x})"));
            }
            "swap_bytes" => {
                self.emit(format!("{r} = call {it} @llvm.bswap.{it}({it} {x})"));
            }
            _ => unreachable!("bit method {m}"),
        }
        let r = if m == "count_zeros" {
            let z = self.t();
            self.emit(format!("{z} = sub {it} {w}, {r}"));
            z
        } else {
            r
        };
        if w == 64 {
            return CVal::Imm(r);
        }
        // A count is at most the width: its bits are its value.
        let ext = if crate::check::is_bit_count(m) {
            "zext"
        } else {
            ext
        };
        let back = self.t();
        self.emit(format!("{back} = {ext} {it} {r} to i64"));
        CVal::Imm(back)
    }

    /// LLVM's `{s,u}op.with.overflow`: (result, overflow flag).
    fn with_overflow(&mut self, s: &str, op: &str, a: &str, b: &str) -> (String, String) {
        let (pair, v, ovf) = (self.t(), self.t(), self.t());
        self.emit(format!(
            "{pair} = call {{i64, i1}} @llvm.{s}{op}.with.overflow.i64(i64 {a}, i64 {b})"
        ));
        self.emit(format!("{v} = extractvalue {{i64, i1}} {pair}, 0"));
        self.emit(format!("{ovf} = extractvalue {{i64, i1}} {pair}, 1"));
        (v, ovf)
    }

    /// `add`/`sub`/`mul` with `nsw`/`nuw` when proved, else overflow-checked.
    fn arith(&mut self, e: &Expr, inst: &str, a: &str, b: &str, signed: bool) -> CVal {
        let r = self.t();
        if self.proved("E0803", e) {
            let flag = if signed { "nsw" } else { "nuw" };
            self.emit(format!("{r} = {inst} {flag} i64 {a}, {b} ; proved E0803"));
        } else {
            let s = if signed { "s" } else { "u" };
            let pair = self.t();
            let ovf = self.t();
            let ok = self.t();
            self.emit(format!(
                "{pair} = call {{i64, i1}} @llvm.{s}{inst}.with.overflow.i64(i64 {a}, i64 {b})"
            ));
            self.emit(format!("{ovf} = extractvalue {{i64, i1}} {pair}, 1"));
            self.emit(format!("{ok} = xor i1 {ovf}, true"));
            self.check(&ok, &format!("`{inst}` may overflow"));
            self.emit(format!("{r} = extractvalue {{i64, i1}} {pair}, 0"));
        }
        CVal::Imm(r)
    }

    /// Address of `base[index]` (bounds-checked unless proved) and the element type.
    fn elem_ptr(&mut self, e: &Expr, base: &Expr, index: &Expr) -> (String, &'static str) {
        // Assignment targets have no recorded type; the variable's slot knows it.
        let elem = match &base.kind {
            ExprKind::Var(id) => match &self.slots[&id.name] {
                Slot::Arr { elem, .. } => elem,
                Slot::Data { ty, .. } => elem_kind(&vec_elem(ty)),
                Slot::Scalar { .. } => unreachable!("indexing a scalar"),
            },
            _ => elem_kind(&elem_of(&self.ty(base))),
        };
        // A base that never arrives has no element.
        let CVal::Arr { ptr, len } = self.array_of(base) else {
            self.expr(index);
            return ("undef".to_string(), elem);
        };
        let i = self.expr(index).imm();
        let note = if self.proved("E0805", e) {
            " ; proved E0805"
        } else {
            let c = self.t();
            self.emit(format!("{c} = icmp ult i64 {i}, {len}"));
            self.check(&c, "index may be out of bounds");
            ""
        };
        let p = self.t();
        self.emit(format!(
            "{p} = getelementptr inbounds {}, ptr {ptr}, i64 {i}{note}",
            mem(elem)
        ));
        (p, elem)
    }

    /// Fills the array of structs or enums of type `t` at `ptr` from an
    /// array literal or a repeat. Every element is evaluated and
    /// copied out before the first store, as for scalar elements.
    fn init_data_array(&mut self, e: &Expr, ptr: &str, t: &TypeKind) {
        let TypeKind::Array(el, _) = t else {
            unreachable!("an array type")
        };
        let et = el.kind.clone();
        let at = |g: &mut Self, k: &str| {
            let p = g.t();
            g.emit(format!(
                "{p} = getelementptr inbounds {}, ptr {ptr}, i64 {k}",
                mem_ty(&et)
            ));
            p
        };
        match &e.kind {
            ExprKind::Array(items) => {
                let vals: Vec<CVal> = items
                    .iter()
                    .map(|it| {
                        let v = self.expr(it);
                        self.detach(v)
                    })
                    .collect();
                for (k, v) in vals.into_iter().enumerate() {
                    let p = at(self, &k.to_string());
                    self.put(v, &p, &et);
                }
            }
            ExprKind::Repeat { value, count, .. } => {
                let v = self.expr(value);
                let v = self.detach(v);
                let i = self.alloca("i64");
                self.emit(format!("store i64 0, ptr {i}"));
                let head = self.l("fill");
                let body = self.l("fillb");
                let end = self.l("filled");
                self.emit(format!("br label %{head}"));
                self.block(&head);
                let k = self.t();
                let c = self.t();
                self.emit(format!("{k} = load i64, ptr {i}"));
                self.emit(format!("{c} = icmp ult i64 {k}, {count}"));
                self.emit(format!("br i1 {c}, label %{body}, label %{end}"));
                self.block(&body);
                let p = at(self, &k);
                self.put(v, &p, &et);
                let k2 = self.t();
                self.emit(format!("{k2} = add nuw i64 {k}, 1"));
                self.emit(format!("store i64 {k2}, ptr {i}"));
                self.emit(format!("br label %{head}"));
                self.block(&end);
            }
            // Any other array value is copied whole.
            _ => {
                let v = self.expr(e);
                self.put(v, ptr, t);
            }
        }
    }

    fn init_array(&mut self, e: &Expr, ptr: &str, elem: &str) {
        match &e.kind {
            // Every element a literal (a `const` table, ADR-0052 §6): one
            // private constant and a copy of it. LLVM reads a copy that is
            // never written from the constant itself.
            ExprKind::Array(items)
                if items.len() > 1
                    && let Some(vals) = const_elems(items) =>
            {
                let m = mem(elem);
                let bits = if elem == "i1" {
                    8
                } else {
                    narrow(elem).map_or(64, |(b, _)| b)
                };
                let body: Vec<String> = vals
                    .iter()
                    .map(|v| {
                        let r = v.rem_euclid(1i128 << bits);
                        let r = if r >= 1i128 << (bits - 1) {
                            r - (1i128 << bits)
                        } else {
                            r
                        };
                        format!("{m} {r}")
                    })
                    .collect();
                let name = format!("@\"{}.const.{}\"", self.path, self.globals.lines().count());
                let _ = writeln!(
                    self.globals,
                    "{name} = private unnamed_addr constant [{} x {m}] [{}], align {}",
                    vals.len(),
                    body.join(", "),
                    align(elem)
                );
                let bytes = vals.len() as u64 * width(elem);
                self.emit(format!(
                    "call void @llvm.memcpy.p0.p0.i64(ptr {ptr}, ptr {name}, i64 {bytes}, i1 false)"
                ));
            }
            ExprKind::Array(items) => {
                // Evaluate every element before the first store: in
                // `a = [a[1], a[0]]` the right side reads the old `a`.
                let vals: Vec<String> = items.iter().map(|it| self.expr(it).imm()).collect();
                for (k, v) in vals.into_iter().enumerate() {
                    let p = self.t();
                    self.emit(format!(
                        "{p} = getelementptr inbounds {}, ptr {ptr}, i64 {k}",
                        mem(elem)
                    ));
                    self.store_elem(elem, &v, &p);
                }
            }
            ExprKind::Repeat { value, count, .. } => {
                let v = self.expr(value).imm();
                let i = self.alloca("i64");
                self.emit(format!("store i64 0, ptr {i}"));
                let head = self.l("fill");
                let body = self.l("fillb");
                let end = self.l("filled");
                self.emit(format!("br label %{head}"));
                self.block(&head);
                let k = self.t();
                let c = self.t();
                self.emit(format!("{k} = load i64, ptr {i}"));
                self.emit(format!("{c} = icmp ult i64 {k}, {count}"));
                self.emit(format!("br i1 {c}, label %{body}, label %{end}"));
                self.block(&body);
                let p = self.t();
                let k2 = self.t();
                self.emit(format!(
                    "{p} = getelementptr inbounds {}, ptr {ptr}, i64 {k}",
                    mem(elem)
                ));
                self.store_elem(elem, &v, &p);
                self.emit(format!("{k2} = add nuw i64 {k}, 1"));
                self.emit(format!("store i64 {k2}, ptr {i}"));
                self.emit(format!("br label %{head}"));
                self.block(&end);
            }
            _ => {
                // Copy from another array value.
                match self.expr(e) {
                    CVal::Arr { ptr: src, len } => {
                        let bytes = len.parse::<u64>().unwrap_or(0) * width(elem);
                        self.emit(format!(
                            "call void @llvm.memcpy.p0.p0.i64(ptr {ptr}, ptr {src}, i64 {bytes}, i1 false)"
                        ));
                    }
                    // An expression that does not finish (`return`, or a
                    // block that ends with one): nothing is copied, and the
                    // code after it is unreachable.
                    CVal::Never | CVal::Unit => {}
                    _ => unreachable!("an array filled from an array"),
                }
            }
        }
    }

    fn call(&mut self, path: &[Ident], args: &[Expr], e: &Expr) -> CVal {
        let mut target = self.resolve(path);
        // A generic callee: the instance for the call's type arguments.
        let mut csub: BTreeMap<String, TypeKind> = match (
            self.t.fns.get(&target),
            self.t.targs.get(&(e.span.file, e.span.lo, e.span.hi)),
        ) {
            (Some(sig), Some(targs)) => sig
                .generics
                .iter()
                .map(|g| g.name.clone())
                .zip(targs.iter().map(|a| crate::check::subst(a, &self.tsub)))
                .collect(),
            _ => BTreeMap::new(),
        };
        // A trait method runs its impl's function for `Self` (ADR-0046 §5).
        if let Some(sig) = self.t.fns.get(&target)
            && sig.trait_of.is_some()
        {
            let targs: Vec<TypeKind> = sig.generics.iter().map(|g| csub[&g.name].clone()).collect();
            let (t, a) = crate::check::dispatch(&self.t.fns, &self.t.trait_impls, &target, &targs)
                .expect("a lowered trait call has an impl");
            csub = self.t.fns[&t]
                .generics
                .iter()
                .map(|g| g.name.clone())
                .zip(a)
                .collect();
            target = t;
        }
        let param_tys: Vec<TypeKind> = self
            .t
            .fns
            .get(&target)
            .map(|f| {
                f.params
                    .iter()
                    .map(|p| crate::check::subst(p, &csub))
                    .collect()
            })
            .unwrap_or_default();
        let mut flat = Vec::new();
        let mut write_back = Vec::new();
        for (k, a) in args.iter().enumerate() {
            let ty = self.ty(a);
            let by_value = matches!(param_tys.get(k), Some(TypeKind::Array(..)));
            if let Some(TypeKind::Ref { mutable, inner }) = param_tys.get(k)
                && is_scalar_ty(&inner.kind)
            {
                let ptr = self.scalar_ref(a, &inner.kind, *mutable, &mut write_back);
                flat.push(format!("ptr {ptr}"));
                continue;
            }
            match self.expr(a) {
                // A data value is passed as a private copy; a reference as
                // the address of its place.
                CVal::Ptr { ptr, ty }
                    if matches!(
                        param_tys.get(k),
                        Some(TypeKind::Named { .. } | TypeKind::Vec(_) | TypeKind::Box(_))
                    ) =>
                {
                    let tmp = self.temp(&ty);
                    self.copy(&tmp, &ptr, &ty);
                    flat.push(format!("ptr {tmp}"));
                }
                CVal::Ptr { ptr, .. } => flat.push(format!("ptr {ptr}")),
                CVal::Arr { ptr, .. } if by_value => flat.push(format!("ptr {ptr}")),
                CVal::Arr { ptr, len } => {
                    flat.push(format!("ptr {ptr}"));
                    flat.push(format!("i64 {len}"));
                }
                CVal::Imm(v) => flat.push(format!("{} {v}", llty(&ty))),
                CVal::Unit => {}
                // An argument that returns: the call is unreachable.
                CVal::Never => match param_tys.get(k) {
                    Some(t) if is_mem(t) || is_array(t) || matches!(t, TypeKind::Array(..)) => {
                        flat.push("ptr undef".into());
                        if is_array(t) && !by_value {
                            flat.push("i64 undef".into());
                        }
                    }
                    _ if llty(&ty) != "void" => flat.push(format!("{} undef", llty(&ty))),
                    _ => {}
                },
            }
        }
        // `print_f64(x, decimals)` (ADR-0061 §6): Rust panics on a
        // precision above `u16::MAX`, so that is its precondition.
        if target == "print_f64" && !self.proved("E0801", e) {
            let d = flat[1].trim_start_matches("i64 ").to_string();
            let c = self.t();
            self.emit(format!("{c} = icmp ule i64 {d}, 65535"));
            self.check(&c, "`print_f64` decimals above 65535");
        }
        // The process ends (ADR-0091): no drop runs, as Rust's `exit`.
        if target == "std::process::exit" {
            self.emit(format!("call void @bmb_exit({})", flat.join(", ")));
            self.emit("unreachable");
            let after = self.l("after_exit");
            self.block(&after);
            return CVal::Never;
        }
        let (callee, ret) = if matches!(
            target.as_str(),
            "print_i64" | "print_u64" | "print_bytes" | "print_f64"
        ) {
            (format!("@bmb_{target}"), TypeKind::Unit)
        } else if target == "print_str" {
            // The bytes of the text (ADR-0050 §2).
            ("@bmb_print_bytes".to_string(), TypeKind::Unit)
        } else if target == "eprint_str" {
            ("@bmb_eprint_bytes".to_string(), TypeKind::Unit)
        } else if target == "std::env::args" {
            ("@bmb_args".to_string(), self.t.fns[&target].ret.clone())
        } else if target == "std::env::var" {
            ("@bmb_env_var".to_string(), self.t.fns[&target].ret.clone())
        } else if target == "std::time::monotonic_ms" {
            (
                "@bmb_monotonic_ms".to_string(),
                self.t.fns[&target].ret.clone(),
            )
        } else if target == "std::process::Child::id" {
            ("@bmb_child_id".to_string(), self.t.fns[&target].ret.clone())
        } else if sys::is_io(&target) {
            // Input and output (ADR-0091 §2): a `Result` through the
            // caller's memory.
            (sys::wrapper(&target), self.t.fns[&target].ret.clone())
        } else if csub.is_empty() {
            (fn_sym(&target), self.t.fns[&target].ret.clone())
        } else {
            let sig = &self.t.fns[&target];
            let args: Vec<TypeKind> = sig.generics.iter().map(|g| csub[&g.name].clone()).collect();
            let key = crate::verify::inst_key(&target, &args);
            let ret = crate::check::subst(&sig.ret, &csub);
            self.used.insert(ty_str(&ret), ret.clone());
            self.wants.push((key.clone(), target.clone(), csub));
            (fn_sym(&key), ret)
        };
        let v = if is_mem(&ret) || matches!(ret, TypeKind::Array(..)) {
            // A data or array result comes back through the caller's memory.
            let out = self.temp(&ret);
            flat.insert(0, format!("ptr {out}"));
            self.emit(format!("call void {callee}({})", flat.join(", ")));
            self.read(&out, &ret)
        } else if ret == TypeKind::Unit {
            self.emit(format!("call void {callee}({})", flat.join(", ")));
            CVal::Unit
        } else {
            let r = self.t();
            self.emit(format!(
                "{r} = call {} {callee}({})",
                llty(&ret),
                flat.join(", ")
            ));
            CVal::Imm(r)
        };
        for (tmp, back, t) in write_back {
            let x = self.t();
            self.emit(format!("{x} = load {}, ptr {tmp}", llty(&t)));
            match back {
                Back::Mem(place) => self.put(CVal::Imm(x), &place, &t),
                Back::Elem(elem, p) => self.store_elem(elem, &x, &p),
            }
        }
        v
    }

    /// The address passed for a scalar reference argument `a`: a local's or a reference parameter's slot itself; for a
    /// field or an element (stored in memory form), a temporary holding
    /// its value, copied back after the call when `mutable` (references
    /// are second-class, so nothing else sees the place meanwhile).
    fn scalar_ref(
        &mut self,
        a: &Expr,
        t: &TypeKind,
        mutable: bool,
        write_back: &mut Vec<(String, Back, TypeKind)>,
    ) -> String {
        let mut inner = match &a.kind {
            ExprKind::Ref { expr, .. } => expr.as_ref(),
            _ => a,
        };
        // `*x` of a scalar reference is the place its slot holds.
        if let ExprKind::Deref(x) = &inner.kind
            && matches!(&x.kind, ExprKind::Var(id) if matches!(self.slots[&id.name], Slot::Scalar { .. }))
        {
            inner = x;
        }
        if let ExprKind::Var(id) = &inner.kind
            && let Slot::Scalar { ptr, .. } = self.slots[&id.name].clone()
        {
            return ptr;
        }
        let tmp = self.alloca(llty(t));
        let place = match &inner.kind {
            ExprKind::Index { base, index }
                if matches!(base.kind, ExprKind::Var(_)) && !is_mem_elem(t) =>
            {
                let (p, ety) = self.elem_ptr(inner, base, index);
                let v = self.load_elem(ety, &p);
                self.emit(format!("store {} {v}, ptr {tmp}", llty(t)));
                if mutable {
                    write_back.push((tmp.clone(), Back::Elem(ety, p), t.clone()));
                }
                return tmp;
            }
            ExprKind::Var(_)
            | ExprKind::Deref(_)
            | ExprKind::Ref { .. }
            | ExprKind::Field { .. }
            | ExprKind::Index { .. }
                if rooted(inner) =>
            {
                self.place(inner).0
            }
            // A value lent for the call (`m.contains(&7)`, a field or an
            // element of a temporary): a temporary holds it.
            _ => {
                let v = self.expr(inner).imm();
                self.emit(format!("store {} {v}, ptr {tmp}", llty(t)));
                return tmp;
            }
        };
        let v = self.read(&place, t).imm();
        self.emit(format!("store {} {v}, ptr {tmp}", llty(t)));
        if mutable {
            write_back.push((tmp.clone(), Back::Mem(place), t.clone()));
        }
        tmp
    }

    // ---------- statements ----------

    fn block_expr(&mut self, b: &Block) -> CVal {
        for s in &b.stmts {
            let mark = self.pending.len();
            self.stmt(s);
            self.release(mark, CVal::Unit);
        }
        let v = match &b.tail {
            Some(t) => self.region(|g| g.expr(t)),
            None => CVal::Unit,
        };
        let freed = self
            .t
            .moves
            .get(&self.base)
            .is_some_and(|m| m.drops.contains_key(&(b.span.file, b.span.lo, b.span.hi)));
        if !freed {
            return v;
        }
        // The value may point into a buffer freed here.
        let v = self.detach(v);
        self.drop_block(b);
        v
    }

    fn stmt(&mut self, s: &Stmt) {
        match s {
            Stmt::LetFields { .. } => unreachable!("rejected by the checker (E0230)"),
            Stmt::Let { name, init, .. }
                if self.local_ty(&name.name).is_some_and(|t| is_mem(&t)) =>
            {
                let t = self.local_ty(&name.name).unwrap();
                let ptr = self.temp(&t);
                let v = self.expr(init);
                self.put(v, &ptr, &t);
                self.slots
                    .insert(name.name.clone(), Slot::Data { ptr, ty: t });
            }
            Stmt::Let { name, init, .. }
                if matches!(self.local_ty(&name.name),
                    Some(TypeKind::Array(el, _)) if is_mem_elem(&el.kind)) =>
            {
                let t = self.local_ty(&name.name).unwrap();
                let TypeKind::Array(el, n) = &t else {
                    unreachable!()
                };
                let ptr = self.temp(&t);
                self.init_data_array(init, &ptr, &t);
                self.slots.insert(
                    name.name.clone(),
                    Slot::Arr {
                        ptr,
                        len: n.to_string(),
                        elem: elem_kind(&el.kind),
                        ety: el.kind.clone(),
                    },
                );
            }
            Stmt::Let { name, ty, init, .. } => {
                match &self.local_ty(&name.name).unwrap_or(ty.kind.clone()) {
                    TypeKind::Array(el, n) => {
                        let elem = elem_kind(&el.kind);
                        let ptr = self.alloca(&format!("[{n} x {}]", mem(elem)));
                        self.init_array(init, &ptr, elem);
                        self.slots.insert(
                            name.name.clone(),
                            Slot::Arr {
                                ptr,
                                len: n.to_string(),
                                elem,
                                ety: el.kind.clone(),
                            },
                        );
                    }
                    // `()` has no bits to keep (as in `bind`): the local
                    // has no slot and reading it is the unit value.
                    TypeKind::Unit => {
                        self.expr(init);
                    }
                    t => {
                        let lt = llty(t);
                        let ptr = self.alloca(lt);
                        let v = self.expr(init).imm();
                        self.emit(format!("store {lt} {v}, ptr {ptr}"));
                        self.slots
                            .insert(name.name.clone(), Slot::Scalar { ptr, ty: lt });
                    }
                }
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => match &target.kind {
                // `*u = ()` through a reference to `()`, which has no slot.
                ExprKind::Deref(x) if matches!(&x.kind, ExprKind::Var(id) if !self.slots.contains_key(&id.name)) =>
                {
                    self.expr(value);
                }
                // `*x = v` through a scalar reference parameter.
                ExprKind::Deref(x) if matches!(&x.kind, ExprKind::Var(id) if matches!(self.slots[&id.name], Slot::Scalar { .. })) =>
                {
                    let ExprKind::Var(id) = &x.kind else {
                        unreachable!()
                    };
                    let Slot::Scalar { ptr, ty } = self.slots[&id.name].clone() else {
                        unreachable!()
                    };
                    let v = self.expr(value).imm();
                    self.emit(format!("store {ty} {v}, ptr {ptr}"));
                }
                // A `()` local has no slot.
                ExprKind::Var(_) if self.ty(target) == TypeKind::Unit => {
                    self.expr(value);
                }
                ExprKind::Var(id) => match self.slots[&id.name].clone() {
                    Slot::Scalar { ptr, ty } => {
                        let v = self.expr(value).imm();
                        self.emit(format!("store {ty} {v}, ptr {ptr}"));
                    }
                    Slot::Arr { ptr, ety, .. } if is_mem_elem(&ety) => {
                        let t = self.local_ty(&id.name).unwrap();
                        self.init_data_array(value, &ptr, &t);
                    }
                    Slot::Arr { ptr, elem, .. } => self.init_array(value, &ptr, elem),
                    Slot::Data { ptr, ty } => {
                        let v = self.expr(value);
                        if self.replaces(*span) {
                            self.drop_at(&ptr, &ty);
                        }
                        for q in self.partial_replaces(*span) {
                            self.drop_path(&q);
                        }
                        self.put(v, &ptr, &ty);
                    }
                },
                ExprKind::Index { base, .. }
                    if match &base.kind {
                        ExprKind::Var(id) => match &self.slots[&id.name] {
                            Slot::Arr { ety, .. } => is_mem_elem(ety),
                            Slot::Data { ty, .. } => is_vec(ty) && is_mem_elem(&vec_elem(ty)),
                            Slot::Scalar { .. } => false,
                        },
                        // An array field.
                        // An element of an array field or of an inner array.
                        _ => true,
                    } =>
                {
                    // Rust evaluates the value, then the place; an owned
                    // element replaced is dropped.
                    let v = self.expr(value);
                    let (p, t) = self.place(target);
                    if self.replaces(*span) {
                        self.drop_at(&p, &t);
                    }
                    self.put(v, &p, &t);
                }
                // The value, then the place, as above: the value may change
                // the index or grow the `Vec`.
                ExprKind::Index { base, index } => {
                    let v = self.expr(value).imm();
                    let (ptr, ty) = self.elem_ptr(target, base, index);
                    self.store_elem(ty, &v, &ptr);
                }
                _ => {
                    let v = self.expr(value);
                    let (p, t) = self.place(target);
                    if self.replaces(*span) {
                        self.drop_at(&p, &t);
                    }
                    for q in self.partial_replaces(*span) {
                        self.drop_path(&q);
                    }
                    self.put(v, &p, &t);
                }
            },
            Stmt::While {
                label, cond, body, ..
            } => {
                let head = self.l("while");
                let lb = self.l("body");
                let end = self.l("endwhile");
                self.emit(format!("br label %{head}"));
                self.block(&head);
                let c = self.region(|g| g.expr(cond)).imm();
                self.emit(format!("br i1 {c}, label %{lb}, label %{end}"));
                self.block(&lb);
                self.loops.push(GLoop {
                    label: label.as_ref().map(|l| l.name.clone()),
                    head: head.clone(),
                    end: end.clone(),
                    mark: self.pending.len(),
                    backs: self.backs.len(),
                    slot: None,
                    ty: TypeKind::Unit,
                });
                self.block_expr(body);
                self.loops.pop();
                self.emit(format!("br label %{head}"));
                self.block(&end);
            }
            // The bounds once, then `i` from `lo` while `i < hi` (`<=`);
            // `continue` goes to the step, which for `lo..=hi` leaves at
            // `i == hi` so that `i + 1` never passes the type's maximum.
            Stmt::For {
                label,
                var,
                lo,
                hi,
                inclusive,
                body,
                ..
            } => {
                let t = self.local_ty(&var.name).expect("checked `for` variable");
                let lt = llty(&t);
                let (lt_op, le_op) = if t.is_signed() {
                    ("slt", "sle")
                } else {
                    ("ult", "ule")
                };
                let ptr = self.alloca(lt);
                let a = self.region(|g| g.expr(lo)).imm();
                self.emit(format!("store {lt} {a}, ptr {ptr}"));
                let b = self.region(|g| g.expr(hi)).imm();
                self.slots.insert(
                    var.name.clone(),
                    Slot::Scalar {
                        ptr: ptr.clone(),
                        ty: lt,
                    },
                );
                let head = self.l("for");
                let lb = self.l("body");
                let next = self.l("next");
                let end = self.l("endfor");
                self.emit(format!("br label %{head}"));
                self.block(&head);
                let i = self.t();
                self.emit(format!("{i} = load {lt}, ptr {ptr}"));
                let c = self.t();
                let op = if *inclusive { le_op } else { lt_op };
                self.emit(format!("{c} = icmp {op} {lt} {i}, {b}"));
                self.emit(format!("br i1 {c}, label %{lb}, label %{end}"));
                self.block(&lb);
                self.loops.push(GLoop {
                    label: label.as_ref().map(|l| l.name.clone()),
                    head: next.clone(),
                    end: end.clone(),
                    mark: self.pending.len(),
                    backs: self.backs.len(),
                    slot: None,
                    ty: TypeKind::Unit,
                });
                self.block_expr(body);
                self.loops.pop();
                self.emit(format!("br label %{next}"));
                self.block(&next);
                let i = self.t();
                self.emit(format!("{i} = load {lt}, ptr {ptr}"));
                if *inclusive {
                    let at_end = self.t();
                    let step = self.l("step");
                    self.emit(format!("{at_end} = icmp eq {lt} {i}, {b}"));
                    self.emit(format!("br i1 {at_end}, label %{end}, label %{step}"));
                    self.block(&step);
                }
                let n = self.t();
                self.emit(format!("{n} = add {lt} {i}, 1"));
                self.emit(format!("store {lt} {n}, ptr {ptr}"));
                self.emit(format!("br label %{head}"));
                self.block(&end);
            }
            // Proof-only statements: no code (ghost code is erased, ADR-0062 §2).
            Stmt::Assert { .. } | Stmt::Assume { .. } | Stmt::Proof { .. } => {}
            // A discarded value is dropped (a local named here is moved).
            Stmt::Expr(e) => {
                let v = self.expr(e);
                if let CVal::Ptr { ptr, ty } = v {
                    self.drop_at(&ptr, &ty);
                }
            }
        }
    }
}

/// A function to lower: its symbol path, the definition, its unit, its
/// syntax, and the type arguments of an instance (ADR-0046 §5).
type Lowering<'p> = (
    String,
    String,
    String,
    &'p FnDef,
    BTreeMap<String, TypeKind>,
);

/// The first lines of every module: the declarations before the type
/// definitions.
const HEAD: &str = "; generated by bmb (ADR-0017 semantics; checks only where proofs are missing)\n\
         @bmb.fmt = private unnamed_addr constant [6 x i8] c\"%lld\\0A\\00\"\n\
         declare i32 @printf(ptr, ...)\n\
         declare void @llvm.trap() noreturn nounwind\n\
         declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)\n\
         declare void @llvm.memmove.p0.p0.i64(ptr, ptr, i64, i1)\n";

/// The module's head after the type definitions and the heap runtime: the
/// arithmetic intrinsics, the print helpers, the output check and the trap.
///
/// The output check (`bmb_out_check`) is what a failed write to standard
/// output does, wherever it surfaces (a `print_*`, the flush before
/// `eprint_str`, at `std::process::exit`, at the end of `main` or before a
/// trap): a closed pipe (`EPIPE`) ends the process with 141, as SIGPIPE
/// would; a closed descriptor (`EBADF`) is ignored, as Rust's `print!`
/// ignores it; any other failure writes `failed printing to stdout: REASON`
/// (`perror`: libc's `strerror` text) to standard error and ends the process
/// with 101, as the panic of Rust's `print!` does. stage0 answers the same
/// way (`stdout_failed` below).
fn head_rest() -> String {
    let mut ir = String::new();
    ir.push_str("declare i64 @llvm.umin.i64(i64, i64)\n");
    for s in ["s", "u"] {
        for op in ["add", "sub", "mul"] {
            let _ = writeln!(
                ir,
                "declare {{i64, i1}} @llvm.{s}{op}.with.overflow.i64(i64, i64)"
            );
        }
        for op in ["add", "sub"] {
            let _ = writeln!(ir, "declare i64 @llvm.{s}{op}.sat.i64(i64, i64)");
        }
    }
    ir.push_str(
        "define internal void @bmb_print_i64(i64 %x) {\n  %r = call i32 (ptr, ...) @printf(ptr @bmb.fmt, i64 %x)\n  %bad = icmp slt i32 %r, 0\n  call void @bmb_out_check(i1 %bad)\n  ret void\n}\n\
         @bmb.fmtu = private unnamed_addr constant [6 x i8] c\"%llu\\0A\\00\"\n\
         define internal void @bmb_print_u64(i64 %x) {\n  %r = call i32 (ptr, ...) @printf(ptr @bmb.fmtu, i64 %x)\n  %bad = icmp slt i32 %r, 0\n  call void @bmb_out_check(i1 %bad)\n  ret void\n}\n\
         @stdout = external global ptr\n\
         declare i64 @fwrite(ptr, i64, i64, ptr)\n\
         define internal void @bmb_print_bytes(ptr %p, i64 %n) {\n  %f = load ptr, ptr @stdout\n  %w = call i64 @fwrite(ptr %p, i64 1, i64 %n, ptr %f)\n  %bad = icmp ne i64 %w, %n\n  call void @bmb_out_check(i1 %bad)\n  ret void\n}\n\
         declare i32 @fflush(ptr)\n\
         declare ptr @__errno_location()\n\
         declare ptr @signal(i32, ptr)\n\
         declare void @_exit(i32) noreturn\n\
         declare void @perror(ptr)\n\
         @bmb.outfail = private unnamed_addr constant [26 x i8] c\"failed printing to stdout\\00\"\n\
         define internal void @bmb_out_check(i1 %bad) {\nentry:\n  br i1 %bad, label %failed, label %ok\nfailed:\n  %ep = call ptr @__errno_location()\n  %e = load i32, ptr %ep\n  %pipe = icmp eq i32 %e, 32\n  br i1 %pipe, label %closed, label %open\nclosed:\n  call void @_exit(i32 141)\n  unreachable\nopen:\n  %none = icmp eq i32 %e, 9\n  br i1 %none, label %ok, label %other\nother:\n  call void @perror(ptr @bmb.outfail)\n  call void @_exit(i32 101)\n  unreachable\nok:\n  ret void\n}\n\
         define internal void @bmb_flush_out() {\n  %o = load ptr, ptr @stdout\n  %r = call i32 @fflush(ptr %o)\n  %bad = icmp ne i32 %r, 0\n  call void @bmb_out_check(i1 %bad)\n  ret void\n}\n\
         define internal void @bmb_trap() cold noreturn nounwind {\n  call void @bmb_flush_out()\n  call i32 @fflush(ptr null)\n  call void @llvm.trap()\n  unreachable\n}\n",
    );
    ir
}

/// The exit status of a command whose standard output is closed: that of a
/// process ended by SIGPIPE.
pub const CLOSED_STDOUT: i32 = 141;

/// The exit status of a command that could not write its standard output
/// for another reason: that of a Rust panic, which `print!` would be.
pub const FAILED_STDOUT: i32 = 101;

/// The line a failed write to standard output leaves on standard error, as
/// the runtime of a built program writes it (`bmb_out_check`
/// of `head_rest`): libc's `strerror` text, which is Rust's without its
/// ` (os error N)`.
pub fn stdout_failure(e: &std::io::Error) -> String {
    let text = e.to_string();
    let reason = match e.raw_os_error() {
        Some(n) => text
            .strip_suffix(&format!(" (os error {n})"))
            .unwrap_or(&text),
        None => &text,
    };
    format!("failed printing to stdout: {reason}")
}

/// Ends the process after a failed write to standard output: quietly with
/// `CLOSED_STDOUT` when it is closed, and otherwise with
/// `stdout_failure` on standard error and `FAILED_STDOUT`, without a
/// panic. A built program ends the same way.
pub fn stdout_failed(e: &std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(CLOSED_STDOUT)
    }
    eprintln!("{}", stdout_failure(e));
    std::process::exit(FAILED_STDOUT)
}

/// The constant IR texts of the code generator by name (`bmb dump
/// runtime`): what a port holds as generated text
/// (`scripts/codegen_text.py`).
pub fn runtime_texts() -> Vec<(&'static str, String)> {
    let mut texts = vec![
        ("head", HEAD.to_string()),
        ("head_rest", head_rest()),
        ("heap_runtime", HEAP_RUNTIME.to_string()),
        ("vec_runtime", VEC_RUNTIME.to_string()),
        ("print_f64", PRINT_F64.to_string()),
        ("text_cmp", text::TEXT_CMP.to_string()),
        ("text_grow", text::TEXT_GROW.to_string()),
        ("text_utf8", text::TEXT_UTF8.to_string()),
        ("vec_more", VEC_MORE.to_string()),
    ];
    texts.extend(sys::texts());
    texts
}

pub struct Module {
    pub ir: String,
    /// Runtime checks left in the IR because their obligation is unproved.
    pub checks: u32,
    /// The same by definition (an instance under its generic definition).
    pub checks_by: BTreeMap<String, u32>,
    pub main: Option<String>,
}

/// Emits one LLVM module for the whole program. The module is the whole
/// program (closed world): every function, including the BMB
/// `main` and the print helper, has `internal` linkage, so LLVM may inline
/// and drop them freely. Only the C entry point `@main` is external.
pub fn emit(p: &Program, t: &Tables, proven: &BTreeSet<ObKey>) -> Module {
    emit_with(p, t, proven, None)
}

/// As `emit`, taking the IR of each definition from the incremental cache
/// when its key (source, callee signatures, usable proofs inside it) is
/// unchanged, and storing what it lowers. Each definition's
/// IR depends only on those, so the module is the same either way.
pub fn emit_with(
    p: &Program,
    t: &Tables,
    proven: &BTreeSet<ObKey>,
    mut incr: Option<&mut crate::incremental::Session>,
) -> Module {
    // Text is bytes and a `char` a `u32` here (ADR-0050 §4).
    let lowered = t.lowered();
    let t = &lowered;
    let mut defs = crate::check::defs_of(p, &t.fns);
    defs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut ir = String::from(HEAD);
    let types_at = ir.len();
    let uses_vec = all_types(t, &[]).into_iter().any(|x| holds_vec(x, t));
    let owns = |x: &TypeKind| crate::check::is_move(value_ty(x), &t.adts);
    let uses_heap =
        uses_vec || t.types.values().any(owns) || t.locals.values().any(|m| m.values().any(owns));
    if uses_heap {
        ir.push_str(HEAP_RUNTIME);
    }
    if uses_vec {
        ir.push_str(VEC_RUNTIME);
    }
    ir.push_str(&head_rest());
    let mut checks = 0;
    let mut checks_by: BTreeMap<String, u32> = BTreeMap::new();
    let mut main = None;
    // Generic functions are lowered per instance a lowered function calls
    // (ADR-0046 §5), after the definitions, in the order they are reached.
    let by_path: BTreeMap<String, (String, &FnDef)> = defs
        .iter()
        .map(|(p, m, f)| (p.clone(), (m.clone(), *f)))
        .collect();
    let mut queue: std::collections::VecDeque<Lowering> = defs
        .iter()
        .filter(|(p, _, f)| f.kind == FnKind::Exec && t.fns[p].generics.is_empty())
        .map(|(p, m, f)| (p.clone(), p.clone(), m.clone(), *f, BTreeMap::new()))
        .collect();
    let mut lowered: BTreeSet<String> = queue.iter().map(|q| q.0.clone()).collect();
    let mut used_types: BTreeMap<String, TypeKind> = BTreeMap::new();
    // The proved obligations by place (file, start, end, code), so that a
    // definition's are found by its span without a scan of all of them.
    let by_place: BTreeSet<(u32, u32, u32, &'static str)> = if incr.is_some() {
        proven
            .iter()
            .map(|&(c, file, lo, hi)| (file, lo, hi, c))
            .collect()
    } else {
        BTreeSet::new()
    };
    while let Some((path, base, mod_path, f, tsub)) = queue.pop_front() {
        let instance = !tsub.is_empty();
        // The entry point is a unit's `main`, not an `impl` function.
        if f.name.name == "main" && path == format!("{mod_path}::main") {
            main = Some(path.clone());
        }
        // In the order of `proven` (by code, then place), as before.
        let usable: Vec<ObKey> = if incr.is_some() {
            let mut v: Vec<ObKey> = by_place
                .range((f.span.file, f.span.lo, 0, "")..)
                .take_while(|(file, lo, _, _)| *file == f.span.file && *lo <= f.span.hi)
                .filter(|(_, _, hi, _)| *hi <= f.span.hi)
                .map(|&(file, lo, hi, c)| (c, file, lo, hi))
                .collect();
            v.sort();
            v
        } else {
            Vec::new()
        };
        // An instance is stored under its own key, with
        // the instances it calls and the types it uses.
        let targs: Vec<TypeKind> = t.fns[&base]
            .generics
            .iter()
            .map(|g| tsub.get(&g.name).cloned().unwrap_or(TypeKind::Error))
            .collect();
        let inst: crate::incremental::Instance = instance.then_some((path.as_str(), &targs[..]));
        let hit = incr
            .as_ref()
            .and_then(|s| s.ir_lookup(&base, inst, f.span, &usable));
        if let Some(h) = &hit
            && !incr.as_ref().is_some_and(|s| s.audit())
        {
            checks += h.checks;
            *checks_by.entry(base.clone()).or_default() += h.checks;
            ir.push_str(&h.ir);
            if let Some(s) = incr.as_mut() {
                s.stats.ir_reused.push(path.clone());
            }
            used_types.extend(h.deps.used.iter().map(|t| (ty_str(t), t.clone())));
            for (key, callee, csub) in h.deps.wants.clone() {
                if lowered.insert(key.clone()) {
                    let (m, cf) = &by_path[&callee];
                    queue.push_back((key, callee, m.clone(), *cf, csub));
                }
            }
            continue;
        }
        let mut g = Gen {
            t,
            proven,
            path: path.clone(),
            base: base.clone(),
            tsub,
            wants: Vec::new(),
            used: BTreeMap::new(),
            mod_path,
            out: String::new(),
            allocas: String::new(),
            tmp: 0,
            label: 0,
            slots: BTreeMap::new(),
            checks: 0,
            pending: Vec::new(),
            backs: Vec::new(),
            globals: String::new(),
            ret: TypeKind::Unit,
            loops: Vec::new(),
        };
        let mut sig = t.fns[&base].clone();
        sig.params = sig.params.iter().map(|p| g.inst(p)).collect();
        sig.ret = g.inst(&sig.ret);
        g.ret = sig.ret.clone();
        let mut params = Vec::new();
        for (prm, pty) in f.params.iter().zip(&sig.params) {
            let n = &prm.name.name;
            match pty {
                // `&T` / `&mut T` of a struct, an enum or a `Vec`: its address.
                TypeKind::Ref { mutable, .. } if is_mem(pty) && !is_array(pty) => {
                    let attr = if *mutable { "noalias " } else { "readonly " };
                    params.push(format!("ptr {attr}%\"{n}.ptr\""));
                    g.slots.insert(
                        n.clone(),
                        Slot::Data {
                            ptr: format!("%\"{n}.ptr\""),
                            ty: value_ty(pty).clone(),
                        },
                    );
                }
                // `&T` / `&mut T` of a scalar: the
                // caller's slot, read and written through as the local's.
                TypeKind::Ref { mutable, inner } if is_scalar_ty(&inner.kind) => {
                    let attr = if *mutable { "noalias " } else { "readonly " };
                    params.push(format!("ptr {attr}%\"{n}.ptr\""));
                    g.slots.insert(
                        n.clone(),
                        Slot::Scalar {
                            ptr: format!("%\"{n}.ptr\""),
                            ty: llty(&inner.kind),
                        },
                    );
                }
                TypeKind::Ref { mutable, .. } => {
                    let attr = if *mutable { "noalias " } else { "readonly " };
                    params.push(format!("ptr {attr}%\"{n}.ptr\""));
                    params.push(format!("i64 %\"{n}.len\""));
                    let elem = elem_kind(&elem_of(pty));
                    g.slots.insert(
                        n.clone(),
                        Slot::Arr {
                            ptr: format!("%\"{n}.ptr\""),
                            len: format!("%\"{n}.len\""),
                            elem,
                            ety: elem_of(pty),
                        },
                    );
                }
                // A data value: the caller passes a private copy (of a
                // `Vec`, its header: the callee owns the buffer).
                _ if is_mem(pty) => {
                    params.push(format!("ptr readonly %\"{n}.in\""));
                    g.slots.insert(
                        n.clone(),
                        Slot::Data {
                            ptr: format!("%\"{n}.in\""),
                            ty: pty.clone(),
                        },
                    );
                }
                TypeKind::Array(el, len) => {
                    // Arrays by value: copied into a local.
                    let elem = elem_kind(&el.kind);
                    params.push(format!("ptr %\"{n}.in\""));
                    let ptr = g.temp(pty);
                    g.copy(&ptr, &format!("%\"{n}.in\""), pty);
                    g.slots.insert(
                        n.clone(),
                        Slot::Arr {
                            ptr,
                            len: len.to_string(),
                            elem,
                            ety: el.kind.clone(),
                        },
                    );
                }
                // A `()` parameter is not passed: a call drops the
                // argument (`CVal::Unit`).
                TypeKind::Unit => {}
                ty => {
                    let lt = llty(ty);
                    // `.in`: no source name has a dot, so a parameter named
                    // `entry` or `t1` cannot meet a label or a temporary.
                    params.push(format!("{lt} %\"{n}.in\""));
                    let ptr = g.alloca(lt);
                    g.emit(format!("store {lt} %\"{n}.in\", ptr {ptr}"));
                    g.slots.insert(n.clone(), Slot::Scalar { ptr, ty: lt });
                }
            }
        }
        let rv = g.block_expr(&f.body);
        g.emit_return(rv);
        let ret = if g.ret_in_memory() {
            // A data or array result is written to the caller's memory.
            params.insert(0, "ptr noalias %\"ret.out\"".into());
            "void"
        } else {
            llty(&sig.ret)
        };
        checks += g.checks;
        *checks_by.entry(base.clone()).or_default() += g.checks;
        let frag = format!(
            "\n{}define internal {ret} {}({}) {{\nentry:\n{}{}}}\n",
            g.globals,
            fn_sym(&path),
            params.join(", "),
            g.allocas,
            g.out
        );
        let deps = crate::incremental::IrDeps {
            wants: g.wants.clone(),
            used: g.used.values().cloned().collect(),
        };
        if let Some(s) = incr.as_mut() {
            s.stats.lowered.push(path.clone());
            if let Some(h) = &hit
                && (h.ir != frag
                    || h.checks != g.checks
                    || h.deps.wants != deps.wants
                    || h.deps.used != deps.used)
            {
                s.stats.audit_mismatches.push(path.clone());
            }
            s.ir_record(&base, inst, f.span, &usable, &frag, g.checks, &deps);
        }
        ir.push_str(&frag);
        used_types.extend(g.used);
        for (key, callee, csub) in g.wants {
            if lowered.insert(key.clone()) {
                let (m, cf) = &by_path[&callee];
                queue.push_back((key, callee, m.clone(), *cf, csub));
            }
        }
    }
    // `print_f64(x, decimals)` (ADR-0061 §6), when called: Rust's `{:.N}`
    // through glibc's `%.*f` (exact, ties to even); NaN is `NaN`.
    if ir.contains("@bmb_print_f64(") {
        ir.push_str(PRINT_F64);
    }
    // The system interface (ADR-0091 §4), each part when called; before
    // the text runtime, which it may call (`bmb_utf8_valid`).
    let mut sys_runtime = sys::runtime(&ir);
    sys_runtime.push_str(&sys::io_runtime(&ir, t));
    sys_runtime.push_str(&sys::env_runtime(&ir, t));
    let helpers = sys::helpers(&sys_runtime);
    sys_runtime.push_str(&helpers);
    ir.push_str(&sys_runtime);
    // Text (ADR-0050 §4), when used.
    if ir.contains("@bmb_str_cmp(") {
        ir.push_str(text::TEXT_CMP);
    }
    if ir.contains("@bmb_str_append(") || ir.contains("@bmb_str_push_char(") {
        ir.push_str(text::TEXT_GROW);
    }
    if ir.contains("@bmb_vec_more(") {
        ir.push_str(VEC_MORE);
    }
    if ir.contains("@bmb_utf8_valid(") {
        ir.push_str(text::TEXT_UTF8);
    }

    let extra: Vec<TypeKind> = used_types.into_values().collect();
    let mut glue = drop_glue(t, &extra);
    glue.push_str(&clone_glue(t, &extra, &ir));
    // The `Vec` header first: data types and glue use it.
    let header = if uses_vec {
        "%bmb.vec = type { ptr, i64, i64 }\n"
    } else {
        ""
    };
    ir.insert_str(types_at, &format!("{header}{}{glue}", type_defs(t, &extra)));
    if let Some(m) = &main {
        // The arguments are kept for `std::env::args` when it is called.
        let (params, keep) = if sys_runtime.contains("@bmb.argv") {
            (
                "i32 %argc, ptr %argv",
                "  store i32 %argc, ptr @bmb.argc\n  store ptr %argv, ptr @bmb.argv\n",
            )
        } else {
            ("", "")
        };
        // A program with recursion runs on a large stack (ADR-0091 §5).
        let deep = t
            .recursive
            .keys()
            .any(|p| t.fns.get(p).is_some_and(|s| s.kind == FnKind::Exec));
        let run = if deep {
            ir.push_str(&sys::big_stack(&fn_sym(m)));
            "@bmb_big_stack".to_string()
        } else {
            fn_sym(m)
        };
        let _ = write!(
            ir,
            "\ndefine i32 @main({params}) {{\n{keep}  call ptr @signal(i32 13, ptr inttoptr (i64 1 to ptr))\n  call void {run}()\n  call void @bmb_flush_out()\n  ret i32 0\n}}\n"
        );
    }
    Module {
        ir,
        checks,
        checks_by,
        main,
    }
}
