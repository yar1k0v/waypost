#!/bin/sh
# Prepares one OSM extract for waypost-builder with osmium-tool.
# Usage: prep.sh <input.osm.pbf> <out-dir> <tag>...
# Writes <out-dir>/<name>.streets.pbf (ways carry node locations),
#        <out-dir>/<name>.areas.geojsonseq (assembled boundary and place polygons),
#        <out-dir>/<name>.landmarks.geojsonseq (points and polygons with one of
#          the tags and a name or a brand),
#        <out-dir>/<name>.date (OSM data timestamp, may be empty).
# A tag is key, or key=value,value. waypost-builder has the list (landmarks.rs).
# OSMIUM overrides the osmium command, for example a docker wrapper.
set -eu
in=$1
out=$2
shift 2
osmium=${OSMIUM:-osmium}
name=$(basename "$in" .osm.pbf)
mkdir -p "$out"

$osmium tags-filter "$in" \
  nw/addr:housenumber w/addr:interpolation w/highway n/place \
  -o "$out/$name.streets-raw.pbf" --overwrite
$osmium add-locations-to-ways "$out/$name.streets-raw.pbf" \
  -o "$out/$name.streets.pbf.tmp" -f pbf --overwrite
mv "$out/$name.streets.pbf.tmp" "$out/$name.streets.pbf"
rm "$out/$name.streets-raw.pbf"

$osmium tags-filter "$in" \
  wr/boundary=administrative,postal_code wr/place \
  -o "$out/$name.areas-raw.pbf" --overwrite
$osmium export "$out/$name.areas-raw.pbf" \
  --geometry-types=polygon -f geojsonseq --attributes=type,id \
  -o "$out/$name.areas.geojsonseq.tmp" --overwrite
mv "$out/$name.areas.geojsonseq.tmp" "$out/$name.areas.geojsonseq"
rm "$out/$name.areas-raw.pbf"

for tag in "$@"; do
  shift
  set -- "$@" "nwr/$tag"
done
$osmium tags-filter "$in" \
  nwr/name 'nwr/name:*' nwr/brand \
  -o "$out/$name.named-raw.pbf" --overwrite
$osmium tags-filter "$out/$name.named-raw.pbf" "$@" \
  -o "$out/$name.landmarks-raw.pbf" --overwrite
rm "$out/$name.named-raw.pbf"
$osmium export "$out/$name.landmarks-raw.pbf" \
  --geometry-types=point,polygon -f geojsonseq --attributes=type,id \
  -o "$out/$name.landmarks.geojsonseq.tmp" --overwrite
mv "$out/$name.landmarks.geojsonseq.tmp" "$out/$name.landmarks.geojsonseq"
rm "$out/$name.landmarks-raw.pbf"

$osmium fileinfo -g header.option.osmosis_replication_timestamp "$in" > "$out/$name.date" || true
