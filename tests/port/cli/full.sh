#!/bin/sh
# Standard output that cannot be written: each command with its output on
# /dev/full, where every write fails for want of space (one line on standard
# error and exit code 101, wherever the failure surfaces: at a line for one
# side, at the flush of a buffer or at the end for the other), and with its
# output closed, which is no failure. Commands that write nothing there end
# as they do anywhere.
#   full.sh BMB FILE
# FILE is a program that checks.
bmb=$1
file=$2
printf 'mod {\n' > bad.bmb
ping='{"jsonrpc":"2.0","id":1,"method":"ping"}'
run() {
  "$bmb" "$@" > /dev/full
  echo "exit $? (full: $*)"
  "$bmb" "$@" >&-
  echo "exit $? (closed: $*)"
}
run codes
run codes --md
run dump runtime
run dump tokens "$file"
run dump parse "$file"
run hash "$file"
run fmt "$file"
run fmt --check "$file"
run check "$file"
run check bad.bmb
run check missing.bmb
echo "$ping" | "$bmb" mcp ws > /dev/full
echo "exit $? (full: mcp)"
echo "$ping" | "$bmb" mcp ws >&-
echo "exit $? (closed: mcp)"
rm bad.bmb
