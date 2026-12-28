"""Plays to the real program like rooPlayer does, with a pretend DAC, and checks what the DAC got and how the
buffer follows an irregular connection: python3 run.py target/release/roona [part of a test name]"""
import json, os, socket, struct, subprocess, sys, tempfile, threading, time, urllib.request, urllib.error, zlib
import concurrent.futures as cf
import numpy as np
BIN = sys.argv[1]; only = sys.argv[2:]

class Roona:
    n = 0; lock = threading.Lock(); all = []
    def __init__(self, settings=None, files=None):
        with Roona.lock: Roona.n += 1; i = Roona.n
        self.dir = tempfile.mkdtemp(prefix='bridge-'); self.port, self.web = 22000 + i, 22100 + i
        json.dump(settings or {}, open(self.dir + '/roona.json', 'w'))
        env = dict(os.environ, ROONA_PORT=str(self.port), ROONA_WEB_PORT=str(self.web), ROONA_DATA=self.dir, ROONA_SIMULATED_DAC=self.dir + '/heard.raw')
        self.p = subprocess.Popen([BIN], env=env, stderr=open(self.dir + '/log', 'w'))
        Roona.all.append(self.p)
        for _ in range(100):
            try:
                if self.status()['device']: break
            except OSError: pass
            time.sleep(.05)
        self.tcp = socket.create_connection(('127.0.0.1', self.port)); self.rd = self.tcp.makefile()
        self.udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); self.udp.connect(('127.0.0.1', self.port)); self.udp.settimeout(.002)
        self.udp.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 20)
        self.msgs = []; self.seq = 0; self.sid = 0
        threading.Thread(target=self.reader, daemon=True).start()
        self.buffer = self.ask({'op': 'hello', 'versions': [1], 'name': 'test'}, 'welcome')['transport']['buffer_ms']
        self.played = 0; self.state = 0; self.under = 0
        threading.Thread(target=self.pinger, daemon=True).start()
    def pinger(self):
        try:
            while True: time.sleep(2); self.tell(op='ping')
        except OSError: pass
    def reader(self):
        try:
            for l in self.rd: self.msgs.append(json.loads(l))
        except Exception: pass
    def ask(self, m, op):
        n = len(self.msgs); self.tcp.sendall((json.dumps(m) + '\n').encode())
        for _ in range(3000):
            for x in self.msgs[n:]:
                if x['op'] == op: return x
                if x['op'] == 'error': raise RuntimeError(x)
            time.sleep(.001)
        raise RuntimeError('no ' + op)
    def tell(self, **m): self.tcp.sendall((json.dumps(m) + '\n').encode())
    def status(self): return json.load(urllib.request.urlopen(f'http://127.0.0.1:{self.web}/api/status', timeout=3))
    def post(self, p, change=None):
        r = urllib.request.Request(f'http://127.0.0.1:{self.web}/api/{p}', json.dumps(change).encode(), {'X-RooNA': '1'})
        try: return json.load(urllib.request.urlopen(r, timeout=5))
        except urllib.error.HTTPError as e: return json.load(e)
    def open(self, enc, rate, bits, start=300, buffer=None):
        self.sid += 1; self.pos = 0; self.played = 0; self.state = 0; self.rate = rate / 32 if enc.startswith('dsd') else rate
        self.fb = {'s16le': 4, 's24le3': 6}.get(enc, 8); self.buf_ms = buffer or self.buffer
        return self.ask({'op': 'open', 'stream': self.sid, 'encoding': enc, 'rate': rate, 'channels': 2, 'bits': bits, 'start_ms': min(start, self.buf_ms * 4 // 5), 'buffer_ms': self.buf_ms}, 'opened')
    def poll(self):
        try:
            while True:
                d = self.udp.recv(4096)
                if d[3] == 0x11 and struct.unpack('>I', d[4:8])[0] == self.sid:
                    b = d[24:]; self.state = b[0]; self.under = struct.unpack('>I', b[4:8])[0]; p = struct.unpack('>Q', b[8:16])[0]
                    assert p >= self.played or p == 0, ('went back', p, self.played)
                    self.played = p
        except socket.timeout: pass
    def send(self, data, hook=None):
        n = 1400 // self.fb; base = self.pos; total = len(data) // self.fb
        while self.pos - base < total:
            while self.pos - self.played < self.buf_ms / 1000 * self.rate and self.pos - base < total:
                at = self.pos - base; pl = data[at * self.fb:(at + n) * self.fb]
                h = struct.pack('>2sBBIQIHH', b'RB', 1, 0x10, self.sid, self.pos, self.seq, 0, len(pl)); self.seq += 1
                self.udp.send(h + pl + struct.pack('>I', zlib.crc32(h + pl))); self.pos += len(pl) // self.fb
                if self.seq % 64 == 0: time.sleep(.0005)
            self.poll()
            if hook: hook(self)
    def finish(self, wait=8):
        self.tell(op='end', stream=self.sid, frames=self.pos); t = time.time()
        while not any(m['op'] == 'ended' and m['stream'] == self.sid for m in self.msgs):
            self.poll()
            assert time.time() - t < wait, ('did not end', self.state, self.played, self.pos)
        time.sleep(.05); self.poll()
    def heard(self): return np.fromfile(self.dir + '/heard.raw', np.uint8)
    def log(self): return open(self.dir + '/log').read()
    def close(self): self.p.terminate(); self.p.wait()

def tone(rate, secs, f=1000., level=.5, bits=24, enc='s32le'):
    v = np.round(level * np.sin(2 * np.pi * f * np.arange(int(rate * secs)) / rate) * (1 << (bits - 1))).astype(np.int64)
    v = np.repeat(v, 2)
    if enc == 's32le': return (v << (32 - bits)).astype('<i4').tobytes()
    if enc == 's16le': return v.astype('<i2').tobytes()
    return v.astype('<i4').view(np.uint8).reshape(-1, 4)[:, :3].tobytes()

UP = {'upsampling': dict(mode='dsd', dsd=64)}
def wait(f, secs=5):
    t = time.time()
    while not f(): assert time.time() - t < secs, 'waited in vain'; time.sleep(.02)

def test_never_upsampled():
    r = Roona(UP)
    assert r.buffer == 600, ('the buffer must not wait for the upsampling', r.buffer)
    for rate in (44100, 48000, 88200, 96000):
        d = tone(rate, 1., f=1000 + rate / 100); o = r.open('s32le', rate, 24); assert o['exact'] and o['device_rate'] == rate, o
        r.send(d); s = r.status()['stream']; assert s['rooplayer'] and s['upsampling'] is None, s; r.finish(); assert d in r.heard().tobytes()
def test_switching_it_on_changes_nothing():
    r = Roona(); d = tone(44100, 2.); r.open('s32le', 44100, 24); n = len(d) // 2
    r.send(d[:n]); assert r.post('settings', UP)['ok']; r.send(d[n:]); r.finish(); assert d in r.heard().tobytes() and r.under == 0
def test_volume():
    r = Roona(UP); d = tone(44100, 1.); r.tell(op='gain', gain=32768); r.open('s32le', 44100, 24); r.send(d); s = r.status()['playing']; assert s['rate'] == 44100 and not s['native_dsd'], s; r.finish()
def dlna(r, agent, url):
    ns = 'urn:schemas-upnp-org:service:AVTransport:1'
    for action, args in (('SetAVTransportURI', f'<CurrentURI>{url}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>'), ('Play', '<Speed>1</Speed>')):
        b = f'<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="{ns}"><InstanceID>0</InstanceID>{args}</u:{action}></s:Body></s:Envelope>'
        urllib.request.urlopen(urllib.request.Request(f'http://127.0.0.1:{r.web}/upnp/control/AVTransport', b.encode(), {'SOAPAction': f'"{ns}#{action}"', 'User-Agent': agent}), timeout=3)
def test_dlna_from_rooplayer():
    import functools, http.server, wave
    where = tempfile.mkdtemp(); d = tone(44100, 6., bits=16, enc='s16le'); w = wave.open(where + '/a.wav', 'wb'); w.setparams((2, 2, 44100, 0, 'NONE', '')); w.writeframes(d); w.close()
    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *a): pass
    web = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Quiet, directory=where)); threading.Thread(target=web.serve_forever, daemon=True).start()
    r = Roona(UP | {'dlna': {'volume': 'fixed'}}); url = f'http://127.0.0.1:{web.server_port}/a.wav'
    # The names that rooPlayer has used since its first DLNA output, and another app
    for agent, own in (('rooPlayer/0.1.0 UPnP/1.0 DLNADOC/1.50', True), ('BubbleUPnP UPnP/1.1', False), ('rooPlayer/0.4.0', True)):
        dlna(r, agent, url); time.sleep(.3); wait(lambda: (r.status()['stream'] or {}).get('state') == 'playing' and r.status()['playing']); s = r.status()
        assert s['stream']['rooplayer'] == own and (s['stream']['upsampling'] is None) == own and s['playing']['rate'] == (44100 if own else 88200), (agent, s['stream'], s['playing'])
def transport(r): return [m for m in r.msgs if m['op'] == 'transport'][-1]['transport']
def stall(r, secs):
    """The network holds everything back for a while."""
    d = tone(44100, 2.); r.send(d); r.under_before = r.under; time.sleep(secs); r.send(d); r.poll()
def test_buffer_grows():
    r = Roona(); r.open('s32le', 44100, 24); assert not [m for m in r.msgs if m['op'] == 'transport']
    stall(r, .3); assert not [m for m in r.msgs if m['op'] == 'transport'], 'enough was left'
    stall(r, .45); wait(lambda: [m for m in r.msgs if m['op'] == 'transport']); t = transport(r)
    assert (t['buffer_ms'], t['buffer_now_ms'], t['buffer_set_ms'], t['buffer_grown_ms']) == (1100, 1000, 500, 1000) and r.under == 0, (t, r.under)
    r.buf_ms = t['buffer_ms']; stall(r, .6); time.sleep(.1); assert r.under == 0 and transport(r) == t, 'the longer one is enough'
    stall(r, 1.3); wait(lambda: transport(r) != t); t = transport(r); assert t['buffer_now_ms'] == 2000, t
    r.buf_ms = t['buffer_ms']; r.send(tone(44100, 3.)); assert r.status()['stream']['buffer_ms'] > 1700, 'the ring has room for it'
    stall(r, 2.3); time.sleep(.2); assert transport(r) == t, 'not beyond the limit'
    assert json.load(open(r.dir + '/roona.json'))['transport']['buffer_grown_ms'] == 2000
    assert r.post('settings', {'transport': {'buffer_ms': 500}})['settings']['transport']['buffer_grown_ms'] == 0; wait(lambda: transport(r)['buffer_ms'] == 600)
def test_buffer_stays():
    a = Roona({'transport': {'buffer_auto': False}}); a.open('s32le', 44100, 24); stall(a, .8); time.sleep(.2); assert not [m for m in a.msgs if m['op'] == 'transport']; assert a.under == 1
    # A live source that keeps less here than asked for
    b = Roona(); b.open('s32le', 44100, 24, buffer=250); stall(b, .5); time.sleep(.2); assert not [m for m in b.msgs if m['op'] == 'transport']
    # A slow source: the sender says that it has nothing
    c = Roona(); c.open('s32le', 44100, 24); c.send(tone(44100, 2.))
    for _ in range(60):
        h = struct.pack('>2sBBIQIHH', b'RB', 1, 0x10, c.sid, c.pos, c.seq, 0, 0); c.seq += 1; c.udp.send(h + struct.pack('>I', zlib.crc32(h))); time.sleep(.015)
    c.send(tone(44100, 1.)); c.poll(); assert c.under == 1 and not [m for m in c.msgs if m['op'] == 'transport']
def test_sender_sets_the_buffer():
    r = Roona(); f = r.msgs[0]['receiver']['features']; assert 'buffer' in f and 'link' in f
    t = r.msgs[0]['transport']; assert (t['buffer_ms'], t['buffer_set_ms'], t['buffer_auto'], t['buffer_max_ms']) == (600, 500, True, 2000), t
    t = r.ask({'op': 'set_buffer', 'ms': 800}, 'transport')['transport']; assert (t['buffer_ms'], t['buffer_set_ms'], t['buffer_auto']) == (900, 800, True), t
    t = r.ask({'op': 'set_buffer', 'auto': False, 'max_ms': 99999}, 'transport')['transport']; assert (t['buffer_set_ms'], t['buffer_auto'], t['buffer_max_ms']) == (800, False, 4000), t
    assert r.status()['settings']['transport']['buffer_ms'] == 800
    p = r.ask({'op': 'ping'}, 'pong'); assert p['link']['wifi'] is False and p['lost'] == 0 and 'signal' in p['link'], p

def one(n):
    try: x = globals()[n](); return n, 'ok', x or ''
    except Exception as e:
        import traceback; return n, 'FAILED', traceback.format_exc()[-700:]
names = [n for n in list(globals()) if n.startswith('test_') and (not only or any(o in n for o in only))]
alone = [n for n in names if 'speed' in n]; bad = 0
with cf.ThreadPoolExecutor(4) as p: res = list(p.map(one, [n for n in names if n not in alone]))
for x in res + [one(n) for n in alone]: print(*x); bad += x[1] != 'ok'
[p.kill() for p in Roona.all]
print('failed:', bad)
