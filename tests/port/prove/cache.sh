#!/bin/sh
# Proves the files three times over one proof cache in the working
# directory: from an empty cache, from the cache that run left (every proof
# is a hit and the scripts are those of the run that stored them), and with
# the search within small bounds, whose queries have other keys.
#   cache.sh BMB FILE..
bmb=$1
shift
"$bmb" verify --cache cache --emit-smt cold --stats cold.stats "$@"
echo "exit $?"
cp cache/proofs proofs.cold 2> /dev/null
"$bmb" verify --audit --cache cache --emit-smt warm --stats warm.stats "$@"
echo "exit $?"
"$bmb" verify --bounded-search --cache cache --emit-smt bounded --stats bounded.stats "$@"
echo "exit $?"
# The answers to the queries that proved nothing (ADR-0198): asked a second
# time, and over a file whose lines were damaged (a verdict that would be a
# proof, one the backstop ended, a line cut short, a bad escape, another
# header), which is no answer.
cp cache/answers answers.last 2> /dev/null || exit 0
"$bmb" verify --cache cache --stats again.stats "$@"
echo "exit $?"
awk 'NR == 1 { print; next }
  NR % 5 == 0 { sub(/ sat /, " unsat "); sub(/ unknown /, " unsat "); print; next }
  NR % 5 == 1 { sub(/ sat .*/, " unknown (get-info\\s:reason-unknown) (:reason-unknown\\s\"timeout\")"); print; next }
  NR % 5 == 2 { print $1, $2, $3, $4; next }
  NR % 5 == 3 { printf "%s\\q\r\n", $0; next }
  { print }' answers.last > cache/answers
"$bmb" verify --cache cache --stats damaged.stats "$@"
echo "exit $?"
cp cache/answers answers.damaged
sed '1s/$/0/' answers.last > cache/answers
"$bmb" verify --cache cache --stats header.stats "$@"
echo "exit $?"
# The second line of `defs` names the compiler build.
sed -i '2s/.*/id -/' cache/defs 2> /dev/null
