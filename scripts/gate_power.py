#!/usr/bin/env python3
"""Detection power of the gate against prover and code-generator defects.

  gate_power.py check                  every mutant applies to the current sources
  gate_power.py check --compile --work DIR [--only ID,..]
                                       and compiles without a warning (minutes each)
  gate_power.py run --work DIR --out FILE.jsonl [--only ID,..]
  gate_power.py table FILE.jsonl       Markdown table and the catch rate

Each mutant is one plausible defect in `compiler/src/verify.rs`,
`compiler/src/codegen.rs`, `compiler/src/check.rs`, `compiler/src/subproof.rs`, `compiler/src/weaken.rs`, `compiler/src/map.rs`, `compiler/src/lib.rs`, `compiler/src/cache.rs` or `compiler/src/incremental.rs`: an encoding with the wrong sign or bound, an
obligation that is never sent, a havoc that forgets a variable, a code
generator that emits the wrong instruction or drops a check it may not drop,
a checker that lets ghost code run executable code.
`run` applies them one at a time to a detached worktree of HEAD (DIR) and runs
the whole gate there (`scripts/check.sh`) after `cargo fmt` (formatting
must not be what catches a defect); the gate catches a mutant when it exits
non-zero in its jobs, and `detected_by` names the jobs that failed. A run that
ended before the jobs (formatting, clippy, the build: `stage` names the step)
or at the time limit is `invalid`, not a catch (seven mutants
were once counted as caught by an unused-variable warning): the mutant is
rewritten to compile cleanly, which `check --compile` tells without a gate
run. The row's `commit` is the commit of the mutated tree. A run takes the
gate lock (scripts/with_gate_lock.sh) before its clock starts. Classes: `unsound` (a false program could be proved),
`incomplete` (a true program could fail), `encoding` (a query departs from
the adopted encoding: true facts, at another cost), `miscompile` (a proved program could
run wrongly). A mutant the gate misses is either a gap (a test is added for
it) or equivalent (no program can tell, reasoned in `note`).
Standard library only.
"""
import argparse
import json
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
V, C, K = "compiler/src/verify.rs", "compiler/src/codegen.rs", "compiler/src/check.rs"
S = "compiler/src/subproof.rs"
VI = "compiler/src/verify/invariants.rs"
W = "compiler/src/weaken.rs"
VT, CT = "compiler/src/verify/text.rs", "compiler/src/codegen/text.rs"
M = "compiler/src/map.rs"
L = "compiler/src/lib.rs"
I = "compiler/src/incremental.rs"
F = "compiler/src/fmt.rs"
A = "compiler/src/cache.rs"

# (id, class, file, old, new, what)
MUTANTS = [
    ("v-read-index-le", "unsound", V,
     '''                    e.span,
                    "index may be out of bounds",
                    format!("(and (<= 0 {i}) (< {i} {len}))"),''',
     '''                    e.span,
                    "index may be out of bounds",
                    format!("(and (<= 0 {i}) (<= {i} {len}))"),''',
     "reading a[len] is allowed"),
    ("v-store-index-le", "unsound", V,
     '''                        e.span,
                        "index may be out of bounds",
                        format!("(and (<= 0 {i}) (< {i} {len}))"),''',
     '''                        e.span,
                        "index may be out of bounds",
                        format!("(and (<= 0 {i}) (<= {i} {len}))"),''',
     "writing a[len] is allowed"),
    ("v-div-zero-dropped", "unsound", V,
     '''                            "divisor may be zero",
                            format!("(not (= {rt} 0))"),''',
     '''                            "divisor may be zero",
                            "true".to_string(),''',
     "division by zero is never an obligation"),
    ("v-min-rem-dropped", "unsound", V,
     '''                                format!(
                                    "(not (and (= {lt} {}) (= {rt} (- 1))))",
                                    num(i.min_value())
                                ),''',
     '''                                "true".to_string(),''',
     "T::MIN % -1 is never an obligation"),
    ("v-neg-overflow-dropped", "unsound", V,
     '''self.oblige("E0803", e.span, "negation may overflow", r);''',
     '''let _ = ("E0803", e.span, "negation may overflow", r);''',
     "-i64::MIN is never an obligation"),
    ("v-sub-swapped", "unsound", V,
     '''                let t = match op {
                    BinOp::Add => format!("(+ {lt} {rt})"),
                    BinOp::Sub => format!("(- {lt} {rt})"),''',
     '''                let t = match op {
                    BinOp::Add => format!("(+ {lt} {rt})"),
                    BinOp::Sub => format!("(- {rt} {lt})"),''',
     "a - b is encoded as b - a"),
    ("v-mul-as-add", "unsound", V,
     '''                    BinOp::Mul => {
                        self.mul_facts(&lt, &rt);
                        format!("(* {lt} {rt})")''',
     '''                    BinOp::Mul => {
                        self.mul_facts(&lt, &rt);
                        format!("(+ {lt} {rt})")''',
     "a * b is encoded as a + b"),
    ("v-spec-lt-as-le", "unsound", V,
     '''                BinOp::Lt => format!("(and ({le} {a} {b}) (not (= {a} {b})))"),''',
     '''                BinOp::Lt => format!("({le} {a} {b})"),''',
     "for a type parameter bounded by Ord, a < b means a <= b (contracts and code share `ord_term`)"),
    ("v-lt-as-le", "unsound", V,
     '''                BinOp::Lt => "<",
                BinOp::Le => "<=",''',
     '''                BinOp::Lt => "<=",
                BinOp::Le => "<=",''',
     "a < b is encoded as a <= b"),
    ("v-ge-as-gt", "unsound", V,
     '''                BinOp::Gt => ">",
                _ => ">=",''',
     '''                BinOp::Gt => ">",
                _ => ">",''',
     "a >= b is encoded as a > b"),
    ("v-or-guard", "unsound", V,
     '''(format!("(not {lt})"), "or")''',
     '''(lt.clone(), "or")''',
     "the right operand of || is assumed to run when the left is true"),
    ("v-element-range-dropped", "incomplete", V,
     '''                if let Some(r) = range(&self.ty(e), &t) {
                    self.pc.push(r);
                }''',
     '''                if let Some(r) = range(&self.ty(e), &t) {
                    let _ = r;
                }''',
     "array elements read lose their type range"),
    ("v-i64-range-plus-one", "unsound", V,
     '''        num(i.min_value()),
        num(i.max_value())''',
     '''        num(i.min_value()),
        num(i.max_value() + i128::from(i.signed() && i.bits() == 64))''',
     "i64 overflow by one is allowed"),
    ("v-u64-range-minus-one", "unsound", V,
     '''        num(i.min_value()),
        num(i.max_value())''',
     '''        num(i.min_value() - i128::from(!i.signed() && i.bits() == 64)),
        num(i.max_value())''',
     "unsigned underflow to -1 is allowed"),
    ("v-invariant-entry-dropped", "unsound", V,
     '''self.oblige("E0806", inv.span, "loop invariant may not hold on entry", g);''',
     '''let _ = ("E0806", inv.span, "loop invariant may not hold on entry", g);''',
     "invariants are assumed without holding on entry"),
    ("v-invariant-preserved-dropped", "unsound", V,
     '''self.oblige("E0807", inv.span, "loop invariant may not be preserved", g);''',
     '''let _ = ("E0807", inv.span, "loop invariant may not be preserved", g);''',
     "invariants are assumed without being preserved"),
    ("v-decreases-unbounded", "unsound", V,
     '''                "`decreases` may not decrease or may be negative",
                format!("(and (<= 0 {d0}) (< {d1} {d0}))"),''',
     '''                "`decreases` may not decrease or may be negative",
                format!("(< {d1} {d0})"),''',
     "a loop measure may go below zero"),
    ("v-havoc-skipped", "unsound", V,
     '''        for v in &self.in_binding_order(&modified) {
            let Some(cur) = self.vars.get(v).cloned() else {''',
     '''        for v in self.in_binding_order(&modified).iter().take(0) {
            let Some(cur) = self.vars.get(v).cloned() else {''',
     "variables a loop assigns keep their entry values"),
    ("v-mut-param-havoc-skipped", "unsound", V,
     '''Some(n) => mut_params.contains(n).then(|| n.to_string()),''',
     '''Some(n) => mut_params.contains(n).then(|| n.to_string()).filter(|_| false),''',
     "a loop that writes through a &mut parameter keeps its entry contents"),
    ("v-call-requires-dropped", "unsound", V,
     '''            self.oblige(
                "E0801",''',
     '''            let _ = (
                "E0801",''',
     "callee preconditions are never obligations"),
    ("v-ensures-dropped", "unsound", V,
     '''            self.oblige(
                "E0802",''',
     '''            let _ = (
                "E0802",''',
     "postconditions are never obligations"),
    ("v-assert-dropped", "unsound", V,
     '''self.oblige("E0810", *span, "assertion may not hold", g);''',
     '''let _ = ("E0810", *span, "assertion may not hold", g);''',
     "assertions are never obligations"),
    ("v-recursion-measure-dropped", "unsound", V,
     '''            self.oblige(
                "E0809",''',
     '''            let _ = (
                "E0809",''',
     "recursive calls need not decrease their measure"),
    ("v-signed-div-rem-swapped", "unsound", V,
     '''                                format!("(bmb_tdiv {lt} {rt})"),
                                format!("(bmb_trem {lt} {rt})"),''',
     '''                                format!("(bmb_trem {lt} {rt})"),
                                format!("(bmb_tdiv {lt} {rt})"),''',
     "signed / and % are swapped in the encoding"),
    ("c-add-as-sub", "miscompile", C,
     '''BinOp::Add => self.arith(e, "add", &a, &b, signed),''',
     '''BinOp::Add => self.arith(e, "sub", &a, &b, signed),''',
     "+ is compiled as -"),
    ("c-slt-as-sle", "miscompile", C,
     '''(BinOp::Lt, true) => "slt",''',
     '''(BinOp::Lt, true) => "sle",''',
     "signed < is compiled as <="),
    ("c-ult-as-ule", "miscompile", C,
     '''(BinOp::Lt, false) => "ult",''',
     '''(BinOp::Lt, false) => "ule",''',
     "unsigned < is compiled as <="),
    ("c-sdiv-as-udiv", "miscompile", C,
     '''(BinOp::Div, true) => "sdiv",''',
     '''(BinOp::Div, true) => "udiv",''',
     "signed / is compiled as unsigned"),
    ("c-bounds-check-ule", "miscompile", C,
     '''        let i = self.expr(index).imm();
        let note = if self.proved("E0805", e) {
            " ; proved E0805"
        } else {
            let c = self.t();
            self.emit(format!("{c} = icmp ult i64 {i}, {len}"));''',
     '''        let i = self.expr(index).imm();
        let note = if self.proved("E0805", e) {
            " ; proved E0805"
        } else {
            let c = self.t();
            self.emit(format!("{c} = icmp ule i64 {i}, {len}"));''',
     "the runtime bounds check (unproved indexing) lets a[len] through"),
    ("c-overflow-check-removed", "miscompile", C,
     '''        if self.proved("E0803", e) {
            let flag = if signed { "nsw" } else { "nuw" };''',
     '''        if self.proved("E0803", e) || !self.proved("E0803", e) {
            let flag = if signed { "nsw" } else { "nuw" };''',
     "overflow checks are dropped without a proof (nsw/nuw on unproved arithmetic)"),
    ("c-bounds-check-removed", "miscompile", C,
     '''        let i = self.expr(index).imm();
        let note = if self.proved("E0805", e) {''',
     '''        let i = self.expr(index).imm();
        let note = if self.proved("E0805", e) || !self.proved("E0805", e) {''',
     "bounds checks are dropped without a proof"),
    ("v-refine-post-dropped", "unsound", V,
     '''                    format!("postcondition `{}` of `{decl}` may not hold", pred_name(en)),
                    format!("(=> {hyp} {g})"),''',
     '''                    format!("postcondition `{}` of `{decl}` may not hold", pred_name(en)),
                    format!("(or (=> {hyp} {g}) true)"),''',
     "a trait impl's postconditions need not imply the trait's (E0817)"),
    ("v-refine-pre-dropped", "unsound", V,
     '''                    pred_name(r)
                ),
                format!("(=> {pre} {g})"),''',
     '''                    pred_name(r)
                ),
                format!("(or (=> {pre} {g}) true)"),''',
     "a trait impl may require more than the trait (E0817)"),
    ("v-default-spec-leaks", "unsound", V,
     '''                                    .is_some_and(|(p, _)| p == u)''',
     '''                                    .is_none_or(|(p, _)| p == u)''',
     "a default spec body is revealed for a bounded `Self`, whose impl may override it"),
    ("c-trait-call-undispatched", "miscompile", C,
     '''                .zip(a)
                .collect();
            target = t;''',
     '''                .zip(a)
                .collect();
            if t.is_empty() {
                target = t;
            }''',
     "a trait call with a known `Self` is not lowered to its impl's function"),
    # Owned types (ADR-0047, phase 2O).
    ("c-box-free-dropped", "miscompile", C,
     r'''                body.push_str("  call void @free(ptr %h)\n");''',
     r'''                body.push_str("");''',
     "a dropped `Box` is never freed (a leak at every drop)"),
    ("v-replace-returns-new", "unsound", V,
     '''            return old;''',
     '''            return self.eval(&p0);''',
     "`std::mem::replace` is taken to return the new value"),
    ("v-decrease-any-term", "unsound", V,
     '''                    if cur == a {
                        return and(&testers);
                    }
                }
                "false".into()''',
     '''                    if cur == a {
                        return and(&testers);
                    }
                }
                "true".into()''',
     "a structural `decreases` holds for any argument, not only a part of the caller's value"),
    ("c-mut-match-write-back-dropped", "miscompile", C,
     '''                            t => Slot::Data { ptr: fp, ty: t },''',
     '''                            t => {
                                let ptr = self.temp(&t);
                                let v = self.read(&fp, &t);
                                self.put(v, &ptr, &t);
                                Slot::Data { ptr, ty: t }
                            }''',
     "a scalar written through a `&mut` match binding goes to a copy of the payload"),
    ("v-lemma-payload-not-asked", "unsound", V,
     '''            Val::S(c) if elems && enum_variants''',
     '''            Val::S(c) if !elems && enum_variants''',
     "a lemma knows the ranges of what an enum parameter holds and a call does not prove them"),
    ("v-struct-field-write-dropped", "unsound", V,
     '''            fs[*k] = set_at(f, rest, new, tb, mk);
            mk(t, fs)''',
     '''            fs[*k] = set_at(f, rest, new, tb, mk);
            mk(t, dt_fields(t, &x, tb))''',
     "a field write in a recursive struct leaves the value unchanged"),
    ("v-struct-facts-from-definitions", "unsound", V,
     '''            let q = format!("{q}\\n{}", prog.struct_facts(&q));
            // Only definitions the obligation can reach''',
     '''            let q = format!("{q}\\n{}", prog.struct_facts(&format!("{decls}\\n{q}")));
            // Only definitions the obligation can reach''',
     "the field facts of recursive struct values also cover values made later or on another path"),
    ("v-return-post-dropped", "unsound", V,
     '''                if !self.dead {
                    self.write_backs(0);
                    self.post_check(v, e.span, "at this `return`");
                    self.dead = true;
                }''',
     '''                if !self.dead {
                    self.write_backs(0);
                    let _ = (v, e.span);
                    self.dead = true;
                }''',
     "a `return` does not check the postconditions"),
    ("v-return-rest-wrong-side", "unsound", V,
     '''            (true, false) => {
                self.vars = else_vars;
                self.vars.retain(|k, _| base_vars.contains_key(k));
                self.pc.push(format!("(not {c})"));''',
     '''            (true, false) => {
                self.vars = else_vars;
                self.vars.retain(|k, _| base_vars.contains_key(k));
                self.pc.push(c.to_string());''',
     "after a branch that returned, the rest runs under that branch's condition"),
    ("v-havoc-match-arms-skipped", "unsound", V,
     '''            assigned_in_expr(scrut, out);
            arms.iter().for_each(|a| assigned_in_expr(&a.body, out));''',
     '''            assigned_in_expr(scrut, out);
            arms.iter().take(0).for_each(|a| assigned_in_expr(&a.body, out));''',
     "a loop keeps the entry value of a local assigned in a `match` arm of its body"),
    ("c-return-exit-drops-skipped", "miscompile", C,
     '''        for p in exits {
            self.drop_path(&p);
        }
        self.emit_return(v);''',
     '''        for p in exits.into_iter().take(0) {
            self.drop_path(&p);
        }
        self.emit_return(v);''',
     "the owned locals still held at a `return` are not freed (a leak)"),
    ("v-break-state-dropped", "unsound", V,
     '''        let conds: Vec<String> = lp.breaks.iter().map(|(pc, _, _)| and(pc)).collect();
        let mut alts: Vec<String> = conds.clone();''',
     '''        let conds: Vec<String> = lp.breaks.iter().map(|(pc, _, _)| and(pc)).collect();
        let mut alts: Vec<String> = conds.iter().take(usize::from(cond.is_none())).cloned().collect();''',
     "a `while` is left only with its condition false: the `break` states are not among the exits"),
    ("v-continue-head-skipped", "unsound", V,
     '''                    let k = self.jump_target(label);
                    self.write_backs(self.loops[k].backs);
                    self.end_iteration(k);''',
     '''                    let k = self.jump_target(label);
                    self.write_backs(self.loops[k].backs);
                    let _ = k;''',
     "a `continue` goes back to the head without its invariant or measure obligations"),
    ("v-for-continue-no-step", "incomplete", V,
     '''                    let k = self.jump_target(label);
                    self.write_backs(self.loops[k].backs);
                    self.end_iteration(k);''',
     '''                    let k = self.jump_target(label);
                    self.write_backs(self.loops[k].backs);
                    self.back_to_head(k);''',
     "a `continue` in a `for` goes back to the head without stepping the variable (its measure does not decrease, so no such loop proves)"),
    ("v-for-var-not-havocked", "unsound", V,
     '''        if let Some(st) = &step {
            modified.insert(st.var.clone());
        }''',
     '''        if let Some(st) = &step {
            let _ = st;
        }''',
     "a `for` variable keeps its entry value in every iteration"),
    ("c-jump-exit-drops-skipped", "miscompile", C,
     '''        for p in exits {
            self.drop_path(&p);
        }
        let target = if brk {''',
     '''        for p in exits.into_iter().take(0) {
            self.drop_path(&p);
        }
        let target = if brk {''',
     "the owned locals of the loop are not freed at a `break` or `continue` (a leak)"),
    ("c-for-range-ends-swapped", "miscompile", C,
     '''                let op = if *inclusive { le_op } else { lt_op };''',
     '''                let op = if *inclusive { lt_op } else { le_op };''',
     "`lo..hi` runs its end too and `lo..=hi` skips it"),
    ("v-try-return-post-skipped", "unsound", V,
     '''                    let r = s.variant_value(&rt, bad, &vals);
                    s.write_backs(0);
                    s.post_check(r, e.span, "at this `?`");''',
     '''                    let r = s.variant_value(&rt, bad, &vals);
                    s.write_backs(0);
                    let _ = (r, e.span);''',
     "the `None`/`Err` a `?` returns is not checked against the postconditions"),
    ("c-try-exit-drops-skipped", "miscompile", C,
     '''        for p in exits {
            self.drop_path(&p);
        }
        self.emit_return(CVal::Ptr { ptr: out, ty: rt });''',
     '''        for p in exits.into_iter().take(0) {
            self.drop_path(&p);
        }
        self.emit_return(CVal::Ptr { ptr: out, ty: rt });''',
     "the owned locals alive at a `?` are not freed when it returns (a leak)"),
    ("c-narrow-elem-ext-swapped", "miscompile", C,
     '''            Some((bits, signed)) => {
                let ext = if signed { "sext" } else { "zext" };''',
     '''            Some((bits, signed)) => {
                let ext = if !signed { "sext" } else { "zext" };''',
     "a narrow array element is extended with the other signedness when read"),
    ("v-shift-amount-at-width", "unsound", V,
     '''            None if !self.ty(amount).is_signed() => format!("(< {s} {w})"),''',
     '''            None if !self.ty(amount).is_signed() => format!("(<= {s} {w})"),''',
     "a shift by the full width is allowed"),
    ("v-bit-and-fact-strict", "unsound", V,
     '''        BinOp::BitAnd => {
            fs.push(format!("(<= {r} {a})"));''',
     '''        BinOp::BitAnd => {
            fs.push(format!("(< {r} {a})"));''',
     "the range fact of an unsigned `&` is off by one"),
    ("c-shr-signedness-swapped", "miscompile", C,
     '''                let inst = if i.signed() { "ashr" } else { "lshr" };''',
     '''                let inst = if !i.signed() { "ashr" } else { "lshr" };''',
     "`>>` shifts signed values logically and unsigned ones arithmetically"),
    ("v-narrow-range-widened", "unsound", V,
     '''        num(i.min_value()),
        num(i.max_value())''',
     '''        num(i.min_value()),
        num(i.max_value().max(i64::MAX as i128))''',
     "the range fact of a type narrower than 64 bits reaches i64::MAX (its overflow obligations hold too often)"),
    # Proof functions (ADR-0062).
    ("v-lemma-requires-dropped", "unsound", V,
     '''        for r in &f.requires {
            let g = self.in_def(&unit, csub.clone(), |s| {''',
     '''        for r in f.requires.iter().filter(|_| f.kind != FnKind::Proof) {
            let g = self.in_def(&unit, csub.clone(), |s| {''',
     "a lemma's conclusion is assumed at a call without proving its precondition"),
    ("v-lemma-decrease-dropped", "unsound", V,
     '''        if let (Some(cc), Some(d)) = (self.prog.t.recursive.get(&target), &f.decreases)
            && self.prog.t.recursive.get(&self.path) == Some(cc)''',
     '''        if let (Some(cc), Some(d)) = (self.prog.t.recursive.get(&target), &f.decreases)
            && f.kind != FnKind::Proof
            && self.prog.t.recursive.get(&self.path) == Some(cc)''',
     "a recursive lemma call need not decrease the measure (an induction without a base)"),
    ("v-lemma-post-dropped", "unsound", V,
     '''        self.mark_reach(f.name.span, "end of the body");
        self.post_check(Val::Unit, f.name.span, "at the end of the body");''',
     '''        self.mark_reach(f.name.span, "end of the body");
        let _unchecked = Val::Unit;''',
     "a lemma's conclusion is never an obligation of its own proof"),
    ("v-lemma-arg-range-dropped", "unsound", V,
     '''        if f.kind == FnKind::Proof {
            let tys: Vec<TypeKind> = self.prog.t.fns[&target]''',
     '''        if f.kind == FnKind::Proof && args.is_empty() {
            let tys: Vec<TypeKind> = self.prog.t.fns[&target]''',
     "a lemma argument computed in ghost arithmetic may lie outside its parameter's type (E0819 never sent)"),
    ("k-proof-block-is-exec", "unsound", K,
     '''                let t = self.block(cx, body, Some(&TypeKind::Unit), Mode::Ghost);''',
     '''                let t = self.block(cx, body, Some(&TypeKind::Unit), Mode::Exec);''',
     "a `proof` block is checked as executable code: it may assign, call executable functions and loop (E0257 never sent)"),
    # `by (bit_vector)` sub-proofs and bit methods (ADR-0048 §2, §4).
    ("v-subproof-unproved", "unsound", V,
     '''            sub: Some(query),
            shown: None,
        });''',
     '''            sub: Some(query),
            shown: None,
        });
        let _ = self.obls.pop();''',
     "a `by (bit_vector)` assertion is assumed without its sub-proof"),
    ("v-subproof-range-dropped", "unsound", V,
     '''                crate::subproof::Sort::Int(i) => Some(range_int(*i, &env.get(n)?.s())),''',
     '''                crate::subproof::Sort::Int(i) => {
                    // No fact, written so that the mutant compiles without a
                    // warning: a first form (`.filter(|_| false)`) was stopped
                    // by clippy, which is not a test catching it.
                    let _ = range_int(*i, &env.get(n)?.s());
                    None
                }''',
     "a sub-proof's fact is assumed of a variable whose value may leave its type (a ghost `let`)"),
    ("v-subproof-guard-dropped", "unsound", V,
     '''                    ante.push(smt::print(&subst_atoms(&g, &real)));''',
     '''                    ante.push(smt::print(&subst_atoms(&g, &real)));
                    ante.pop();''',
     "a sub-proof's fact is assumed although an unfolded spec fn's argument may leave its parameter's type"),
    ("v-rotate-direction", "unsound", V,
     '''        let left = if m == "rotate_right" {
            (wi - k) % wi''',
     '''        let left = if m == "rotate_left" {
            (wi - k) % wi''',
     "a constant rotation turns the wrong way"),
    ("s-rotate-direction", "unsound", S,
     '''            let (to, back) = if op == "rotl" {''',
     '''            let (to, back) = if op == "rotr" {''',
     "a rotation by a variable amount turns the wrong way"),
    ("v-count-fact-strict", "unsound", V,
     '''        "count_ones" => vec![
            format!("(and (<= 0 {r}) (<= {r} {w}))"),''',
     '''        "count_ones" => vec![
            format!("(and (<= 0 {r}) (< {r} {w}))"),''',
     "`count_ones` is assumed below the width (it is the width for all ones)"),
    ("s-widen-unsigned", "unsound", S,
     '''        Greater => format!("((_ sign_extend {}) {t})", to - from),''',
     '''        Greater => format!("((_ zero_extend {}) {t})", to - from),''',
     "a sub-proof widens a negative value as if it were unsigned"),
    ("c-rotate-direction", "miscompile", C,
     '''                let f = if m == "rotate_left" { "fshl" } else { "fshr" };''',
     '''                let f = if m == "rotate_left" { "fshr" } else { "fshl" };''',
     "the generated code rotates the wrong way"),
    # Type invariants (ADR-0060 §2): a boundary whose
    # obligation is never sent lets a broken value out while every receiver
    # assumes it valid.
    ("v-inv-mut-exit-dropped", "unsound", VI,
     '''                self.oblige_valid(span, Boundary::MutParam(&p.name.name, how), &v, &ty);''',
     '''                let _ = (Boundary::MutParam(&p.name.name, how), &v, &ty);''',
     "a `&mut` parameter is given back without proving its type invariant (E0823)"),
    ("v-inv-loop-entry-dropped", "unsound", V,
     '''            self.oblige_valid(span, Boundary::LoopEntry(v), &cur, ty);''',
     '''            let _ = (span, Boundary::LoopEntry(v), &cur, ty);''',
     "a loop assumes the havocked locals valid at its head without proving them valid on entry (E0823)"),
    ("v-inv-arg-dropped", "unsound", V,
     '''            self.oblige_valid(a.span, Boundary::Arg(a, &target), v, t);''',
     '''            let _ = (Boundary::Arg(a, &target), v, t);''',
     "a call argument is not proved valid, while the callee assumes its parameter is (E0823)"),
    # `f64` (ADR-0061 §7).
    ("c-fadd-as-fsub", "miscompile", C,
     '''                    BinOp::Add => ("fadd", None),''',
     '''                    BinOp::Add => ("fsub", None),''',
     "`+` on `f64` is lowered to `fsub`"),
    ("c-olt-as-ole", "miscompile", C,
     '''                    BinOp::Lt => ("fcmp", Some("olt")),''',
     '''                    BinOp::Lt => ("fcmp", Some("ole")),''',
     "`<` on `f64` is lowered to `fcmp ole` (equal operands compare below)"),
    ("v-f64-lt-interpreted", "encoding", V,
     '''        if interpreted {
            let params''',
     '''        if interpreted || name == "f64.lt" {
            let params''',
     "`<` on `f64` is interpreted (`fp.lt`) in ordinary queries, outside `by (bit_vector)` (ADR-0061 §5)"),
    # Contract weakening between versions: a missed weakening
    # passes the audit.
    ("w-requires-direction-dropped", "unsound", W,
     '''row.verdict = if fr == Dir::Refuted || fe == Dir::Refuted''',
     '''row.verdict = if fe == Dir::Refuted''',
     "`bmb weaken` ignores the `requires` direction: a stronger precondition is judged the same"),
    # Checks of unproved code that differ by width: only a
    # build that runs a panicking call, `tests/soundness_widths.rs`, sees them.
    ("c-shift-literal-at-width", "miscompile", C,
     '''        let literal = matches!(r.kind, ExprKind::Int(k, _) if k < w as u128);''',
     '''        let literal = matches!(r.kind, ExprKind::Int(k, _) if k <= w as u128);''',
     "an unproved shift by a literal amount equal to the width is not checked (LLVM poison, Rust panics)"),
    ("c-narrow-min-div-unchecked", "miscompile", C,
     '''                            let ok = self.t();
                            self.emit(format!("{m} = icmp eq i64 {a}, {}", i.min_value()));''',
     '''                            let ok = self.t();
                            self.emit(format!("{m} = icmp eq i64 {a}, {}", i64::MIN));''',
     "an unproved `T::MIN / -1` of a signed type narrower than 64 bits is not checked (it gives `-T::MIN`)"),
    # Text (ADR-0050): a slice off the character
    # boundaries is proved, or not checked where unproved. Only
    # `tests/soundness_text.rs` builds and runs such slices.
    ("v-str-boundary-dropped", "soundness", VT,
     '''            format!(
                "(and (<= {lo} {hi}) {} {})",
                boundary(&a, &n, &lo),
                boundary(&a, &n, &hi)
            ),''',
     '''            format!("(and (<= {lo} {hi}) (<= {hi} {n}))"),''',
     "`&s[a..b]` needs only `a <= b <= s.len()`: a proved slice may cut a character"),
    ("c-str-boundary-unchecked", "miscompile", CT,
     '''            self.emit(format!("{c} = and i1 {ab}, {ord}"));''',
     '''            self.emit(format!("{c} = or i1 {ab}, true"));''',
     "an unproved `&s[a..b]` is not checked: the slice may cut a character"),
    # The effect check (ADR-0030): a missed effect makes a
    # definition look free of what it does (no test reason, wrong `impact`).
    ("k-push-not-alloc", "effects", K,
     '''"push" | "clone" | "extend_from_slice" | "extend_from_within" | "resize"''',
     '''"clone" | "extend_from_slice" | "extend_from_within" | "resize"''',
     "`Vec::push` is not an `alloc` source: a `pure` function may grow a vector"),
    ("k-callee-effects-ignored", "effects", K,
     '''cx.need(sig.effect, || format!("a call of `{name}`"));''',
     '''cx.need(Effects::PURE, || format!("a call of `{name}`"));''',
     "a call does not carry the callee's declared effects to the caller"),
    # Found by the effect property test (`tests/effects_props.rs`).
    ("m-effects-declared-not-required", "effects", M,
     '''                    Some(d) => d.all,
                    None => declared(c),''',
     '''                    Some(d) => d.declared,
                    None => declared(c),''',
     "`eff*` takes a callee's declaration for what it needs: a wide declaration makes its callers look `io`, which inflates the test-needed area"),
    # Escapes (ADR-0029): a trusted fact used where the
    # definition must be proved without it, or a check dropped below one.
    ("v-assume-trusted-first", "unsound", V,
     '''    TRUST.with(|t| t.borrow().as_ref().is_none_or(|t| t.trusted))''',
     '''    TRUST.with(|t| t.borrow().as_ref().is_none_or(|_| true))''',
     "`assume` is assumed in the pass without trusted facts: an assumed definition reads `proved`"),
    ("v-checks-dropped-below-escape", "miscompile", V,
     '''        if !checked.contains(&path) {
            out.proven.extend(r.proven);
        }''',
     '''        out.proven.extend(r.proven);''',
     "a definition proved with trusted facts drops its checks: a false `assume` is undefined behavior, not a trap"),
    # Found by the escape fuzzer (`tests/soundness_escape.rs`).
    ("v-escape-no-downward", "miscompile", V,
     '''    while let Some(f) = todo.pop() {''',
     '''    while let Some(f) = todo.pop().filter(|_| false) {''',
     "the callees of an assumed definition keep dropping checks: its false fact reaches them as a broken precondition"),
    ("v-escape-result-valid", "unsound", V,
     '''        if trusts_callee(&target) {
            self.assume_valid(&result, &ret_ty);
        }''',
     '''        self.assume_valid(&result, &ret_ty);''',
     "the type invariant of what an assumed or external function returns is a proved fact for its caller"),
    ("v-escape-mut-valid", "unsound", V,
     '''                if trusts_callee(&target) {
                    self.assume_valid(&nv, &param_tys[i]);
                }''',
     '''                self.assume_valid(&nv, &param_tys[i]);''',
     "the type invariant of what an assumed or external function leaves behind `&mut` is a proved fact for its caller"),
    ("v-escape-callee-ensures", "unsound", V,
     '''        if trusts_callee(&target) {
            for en in &f.ensures {''',
     '''        if !target.is_empty() {
            for en in &f.ensures {''',
     "what an assumed or external function promises is a proved fact for its caller"),
    ("v-escape-trait-decl", "unsound", V,
     '''    set.iter().cloned().chain(decls).collect()''',
     '''    set.iter().cloned().chain(decls.take(0)).collect()''',
     "a trait's method keeps its promise as a proved fact when an impl of it is not proved"),
    ("v-escape-not-again", "unsound", V,
     '''        if again.is_empty() {''',
     '''        if again.is_empty() || !untrusted.is_empty() {''',
     "a definition proved before its callee turned out assumed is not proved again without the callee's promise"),
    # A closure's proof starts in its function's (ADR-0053 section 4).
    ("v-closure-fn-mut-facts", "unsound", V,
     '''        (kept && !self.external.contains(of)).then_some(of)''',
     '''        ((kept || !kept) && !self.external.contains(of)).then_some(of)''',
     "an FnMut closure knows what its captures held when it was made, which its calls change"),
    ("v-closure-owner-trusted", "unsound", V,
     '''        let owner = prog.t.owner(path).filter(|o| trusts_callee(o));''',
     '''        let owner = prog.t.owner(path);''',
     "a closure's own proof takes as facts what its function claims from an `assume`: the closure of an assumed function is proved, with a false postcondition"),
    ("k-closure-not-untrusted", "incomplete", K,
     '''                add.extend(closures.cloned());''',
     '''                add.extend(closures.take(0).cloned());''',
     "a closure whose proof needs an `assume` of its function is not proved again with it"),
    ("i-closure-key-without-owner", "unsound", I,
     '''        let paths: Vec<&str> = std::iter::once(path).chain(owners).collect();''',
     '''        let paths: Vec<&str> = std::iter::once(path).chain(owners.take(0)).collect();''',
     "a closure's proof is reused when what its function knows changed"),
    ("i-key-without-trigger", "unsound", I,
     '''text + "reads all\\n",''',
     '''text + "",''',
     "a proof is reused after a trigger elsewhere gave a spec fn it reads by its body every parameter: `proved` with the cache, `failed` without it"),
    ("i-key-without-recursion", "unsound", I,
     '''text += "recursive\\n";''',
     '''text += "";''',
     "a proof is reused after another body made a spec fn it reveals recursive: its query is another one"),
    ("i-key-without-const-type", "unsound", F,
     '''(Some(m), _) => m.t.const_types.get(&at).map(|t| m.ty(t)),''',
     '''(Some(m), _) => m.t.const_types.get(&at).filter(|_| false).map(|t| m.ty(t)),''',
     "a proof is reused after a const it reads got another type: `proved` with the cache, `failed` without it, and what is built reads past an array"),
    ("i-code-key-without-const-type", "miscompile", F,
     '''(_, Some((t, _))) => t.const_types.get(&at).map(crate::check::ty_str),''',
     '''(_, Some((t, _))) => t.const_types.get(&at).filter(|_| false).map(crate::check::ty_str),''',
     "code is reused after a const it reads got another type: a wrapping sum has the width of the old one"),
    ("i-code-key-without-callees", "miscompile", I,
     '''            let called = t.calls.get(path).into_iter().flatten();''',
     '''            let called = t.calls.get(path).into_iter().flatten().take(0);''',
     "code is reused after a method call it makes runs another function: the trait's default body where the impl has its own now"),
    ("i-code-key-without-types", "miscompile", I,
     '''            section(&mut ik, "types", &texts.join("\\n"));''',
     '''            section(&mut ik, "types", &texts.join("\\n")[..0]);''',
     "code is reused after the parameters of a generic type changed places: a field is read as the other argument's type"),
    ("v-escape-no-impls", "miscompile", V,
     '''        for c in t.calls.get(&f).into_iter().flatten().chain(through) {''',
     '''        for c in t.calls.get(&f).into_iter().flatten().chain(through.take(0)) {''',
     "what an assumed definition reaches through a bound (a function value, a trait's method) drops its checks: its false fact reads out of bounds there"),
    ("l-broken-no-impls", "miscompile", L,
     '''    for (from, to) in joined.chain(of_trait.iter().map(|(p, decl)| (*p, decl))) {''',
     '''    for (from, to) in joined.chain(of_trait.iter().map(|(p, decl)| (*p, decl)).take(0)) {''',
     "a definition that is not proved breaks only what it calls by name: what it reaches through a bound drops its checks"),
    ("v-escape-assumed-unchecked", "miscompile", V,
     '''        .filter(|(_, r)| r.status.trust != Trust::Proved || r.status.failed > 0)''',
     '''        .filter(|(_, r)| r.status.failed > 0)''',
     "an assumed or external definition that verifies is compiled as proved: checks resting on a trusted fact are dropped"),
    # The answers to queries that proved nothing (ADR-0198).
    ("a-proof-from-the-answers", "unsound", A,
     '''Some("sat" | MEMORY) => true,''',
     '''Some("sat" | "unsat" | MEMORY) => true,''',
     "a file of answers that says `unsat` makes a proof"),
    ("a-backstop-answer-kept", "incomplete", A,
     '''Some("unknown") => said.get(3).is_some_and(|why| !why.contains("timeout")),''',
     '''Some("unknown") => said.get(3).is_some(),''',
     "a query the wall-clock backstop ended once stays undecided on every later run"),
    # `copy_within` (ADR-0083): the destination bound
    # forgets the copied length, or the new array keeps the old elements.
    ("v-copy-within-dest-bound", "unsound", V,
     '''            format!("(<= (+ {dest} (- {hi} {lo})) {len})"),''',
     '''            format!("(<= {dest} {len})"),''',
     "a copy that runs past the end is proved: the memmove writes out of bounds"),
    ("v-copy-within-unshifted", "unsound", V,
     '''(ite {inside} (select {o} (+ (- k {dest}) {lo})) (select {o} k))''',
     '''(ite {inside} (select {o} k) (select {o} k))''',
     "the prover sees the array unchanged after a copy: claims about the old values are proved"),
    # Many elements at once (ADR-0199): the source forgets its place, the
    # source's end is not asked, or a loop keeps the length from before a
    # `resize`.
    ("v-extend-within-from-start", "unsound", V,
     '''select_val(&elems, &format!("(+ {i} {lo})"))''',
     '''select_val(&elems, i)''',
     "the prover takes the start of the `Vec` for the part that is appended: claims about other elements are proved"),
    ("v-extend-within-end-unasked", "unsound", V,
     '''                    "`extend_from_within` range may be out of bounds",
                    format!("(and (<= {lo} {hi}) (<= {hi} {len}))"),''',
     '''                    "`extend_from_within` range may be out of bounds",
                    format!("(<= {lo} {hi})"),''',
     "a part past the end is proved: the copy reads out of bounds"),
    ("k-resize-keeps-receiver", "unsound", K,
     '''    "extend_from_within",
    "resize",
];''',
     '''    "extend_from_within",
];''',
     "a loop that `resize`s a `Vec` keeps the length before it: what follows the loop is proved of the old length"),
    # Method calls (ADR-0051): the type's own function comes
    # before a trait's of the same name, as in Rust.
    ("k-method-trait-before-inherent", "miscompile", K,
     '''            if let Some(sig) = self.fns.get(&fp).filter(|s| s.trait_of.is_none()).cloned() {''',
     '''            if let Some(sig) = self.fns.get(&fp).filter(|s| s.trait_of.is_none() && !self.trait_impls.iter().any(|i| i.matches(value).is_some() && self.traits.get(&i.trait_path).is_some_and(|t| t.methods.contains(&name.name)))).cloned() {''',
     "a method call names a trait's function where the type has its own of that name: the program runs another function than Rust's"),
    # A `String` changes its length like a `Vec` (the prover once missed it).
    ("v-string-length-kept", "unsound", V,
     '''            path.len() == 1 && (path[0] == "Vec" || path[0] == "String")''',
     '''            path.len() == 1 && path[0] == "Vec"''',
     "a callee or a loop that grows a `String` leaves its old length to the proof: anything after it is proved"),
    # A loop's `push_str` changes the receiver (found by the text fuzzer).
    ("k-push-str-keeps-receiver", "unsound", K,
     '''    "copy_within",
    "push_str",
''',
     '''    "copy_within",
''',
     "a loop that `push_str`s to a `String` keeps the length before it: an invariant of the length makes the code after the loop unreachable"),
    # A `String` type argument compares as text.
    ("v-text-targ-not-text", "unsound", VT,
     '''            || (!self.tsub.is_empty() && self.is_lowered_text(&self.ty(e)))''',
     '''            || {
                // Asked and ignored, so that the mutant compiles without a
                // dead-code warning.
                let _ = self.is_lowered_text(&self.ty(e));
                false
            }''',
     "a generic comparison instantiated with `String` is encoded as a scalar one: the proof of a caller of `BTreeMap<String, V>` fails or the encoder stops"),
    ("c-text-targ-not-text", "miscompile", CT,
     '''        self.t.text.contains(&(e.span.file, e.span.lo, e.span.hi)) || self.text_targ(e)''',
     '''        self.t.text.contains(&(e.span.file, e.span.lo, e.span.hi)) || {
            // Asked and ignored (as `v-text-targ-not-text`).
            let _ = self.text_targ(e);
            false
        }''',
     "a generic comparison instantiated with `String` compares the header words instead of the bytes: a text-keyed map is out of order"),
    # What UTF-8 holds before a boundary.
    ("v-utf8-char-ends-before-ascii", "unsound", VT,
     '''    let ends = |m: i64| format!("(or (= (+ {k} {m}) {n}) (not {}))", cont(&at(m)));''',
     '''    let ends = |m: i64| format!("(or (= (+ {k} {m}) {n}) (< {} 128))", at(m));''',
     "a character is taken to end before an ASCII byte: a slice two bytes after an ASCII byte is proved where a character of two bytes begins between"),
    # A trait's `Self` moves like any parameter without `Copy`.
    ("k-trait-self-copied", "miscompile", K,
     '''        .filter(|p| !p.bounds.iter().any(|b| b == "Copy"))''',
     '''        .filter(|p| p.name != "Self" && !p.bounds.iter().any(|b| b == "Copy"))''',
     "a trait's `Self` value is copied in a default body: a `Vec` it holds is freed twice"),
    # Sub-slice arguments: the end bound of `&v[lo..hi]`.
    ("v-subslice-end-unbounded", "unsound", VT,
     '''            format!("(and (<= {lo} {hi}) (<= {hi} {n}))"),''',
     '''            {
                // The length is read and not used, so that the mutant
                // compiles without an unused-variable warning.
                let _ = &n;
                format!("(<= {lo} {hi})")
            },''',
     "a part of a slice that runs past its end is proved: the callee reads out of bounds"),
    # What a query leaves out (ADR-0164): a spec fn keeps the parameters
    # its value reads, and a trait's own spec method has no value to read.
    ("v-project-trait-spec", "unsound", V,
     '''                self.t.fns[base].trait_of.is_none()
            })''',
     '''                self.t.fns[base].trait_of.is_none() || self.t.fns.contains_key(base)
            })''',
     "a trait's spec method loses the parameters no body reads: it has one value for every `Self`"),
    # The rows a key is taken from its entry by (ADR-0175): the recursive
    # component is no text of any item, so it is in the context row.
    ("i-context-row-without-component", "unsound", I,
     '''            section(&mut row, "component", &comp.join("\\n"));''',
     '''            section(&mut row, "component", &comp[..0].join("\\n"));''',
     "the context row of a proof key leaves out the recursive component: a definition that another body's edit brings into a component keeps its rows and has another key (the key audit's `cycle` edits report it as `key_mismatches`)"),
    # Types that only a generic substitution makes: each mutant puts back a
    # line that was once wrong and was fixed, so that the gate keeps the fix.
    ("v-array-ref-elem-is-array", "unsound", V,
     '''            TypeKind::Slice(e) | TypeKind::Array(e, _) => e.kind.clone(),''',
     '''            TypeKind::Slice(e) => e.kind.clone(),''',
     "the elements behind a reference to an array (a generic `&mut T` at an array type) are taken to be the array: the value a call leaves there is built at the wrong sort (stage0 stops; the port once proved a false assertion about the elements after the call)"),
    ("v-generic-mut-length-kept", "unsound", V,
     '''                let grows = matches!(&p.ty.kind, TypeKind::Ref { inner, .. } if growable(&inner.kind))
                    || matches!(&param_tys[i], TypeKind::Ref { inner, .. } if matches!(inner.kind, TypeKind::Ref { .. }));''',
     '''                let grows = matches!(&p.ty.kind, TypeKind::Ref { inner, .. } if growable(&inner.kind));''',
     "whether a call may change the length behind a `&mut` argument is read from the declared type only: a generic `&mut T` at a `Vec` or a `String` keeps its old length, and with a postcondition that fixes the new value anything is proved"),
    ("v-param-array-literal-default", "unsound", V,
     '''                    TypeKind::Named { .. } | TypeKind::Param(_)
                ) || agg_elem(&elem_ty(&self.ty(e)), self.prog.t) =>''',
     '''                    TypeKind::Named { .. }
                ) || agg_elem(&elem_ty(&self.ty(e)), self.prog.t) =>''',
     "an array literal of a type parameter's values starts from a constant array of the default `0`, which is not of the parameter's sort: the proof ends in a solver error (E0812). Its effect is a true program refused, not a false one proved; it is classed with the two mutants above as one of the three fixes this group keeps"),
]


def apply(root, m):
    _, _, path, old, new, _ = m
    p = os.path.join(root, path)
    text = open(p).read()
    n = text.count(old)
    if n != 1:
        sys.exit(f"{m[0]}: the old text occurs {n} times in {path}")
    with open(p, "w") as f:
        f.write(text.replace(old, new))


def classify(returncode, lines):
    """(status, stage, detected_by) of one gate run's exit code and output.

    The gate prints `== step` before each step and `failed: a, b` after its
    concurrent jobs. A mutant is caught only by a job: a run that ended in an
    earlier step says something about the mutant's text, not about the tests."""
    # `== name: FAILED (..)` heads a failed job's output, not a step.
    stage = next((x[3:].split(",")[0].strip() for x in reversed(lines)
                  if x.startswith("== ") and ": FAILED (" not in x), "")
    failed = next((x for x in reversed(lines) if x.startswith("failed: ")), "")
    detected_by = [j.strip() for j in failed[len("failed: "):].split(",") if j.strip()]
    if returncode == 0:
        status = "missed"
    elif returncode == 124:  # `timeout`
        status = "invalid"
    else:
        status = "caught" if detected_by else "invalid"
    return status, stage, detected_by


def status_of(row):
    """A row's status; rows written before `status` existed are judged the same way."""
    if "status" in row:
        return row["status"]
    if not row["caught"]:
        return "missed"
    return "caught" if row.get("detected_by") and row.get("exit") != 124 else "invalid"


def work_tree(work, head):
    if not os.path.isdir(work):
        git("worktree", "add", "--detach", work, head)
    else:
        # A stopped run may leave a mutant applied: discard it.
        git("checkout", "--force", "--detach", head, cwd=work)
    return git("rev-parse", "HEAD", cwd=work)


def selected(only):
    ids = set(only.split(",")) if only else None
    unknown = (ids or set()) - {m[0] for m in MUTANTS}
    if unknown:
        sys.exit(f"gate_power: no mutant {sorted(unknown)}")
    return [m for m in MUTANTS if not ids or m[0] in ids]


def compile_check(args):
    """Every mutant passes the steps before the tests (clippy with warnings
    denied covers the build), so a gate run of it ends in a job."""
    work_tree(args.work, git("rev-parse", "HEAD"))
    bad = []
    for m in selected(args.only):
        git("checkout", "--", "compiler/src", cwd=args.work)
        apply(args.work, m)
        subprocess.run(["cargo", "fmt"], cwd=args.work, capture_output=True)
        r = subprocess.run(["cargo", "clippy", "--all-targets", "--quiet", "--", "-D", "warnings"],
                           cwd=args.work, capture_output=True, text=True)
        if r.returncode != 0:
            bad.append(m[0])
            first = next((x for x in r.stderr.splitlines() if x.startswith(("error", "warning"))), "")
            print(f"gate_power: {m[0]}: does not compile cleanly: {first}", flush=True)
    git("checkout", "--", "compiler/src", cwd=args.work)
    print(f"gate_power: {len(selected(args.only)) - len(bad)} mutants compile without a warning, {len(bad)} do not")
    return 1 if bad else 0


def check(args):
    if getattr(args, "compile", False):
        if not args.work:
            sys.exit("gate_power: check --compile needs --work DIR")
        check(argparse.Namespace())
        return compile_check(args)
    for m in MUTANTS:
        for path in {m[2]}:
            n = open(os.path.join(ROOT, path)).read().count(m[3])
            if n != 1:
                sys.exit(f"{m[0]}: the old text occurs {n} times in {path}")
    ids = [m[0] for m in MUTANTS]
    assert len(set(ids)) == len(ids), "duplicate ids"
    print(f"gate_power: {len(MUTANTS)} mutants apply")


def git(*args, cwd=ROOT):
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, check=True).stdout.strip()


def run(args):
    import fcntl
    commit = work_tree(args.work, git("rev-parse", "HEAD"))
    done = set()
    if os.path.exists(args.out):
        done = {json.loads(line)["id"] for line in open(args.out) if line.strip()}
    lock = os.environ.get("BMB_GATE_LOCK") or os.path.join(
        git("rev-parse", "--path-format=absolute", "--git-common-dir"), "gate.lock")
    with open(args.out, "a") as out:
        for m in selected(args.only):
            if m[0] in done:
                continue
            git("checkout", "--", "compiler/src", cwd=args.work)
            apply(args.work, m)
            subprocess.run(["cargo", "fmt"], cwd=args.work, capture_output=True)
            # One gate at a time; the wait is not the mutant's time.
            with open(lock, "w") as held:
                fcntl.flock(held, fcntl.LOCK_EX)
                t0 = time.monotonic()
                env = dict(os.environ, BMB_GATE_POWER_RUN="1", BMB_GATE_LOCK_HELD="1")
                r = subprocess.run(["timeout", "3600", "scripts/check.sh"], cwd=args.work, capture_output=True,
                                   text=True, env=env)
                seconds = round(time.monotonic() - t0, 1)
            lines = (r.stdout + r.stderr).strip().splitlines()
            status, stage, detected_by = classify(r.returncode, lines)
            row = {"id": m[0], "class": m[1], "file": m[2], "what": m[5], "commit": commit,
                   "status": status, "caught": status == "caught", "exit": r.returncode, "stage": stage,
                   "detected_by": detected_by, "seconds": seconds, "tail": lines[-12:]}
            out.write(json.dumps(row, ensure_ascii=False) + "\n")
            out.flush()
            print(f"gate_power: {m[0]}: {status.upper() if status != 'caught' else status} ({seconds}s)", flush=True)
        git("checkout", "--", "compiler/src", cwd=args.work)


def table(args):
    rows = [json.loads(line) for line in open(args.results) if line.strip()]
    mark = {"missed": "**놓침**", "invalid": "무효(시험 전 단계나 시간 초과)"}
    out = ["| 변이체 | 종류 | 결함 | 게이트 |", "| --- | --- | --- | --- |"]
    for r in rows:
        st = status_of(r)
        out.append(f"| `{r['id']}` | {r['class']} | {r['what']} | "
                   f"{mark.get(st) or '잡음: ' + ', '.join(r['detected_by'])} |")
    valid = [r for r in rows if status_of(r) != "invalid"]
    out.append("")
    out.append(f"검출: {sum(status_of(r) == 'caught' for r in valid)}/{len(valid)}")
    if len(valid) != len(rows):
        out.append(f"무효: {len(rows) - len(valid)}")
    for cls in ("unsound", "incomplete", "encoding", "miscompile"):
        rs = [r for r in valid if r["class"] == cls]
        if rs:
            out.append(f"- {cls}: {sum(status_of(r) == 'caught' for r in rs)}/{len(rs)}")
    print("\n".join(out))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("check")
    c.add_argument("--compile", action="store_true")
    c.add_argument("--work")
    c.add_argument("--only")
    r = sub.add_parser("run")
    r.add_argument("--work", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--only")
    t = sub.add_parser("table")
    t.add_argument("results")
    args = ap.parse_args()
    return {"check": check, "run": run, "table": table}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
