#!/bin/sh
# Exercise the real runner and summary with a synthetic launcher.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-play-bench-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
fail() { echo "play-bench test: $*" >&2; exit 1; }
mkdir -p "$tmp/project/tools/macos"
cp "$root/tools/macos/play-bench.sh" "$root/tools/macos/bench-summary.sh" \
    "$root/tools/macos/run-log.sh" "$tmp/project/tools/macos/"
cat > "$tmp/project/macbox.sh" <<'FAKE'
#!/bin/sh
exec python3 - "$@" <<'PYEOF'
import os
from pathlib import Path
import sys
import time

assert sys.argv[1:] == ["run", "--mute", "/synthetic/title with spaces.exe", "--", "argument with spaces"]
assert "MACBOX_KEYS" not in os.environ
keys = Path(os.environ["MACBOX_KEYS_FILE"])
assert keys.read_text() == ""
state = Path(os.environ["PLAY_BENCH_TEST_STATE"])
with (state / "pids").open("a") as stream:
    print(os.getpid(), file=stream)
attempt = len((state / "pids").read_text().splitlines())

if os.environ.get("PLAY_BENCH_TEST_NEVER_READY"):
    print("INFO metal frame summary fps=90.00", flush=True)
    time.sleep(10)
stuck_test = os.environ.get("PLAY_BENCH_TEST_STUCK")
if attempt == 1 and not stuck_test:
    sys.exit(17)
print("booted", flush=True)
if attempt == 2:
    print("MacBox: unhandled exception", flush=True)
    time.sleep(10)

def frame(fps):
    print(f"INFO metal frame summary fps={fps}.00 frame_ms=24 gpu_ms=12", flush=True)

if stuck_test:
    previous = ""
    updates = 0
    while True:
        schedule = keys.read_text()
        if schedule and schedule != previous:
            (state / f"stuck-keys-{updates}").write_text(schedule)
            previous = schedule
            updates += 1
        frame(42)
        time.sleep(0.025)

def await_schedule(predicate):
    until = time.monotonic() + 5
    while time.monotonic() < until:
        value = keys.read_text()
        if value and predicate(value):
            return value
        frame(90)
        time.sleep(0.025)
    sys.exit("schedule did not arrive")

menu = await_schedule(lambda value: ":Esc:" in value)
assert menu.splitlines() == ["0.000000000:Esc:0.150000000", "0.300000000:Esc:0.150000000"]
scenario = await_schedule(lambda value: ":W:" in value)
(state / f"scenario-{attempt}").write_text(scenario)
assert ":Esc:" not in scenario

if attempt == 3:
    time.sleep(10)
else:
    until = time.monotonic() + 0.25
    while time.monotonic() < until:
        frame(80)
        time.sleep(0.025)
    while True:
        frame(42)
        time.sleep(0.025)
PYEOF
FAKE
chmod +x "$tmp/project/macbox.sh"
printf '0:W:0.1,0.1:L\n' > "$tmp/scenario.txt"
export PLAY_BENCH_TEST_STATE="$tmp" MACBOX_LOG=info MACBOX_KEYS='0:Esc'
bench="$tmp/project/tools/macos/play-bench.sh"
sh "$bench" --scenario "$tmp/scenario.txt" --loop --seed 42 \
    --ready-line booted --ready-timeout 2 --menu-key Esc --menu-presses 2 \
    --menu-gap 0.3 --warmup 0.55 --duration 3 --freeze-timeout 0.9 --retries 3 \
    --out "$tmp/logs" -- --mute '/synthetic/title with spaces.exe' -- 'argument with spaces' \
    > "$tmp/summary" 2> "$tmp/status" || { cat "$tmp/status" >&2; fail "benchmark failed"; }

grep -Fq 'launcher exited early (status 17)' "$tmp/status"
grep -Fq 'crash reported in launch log' "$tmp/status"
grep -Fq 'no metal frame summary for 0.9s' "$tmp/status"
grep -Fq 'fps: mean=42.00, median=42.00' "$tmp/summary"
cmp "$tmp/scenario-3" "$tmp/scenario-4"
[ "$(grep -c ':L:0.200000000$' "$tmp/scenario-4")" -ge 2 ] || fail "scenario did not loop"
grep -Eq '^[0-9.]+:[WASD]:(0\.[5-9]|1\.)' "$tmp/scenario-4"
grep -Eq '^[0-9.]+:[IJKL]:(0\.[5-9]|1\.)' "$tmp/scenario-4"
grep -Fq 'fps=80.00' "$tmp/logs/attempt-4.log"
if grep -Eq 'fps=(80|90)\.00' "$tmp/logs/attempt-4.measure.log"; then
    fail "measurement included warm-up or menu frames"
fi
while read -r pid; do
    if kill -0 "$pid" 2>/dev/null; then
        fail "launcher still running"
    fi
done < "$tmp/pids"

if PLAY_BENCH_TEST_NEVER_READY=1 sh "$bench" --scenario "$tmp/scenario.txt" \
    --ready-line booted --ready-timeout 0.5 --freeze-timeout 0.2 --retries 0 --out "$tmp/timeout" \
    -- --mute '/synthetic/title with spaces.exe' -- 'argument with spaces' \
    > "$tmp/timeout-summary" 2> "$tmp/timeout-status"; then
    fail "readiness timeout reported success"
fi
grep -Fq 'readiness timeout' "$tmp/timeout-status"
[ -f "$tmp/timeout/attempt-1.log" ] && [ ! -e "$tmp/timeout/attempt-2.log" ] ||
    fail "readiness timeout exceeded retry budget"

[ ! -e "$tmp/logs/tmp" ] && [ ! -e "$tmp/logs/attempt-4.stuck.csv" ] ||
    fail "window sampling was enabled by default"

if sh "$bench" --scenario "$tmp/scenario.txt" --stuck-recover --out "$tmp/project/output" \
    -- /synthetic/title.exe > "$tmp/inside-out" 2> "$tmp/inside-err"; then
    fail "accepted a window capture directory inside the source tree"
fi
grep -Fq 'window captures must be stored outside the source tree' "$tmp/inside-err"
[ ! -e "$tmp/project/output" ] || fail "created an output directory inside the source tree"

mkdir "$tmp/bin"
cat > "$tmp/bin/screencapture" <<'FAKE'
#!/bin/sh
set -eu
[ "$#" = 5 ] && [ "$1 $2 $3 $4" = '-x -o -l 123' ] || exit 1
[ "$PLAY_BENCH_TEST_STUCK" != denied ] || exit 1
printf 'synthetic capture\n' > "$5"
FAKE
cat > "$tmp/bin/window-probe" <<'FAKE'
#!/bin/sh
set -eu
case "$1" in
    find)
        [ "$2" = "${PLAY_BENCH_TEST_OWNER:-wine}" ] || exit 1
        echo 123
        ;;
    diff)
        [ "$2" != "$3" ] && [ -s "$2" ] && [ -s "$3" ] || exit 1
        checks="$PLAY_BENCH_TEST_STATE/checks"
        echo diff >> "$checks"
        case "$(wc -l < "$checks" | tr -d ' ')" in
            1) echo 0.5 ;;
            2) echo 8 ;;
            3|4) echo 1.25 ;;
            *) echo 0.75 ;;
        esac
        ;;
    *) exit 1 ;;
esac
FAKE
chmod +x "$tmp/bin/screencapture" "$tmp/bin/window-probe"
printf '0:W:30\n' > "$tmp/driving.txt"
mkdir "$tmp/stuck-state" "$tmp/denied-state"
PATH="$tmp/bin:$PATH" PLAY_BENCH_TEST_STUCK=1 PLAY_BENCH_TEST_OWNER='test wine' \
    PLAY_BENCH_TEST_STATE="$tmp/stuck-state" \
    sh "$bench" --scenario "$tmp/driving.txt" --menu-presses 0 --warmup 0.5 --duration 5.5 \
    --retries 0 --stuck-recover --stuck-interval 0.2 --window-owner 'test wine' \
    --out "$tmp/stuck" -- --mute '/synthetic/title with spaces.exe' -- 'argument with spaces' \
    > "$tmp/stuck-summary" 2> "$tmp/stuck-status" || { cat "$tmp/stuck-status" >&2; fail "recovery run failed"; }

grep -Eq 'stuck recovery 1 at [0-9.]+s \(diff 1\.25\)' "$tmp/stuck-status"
grep -Eq 'stuck recovery 2 at [0-9.]+s \(diff 0\.75\)' "$tmp/stuck-status"
grep -Fq 'stuck recovery: 2 recoveries, mean diff 2.083 (6 checks)' "$tmp/stuck-summary"
cut -d, -f2 "$tmp/stuck/attempt-1.stuck.csv" > "$tmp/diffs"
printf 'mean_luma_diff\n0.500000\n8.000000\n1.250000\n1.250000\n0.750000\n0.750000\n' | cmp - "$tmp/diffs"
for keys in "$tmp/stuck-state/stuck-keys-1" "$tmp/stuck-state/stuck-keys-2"; do
    grep -Fxq '0.000000000:S:1.500000000' "$keys"
    grep -Eq '^2\.900000000:W:[0-9.]+$' "$keys"
done
grep -Fxq '1.700000000:A:1.000000000' "$tmp/stuck-state/stuck-keys-1"
grep -Fxq '1.700000000:D:1.000000000' "$tmp/stuck-state/stuck-keys-2"
[ "$(find "$tmp/stuck/tmp" -type f | wc -l | tr -d ' ')" = 2 ] || fail "expected two retained captures"

PATH="$tmp/bin:$PATH" PLAY_BENCH_TEST_STUCK=denied PLAY_BENCH_TEST_STATE="$tmp/denied-state" \
    sh "$bench" --scenario "$tmp/driving.txt" --menu-presses 0 --warmup 0 --duration 0.8 \
    --retries 0 --stuck-recover --stuck-interval 0.15 \
    --out "$tmp/denied" -- --mute '/synthetic/title with spaces.exe' -- 'argument with spaces' \
    > "$tmp/denied-summary" 2> "$tmp/denied-status" || { cat "$tmp/denied-status" >&2; fail "capture failure aborted the run"; }
[ "$(grep -c 'warning: no window capture possible' "$tmp/denied-status")" = 1 ] ||
    fail "expected one capture warning"
grep -Fq 'stuck recovery: 0 recoveries, mean diff n/a (0 checks)' "$tmp/denied-summary"

echo 'play-bench: ok'
