#!/bin/sh
# Proves the programs of this directory in turn as one file, `edit.bmb`, over
# one cache directory, so that each run reads what the one before left:
# the base cold and warm, its layout changed, its definitions renamed, two
# moved to another unit, the base again, a body changed, a contract changed,
# a callee's contract changed, a revealed spec fn changed, a field added to a
# type, the base with --audit, with --def (a lazy load, the keys of the named
# definitions alone), with the search within small bounds (other keys), and
# the lint's first verification through the same cache; then two programs
# twice each, where a spec fn the caller sees only by name comes to read
# another field (plain, then generic: the caller is proved again and
# fails); then three programs whose proofs read more of a type than the
# constants of their queries say (ADR-0174), each first as it is and then
# edited: the declared types of fields that decide an index, a shift and a
# conversion (the three change at once and their readers fail; then a
# field no text names, whose readers are reused), a struct that gains a
# field whose elements, then whose `Box`, hold a type with an invariant,
# and the element struct of a `Vec::new()` with an inferred type (a field
# the queries read, then one they do not); then a loop that reads one field
# of a slice's elements, with the other field a `bool`, an integer (proved
# again: its range is in the queries), an `f64` (reused), and beside the same
# function over a struct whose other fields have facts (ADR-0176); then a
# compound assignment, its normal form and the first again, whose code keeps
# no check from the proof of the other's text. The runs
# of whole programs take
# --recompute-keys: their stats count the definitions whose rows were those
# of their entry and the others whose entry was found all the same, and
# name those of the first whose key written is another one (none; the
# cache file holds the rows, the lines of kind R). Last, the base, a
# rename and a body edit without the flag: the keys of the definitions
# whose rows are unchanged are taken from their entries (ADR-0175 decision
# 7, step 4), and the cache file is the one the runs before left. After each run the
# cache file is copied with its second line, which names the compiler
# build, as `id -`; the file left in the cache is masked the same way.
#   edits.sh BMB DIR
bmb=$1
dir=$2
n=0
run() {
  n=$((n + 1))
  echo "== $n $*"
  "$bmb" "$@"
  echo "exit $?"
  sed '2s/.*/id -/' cache/defs > "defs.$n" 2> /dev/null
}
for step in base base layout rename moved base body contract callee spec type; do
  cp "$dir/$step.txt" edit.bmb
  run verify --recompute-keys --cache cache --stats "$n.$step.stats" edit.bmb
done
cp "$dir/base.txt" edit.bmb
run verify --audit --recompute-keys --cache cache --stats audit.stats edit.bmb
cp "$dir/spec.txt" edit.bmb
run verify --def a::twice --def b::width --cache cache --stats def.stats edit.bmb
run verify --def a::inc --cache cache --stats def-warm.stats edit.bmb
run verify --bounded-search --cache cache --stats bounded.stats edit.bmb
cp "$dir/callee.txt" edit.bmb
run lint --cache cache --select W0902,W0905 edit.bmb
run lint --cache cache --select W0902,W0905 edit.bmb
for step in leaves1 leaves2 leaves3 leaves4; do
  cp "$dir/$step.txt" edit.bmb
  run verify --recompute-keys --cache cache --stats "$n.$step.stats" edit.bmb
done
for step in fields1 fields2 fields1 fields3 valid1 valid2 valid1 valid3 elems1 elems2 elems1 elems3 facts1 facts2 facts1 facts3 facts1 facts4; do
  cp "$dir/$step.txt" edit.bmb
  run verify --recompute-keys --cache cache --stats "$n.$step.stats" edit.bmb
done
for step in compound1 compound2 compound1; do
  cp "$dir/$step.txt" edit.bmb
  run emit-llvm --cache cache --stats "$n.$step.stats" edit.bmb -o "$n.ll"
done
for step in base base rename base body; do
  cp "$dir/$step.txt" edit.bmb
  run verify --cache cache --stats "$n.$step.taken.stats" edit.bmb
done
sed -i '2s/.*/id -/' cache/defs
