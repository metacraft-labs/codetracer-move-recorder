#!/usr/bin/env bash
# Captures the construct-coverage traces and the compiler debug info the
# converter reads for them:
#
#   flow_test/traces/flow_test__<module>__<test>.json.zst
#   flow_test/build/flow_test/debug_info/<module>.json
#   friend_visibility/traces/flow_test__<module>__<test>.json.zst
#   friend_visibility/build/friend_visibility/debug_info/<module>.json
#
# Every trace is a real `sui move test --trace` capture of the fixture
# program next to it; nothing here is written by hand. `flow_test.move`
# itself is left out: its traces and debug info are maintained by
# regenerate-flow-test-debug-info.sh.
#
# The debug info is cut down the same way regenerate-flow-test-debug-info.sh
# does it: only the fields the loader reads, byte ranges only, and
# `from_file_path` written package-relative (`sources/<file>.move`), so the
# fixture names no host path.
#
# Usage (needs `sui` 1.82.3, `python3` and `zstd` on PATH):
#
#   test-programs/move/capture-construct-traces.sh          # rewrite
#   test-programs/move/capture-construct-traces.sh --check  # verify
#
# `--check` exits non-zero when a committed trace or debug-info file differs
# from what the toolchain produces now (traces are compared decompressed),
# or when a construct trace or debug-info file is committed that the
# toolchain does not produce at all.
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd)

mode=write
case "${1:-}" in
  "") ;;
  --check) mode=check ;;
  *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

for tool in sui python3 zstd; do
  command -v "$tool" >/dev/null || { echo "error: $tool not on PATH" >&2; exit 1; }
done
# The traces are what this sui version records; another version records
# different gas figures and code maps.
sui_version=$(sui --version)
case "$sui_version" in
  "sui 1.82.3-"*) ;;
  *) echo "error: the fixtures are captures of sui 1.82.3, found: $sui_version" >&2; exit 1 ;;
esac

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
status=0

minimize() { # <raw debug-info json> <package-relative source> <out>
  python3 - "$1" "$2" "$3" <<'PY'
import json, sys
src, rel, dst = sys.argv[1], sys.argv[2], sys.argv[3]
raw = json.load(open(src))

def loc(l):
    return {"start": l["start"], "end": l["end"]}

def fn_min(fn):
    out = {"definition_location": loc(fn["definition_location"])}
    for f in ("parameters", "locals"):
        out[f] = [[name, loc(l)] for name, l in fn.get(f, [])]
    out["code_map"] = {pc: loc(l) for pc, l in fn.get("code_map", {}).items()}
    return out

fmap = raw["function_map"]
lines = [
    "{",
    ' "version": %s,' % json.dumps(raw["version"]),
    ' "from_file_path": %s,' % json.dumps(rel),
    ' "module_name": %s,' % json.dumps(raw["module_name"]),
    ' "function_map": {',
]
keys = sorted(fmap, key=int)
for i, k in enumerate(keys):
    sep = "," if i + 1 < len(keys) else ""
    lines.append("  %s: %s%s" % (json.dumps(k), json.dumps(fn_min(fmap[k]), sort_keys=True), sep))
lines += [" }", "}"]
json.loads("\n".join(lines))
with open(dst, "w") as f:
    f.write("\n".join(lines) + "\n")
PY
}

# Every committed file the toolchain produced in this run.
produced_list="$work/produced"
: >"$produced_list"

emit() { # <produced file> <committed file> <decompress?>
  local produced=$1 committed=$2 zst=${3:-}
  echo "$committed" >>"$produced_list"
  if [ "$mode" = check ]; then
    if [ -n "$zst" ]; then
      # Decompress to files, so a failing zstd stops the check instead of
      # comparing two empty streams.
      zstd -q -dc "$produced" >"$work/produced.json"
      if [ ! -f "$committed" ]; then
        echo "error: $committed is missing" >&2; status=1
      elif ! zstd -q -dc "$committed" >"$work/committed.json"; then
        echo "error: $committed does not decompress" >&2; status=1
      elif ! cmp -s "$work/produced.json" "$work/committed.json"; then
        echo "error: $committed differs from the toolchain's capture" >&2; status=1
      fi
    elif ! cmp -s "$produced" "$committed"; then
      diff -u "$committed" "$produced" | head -20 >&2 || true
      echo "error: $committed differs from the toolchain's output" >&2; status=1
    fi
  else
    mkdir -p "$(dirname "$committed")"
    cp "$produced" "$committed"
    echo "wrote ${committed#"$here"/}"
  fi
}

capture() { # <package dir name> <source files...>
  local pkg=$1; shift
  local name
  name=$(sed -n 's/^name *= *"\(.*\)"/\1/p' "$here/$pkg/Move.toml" | head -1)
  local dir="$work/$pkg"
  mkdir -p "$dir/sources"
  cp "$here/$pkg/Move.toml" "$dir/"
  for f in "$@"; do cp "$here/$pkg/sources/$f" "$dir/sources/"; done
  (cd "$dir" && sui move test --trace >"$work/$pkg.test.log" 2>&1) || {
    cat "$work/$pkg.test.log" >&2; echo "error: sui move test --trace failed in $pkg" >&2; exit 1; }
  (cd "$dir" && sui move build --test >"$work/$pkg.build.log" 2>&1) || {
    cat "$work/$pkg.build.log" >&2; echo "error: sui move build --test failed in $pkg" >&2; exit 1; }
  for t in "$dir"/traces/*.json.zst; do
    emit "$t" "$here/$pkg/traces/$(basename "$t")" zst
  done
  for raw in "$dir/build/$name/debug_info/"*.json; do
    local from rel
    from=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["from_file_path"])' "$raw")
    # Only this package's own modules; dependencies keep their debug info
    # in their own packages.
    case "$from" in "$dir/sources/"*) ;; *) continue ;; esac
    rel="sources/${from#"$dir/sources/"}"
    minimize "$raw" "$rel" "$work/min.json"
    emit "$work/min.json" "$here/$pkg/build/$name/debug_info/$(basename "$raw")"
  done
}

capture flow_test $(cd "$here/flow_test/sources" && ls ./*_test.move | sed "s|^\./||" | grep -vx flow_test.move)
capture friend_visibility friend_visibility_test.move

if [ "$mode" = check ]; then
  # A committed construct file that no capture produced: written by hand,
  # or left over from a fixture that is gone.  `flow_test.move`'s own
  # traces and debug info (flow_test__flow_test__*, flow_test.json) are
  # maintained elsewhere; the three flow_test__flow_test__test_{resources,
  # signer,table} traces are Aptos-only NDJSON that no Sui capture can
  # replace and are named as such by their tests.
  while IFS= read -r f; do
    grep -qxF "$f" "$produced_list" && continue
    echo "error: ${f#"$here"/} is committed but no capture produces it" >&2; status=1
  done < <(
    find "$here/flow_test/traces" -name 'flow_test__*.json.zst' ! -name 'flow_test__flow_test__*'
    find "$here/flow_test/build/flow_test/debug_info" -maxdepth 1 -name '*.json' ! -name flow_test.json
    find "$here/friend_visibility/traces" -name '*.json.zst'
    find "$here/friend_visibility/build/friend_visibility/debug_info" -maxdepth 1 -name '*.json'
  )
fi

exit $status
