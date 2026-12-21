#!/bin/sh
# Builds a waypost index from Geofabrik extracts. Runs in the builder image.
#
# Env:
#   PBF_URLS       space-separated Geofabrik extract URLs (required)
#   WAYPOST_LANGS  name languages, comma-separated (default en)
#   SOURCES        settings file for sources besides OSM (optional), for example
#                  /etc/waypost/sources/india.toml. See docs/sources.md
#   INDEX_OUT      index file to write (default /index/waypost.wpi)
#   REBUILD        1 forces a rebuild
#   WAYPOST_STORAGE  s3://bucket/prefix (optional): publish the index there as
#                  a new version, with the AWS_* variables for the credentials
#                  and WAYPOST_INDEX_VERSION and WAYPOST_KEEP_VERSIONS as in
#                  docs/operations.md. Without it nothing changes.
#
# The build is skipped when INDEX_OUT exists and was built from the same
# URLs, WAYPOST_LANGS, SOURCES file and waypost-builder binary (recorded in
# INDEX_OUT.settings). A new builder image always rebuilds, so an index
# format change never leaves the server with an index it cannot read.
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
: "${PBF_URLS:?set PBF_URLS}"
langs=${WAYPOST_LANGS:-en}
out=${INDEX_OUT:-/index/waypost.wpi}
work=${WORK_DIR:-/work}

builder=$(sha256sum "$(command -v waypost-builder)" | cut -d' ' -f1)
settings="urls=$PBF_URLS langs=$langs builder=$builder"
sources=""
if [ -n "${SOURCES:-}" ]; then
    # Checks the settings file. One line per source: name url
    sources=$(waypost-builder --sources "$SOURCES" --print-sources)
    settings="$settings sources=$(sha256sum < "$SOURCES" | cut -d' ' -f1)"
fi
settings_id=$(printf '%s\n' "$settings" | sha256sum | cut -d' ' -f1)
if [ -n "${WAYPOST_STORAGE:-}" ]; then
    # Also with REBUILD=1: a wrong address fails here, before the long build.
    published=$(waypost-builder --print-published)
    if [ "${REBUILD:-0}" != 1 ] && [ "${published#* }" = "$settings_id" ]; then
        echo "storage is up to date: version ${published% *} (set REBUILD=1 to rebuild)"
        exit 0
    fi
fi
if [ -f "$out" ] && [ "${REBUILD:-0}" != 1 ] \
    && [ "$(cat "$out.settings" 2>/dev/null)" = "$settings" ]; then
    if [ -z "${WAYPOST_STORAGE:-}" ]; then
        echo "index is up to date: $out (set REBUILD=1 to rebuild)"
        exit 0
    fi
    echo "index is up to date: $out, not in the storage yet"
    version=$(waypost-builder --publish "$out" --settings-id "$settings_id")
    echo "published version $version"
    exit 0
fi
mkdir -p "$work/pbf" "$work/prep" "$work/extra-sources" "$(dirname "$out")"

# The sources come first: a wrong URL then fails before the long OSM steps.
# "$@" holds the builder flags for the sources: SOURCES may have a space.
set --
if [ -n "$sources" ]; then
    while read -r name url; do
        echo "download source $name: $url"
        file="$work/extra-sources/$name"
        part="$file.part"
        curl -fSL --retry 3 -o "$part" "$url"
        case ${url%%\?*} in
            *.7z) 7z x -so "$part" > "$file" ;;
            # The archives of GeoNames also hold a readme.txt.
            *.zip) 7z x -so "$part" '-x!readme.txt' > "$file" ;;
            *.gz) gzip -dc "$part" > "$file" ;;
            *) mv "$part" "$file" ;;
        esac
        rm -f "$part"
    done <<EOF
$sources
EOF
    set -- --sources "$SOURCES" --source-dir "$work/extra-sources"
fi

prefixes=""
for url in $PBF_URLS; do
    name=$(basename "$url" .osm.pbf)
    echo "download $url"
    curl -fSL --retry 3 -o "$work/pbf/$name.osm.pbf.part" "$url"
    mv "$work/pbf/$name.osm.pbf.part" "$work/pbf/$name.osm.pbf"
    prep.sh "$work/pbf/$name.osm.pbf" "$work/prep"
    rm "$work/pbf/$name.osm.pbf"
    prefixes="$prefixes $work/prep/$name"
done

# shellcheck disable=SC2086 # prefixes is a word list on purpose
waypost-builder --out "$out" --langs "$langs" "$@" $prefixes
printf '%s\n' "$settings" > "$out.settings"
rm -rf "$work/prep" "$work/extra-sources"
echo "wrote $out"
if [ -n "${WAYPOST_STORAGE:-}" ]; then
    version=$(waypost-builder --publish "$out" --settings-id "$settings_id")
    echo "published version $version"
fi
