# Architecture

## Context

```mermaid
flowchart LR
    geofabrik["Geofabrik<br/>OSM country extracts"]
    storage[("S3-compatible storage<br/>optional")]
    clients["Client services<br/>(any language)"]
    subgraph waypost["waypost (docker compose)"]
        builder["index<br/>builder image, runs once"]
        store[("index volume<br/>waypost.wpi")]
        server["server<br/>server image"]
    end
    builder -- "downloads .osm.pbf (HTTPS)" --> geofabrik
    builder -- "writes versioned index" --> store
    server -- "loads index at start" --> store
    builder -. "publishes a version" .-> storage
    storage -. "server downloads at start" .-> store
    clients -- "reverse / snap (HTTP)" --> server
```

| Part | Runs as | Does |
|---|---|---|
| waypost-builder | `index` service, builder image | Downloads extracts, prepares them with osmium-tool, writes one index file |
| Index volume | Docker volume `index` | Holds `waypost.wpi` and the settings it was built from |
| waypost-server | `server` service, server image | Memory-maps the index and answers HTTP lookups |
| waypost-core | Rust library | Index format, geometry and lookups, shared by builder and server |
| waypost-store | Rust library | Index versions in S3-compatible storage: publish, find the wanted version, checked download, clean-up. Used by builder and server |
| S3-compatible storage | Optional, outside waypost | Holds the versions `<prefix>/v<format>/<version>.wpi` and `.json` |

## Index build

```mermaid
sequenceDiagram
    participant J as build-index.sh
    participant G as Geofabrik
    participant O as osmium-tool
    participant B as waypost-builder
    participant S as Index volume
    J->>G: GET country-latest.osm.pbf
    J->>O: tags-filter + add-locations-to-ways
    O-->>J: streets.pbf (ways carry coordinates)
    J->>O: tags-filter + export polygons
    O-->>J: areas.geojsonseq (assembled multipolygons)
    J->>B: build --langs en,de,fr,it prefixes...
    B-->>J: index.wpi (written to .tmp, then renamed)
    J->>S: rename .tmp to waypost.wpi
```

- osmium-tool assembles multipolygons and attaches node locations. The Rust builder never holds a planet-size node table.
- Several countries go into one index: pass several prefixes to the builder.
- Switzerland (2026-11-08): about 1 minute of osmium prep, 10 seconds of build, a 369 MB index.

## Index in S3 storage

Optional (`WAYPOST_STORAGE`). The prepare run builds as above, then `waypost-builder --publish` uploads the index as a new version; the server downloads it at start. Settings, rights and rollout: [operations](operations.md#index-in-s3-storage).

```mermaid
sequenceDiagram
    participant P as build-index.sh
    participant O as Storage
    participant S as Server (start)
    P->>O: latest version of my format?
    O-->>P: version, settings_id
    Note over P: same settings_id and no REBUILD=1: say so, stop
    P->>P: build (skipped when the local file is current)
    P->>O: upload index file in parts, then info file
    P->>O: remove versions beyond the number to keep
    S->>O: list v<format>/, read the info file
    O-->>S: version, size, SHA-256
    Note over S: file on disk with this size: no download
    S->>O: download in ranges of 8 MiB, check SHA-256
    S->>S: rename, load, ready, remove other downloads
```

- A version exists only when its info file exists. The info file is written after the index file, so an upload that is cut off is never seen. Nothing is overwritten, and there is no "latest" marker: the newest name is the latest.
- The index format stays the same (4). The checksum is in the info file, not in the index. A server reads only versions of its own format, so a newer waypost can publish its format next to the old one.
- `waypost-store` has blocking calls and its own small tokio runtime; `object_store` talks to the storage. The server uses it only to list, read info files and download.
- A damaged latest version stops the start. Storage that gives no answer falls back to the newest download on the disk, with a warning. An empty disk then stops the start.

## Lookup

![One reverse lookup](images/lookup.svg)

One lookup reads a few grid cells. No locks: the index is immutable and shared by all threads.

| Step | Grid | Finds |
|---|---|---|
| Admin areas | Admin grid (0.05°) | Country, state, district, locality, suburb, postcode |
| Street | Street grid (0.005°) | Nearest named road within the radius |
| Houses | Street grid | Nearest address point or interpolated number |
| Settlement | Admin grid | Nearest `place=*` node when no area names the locality |
| Other sources | Admin grid | Optional: a village name or a postcode that OSM does not have. See [below](#sources-besides-osm) |

Street rule (`street=hybrid`, default): the nearest road names the street, unless a house is closer than every road (a vehicle parked in a yard). Then that house's street and number win. `street=road` always uses the road and takes a house number only from a house on that road.

### Exact admin areas

![Exact admin-area test](images/admin-cell.svg)

Per admin cell the index stores, for each area that touches it, whether the cell centre is inside and which border edges touch the cell. A lookup counts how often the segment from the centre to the query point crosses those edges. An odd count flips the centre's answer. The segment stays inside the cell, so every edge it can cross is in the list.

- Borders are never simplified. Holes and enclaves stay correct.
- All predicates use integer arithmetic on fixed-point coordinates, so the builder and the server always agree.
- A fuzz test checks the cell method against a full polygon test on random polygons.

### Sources besides OSM

A settings file can add sources that fill gaps: villages without a name, or missing postcodes. OSM values are never replaced. [sources.md](sources.md) has the settings and the exact rules.

- The builder has one reader per format (`geojson`, `geonames`, `geonames-postal`). Each writes the same places and areas as OSM data, so the lookup does not know formats.
- A source of places is asked in the cases of its `use_when`: OSM has no locality, only a far city, or only the name of a boundary with no town centre near.
- `distance_to` in the answer says whether `distance_m` was measured to the locality or to the suburb, because a source can fill either.
- `dataset` in a place or an area is the number of its source: 0 is OSM, 1 is the first entry of `extra` in the metadata. The rule of each source is stored there too.
- Outlines of these sources are simplified to 15 m. Admin borders are not.

### Distances

Coordinates are `i32` in units of 1e-7 degrees. Distances are metres in a local metric frame centred on the query point; the error stays under 0.5% within 5 km. One distance function serves the whole codebase.

## Index file

```text
[0..8)    magic "WAYPOST\0"
[8..12)   format version (u32)
[12..16)  reserved
[16..24)  metadata offset (u64)
[24..32)  metadata length (u64)
[32..)    sections, each 8-byte aligned
[meta)    JSON: build settings, sources and their rules, data date, section table
```

| Section | Records |
|---|---|
| `strings`, `names`, `name_alts` | Deduplicated UTF-8 strings and translated names |
| `nodes`, `ways`, `pieces` | Road geometry; a piece is at most 16 segments of one way |
| `addrs`, `interps`, `places` | Address points, interpolation ways, settlement and postcode points |
| `areas`, `area_points`, `area_edges`, `area_cells` | Admin, place and postcode polygons and their per-cell edges |
| `*_grid`, `*_ids` | Sorted cell tables pointing at record ids |

- Record layouts live in `crates/waypost-core/src/model.rs` and are the file format. A layout change needs a new `FORMAT_VERSION`.
- Format 4 (current) added the source (`dataset`) of places and areas, and the rules of the sources. Format 3 added the one-way field to ways. Format 2 added the OSM id and type of every address, interpolation, place and area. The server refuses an older format: rebuild the index.
- `tools/wpi.py` reads formats 1 to 4. The accuracy gate reads the base branch's index with the pull request's tools.
- The server takes every build setting (cell sizes, languages) from the metadata. It validates all offsets at load, so a damaged file fails at start, never during a request.
- The builder writes `<file>.tmp` and renames it. A crash never leaves a partial index under the final name.
