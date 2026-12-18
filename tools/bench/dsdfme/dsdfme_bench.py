#!/usr/bin/env python3
"""Benchmark harness for DSD-FME on wideband IQ recordings (trunker #160).

DSD-FME has no IQ-file input. It takes demodulated audio (pulse, 48 kHz mono
WAV, TCP audio), OP25 symbol captures, or IQ from an RTL-SDR, either local or
over rtl_tcp. To test DSD-FME's own front end (its FM discriminator, filters
and symbol recovery), this harness serves the recording as an emulated RTL-SDR
on the rtl_tcp protocol (iq_rtltcp_replay.c, original code) and points
`dsd-fme -i rtltcp:...` at it. The emulated dongle honours DSD-FME's retunes,
so DSD-FME's own trunk following (-T) works within the recording's bandwidth.

Clean room: DSD-FME is driven only as a separate process, through its CLI and
its console log. Nothing here imports or contains DSD-FME source.

Raw TSBK octets: stock DSD-FME prints standard TSBKs only after interpreting
them. The benchmark build carries a local 7-line patch
(patch/bench-tsbk-print.patch, outside the trunker repo) that prints every
TSBK block with its CRC verdict as a `BENCHTSBK` line. It changes no decode
logic. With a stock binary the harness still runs, but yields no TSBK octets.

Timestamps: the replay is paced at 1x real time (DSD-FME's trunking hang
timers are wall-clock), and each console line is stamped on arrival and mapped
to recording time through the replay server's progress log. So `t` is the
recording position being streamed when the line arrived (accuracy ~0.1 s).
A voice LDU is stamped at its last IMBE codeword, as the other decoders
stamp an LDU when it is complete.

What is kept (CLAUDE.md, competitor outputs): the console log is filtered
before it reaches the disk. Lines the normaliser reads (TSBK blocks, tuning,
grants, LDU syncs, IMBE codewords, call link control and the algorithm ID)
are written; every other line is written empty, keeping only its arrival
time, so the normaliser's line counting still holds.

A one-receiver decoder cannot watch the control channel and follow voice
at the same time, so the benchmark runs two CONFIGS per recording: `cc`
(parked on the control channel; its TSBKs) and `trunk` (-T; its voice and
calls), and `merge` joins them into one normalised file.

Usage:
  dsdfme_bench.py run --dsdfme BIN --recording FILE --centre HZ --fs S/s \
      --cc HZ --config cc|trunk --label NAME --out-dir DIR
      [--bw N] [--mod q|a|c] [--frame 1|t|a] [--trunk] [--ppm N] [--vol N] [--extra "..."]
      (the flags override the config's settings; the sweep used them)
  dsdfme_bench.py normalize --raw-dir DIR --label NAME --out FILE.jsonl
  dsdfme_bench.py merge --cc CC.jsonl --trunk TRUNK.jsonl --out FILE.jsonl
  dsdfme_bench.py capture --recording FILE --centre HZ --fs S/s --lo HZ \
      --rate S/s --out FILE.u8 [--speed 20]
      (the emulated dongle's U8 stream at one LO, to check that the
      emulator is transparent by decoding it with trunker)

Python 3 standard library only.
"""

import argparse
import bisect
import json
import os
import re
import shlex
import signal
import socket
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import normalized  # noqa: E402

ANSI = re.compile(r"\x1b\[[0-9;]*m")
TAIL_WAIT_S = 8.0  # let DSD-FME finish after the recording ends
REPLAY_SRC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "iq_rtltcp_replay.c")
IMBE_PER_LDU = 9
# Console lines are stamped on arrival from a replay paced at 1x: about this good.
TIME_RESOLUTION_S = 0.1

# Chosen by the sweep (docs/BENCHMARK.md): RTL bandwidth 16 kHz and the QPSK
# optimisations gave the most CRC-valid TSBKs; for trunk following, -f1 gave
# more voice than -ft on RUSH1M. Gain 0 = tuner AGC, ppm 0, volume 2 and the
# trunk hang time are DSD-FME's defaults.
CONFIGS = {
    "cc": {"bw": 16, "mod": "q", "frame": "t", "trunk": False},
    "trunk": {"bw": 16, "mod": "q", "frame": "1", "trunk": True},
}

# rtl_tcp (a public protocol): a 12-byte greeting, then 5-byte commands.
RTLTCP_GREETING = 12
RTLTCP_SET_FREQ = 0x01
RTLTCP_SET_RATE = 0x02


# ----------------------------------------------------------------- recording
def describe_recording(path, centre_hz, fs):
    """Return (format, data_offset, data_bytes, fs, centre_hz) for a recording:
    an int16 IQ WAV/RF64 (SDRconnect) or raw CF32."""
    wav = normalized.wav_layout(path)
    if wav is None:
        return "cf32", 0, os.path.getsize(path), fs, centre_hz
    data_off, data_len, wav_fs, channels, bits = wav
    if (channels, bits) != (2, 16):
        sys.exit(f"unsupported WAV: {channels} channels, {bits} bits")
    if wav_fs != fs:
        sys.exit(f"WAV rate {wav_fs} != --fs {fs}")
    return "s16", data_off, data_len, fs, centre_hz


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def build_replay(src, out_dir):
    exe = os.path.join(out_dir, "iq_rtltcp_replay")
    if not os.path.exists(exe) or os.path.getmtime(exe) < os.path.getmtime(src):
        tmp = f"{exe}.{os.getpid()}"
        subprocess.run(["cc", "-O3", "-o", tmp, src, "-lm"], check=True)
        os.replace(tmp, exe)
    return exe


def tool_version(dsdfme):
    src_dir = os.path.dirname(os.path.dirname(os.path.abspath(dsdfme)))
    try:
        sha = subprocess.run(["git", "-C", src_dir, "rev-parse", "HEAD"], capture_output=True,
                             text=True, check=True).stdout.strip()
        dirty = subprocess.run(["git", "-C", src_dir, "status", "--porcelain", "--untracked-files=no"],
                               capture_output=True, text=True).stdout.strip()
        return sha + ("+bench-tsbk-print" if dirty else "")
    except (subprocess.CalledProcessError, FileNotFoundError):
        return "unknown"


# ----------------------------------------------------------------------- run
def run(args):
    raw_dir = os.path.join(args.out_dir, "raw")
    os.makedirs(raw_dir, exist_ok=True)
    fmt, off, nbytes, fs, centre = describe_recording(args.recording, args.centre, args.fs)
    replay = build_replay(REPLAY_SRC, raw_dir)
    port = free_port()
    base = os.path.join(raw_dir, args.label)
    replay_log = base + ".replay.log"
    rtl = f"rtltcp:127.0.0.1:{port}:{args.cc}:{args.gain}:{args.ppm}:{args.bw}:0:{args.vol}"
    dsd_cmd = [args.dsdfme, f"-f{args.frame}", f"-m{args.mod}", "-i", rtl, "-o", "null", "-Z"]
    if args.trunk:
        dsd_cmd.append("-T")
    dsd_cmd += shlex.split(args.extra)
    replay_cmd = [replay, args.recording, fmt, str(off), str(nbytes), str(fs), str(centre), str(port),
                  replay_log, str(args.speed)]
    meta = {"decoder": "dsd-fme", "version": tool_version(args.dsdfme), "recording": args.recording,
            "format": fmt, "fs": fs, "centre_hz": centre, "cc_hz": args.cc,
            "dsdfme_cmd": dsd_cmd, "replay_cmd": replay_cmd, "speed": args.speed}

    server = subprocess.Popen(replay_cmd)
    for _ in range(100):  # wait for the listening line
        if os.path.exists(replay_log) and os.path.getsize(replay_log) > 0:
            break
        time.sleep(0.05)
    timefile = base + ".time"
    dsd = subprocess.Popen(["/usr/bin/time", "-v", "-o", timefile] + dsd_cmd, stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    lines = []

    def reader():
        buf = b""
        for chunk in iter(lambda: dsd.stderr.read1(65536), b""):
            now = time.time()
            buf += chunk
            *done, buf = buf.split(b"\n")
            for ln in done:
                lines.append((now, ln.decode("utf-8", "replace")))
        if buf:
            lines.append((time.time(), buf.decode("utf-8", "replace")))

    th = threading.Thread(target=reader, daemon=True)
    th.start()
    server.wait()
    deadline = time.time() + TAIL_WAIT_S
    while dsd.poll() is None and time.time() < deadline:
        time.sleep(0.2)
    if dsd.poll() is None:
        # /usr/bin/time forwards nothing; signal DSD-FME itself (our grandchild)
        for pid in normalized.child_pids(dsd.pid):
            os.kill(pid, signal.SIGINT)
        try:
            dsd.wait(timeout=10)
        except subprocess.TimeoutExpired:
            for pid in normalized.child_pids(dsd.pid):
                os.kill(pid, signal.SIGKILL)
            dsd.wait()
    th.join(timeout=10)
    with open(base + ".err.tsv", "w") as f:
        for t, ln in lines:
            f.write(f"{t:.6f}\t{kept_text(ANSI.sub('', ln))}\n")
    with open(base + ".meta.json", "w") as f:
        json.dump(meta, f, indent=1)
    print(f"{args.label}: {len(lines)} console lines, raw in {raw_dir}", file=sys.stderr)


def capture(args):
    """Write the emulated dongle's U8 stream for one LO and rate to a file."""
    fmt, off, nbytes, fs, centre = describe_recording(args.recording, args.centre, args.fs)
    port = free_port()
    log = args.out + ".replay.log"
    server = subprocess.Popen([build_replay(REPLAY_SRC, os.path.dirname(os.path.abspath(args.out))),
                               args.recording, fmt, str(off), str(nbytes), str(fs), str(centre), str(port),
                               log, str(args.speed)])
    try:
        for _ in range(100):  # wait for the listening line
            if os.path.exists(log) and os.path.getsize(log) > 0:
                break
            time.sleep(0.05)
        with socket.create_connection(("127.0.0.1", port)) as sock, open(args.out, "wb") as out:
            sock.sendall(bytes([RTLTCP_SET_RATE]) + args.rate.to_bytes(4, "big")
                         + bytes([RTLTCP_SET_FREQ]) + args.lo.to_bytes(4, "big"))
            skip = RTLTCP_GREETING
            for chunk in iter(lambda: sock.recv(1 << 20), b""):
                out.write(chunk[skip:])
                skip = max(0, skip - len(chunk))
    finally:
        server.wait(timeout=60)
        os.unlink(log)
    print(f"{args.out}: {os.path.getsize(args.out)} bytes of U8 IQ at {args.rate} S/s, LO {args.lo} Hz")


# ----------------------------------------------------------------- normalise
def crc16_ok(octets):
    """CRC-CCITT as TIA-102 uses it for TSBKs: poly 0x1021, init 0, xorout
    0xFFFF over octets 0-9, compared with octets 10-11."""
    crc = 0
    for b in octets[:10]:
        crc ^= b << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) & 0xFFFF if crc & 0x8000 else (crc << 1) & 0xFFFF
    return (crc ^ 0xFFFF) == (octets[10] << 8 | octets[11])


class Clock:
    """Map wall-clock arrival time to recording seconds via the replay log."""

    def __init__(self, replay_log, fs):
        self.wall, self.pos = [], []
        with open(replay_log) as f:
            for ln in f:
                p = ln.split()
                if len(p) >= 3 and p[0] in ("T", "E"):
                    self.wall.append(float(p[1]))
                    self.pos.append(int(p[2]) / fs)
        self.end = self.pos[-1] if self.pos else 0.0

    def __call__(self, w):
        if not self.wall:
            return None
        i = bisect.bisect_right(self.wall, w)
        if i == 0:
            return 0.0
        if i >= len(self.wall):
            return round(self.end, 3)
        w0, w1, p0, p1 = self.wall[i - 1], self.wall[i], self.pos[i - 1], self.pos[i]
        return round(p0 + (p1 - p0) * (w - w0) / (w1 - w0 or 1), 3)


TUNE = re.compile(r"Tuning to (\d+) Hz")
LDU = re.compile(r"Sync: [+-]P25p1 .*\b(LDU1|LDU2)\b")
# DSD-FME prints per IMBE codeword "err = [C0 errors] [total corrected errors, hex]"
IMBE = re.compile(r"^\s*IMBE [0-9A-F]+ err = \[(\d+)\] \[([0-9A-F]+)\]")
BENCH = re.compile(r"^BENCHTSBK (\d+) (-?\d+) (-?\d+) ([0-9A-F]{24})$")
# grant / grant update: "Group [2821] Source [9180201]" or "Group 1 [3975][0F87]",
# followed within two lines by "Frequency: 852.737500 MHz;"
GROUP = re.compile(r"\bGroup(?: \d)? \[(\d+)\](?:\[[0-9A-F]+\])?(?: Source \[(\d+)\])?")
FREQ_LINE = re.compile(r"^\s*Frequency: (\d+\.\d+) MHz;")
LC_USER = re.compile(r"Group Voice Channel User - Group (\d+) Source (\d+)")
ALG = re.compile(r"ALG ID: 0x([0-9A-F]{2})")
CLEAR_ALG = "80"
KEPT = (TUNE, LDU, IMBE, BENCH, GROUP, FREQ_LINE, LC_USER, ALG)


def kept_text(text):
    """`text` if the normaliser reads lines like it, else ''."""
    stripped = text.strip()
    if "Sync:" in text or any(rx.search(stripped) for rx in KEPT):
        return text
    return ""


def normalize(raw_dir, label, out_path):
    base = os.path.join(raw_dir, label)
    with open(base + ".meta.json") as f:
        meta = json.load(f)
    clock = Clock(base + ".replay.log", meta["fs"])
    timing = normalized.parse_time_v(base + ".time")
    run_line = {"kind": "run", "decoder": "dsd-fme", "version": meta["version"],
                "config": " ".join(shlex.quote(a) for a in meta["dsdfme_cmd"]) + "\nfront end, emulated RTL-SDR "
                          "over rtl_tcp: " + " ".join(shlex.quote(a) for a in meta["replay_cmd"]),
                "clock": "wall", "time_resolution_s": TIME_RESOLUTION_S,
                "timestamps": "recording position streamed when the console line arrived (1x paced replay); "
                              "a voice LDU at its last IMBE codeword",
                "imbe_errors": "per codeword: mbelib total corrected errors (DSD-FME 'err = [c0] [total]')"}
    run_line.update({k: timing.get(k) for k in ("cpu_user_s", "cpu_sys_s", "wall_s", "max_rss_kb")})
    records = []
    cc_hz = int(meta["cc_hz"])
    freq = cc_hz
    call = None
    grants = {}             # freq_hz -> (talkgroup, source) from the latest grant
    pending_group = None    # (talkgroup, source, lines left) awaiting its Frequency line
    pending_ldu = None
    rows = []
    with open(base + ".err.tsv") as f:
        for ln in f:
            w, _, text = ln.rstrip("\n").partition("\t")
            try:
                rows.append((float(w), text))
            except ValueError:
                continue  # a line without its arrival time

    def close_call(t_end):
        nonlocal call
        if call and call["ldus"] > 0:
            records.append({"kind": "call", "start": call["start"], "end": t_end, "freq_hz": call["freq"],
                            "talkgroup": call["tg"], "source": call["src"], "encrypted": call["enc"],
                            "ldus": call["ldus"]})
        call = None

    def flush_ldu():
        nonlocal pending_ldu
        if pending_ldu and pending_ldu["errs"]:
            errs = pending_ldu["errs"]
            records.append({"kind": "voice", "t": pending_ldu["t"], "freq_hz": pending_ldu["freq"],
                            "frame": pending_ldu["frame"],
                            "imbe_errors": errs if len(errs) == IMBE_PER_LDU else None})
            if call is not None:
                call["ldus"] += 1
        pending_ldu = None

    for w, text in rows:
        t = clock(w)
        m = BENCH.match(text.strip())
        if m:
            octets = bytes.fromhex(m.group(4))
            if int(m.group(2)) == 0 and crc16_ok(octets):
                records.append({"kind": "tsbk", "t": t, "octets": octets[:10].hex()})
            continue
        m = TUNE.search(text)
        if m:
            flush_ldu()
            close_call(t)
            freq = int(m.group(1))
            if freq != cc_hz:
                tg, src = grants.get(freq, (None, None))
                call = {"start": t, "freq": freq, "tg": tg, "src": src, "enc": None, "ldus": 0}
            continue
        m = LDU.search(text)
        if m:
            flush_ldu()
            pending_ldu = {"t": t, "freq": freq, "frame": m.group(1), "errs": []}
            continue
        m = IMBE.match(text)
        if m and pending_ldu is not None:
            pending_ldu["errs"].append(int(m.group(2), 16))
            pending_ldu["t"] = t  # an LDU is stamped when its last codeword arrives
            if len(pending_ldu["errs"]) == IMBE_PER_LDU:
                flush_ldu()
            continue
        if "Sync:" in text:
            flush_ldu()
        m = GROUP.search(text)
        if m:
            pending_group = (int(m.group(1)), int(m.group(2)) if m.group(2) else None, 2)
        elif pending_group:
            fm = FREQ_LINE.match(text)
            if fm:
                grants[round(float(fm.group(1)) * 1e6)] = pending_group[:2]
                pending_group = None
            else:
                left = pending_group[2] - 1
                pending_group = (pending_group[0], pending_group[1], left) if left > 0 else None
        if call is not None:
            u = LC_USER.search(text)
            if u:
                if call["tg"] is None:
                    call["tg"] = int(u.group(1))
                if int(u.group(2)) > 0 and call["src"] is None:
                    call["src"] = int(u.group(2))
            a = ALG.search(text)
            if a:
                call["enc"] = a.group(1) != CLEAR_ALG
    flush_ldu()
    close_call(round(clock.end, 3))
    normalized.write_jsonl(out_path, [run_line] + records)
    n_t = sum(r["kind"] == "tsbk" for r in records)
    n_v = sum(r["kind"] == "voice" for r in records)
    n_c = sum(r["kind"] == "call" for r in records)
    print(json.dumps({"label": label, "tsbks": n_t, "voice_ldus": n_v, "calls": n_c, **timing}))


def merge(cc_path, trunk_path, out_path):
    """One normalised file from the two configs: TSBKs from `cc`, voice and
    calls from `trunk`; CPU summed, wall time and memory the larger."""
    cc, trunk = normalized.read_jsonl(cc_path), normalized.read_jsonl(trunk_path)
    run_cc, run_tr = cc[0], trunk[0]
    run = {"kind": "run", "decoder": "dsd-fme", "version": run_cc["version"],
           "config": f"TSBKs from:\n{run_cc['config']}\nvoice and calls from:\n{run_tr['config']}",
           "clock": "wall", "time_resolution_s": run_cc.get("time_resolution_s"),
           "timestamps": run_cc["timestamps"], "imbe_errors": run_cc["imbe_errors"]}
    for k in ("cpu_user_s", "cpu_sys_s"):
        run[k] = round((run_cc.get(k) or 0) + (run_tr.get(k) or 0), 2)
    for k in ("wall_s", "max_rss_kb"):
        run[k] = max(run_cc.get(k) or 0, run_tr.get(k) or 0)
    rows = [r for r in cc[1:] if r["kind"] == "tsbk"] + [r for r in trunk[1:] if r["kind"] in ("voice", "call")]
    normalized.write_jsonl(out_path, [run] + rows)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--dsdfme", required=True)
    r.add_argument("--recording", required=True)
    r.add_argument("--centre", type=int, required=True, help="recording centre, Hz")
    r.add_argument("--fs", type=int, required=True, help="recording sample rate, S/s")
    r.add_argument("--cc", type=int, required=True)
    r.add_argument("--config", choices=list(CONFIGS), required=True)
    r.add_argument("--label", required=True)
    r.add_argument("--out-dir", required=True)
    r.add_argument("--bw", type=int, help="RTL bandwidth, kHz (default: the config's)")
    r.add_argument("--mod", help="modulation optimisation (default: the config's)")
    r.add_argument("--frame", help="frame type (default: the config's)")
    r.add_argument("--trunk", action="store_true", default=None, help="trunk-follow (-T)")
    r.add_argument("--ppm", type=int, default=0)
    r.add_argument("--gain", type=int, default=0)
    r.add_argument("--vol", type=int, default=2)
    r.add_argument("--speed", type=float, default=1.0)
    r.add_argument("--extra", default="")
    n = sub.add_parser("normalize")
    n.add_argument("--raw-dir", required=True)
    n.add_argument("--label", required=True)
    n.add_argument("--out", required=True)
    m = sub.add_parser("merge")
    m.add_argument("--cc", required=True, help="normalised output of the cc config")
    m.add_argument("--trunk", required=True, help="normalised output of the trunk config")
    m.add_argument("--out", required=True)
    c = sub.add_parser("capture")
    c.add_argument("--recording", required=True)
    c.add_argument("--centre", type=int, required=True)
    c.add_argument("--fs", type=int, required=True)
    c.add_argument("--lo", type=int, required=True, help="dongle LO to request, Hz")
    c.add_argument("--rate", type=int, required=True, help="dongle sample rate to request, S/s")
    c.add_argument("--speed", type=float, default=20.0, help="replay speed (x real time)")
    c.add_argument("--out", required=True)
    a = ap.parse_args()
    if a.cmd == "run":
        for key, value in CONFIGS[a.config].items():
            if getattr(a, key) is None:
                setattr(a, key, value)
        run(a)
    elif a.cmd == "normalize":
        normalize(a.raw_dir, a.label, a.out)
    elif a.cmd == "merge":
        merge(a.cc, a.trunk, a.out)
    else:
        capture(a)


if __name__ == "__main__":
    main()
