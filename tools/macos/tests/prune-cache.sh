#!/bin/sh
# Verify the cache cleanup gate against disposable, synthetic directories.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-prune-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin" "$tmp/global/com.apple.gpuarchiver/gpuarchiver-old" "$tmp/global/com.apple.gpuarchiver/gpuarchiver-new" "$tmp/cache/metal-cache-v2-f9-c0" "$tmp/cache/metal-cache-v2-f10-c0"
cat > "$tmp/bin/getconf" <<'EOF'
#!/bin/sh
printf '%s\n' "$MACBOX_TEST_DARWIN_CACHE"
EOF
chmod +x "$tmp/bin/getconf"
export PATH="$tmp/bin:$PATH" MACBOX_TEST_DARWIN_CACHE="$tmp/global" MACBOX_METAL_CACHE="$tmp/cache"
archive="$tmp/global/com.apple.gpuarchiver/gpuarchiver-old"
variant="$tmp/cache/metal-cache-v2-f9-c0"
touch "$tmp/cache/archive.tmp.123"
touch -t 202001010000 "$archive" "$variant" "$tmp/cache/archive.tmp.123"
touch -t 202101010000 "$tmp/cache/metal-cache-v2-f10-c0"
mkdir -p "$tmp/symlink-target"
touch -t 203001010000 "$tmp/symlink-target"
ln -s "$tmp/symlink-target" "$tmp/cache/metal-cache-v2-symlink"
touch -h -t 203001010000 "$tmp/cache/metal-cache-v2-symlink"
(unset MACBOX_PRUNE_CACHE MACBOX_SKIP_CACHE_PRUNE; sh "$root/tools/macos/prune-cache.sh")
[ ! -e "$archive" ] && [ -d "$variant" ] && [ -f "$tmp/cache/archive.tmp.123" ] || {
    echo 'default: orphaned GPU scratch was not removed or Metal cache changed' >&2; exit 1;
}
mkdir -p "$tmp/global/com.apple.gpuarchiver/gpuarchiver-old" "$tmp/cache/metal-cache-v2-f9-c0"
touch -t 202001010000 "$tmp/global/com.apple.gpuarchiver/gpuarchiver-old" "$tmp/cache/metal-cache-v2-f9-c0"
MACBOX_PRUNE_CACHE=1 MACBOX_SKIP_CACHE_PRUNE=1 sh "$root/tools/macos/prune-cache.sh"
[ -d "$tmp/global/com.apple.gpuarchiver/gpuarchiver-old" ] || { echo 'explicit skip removed GPU scratch' >&2; exit 1; }
[ -d "$variant" ] && [ -f "$tmp/cache/archive.tmp.123" ] || { echo 'explicit skip removed Metal cache data' >&2; exit 1; }
MACBOX_PRUNE_CACHE=1 MACBOX_SKIP_CACHE_PRUNE=0 sh "$root/tools/macos/prune-cache.sh"
[ ! -e "$tmp/cache/archive.tmp.123" ] && [ ! -d "$tmp/cache/metal-cache-v2-f9-c0" ] || { echo 'opt-in: stale cache fixtures retained' >&2; exit 1; }
[ -d "$tmp/cache/metal-cache-v2-f10-c0" ] && [ -L "$tmp/cache/metal-cache-v2-symlink" ] && [ -d "$tmp/global/com.apple.gpuarchiver/gpuarchiver-new" ] || { echo 'opt-in: fresh fixtures removed' >&2; exit 1; }

# The newest variant is preserved even if every variant is older than a week.
mkdir -p "$tmp/old cache/metal-cache-v2-a" "$tmp/old cache/metal-cache-v2-b"
touch "$tmp/old cache/metal-cache-v2-a/archive.tmp.1"
touch -t 202001010000 "$tmp/old cache/metal-cache-v2-a/archive.tmp.1"
touch -t 202001010000 "$tmp/old cache/metal-cache-v2-a"
touch -t 202101010000 "$tmp/old cache/metal-cache-v2-b"
MACBOX_METAL_CACHE="$tmp/old cache" MACBOX_PRUNE_CACHE=1 sh "$root/tools/macos/prune-cache.sh"
[ ! -e "$tmp/old cache/metal-cache-v2-a" ] && [ -d "$tmp/old cache/metal-cache-v2-b" ] || { echo 'newest old variant was not preserved' >&2; exit 1; }

# Exercise the GNU-stat fallback as well as macOS stat.
mkdir -p "$tmp/old cache/metal-cache-v2-a"
touch -t 202001010000 "$tmp/old cache/metal-cache-v2-a"
cat > "$tmp/bin/stat" <<'EOF'
#!/bin/sh
if [ "$1" = -f ]; then echo unexpected-output; exit 1; fi
[ "$1" = -c ] || exit 1
exec /usr/bin/stat -f %m "$3"
EOF
chmod +x "$tmp/bin/stat"
if /usr/bin/stat -f %m "$tmp/old cache/metal-cache-v2-a" >/dev/null 2>&1; then
    MACBOX_METAL_CACHE="$tmp/old cache" MACBOX_PRUNE_CACHE=1 sh "$root/tools/macos/prune-cache.sh"
    [ ! -e "$tmp/old cache/metal-cache-v2-a" ] && [ -d "$tmp/old cache/metal-cache-v2-b" ] || { echo 'stat fallback failed' >&2; exit 1; }
fi

# Do not remove any variant if modification times cannot be read.
mkdir -p "$tmp/old cache/metal-cache-v2-a"
touch -t 202001010000 "$tmp/old cache/metal-cache-v2-a"
printf '#!/bin/sh\nexit 1\n' > "$tmp/bin/stat"
chmod +x "$tmp/bin/stat"
MACBOX_METAL_CACHE="$tmp/old cache" MACBOX_PRUNE_CACHE=1 sh "$root/tools/macos/prune-cache.sh"
[ -d "$tmp/old cache/metal-cache-v2-a" ] && [ -d "$tmp/old cache/metal-cache-v2-b" ] || { echo 'removed a variant after stat failure' >&2; exit 1; }
echo 'prune-cache: ok'
