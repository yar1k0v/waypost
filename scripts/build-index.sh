#!/bin/sh
# Prepares the sources of a region and builds a waypost index. Entry point of
# the builder image. With arguments it runs waypost-builder with them, for
# example "show".
#
# Env:
#   WAYPOST_REGION     the region file (docs/region.md)
#   WAYPOST_REGION_DB  folder of the region database (default $WORK_DIR/region)
#   WORK_DIR           default /work. Keep it on a volume: then a changed rule
#                      needs no download
#   INDEX_OUT          index file to write (default /index/waypost.wpi)
#   REBUILD            1 asks the origins for newer data and builds again
#   WAYPOST_STORAGE    s3://bucket/prefix (optional): publish the index there as
#                      a new version, with the AWS_* variables for the credentials
#                      and WAYPOST_INDEX_VERSION and WAYPOST_KEEP_VERSIONS as in
#                      docs/operations.md
#
# The settings of 0.3.1 still work instead of WAYPOST_REGION: PBF_URLS (OSM
# extracts, space-separated), WAYPOST_LANGS (default en) and SOURCES (a file
# with [[source]] entries). The region database is then removed after the build.
#
# The run is skipped when INDEX_OUT exists and has the same settings id: a hash
# of the region file, own files and the waypost-builder binary, recorded in
# INDEX_OUT.settings. A new builder image always rebuilds, so an index format
# change never leaves the server with an index it cannot read.
# With WAYPOST_STORAGE the storage is asked first, before any download: when
# its latest version was built from the same settings, nothing is built and
# nothing is published. A local file that is up to date is still published.
# A latest version that cannot be used (info file does not parse, index file
# missing or of another size) is a warning, and the run builds or publishes a
# new version. A wrong SHA-256 with the right size is not seen: use REBUILD=1.
# Exit code: 0 on success or skip, non-zero on any failure. On failure
# INDEX_OUT is left as it was and the latest version in the storage is the
# same as before.
#
# waypost-builder writes INDEX_OUT.tmp and renames it to INDEX_OUT when the
# index is complete, so a running server never sees a half-written file.
set -eu
[ $# -eq 0 ] || exec waypost-builder "$@"
out=${INDEX_OUT:-/index/waypost.wpi}

publish() {
    version=$(waypost-builder publish "$out" --settings-id "$settings_id")
    echo "published version $version"
}

# Checks the settings too: a mistake ends the run here, before any download.
settings_id=$(waypost-builder settings-id)
if [ -n "${WAYPOST_STORAGE:-}" ]; then
    # Also with REBUILD=1: a wrong address fails here, before the long build.
    published=$(waypost-builder published)
    if [ "${REBUILD:-0}" != 1 ] && [ "${published#* }" = "$settings_id" ]; then
        echo "storage is up to date: version ${published% *} (set REBUILD=1 to rebuild)"
        exit 0
    fi
fi
if [ -f "$out" ] && [ "${REBUILD:-0}" != 1 ] \
    && [ "$(cat "$out.settings" 2>/dev/null)" = "$settings_id" ]; then
    if [ -z "${WAYPOST_STORAGE:-}" ]; then
        echo "index is up to date: $out (set REBUILD=1 to rebuild)"
        exit 0
    fi
    echo "index is up to date: $out, not in the storage yet"
    publish
    exit 0
fi

# With the settings of 0.3.1 every run asks for newer data: a database is there
# only when an earlier build failed, and it can be old.
if [ "${REBUILD:-0}" = 1 ] || [ -z "${WAYPOST_REGION:-}" ]; then
    waypost-builder prepare --refresh
else
    waypost-builder prepare
fi
mkdir -p "$(dirname "$out")"
waypost-builder build --out "$out"
printf '%s\n' "$settings_id" > "$out.settings"
if [ -z "${WAYPOST_REGION:-}${WAYPOST_REGION_DB:-}" ]; then
    # The settings of 0.3.1: nothing stays on the disk, as before.
    rm -rf "${WORK_DIR:-/work}/region"
fi
echo "wrote $out"
if [ -n "${WAYPOST_STORAGE:-}" ]; then
    publish
fi
