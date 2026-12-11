#!/bin/sh
# Optional maintenance for old Metal archive caches. Other Wine/Metal processes
# can share these directories; their timestamps do not prove they are inactive.
set -eu
[ "${MACBOX_SKIP_CACHE_PRUNE:-0}" = 1 ] && exit 0

darwin_cache=$(getconf DARWIN_USER_CACHE_DIR 2>/dev/null || true)
if [ -n "$darwin_cache" ] && [ -d "$darwin_cache" ]; then
    for ga_dir in \
        "$darwin_cache/com.codeweavers.CrossOver.wineloader/com.apple.gpuarchiver" \
        "$darwin_cache/com.apple.gpuarchiver"; do
        [ -d "$ga_dir" ] && find "$ga_dir" -mindepth 1 -maxdepth 1 -name 'gpuarchiver-*' -mmin +1 -exec rm -rf {} + 2>/dev/null || true
    done
fi

# Retain the launcher's existing age-based GPU-archiver cleanup by default;
# only the shared Metal cache variants need an explicit opt-in.
[ "${MACBOX_PRUNE_CACHE:-0}" = 1 ] || exit 0

mcache="${MACBOX_METAL_CACHE:-$HOME/Library/Caches/macbox-gdk/metal-cache}"
if [ -d "$mcache" ]; then
    newest=''
    newest_mtime=-1
    for variant in "$mcache"/metal-cache-v2-*; do
        [ -d "$variant" ] && [ ! -L "$variant" ] || continue
        mtime=$(stat -f %m "$variant" 2>/dev/null) || mtime=$(stat -c %Y "$variant" 2>/dev/null) || { newest=''; break; }
        case "$mtime" in ''|*[!0-9]*) newest=''; break ;; esac
        if [ "$mtime" -gt "$newest_mtime" ]; then
            newest_mtime=$mtime
            newest=$variant
        fi
    done
    if [ -n "$newest" ]; then
        for variant in "$mcache"/metal-cache-v2-*; do
            [ -d "$variant" ] && [ ! -L "$variant" ] || continue
            [ "$variant" = "$newest" ] && continue
            find "$variant" -prune -mtime +7 -exec rm -rf {} + 2>/dev/null || true
        done
    fi
    find "$mcache" -maxdepth 2 -name '*.tmp.*' -mmin +10 -delete 2>/dev/null || true
fi
