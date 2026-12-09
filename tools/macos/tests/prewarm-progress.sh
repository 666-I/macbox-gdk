#!/bin/sh
# Exercise prewarm.sh's progress and completion detection with a synthetic,
# ANSI-styled log (the styling the title's tracing output keeps under Wine)
# and a stub run.sh, without Wine or a title.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-prewarm.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
fail() { echo "prewarm-progress: $*" >&2; exit 1; }

mkdir -p "$tmp/tools/macos"
cp "$root/tools/macos/prewarm.sh" "$tmp/tools/macos/prewarm.sh"
# The stub prints two frame summaries styled as tracing-subscriber does
# (italic field name, dimmed `=`), the line the pipeline library logs when
# every created pipeline is made, then keeps running as a title would.
cat > "$tmp/tools/macos/run.sh" <<'STUB'
#!/bin/sh
e=$(printf '\033')
summary() {
    printf '%s[2m2026-01-01T00:00:00.000000Z%s[0m %s[32m INFO%s[0m %s[2mgdk_gpu::metal%s[0m%s[2m:%s[0m metal frame summary %s[3mpipelines%s[0m%s[2m=%s[0m%s\n' \
        "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$1" >&2
}
summary '[10, 2, 0, 0]'
sleep 6
summary '[12, 2, 0, 0]'
printf '%s[32m INFO%s[0m host pipelines all made\n' "$e" "$e" >&2
exec sleep 120
STUB
chmod +x "$tmp/tools/macos/prewarm.sh" "$tmp/tools/macos/run.sh"

start=$(date +%s)
out=$(MACBOX_PREWARM_TIMEOUT=90 sh "$tmp/tools/macos/prewarm.sh" synthetic.exe 2>&1)
took=$(( $(date +%s) - start ))
printf '%s\n' "$out"

printf '%s\n' "$out" | grep -q 'pipelines=\[10, 2, 0, 0\]' || fail "first pipeline count not reported"
printf '%s\n' "$out" | grep -q 'pipelines=\[12, 2, 0, 0\]' || fail "second pipeline count not reported"
printf '%s\n' "$out" | grep -q 'all created pipelines compiled (pipelines=\[12, 2, 0, 0\])' \
    || fail "completion not detected"
[ "$took" -lt 60 ] || fail "stopped after ${took}s, not once the counts settled"
echo "prewarm-progress: ok (${took}s)"
