#!/bin/sh
# The port's code generator counts how deep it is and refuses a body it
# cannot walk on its stack ("not ported yet, nesting too deep") instead of
# ending in a crash. FILE is an operator chain about 43,000 deep. A debug
# build of the Rust compiler cannot walk it on its own stack either, so only
# the port reads it: without STAGE1 this prints the answer the port must give.
#   refuses.sh FILE [STAGE1]
if [ -z "$2" ]; then
  echo "exit 2"
  echo "stage1: emit-llvm: not ported yet, nothing written:"
  echo "  nesting too deep in dp::g"
  exit 0
fi
"$2" emit-llvm "$1" -o out.ll > /dev/null 2> err
echo "exit $?"
sed -n '1p' err
sed -n '2s/ at bytes.*//p' err
rm -f out.ll err
