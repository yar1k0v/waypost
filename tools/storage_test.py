"""Job `storage`: the real script and binaries against an S3-compatible server.

Needs osmium-tool, curl, a running storage and its credentials in the
environment (AWS_ENDPOINT_URL, AWS_ALLOW_HTTP, AWS_ACCESS_KEY_ID,
AWS_SECRET_ACCESS_KEY, AWS_REGION; a bucket named `waypost`).

Usage:
  python3 tools/storage_test.py --bin target/debug --small-dir /small [--logs DIR]

--bin        folder with waypost-builder and waypost-server
--small-dir  an empty folder on a disk of 4 KB (scenario FR-IDX-2.6; the test puts a 1-byte file in it)
--logs       keep logs and answers here (default: a temporary folder)

Writes an invented OSM extract (one country area, one town, one named road,
one house), serves it over HTTP, then runs the scenarios in this order:
1.1, 1.4, 1.2, two more publishes, 2.1, 2.2, 2.4, 2.5, 2.6, 5.1, 6.1 (a fourth
version), 7.1 (proved by 1.1 and 2.1, no check of its own).
Prints one line per ID and exits 1 at the first failure. Servers started
here are stopped at the end, always.
"""
import argparse
import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EXE = ".exe" if os.name == "nt" else ""
# The format folder of the index in the storage and on the disk.
FORMAT_DIR = "v4"

# Invented data: a square country, a town, one road, one house.
OSM = """<?xml version='1.0' encoding='UTF-8'?>
<osm version="0.6" generator="storage_test">
  <node id="1" version="1" lat="9.90" lon="9.90"/>
  <node id="2" version="1" lat="9.90" lon="10.10"/>
  <node id="3" version="1" lat="10.10" lon="10.10"/>
  <node id="4" version="1" lat="10.10" lon="9.90"/>
  <way id="1" version="1">
    <nd ref="1"/><nd ref="2"/><nd ref="3"/><nd ref="4"/><nd ref="1"/>
  </way>
  <relation id="1" version="1">
    <member type="way" ref="1" role="outer"/>
    <tag k="type" v="boundary"/>
    <tag k="boundary" v="administrative"/>
    <tag k="admin_level" v="2"/>
    <tag k="name" v="Testland"/>
    <tag k="ISO3166-1:alpha2" v="ZZ"/>
  </relation>
  <node id="10" version="1" lat="10.0" lon="10.0">
    <tag k="place" v="town"/>
    <tag k="name" v="Testville"/>
  </node>
  <node id="20" version="1" lat="10.0010" lon="10.0000"/>
  <node id="21" version="1" lat="10.0010" lon="10.0050"/>
  <way id="2" version="1">
    <nd ref="20"/><nd ref="21"/>
    <tag k="highway" v="residential"/>
    <tag k="name" v="Test Road"/>
  </way>
  <node id="30" version="1" lat="10.0012" lon="10.0025">
    <tag k="addr:housenumber" v="5"/>
    <tag k="addr:street" v="Test Road"/>
  </node>
</osm>
"""
POINTS = [(10.00105, 10.0025), (10.0011, 10.0010), (10.0009, 10.0040), (10.0, 10.0), (10.05, 10.05)]


class Failed(Exception):
    pass


def check(cond, message):
    if not cond:
        raise Failed(message)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def get(url, timeout=10):
    with urllib.request.urlopen(url, timeout=timeout) as r:
        return r.status, r.read().decode()


class Job:
    def __init__(self, args):
        self.bin = Path(args.bin).resolve()
        self.small = Path(args.small_dir)
        self.tmp = Path(tempfile.mkdtemp(prefix="wp-storage-"))
        self.logs = Path(args.logs) if args.logs else self.tmp / "logs"
        self.logs.mkdir(parents=True, exist_ok=True)
        self.procs = []
        self.http = None
        # Own prefix, so a storage that is reused does not disturb the run.
        self.address = f"s3://waypost/job-{uuid.uuid4().hex[:12]}"
        self.versions = {}
        for key in ("AWS_ENDPOINT_URL", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"):
            check(os.environ.get(key), f"{key} is not set")
        scripts = self.tmp / "scripts"
        scripts.mkdir()
        for name in ("prep.sh", "build-index.sh"):
            shutil.copy(REPO / "scripts" / name, scripts / name)
            (scripts / name).chmod(0o755)
        self.scripts = scripts

    # --- environment -----------------------------------------------------
    def env(self, **extra):
        env = {k: v for k, v in os.environ.items() if not k.startswith("WAYPOST_")}
        env["PATH"] = os.pathsep.join([str(self.bin), str(self.scripts), env.get("PATH", "")])
        env.update(extra)
        return env

    def builder(self, *args, **extra):
        env = self.env(WAYPOST_STORAGE=self.address, **extra)
        return subprocess.run([str(self.bin / f"waypost-builder{EXE}"), *args], env=env,
                              capture_output=True, text=True, timeout=120)

    def latest(self):
        """(version, settings_id) of the latest stored version, or None."""
        r = self.builder("--print-published")
        check(r.returncode == 0, f"--print-published failed: {r.stderr.strip()}")
        parts = r.stdout.split()
        return tuple(parts) if parts else None

    def script(self, url, rebuild=False):
        env = self.env(
            WAYPOST_STORAGE=self.address,
            PBF_URLS=url,
            WAYPOST_LANGS="en",
            INDEX_OUT=str(self.tmp / "builder" / "waypost.wpi"),
            WORK_DIR=str(self.tmp / "work"),
            REBUILD="1" if rebuild else "0",
        )
        r = subprocess.run(["sh", str(self.scripts / "build-index.sh")], env=env,
                           capture_output=True, text=True, timeout=300)
        self.save(f"script-{len(list(self.logs.glob('script-*')))}.log", r.stdout + r.stderr)
        return r

    def save(self, name, text):
        (self.logs / name).write_text(text, encoding="utf-8")

    # --- servers ---------------------------------------------------------
    def server(self, name, folder, storage=True, endpoint=None, version=None):
        port = free_port()
        env = self.env(WAYPOST_INDEX=str(folder / "waypost.wpi"))
        if storage:
            env["WAYPOST_STORAGE"] = self.address
        if endpoint:
            env["AWS_ENDPOINT_URL"] = endpoint
        if version:
            env["WAYPOST_INDEX_VERSION"] = version
        log = open(self.logs / f"server-{name}.log", "w", encoding="utf-8")
        proc = subprocess.Popen([str(self.bin / f"waypost-server{EXE}"), "--listen", f"127.0.0.1:{port}"],
                                env=env, stdout=log, stderr=subprocess.STDOUT)
        server = Server(proc, port, self.logs / f"server-{name}.log", log)
        self.procs.append(server)
        return server

    def stop_all(self):
        for s in self.procs:
            s.stop()
        if self.http:
            self.http.shutdown()

    # --- the extract -----------------------------------------------------
    def extract(self):
        site = self.tmp / "site"
        site.mkdir()
        (site / "test.osm").write_text(OSM, encoding="utf-8")
        r = subprocess.run(["osmium", "cat", str(site / "test.osm"), "-o", str(site / "test.osm.pbf"), "--overwrite"],
                           capture_output=True, text=True)
        check(r.returncode == 0, f"osmium cat failed: {r.stderr}")

        class Quiet(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *a, **k):
                super().__init__(*a, directory=str(site), **k)

            def log_message(self, *a):
                pass

        self.http = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Quiet)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        return f"http://127.0.0.1:{self.http.server_address[1]}"


class Server:
    def __init__(self, proc, port, log_path, log):
        self.proc, self.port, self.log_path, self.log = proc, port, log_path, log

    def url(self, path):
        return f"http://127.0.0.1:{self.port}{path}"

    def text(self):
        self.log.flush()
        return self.log_path.read_text(encoding="utf-8")

    def wait_ready(self, timeout=120):
        end = time.time() + timeout
        while time.time() < end:
            check(self.proc.poll() is None, f"server stopped (code {self.proc.returncode}):\n{self.text()}")
            try:
                if get(self.url("/readyz"), 2)[0] == 200:
                    return
            except (urllib.error.URLError, OSError):
                pass
            time.sleep(0.3)
        raise Failed(f"server not ready in {timeout}s:\n{self.text()}")

    def wait_exit(self, timeout=120):
        """Exit code; it must come without a single 200 from /readyz."""
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None:
                return self.proc.returncode
            try:
                check(get(self.url("/readyz"), 2)[0] != 200, "server reported ready")
            except (urllib.error.URLError, OSError):
                pass
            time.sleep(0.3)
        raise Failed(f"server did not stop in {timeout}s:\n{self.text()}")

    def answers(self):
        out = []
        for lat, lon in POINTS:
            out.append(json.loads(get(self.url(f"/v1/reverse?lat={lat}&lon={lon}"))[1]))
        return out

    def info(self):
        return json.loads(get(self.url("/v1/info"))[1])

    def stop(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.log.close()


def run(job):
    base = job.extract()
    good = f"{base}/test.osm.pbf"
    ok = lambda id_: print(f"{id_} ok", flush=True)

    # The storage may need a moment to start.
    end = time.time() + 90
    while True:
        try:
            r = job.builder("--print-published")
            if r.returncode == 0:
                break
            err = r.stderr.strip()
        except subprocess.TimeoutExpired:
            err = "timeout"
        check(time.time() < end, f"storage does not answer: {err}")
        time.sleep(2)
    check(job.latest() is None, "the storage prefix is not empty")

    # FR-IDX-1.1: the run publishes, the new version is the latest.
    r = job.script(good)
    check(r.returncode == 0, f"1.1: script failed:\n{r.stdout}{r.stderr}")
    published = [l.split()[-1] for l in r.stdout.splitlines() if l.startswith("published version ")]
    check(len(published) == 1, f"1.1: no 'published version' line:\n{r.stdout}")
    v1 = published[0]
    latest = job.latest()
    check(latest and latest[0] == v1, f"1.1: latest is {latest}, published {v1}")
    ok("FR-IDX-1.1")

    # FR-IDX-1.4: same settings, same stored version: no build, says so.
    r = job.script(good)
    check(r.returncode == 0, f"1.4: script failed:\n{r.stdout}{r.stderr}")
    check(f"storage is up to date: version {v1}" in r.stdout, f"1.4: not skipped:\n{r.stdout}")
    check("download" not in r.stdout and job.latest()[0] == v1, "1.4: it built or published again")
    ok("FR-IDX-1.4")

    # FR-IDX-1.2: a failed build ends in an error, the latest stays.
    r = job.script(f"{base}/missing.osm.pbf")
    check(r.returncode != 0, "1.2: the script did not fail")
    check(job.latest()[0] == v1, "1.2: the latest version changed")
    ok("FR-IDX-1.2")

    # Two more versions, at least one second apart (names have seconds).
    versions = [v1]
    for _ in range(2):
        time.sleep(1.2)
        r = job.script(good, rebuild=True)
        check(r.returncode == 0, f"publish failed:\n{r.stdout}{r.stderr}")
        versions.append([l.split()[-1] for l in r.stdout.splitlines() if l.startswith("published version ")][0])
    check(versions == sorted(versions) and len(set(versions)) == 3, f"versions {versions}")
    v_old, v_new = versions[0], versions[-1]
    check(job.latest()[0] == v_new, "the newest version is not the latest")
    local_answers = None

    # FR-IDX-2.1 (and NFR-IDX-3): empty disk, download, answers as from the local file.
    disk = job.tmp / "server1"
    disk.mkdir()
    s1 = job.server("download", disk)
    s1.wait_ready()
    log = s1.text()
    check(f"index version {v_new}: " in log and "downloaded in" in log and "loaded in" in log,
          f"2.1: start log lacks version, download and load:\n{log}")
    check(s1.info().get("index_version") == v_new, "2.1: /v1/info has no index_version")
    downloaded = s1.answers()
    # The invented road and town, in the `address` of the answers (docs/api.md).
    places = [list(a.get("address", {}).values()) for a in downloaded]
    check(any("Test Road" in v for v in places), f"2.1: the road is in no answer: {downloaded}")
    check(any("Testville" in v for v in places), f"2.1: the town is in no answer: {downloaded}")
    local = job.server("local", job.tmp / "builder", storage=False)
    local.wait_ready()
    local_answers = local.answers()
    check("index_version" not in local.info(), "4.1: index_version without a storage")
    local.stop()
    check(local_answers == downloaded, f"3: answers differ\nlocal {local_answers}\ndownloaded {downloaded}")
    ok("FR-IDX-2.1")

    # FR-IDX-2.2: the disk holds the latest version: no download.
    s1.stop()
    s2 = job.server("again", disk)
    s2.wait_ready()
    log = s2.text()
    check(f"index version {v_new}: " in log and "already on disk" in log and "downloaded" not in log,
          f"2.2: downloaded again:\n{log}")
    check(sorted(p.name for p in (disk / FORMAT_DIR).iterdir()) == [f"{v_new}.wpi"], "2.2: other files on the disk")
    ok("FR-IDX-2.2")

    # FR-IDX-2.4: no answer from the storage, an earlier download on the disk.
    s2.stop()
    s3 = job.server("fallback", disk, endpoint="http://127.0.0.1:1")
    s3.wait_ready()
    log = s3.text()
    check("warning: storage gives no answer" in log and f"serving version {v_new} from disk" in log,
          f"2.4: no warning with the version:\n{log}")
    check(s3.answers() == downloaded, "2.4: other answers")
    ok("FR-IDX-2.4")
    s3.stop()

    # FR-IDX-2.5: no answer, empty disk: never ready, the log says why.
    empty = job.tmp / "server-empty"
    empty.mkdir()
    s4 = job.server("no-answer", empty, endpoint="http://127.0.0.1:1")
    code = s4.wait_exit()
    check(code == 1 and "cannot get the index" in s4.text(), f"2.5: code {code}\n{s4.text()}")
    ok("FR-IDX-2.5")

    # FR-IDX-2.6: the disk is smaller than the index: never ready, the log names the bytes.
    # A file with another name takes the first block of the 4 KB disk, so less
    # than the index is free. The server must not touch it.
    other = job.small / "other-file"
    other.write_bytes(b"x")
    size = (job.tmp / "builder" / "waypost.wpi").stat().st_size
    check(size > shutil.disk_usage(job.small).free, f"2.6: the index ({size} bytes) fits on the small disk")
    s5 = job.server("small", job.small)
    code = s5.wait_exit()
    log = s5.text()
    check(code == 1 and f"needs {size} bytes" in log and "are free" in log, f"2.6: code {code}\n{log}")
    check(other.read_bytes() == b"x", "2.6: the file with another name was changed or removed")
    ok("FR-IDX-2.6")

    # FR-IDX-5.1: the oldest of three versions is chosen, on the folder that
    # already holds the newer download: served, shown in /v1/info, and only the
    # chosen version is left on the disk (the server removes the others once ready).
    check([p.name for p in (disk / FORMAT_DIR).iterdir()] == [f"{v_new}.wpi"], "5.1: the disk is not as expected")
    s6 = job.server("chosen", disk, version=v_old)
    s6.wait_ready()
    check(s6.info().get("index_version") == v_old, f"5.1: info shows {s6.info().get('index_version')}")
    check(f"index version {v_old}: " in s6.text(), "5.1: log names another version")
    end = time.time() + 15
    left = []
    while time.time() < end:
        left = sorted(p.name for p in (disk / FORMAT_DIR).iterdir())
        if left == [f"{v_old}.wpi"]:
            break
        time.sleep(0.3)
    check(left == [f"{v_old}.wpi"], f"5.1: the disk holds {left}, not only the chosen version")
    s6.stop()
    ok("FR-IDX-5.1")

    # FR-IDX-6.1: a fourth version (keep 3) removes the oldest from the storage:
    # a server that chooses it stops and names it, also on an empty disk.
    time.sleep(1.2)
    r = job.script(good, rebuild=True)
    check(r.returncode == 0, f"6.1: publish failed:\n{r.stdout}{r.stderr}")
    v_fourth = [l.split()[-1] for l in r.stdout.splitlines() if l.startswith("published version ")][0]
    check(job.latest()[0] == v_fourth and v_fourth > v_new, "6.1: the fourth version is not the latest")
    # The clean-up deletes the info file, then the index file, and warns on stderr
    # for each delete that fails: no warning means the .wpi of the removed version is gone too.
    check("warning" not in r.stderr and v_old not in r.stderr,
          f"6.1: the clean-up of {v_old} gave a warning:\n{r.stderr}")
    gone = job.tmp / "server-gone"
    gone.mkdir()
    s7 = job.server("gone", gone, version=v_old)
    code = s7.wait_exit()
    log = s7.text()
    check(code == 1 and v_old in log and "not in the storage" in log, f"6.1: code {code}\n{log}")
    check(not list((gone / FORMAT_DIR).glob("*.wpi")), "6.1: a file was downloaded for the removed version")
    ok("FR-IDX-6.1")

    # FR-IDX-7.1 has no check of its own: 1.1 and 2.1 ran on this storage, which is
    # not Amazon's (its own AWS_ENDPOINT_URL, checked at the start).
    print("FR-IDX-7.1 proved by FR-IDX-1.1 and FR-IDX-2.1", flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--small-dir", required=True)
    ap.add_argument("--logs")
    args = ap.parse_args()
    job = Job(args)
    try:
        run(job)
    except Failed as e:
        print(f"FAILED: {e}", file=sys.stderr)
        return 1
    finally:
        job.stop_all()
        shutil.rmtree(job.tmp / "work", ignore_errors=True)
        if not args.logs:
            shutil.rmtree(job.tmp, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
