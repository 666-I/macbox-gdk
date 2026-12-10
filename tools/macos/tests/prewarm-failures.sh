#!/bin/sh
# An early exit or timeout must not be reported as a successful prewarm.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-prewarm-failure.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/project/tools/macos" "$tmp/bin"
cp "$root/tools/macos/prewarm.sh" "$tmp/project/tools/macos/prewarm.sh"
cat > "$tmp/project/tools/macos/run.sh" <<'EOF'
#!/bin/sh
if [ "$MACBOX_TEST_PREWARM_MODE" = exit ]; then
    echo 'synthetic launch failure' >&2
    exit 7
fi
exec /bin/sleep 10
EOF
cat > "$tmp/bin/sleep" <<'EOF'
#!/bin/sh
exec /bin/sleep 0.05
EOF
chmod +x "$tmp/project/tools/macos/run.sh" "$tmp/bin/sleep"
export PATH="$tmp/bin:$PATH"
check_failure() {
    mode=$1
    timeout=$2
    expected=$3
    if MACBOX_TEST_PREWARM_MODE="$mode" MACBOX_PREWARM_TIMEOUT="$timeout" \
        sh "$tmp/project/tools/macos/prewarm.sh" synthetic.exe > "$tmp/output" 2>&1; then
        echo "$mode: expected failure" >&2; exit 1
    fi
    grep -q "$expected" "$tmp/output" || { cat "$tmp/output" >&2; exit 1; }
    if grep -q 'caches are now warm' "$tmp/output"; then
        echo "$mode: reported success after failure" >&2; exit 1
    fi
}
check_failure exit 10 'exited (status 7) before completion'
grep -q 'synthetic launch failure' "$tmp/output" || { echo 'missing launch error output' >&2; exit 1; }
check_failure timeout 10 'timed out after 10s'
check_failure timeout bad 'must be a positive number'
echo 'prewarm-failures: ok'
