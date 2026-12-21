# Operations

## Run with docker compose

What goes into the index stands in the region file: [region.md](region.md). The other settings live in `waypost.env`:

| Setting | Default | Meaning |
|---|---|---|
| `WAYPOST_REGION` | `/etc/waypost/region/region.toml` | The region file. Compose mounts the folder `region/` there. The image itself has no default |
| `WAYPOST_REGION_DB` | `$WORK_DIR/region` | Folder of the [region database](region.md#region-database). An existing folder with other content is refused |
| `REBUILD` | `0` | `1` asks for newer data, downloads what is newer, and rebuilds |
| `WORK_DIR` | `/work` | Folder for the region database. Compose has the volume `work` there |
| `INDEX_OUT` | `/index/waypost.wpi` | Index file to write |
| `WAYPOST_PORT` | `8088` | Host port. Set it in the shell or in `.env`, not in `waypost.env` |

The index rebuilds by itself when the region file, one of your own data files or the builder image changes. Only new or changed sources are downloaded.

The settings of 0.3.1 still work instead of `WAYPOST_REGION`, never together with it: `PBF_URLS` (extract addresses, space-separated), `WAYPOST_LANGS` (default `en`) and `SOURCES` (file with other sources). With them each build downloads everything, and the region database is removed after the build. [How to move](region.md#move-from-the-settings-of-031).

```sh
docker compose up -d                  # first run downloads and builds
docker compose logs -f index          # build progress
docker compose up -d --force-recreate # after a change in region/ or waypost.env
docker compose run --rm index show    # what the region database holds
```

- The `index` service runs once, then exits. The `server` service starts after it succeeds.
- When none of these changed, the build is skipped.
- A failed run leaves the old index in place, and the server does not start. The region database changes only when `prepare` succeeded. Check `docker compose logs index`.

## Build from source

Needs Rust 1.98+, osmium-tool, 7zip and curl. `waypost-builder` runs `fetch.sh` and `prep.sh`, so both must be in the `PATH`. On macOS without osmium-tool, run `docker compose build index` once and set `OSMIUM=scripts/osmium-docker.sh`; the region database must then be below `data/`, as here. On Windows, use the builder image.

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PWD/scripts:$PATH"
export WAYPOST_REGION=region/region.toml WAYPOST_REGION_DB=data/region-db
waypost-builder prepare
waypost-builder build --out data/region.wpi
waypost-server --index data/region.wpi --listen 127.0.0.1:8088
```

| Builder command | Does |
|---|---|
| `prepare [--refresh]` | Brings the region database to what the region file asks for. `--refresh` also asks for newer data |
| `build --out <index>` | Makes the index from the region file and the region database, without network. `--street-cell` (0.005) and `--admin-cell` (0.05) set the grid cells in degrees |
| `show` | Prints what the region database holds |
| `settings-id` | Checks the region file and prints a hash of all settings: the region file, the content of your own files and the program |
| `publish <index> --settings-id <id>`, `published` | See [Index in S3 storage](#index-in-s3-storage) |

Each command reads the settings above; `--region` and `--db` give the region file and the database folder as flags. In the builder image, `build-index.sh` is the entry point: without arguments it runs all steps, with arguments it passes them to `waypost-builder`.

| Server setting | Flag | Env | Default |
|---|---|---|---|
| Index file | `--index` | `WAYPOST_INDEX` | `/index/waypost.wpi` in the image |
| Listen address | `--listen` | `WAYPOST_LISTEN` | `0.0.0.0:8080` |
| Storage location | `--storage` | `WAYPOST_STORAGE` | empty: serve the local file, see [Index in S3 storage](#index-in-s3-storage) |
| Version to serve | `--index-version` | `WAYPOST_INDEX_VERSION` | empty: the latest |

Both images run as uid 10001. A bind-mounted index directory must be writable by that uid for the builder and readable for the server. The same uid must be able to write `/work` and to read the region file and your own data.

## Index in S3 storage

Optional. A prepare run builds the index and publishes it to S3-compatible storage; the server never builds, it downloads the latest index at start, checks it and serves it. Without `WAYPOST_STORAGE` nothing changes: the server reads the local file as described above.

Layout in the storage: `<prefix>/v<format>/<version>.wpi` (the index) and `<version>.json` (its size, SHA-256, settings hash, builder version and data date). `<format>` is the index format this waypost version reads (now 4). `<version>` is the UTC publish time plus the first 8 hex digits of the SHA-256, for example `20261221T114659Z-8c1d2e3f`; names sort by time. The info file is written last, so a version exists only when it is complete. Nothing is ever overwritten.

| Setting | Read by | Default | Meaning |
|---|---|---|---|
| `WAYPOST_STORAGE` | prepare run, server | empty: no storage | `s3://bucket/prefix`. Both parts are needed. An address with a user name, password, `?` or `#` stops the start; the error never repeats the address |
| `WAYPOST_INDEX_VERSION` | prepare run, server | empty: the latest | Server: serve this version. Prepare run: never remove it. Set it for both. A prepare run whose value is not stored prints a warning and removes nothing |
| `WAYPOST_KEEP_VERSIONS` | prepare run | `3` | Versions to keep per format, at least 1 |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION` | both | | Credentials and region. Keys are read from the environment only and are never logged |
| `AWS_ENDPOINT_URL` | both | Amazon S3 | Address of a storage that is not Amazon's. Path-style addresses are the default |
| `AWS_ALLOW_HTTP` | both | `false` | `true` allows an `http://` endpoint, for a local storage. An `http://` endpoint without it stops the start before any request, and the error names this setting |
| `AWS_SKIP_SIGNATURE` | both | `false` | `true` sends no credentials, for an open local storage |
| `AWS_ROLE_ARN`, `AWS_WEB_IDENTITY_TOKEN_FILE` | both | | Kubernetes web identity instead of keys |

An empty `WAYPOST_*` setting counts as not set. An empty `AWS_*` value does count as set: it reaches the library as an empty value, so leave a name out instead of giving it an empty value. An endpoint (`AWS_ENDPOINT_URL`, `AWS_ENDPOINT`, `AWS_ENDPOINT_URL_S3`) with a user name or password (an `@`) stops the start before any request, and the error does not repeat it. The other `AWS_*` names of the [library](https://docs.rs/object_store/latest/object_store/aws/struct.AmazonS3Builder.html#method.from_env) work too.

### Prepare run

The `index` service (builder image) publishes by itself when `WAYPOST_STORAGE` is set. `scripts/build-index.sh` then:

1. Asks the storage for its latest version before any download, so a wrong address or key fails before the long build. When that version was built from the same settings (region file, own files, builder image) and `REBUILD` is not `1`, it prints `storage is up to date: version <version> (set REBUILD=1 to rebuild)` and stops with exit 0. The question also looks up the index file of that version. When its info file does not parse, or its index file is missing or of another size, the run prints a warning with the version and the reason on stderr, counts the storage as having no usable version, and builds (or publishes the local file) as a new version, which then is the latest. A damage that keeps the size and changes the bytes (a wrong SHA-256) is not seen by this question: run with `REBUILD=1`.
2. Prepares the region database and builds as before. A local index that is up to date is not rebuilt, but it is published when the storage has no version for these settings.
3. Publishes as the last step and prints `published version <version>`. A failed build or upload ends with an error and the latest version stays as it was.
4. Removes versions of its own format beyond `WAYPOST_KEEP_VERSIONS`, never the one in `WAYPOST_INDEX_VERSION`. When that version is not stored, it prints a warning and removes nothing in this run. A failed clean-up, or a published version that is not the latest (a wrong clock), is a warning on stderr, not an error. Clean-up deletes one object at a time, because some S3-compatible storages have no bulk delete.

Run one prepare run at a time. Two at once each write their own version, and the one that starts publishing last is the latest. The index file is opened once: its metadata, hash and upload come from the same file, and after the upload the size of the index file in the storage is checked against the info file before the info file is written.

| Builder command or flag | Env | Meaning |
|---|---|---|
| `publish <index> --settings-id <id>` | | Publish this finished index and print the version |
| `published` | | Print `<version> <settings_id>` of the latest version of this format, nothing when there is none or when it is not usable (a warning on stderr, exit code 0). Exit code not 0 when the storage cannot be read |
| `--storage` | `WAYPOST_STORAGE` | See above. Required for the two commands above |
| `--index-version` | `WAYPOST_INDEX_VERSION` | Version that clean-up keeps |
| `--keep-versions` | `WAYPOST_KEEP_VERSIONS` | Versions to keep, default 3 |

### Server

At start the server lists `v<format>/`, takes the newest version (or `WAYPOST_INDEX_VERSION`), and downloads it in ranges of 8 MiB, 4 at once, into `<folder of WAYPOST_INDEX>/v<format>/<version>.wpi.part` while it checks size and SHA-256. The file gets its name only after the check, so a file with its final name is complete. The index is then loaded as from a local file. `/healthz` answers at once, `/readyz` after the load, as before.

- The disk must hold one index, two while a new version replaces the old one. The image has an `/index` folder that uid 10001 can write. Give each server its own disk (a volume, or `emptyDir` in Kubernetes); the folder is not shared.
- After the index is ready, the server removes its other downloads. A download that was already on the disk with the right size is not downloaded again.
- The server needs read access to the storage only. `WAYPOST_INDEX` still names the file; the download goes into the same folder.
- `/v1/info` has the extra field `index_version` when the index came from the storage.
- Requests to the storage retry 3 times within 20 seconds. The library stops one request after 30 seconds, so a range of 8 MiB needs about 1.1 MB/s. An upload has at most 10,000 parts, so an index can be about 80 GB.
- A SIGTERM or Ctrl+C while the index is still being downloaded or loaded ends the process at once with exit code 0. After `/readyz` is 200:
  - SIGTERM (`docker stop`, a Kubernetes rollout) logs `shutting down`, then for 5 seconds the server keeps answering: every answer carries `Connection: close`, so clients on reused connections open a new one, and `/readyz` answers 503 so a load balancer stops sending (`/healthz` stays 200). After that the server stops gracefully, finishing the requests in progress.
  - The stop grace period of the platform must be longer than 5 seconds plus the longest request: Docker's default is 10 seconds (`stop_grace_period`), Kubernetes' is 30 (`terminationGracePeriodSeconds`).
  - Ctrl+C does not wait: it stops gracefully at once.
- An error text from the storage is built from fixed parts: the operation, the kind (not found, access denied, no answer), the HTTP status, an S3 error code when it is plain letters and digits, and for a connection problem the kind of the I/O error, `timeout`, or, when none is known, a fixed word for the kind of HTTP failure (`request error: connect`). The library's own text holds the request URL and the server's answer, so it is never printed.

| Start log | Meaning |
|---|---|
| `index version <v>: <n> MB downloaded in <s>s` | Downloaded now |
| `index version <v>: <n> MB already on disk` | The disk held this version, no download |
| `index <file> loaded in <s>s: ...` | Load time, as without a storage |
| `warning: storage gives no answer (<error>), serving version <v> from disk` | Fallback, see below |
| `cannot get the index: <reason>` | The server exits with code 1; the platform's restart is the retry |

| Situation at start | What the server does |
|---|---|
| The storage gives no answer or an error (network, 5xx, refused credentials) after the retries | Serves the newest download of its format on the disk (the chosen version when `WAYPOST_INDEX_VERSION` is set) and logs the warning above. Nothing on the disk: stops |
| The storage holds no version of this format | Stops, also when an older download is on the disk. The log names the format |
| `WAYPOST_INDEX_VERSION` names a version that is not stored | Stops. The log names the version. It never serves the latest instead |
| The latest version is damaged: wrong size or SHA-256, index file missing | Stops, also when an older download is on the disk. The log names the version and the reason. There is no fallback to an older version: a stop is noticed. To repair it, run the prepare run: it sees a missing or short index file and an info file that does not parse, and publishes a new version, which is then the latest. A wrong SHA-256 with the right size is not seen by it: run it with `REBUILD=1` |
| The disk is too small | Removes older downloads and looks again; still too small: stops and logs `index version <v> needs <n> bytes on the disk, <m> are free` |
| The downloaded file cannot be opened because the file is bad (another format inside, corrupt) | Removes it, logs `cannot open index <file>: <reason>` and stops, so the next start downloads it again. An I/O error, or a file that is served as a fallback, is never removed |
| The address is not `s3://bucket/prefix` | Stops before it listens |

### Going back

Set `WAYPOST_INDEX_VERSION` to a stored version for the server and restart it. `/v1/info` shows `index_version`. Set the same value for the prepare run, so clean-up does not remove it. Unset it to follow the latest again. A version that is gone from the storage stops the start.

An old index format stays in the storage when waypost moves to a new one, and no clean-up touches it. Remove the `v<old>/` folder by hand when no server of that format is left.

### Rights

| Identity | Rights |
|---|---|
| Server | `s3:GetObject`, `s3:ListBucket` |
| Prepare run | the same, and `s3:PutObject`, `s3:DeleteObject`, `s3:AbortMultipartUpload` |

An upload that is killed leaves its parts in the bucket, and some storages bill them. Add a bucket rule that removes unfinished multipart uploads after a few days.

### Local example

`docker compose -f compose.yaml -f compose.storage.yaml up -d` adds an open SeaweedFS (no keys, no published port) as storage. The `index` service builds and publishes, the `server` service downloads into its own volume. It is an example: for a real storage set `WAYPOST_STORAGE` and the `AWS_*` variables instead.

`waypost.env` reaches only the `index` service (`env_file` of `compose.yaml`), not `server`. With compose, set `WAYPOST_STORAGE` and the `AWS_*` variables for `server` too (under `environment:`), as `compose.storage.yaml` does for both services; a `WAYPOST_STORAGE` only in `waypost.env` makes the `index` service publish while the server still reads the local file. `server` also needs a writable volume at `/index`, because the download goes there: `compose.yaml` mounts the index read-only, so `compose.storage.yaml` gives `server` its own volume. Do the same in any other compose file.

### Rollout

Each step has its own rollback. Do them in this order.

| Step | Rollback |
|---|---|
| Release with storage support, no setting. Nothing changes | The earlier image |
| Create the bucket, the two identities above and the rule for unfinished uploads. Do it before the first publish | Remove them |
| Run the prepare run as its own job, never two at once, with `WAYPOST_STORAGE` set. Check the version it prints | Unset `WAYPOST_STORAGE` |
| Switch the server: set `WAYPOST_STORAGE`, give each pod its own disk at `/index`, drop the build step, start the new pod before the old one stops. Do it after the first publish | Unset `WAYPOST_STORAGE` and attach the old volume again. Keep it until this step is proven |
| New data: run the job (`REBUILD=1` for fresh OSM data), then restart the servers. New index format: run the job with the new image first, then the servers | Set `WAYPOST_INDEX_VERSION`, or use the earlier server image: its format is still stored |

## Sizing

Measured on Switzerland, OSM data of 2026-11-08:

| Item | Value | Rule |
|---|---|---|
| Extract download | 550 MB | |
| osmium prep | about 1 min | Dominates build time |
| Index build | 10 s | |
| Index file | 369 MB | Grows with roads and addresses |
| Server memory, warmed | about the index size | Index size plus a small heap. The page cache counts toward a container memory limit |
| Lookup latency | `cargo run --release -p waypost-core --example bench -- <index> <points.jsonl>` | Prints p50, p99 and lookups per second on one thread |

Set a server memory limit of index size + 256 MB or more.

Builder, for a large region: an extract of 1.7 GB with two more sources. Measured on 4 CPUs (2026-12-21); the disk use is computed from measured sizes.

| Item | Value |
|---|---|
| Region database | 3.5 GB |
| Disk, first run | 6.1 GB |
| Disk, new data for every source while the old index and database are still there | 11.6 GB |
| Memory | 3.4 GB |

## Accuracy checks

| Check | Command |
|---|---|
| Test points from an index | `python tools/golden_gen.py --index data/region.wpi --n 10000 --out data/points.jsonl` |
| Save answers as a baseline | `python tools/compare.py --golden data/points.jsonl --waypost http://127.0.0.1:8088 --baseline data/baseline.jsonl --write-baseline` |
| Compare with the baseline | `python tools/compare.py --golden data/points.jsonl --waypost http://127.0.0.1:8088 --baseline data/baseline.jsonl` |
| Two servers (A/B) | `python tools/compare.py --golden data/points.jsonl --waypost http://127.0.0.1:8088 --against http://127.0.0.1:8089` |
| Against another geocoder's stored answers | `python tools/compare_reference.py data/reference-reverse.jsonl http://127.0.0.1:8088` |

- CI (`.github/workflows/accuracy.yml`) builds an index of the same Switzerland extract with the base branch and with the pull request, each with its own scripts. It fails when any field changes on more than 0.5% of points.
- It runs on pull requests that change `crates/`, `tools/`, `scripts/`, `Cargo.toml`, `Cargo.lock` or the workflow itself.
- Test points and answers stay in `data/` (git-ignored). The repository holds no OSM data.
- ⚠ Keep real location data in `data/` only. Never commit it.

## Release

Releases are automatic. Nobody edits `version` or pushes tags by hand.

1. Write commits as [Conventional Commits](https://www.conventionalcommits.org): `type(scope): summary`.
2. When `ci` passes on `main`, `.github/workflows/release.yml` runs `tools/release.py next`. It reads the commits since the last `vX.Y.Z` tag.
3. If a release is due, the workflow bumps `Cargo.toml` and `Cargo.lock`, commits `chore(release): vX.Y.Z`, tags it, and pushes both.
4. It builds and pushes `ghcr.io/yar1k0v/waypost-server` and `ghcr.io/yar1k0v/waypost-builder` with the tags `X.Y.Z` and `latest`, then creates a GitHub release.

| Commit | Version 0.x | Version 1.x and later |
|---|---|---|
| `type!:` or `BREAKING CHANGE:` footer | minor | major |
| `feat` | patch | minor |
| `fix`, `perf` | patch | patch |
| `docs`, `build`, `ci`, `chore`, `test`, `refactor`, `style` | no release | no release |

- Version 1.0.0 is a manual step: set `version` to `1.0.0` in `Cargo.toml`, `Cargo.lock` and the crate path dependencies, then tag `v1.0.0`.
- If the image build fails, the tag already exists. Run the `release` workflow by hand with `tag` set to `vX.Y.Z` to rebuild only the images.
- Test the version logic with `python tools/test_release.py`. Preview the next version with `python tools/release.py next`.

## When it breaks

| Symptom | Check |
|---|---|
| `/readyz` stays 503 | Server log: `cannot open index` names the reason (missing file, wrong format version, corrupt section). With a storage: `cannot get the index` names it (see [Server](#server)) |
| Server stops with `cannot get the index: storage gives no answer ...` | The storage address, `AWS_ENDPOINT_URL`, the credentials, the network. It serves an older download only when one is on the disk |
| Server stops with `index version ... is damaged` | The download or the stored file is wrong. Publish a new version, or set `WAYPOST_INDEX_VERSION` to an earlier one. There is no fallback to an older version. A prepare run sees a missing or short index file and an info file that does not parse (warning, then it publishes a new version). A wrong SHA-256 with the right size is not seen: run it with `REBUILD=1` |
| Server stops with `holds no index of format N` | The prepare run with this waypost version has not published yet. Run it first |
| Server stops with `... needs N bytes on the disk` | Give the server a bigger disk |
| Prepare run: `storage is up to date` but the data is old | Set `REBUILD=1` for fresh data |
| Prepare run fails before the download | The storage address or credentials are wrong: the run asks the storage first |
| Server killed for memory | Memory limit below index size + 256 MB |
| Empty addresses in one region | `/v1/info` sources: is that country's extract in the index? |
| `lang xx is not in this index` | Add the language to `languages` in the region file and run again. No download is needed |
| Run stops after a change in the region file | The log names the entry and the key, or the line |
| `WAYPOST_REGION is set: remove ...` | Old and new settings at the same time. Remove the ones it names |
| `another run is using the region database` | Wait until that run has ended. The lock goes with its process, also after a crash |
| `... holds other files` | `WAYPOST_REGION_DB` needs a folder of its own |
| Every run downloads everything | `/work` is not on a volume, the old settings are in use, or `REBUILD` is still `1` |
| Run fails | `docker compose logs index`. The old index stays in place until a build completes |
