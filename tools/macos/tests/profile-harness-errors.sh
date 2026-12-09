#!/bin/sh
# Exercise profile-harness.sh --analyze on a synthetic run log: a frame
# summary with nonzero gpu_errors must be listed in the report's errors
# section, and one with gpu_errors=0 must not.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-profile-errors.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
fail() { echo "profile-harness-errors: $*" >&2; exit 1; }

e=$(printf '\033')
summary() {
    printf '%s[32m INFO%s[0m %s[2mgdk_gpu::metal%s[0m: metal frame summary %s[3mframe%s[0m%s[2m=%s[0m%s %s[3mfps%s[0m%s[2m=%s[0m30.00 %s[3mgpu_ms%s[0m%s[2m=%s[0m20.0 %s[3mgpu_errors%s[0m%s[2m=%s[0m%s\n' \
        "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$1" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$e" "$2"
}
{
    summary 150 0
    summary 300 3
    summary 450 0
} > "$tmp/run.log"

sh "$root/tools/macos/profile-harness.sh" --analyze "$tmp" > /dev/null
[ -f "$tmp/report.md" ] || fail "no report.md written"

grep -q '^## 7\. GPU / Memory Errors (1)$' "$tmp/report.md" \
    || fail "expected one GPU error in the report, got: $(grep '^## 7' "$tmp/report.md" || echo 'no errors section')"
grep -q 'frame=300 .*gpu_errors=3' "$tmp/report.md" || fail "the gpu_errors=3 frame summary is not listed"
if grep -q 'frame=150 .*gpu_errors=0' "$tmp/report.md"; then
    fail "a frame summary with gpu_errors=0 is listed as an error"
fi
echo "profile-harness-errors: ok"
