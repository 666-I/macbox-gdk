#!/bin/sh
# Exercise prune-metal-variants.sh on synthetic cache folders, without Wine,
# a GPU or a title. The most recently modified metal-cache-v2-* variant,
# usually the one in use, must survive whatever its age: a variant's folder
# date does not move when the cache is read or converted IR is added under
# ir/, so a warm cache looks old. The other variants are removed once
# `find -mtime +7` matches them.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-prune-variants.XXXXXX")
trap 'chmod -R u+w "$tmp" 2>/dev/null; rm -rf "$tmp"' EXIT
fail() { echo "prune-metal-variants: $*" >&2; exit 1; }
helper="$root/tools/macos/prune-metal-variants.sh"
prune() { sh "$helper" "$1" || fail "the helper failed on $1"; }
# The helper only reads its argument. Should that ever change, keep it away
# from a real cache.
export HOME="$tmp/home" MACBOX_METAL_CACHE="$tmp/unused"

# A `touch -t` stamp N days in the past (BSD date, else GNU date).
days_ago() { date -v-"$1"d +%Y%m%d%H%M 2>/dev/null || date -d "$1 days ago" +%Y%m%d%H%M; }

# variant <cache> <name> <stamp|now>: a variant folder holding an archive
# shard and a converted-IR entry, last modified at <stamp>.
variant() {
    mkdir -p "$1/$2/ir"
    : > "$1/$2/pipelines.metallib"
    : > "$1/$2/ir/entry.ir"
    [ "$3" = now ] || touch -t "$3" "$1/$2/ir" "$1/$2"
}
kept() { [ -f "$1/pipelines.metallib" ] && [ -f "$1/ir/entry.ir" ]; }

# 1. The usual setup has one variant. Months without a new archive shard do
#    not make it unused: it is the cache the next launch reads.
c="$tmp/lone"
variant "$c" metal-cache-v2-f1009-c0 202001010000
prune "$c"
kept "$c/metal-cache-v2-f1009-c0" || fail "the only variant was removed for being old"

# 2. Every variant is old: the most recently modified one stays, whatever the
#    order of the names. The others go, even with a date only days before it.
c="$tmp/all-old"
variant "$c" metal-cache-v2-f1009-c0 202001010000
variant "$c" metal-cache-v2-f1009-c100 202003010000
variant "$c" metal-cache-v2-f1010-c0 202002010000
variant "$c" metal-cache-v2-f1010-c1 202002270000
prune "$c"
kept "$c/metal-cache-v2-f1009-c100" || fail "the newest of several old variants was removed"
[ ! -e "$c/metal-cache-v2-f1009-c0" ] && [ ! -e "$c/metal-cache-v2-f1010-c0" ] \
    && [ ! -e "$c/metal-cache-v2-f1010-c1" ] || fail "an old variant that is not the newest survived"

# 3. The age cutoff still decides for variants that are not the newest, and
#    it looks at the variant folder only, not at what is inside. 6 and 9 days
#    are on either side of it however find rounds part of a day.
c="$tmp/cutoff"
variant "$c" metal-cache-v2-f1009-c0 "$(days_ago 6)"
touch -t 202001010000 "$c/metal-cache-v2-f1009-c0/ir"
variant "$c" metal-cache-v2-f1009-c1 "$(days_ago 9)"
variant "$c" metal-cache-v2-f1009-c2 now
prune "$c"
kept "$c/metal-cache-v2-f1009-c0" || fail "a 6-day-old variant lost files before the cutoff"
[ ! -e "$c/metal-cache-v2-f1009-c1" ] || fail "a 9-day-old variant that is not the newest survived"
kept "$c/metal-cache-v2-f1009-c2" || fail "the newest variant was removed"

# 4. Only real metal-cache-v2-* directories count. Other folders, plain files
#    and symbolic links are neither removed nor taken for the newest variant.
c="$tmp/others"
variant "$c" metal-cache-v2-f1009-c0 202001010000
variant "$c" metal-cache-v2-f1009-c1 202003010000
mkdir -p "$c/unrelated" "$tmp/elsewhere" "$tmp/elsewhere-old"
: > "$c/metal-cache-v2-file"
: > "$c/metal-cache-v2-file-old"
: > "$tmp/elsewhere-old/entry"
touch -t 202001010000 "$c/unrelated" "$c/metal-cache-v2-file-old" "$tmp/elsewhere-old"
ln -s "$tmp/elsewhere" "$c/metal-cache-v2-link"
ln -s "$tmp/elsewhere-old" "$c/metal-cache-v2-link-old"
prune "$c"
kept "$c/metal-cache-v2-f1009-c1" || fail "a plain file or a symbolic link was taken for the newest variant"
[ ! -e "$c/metal-cache-v2-f1009-c0" ] || fail "an old variant survived beside a plain file and a symbolic link"
[ -d "$c/unrelated" ] && [ -f "$c/metal-cache-v2-file" ] && [ -f "$c/metal-cache-v2-file-old" ] \
    && [ -L "$c/metal-cache-v2-link" ] && [ -d "$tmp/elsewhere" ] \
    && [ -L "$c/metal-cache-v2-link-old" ] && [ -f "$tmp/elsewhere-old/entry" ] \
    || fail "something that is not a variant folder was removed"

# 5. A cache path with spaces and glob characters is taken literally.
c="$tmp/odd [dir] *x"
variant "$c" metal-cache-v2-f1009-c0 202001010000
variant "$c" metal-cache-v2-f1009-c1 202003010000
prune "$c"
kept "$c/metal-cache-v2-f1009-c1" || fail "the newest variant was removed under an unusual cache path"
[ ! -e "$c/metal-cache-v2-f1009-c0" ] || fail "an old variant survived under an unusual cache path"

# 6. A cache folder without variants is left alone, and a missing one is not
#    an error and is not created.
mkdir "$tmp/empty"
prune "$tmp/empty"
[ -z "$(ls -A "$tmp/empty")" ] || fail "something appeared in a cache folder without variants"
prune "$tmp/absent"
[ ! -e "$tmp/absent" ] || fail "a missing cache folder was created"

# 7. A variant that cannot be removed makes the helper exit non-zero and does
#    not keep the other old variants. This needs a folder whose entries its
#    owner cannot delete. Root and some file systems allow it anyway, so
#    probe first.
mkdir "$tmp/probe"
: > "$tmp/probe/entry"
chmod 555 "$tmp/probe"
if ! rm -f "$tmp/probe/entry" 2>/dev/null; then
    c="$tmp/stuck"
    variant "$c" metal-cache-v2-f1009-c0 202001010000
    variant "$c" metal-cache-v2-f1009-c1 202002010000
    variant "$c" metal-cache-v2-f1009-c2 now
    chmod 555 "$c/metal-cache-v2-f1009-c0/ir"
    if sh "$helper" "$c" 2>/dev/null; then
        fail "the helper exited zero although a variant could not be removed"
    fi
    chmod 755 "$c/metal-cache-v2-f1009-c0/ir"
    [ ! -e "$c/metal-cache-v2-f1009-c1" ] || fail "a variant that could not be removed kept another old one"
    kept "$c/metal-cache-v2-f1009-c2" || fail "the newest variant was removed after a failed removal"
fi

echo "prune-metal-variants: ok"
