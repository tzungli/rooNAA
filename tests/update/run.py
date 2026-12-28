#!/usr/bin/env python3
"""Updates from a pretend GitHub: python3 tests/update/run.py <roona>

Needs openssl 3. The program runs on this computer, so nothing restarts; what happens after an
installation is decided in src/update.rs (`decide`) and has unit tests."""
import hashlib, http.server, json, os, re, struct, subprocess, sys, tempfile, threading, time, urllib.request, zlib

program = open(sys.argv[1], "rb").read()
own = re.search(rb"ROONAA-VERSION=(\d+)\.(\d+)\.(\d+);", program)
major, minor, last = map(int, own.groups())
mine = f"{major}.{minor}.{last}"
newer, newest = f"{major}.{minor}.{last + 1}", f"{major}.{minor}.{last + 2}"
older = f"{major}.{minor}.{last - 1}" if last else f"{major}.{minor - 1}.9"
tmp = tempfile.mkdtemp()
WEB, HUB = 18080, 18081


def ssl(*a, **k):
    return subprocess.run(["openssl", *a], check=True, capture_output=True, **k).stdout


def make_key(name):
    ssl("genpkey", "-algorithm", "ed25519", "-out", f"{tmp}/{name}")
    return ssl("pkey", "-in", f"{tmp}/{name}", "-pubout", "-outform", "DER")[-32:].hex()


KEY = make_key("key")
make_key("other")


def pack(p):
    return b"ROONA-UPDATE-1\n\0" + struct.pack("<II", len(p), zlib.crc32(p)) + p


def as_version(v):
    old, new = own[0], f"ROONAA-VERSION={v};".encode()
    assert len(old) == len(new), "raise the version so that all have the same length"
    return program.replace(old, new)


def describe(v, file, key="key"):
    text = f"ROONAA-RELEASE-1\nversion {v}\nsize {len(file)}\nsha256 {hashlib.sha256(file).hexdigest()}\n"
    open(f"{tmp}/text", "w").write(text)
    return (text + "signature " + ssl("pkeyutl", "-sign", "-rawin", "-inkey", f"{tmp}/{key}", "-in", f"{tmp}/text").hex() + "\n").encode()


class Hub(http.server.BaseHTTPRequestHandler):
    files, seen, cut, slow = {}, [], None, 0

    def do_GET(self):
        Hub.seen.append((self.path, dict(self.headers)))
        if not self.path.startswith("/files"):
            data = Hub.files.get(self.path)
            self.send_response(302 if data else 404)
            self.send_header("Location", f"http://127.0.0.1:{HUB}/files{self.path}")
            self.send_header("Content-Length", "0")
            return self.end_headers()
        data = Hub.files[self.path[6:]]
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            for i in range(0, len(data[:Hub.cut]), 1 << 18):
                self.wfile.write(data[:Hub.cut][i:i + (1 << 18)])
                time.sleep(Hub.slow)
        except OSError:
            pass

    def log_message(self, *a):
        pass


def release(v, file, text=None):
    Hub.files = {"/latest/download/rooNAA-update.txt": text or describe(v, file), f"/download/v{v}/rooNAA-{v}.roona": file}


class Device:
    def __init__(self, haste="1", settings=None, record=None, key=KEY):
        self.dir = tempfile.mkdtemp(dir=tmp)
        for name, v in (("roona.json", settings), ("update.json", record)):
            if v is not None:
                json.dump(v, open(f"{self.dir}/{name}", "w"))
        env = dict(os.environ, ROONA_PORT="39850", ROONA_WEB_PORT=str(WEB), ROONA_DATA=self.dir, ROONA_UPDATE_KEY=f"ROONAA-KEY={key};",
                   ROONA_UPDATE_URL=f"http://127.0.0.1:{HUB}", ROONA_UPDATE_HASTE=haste)
        self.p = subprocess.Popen([sys.argv[1]], env=env, stderr=open(f"{self.dir}/log", "w"))
        for _ in range(100):
            try:
                return void(self.status())
            except OSError:
                time.sleep(0.05)
        raise SystemExit("the program does not start")

    def __enter__(self):
        Hub.seen, Hub.cut, Hub.slow = [], None, 0
        return self

    def __exit__(self, *a):
        self.p.kill()
        self.p.wait()

    def status(self):
        return json.load(urllib.request.urlopen(f"http://127.0.0.1:{WEB}/api/status"))["update"]

    def post(self, path, data=b""):
        r = urllib.request.Request(f"http://127.0.0.1:{WEB}/api/{path}", data=data, headers={"X-RooNA": "1"})
        try:
            return json.load(urllib.request.urlopen(r))
        except urllib.error.HTTPError as e:
            return json.load(e)

    def settled(self, most=40):
        end = time.time() + most
        while time.time() < end:
            s = self.status()
            if s["phase"] == "idle":
                return s
            time.sleep(0.1)
        raise SystemExit(f"does not settle: {s}")

    def check(self):
        self.post("update/check")
        return self.settled()

    def install(self):
        r = self.post("update/install")
        return self.settled()["error"] if r["ok"] else r["error"]

    def card(self, name):
        try:
            return open(f"{self.dir}/{name}", "rb").read()
        except OSError:
            return None

    def record(self):
        return json.loads(self.card("update.json") or b"{}")


def void(_):
    return None


def expect(what, got, want):
    print("ok  " if got == want else "BAD ", what, "" if got == want else f"\n     {got!r}\n     {want!r}")
    if got != want:
        expect.bad = True


expect.bad = False
server = http.server.ThreadingHTTPServer(("127.0.0.1", HUB), Hub)
server.daemon_threads = True
threading.Thread(target=server.serve_forever, daemon=True).start()
good = pack(as_version(newer))

with Device() as d:
    expect("no release yet", d.check()["error"], "no_release")
    expect("nothing to install", d.install(), "nothing")
    release(newer, good)
    Hub.seen = []
    s = d.check()
    expect("a new version is found", (s["available"], s["error"]), (newer, None))
    expect("nothing about the user is sent", {k for _, h in Hub.seen for k in h}, {"Host", "User-Agent", "Accept", "Connection"})
    expect("only the description was fetched", len(Hub.seen), 2)
    for what, change in {
        "another file of the same length": lambda: release(newer, good[:-1] + b"x", describe(newer, good)),
        "another length": lambda: release(newer, good + b"x", describe(newer, good)),
        "signed, but another version inside": lambda: release(newer, pack(as_version(newest))),
    }.items():
        change()
        d.check()
        expect(what, (d.install(), d.card("roona.bin")), ("signature", None))
    release(newer, good, describe(newer, good, "other"))
    expect("signed by somebody else", d.check()["error"], "signature")
    release(newer, good, describe(newer, good).replace(newer.encode(), newest.encode()))
    expect("changed after it was signed", d.check()["error"], "signature")
    for v in (older, mine):
        release(v, pack(as_version(v)))
        s = d.check()
        expect(f"version {v} is not offered", (s["available"], s["error"]), (None, None))
    release(newer, good)
    Hub.cut = len(good) // 2
    d.check()
    expect("the connection breaks off", (d.install(), d.card("roona.bin")), ("network", None))
    Hub.cut = None
    broken = pack(program[:64] + f"ROONAA-VERSION={newer};".encode() + bytes(1000))
    release(newer, broken)
    d.check()
    expect("a program that does not run", (d.install(), d.card("roona.bin")), ("does_not_run", None))
    release(newer, good)
    d.check()
    Hub.slow = 0.05
    d.post("update/install")
    time.sleep(0.5)
    d.post("speedtest")
    expect("the DAC or the processor is needed", (d.settled()["error"], d.card("roona.bin")), ("interrupted", None))
    expect("not while something runs", d.install(), "playing")

with Device(record={"skip": newest}) as d:
    d.check()
    expect("installed", (d.install(), d.card("roona.bin") == as_version(newer)), (None, True))
    expect("on trial", d.record()["trial"], {"version": newer, "starts": 0, "kept": False, "reverting": False})
    d.post("update", pack(as_version(newest)))
    expect("the version before is kept", (d.card("roona.old") == as_version(newer), d.record()["trial"]["kept"]), (True, True))
    d.post("update", pack(as_version(older)))
    expect("an older one by hand", (d.card("roona.bin") == as_version(older), d.record()["skip"]), (True, newest))
    expect("a damaged one by hand", d.post("update", good[:-9])["ok"], False)
    d.post("original")
    expect("the original version", (d.card("roona.bin"), d.card("roona.old"), d.record()), (None, None, {"trial": None, "failed": None, "skip": mine}))

for mode, record, want in (("notify", None, False), ("off", None, False), ("auto", None, True), ("auto", {"skip": newer}, False), ("auto", {"skip": mine}, True)):
    with Device("400", {"update": mode, "name": "x"}, record) as d:
        time.sleep(8)
        expect(f"{mode}, {record}: by itself {want}", (d.card("roona.bin") is not None, bool(Hub.seen)), (want, mode != "off"))
        expect("   few requests", len(Hub.seen) <= 6, True)

with Device("100", record={"trial": {"version": mine, "starts": 1, "kept": True, "reverting": False}}) as d:
    expect("a start is counted", d.record()["trial"]["starts"], 2)
    time.sleep(2.5)
    expect("the trial is passed", d.record()["trial"], None)
with Device(record={"trial": {"version": newer, "starts": 3, "kept": True, "reverting": True}}) as d:
    expect("the page tells about a failure", (d.status()["failed"], d.record()["skip"]), (newer, newer))
with Device(key="none") as d:
    expect("without a key", (d.status()["possible"], d.post("update/check")["error"]), (False, "no_key"))
sys.exit(expect.bad)
