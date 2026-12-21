# Your region

waypost needs one file from you, the **region file**: which OSM extracts, which languages, and optionally other sources that fill gaps in OSM and rules for landmarks. From it waypost makes two things:

| Step | Reads | Writes |
|---|---|---|
| `prepare` | The region file, the web, your own files | The **region database**: the records of every source, as plain files on your disk |
| `build` | The region file and the region database, no network | The index that the server reads |

All rules work in `build`. So a changed rule needs no download.

## Quick start

1. Copy the example: `cp region/example.toml region/region.toml`
2. Set the address of your extract from [download.geofabrik.de](https://download.geofabrik.de/). For several countries, add one `[[osm]]` each.
3. Run `docker compose up -d`.

After a change in the file: `docker compose up -d --force-recreate`. Git ignores your files in `region/`.

## Region file

```toml
languages = ["en", "de"]

[[osm]]
url = "https://download.geofabrik.de/<continent>/<country>-latest.osm.pbf"

[[source]]
name = "geonames"
format = "geonames"
country = "<CC>"
url = "https://download.geonames.org/export/dump/<CC>.zip"
attribution = "GeoNames (https://www.geonames.org), CC BY 4.0"

[[source]]
name = "my-places"
format = "geojson"
file = "my-places.geojsonl"
use_when = ["no_place", "far_from_city"]

[source.fields]
name = ["title"]
id = "code"
```

An unknown key or a wrong value stops the run before any download, and the message names the entry. A mistake in the TOML text gives the line number.

| Key | Required | Default | Meaning |
|---|---|---|---|
| `languages` | no | `["en"]` | Languages stored besides the default name. Write it above the first `[[osm]]` |

### OSM extracts

Each `[[osm]]` is one extract. At least one is needed. Points near a border get the right country when both countries are in the file.

| Key | Required | Default | Meaning |
|---|---|---|---|
| `url` or `file` | yes, one of them | | The `.osm.pbf` file: a web address, or a path on your disk |
| `name` | no | file name without `.osm.pbf` | Shown in logs, the region database and `/v1/info`. Set it when the file name itself is a secret, or when two files have the same name |

### Other sources

OSM is always the first source, and its names are never replaced. It can have gaps: villages without a name, or addresses without a postcode. Each `[[source]]` is one source that fills them. The order in the file is the priority.

| Key | Required | Default | Meaning |
|---|---|---|---|
| `name` | yes | | `a-z`, `0-9`, `_` and `-`. Answers show it as `source.dataset`. Not `osm`, and not the name of another entry |
| `format` | yes | | `geojson`, `geonames` or `geonames-postal`, see [Formats](#formats) |
| `url` or `file` | yes, one of them | | A web address, or a path on your disk. Plain file, `.gz`, `.zip` or `.7z`. An archive must hold one data file; a `readme.txt` beside it is ignored |
| `fills` | no | from the format | `place` or `postcode`. GeoJSON can fill either, the default is `place`. `landmark` has other keys, see [Landmarks](#landmarks) |
| `country` | no | any | ISO 3166-1 alpha-2 code in capitals, such as `DE`. The source is not asked for a point that OSM puts in another country. When OSM does not know the country, it is asked. See the note on territories below |
| `use_when` | no | `["no_place"]` | For places: one or more of `no_place`, `far_from_city` and `inside_boundary`, see [When a source is used](#when-a-source-is-used) |
| `max_distance_km` | no | 2 | A point of the source counts up to this distance. Over 0, at most 50. Outlines ignore it |
| `skip_names` | no | | Regular expressions. A record whose cleaned name matches one is left out. Upper and lower case are the same |
| `attribution` | no | | Credit that the licence asks for. `/v1/info` and the region database show it |
| `[source.fields]` | GeoJSON only | | The properties to read, see below. Write it after the other keys of the source |

| Key in `[source.fields]` | Required | Meaning |
|---|---|---|
| `name` | yes | List of properties. The first one with a usable name counts |
| `id` | no | Property with a whole number, for places only. Answers show it as `source.dataset_id` |
| `town` | no | For places only. `{ field = "code", from = 800000 }`: outlines whose number in `field` is at least `from` are towns |
| `replace.<property>` | no | Characters to replace in that name property, for example `"_" = " "` |

⚠ OSM takes the country only from boundaries of admin level 2. A territory inside the boundary of its state has the state's code: with `country = "RE"` a source is never asked where the answers for Réunion have `country_code` `FR`. Look at `country_code` in an answer first, or leave `country` out.

⚠ Use single quotes for patterns with a backslash: `'\bforest'`.

The run fails when no record has a number in the `id` or `town` property: the name is most likely misspelt.

### Landmarks

A landmark is a named object near the point, such as a fuel station or a hospital. An answer can name the nearest one beside the address, when the request [asks for it](api.md#landmarks). `[landmarks]` switches this on and holds all the rules. Without it nothing changes.

```toml
[landmarks]
skip_names = ['^dr\b']
rename = [{ find = '^acme( fuel)?$', to = 'Acme petrol pump' }]

[[landmarks.class]]
name = "hospital"
osm = ["amenity=hospital"]
when_name = '\b(district|general)\b'
max_distance_km = 1

[[landmarks.class]]
name = "hospital"
osm = ["amenity=hospital", "amenity=clinic"]
max_distance_km = 0.5
generic = '^(hospital|clinic)$'
add_word = { word = "hospital", unless = 'hospital|clinic' }

[[landmarks.class]]
name = "fuel"
osm = ["amenity=fuel"]
osm_name = ["brand", "name"]
max_distance_km = 0.5

[[source]]
name = "facilities"
format = "geojson"
fills = "landmark"
file = "facilities.geojsonl"
fields = { name = ["title"] }
classes = [{ class = "hospital", match = 'hospital|clinic' }, { class = "fuel", match = 'fuel' }]
```

| Key in `[landmarks]` | Required | Meaning |
|---|---|---|
| `rename` | no | List of `{ find, to }`, used in this order. `find` is a regular expression |
| `skip_names` | no | Regular expressions. An object whose name matches one is left out |
| `[[landmarks.class]]` | yes, 1 to 64 | The classes, see below. The first entry that fits an object counts |

| Key in `[[landmarks.class]]` | Required | Default | Meaning |
|---|---|---|---|
| `name` | yes | | Requests and answers use it. Not `all`, and without a comma. A name can come again with other rules, as `hospital` above |
| `max_distance_km` | yes | | A landmark counts up to this distance. Over 0, at most 1 |
| `osm` | no | | OSM tags as `key=value`. One of them is enough. Without it the class is for other sources only |
| `osm_name` | no | `["name"]` | OSM tags with the name: `name`, `name:<language>` or `brand`. The first one with a usable name counts. For each, the first of the `languages` is asked first (`name:en`, then `name`). Answers have only this name, whatever `lang` asks for |
| `when_name` | no | | Regular expression that the name must match |
| `generic` | no | | Regular expression for names that say only the class. Such a landmark counts only for points in its own village |
| `add_word` | no | | `{ word, unless }`: puts `word` after a name that does not match `unless`. "Kandru" becomes "Kandru hospital" |

A name goes through these steps: cleaning (as for places, and names in small letters get capitals), `rename`, `skip_names`, the class, `add_word`. In all patterns upper and lower case are the same. Cleaning also turns `XYZ` into `Xyz`: `rename` can turn it back.

A `[[source]]` with `fills = "landmark"` adds landmarks that OSM does not have:

| Key | Required | Meaning |
|---|---|---|
| `name`, `url` or `file`, `attribution` | as for [other sources](#other-sources) | The same meaning |
| `format` | yes | `geojson`, and only its points are used |
| `fields.name` | yes | List of properties. The first one with a usable name counts |
| `classes` | yes | List of `{ class, match }`. The first `match` that fits the name gives the class. A name that fits none is left out |

- A record of such a source goes when OSM or an earlier source has the same class within 300 m, or the same class and name within 2 km.
- An outline in OSM counts with its centre.
- The region database holds the OSM objects that have a `name` or a `brand` and one of these tags. A class with another tag is an error.

| Tag | Values |
|---|---|
| `aeroway`, `amenity`, `building`, `craft`, `emergency`, `healthcare`, `historic`, `industrial`, `leisure`, `man_made`, `military`, `office`, `public_transport`, `shop`, `tourism` | all |
| `barrier` | `border_control`, `toll_booth` |
| `highway` | `bus_stop`, `rest_area`, `services`, `toll_gantry` |
| `landuse` | `commercial`, `industrial`, `military`, `port`, `quarry`, `religious`, `retail` |
| `natural` | `peak` |
| `railway` | `halt`, `station`, `subway_entrance`, `tram_stop` |

### Your own files

- A relative `file` starts at the folder of the region file. With docker compose, put the data beside it in `region/`.
- waypost reads a file again when its content changed. The date of the file does not matter.
- The user in the image has uid 10001 and must be able to read the files.

### Addresses with a password or a token

Only the host of an address is printed or stored, so a token in it stays out of logs, the region database, the index and the answers. It is still in your region file: keep that file private.

## Formats

| Format | Input | Fills |
|---|---|---|
| `geojson` | One GeoJSON feature per line, not a `FeatureCollection`. `Polygon` and `MultiPolygon` are outlines, `Point` is a point | places or postcodes |
| `geonames` | A country file from [export/dump](https://download.geonames.org/export/dump/). Only settlements (class `P`) are used, without abandoned ones and parts of a town | places |
| `geonames-postal` | A country file from [export/zip](https://download.geonames.org/export/zip/). Not every country has one | postcodes |

- Place names are cleaned: notes such as `(Part)` at the end go, and names in capitals become normal case.
- Postcodes are kept as written, only spaces are cleaned. Leave out values such as `NULL` or `0` with `skip_names = ['^(null|n/a|0)$']`.
- A number such as `1000.0` counts as `1000`. A number that is not whole is not used.
- Outlines are simplified to 15 m.
- A source has one name per record. The `lang` parameter does not translate it. GeoNames names are mostly in Latin letters.

Another format, such as a shapefile or a GeoPackage, becomes GeoJSON lines with GDAL: `ogr2ogr -f GeoJSONSeq -t_srs EPSG:4326 my-places.geojsonl places.gpkg`.

## When a source is used

| Case | OSM gives | The source fills |
|---|---|---|
| `no_place` | No locality | `locality` |
| `far_from_city` | Only a city whose centre point is more than 5 km away, and no suburb | `suburb` |
| `inside_boundary` | The locality only from a boundary around the point, no city or town point within 5 km, and no suburb | `suburb` |
| Postcode source | No postcode, and `match` is not `none` | `postcode` |

1. The sources are asked in file order. A source without the case, or of another country, is skipped.
2. In one source, the smallest outline around the point wins, else the nearest point within `max_distance_km`.
3. The first source with an answer decides.

⚠ The file order beats the distance: a far point of the first source wins over a near point of the second. With several countries in one index, set `country` on every source. Else a postcode of one country can land on a point of the next one near the border. In places where OSM does not know the country, the order still decides.

`far_from_city` works where OSM knows the city as a point. `inside_boundary` works where an OSM boundary gives the name, which can be as broad as a whole district. In the middle of a town the name of the boundary is enough. The boundary of a village (`place=village` or `hamlet`) is exact enough: no source is asked there.

In the cases `far_from_city` and `inside_boundary`, an outline of a town and a name equal to the locality are ignored. When a village with the locality's own name is nearer than the one found, in OSM or in a source, `suburb` stays empty: the point is in that village. In all three cases an OSM village in reach wins over a point of a source.

⚠ `inside_boundary` suits a source with outlines, or a country where municipalities are large. Leave it out for a source of points where the boundary is mostly a rural district.

A source that names the settlement can change `match` from `admin` or `none` to `place`. A postcode source changes only `postcode`.

⚠ A postcode from points is the nearest one, not the one whose area holds the point. Near a border between two postcodes it can be wrong. On 2,000 Swiss points with a postcode in OSM, the nearest GeoNames postcode was the same for 81%.

The rules are stored in the index, so the builder and the server always agree.

## What a run downloads

| Your change | What the next run does |
|---|---|
| Order, `use_when`, `country`, distance, `skip_names`, `fields`, languages, any rule for landmarks, credit or name of a source | Downloads nothing, builds a new index |
| New entry, other `url` or other `format` | Downloads this source |
| Own file with other content | Reads this file again |
| Entry removed | Removes it from the region database and the index |
| File of the region database missing or cut off | Downloads this source again |
| No change | Nothing: the index is up to date |
| New waypost version | Builds a new index. Downloads everything again only when the format of the region database changed; the log says so |

**Newer data:** run once with `REBUILD=1`. waypost asks each web server whether its file is newer, and downloads only those. When a server does not say how old its file is, the file is downloaded again each time.

```sh
docker compose run --rm -e REBUILD=1 index
docker compose restart server
```

When `prepare` fails, nothing changes: the region database and the index stay as they were. This covers a wrong address, a damaged file, and a source without one usable record. When `build` fails, the index stays as it was, but the region database already holds the new data. A second run on the same database ends at once with an error.

## Region database

A folder of plain files, format 2. waypost 0.4.0 made format 1, without the landmark files: the first run of a newer version downloads everything again. With docker compose it is in the volume `work`; the setting `WAYPOST_REGION_DB` moves it.

```text
manifest.json
<name>.<UTC time>/        one folder per source
    *.streets.pbf             OSM extract: roads, houses and place points, all tags
    *.areas.geojsonseq        OSM extract: boundaries and place outlines
    *.landmarks.geojsonseq    OSM extract: named objects for landmarks, all tags
    places.geojsonl           other source: one GeoJSON feature per line, WGS 84
```

- `places.geojsonl` holds all records with all properties as the source wrote them, also codes, parent names and other names that waypost does not use.
- GeoNames records have the column names of the GeoNames readme as properties, for example `admin1 code`.
- Only the folders that `manifest.json` names count. Each run replaces the manifest in one step, after every source is read.
- Use a local disk or a block volume. Some network drives have no file locks, and the lock keeps two runs apart.

| Key per source in `manifest.json` | Meaning |
|---|---|
| `name`, `kind`, `folder` | Name in the region file, `osm` or the format, folder of the files |
| `origin` | Host of the address, or path of your own file |
| `address_sha256`, `content_sha256` | How waypost knows the source again. The second is for own files |
| `etag`, `last_modified` | What the web server said about the version |
| `data_date`, `prepared_at` | Date of the data when known, and time of the run |
| `records`, `bytes` | Number of records, also those that the rules leave out, and size on the disk. An OSM extract is counted without its landmarks |
| `attribution` | Credit |

### Look inside

```sh
docker compose run --rm index show
```

This prints name, records, date, size, origin and credit of every source. `places.geojsonl` opens with common tools:

```sh
head -n 1 places.geojsonl | jq .properties
ogrinfo -so -al GeoJSONSeq:places.geojsonl    # GDAL; QGIS opens the file too
```

## Licences

⚠ **Check the licence of each source before you share a region database or an index that holds it.** waypost does not check it. It keeps only the credit that you write into `attribution`. OSM data is under the [Open Database License](https://opendatacommons.org/licenses/odbl/).

## Move from the settings of 0.3.1

`PBF_URLS` and `WAYPOST_LANGS` still work, and so does `SOURCES` with a file of your own. Landmarks need a region file. They keep no region database: every build downloads everything, as before.

⚠ **You must act when `SOURCES` is `/etc/waypost/sources/india.toml` or `/etc/waypost/sources/kazakhstan.toml`.** These files were in the image of 0.3.1 and are gone, so the run stops with an error. Copy the file from [`sources/` of the tag `v0.3.1`](https://github.com/yar1k0v/waypost/tree/v0.3.1/sources), mount it, and point `SOURCES` at your copy, or move its entries into a region file.

To move:

| Before | In the region file |
|---|---|
| `PBF_URLS=<address> <address>` | One `[[osm]]` with `url = "<address>"` for each |
| `WAYPOST_LANGS=en,de` | `languages = ["en", "de"]` at the top |
| `SOURCES=<file>` | The `[[source]]` entries of that file, unchanged, below the `[[osm]]` entries |

1. Write the region file and set `WAYPOST_REGION` to its path.
2. Remove the three old settings. Both at the same time are an error that names what to remove.
3. Put `WORK_DIR` (`/work` in the image) on a volume, so the region database stays between runs. `compose.yaml` does this.

The images hold no settings of any country, and `compose.yaml` mounts `region/` instead of `sources/`. To keep `SOURCES` with this `compose.yaml`, put your file, or your copy of a file from 0.3.1, into `region/` and set `SOURCES=/etc/waypost/region/<file>`.

The command line of `waypost-builder` also changed: it has [commands](operations.md) instead of the flags `--out` with prefixes, `--langs`, `--sources`, `--source-dir`, `--print-sources`, `--publish` and `--print-published`.

To go back, set the old settings again and remove `WAYPOST_REGION`.

## Example of the effect

| Country | Points | Without the sources | With them |
|---|---|---|---|
| India, village outlines and habitation points | 1,200 on main roads | 144 without a village-level name | 11 |
| Kazakhstan, GeoNames | 10,000 on roads | 3,236 without a locality | 2,943. Also 191 more suburbs |
| Switzerland, GeoNames postcodes within 5 km | 10,000 | 2,193 without a postcode | 31 |

`inside_boundary` in India: of 10,000 points on roads, 180 had only the broad name of a boundary, now 94. 103 points got a village in all, 17 of them on a named road or at a house.

No field that OSM had filled changed in any of these runs (2026-12-21).
