/*
 * iq_rtltcp_replay: serve a wideband IQ recording as an emulated RTL-SDR on
 * the rtl_tcp protocol, so a decoder that expects an rtl_tcp server can be fed
 * a recording through its own front end.
 *
 * Original code for the trunker benchmark harness (MIT OR Apache-2.0). It
 * contains no code from any decoder; it speaks only the public rtl_tcp wire
 * protocol (12-byte "RTL0" greeting, 5-byte big-endian commands, U8 IQ out).
 *
 * The emulated dongle honours SET_CENTER_FREQ, SET_SAMPLE_RATE and
 * SET_FREQ_CORRECTION. For each request it mixes the recording so the
 * requested frequency is at DC, low-passes and rationally resamples to the
 * requested rate (Kaiser-windowed sinc, ~80 dB), applies an AGC (like a
 * tuner AGC: one gain per 32768-sample input block, smoothed 0.8/0.2, a time
 * constant of about 25 ms at 6 MS/s and 60 ms at 2.4 MS/s) and quantises to
 * unsigned 8 bit around 127.5 (floor, so a DC offset of -0.5 LSB, harmless
 * because DC sits a quarter of the sample rate away from the channel).
 *
 * A channel the recording does not contain (outside its Nyquist band) is not
 * synthesised: the stream then carries only quantisation-level noise, so a
 * decoder can never "decode" a wrapped-around neighbour.
 *
 * Pacing: input samples are released at `speed` x real time (default 1.0).
 * Every 0.1 s of recording, and on every command, a line goes to the log:
 *   T <wall_s> <input_sample>            progress
 *   C <wall_s> <input_sample> <cmd> <param> [note]   command received
 *   E <wall_s> <input_sample>            end of recording
 *
 * Build: cc -O2 -o iq_rtltcp_replay iq_rtltcp_replay.c -lm
 * Usage: iq_rtltcp_replay <file> <s16|cf32> <data_offset> <data_bytes>
 *          <fs_in> <centre_hz> <port> <log> [speed] [chan_offset_frac]
 *   chan_offset_frac: the client tunes this fraction of its sample rate above
 *   the channel it wants (used only to decide whether the wanted channel is
 *   inside the recording); default 0.25.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <math.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define IN_BLOCK 32768          /* input complex samples per block */
#define MAX_TAPS_PER_PHASE 128
#define AGC_TARGET_RMS 40.0     /* per-component RMS in U8 counts */
#define CHANNEL_HALF_WIDTH 6250.0

static double now_s(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return ts.tv_sec + ts.tv_nsec * 1e-9;
}

static uint64_t gcd64(uint64_t a, uint64_t b) {
    while (b) { uint64_t t = a % b; a = b; b = t; }
    return a;
}

static double bessel_i0(double x) {
    double sum = 1.0, term = 1.0;
    for (int k = 1; k < 50; k++) {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        if (term < 1e-12 * sum) break;
    }
    return sum;
}

typedef struct {
    uint64_t L, M;            /* output rate = fs_in * L / M */
    int taps_per_phase;
    float *h;                 /* [phase][tap], phase-major, length L*taps */
    uint64_t out_index;       /* output samples produced since (re)start */
    uint64_t in_base;         /* input history index at (re)start */
} Resampler;

static void resampler_free(Resampler *r) { free(r->h); r->h = NULL; }

/* Design a polyphase low-pass for fs_in -> fs_out. Cutoff at 0.5*fs_out
 * (or 0.5*fs_in if lower), transition 0.2*min(fs). */
static int resampler_init(Resampler *r, double fs_in, double fs_out) {
    uint64_t g = gcd64((uint64_t)fs_in, (uint64_t)fs_out);
    r->L = (uint64_t)fs_out / g;
    r->M = (uint64_t)fs_in / g;
    if (r->L > 4096) return -1;
    double fs_proto = fs_in * r->L;
    double fmin = fs_out < fs_in ? fs_out : fs_in;
    double cutoff = 0.5 * fmin / fs_proto;          /* cycles/sample */
    double dw = 2.0 * M_PI * 0.2 * fmin / fs_proto;  /* rad/sample */
    double atten = 80.0;
    double beta = 0.1102 * (atten - 8.7);
    int n = (int)ceil((atten - 8.0) / (2.285 * dw)) + 1;
    int tpp = (n + (int)r->L - 1) / (int)r->L;
    if (tpp > MAX_TAPS_PER_PHASE) tpp = MAX_TAPS_PER_PHASE;
    n = tpp * (int)r->L;
    r->taps_per_phase = tpp;
    r->h = calloc((size_t)n, sizeof(float));
    if (!r->h) return -1;
    double mid = (n - 1) / 2.0, i0b = bessel_i0(beta);
    for (int i = 0; i < n; i++) {
        double t = i - mid;
        double s = t == 0 ? 2.0 * cutoff : sin(2.0 * M_PI * cutoff * t) / (M_PI * t);
        double w = bessel_i0(beta * sqrt(1.0 - (t / mid) * (t / mid))) / i0b;
        /* store phase-major: tap i belongs to phase i % L, slot i / L */
        r->h[(i % r->L) * tpp + i / r->L] = (float)(s * w * r->L);
    }
    r->out_index = 0;
    return 0;
}

/* rtl_tcp state requested by the client */
typedef struct {
    uint32_t freq, rate;
    int32_t ppm;
    int have_freq, have_rate;
} Dongle;

int main(int argc, char **argv) {
    if (argc < 9) {
        fprintf(stderr, "usage: %s file s16|cf32 data_offset data_bytes fs_in centre_hz port log [speed] [chan_offset_frac]\n", argv[0]);
        return 2;
    }
    const char *path = argv[1];
    int is_s16 = strcmp(argv[2], "s16") == 0;
    long long data_offset = atoll(argv[3]);
    long long data_bytes = atoll(argv[4]);
    double fs_in = atof(argv[5]);
    double centre = atof(argv[6]);
    int port = atoi(argv[7]);
    FILE *log = fopen(argv[8], "w");
    double speed = argc > 9 ? atof(argv[9]) : 1.0;
    double chan_frac = argc > 10 ? atof(argv[10]) : 0.25;
    if (!log) { perror("log"); return 1; }
    setvbuf(log, NULL, _IOLBF, 0);

    FILE *in = fopen(path, "rb");
    if (!in) { perror("input"); return 1; }
    if (fseeko(in, data_offset, SEEK_SET) != 0) { perror("seek"); return 1; }
    int bytes_per_sample = is_s16 ? 4 : 8;
    long long total_in = data_bytes / bytes_per_sample;

    int ls = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(ls, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in addr = {0};
    addr.sin_family = AF_INET;
    addr.sin_port = htons((uint16_t)port);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(ls, (struct sockaddr *)&addr, sizeof addr) || listen(ls, 1)) { perror("bind"); return 1; }
    fprintf(log, "L %.6f listening %d\n", now_s(), port);
    int cs = accept(ls, NULL, NULL);
    if (cs < 0) { perror("accept"); return 1; }
    close(ls);
    setsockopt(cs, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    unsigned char hello[12] = {'R', 'T', 'L', '0', 0, 0, 0, 5, 0, 0, 0, 29}; /* R820T, 29 gains */
    if (send(cs, hello, 12, MSG_NOSIGNAL) != 12) { perror("send"); return 1; }

    Dongle d = {0};
    Resampler rs = {0};
    /* history of mixed input: keep taps_per_phase samples before block */
    size_t hist_cap = IN_BLOCK + MAX_TAPS_PER_PHASE + 8;
    float *xr = calloc(hist_cap, sizeof(float)), *xi = calloc(hist_cap, sizeof(float));
    void *raw = malloc((size_t)IN_BLOCK * bytes_per_sample);
    unsigned char *out = malloc((size_t)IN_BLOCK * 2 * 4 + 64);
    float *outf = malloc((size_t)IN_BLOCK * 2 * 4 * sizeof(float) + 64);
    unsigned char cmdbuf[5];
    int cmdlen = 0;
    long long in_pos = 0;             /* input samples consumed */
    long long hist_len = 0;           /* valid samples in xr/xi (history + block) */
    double phase = 0.0, dphase = 0.0;
    int blank = 0;
    double agc = 0.0;                 /* 0 = uninitialised */
    double t0 = 0.0, next_mark = 0.0;
    unsigned dither = 12345;
    int need_reconfig = 1;

    while (1) {
        /* drain pending commands */
        struct pollfd pfd = {cs, POLLIN, 0};
        int wait_ms = (d.have_rate && d.have_freq) ? 0 : 50;
        while (poll(&pfd, 1, wait_ms) > 0 && (pfd.revents & POLLIN)) {
            ssize_t n = recv(cs, cmdbuf + cmdlen, 5 - cmdlen, 0);
            if (n <= 0) { fprintf(log, "X %.6f %lld client-closed\n", now_s(), in_pos); goto done; }
            cmdlen += (int)n;
            if (cmdlen < 5) continue;
            cmdlen = 0;
            uint32_t p = ((uint32_t)cmdbuf[1] << 24) | ((uint32_t)cmdbuf[2] << 16) | ((uint32_t)cmdbuf[3] << 8) | cmdbuf[4];
            fprintf(log, "C %.6f %lld %d %d\n", now_s(), in_pos, cmdbuf[0], (int32_t)p);
            if (cmdbuf[0] == 0x01) { d.freq = p; d.have_freq = 1; need_reconfig = 1; }
            else if (cmdbuf[0] == 0x02) { d.rate = p; d.have_rate = 1; need_reconfig = 2; }
            else if (cmdbuf[0] == 0x05) { d.ppm = (int32_t)p; need_reconfig = 1; }
            wait_ms = (d.have_rate && d.have_freq) ? 0 : 50;
        }
        if (!(d.have_rate && d.have_freq)) continue;
        if (need_reconfig) {
            if (need_reconfig == 2 || !rs.h) {
                resampler_free(&rs);
                if (resampler_init(&rs, fs_in, (double)d.rate)) { fprintf(log, "X %.6f bad-rate %u\n", now_s(), d.rate); goto done; }
                rs.in_base = (uint64_t)in_pos;
                rs.out_index = 0;
                hist_len = 0;
            }
            /* actual LO for a nominal crystal when the client asks for ppm correction */
            double lo = (double)d.freq / (1.0 + d.ppm * 1e-6);
            double offset = lo - centre;
            dphase = -2.0 * M_PI * offset / fs_in;
            double chan = lo - chan_frac * d.rate;
            blank = fabs(chan - centre) > 0.5 * fs_in - CHANNEL_HALF_WIDTH;
            fprintf(log, "N %.6f %lld lo=%.1f offset=%.1f chan=%.1f blank=%d L=%llu M=%llu tpp=%d\n", now_s(), in_pos, lo, offset, chan,
                    blank, (unsigned long long)rs.L, (unsigned long long)rs.M, rs.taps_per_phase);
            need_reconfig = 0;
            if (t0 == 0.0) { t0 = now_s(); next_mark = 0.0; }
        }
        if (in_pos >= total_in) { fprintf(log, "E %.6f %lld\n", now_s(), in_pos); break; }

        /* read and mix one block */
        long long want = total_in - in_pos < IN_BLOCK ? total_in - in_pos : IN_BLOCK;
        size_t got = fread(raw, (size_t)bytes_per_sample, (size_t)want, in);
        if (got == 0) { fprintf(log, "E %.6f %lld short-read\n", now_s(), in_pos); break; }
        int tpp = rs.taps_per_phase;
        /* keep the last tpp-1 samples as history */
        long long keep = hist_len < tpp - 1 ? hist_len : tpp - 1;
        memmove(xr, xr + (hist_len - keep), (size_t)keep * sizeof(float));
        memmove(xi, xi + (hist_len - keep), (size_t)keep * sizeof(float));
        long long hist_start = in_pos - keep;  /* absolute input index of xr[0] */
        double c = cos(phase), s = sin(phase), dc = cos(dphase), ds = sin(dphase);
        for (size_t i = 0; i < got; i++) {
            double re, im;
            if (is_s16) { int16_t *q = raw; re = q[2 * i] / 32768.0; im = q[2 * i + 1] / 32768.0; }
            else { float *q = raw; re = q[2 * i]; im = q[2 * i + 1]; }
            xr[keep + i] = (float)(re * c - im * s);
            xi[keep + i] = (float)(re * s + im * c);
            double nc = c * dc - s * ds;
            s = s * dc + c * ds;
            c = nc;
        }
        phase = fmod(atan2(s, c), 2.0 * M_PI);
        hist_len = keep + (long long)got;
        long long new_pos = in_pos + (long long)got;

        /* produce outputs whose newest input sample is within the block */
        size_t nout = 0;
        double sumsq = 0.0;
        while (1) {
            uint64_t num = rs.out_index * rs.M;
            uint64_t base = rs.in_base + num / rs.L;    /* newest input index used */
            uint64_t ph = num % rs.L;
            if ((long long)base >= new_pos) break;
            long long rel = (long long)base - hist_start;
            if (rel < tpp - 1) { rs.out_index++; continue; } /* warm-up after reset */
            const float *h = rs.h + ph * tpp;
            float ar = 0, ai = 0;
            for (int k = 0; k < tpp; k++) { ar += h[k] * xr[rel - k]; ai += h[k] * xi[rel - k]; }
            outf[2 * nout] = ar;
            outf[2 * nout + 1] = ai;
            sumsq += (double)ar * ar + (double)ai * ai;
            nout++;
            rs.out_index++;
        }
        if (nout) {
            double rms = sqrt(sumsq / (2.0 * nout)) + 1e-12;
            double want_gain = AGC_TARGET_RMS / rms;
            agc = agc == 0.0 ? want_gain : 0.8 * agc + 0.2 * want_gain;
            for (size_t i = 0; i < 2 * nout; i++) {
                double v;
                if (blank) { dither = dither * 1103515245u + 12345u; v = 127.5 + ((dither >> 16) & 1 ? 0.5 : -0.5); }
                else v = outf[i] * agc + 127.5;
                if (v < 0) v = 0;
                if (v > 255) v = 255;
                out[i] = (unsigned char)(v >= 255.0 ? 255.0 : floor(v));
            }
            size_t len = 2 * nout, sent = 0;
            while (sent < len) {
                ssize_t n = send(cs, out + sent, len - sent, MSG_NOSIGNAL);
                if (n <= 0) { fprintf(log, "X %.6f %lld send-failed\n", now_s(), in_pos); goto done; }
                sent += (size_t)n;
            }
        }
        in_pos = new_pos;

        /* pacing and progress marks */
        double tgt = t0 + (double)in_pos / fs_in / speed;
        double now = now_s();
        if (tgt > now) {
            struct timespec ts = {(time_t)(tgt - now), (long)(fmod(tgt - now, 1.0) * 1e9)};
            nanosleep(&ts, NULL);
        }
        while ((double)in_pos / fs_in >= next_mark) {
            fprintf(log, "T %.6f %lld\n", now_s(), in_pos);
            next_mark += 0.1;
        }
    }
done:
    fflush(log);
    shutdown(cs, SHUT_RDWR);
    close(cs);
    return 0;
}
