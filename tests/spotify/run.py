"""Plays through the real program with a stand-in for Soloist (soloist.c) and a pretend DAC, and checks
what the DAC got. Soloist's stand-in uses the real client library of PulseAudio (Debian/Ubuntu: libpulse0).

    python3 run.py path/to/roona path/to/soloist.tgz [names of tests]
"""
import concurrent.futures as cf
import gzip, io, json, os, re, socket, struct, subprocess, sys, tarfile, tempfile, threading, time, traceback, urllib.error, urllib.request, wave
import http.server
import numpy as np

BIN, TGZ = sys.argv[1:3]
KEY = 'secret-key-0123456789'


def expected(track, n, frm=0):
    """What stands in for the music, as the DAC gets it with full volume."""
    i = np.arange(frm * 2, (frm + n) * 2, dtype=np.uint64)
    v = ((i + 1) * 2654435761 + track * 40503) & 0xFFFFFF
    return ((v.astype(np.int64) - 0x800000) << 8).astype('<i4').reshape(-1, 2)


class Roona:
    count, lock, all = 0, threading.Lock(), []

    def __init__(self, spotify=None, more=None, setup=True, **env):
        with Roona.lock:
            Roona.count += 1
            i = Roona.count
        self.dir = tempfile.mkdtemp(prefix='sp-')
        self.port, self.web, self.place = 23000 + i, 23100 + i, self.dir + '/place'
        s = {'spotify': {'enabled': True, 'volume': 'fixed', **(spotify or {})}, **(more or {})}
        json.dump(s, open(self.dir + '/roona.json', 'w'))
        self.env = dict(os.environ, ROONA_PORT=str(self.port), ROONA_WEB_PORT=str(self.web), ROONA_DATA=self.dir,
                        ROONA_SIMULATED_DAC=self.dir + '/heard.raw', ROONA_SPOTIFY_DIR=self.place, **env)
        self.start()
        if setup:
            assert self.post('spotify/key', json.dumps({'key': KEY}).encode())['ok']
            assert self.post('spotify/program', open(TGZ, 'rb').read())['ok']
            self.until(lambda: self.spotify()['state'] == 'waiting')

    def start(self):
        self.p = subprocess.Popen([BIN], env=self.env, stderr=open(self.dir + '/log', 'a'))
        Roona.all.append(self)
        self.until(lambda: self.status()['device'])

    def kill(self):
        """Also the stand-in, which only this program started."""
        out = subprocess.run(['pgrep', '-P', str(self.p.pid)], capture_output=True, text=True).stdout.split()
        self.p.kill()
        self.p.wait()
        for pid in out:
            try:
                os.kill(int(pid), 9)
            except ProcessLookupError:
                pass

    def until(self, f, seconds=15):
        end = time.time() + seconds
        while time.time() < end:
            try:
                if f():
                    return
            except (OSError, KeyError, TypeError):
                pass
            time.sleep(.03)
        raise AssertionError('waited in vain, state: ' + json.dumps(self.status()['spotify']) + '\n' + open(self.dir + '/log').read()[-1500:])

    def status(self):
        return json.load(urllib.request.urlopen(f'http://127.0.0.1:{self.web}/api/status', timeout=3))

    def spotify(self):
        return self.status()['spotify']

    def post(self, p, body=b''):
        body = body if isinstance(body, bytes) else json.dumps(body).encode()
        r = urllib.request.Request(f'http://127.0.0.1:{self.web}/api/{p}', body, {'X-RooNA': '1'})
        try:
            return json.load(urllib.request.urlopen(r, timeout=10))
        except urllib.error.HTTPError as e:
            return json.load(e)

    def do(self, *commands):
        with open(self.place + '/data/cmd', 'a') as f:
            f.write(''.join(c + '\n' for c in commands))

    def seen(self):
        try:
            return open(self.place + '/data/seen').read()
        except OSError:
            return ''

    def heard(self):
        n = os.path.getsize(self.dir + '/heard.raw') // 8 * 8
        return np.fromfile(self.dir + '/heard.raw', '<i4', n // 4).reshape(-1, 2)

    def log(self):
        return open(self.dir + '/log').read()

    def playing(self):
        s = self.status()['stream']
        return s and s['state'] == 'playing' and s['origin'] == 'spotify'


def find(heard, want):
    """Where `want` begins in what was heard."""
    first = np.flatnonzero((heard[:, 0] == want[0, 0]) & (heard[:, 1] == want[0, 1]))
    for i in first:
        n = min(len(want), len(heard) - i)
        if np.array_equal(heard[i:i + n], want[:n]):
            return i, n
    return None


def exact():
    """Every sample arrives, also from one track to the next, and at another rate."""
    r = Roona()
    r.do('login', 'length 132300', 'play 1 44100')
    r.until(lambda: 'drained' in r.seen(), 20)
    time.sleep(1.5)
    h = r.heard()
    i, n = find(h, expected(1, 132300))
    assert n == 132300, n
    assert not h[:i].any(), 'only silence before'
    r.do('length 1000000000', 'play 7 96000')
    time.sleep(2)
    assert find(r.heard(), expected(7, 96000)) is not None
    s = r.status()
    assert s['stream']['rate'] == 96000 and s['now']['title'] == '歌曲 7' and s['now']['format'] == 'Spotify · High · 96 kHz', s['now']
    assert abs(s['now']['position_s'] - s['stream']['position_s']) < .3, (s['now']['position_s'], s['stream']['position_s'])
    assert s['stream']['underruns'] == 0


def pause_and_seek():
    r = Roona()
    r.do('login', 'play 1 44100')
    r.until(r.playing)
    time.sleep(1)
    r.do('pause')
    r.until(lambda: r.status()['stream']['state'] == 'paused')
    time.sleep(.5)
    n = len(r.heard())
    assert not r.heard()[-8000:].any()
    r.do('resume')
    time.sleep(1)
    h = r.heard()[n:]
    assert find(h[find_sound(h) + 1000:], h[find_sound(h) + 1000:][:20000])
    played = r.status()['stream']['position_s']
    # Goes on where it stopped: nothing is missing around the soft ends
    all_ = r.heard()
    tail = all_[-20000:]
    k = int(played * 44100) - 40000
    w = expected(1, 200000, max(0, k))
    assert find(w, tail[:5000]), 'the audio after the pause belongs to the same place'
    r.do('seek 4410000')
    time.sleep(1.2)
    w = expected(1, 60000, 4410000)
    h = r.heard()
    assert find(h, w[1000:20000]), 'the new place'
    assert not find(h, expected(1, 100, 4410000 - 200))


def find_sound(h):
    return int(np.flatnonzero(h.any(axis=1))[0])


def volume():
    """Starts quietly, does not jump to full volume by itself, and rises slowly."""
    r = Roona({'volume': 'variable', 'start_volume': 30}, None)
    open('/tmp/sine', 'w').close()
    r.do('login', 'play 1 44100', 'volume 100')
    r.until(r.playing)
    time.sleep(1.2)
    level = lambda: 20 * np.log10(max(1, np.abs(r.heard()[-8000:]).max()) / 2 ** 30)
    assert abs(level() + 31.4) < 1.5, level()
    assert r.spotify()['volume'] == 30 and '"volume":30' in r.seen(), r.seen()
    time.sleep(1)
    r.do('volume 100')
    time.sleep(.35)
    assert level() < -10, level()
    time.sleep(2.2)
    assert abs(level()) < .2, level()
    r.do('volume 0')
    time.sleep(.5)
    assert not r.heard()[-4000:].any()


class Bridge:
    """As much of rooPlayer as is needed to play."""

    def __init__(self, r):
        self.tcp = socket.create_connection(('127.0.0.1', r.port))
        self.rd = self.tcp.makefile()
        self.udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.udp.connect(('127.0.0.1', r.port))
        self.ask({'op': 'hello', 'versions': [1], 'name': 'test'}, 'welcome')

    def ask(self, m, op=None):
        self.tcp.sendall((json.dumps(m) + '\n').encode())
        while op:
            x = json.loads(self.rd.readline())
            if x['op'] == op:
                return x
            assert x['op'] != 'error', x


def rooplayer_first():
    """rooPlayer takes the DAC, Spotify is paused and later goes on at the same place."""
    r = Roona()
    r.do('login', 'play 3 44100')
    r.until(r.playing)
    time.sleep(1.5)
    b = Bridge(r)
    at = r.status()['now']['position_s']
    b.ask({'op': 'open', 'stream': 1, 'encoding': 's16le', 'rate': 44100, 'channels': 2, 'bits': 16, 'start_ms': 100, 'buffer_ms': 500}, 'opened')
    r.until(lambda: '"pause"' in r.seen())
    assert r.status()['stream']['origin'] == 'bridge'
    r.do('resume')
    time.sleep(.5)
    s = r.status()
    assert s['stream']['origin'] == 'bridge' and s['spotify']['error'] == 'busy', s['spotify']
    assert r.seen().count('"pause"') == 2
    b.ask({'op': 'close', 'stream': 1})
    time.sleep(.3)
    r.do('resume')
    r.until(r.playing)
    assert '"seek"' in r.seen()
    ms = int(re.findall(r'position_ms":(\d+)', r.seen())[-1])
    assert abs(ms / 1000 - at) < 1, (ms, at)
    assert r.spotify()['error'] is None


def dlna_and_spotify():
    """The one that was started last plays."""
    data = io.BytesIO()
    w = wave.open(data, 'wb')
    w.setparams((2, 2, 44100, 0, 'NONE', None))
    w.writeframes(b'\1\2' * 44100 * 2 * 20)
    body = data.getvalue()

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header('Content-Type', 'audio/wav')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except OSError:
                pass

        def log_message(self, *a):
            pass
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), H)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    r = Roona()

    def soap(action, inner=''):
        base = f'http://127.0.0.1:{r.web}'
        b = f'<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID>{inner}</u:{action}></s:Body></s:Envelope>'
        desc = urllib.request.urlopen(base + '/upnp/device.xml').read().decode()
        url = [u for u in re.findall(r'<controlURL>(.*?)</controlURL>', desc) if 'AVT' in u or 'avt' in u.lower() or 'transport' in u.lower()][0]
        q = urllib.request.Request(base + url, b.encode(), {'SOAPACTION': f'"urn:schemas-upnp-org:service:AVTransport:1#{action}"', 'Content-Type': 'text/xml'})
        return urllib.request.urlopen(q, timeout=5).read()
    r.do('login', 'play 3 44100')
    r.until(r.playing)
    soap('SetAVTransportURI', f'<CurrentURI>http://127.0.0.1:{server.server_port}/a.wav</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>')
    soap('Play', '<Speed>1</Speed>')
    r.until(lambda: r.status()['stream']['origin'] == 'dlna')
    r.until(lambda: '"pause"' in r.seen())
    r.do('resume')
    r.until(r.playing)
    time.sleep(.3)
    assert r.playing() and r.status()['dlna']['state'] == 'stopped', r.status()['dlna']


def upsampling():
    """Only with its own switch, which can be changed while it plays."""
    up = {'upsampling': {'mode': 'pcm', 'pcm': 4}}
    r = Roona(None, up)
    r.do('login', 'play 1 44100')
    r.until(r.playing)
    s = r.status()
    assert s['stream']['upsampling'] is None and s['playing']['rate'] == 44100
    r.post('settings', {'spotify': {'upsampling': True}})
    r.until(lambda: r.status()['playing']['rate'] == 176400 and r.playing())
    r.post('settings', {'upsampling': {'mode': 'dsd', 'dsd': 64}})
    r.until(lambda: r.status()['playing']['native_dsd'] and r.playing())
    assert r.status()['now']['output'] == 'DSD64'
    r.do('seek 441000')
    time.sleep(1)
    assert r.playing()
    r.post('settings', {'spotify': {'upsampling': False}})
    r.until(lambda: r.status()['playing']['rate'] == 44100 and r.playing())
    r.do('pause')
    r.until(lambda: r.status()['stream']['state'] == 'paused')


def account():
    """The connection to the account survives a restart, and is gone after it was removed. The key is not shown."""
    r = Roona()
    r.do('login')
    r.until(lambda: r.spotify()['state'] == 'ready')
    assert not os.path.exists(r.dir + '/soloist.dat')
    r.until(lambda: os.path.exists(r.dir + '/soloist.dat'), 15)
    r.kill()
    r.start()
    r.until(lambda: r.spotify()['state'] == 'ready')
    r.post('settings', {'name': 'New name'})
    time.sleep(.3)
    r.until(lambda: r.spotify()['state'] == 'ready')
    assert r.post('spotify/forget')['ok']
    r.until(lambda: r.spotify()['state'] == 'waiting')
    assert not os.path.exists(r.dir + '/soloist.dat')
    r.do('exit 3')
    r.until(lambda: r.spotify()['state'] == 'failed' and r.spotify()['detail'] == 'the end came')
    page = json.dumps(r.status()) + urllib.request.urlopen(f'http://127.0.0.1:{r.web}/api/log').read().decode() + r.log()
    assert KEY not in page and 'using the key ***' in page
    r.until(lambda: r.spotify()['state'] == 'waiting')
    r.post('settings', {'spotify': {'enabled': False}})
    r.until(lambda: r.spotify()['state'] == 'off')
    assert not os.path.exists(r.place) and subprocess.run(['pgrep', '-f', r.place]).returncode


def lossless():
    """An account starts with 160 kbit/s. It gets lossless as soon as nobody listens, and only once."""
    r = Roona()
    r.do('login', 'play 1 44100')
    r.until(r.playing)
    r.until(lambda: r.spotify()['tier'] == 'high')
    r.do('pause')
    r.until(lambda: 'so that the new account gets lossless' in r.log(), 50)
    r.until(lambda: r.log().count('Spotify: ready') == 2)
    r.do('activate', 'play 1 44100')
    r.until(lambda: r.spotify()['tier'] == 'lossless')
    assert r.status()['now']['format'] == 'Spotify · Lossless 24 bit / 44.1 kHz'
    # A lower quality from the app stays, also after the next start
    open(r.place + '/data/account/quality', 'w').write('4')
    r.post('settings', {'name': 'Other'})
    r.until(lambda: r.log().count('Spotify: ready') == 3)
    r.do('activate', 'play 1 44100')
    r.until(lambda: r.spotify()['tier'] == 'high')
    assert r.log().count('lossless was asked for') == 2


def wrong_files():
    r = Roona(setup=False)
    r.until(lambda: r.spotify()['state'] == 'no_program')
    assert r.post('spotify/program', b'nonsense')['error'] == 'archive'
    assert r.post('spotify/key', {'key': 'has blanks'})['error'] == 'key'
    assert r.post('spotify/program', open(TGZ, 'rb').read())['ok']
    r.until(lambda: r.spotify()['state'] == 'no_key')
    assert r.spotify()['days_left'] in (89, 90)
    r.kill()
    r.start()
    assert r.post('spotify/key', {'key': KEY})['ok']
    r.until(lambda: r.spotify()['state'] == 'waiting')
    assert r.post('spotify/program/remove')['ok']
    r.until(lambda: r.spotify()['state'] == 'no_program')


def big_files():
    """Up to what the card holds. Too much is refused with an answer, not with a broken connection."""
    r = Roona(setup=False)
    r.until(lambda: r.spotify()['state'] == 'no_program')
    exe = tarfile.open(TGZ).extractfile('soloist').read() + os.urandom(120 << 20)
    out = io.BytesIO()
    with gzip.GzipFile(fileobj=out, mode='wb', compresslevel=1) as g, tarfile.open(fileobj=g, mode='w|') as t:
        i = tarfile.TarInfo('soloist')
        i.size, i.mtime = len(exe), int(time.time())
        t.addfile(i, io.BytesIO(exe))
    assert r.post('spotify/program', bytes(161 << 20))['error'] == 'too_large'
    assert r.post('spotify/program', out.getvalue())['ok']
    assert r.post('spotify/key', json.dumps({'key': KEY}).encode())['ok']
    r.until(lambda: r.spotify()['state'] == 'waiting', 40)
    r.do('login', 'play 1 44100')
    r.until(r.playing)
    s = socket.create_connection(('127.0.0.1', r.web))
    s.sendall(b'POST /api/spotify/program HTTP/1.1\r\nHost: localhost\r\nX-RooNA: 1\r\nContent-Length: 9000000\r\n\r\n' + bytes(5000000))
    s.close()
    r.until(lambda: 'broke off after' in r.log())
    assert r.playing()


def stuck():
    """The next track stays silent although Soloist says that it plays."""
    r = Roona()
    r.do('login', 'play 1 44100')
    r.until(r.playing)
    r.do('silent 1')
    r.until(lambda: 'starting the track again' in r.log(), 12)
    r.until(r.playing)
    assert 'underflow' in r.seen()


def clock(ppm):
    """The DAC's clock sets the pace: nothing runs dry or over, however far it is off."""
    r = Roona(ROONA_SIMULATED_PPM=str(ppm))
    r.do('login', 'play 5 44100')
    r.until(r.playing)
    levels = []
    for _ in range(25):
        time.sleep(1)
        s = r.status()
        levels.append(s['stream']['buffer_ms'])
        assert s['stream']['underruns'] == 0
    h = r.heard()
    i, n = find(h, expected(5, len(h)))
    assert n > 24 * 44100 and max(levels) - min(levels) < 200, levels


def controls():
    """The buttons of the web page reach what plays, and only offer what is possible there."""
    r = Roona()

    def can():
        c = r.status()['controls']
        return c and (c['from'], c['actions'])

    def press(a):
        return r.post('control/' + a).get('error')
    assert can() is None and press('play') == 'not_possible'

    # Spotify
    r.do('login', 'play 1 44100')
    r.until(r.playing)
    assert can() == ('spotify', ['pause', 'next']), can()
    assert press('previous') == 'not_possible' and press('next') is None
    r.until(lambda: r.status()['now']['title'] == '歌曲 2' and can() == ('spotify', ['previous', 'pause', 'next']))
    assert press('pause') is None
    r.until(lambda: r.status()['stream']['state'] == 'paused' and can() == ('spotify', ['previous', 'play', 'next']))
    press('play')
    r.until(r.playing)
    press('previous')
    r.until(lambda: r.status()['now']['title'] == '歌曲 1')

    # DLNA: one song, and perhaps the next one
    body = {}
    for n in 'ab':
        f = io.BytesIO()
        w = wave.open(f, 'wb')
        w.setparams((2, 2, 44100, 0, 'NONE', None))
        w.writeframes(b'\1\2' * 44100 * 2 * 20)
        body[f'/{n}.wav'] = f.getvalue()

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header('Content-Length', str(len(body[self.path])))
            self.end_headers()
            try:
                self.wfile.write(body[self.path])
            except OSError:
                pass

        def log_message(self, *a):
            pass
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), H)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    def soap(action, inner=''):
        b = f'<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID>{inner}</u:{action}></s:Body></s:Envelope>'
        q = urllib.request.Request(f'http://127.0.0.1:{r.web}/upnp/control/AVTransport', b.encode(), {'SOAPACTION': f'"urn:schemas-upnp-org:service:AVTransport:1#{action}"', 'Content-Type': 'text/xml'})
        return urllib.request.urlopen(q, timeout=5).read().decode()

    def uri(kind, name):
        meta = f'&lt;DIDL-Lite&gt;&lt;item&gt;&lt;dc:title&gt;{name}&lt;/dc:title&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;'
        soap(f'Set{"Next" if kind == "Next" else ""}AVTransportURI', f'<{kind}URI>http://127.0.0.1:{server.server_port}/{name}.wav</{kind}URI><{kind}URIMetaData>{meta}</{kind}URIMetaData>')
    uri('Current', 'a')
    soap('Play', '<Speed>1</Speed>')
    r.until(lambda: (r.status()['stream'] or {}).get('origin') == 'dlna' and can() == ('dlna', ['previous', 'pause']))
    assert press('next') == 'not_possible'
    r.until(lambda: r.status()['dlna']['position_s'] > 1.5)
    press('previous')
    r.until(lambda: r.status()['dlna']['position_s'] < 1 and can() == ('dlna', ['previous', 'pause']))
    press('pause')
    r.until(lambda: can() == ('dlna', ['previous', 'play']) and 'PAUSED_PLAYBACK' in soap('GetTransportInfo'))
    press('play')
    uri('Next', 'b')
    r.until(lambda: can() == ('dlna', ['previous', 'pause', 'next']))
    press('next')
    r.until(lambda: r.status()['dlna']['title'] == 'b' and r.status()['dlna']['state'] == 'playing' and can() == ('dlna', ['previous', 'pause']))

    # rooPlayer: an older one says nothing, then one that does
    b = Bridge(r)
    b.ask({'op': 'open', 'stream': 1, 'encoding': 's16le', 'rate': 44100, 'channels': 2, 'bits': 16, 'start_ms': 100, 'buffer_ms': 500}, 'opened')
    assert can() == ('bridge', None) and press('next') == 'not_possible', can()
    b.ask({'op': 'controls', 'actions': ['previous', 'pause', 'dance', 5, 'next']})
    r.until(lambda: can() == ('bridge', ['previous', 'pause', 'next']))
    for a in ('previous', 'pause', 'next'):
        assert press(a) is None and b.ask({'op': 'ping'}, 'control')['action'] == a
    assert press('play') == 'not_possible'
    # Nothing is open any more, but the player can go on
    b.ask({'op': 'close', 'stream': 1})
    b.ask({'op': 'controls', 'actions': ['play']})
    r.until(lambda: can() is not None and can()[0] in ('bridge', 'spotify'))
    b.tcp.close()


TESTS = {f.__name__: f for f in (controls, exact, pause_and_seek, volume, rooplayer_first, dlna_and_spotify, upsampling, account, lossless, wrong_files, big_files, stuck)}
# Far more than any real clock, so that a short test shows it
TESTS['clock_fast'] = lambda: clock(20000)
TESTS['clock_slow'] = lambda: clock(-20000)
if __name__ == '__main__':
    names = sys.argv[3:] or [n for n in TESTS if n != 'volume']
    bad = 0

    def one(n):
        try:
            TESTS[n]()
            return n, None
        except Exception:
            return n, traceback.format_exc()
    if os.path.exists('/tmp/sine'):
        os.remove('/tmp/sine')
    with cf.ThreadPoolExecutor(6) as ex:
        results = list(ex.map(one, names))
    # The sine is for every stand-in, so this test is alone
    if not sys.argv[3:]:
        results.append(one('volume'))
        os.remove('/tmp/sine')
    for n, e in results:
        print('ok  ' if e is None else 'BAD ', n, e or '')
        bad += e is not None
    for r in Roona.all:
        if r.p.poll() is None:
            r.kill()
    sys.exit(bad > 0)
