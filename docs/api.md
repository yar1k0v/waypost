# API reference

HTTP/JSON on port 8080. Examples come from a Switzerland index (OSM data of 2026-11-08).

⚠ No authentication. Keep the port on a private network, or put an authenticating proxy in front.

## GET /v1/reverse

| Parameter | Required | Default | Meaning |
|---|---|---|---|
| `lat`, `lon` | yes | | WGS84 degrees, lat in [-90, 90], lon in [-180, 180] |
| `radius` | no | 100 | Search radius for houses and streets, metres, max 1000 |
| `lang` | no | | Language code from `/v1/info`, else `name`. A comma-separated list is tried in order and the first code the index knows wins |
| `street` | no | `hybrid` | `hybrid` or `road`, see [architecture](architecture.md#lookup) |
| `house` | no | `exact` | `exact` or `nearest`. A house is on the road when its `addr:street` equals the road name in a stored language. `nearest` also ignores letter case and spaces (`Улица Абая` is on `улица Абая`) and adds `house_distance_m` |
| `admin_only` | no | false | Return admin areas only |
| `landmark` | no | | Adds the nearest landmark. `all`, or classes from `/v1/info` such as `fuel,hospital`. See [Landmarks](#landmarks) |

```sh
curl 'http://127.0.0.1:8088/v1/reverse?lat=46.2044&lon=6.1432&lang=fr'
```

```json
{"match":"address","distance_m":0.8,
 "address":{"house_number":"2","street":"Place de Bel-Air","road_class":"residential","suburb":"Cité",
            "locality":"Genève","state":"Genève","postcode":"1204","country":"Suisse","country_code":"CH"},
 "display":"Place de Bel-Air 2, Cité, Genève, 1204, Suisse",
 "source":{"osm_type":"node","osm_id":1083432136,"data_date":"2026-11-08T21:21:00Z"}}
```

| Field | Meaning |
|---|---|
| `match` | `address`, `interpolated`, `street`, `place` (settlement only), `admin` (areas only), `none` |
| `distance_m` | Metres to the matched road, house or settlement. 0 when an area that contains the point decided the match. Absent for `none` |
| `distance_to` | Only for `match` `place`: `locality` or `suburb`, the address field that `distance_m` was measured to |
| `house_distance_m` | Metres to the house that gave `house_number`. Only with `house=nearest`; absent when no house matched |
| `address.*` | `house_number`, `street`, `road_class`, `suburb`, `locality`, `district`, `state`, `postcode`, `country`, `country_code`; absent fields are omitted |
| `display` | One-line address |
| `source` | `osm_type` (`node`, `way`, `relation`) and `osm_id` of the object that decided `match`, plus `data_date` of the index's OSM data. `osm_*` absent for `none` |
| `source.dataset`, `source.dataset_id` | Set instead of `osm_*` when another source than OSM decided the match: the name of the source in the [region file](region.md#other-sources), and the record's code there (absent when it has none) |
| `landmark` | Only with the parameter `landmark`, and only when one is in reach, see below |

### Landmarks

An index has landmarks when its [region file](region.md#landmarks) has rules for them. `/v1/info` lists the classes. An invented example with `landmark=all`:

```json
"landmark":{"name":"Acme petrol pump","class":"fuel","distance_m":104.2,"dataset":"osm"}
```

| Field | Meaning |
|---|---|
| `name`, `class` | Name of the landmark, and its class from the region file. The name is in the first of the `languages` of the region file, whatever `lang` asks for |
| `distance_m` | Metres from the point to the centre of the landmark |
| `dataset` | `osm`, or the name of the other source |

- The nearest landmark of the requested classes wins. Each class has its own largest distance, which the region file sets.
- A landmark whose name says only its class, such as "Hospital", counts only in the village of the point.
- No `landmark` when nothing is in reach, for `match` `none`, and with `admin_only`. No other field changes, `display` included.
- Without the parameter there is no search and no field.
- An empty value or an unknown class is an error 400 that names the classes of the index. `landmark=all` is always valid, also on an index without landmarks.

## POST /v1/reverse/batch

```json
{"points":[{"lat":46.2044,"lon":6.1432,"id":"veh-1"},{"lat":46.9466,"lon":7.4441}],
 "radius":75, "lang":"de", "street":"hybrid", "house":"exact", "admin_only":false, "landmark":"all"}
```

- At most 10,000 points; body at most 2 MB.
- `results` keeps input order. Each item echoes `id` when given.
- `landmark` is one text for the whole batch, in the form of the parameter above.
- A point may carry its own `radius` (metres, max 1000), which overrides the batch `radius`.
- A point with bad coordinates or a bad per-point `radius` gets `"error"` in its slot; the others still answer.

## GET /v1/snap

| Parameter | Required | Default | Meaning |
|---|---|---|---|
| `lat`, `lon` | yes | | WGS84 degrees |
| `radius` | no | 100 | Metres, max 1000 |
| `lang` | no | | Road name language; same comma-separated fallback as `/v1/reverse` |
| `roads` | no | `vehicle` | `vehicle` skips pedestrian ways; `all` keeps them |
| `bearing` | no | | Vehicle heading, degrees clockwise from north, [0, 360). Only road segments running that way count |
| `bearing_tol` | no | 45 | Largest accepted difference to a segment's direction, degrees, (0, 180] |

```sh
curl 'http://127.0.0.1:8088/v1/snap?lat=46.94797&lon=7.44742'
```

```json
{"lat":46.9479724,"lon":7.4474183,"distance_m":0.3,"bearing_deg":64,
 "road":{"name":"Marktgasse","class":"residential","maxspeed_kmh":30,"osm_way_id":691907770},
 "source":{"osm_type":"way","osm_id":691907770,"data_date":"2026-11-08T21:21:00Z"}}
```

With `bearing=0` the same point snaps to Theaterplatz, 4.2 m away, `bearing_deg` 5.

| Field | Meaning |
|---|---|
| `bearing_deg` | Road direction at the snapped point. With `bearing`: the direction of travel. Without: the way's own direction |

- A road matches in both directions unless it is one-way. With `bearing`, a one-way road only matches its legal direction, so a heading against the flow is skipped. Without `bearing`, one-way roads do not restrict snapping.
- 404 `{"error":"no road within radius"}` when no road is that close, or none runs within `bearing_tol` of `bearing`.

## POST /v1/snap/batch

Same body as the reverse batch, with `roads` and `bearing_tol` instead of `street` and `admin_only`. Each point may carry its own `bearing` and `radius`. A point with no road, a bad `bearing` or a bad `radius` gets `"error"`.

## Legacy-compatible routes

For clients written against the older geocoder contract. They answer in that contract's shape.

| Route | Parameters | Response |
|---|---|---|
| `GET /reverse` | `lat`, `lon`, `distance` (metres), `key` (ignored), plus `lang`, `street`, `house` (no `house_distance_m` in the response) | `{"display_name", "address":{house_number, road, suburb, city, state, county, postcode, country, country_code}}` |
| `GET /snap` | `lat`, `lon`, `distance` | `{"lat","lon","distance"}`, 404 when no road is near |

- Nothing near (including 0,0): `/reverse` answers 200 `{"address":{}}`.
- Field mapping: `road` = `street`, `city` = `locality`, `county` = `district`.

## Service endpoints

| Endpoint | Answer |
|---|---|
| `GET /v1/info` | Index metadata: builder version, build time, OSM extracts, data date, settings. `extra` lists the [other sources](region.md#other-sources) with their rules and `attribution`. `landmarks`, only in an index that has them, lists the `classes` with `max_distance_m` and the other `sources` of landmarks with `attribution`. `index_version` is the stored version the server serves, for example `20261221T114659Z-8c1d2e3f`; it is left out when the index is a local file (see [operations](operations.md#index-in-s3-storage)) |
| `GET /healthz` | 200 `ok` while the process runs |
| `GET /readyz` | 200 after the index is loaded and warmed, else 503. Also 503 while the server shuts down |
| `GET /metrics` | Prometheus text: request counters, `waypost_reverse_seconds` and `waypost_snap_seconds` histograms, `waypost_ready` |

## Errors

| Status | When |
|---|---|
| 400 | Missing, unparsable or out-of-range `lat`/`lon`, bad `radius` or `admin_only`, unknown `lang`, `street` or `roads`, empty or unknown `landmark`, batch over 10,000 points, bad JSON |
| 404 | `/v1/snap` and `/snap`: no road within the radius |
| 503 | Index still loading |

Error body: `{"error":"<reason>"}`.
