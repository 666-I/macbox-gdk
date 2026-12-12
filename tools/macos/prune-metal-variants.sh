#!/bin/sh
# Removes stale metal-cache-v2-* variant folders from a Metal cache folder
# (MACBOX_METAL_CACHE). The Metal bridge keeps one variant per GPU family and
# IR flag set, holding its pipeline archive shards and converted IR.
#
# A variant's folder date moves when the bridge creates the variant or writes
# an archive shard in it, not when the cache is read or converted IR is added
# under ir/, so a warm cache that every launch uses still looks old. The most
# recently modified variant, usually the one in use, is therefore kept whatever
# its age. The others are removed once `find -mtime +7` matches them.
#
# Usage:
#   tools/macos/prune-metal-variants.sh /path/to/metal-cache
set -eu
[ $# -eq 1 ] || { echo "usage: $0 <metal-cache-dir>" >&2; exit 2; }
cache=$1
[ -d "$cache" ] || exit 0

newest=
for variant in "$cache"/metal-cache-v2-*; do
    [ -d "$variant" ] && [ ! -L "$variant" ] || continue
    if [ -z "$newest" ] || [ "$variant" -nt "$newest" ]; then
        newest=$variant
    fi
done

# A variant that cannot be removed must not keep the ones after it.
status=0
for variant in "$cache"/metal-cache-v2-*; do
    [ -d "$variant" ] && [ ! -L "$variant" ] || continue
    [ "$variant" != "$newest" ] || continue
    find "$variant" -maxdepth 0 -type d -mtime +7 -exec rm -rf {} + || status=1
done
exit "$status"
