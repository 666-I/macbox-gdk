#!/bin/sh
# Run a repeatable input scenario and summarise its steady-state Metal log.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
exec python3 - "$root" "$@" <<'PYEOF'
import argparse
import math
import os
from pathlib import Path
import random
import re
import signal
import subprocess
import sys
import tempfile
import time

FRAME = b"metal frame summary"
ANSI_STYLE = re.compile(rb"\x1b\[[0-9;]*m")
FPS_FIELD = re.compile(rb"\bfps=\d+(?:\.\d+)?(?=$|\s)")
KEY_NAME = re.compile(r"[A-Za-z0-9]|Enter|Esc|Tab|Back|Up|Down|Left|Right")
RELEASE_GAP = 0.2
POLL_INTERVAL = 0.05
stop_signal = None


class RunFailed(Exception):
    """A launch or gameplay failure eligible for retry."""


def seconds(value):
    result = float(value)
    if not math.isfinite(result) or result < 0:
        raise ValueError("expected finite, non-negative seconds")
    return result


def read_scenario(path):
    events = []
    for entry in re.split(r"[,\n]", path.read_text(encoding="utf-8")):
        if not entry.strip():
            continue
        try:
            at, key, *holds = (part.strip() for part in entry.split(":"))
            if not KEY_NAME.fullmatch(key) or len(holds) > 1:
                raise ValueError
            start = seconds(at)
            hold = seconds(holds[0]) if holds else 0.2
            if not math.isfinite(start + hold) or hold == 0:
                raise ValueError
        except ValueError:
            raise ValueError(f"{path}: invalid key entry {entry!r}") from None
        events.append((start, key, hold))
    if not events:
        raise ValueError(f"{path}: scenario is empty")
    return events


def scenario_schedule(events, duration, loop, seed):
    """Expand against one clock, including the seeded motion between passes."""
    rng = random.Random(seed)
    period = max(at + hold for at, _, hold in events) + RELEASE_GAP
    offset = 0
    while offset < duration:
        for at, key, hold in events:
            if offset + at < duration:
                yield offset + at, key, hold
        offset += period
        if seed is not None:
            while offset < duration:
                hold = rng.uniform(0.5, 2.0)
                yield offset, rng.choice("WASD"), hold
                yield offset, rng.choice("IJKL"), hold
                offset += hold + RELEASE_GAP
                if loop:
                    break
        if not loop:
            break


def publish_keys(path, events):
    pending = path.with_suffix(".next")
    pending.write_text("".join(f"{at:.9f}:{key}:{hold:.9f}\n" for at, key, hold in events),
                       encoding="ascii")
    pending.replace(path)


def note(message):
    print(f"play-bench: {message}", file=sys.stderr, flush=True)


def request_stop(signum, _frame):
    global stop_signal
    stop_signal = signum


def check_stop():
    if stop_signal is not None:
        raise SystemExit(128 + stop_signal)


def stop_process(process):
    # Scope both signals to this launch. Give run.sh time for prefix cleanup
    # before forcing an unresponsive launcher or any surviving descendants out.
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(process.pid, sig)
        except ProcessLookupError:
            break
        if sig == signal.SIGTERM:
            try:
                process.wait(timeout=12)
            except subprocess.TimeoutExpired:
                pass
    process.wait()


class Monitor:
    def __init__(self, process, stream, freeze_timeout):
        self.process = process
        self.stream = stream
        self.freeze_timeout = freeze_timeout
        self.pending = b""
        self.last_frame = None

    def watch(self, duration, ready=None, measure=None):
        deadline = time.monotonic() + duration
        frames = 0
        while True:
            check_stop()
            now = time.monotonic()
            chunk = self.stream.read(65536)
            lines = (self.pending + chunk).split(b"\n")
            self.pending = lines.pop()
            matched = False
            for raw in lines:
                line = ANSI_STYLE.sub(b"", raw)
                if b"MacBox: unhandled exception" in line or b"wine: Unhandled" in line:
                    raise RunFailed("crash reported in launch log")
                if FRAME in line:
                    self.last_frame = now
                    if measure is not None and now < deadline and FPS_FIELD.search(line):
                        frames += 1
                if ready is not None and ready in line:
                    matched = True
                if measure is not None and now < deadline:
                    measure.write(raw + b"\n")

            status = self.process.poll()
            if status is not None:
                raise RunFailed(f"launcher exited early (status {status})")
            if ready is None and now - self.last_frame >= self.freeze_timeout:
                raise RunFailed(f"no metal frame summary for {self.freeze_timeout:g}s")
            if now >= deadline:
                if ready is not None:
                    raise RunFailed("readiness timeout")
                return frames
            if matched:
                # Before readiness the separate startup timeout applies.
                self.last_frame = now
                return frames
            if len(chunk) < 65536:
                time.sleep(min(POLL_INTERVAL, max(0, deadline - time.monotonic())))


def run_attempt(command, env, log, measure_log, keys, menu, scenario, args):
    publish_keys(keys, ())
    with log.open("wb") as output, log.open("rb") as stream:
        process = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=output,
                                   stderr=subprocess.STDOUT, start_new_session=True)
        try:
            monitor = Monitor(process, stream, args.freeze_timeout)
            monitor.watch(args.ready_timeout, ready=args.ready_line.encode("utf-8"))
            if menu:
                note(f"ready, sending {len(menu)} menu presses")
                publish_keys(keys, menu)
                last_at, _, hold = menu[-1]
                monitor.watch(last_at + hold + RELEASE_GAP)

            note(f"starting scenario ({args.warmup:g}s warm-up, {args.duration:g}s measurement)")
            publish_keys(keys, scenario)
            monitor.watch(args.warmup)
            with measure_log.open("wb") as measure:
                # --since 2 discards the first batch of each metric, which
                # may contain frames from before the measurement started.
                measure.write(b"# play-bench measurement\n")
                frames = monitor.watch(args.duration, measure=measure)
            if frames < 2:
                raise RunFailed("measurement captured fewer than two frame summaries")
        finally:
            stop_process(process)


def main():
    root = Path(sys.argv[1])
    parser = argparse.ArgumentParser(prog="play-bench.sh",
                                     usage="%(prog)s [options] -- <macbox.sh run args>")
    parser.add_argument("--scenario", required=True, type=Path, help="file of timed key entries")
    parser.add_argument("--loop", action="store_true", help="repeat the scenario after the last release")
    parser.add_argument("--seed", type=int, help="add repeatable random movement and turns")
    parser.add_argument("--ready-line", default=FRAME.decode(), help="literal readiness text (default: %(default)s)")
    parser.add_argument("--ready-timeout", type=seconds, default=180, help="startup timeout in seconds (default: %(default)s)")
    parser.add_argument("--menu-key", default="Enter", help="key for the menu phase (default: %(default)s)")
    parser.add_argument("--menu-gap", type=seconds, default=4, help="seconds between presses (default: %(default)s)")
    parser.add_argument("--menu-presses", type=int, default=5, help="menu press count, 0 to skip (default: %(default)s)")
    parser.add_argument("--warmup", type=seconds, default=10, help="seconds before measurement (default: %(default)s)")
    parser.add_argument("--duration", type=seconds, default=30, help="measurement seconds (default: %(default)s)")
    parser.add_argument("--freeze-timeout", type=seconds, default=20, help="seconds without a frame summary (default: %(default)s)")
    parser.add_argument("--retries", type=int, default=1, help="additional attempts after failure (default: %(default)s)")
    parser.add_argument("--out", type=Path, help="new output directory (default: a temporary directory)")
    parser.add_argument("run_args", nargs=argparse.REMAINDER)
    args = parser.parse_args(sys.argv[2:])
    if args.run_args[:1] != ["--"] or len(args.run_args) < 2:
        parser.error("provide macbox.sh run arguments after --")
    if not args.ready_line.strip() or not KEY_NAME.fullmatch(args.menu_key):
        parser.error("provide nonempty readiness text and a supported menu key")
    if min(args.ready_timeout, args.menu_gap, args.duration, args.freeze_timeout) <= 0:
        parser.error("timeouts, menu gap and duration must be positive")
    if min(args.menu_presses, args.retries) < 0:
        parser.error("menu presses and retries must be non-negative")

    try:
        events = read_scenario(args.scenario)
    except (ValueError, OSError) as error:
        parser.error(str(error))

    menu_hold = min(0.2, args.menu_gap / 2)
    menu = [(index * args.menu_gap, args.menu_key, menu_hold)
            for index in range(args.menu_presses)]
    scenario = list(scenario_schedule(events, args.warmup + args.duration, args.loop, args.seed))
    if args.out is None:
        out = Path(tempfile.mkdtemp(prefix="macbox-play-bench."))
    else:
        out = args.out.resolve()
        out.mkdir(parents=True)
    note(f"logs in {out}")

    command = [str(root / "macbox.sh"), "run", *args.run_args[1:]]
    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, request_stop)
    with tempfile.TemporaryDirectory(prefix="macbox-play-keys.") as tmp:
        keys = Path(tmp).resolve() / "keys.txt"
        env = dict(os.environ, MACBOX_KEYS_FILE=str(keys))
        env.pop("MACBOX_KEYS", None)
        env.setdefault("MACBOX_LOG", "info")
        for attempt in range(1, args.retries + 2):
            check_stop()
            log = out / f"attempt-{attempt}.log"
            measure = out / f"attempt-{attempt}.measure.log"
            note(f"attempt {attempt}/{args.retries + 1}, log {log}")
            try:
                run_attempt(command, env, log, measure, keys, menu, scenario, args)
            except RunFailed as error:
                note(str(error))
                continue
            check_stop()
            summary = root / "tools/macos/bench-summary.sh"
            return subprocess.call(["sh", str(summary), str(measure), "--since", "2"])
    check_stop()
    return 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except OSError as error:
        note(str(error))
        sys.exit(1)
PYEOF
