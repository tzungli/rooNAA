/* Stands in for Spotify's Soloist in tests: the same options, exit codes and messages as in Spotify's
 * documentation, and sound through the real client library of PulseAudio. It holds nothing of Spotify's.
 * Commands come through the file "cmd" in the data folder.
 *   gcc -O1 -o soloist soloist.c -ldl -lpthread */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <unistd.h>

typedef struct { int format; uint32_t rate; uint8_t channels; } spec_t;
typedef struct { uint32_t maxlength, tlength, prebuf, minreq, fragsize; } attr_t;
#define F(r, n, ...) static r (*n)(__VA_ARGS__);
F(void *, pa_threaded_mainloop_new, void) F(int, pa_threaded_mainloop_start, void *) F(void *, pa_threaded_mainloop_get_api, void *)
F(void, pa_threaded_mainloop_lock, void *) F(void, pa_threaded_mainloop_unlock, void *)
F(void *, pa_context_new, void *, const char *) F(int, pa_context_connect, void *, const char *, int, void *) F(int, pa_context_get_state, void *)
F(void *, pa_stream_new, void *, const char *, const spec_t *, void *) F(void, pa_stream_set_write_callback, void *, void *, void *)
F(void, pa_stream_set_underflow_callback, void *, void *, void *)
F(int, pa_stream_connect_playback, void *, const char *, const attr_t *, int, void *, void *) F(int, pa_stream_get_state, void *)
F(int, pa_stream_write, void *, const void *, size_t, void *, int64_t, int) F(void *, pa_stream_cork, void *, int, void *, void *)
F(void *, pa_stream_flush, void *, void *, void *) F(void *, pa_stream_drain, void *, void *, void *) F(int, pa_stream_disconnect, void *)
F(void, pa_stream_unref, void *) F(void, pa_operation_unref, void *) F(int, pa_stream_get_latency, void *, uint64_t *, int *)
F(size_t, pa_stream_writable_size, void *) F(const char *, pa_strerror, int) F(int, pa_context_errno, void *)

static void *loop, *context, *stream;
static int rate = 44100, track, playing, active, logged_in, volume = 40, drained, silent, underflows;
static int64_t at, length = 1 << 30; /* frames of the track */
static char data_dir[500] = ".";
static int client = -1;

static void load(void) {
    void *l = dlopen("libpulse.so.0", RTLD_NOW);
    if (!l) { fprintf(stderr, "no libpulse: %s\n", dlerror()); exit(1); }
#define G(n) if (!(n = dlsym(l, #n))) { fprintf(stderr, "no " #n "\n"); exit(1); }
    G(pa_threaded_mainloop_new) G(pa_threaded_mainloop_start) G(pa_threaded_mainloop_get_api) G(pa_threaded_mainloop_lock) G(pa_threaded_mainloop_unlock)
    G(pa_context_new) G(pa_context_connect) G(pa_context_get_state) G(pa_stream_new) G(pa_stream_set_write_callback) G(pa_stream_set_underflow_callback)
    G(pa_stream_connect_playback) G(pa_stream_get_state) G(pa_stream_write) G(pa_stream_cork) G(pa_stream_flush) G(pa_stream_drain) G(pa_stream_disconnect)
    G(pa_stream_unref) G(pa_operation_unref) G(pa_stream_get_latency) G(pa_stream_writable_size) G(pa_strerror) G(pa_context_errno)
}

/* A value of 24 bits for every place in every track, or a sine */
static float sample(int64_t n, int c) {
    if (getenv("SOLOIST_SINE") || !access("/tmp/sine", F_OK)) return 0.5f * (float)sin(2 * M_PI * 1000.0 * (double)n / rate);
    uint32_t v = ((uint32_t)(n * 2 + c) + 1) * 2654435761u + (uint32_t)track * 40503u;
    return (float)((int32_t)(v & 0xFFFFFF) - 0x800000) / 8388608.0f;
}

static void drain_done(void *s, int ok, void *u) { drained = 1; }
static int lossless;
static void drop(void *op) { if (op) pa_operation_unref(op); }
static void underflow(void *s, void *u) { underflows++; }

static void fill(void *s, size_t bytes, void *u) {
    static float b[8192 * 2];
    while (bytes >= 8) {
        size_t n = bytes / 8;
        if (n > 8192) n = 8192;
        if (silent) return;
        if (at + (int64_t)n > length) n = (size_t)(length - at);
        if (!n) return;
        for (size_t i = 0; i < n; i++) { b[i * 2] = sample(at + i, 0); b[i * 2 + 1] = sample(at + i, 1); }
        pa_stream_write(s, b, n * 8, NULL, 0, 0);
        at += n;
        bytes -= n * 8;
        if (at == length) { drop(pa_stream_drain(s, drain_done, NULL)); return; }
    }
}

static void lock(void) { pa_threaded_mainloop_lock(loop); }
static void unlock(void) { pa_threaded_mainloop_unlock(loop); }

static void close_stream(void) {
    if (stream) { lock(); pa_stream_disconnect(stream); pa_stream_unref(stream); stream = NULL; unlock(); }
}

static void open_stream(int corked) {
    close_stream();
    spec_t s = { 5, rate, 2 };
    attr_t a = { (uint32_t)-1, (uint32_t)rate * 8 / 5, (uint32_t)-1, (uint32_t)-1, (uint32_t)-1 };
    lock();
    stream = pa_stream_new(context, "music", &s, NULL);
    pa_stream_set_write_callback(stream, fill, NULL);
    pa_stream_set_underflow_callback(stream, underflow, NULL);
    pa_stream_connect_playback(stream, NULL, &a, 0x0002 | 0x0008 | (corked ? 1 : 0), NULL, NULL);
    unlock();
    for (int i = 0; i < 300 && pa_stream_get_state(stream) == 1; i++) usleep(10000);
    if (pa_stream_get_state(stream) != 2) { fprintf(stderr, "stream refused: %s\n", pa_strerror(pa_context_errno(context))); exit(1); }
}

static double latency_ms(void) {
    uint64_t us = 0; int neg = 0;
    if (!stream) return 0;
    lock(); int r = pa_stream_get_latency(stream, &us, &neg); unlock();
    return r ? 0 : neg ? 0 : us / 1000.0;
}

static void say(const char *text) {
    size_t n = strlen(text); unsigned char h[4] = { 0x81, n < 126 ? n : 126, n >> 8, n };
    if (client < 0) return;
    if (write(client, h, n < 126 ? 2 : 4) < 0 || write(client, text, n) < 0) { close(client); client = -1; }
}

static void say_state(void) {
    char b[3000]; struct timeval t; gettimeofday(&t, NULL);
    snprintf(b, sizeof b, "{\"type\":\"playback_state\",\"status\":\"%s\",\"audio_quality\":{\"tier\":\"%s\",\"source_bit_depth\":%s},"
        "\"item\":{\"uri\":\"spotify:track:t%d\",\"entity_type\":\"track\",\"decorations\":{\"identity\":{\"name\":\"歌曲 %d\"},"
        "\"visual_identity\":{\"cover\":[{\"url\":\"https://i.scdn.co/image/%d\",\"size\":\"large\"}]},"
        "\"parent\":{\"entity\":{\"decorations\":{\"identity\":{\"name\":\"測試專輯\"}}}},\"creators\":[{\"entity\":{\"decorations\":{\"identity\":{\"name\":\"測試歌手\"}}}}],"
        "\"playback\":{\"duration_ms\":%lld}}},\"position\":{\"position_ms\":%.0f,\"timestamp_ms\":%lld,\"speed\":%d},\"volume\":%d,\"is_active\":%s,\"available_actions\":{%s\"skip_next\":{},\"play\":{}}}",
        !logged_in ? "idle" : playing ? "playing" : "paused", lossless ? "lossless" : "high", lossless ? "24" : "null", track, track, track, length == 1 << 30 ? 200000LL : (long long)length * 1000 / rate,
        fmax(0, at * 1000.0 / rate - latency_ms()), t.tv_sec * 1000LL + t.tv_usec / 1000, playing, volume, active ? "true" : "false", track > 1 ? "\"skip_prev\":{}," : "");
    say(b);
}

static void say_position(void) {
    char b[200]; struct timeval t; gettimeofday(&t, NULL);
    snprintf(b, sizeof b, "{\"type\":\"position_sync\",\"position\":{\"position_ms\":%.0f,\"timestamp_ms\":%lld,\"speed\":%d}}",
        fmax(0, at * 1000.0 / rate - latency_ms()), t.tv_sec * 1000LL + t.tv_usec / 1000, playing);
    say(b);
}

static void say_auth(void) {
    char b[200];
    snprintf(b, sizeof b, "{\"type\":\"auth_state\",\"logged_in\":%s,\"is_active\":%s,\"device_name\":\"x\"}", logged_in ? "true" : "false", active ? "true" : "false");
    say(b);
}

static void say_volume(void) { char b[80]; snprintf(b, sizeof b, "{\"type\":\"volume_changed\",\"volume\":%d}", volume); say(b); }

static void note(const char *what) {
    char p[600]; snprintf(p, sizeof p, "%s/seen", data_dir);
    FILE *f = fopen(p, "a"); if (f) { fprintf(f, "%s\n", what); fclose(f); }
}

static void set_playing(int on) {
    playing = on;
    if (stream) { lock(); drop(pa_stream_cork(stream, !on, NULL, NULL)); unlock(); }
}

static void jump(int64_t to) {
    lock(); at = to; drained = 0;
    if (stream) { drop(pa_stream_flush(stream, NULL, NULL)); fill(stream, pa_stream_writable_size(stream), NULL); }
    unlock();
}

/* As reported for Soloist 2: the quality of an account counts, a new account has 160 kbit/s, and a mark
 * says that the settings are not read again. */
static void quality(int fresh) {
    char p[700], line[300]; int level = 0, copied = 0; FILE *f;
    snprintf(p, sizeof p, "%s/settings", data_dir); mkdir(p, 0700); strcat(p, "/Users"); mkdir(p, 0700); strcat(p, "/a-user"); mkdir(p, 0700); strcat(p, "/prefs");
    if (fresh && (f = fopen(p, "wx"))) { fputs("audio.gapless_v2=true\n", f); fclose(f); }
    if (!(f = fopen(p, "r"))) return;
    while (fgets(line, sizeof line, f)) {
        sscanf(line, "audio.play_bitrate_non_metered_enumeration=%d", &level);
        if (!strncmp(line, "audio.non_metered_quality_migrated_to_playback_settings=true", 60)) copied = 1;
    }
    fclose(f);
    char s[700]; snprintf(s, sizeof s, "%s/account/quality", data_dir);
    if (!copied) {
        if ((f = fopen(s, "w"))) { fprintf(f, "%d", level); fclose(f); }
        if ((f = fopen(p, "a"))) { fputs("audio.non_metered_quality_migrated_to_playback_settings=true\n", f); fclose(f); }
    }
    if ((f = fopen(s, "r"))) { if (fscanf(f, "%d", &level) != 1) level = 0; fclose(f); }
    lossless = level >= 5;
}

static void login(void) {
    char p[600]; snprintf(p, sizeof p, "%s/account", data_dir); mkdir(p, 0700); strcat(p, "/session");
    FILE *f = fopen(p, "w"); if (f) { fprintf(f, "logged in\n"); fclose(f); }
    quality(1);
    logged_in = active = 1; say_auth();
}

static void obey(char *c) {
    int64_t n = 0; int a = 0, b = 0;
    note(c);
    if (!strcmp(c, "login")) login();
    else if (sscanf(c, "play %d %d", &a, &b) == 2) { track = a; int fresh = !stream || b != rate; rate = b; at = 0; drained = 0; if (fresh) open_stream(0); else jump(0); set_playing(1); }
    else if (sscanf(c, "length %lld", (long long *)&n) == 1) { length = n; return; }
    else if (!strcmp(c, "pause")) set_playing(0);
    else if (!strcmp(c, "resume")) set_playing(1);
    else if (sscanf(c, "seek %lld", (long long *)&n) == 1) jump(n);
    else if (sscanf(c, "volume %d", &a) == 1) { volume = a; say_volume(); return; }
    else if (sscanf(c, "exit %d", &a) == 1) { fprintf(stderr, "the end came\n"); exit(a); }
    else if (sscanf(c, "silent %d", &a) == 1) { silent = a; return; }
    else if (!strcmp(c, "activate")) active = 1;
    else if (!strcmp(c, "close")) close_stream();
    say_state();
}

static void from_client(char *m) {
    char *p;
    note(m);
    if (strstr(m, "\"skip_next\"") || strstr(m, "\"skip_prev\"")) { track += strstr(m, "next") ? 1 : -1; silent = 0; if (stream) jump(0); set_playing(1); }
    else if (strstr(m, "\"pause\"")) set_playing(0);
    else if (strstr(m, "\"play\"")) { silent = 0; set_playing(1); if (stream) { lock(); fill(stream, pa_stream_writable_size(stream), NULL); unlock(); } }
    else if (strstr(m, "\"seek\"") && (p = strstr(m, "position_ms\":"))) { silent = 0; jump((int64_t)atoll(p + 13) * rate / 1000); }
    else if (strstr(m, "\"set_volume\"") && (p = strstr(m, "volume\":"))) { char *q; while ((q = strstr(p + 1, "volume\":"))) p = q; volume = atoi(p + 8); say_volume(); return; }
    say_state();
}

static void accept_client(int l) {
    int c = accept(l, NULL, NULL); char b[4096]; int n = 0;
    while (n < 4000 && (n < 4 || memcmp(b + n - 4, "\r\n\r\n", 4))) { if (read(c, b + n, 1) != 1) { close(c); return; } n++; }
    const char *ok = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: x\r\n\r\n";
    if (write(c, ok, strlen(ok)) < 0) return;
    if (client >= 0) close(client);
    client = c; say_auth(); if (logged_in) say_state();
}

static void read_client(void) {
    unsigned char h[8], b[4096];
    if (recv(client, h, 2, MSG_WAITALL) != 2) { close(client); client = -1; return; }
    int n = h[1] & 127; if (n == 126) { recv(client, h + 2, 2, MSG_WAITALL); n = h[2] << 8 | h[3]; }
    recv(client, h + 4, 4, MSG_WAITALL); if (n > 4000) exit(1);
    if (n) recv(client, b, n, MSG_WAITALL);
    for (int i = 0; i < n; i++) b[i] ^= h[4 + i % 4];
    b[n] = 0; if ((h[0] & 15) == 1) from_client((char *)b);
}

static void leave(int s) { char p[600]; snprintf(p, sizeof p, "%s/ws.port", data_dir); unlink(p); _exit(0); }

int main(int argc, char **argv) {
    char p[600], line[4200]; const char *name = NULL; int setup = argc > 1 && !strcmp(argv[1], "setup-api-key"), pass = 0;
    if (!access("/data/expired", F_OK) || getenv("SOLOIST_EXPIRED") || !access("/tmp/soloist-expired", F_OK)) { fprintf(stderr, "This build expired\n"); return 10; }
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--version")) { puts("soloist 0.0.0 (stand-in)"); return 0; }
        if (!strcmp(argv[i], "--help")) { puts("setup-api-key --volume-passthrough --volume-normalization"); return 0; }
        if (!strcmp(argv[i], "--data-dir")) snprintf(data_dir, sizeof data_dir, "%s", argv[i + 1]);
        if (!strcmp(argv[i], "--device-name")) name = argv[i + 1];
        if (!strcmp(argv[i], "--initial-volume")) volume = atoi(argv[i + 1]);
        if (!strcmp(argv[i], "--volume-passthrough")) pass = 1;
    }
    snprintf(p, sizeof p, "%s/key", data_dir);
    if (setup) {
        if (!fgets(line, sizeof line, stdin)) return 1;
        FILE *f = fopen(p, "w"); if (!f) return 1;
        fputs(line, f); fclose(f); return 0;
    }
    FILE *k = fopen(p, "r");
    if (!k || !fgets(line, sizeof line, k) || !name || !pass) { fprintf(stderr, "no key or name\n"); return 1; }
    fclose(k);
    fprintf(stderr, "using the key %s", line);
    signal(SIGTERM, leave); signal(SIGPIPE, SIG_IGN);
    load();
    loop = pa_threaded_mainloop_new(); context = pa_context_new(pa_threaded_mainloop_get_api(loop), "Soloist");
    pa_context_connect(context, NULL, 1, NULL); pa_threaded_mainloop_start(loop);
    for (int i = 0; i < 300 && pa_context_get_state(context) < 4; i++) usleep(10000);
    if (pa_context_get_state(context) != 4) { fprintf(stderr, "no sound system: %s\n", pa_strerror(pa_context_errno(context))); return 1; }
    int l = socket(AF_INET, SOCK_STREAM, 0); struct sockaddr_in a = { AF_INET, 0, { htonl(INADDR_LOOPBACK) } }; socklen_t s = sizeof a;
    // Like Soloist: it wants the port for names alone, and says nothing if it does not get it
    struct sockaddr_in names = { AF_INET, htons(5353), { INADDR_ANY } };
    if (bind(socket(AF_INET, SOCK_DGRAM, 0), (void *)&names, sizeof names) < 0) note("no port for names");
    bind(l, (void *)&a, sizeof a); listen(l, 4); getsockname(l, (void *)&a, &s);
    snprintf(p, sizeof p, "%s/account/session", data_dir); logged_in = !access(p, F_OK); if (logged_in) quality(0);
    snprintf(p, sizeof p, "%s/ws.port", data_dir); FILE *f = fopen(p, "w"); fprintf(f, "%d\n", ntohs(a.sin_port)); fclose(f);
    snprintf(p, sizeof p, "%s/cmd", data_dir);
    long done = 0; int told = 0, rounds = 0;
    for (;;) {
        struct pollfd w[2] = { { l, POLLIN }, { client, POLLIN } };
        poll(w, client < 0 ? 1 : 2, 10);
        if (client >= 0 && w[1].revents) read_client();
        if (w[0].revents) accept_client(l);
        if ((f = fopen(p, "r"))) {
            fseek(f, done, SEEK_SET);
            while (fgets(line, sizeof line, f) && strchr(line, '\n')) { done = ftell(f); *strchr(line, '\n') = 0; obey(line); }
            fclose(f);
        }
        if (drained) { drained = 0; note("drained"); track++; at = 0; lock(); fill(stream, pa_stream_writable_size(stream), NULL); unlock(); say_state(); }
        if (playing && ++rounds % 50 == 0) say_position();
        if (underflows != told) { told = underflows; note("underflow"); }
    }
}
