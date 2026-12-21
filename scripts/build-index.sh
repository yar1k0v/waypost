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
#
# The build is skipped when INDEX_OUT exists and was built from the same
# URLs, WAYPOST_LANGS, SOURCES file and waypost-builder binary (recorded in
# INDEX_OUT.settings). A new builder image always rebuilds, so an index
# format change never leaves the server with an index it cannot read.
# Exit code: 0 on success or skip, non-zero on any failure. On failure
# INDEX_OUT is left as it was.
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
if [ -f "$out" ] && [ "${REBUILD:-0}" != 1 ] \
    && [ "$(cat "$out.settings" 2>/dev/null)" = "$settings" ]; then
    echo "index is up to date: $out (set REBUILD=1 to rebuild)"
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
