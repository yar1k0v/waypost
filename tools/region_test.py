"""Job "region": region file and region database, with the real scripts and binaries.

Needs osmium-tool, 7zip and curl. All data is invented: two countries next to
each other, and villages in other sources. A local web server has files with an
ETag, with a date only, and with neither. Some addresses hold a key or a
password; no log, database, index or answer may show them.

Usage:
  python3 tools/region_test.py --bin target/debug

--bin  folder with waypost-builder and waypost-server

Each scenario has its own region file, database and index, so all of them run
also when one fails. Prints one line per ID and exits 0 only when all pass.
Servers started here are stopped at the end, always.
"""
import argparse
import base64
import email.utils
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from dataclasses import dataclass
from pathlib import Path

from storage_test import EXE, REPO, Failed, Server, check, free_port, get

KEY = "inventedKey7f3a91"
LOGIN = "reader:inventedPassword9c1e44"
# What must never be seen: also the password as the web client sends it.
SECRETS = [KEY, LOGIN.split(":")[1], base64.b64encode(LOGIN.encode()).decode()]
DAY = 86_400
OLD_DATE = 1_760_000_000

# Points of the invented world. Each is over 5 km from a town, so that OSM has
# no name for it, except the first two.
ROAD = (10.00105, 10.0025)
EAST_ROAD = (10.00105, 10.2025)
KANDRU = (9.92, 9.92)
# 1.3 km north of Kandru.
NEAR_KANDRU = (9.932, 9.92)
TWINHAM = (9.92, 10.08)
FERNWICK = (10.08, 10.08)
# Between Ordella and Geonna, 280 m from both.
BETWEEN = (10.08, 9.9225)
OWNHAM = (9.92, 10.0)


def osm_country(base, west, name, code, town, town_de, road):
    """OSM XML of a square country with a town, a road and a house in the middle."""
    lon = west + 0.1
    corners = [(9.9, west), (9.9, west + 0.2), (10.1, west + 0.2), (10.1, west)]
    tag = lambda k, v: f'<tag k="{k}" v="{v}"/>'
    node = lambda i, lat, lon, tags="": (
        f'<node id="{base + i}" version="1" lat="{lat:.4f}" lon="{lon:.4f}">{tags}</node>')
    refs = lambda *ids: "".join(f'<nd ref="{base + i}"/>' for i in ids)
    return "\n".join([
        "<?xml version='1.0' encoding='UTF-8'?>",
        '<osm version="0.6" generator="region_test">',
        *(node(i, *corner) for i, corner in enumerate(corners, 1)),
        node(10, 10.0, lon, tag("place", "town") + tag("name", town) + tag("name:de", town_de)),
        node(20, 10.001, lon),
        node(21, 10.001, lon + 0.005),
        node(30, 10.0012, lon + 0.0025, tag("addr:housenumber", "5") + tag("addr:street", road)),
        # Landmarks: 220 m and 610 m north of the house, and one 1.9 km north of Kandru.
        node(40, 10.003, lon + 0.0025, tag("amenity", "fuel") + tag("name", "Roadside") + tag("brand", "ACME")),
        node(41, 9.937, west + 0.02, tag("amenity", "clinic") + tag("name", "Clinic")),
        node(42, 10.0063, lon + 0.0023),
        node(43, 10.0063, lon + 0.0027),
        node(44, 10.0067, lon + 0.0027),
        node(45, 10.0067, lon + 0.0023),
        f'<way id="{base + 1}" version="1">{refs(1, 2, 3, 4, 1)}</way>',
        f'<way id="{base + 2}" version="1">{refs(20, 21)}{tag("highway", "residential")}{tag("name", road)}</way>',
        f'<way id="{base + 3}" version="1">{refs(42, 43, 44, 45, 42)}{tag("building", "yes")}'
        + tag("amenity", "hospital") + tag("name", f"{town} general hospital".upper()) + "</way>",
        f'<relation id="{base + 1}" version="1"><member type="way" ref="{base + 1}" role="outer"/>',
        tag("type", "boundary") + tag("boundary", "administrative") + tag("admin_level", "2"),
        tag("name", name) + tag("ISO3166-1:alpha2", code),
        "</relation>",
        "</osm>",
    ])


def village(point, title, code, **more):
    lat, lon = point
    return {"type": "Feature", "properties": {"title": title, "code": code, **more},
            "geometry": {"type": "Point", "coordinates": [lon, lat]}}


def lines(*features):
    return "".join(json.dumps(f) + "\n" for f in features).encode()


PLACES = [
    village(KANDRU, "Kandru", "4711", parent_code="47", parent_name="Upper Kandria", other_names="Kandrou;Old Kandru"),
    village(TWINHAM, "Twinham", "4712", parent_code="47", parent_name="Upper Kandria", other_names=None),
    village((10.08, 9.92), "Ordella", "4801", parent_code="48", parent_name="Ordelland", other_names=None),
]


LANDMARKS = r"""
[landmarks]
skip_names = ['^dr\b']
rename = [{ find = '^acme$', to = 'Acme petrol pump' }]

[[landmarks.class]]
name = "hospital"
osm = ["amenity=hospital"]
when_name = '\bgeneral\b'
max_distance_km = 1

[[landmarks.class]]
name = "hospital"
osm = ["amenity=hospital", "amenity=clinic"]
max_distance_km = 0.6
generic = '^(hospital|clinic)$'

[[landmarks.class]]
name = "fuel"
osm = ["amenity=fuel"]
osm_name = ["brand", "name"]
max_distance_km = 0.5
"""
FACILITIES = [
    village((9.9185, 9.92), "KANDRU CLINIC", 1),
    # 60 m from the fuel station of OSM.
    village((10.0035, 10.0025), "Other fuel", 2),
    village((9.92, 10.003), "Ownham fuel", 3),
    village(TWINHAM, "Dr Example Clinic", 4),
    village(FERNWICK, "Fernwick school", 5),
]


def geonames_row(id_, name, point, other="", kind=("P", "PPL")):
    lat, lon = point
    return "\t".join([str(id_), name, name, other, str(lat), str(lon), *kind, "XA", "", "07", "", "", "",
                      "120", "", "33", "Etc/UTC", "2026-01-01"])


GEONAMES = [
    geonames_row(9000001, "Twinham", TWINHAM),
    geonames_row(9000002, "Geonna", (10.08, 9.925)),
    geonames_row(9000003, "Fernwick", FERNWICK, "Fernwyk,Old Fernwick"),
    geonames_row(9000004, "Testville Station", (10.0, 10.0), kind=("S", "RSTN")),
]


def geonames_zip(rows):
    """An archive as GeoNames makes it, with a readme.txt beside the data."""
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("readme.txt", "Invented data.\n")
        z.writestr("XA.txt", "".join(row + "\n" for row in rows))
    return out.getvalue()


# --- the web server ------------------------------------------------------
@dataclass
class Page:
    body: bytes
    etag: str = ""
    modified: int = 0
    # Without this query or login the answer is 403.
    query: str = ""
    login: str = ""
    # The answer waits for this event.
    gate: threading.Event | None = None


class Site:
    """Serves the pages and notes (file name, status) of every request."""

    def __init__(self):
        self.pages = {}
        self.seen = []
        self.news = threading.Condition()
        site = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                url = urllib.parse.urlsplit(self.path)
                page = site.pages.get(url.path)
                status = site.status(page, url.query, self.headers)
                with site.news:
                    site.seen.append((url.path.rsplit("/", 1)[-1], status))
                    site.news.notify_all()
                if page and page.gate:
                    page.gate.wait(120)
                body = page.body if status == 200 else b""
                self.send_response(status)
                if page and page.etag:
                    self.send_header("ETag", page.etag)
                if page and page.modified:
                    self.send_header("Last-Modified", email.utils.formatdate(page.modified, usegmt=True))
                if status != 304:
                    self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *a):
                pass

        self.http = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        self.host = f"127.0.0.1:{self.http.server_address[1]}"
        threading.Thread(target=self.http.serve_forever, daemon=True).start()

    @staticmethod
    def status(page, query, headers):
        if page is None:
            return 404
        login = "Basic " + base64.b64encode(page.login.encode()).decode()
        if query != page.query or (page.login and headers.get("Authorization") != login):
            return 403
        # The date counts only when the client sends no ETag (RFC 9110).
        etag, since = headers.get("If-None-Match"), headers.get("If-Modified-Since")
        if etag is not None:
            return 304 if etag == page.etag else 200
        if since and page.modified and email.utils.parsedate_to_datetime(since).timestamp() >= page.modified:
            return 304
        return 200

    def wait_for(self, name, timeout=60):
        with self.news:
            ok = self.news.wait_for(lambda: any(n == name for n, _ in self.seen), timeout)
        check(ok, f"no request for {name} in {timeout}s")

    def close(self):
        self.http.shutdown()
        self.http.server_close()


# --- the job and its scenarios -------------------------------------------
class Job:
    def __init__(self, args):
        self.bin = Path(args.bin).resolve()
        self.tmp = Path(tempfile.mkdtemp(prefix="wp-region-"))
        self.site = None
        self.servers = []
        self.cases = []
        self.scripts = self.tmp / "scripts"
        self.scripts.mkdir()
        for name in ("fetch.sh", "prep.sh", "build-index.sh"):
            shutil.copy(REPO / "scripts" / name, self.scripts / name)
            (self.scripts / name).chmod(0o755)

    def start(self):
        self.site = Site()
        self.west = self.extract("west", osm_country(
            0, 9.9, "Westland", "XA", "Testville", "Teststadt", "Test Road"))
        self.east = self.extract("east", osm_country(
            100, 10.1, "Eastland", "XB", "Eastville", "Oststadt", "East Road"))

    def extract(self, name, xml):
        source, out = self.tmp / f"{name}.osm", self.tmp / f"{name}.osm.pbf"
        source.write_text(xml, encoding="utf-8")
        r = subprocess.run(["osmium", "cat", str(source), "-o", str(out), "--overwrite",
                            "--output-header=osmosis_replication_timestamp=2026-12-01T10:00:00Z"],
                           capture_output=True, text=True)
        check(r.returncode == 0, f"osmium cat failed: {r.stderr}")
        return out.read_bytes()

    def seven_zip(self, content):
        folder = Path(tempfile.mkdtemp(dir=self.tmp))
        (folder / "places.geojsonl").write_bytes(content)
        r = subprocess.run(["7z", "a", "places.7z", "places.geojsonl"], cwd=folder, capture_output=True, text=True)
        check(r.returncode == 0, f"7z failed: {r.stdout}{r.stderr}")
        return (folder / "places.7z").read_bytes()

    def env(self, extra):
        """The environment without any setting of waypost, then the given ones."""
        settings = ("PBF_URLS", "SOURCES", "REBUILD", "INDEX_OUT", "WORK_DIR", "OSMIUM")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("WAYPOST_", "AWS_")) and k not in settings}
        env["PATH"] = os.pathsep.join([str(self.bin), str(self.scripts), env.get("PATH", "")])
        env.update({k: str(v) for k, v in extra.items()})
        return env

    def stop(self):
        for server in self.servers:
            server.stop()
        if self.site:
            self.site.close()


# A run with these settings cannot reach anything over the network.
OFFLINE = {k: "http://127.0.0.1:1" for k in ("http_proxy", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY")}
OFFLINE |= {"no_proxy": "", "NO_PROXY": ""}


class Case:
    """One scenario: its own region file, database, index and pages."""

    def __init__(self, job, name):
        self.job, self.name = job, name
        self.dir = job.tmp / "cases" / name
        self.region = self.dir / "region" / "region.toml"
        self.work = self.dir / "work"
        self.db = self.work / "region"
        self.index = self.dir / "index" / "waypost.wpi"
        self.logs = self.dir / "logs"
        for folder in (self.region.parent, self.work, self.index.parent, self.logs):
            folder.mkdir(parents=True)
        job.cases.append(self)
        self.put("west.osm.pbf", job.west, etag='"west-1"', query=f"key={KEY}")
        self.put("east.osm.pbf", job.east, etag='"east-1"')
        self.put_places(PLACES, OLD_DATE)
        self.put_geonames(GEONAMES, 1)

    # --- pages and region files ------------------------------------------
    def put(self, name, body, **page):
        self.job.site.pages[f"/{self.name}/{name}"] = Page(body, **page)

    def put_places(self, features, date):
        """This page has a date and no ETag."""
        self.put("places.geojsonl.7z", self.job.seven_zip(lines(*features)), modified=date, query=f"key={KEY}")

    def put_geonames(self, rows, version):
        """This page has both, as most web servers do."""
        self.put("XA.zip", geonames_zip(rows), etag=f'"geonames-{version}"', modified=OLD_DATE + version * DAY,
                 login=LOGIN)

    def url(self, name):
        page = self.job.site.pages[f"/{self.name}/{name}"]
        login = page.login and page.login + "@"
        query = page.query and "?" + page.query
        return f"http://{login}{self.job.site.host}/{self.name}/{name}{query}"

    def osm(self, name="west.osm.pbf"):
        return f'[[osm]]\nurl = "{self.url(name)}"\n'

    def geojson(self, name, origin, rule=""):
        return (f'[[source]]\nname = "{name}"\nformat = "geojson"\n{origin}\n'
                f'attribution = "Invented {name}"\n{rule}\n'
                '[source.fields]\nname = ["title"]\nid = "code"\n')

    def places(self, rule=""):
        return self.geojson("places", f'url = "{self.url("places.geojsonl.7z")}"', rule)

    def geonames(self):
        return ('[[source]]\nname = "geonames"\nformat = "geonames"\n'
                f'url = "{self.url("XA.zip")}"\nattribution = "Invented geonames"\n')

    def facilities(self):
        """Another source of landmarks, with the rules for all of them."""
        return ('[[source]]\nname = "facilities"\nformat = "geojson"\nfills = "landmark"\n'
                f'url = "{self.url("facilities.geojsonl")}"\nattribution = "Invented facilities"\n'
                'fields = { name = ["title"] }\n'
                "classes = [{ class = \"hospital\", match = 'clinic' }, { class = \"fuel\", match = 'fuel' }]\n"
                + LANDMARKS)

    def put_facilities(self, body, version):
        self.put("facilities.geojsonl", body, etag=f'"facilities-{version}"', query=f"key={KEY}")

    def write(self, *parts, languages=("en",)):
        self.region.write_text(f"languages = {json.dumps(languages)}\n\n" + "\n".join(parts), encoding="utf-8")

    # --- runs ------------------------------------------------------------
    def save(self, name, text):
        (self.logs / f"{len(list(self.logs.iterdir())):02}-{name}.log").write_text(text, encoding="utf-8")

    def run(self, command, env):
        """Runs outside the folder of the region file. stdout has both outputs."""
        r = subprocess.run(command, env=self.job.env({"WORK_DIR": self.work, "INDEX_OUT": self.index, **env}),
                           cwd=self.dir, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=300)
        self.save(Path(command[-1]).name.lstrip("-"), r.stdout)
        return r

    def command(self, *args):
        return [str(self.job.bin / f"waypost-builder{EXE}"), *args]

    def settings(self):
        return {"WAYPOST_REGION": self.region, "WAYPOST_REGION_DB": self.db}

    def prepare(self, *flags, **env):
        return self.run(self.command("prepare", *flags), self.settings() | env)

    def build(self, **env):
        return self.run(self.command("build", "--out", str(self.index)), self.settings() | env)

    def script(self, **env):
        """The entry point of the image. It finds the database in WORK_DIR."""
        return self.run(["sh", str(self.job.scripts / "build-index.sh")], env)

    def full(self):
        """A complete database and index with one extract and two sources."""
        self.write(self.osm(), self.places(), self.geonames())
        good(self.prepare())
        good(self.build())

    def serve(self):
        """A server on the index."""
        port = free_port()
        path = self.logs / f"server-{port}.log"
        log = open(path, "w", encoding="utf-8")
        proc = subprocess.Popen([str(self.job.bin / f"waypost-server{EXE}"), "--listen", f"127.0.0.1:{port}"],
                                env=self.job.env({"WAYPOST_INDEX": self.index}), stdout=log, stderr=subprocess.STDOUT)
        server = Server(proc, port, path, log)
        self.job.servers.append(server)
        server.wait_ready()
        return server

    def ask(self, *points, more=""):
        """The answers of a server on the index, for (lat, lon) or (lat, lon, lang).
        `more` is for the end of every query."""
        server = self.serve()
        texts = []
        for lat, lon, *lang in points:
            query = f"lat={lat}&lon={lon}" + "".join(f"&lang={code}" for code in lang) + more
            try:
                texts.append(get(server.url(f"/v1/reverse?{query}"))[1])
            except urllib.error.HTTPError as e:
                texts.append(e.read().decode())
        self.save("answers", "\n".join([*texts, get(server.url("/v1/info"))[1]]))
        server.stop()
        return [json.loads(text) for text in texts]

    def localities(self, *points):
        return [answer.get("address", {}).get("locality") for answer in self.ask(*points)]

    def requests(self, since=0):
        with self.job.site.news:
            return sorted(self.job.site.seen[since:])

    # --- the database ----------------------------------------------------
    def manifest(self):
        """The entries of manifest.json by name."""
        manifest = json.loads((self.db / "manifest.json").read_text(encoding="utf-8"))
        check(manifest["format"] == 2, f"format {manifest['format']}")
        return {entry["name"]: entry for entry in manifest["sources"]}

    def features(self, name):
        path = self.db / self.manifest()[name]["folder"] / "places.geojsonl"
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]

    def titles(self, name, key="title"):
        return [f["properties"][key] for f in self.features(name)]

    def state(self):
        """Hashes of the index, the manifest and every file that it names."""
        files = [self.index, self.db / "manifest.json"]
        for entry in self.manifest().values():
            files += sorted(p for p in (self.db / entry["folder"]).rglob("*") if p.is_file())
        return {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in files}

    def leaks(self):
        """Files of the runs that show a secret. The region file is the user's own."""
        for folder in (self.logs, self.work, self.index.parent):
            for path in folder.rglob("*"):
                if path.is_file() and any(s.encode() in path.read_bytes() for s in SECRETS):
                    yield str(path.relative_to(self.job.tmp))


def good(run):
    check(run.returncode == 0, f"exit code {run.returncode}:\n{run.stdout}")
    return run.stdout


def bad(run, *parts):
    """The run failed, and its output has all these parts."""
    check(run.returncode != 0, f"no error:\n{run.stdout}")
    for part in parts:
        check(part in run.stdout, f"the error does not name {part!r}:\n{run.stdout}")


def same(found, expected, what):
    check(found == expected, f"{what}: {found}, expected {expected}")


def one_region_file(c):
    c.write(c.osm(), c.places())
    out = good(c.prepare())
    for name in ("west", "places"):
        check(re.search(rf"^source {name}: downloaded from 127\.0\.0\.1.*\d+ records?.*\d s", out, re.M),
              f"no line for {name}:\n{out}")
    good(c.build())
    road, kandru = c.ask(ROAD, KANDRU)
    same((road["address"].get("street"), road["address"].get("locality")), ("Test Road", "Testville"), "OSM names")
    same(kandru["address"].get("locality"), "Kandru", "name of the other source")
    same((kandru["source"].get("dataset"), kandru["source"].get("dataset_id")), ("places", 4711), "source")


def two_extracts(c):
    c.write(c.osm(), c.osm("east.osm.pbf"))
    good(c.prepare())
    good(c.build())
    found = [(a["address"].get("country"), a["address"].get("locality"), a["address"].get("street"))
             for a in c.ask(ROAD, EAST_ROAD)]
    same(found, [("Westland", "Testville", "Test Road"), ("Eastland", "Eastville", "East Road")], "answers")


def with_own_file(c, *features):
    """The path starts at the folder of the region file."""
    path = c.region.parent / "own" / "villages.geojsonl"
    path.parent.mkdir(exist_ok=True)
    path.write_bytes(lines(*features))
    c.write(c.osm(), c.geojson("own", 'file = "own/villages.geojsonl"'))


def own_file(c):
    with_own_file(c, village(OWNHAM, "Ownham", 1))
    out = good(c.prepare())
    check("source own: read from " in out, f"no line for the own file:\n{out}")
    good(c.build())
    same(c.localities(OWNHAM), ["Ownham"], "locality")


def own_file_missing(c):
    c.write(c.osm(), c.geojson("own", 'file = "own/nowhere.geojsonl"'))
    bad(c.prepare(), "own", "nowhere.geojsonl")
    check(not (c.db / "manifest.json").exists(), "the failed run wrote a manifest")


def own_file_changed(c):
    with_own_file(c, village(OWNHAM, "Ownham", 1))
    good(c.prepare())
    start = len(c.requests())
    with_own_file(c, village(OWNHAM, "Newham", 1))
    good(c.prepare())
    same(c.titles("own"), ["Newham"], "names in the database")
    same(c.requests(start), [], "requests")
    good(c.build())
    same(c.localities(OWNHAM), ["Newham"], "locality")


def both_records(c):
    c.write(c.osm(), c.places(), c.geonames())
    good(c.prepare())
    same(c.titles("places").count("Twinham"), 1, "Twinham in places")
    same(c.titles("geonames", "name").count("Twinham"), 1, "Twinham in geonames")


def broken_source(c):
    c.full()
    before = c.state()
    # The other source is newer in each run: nothing of it may stay either.
    c.put_geonames(GEONAMES[:3], 2)
    good_page = c.job.site.pages[f"/{c.name}/places.geojsonl.7z"]
    run = lambda: c.script(WAYPOST_REGION=c.region, REBUILD=1)
    for what, body in [
        ("missing", None),
        ("damaged", good_page.body[: len(good_page.body) // 2]),
        ("without a usable record", c.job.seven_zip(b'{"error": "not found"}\n')),
    ]:
        if body is None:
            del c.job.site.pages[f"/{c.name}/places.geojsonl.7z"]
        else:
            c.put("places.geojsonl.7z", body, modified=OLD_DATE + DAY, query=good_page.query)
        bad(run(), "places")
        same(c.state(), before, f"database and index after a source that is {what}")
    c.put_places(PLACES[:2], OLD_DATE + 2 * DAY)
    good(run())
    same((len(c.features("places")), len(c.features("geonames"))), (2, 3), "records after the repair")


def codes_and_names(c):
    c.write(c.osm(), c.places(), c.geonames())
    good(c.prepare())
    same(c.features("places"), PLACES, "records of places")
    same(len(c.features("geonames")), len(GEONAMES), "records of geonames")
    p = next(f["properties"] for f in c.features("geonames") if f["properties"]["name"] == "Fernwick")
    found = [str(p.get(k)) for k in ("geonameid", "alternatenames", "admin1 code", "feature class")]
    same(found, ["9000003", "Fernwyk,Old Fernwick", "07", "P"], "properties of Fernwick")


def second_run(c):
    c.full()
    before = c.state()
    gate = threading.Event()
    c.put("late.geojsonl", lines(village(OWNHAM, "Lateham", 1)), gate=gate)
    c.write(c.osm(), c.places(), c.geonames(), c.geojson("late", f'url = "{c.url("late.geojsonl")}"'))
    with open(c.logs / "first.log", "w", encoding="utf-8") as log:
        env = c.job.env({"WORK_DIR": c.work, **c.settings()})
        first = subprocess.Popen(c.command("prepare"), env=env, cwd=c.dir, stdout=log, stderr=subprocess.STDOUT)
        try:
            c.job.site.wait_for("late.geojsonl")
            start = time.time()
            bad(c.prepare(), "another run")
            check(time.time() - start < 30, "the second run waited")
            bad(c.build(), "another run")
            same(c.state(), before, "database and index during the first run")
            check(first.poll() is None, "the first run ended early")
            gate.set()
            code = first.wait(120)
        finally:
            gate.set()
            if first.poll() is None:
                first.kill()
                first.wait()
    same(code, 0, "exit code of the first run")
    same([name for name, _ in c.requests()].count("late.geojsonl"), 1, "requests for the new source")
    same(c.titles("late"), ["Lateham"], "names in the database")
    good(c.build())
    same(c.localities(OWNHAM), ["Lateham"], "locality")


def source_removed(c):
    c.full()
    same(c.localities(FERNWICK), ["Fernwick"], "locality before")
    c.write(c.osm(), c.places())
    good(c.prepare())
    good(c.build())
    same(sorted(c.manifest()), ["places", "west"], "sources in the database")
    same([p.name for p in c.db.glob("geonames.*")], [], "folders of the removed source")
    same(c.localities(FERNWICK, KANDRU), [None, "Kandru"], "localities")


def nothing_changed(c):
    c.full()
    before, start = c.state(), len(c.requests())
    out = good(c.prepare())
    check("nothing to download" in out, f"the run does not say so:\n{out}")
    for name in ("west", "places", "geonames"):
        check(f"source {name}: kept" in out, f"no line for {name}:\n{out}")
    same(c.requests(start), [], "requests")
    same(c.state(), before, "database and index")
    # A source with a missing or a cut file is not kept: it comes again, also
    # when the origin has nothing newer.
    folders = {name: c.db / entry["folder"] for name, entry in c.manifest().items()}
    (folders["places"] / "places.geojsonl").unlink()
    cut = folders["geonames"] / "places.geojsonl"
    cut.write_bytes(cut.read_bytes()[:-20])
    good(c.prepare("--refresh"))
    same(c.requests(start), [("XA.zip", 200), ("places.geojsonl.7z", 200), ("west.osm.pbf", 304)],
         "requests after the damage")
    same((len(c.features("places")), len(c.features("geonames"))), (3, 4), "records after the damage")


def source_added(c):
    c.full()
    start = len(c.requests())
    c.put("late.geojsonl", lines(village(OWNHAM, "Lateham", 1)))
    c.write(c.osm(), c.places(), c.geonames(), c.geojson("late", f'url = "{c.url("late.geojsonl")}"'))
    out = good(c.prepare())
    same(c.requests(start), [("late.geojsonl", 200)], "requests")
    check("nothing to download" not in out, f"wrong message:\n{out}")
    same(sorted(c.manifest()), ["geonames", "late", "places", "west"], "sources in the database")


def refresh(c):
    c.full()
    west = c.manifest()["west"]
    # First the source with a date only is newer, then the one with an ETag.
    start = len(c.requests())
    c.put_places(PLACES[:2], OLD_DATE + DAY)
    out = good(c.prepare("--refresh"))
    same(c.requests(start), [("XA.zip", 304), ("places.geojsonl.7z", 200), ("west.osm.pbf", 304)], "requests")
    check("source places: downloaded" in out and "source geonames: kept" in out, f"wrong lines:\n{out}")
    same((len(c.features("places")), len(c.features("geonames"))), (2, 4), "records")
    start = len(c.requests())
    c.put_geonames(GEONAMES[:3], 2)
    good(c.prepare("--refresh"))
    same(c.requests(start), [("XA.zip", 200), ("places.geojsonl.7z", 304), ("west.osm.pbf", 304)], "requests")
    same((len(c.features("places")), len(c.features("geonames"))), (2, 3), "records")
    same(c.manifest()["west"]["folder"], west["folder"], "folder of the source that was kept")


def refresh_without_age(c):
    c.put("plain.geojsonl", lines(village(OWNHAM, "Plainham", 1)))
    c.write(c.osm(), c.geojson("plain", f'url = "{c.url("plain.geojsonl")}"'))
    good(c.prepare())
    start = len(c.requests())
    good(c.prepare("--refresh"))
    same(c.requests(start), [("plain.geojsonl", 200), ("west.osm.pbf", 304)], "requests")


def rules_without_network(c):
    c.full()
    start = len(c.requests())
    points = [KANDRU, NEAR_KANDRU, BETWEEN]
    same(c.localities(*points), ["Kandru", "Kandru", "Ordella"], "localities before")
    for what, parts, expected in [
        ("order", [c.osm(), c.geonames(), c.places()], ["Kandru", "Kandru", "Geonna"]),
        ("distance", [c.osm(), c.places("max_distance_km = 1"), c.geonames()], ["Kandru", None, "Ordella"]),
        ("name pattern", [c.osm(), c.places("skip_names = ['^kandru$']"), c.geonames()], [None, None, "Ordella"]),
    ]:
        c.write(*parts)
        good(c.build(**OFFLINE))
        same(c.localities(*points), expected, f"localities after another {what}")
    # The whole run of the image does the same.
    c.write(c.osm(), c.places(), c.geonames(), languages=("en", "de"))
    out = good(c.script(WAYPOST_REGION=c.region, **OFFLINE))
    check("nothing to download" in out, f"the run does not say so:\n{out}")
    same(c.localities((*ROAD, "de"), KANDRU), ["Teststadt", "Kandru"], "localities after another language")
    same(c.requests(start), [], "requests")


def old_settings(c):
    """The settings of 0.3.1 give the answers of a region file with the same sources."""
    points = [ROAD, (*ROAD, "de"), EAST_ROAD, KANDRU, TWINHAM, FERNWICK, BETWEEN]
    c.write(c.osm(), c.osm("east.osm.pbf"), c.places(), c.geonames(), languages=("en", "de"))
    good(c.script(WAYPOST_REGION=c.region))
    expected = c.ask(*points)
    same([a["address"].get("locality") for a in expected],
         ["Testville", "Teststadt", "Eastville", "Kandru", "Twinham", "Fernwick", "Ordella"], "localities")

    old = Case(c.job, c.name + "-old")
    sources = old.region.with_name("sources.toml")
    sources.write_text(old.places() + "\n" + old.geonames(), encoding="utf-8")
    settings = {"PBF_URLS": f"{old.url('west.osm.pbf')} {old.url('east.osm.pbf')}",
                "WAYPOST_LANGS": "en,de", "SOURCES": sources}
    good(old.script(**settings))
    same(old.ask(*points), expected, "answers")
    check(not (old.db / "manifest.json").exists(), "the database of a run with old settings is still there")
    text = Path(f"{old.index}.settings").read_text(encoding="utf-8")
    check(re.fullmatch(r"[0-9a-f]{64}\s*", text), f"the settings file holds more than the id: {text}")
    start = len(old.requests())
    out = good(old.script(**settings))
    check("index is up to date" in out, f"the second run was not skipped:\n{out}")
    same(old.requests(start), [], "requests of the second run")
    # A failed build leaves the database. A later run must not build from this old data.
    old.index.unlink()
    (old.dir / "file").write_text("", encoding="utf-8")
    bad(old.script(**settings, INDEX_OUT=old.dir / "file" / "waypost.wpi"))
    same(len(old.features("places")), 3, "records that the failed run left")
    old.put_places(PLACES[:2], OLD_DATE + DAY)
    good(old.script(**settings))
    same(old.localities(BETWEEN), ["Geonna"], "locality from the newer data")


def landmarks_full(c):
    c.put_facilities(lines(*FACILITIES), 1)
    c.write(c.osm(), c.places(), c.facilities())
    good(c.prepare())
    good(c.build())


# Each point, and its landmark. The clinic near Kandru has a general name: it
# counts at the third point, and not at the fourth, which is outside Kandru.
LANDMARK_AT = [
    (ROAD, "Acme petrol pump"),
    (KANDRU, "Kandru Clinic"),
    (NEAR_KANDRU, "Clinic"),
    ((9.9385, 9.92), None),
    (OWNHAM, "Ownham fuel"),
    (TWINHAM, None),
    (FERNWICK, None),
    # Nearer to "Other fuel", which goes because OSM has a fuel station there.
    ((10.004, 10.0025), "Acme petrol pump"),
]


def landmark_names(answers):
    return [a.get("landmark", {}).get("name") for a in answers]


def landmarks(c):
    landmarks_full(c)
    points, names = [p for p, _ in LANDMARK_AT], [name for _, name in LANDMARK_AT]
    plain, found = c.ask(*points), c.ask(*points, more="&landmark=all")
    check(not any("landmark" in a for a in plain), f"a landmark that nobody asked for: {plain}")
    same(landmark_names(found), names, "landmarks")
    first = dict(found[0]["landmark"])
    check(210 < first.pop("distance_m") < 225, f"distance: {found[0]}")
    same(first, {"name": "Acme petrol pump", "class": "fuel", "dataset": "osm"}, "landmark of OSM")
    same((found[1]["landmark"]["class"], found[1]["landmark"]["dataset"]), ("hospital", "facilities"),
         "landmark of the other source")
    same([{k: v for k, v in a.items() if k != "landmark"} for a in found], plain, "the other fields")
    # The hospital is 610 m away: its class has two entries with different distances.
    hospital = c.ask(ROAD, OWNHAM, more="&landmark=hospital")
    same(landmark_names(hospital), ["Testville General Hospital", None], "hospitals")
    same(landmark_names(c.ask(ROAD, more="&landmark=fuel,hospital")), names[:1], "both classes")
    same(landmark_names(c.ask(ROAD, more="&landmark=all&admin_only=true")), [None], "areas only")
    for value in ("", "bank", "fuel,bank", "FUEL"):
        error = c.ask(ROAD, more=f"&landmark={value}")[0].get("error", "")
        check('"fuel"' in error and '"hospital"' in error, f"landmark={value!r}: {error!r}")

    server = c.serve()
    info = json.loads(get(server.url("/v1/info"))[1])["landmarks"]
    same([(k["name"], k["max_distance_m"]) for k in info["classes"]],
         [("hospital", 1000.0), ("hospital", 600.0), ("fuel", 500.0)], "classes in /v1/info")
    same(info["sources"], [{"name": "facilities", "attribution": "Invented facilities"}], "sources in /v1/info")

    def batch(**more):
        body = {"points": [{"lat": lat, "lon": lon} for lat, lon in points], **more}
        request = urllib.request.Request(server.url("/v1/reverse/batch"), json.dumps(body).encode(),
                                         {"content-type": "application/json"})
        with urllib.request.urlopen(request, timeout=10) as r:
            return json.load(r)["results"]

    same(batch(), plain, "batch")
    same(batch(landmark="all"), found, "batch with landmarks")
    try:
        batch(landmark="bank")
        raise Failed("a batch with an unknown class has no error")
    except urllib.error.HTTPError as e:
        same(e.code, 400, "status for an unknown class")
    # The older contract has no landmarks.
    old = get(server.url(f"/reverse?lat={ROAD[0]}&lon={ROAD[1]}&landmark=all"))[1]
    check("Test Road" in old and "landmark" not in old, f"legacy answer: {old}")
    server.stop()


def landmark_rules_without_network(c):
    landmarks_full(c)
    start = len(c.requests())
    rules = c.facilities()
    asked = lambda: landmark_names(c.ask(ROAD, KANDRU, more="&landmark=all"))
    for what, old, new, expected in [
        ("distance", "max_distance_km = 0.5", "max_distance_km = 0.1", ["Testville General Hospital", "Kandru Clinic"]),
        ("name", "'Acme petrol pump'", "'Acme'", ["Acme", "Kandru Clinic"]),
        ("name pattern", "'^dr\\b'", "'^kandru'", ["Acme petrol pump", None]),
        # Now OSM has no fuel station, so the one of the other source stays.
        ("tag", '"amenity=fuel"', '"shop=gas"', ["Other fuel", "Kandru Clinic"]),
    ]:
        check(old in rules, f"no {old} in the rules")
        c.write(c.osm(), c.places(), rules.replace(old, new))
        good(c.build(**OFFLINE))
        same(asked(), expected, f"landmarks after another {what}")
    # Without the rules there is nothing to find, and no class to ask for.
    c.write(c.osm(), c.places())
    good(c.build(**OFFLINE))
    same(asked(), [None, None], "landmarks of an index without them")
    check("error" in c.ask(ROAD, more="&landmark=fuel")[0], "no error for a class of an index without landmarks")
    same(c.requests(start), [], "requests")


def landmark_mistakes(c):
    landmarks_full(c)
    before, rules = c.state(), c.facilities()
    for old, new, parts in [
        ("osm_name", "osm_names", ["class \"fuel\"", "osm_names"]),
        ('"amenity=fuel"', '"surface=paved"', ["class \"fuel\"", "does not hold surface=paved"]),
        ('name = "fuel"', 'name = "all"', ["class \"all\""]),
        ('{ class = "fuel"', '{ class = "bank"', ["source \"facilities\"", "bank"]),
    ]:
        check(old in rules, f"no {old} in the rules")
        c.write(c.osm(), c.places(), rules.replace(old, new))
        bad(c.build(), *parts)
    # Landmarks need a region file.
    sources = c.dir / "sources.toml"
    for text in (rules, rules.split("[landmarks]")[0]):
        sources.write_text(text, encoding="utf-8")
        bad(c.script(PBF_URLS=c.url("west.osm.pbf"), SOURCES=sources), "region file")
    same(c.state(), before, "database and index")


def broken_landmark_source(c):
    landmarks_full(c)
    before = c.state()
    run = lambda: c.script(WAYPOST_REGION=c.region, REBUILD=1)
    school = lines(village(FERNWICK, "Fernwick school", 5))
    for version, body in enumerate([b"", b"<html></html>\n", b'{"error": "not found"}\n', school], 2):
        c.put_facilities(body, version)
        bad(run(), "facilities")
        same(c.state(), before, f"database and index after the source {body}")
    # Rules that leave no record: the build fails, and the index stays.
    index = c.index.read_bytes()
    rules = c.facilities().replace("match = 'clinic'", "match = 'bank'").replace("match = 'fuel'", "match = 'bank'")
    c.write(c.osm(), c.places(), rules)
    bad(c.build(), "facilities", "no usable record")
    check(c.index.read_bytes() == index, "the failed build changed the index")


def older_database(c):
    """A database without the landmark files is made again, and never read."""
    c.full()
    manifest = c.db / "manifest.json"
    text = manifest.read_text(encoding="utf-8")
    old = text.replace('"format": 2', '"format": 1')
    check(old != text, f"no format in {text}")
    manifest.write_text(old, encoding="utf-8")
    bad(c.build(), "format 1", "format 2")
    start = len(c.requests())
    out = good(c.prepare())
    check("format 1" in out and "format 2" in out, f"the run does not say why:\n{out}")
    same(c.requests(start), [("XA.zip", 200), ("places.geojsonl.7z", 200), ("west.osm.pbf", 200)], "requests")
    good(c.build())
    same(c.localities(KANDRU), ["Kandru"], "locality")


def show(c):
    c.full()
    out = good(c.run(c.command("show"), c.settings()))
    manifest = c.manifest()
    same(manifest["places"]["records"], 3, "records of places")
    same(manifest["west"]["data_date"], "2026-12-01T10:00:00Z", "date of the extract")
    for name, entry in manifest.items():
        check(entry["bytes"] > 0, f"{name} has no size")
        line = next((line for line in out.splitlines() if re.search(rf"\b{name}\b", line)), "")
        parts = [str(entry["records"]), "127.0.0.1"]
        parts += ["2026-12-01"] if name == "west" else [f"Invented {name}"]
        for part in parts:
            check(part in line, f"the line of {name} does not show {part!r}:\n{out}")
        check(re.search(r"\d ?([kKMG]i?)?B\b", line), f"the line of {name} shows no size:\n{out}")
        check(re.search(r"\b20\d\d-\d\d-\d\d", line), f"the line of {name} shows no date:\n{out}")


def secrets_in_errors(c):
    """Mistakes on the lines of an address with a key. The search comes after all scenarios."""
    url = c.url("west.osm.pbf")
    for text, part in [
        (f'[[osm]]\nurl = "{url}\n', "line "),
        (f'[[osm]]\nurl = "{url}"\nulr = "{url}"\n', "ulr"),
        (f'[[osm]]\nurl = "{url}"\nfile = "{url}"\n', "file"),
    ]:
        c.region.write_text(text, encoding="utf-8")
        bad(c.prepare(), part)
        bad(c.script(WAYPOST_REGION=c.region), part)
    # curl reads brackets as a pattern, and shows the address when it is a wrong one.
    query = f"key={KEY}&data=[out:json]"
    c.put("query.geojsonl", lines(village(OWNHAM, "Ownham", 1)), query=query, login=LOGIN)
    c.write(c.osm(), c.geojson("query", f'url = "{c.url("query.geojsonl")}"'))
    good(c.prepare())
    c.put("query.geojsonl", b"", query=query, login="reader:another")
    bad(c.prepare("--refresh"), "query")
    c.write(c.osm(), c.places(), c.geonames())
    # The server refuses the password, then has no such file.
    c.put("XA.zip", b"", login="reader:another")
    bad(c.prepare(), "geonames")
    del c.job.site.pages[f"/{c.name}/XA.zip"]
    bad(c.prepare(), "geonames")
    found = [path for case in c.job.cases for path in case.leaks()]
    check(not found, f"a key or a password is in {found}")


SCENARIOS = [
    ("FR-REG-1.1", one_region_file),
    ("FR-REG-1.2", two_extracts),
    ("FR-REG-2.1", own_file),
    ("FR-REG-2.2", own_file_missing),
    ("FR-REG-2.3", own_file_changed),
    ("FR-REG-3.1", both_records),
    ("FR-REG-3.2", broken_source),
    ("FR-REG-3.3", codes_and_names),
    ("FR-REG-3.4", second_run),
    ("FR-REG-3.5", source_removed),
    ("FR-REG-4.1", nothing_changed),
    ("FR-REG-4.2", source_added),
    ("FR-REG-4.3", refresh),
    ("FR-REG-4.4", refresh_without_age),
    ("FR-REG-5.1", rules_without_network),
    ("FR-REG-8.1", old_settings),
    ("FR-REG-9.1", show),
    ("WP-25-landmarks", landmarks),
    ("WP-25-rules", landmark_rules_without_network),
    ("WP-25-mistakes", landmark_mistakes),
    ("WP-25-broken-source", broken_landmark_source),
    ("WP-25-older-database", older_database),
    # Last: it searches what all the scenarios left.
    ("NFR-REG-2", secrets_in_errors),
]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    args = ap.parse_args()
    job = Job(args)
    failed = []
    try:
        job.start()
        for id_, scenario in SCENARIOS:
            try:
                scenario(Case(job, id_))
                print(f"{id_} ok", flush=True)
            except Exception as e:  # one broken scenario must not hide the others
                failed.append(id_)
                print(f"{id_} FAILED: {type(e).__name__}: {e}", flush=True)
    except Failed as e:
        failed.append("start")
        print(f"FAILED: {e}", file=sys.stderr)
    finally:
        job.stop()
        shutil.rmtree(job.tmp, ignore_errors=True)
    if failed:
        print(f"{len(failed)} failed: {', '.join(failed)}", file=sys.stderr)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
