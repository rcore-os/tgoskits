#!/bin/sh
# run-nlib.sh — on-target gate for the StarryOS node-lib carpet.
# Industrial-grade carpets for the common Node.js libraries less / stylus / scss(sass) /
# @babel/core (+ TS/JSX presets) / terser / eslint and CommonJS<->ESM interop. Each carpet
# self-checks (XXX_RESULT ok=N fail=0 then XXX_DONE). Success also requires log cleanup.
set -u
if [ -z "${NODE_LIB_DIR:-}" ]; then
  printf '/lib\n/usr/lib\n' > "/etc/ld-musl-$(uname -m).path"
  export PATH=/usr/bin:/bin:/sbin:/usr/sbin HOME=/root
fi
export CI=1 NODE_OPTIONS="--max-old-space-size=1024"
NODE=${NODE_LIB_NODE:-/usr/bin/node}
D=${NODE_LIB_DIR:-/root/nlib}
out_dir=
cleanup() {
  [ -n "$out_dir" ] || return 0
  rm -r -- "$out_dir" || return 1
  [ ! -e "$out_dir" ] || return 1
  out_dir=
}

finish() {
  error="$1"
  if [ -n "$error" ]; then
    printf 'ERROR: %s\n' "$error" >&2
  fi
  if ! cleanup; then
    printf 'ERROR: could not remove temporary output directory: %s\n' "$out_dir" >&2
    error=cleanup
  fi
  if [ -n "$error" ]; then
    echo "TEST FAILED"
    exit 1
  fi
  echo "NODE_LIB_OK=$PASS/$TOTAL"
  echo "TEST PASSED"
  exit 0
}

trap 'cleanup' EXIT
trap 'finish "received SIGHUP"' HUP
trap 'finish "received SIGINT"' INT
trap 'finish "received SIGTERM"' TERM

cd "$D" || finish "could not enter node-lib directory: $D"
out_dir=$(mktemp -d) || finish "mktemp -d failed to create a temporary output directory"

NF=""
"$NODE" -e 'process.exit(0)' >"$out_dir/probe.out" 2>&1
if [ $? -ne 0 ]; then echo "JIT probe failed -> --jitless"; tail -3 "$out_dir/probe.out"; NF="--jitless"; export NODE_OPTIONS="$NODE_OPTIONS --jitless"; fi
echo "=== node $("$NODE" $NF --version 2>&1) ==="

PASS=0; TOTAL=0
run() {
  name="$1"
  marker="$2"
  js="$3"
  output="$out_dir/$name.out"
  TOTAL=$((TOTAL+1))
  status=0
  "$NODE" $NF "$js" >"$output" 2>&1 || status=$?
  if [ "$status" -eq 0 ] && grep -aFxq "$marker" "$output"; then
    echo "  OK   $name ($(grep -aE '_RESULT ok=[0-9]+ fail=[0-9]+' "$output" | head -1))"
    PASS=$((PASS+1))
  else
    echo "  FAIL $name (exit=$status, expected $marker)"
    tail -6 "$output"
  fi
}

echo "=== node-lib: library carpets (less/stylus/scss | babel/terser/eslint | cjs-esm) ==="
run less    LESS_DONE    carpets/LessCarpet.js
run stylus  STYLUS_DONE  carpets/StylusCarpet.js
run scss    SCSS_DONE    carpets/ScssCarpet.js
run babel   BABEL_DONE   carpets/BabelCarpet.js
run terser  TERSER_DONE  carpets/TerserCarpet.js
run eslint  ESLINT_DONE  carpets/EslintCarpet.js
run cjsesm  CJSESM_DONE  carpets/CjsEsmCarpet.js
echo "AGGREGATE: PASS=$PASS TOTAL=$TOTAL"
[ "$PASS" -eq "$TOTAL" ] && [ "$TOTAL" -gt 0 ] || finish "only $PASS of $TOTAL node-lib modules passed"
finish ""
