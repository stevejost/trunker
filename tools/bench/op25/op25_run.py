#!/usr/bin/env python3
"""Run OP25 (boatbod) on one IQ recording, as a separate process, for the
trunker head-to-head benchmark (#160).

Clean room: this script never imports OP25 and contains none of its code.
It writes an OP25 config file (multi_rx.py JSON) or builds an rx.py command
line, starts OP25's own app under /usr/bin/time -v, waits until OP25 has read
the whole recording, lets it drain, and stops it with SIGINT. The lines of
OP25's log that op25_normalize.py reads go to <out-dir>/stderr.log, and it
turns them into the benchmark's normalised JSONL.

Python 3 stdlib only.

Input handling (no IQ file is ever converted to disk):
  * SDRconnect RF64/RIFF WAV (int16 IQ): multi_rx 'iqsrc' device reads the WAV
    directly, skipping the header with iq_seek. rx.py cannot read int16, so in
    rx mode the WAV is converted to CF32 on the fly through a named pipe.
  * CF32: multi_rx uses a gr-osmosdr 'file=' device; rx.py uses -F.
  * U8 (RTL-SDR): multi_rx 'iqsrc' with iq_size 1, unsigned.

OP25 plays files through a throttle at the recording's sample rate, so a run
takes about as long as the recording. Its log timestamps are wall clock; the
runner records when OP25 first read the file and when it reached the end, so
the normaliser can map wall time to recording time.

Only the log lines op25_normalize.py reads (TSBKs, voice LDUs and IMBE
codewords, tuning and call follow/release) are written to stderr.log; the
benchmark keeps nothing else a competitor prints (CLAUDE.md).
"""

import argparse
import array
import json
import os
import re
import signal
import struct
import subprocess
import sys
import threading
import time

POLL_S = 0.05            # how often to sample OP25's read position
DRAIN_S = 5.0            # time allowed after EOF for OP25's buffers to empty
STOP_GRACE_S = 20.0      # time allowed after SIGINT before SIGKILL
DUMMY_TGID = 65533       # whitelist entry that keeps the CC receiver on the CC
# Markers of the stderr lines op25_normalize.py reads; all others are dropped.
KEPT_LINES = re.compile(rb" TSBK: | LDU[12]: | IMBE \(|Tuning to frequency|set control channel|"
                        rb"Unable to tune|voice (?:update|preempt):|releasing:|grp_v_ch_usr")


def parse_args():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--op25-apps", required=True,
                   help="OP25 apps dir (op25/gr-op25_repeater/apps)")
    p.add_argument("--op25-prefix", required=True,
                   help="OP25 install prefix (for PYTHONPATH and LD_LIBRARY_PATH)")
    p.add_argument("--recording", required=True)
    p.add_argument("--format", choices=["auto", "wav", "cf32", "u8"], default="auto")
    p.add_argument("--rate", type=int, default=0, help="sample rate (WAV: from header)")
    p.add_argument("--center-hz", type=int, default=0,
                   help="recording centre frequency (default: parsed from file name)")
    p.add_argument("--cc-hz", type=int, required=True, help="control channel frequency")
    p.add_argument("--app", choices=["multi", "rx"], default="multi")
    p.add_argument("--voice-receivers", type=int, default=12,
                   help="multi: voice receivers besides the dedicated CC receiver")
    p.add_argument("--lo-hz", type=int, default=0,
                   help="SDR LO error in Hz: signals sit this much below nominal; "
                        "the device centre is declared as centre+lo_hz")
    p.add_argument("--gain-mu", type=float, default=None, help="rx.py -G")
    p.add_argument("--costas-alpha", type=float, default=None, help="rx.py -C")
    p.add_argument("--excess-bw", type=float, default=0.2)
    p.add_argument("--filter-type", default="rc", help="multi: channel filter_type")
    p.add_argument("--freq-error-tracking", action="store_true", help="rx.py -X")
    p.add_argument("--verbosity", type=int, default=10)
    p.add_argument("--udp-port", type=int, default=23999,
                   help="audio/terminal UDP port base (nothing needs to listen)")
    p.add_argument("--out-dir", required=True)
    p.add_argument("--python", default=sys.executable)
    return p.parse_args()


def wav_layout(path):
    """Return (data_offset_bytes, data_bytes, rate, channels, bits) of a
    RIFF or RF64 WAV."""
    with open(path, "rb") as f:
        head = f.read(65536)
    magic = head[:4]
    if magic not in (b"RIFF", b"RF64") or head[8:12] != b"WAVE":
        raise ValueError("not a WAV file: %s" % path)
    pos, rate, channels, bits, ds64_data = 12, 0, 0, 0, None
    while pos + 8 <= len(head):
        cid = head[pos:pos + 4]
        size = struct.unpack("<I", head[pos + 4:pos + 8])[0]
        body = pos + 8
        if cid == b"ds64":
            ds64_data = struct.unpack("<Q", head[body + 8:body + 16])[0]
        elif cid == b"fmt ":
            _, channels, rate, _, _, bits = struct.unpack("<HHIIHH", head[body:body + 16])
        elif cid == b"data":
            if size == 0xFFFFFFFF and ds64_data is not None:
                size = ds64_data
            file_size = os.path.getsize(path)
            size = min(size, file_size - body)
            return body, size, rate, channels, bits
        pos = body + size + (size & 1)
    raise ValueError("no data chunk in %s" % path)


def detect(args):
    """Fill in format, rate, centre and duration for the recording."""
    rec = {"path": os.path.abspath(args.recording)}
    fmt = args.format
    with open(rec["path"], "rb") as f:
        magic = f.read(4)
    if fmt == "auto":
        if magic in (b"RIFF", b"RF64"):
            fmt = "wav"
        elif rec["path"].endswith((".u8", "_u8.iq", ".cu8")):
            fmt = "u8"
        else:
            fmt = "cf32"
    rec["format"] = fmt
    size = os.path.getsize(rec["path"])
    if fmt == "wav":
        off, nbytes, rate, ch, bits = wav_layout(rec["path"])
        if ch != 2 or bits != 16:
            raise ValueError("expected 16-bit stereo IQ WAV, got %d ch %d bit" % (ch, bits))
        rec.update(data_offset=off, data_bytes=nbytes, rate=rate,
                   samples=nbytes // 4)
    else:
        if not args.rate:
            raise ValueError("--rate is required for raw %s files" % fmt)
        bps = 8 if fmt == "cf32" else 2
        rec.update(data_offset=0, data_bytes=size, rate=args.rate, samples=size // bps)
    centre = args.center_hz
    if not centre:
        m = re.search(r"_(\d{9})HZ", rec["path"]) or re.search(r"_(\d{9})_", rec["path"])
        if not m:
            raise ValueError("cannot parse the centre frequency from the file name; use --center-hz")
        centre = int(m.group(1))
    rec["center_hz"] = centre
    rec["duration_s"] = rec["samples"] / float(rec["rate"])
    return rec


def multi_config(args, rec, run_dir):
    """Build the multi_rx.py JSON config: one dedicated CC receiver plus
    N voice receivers on one file device."""
    centre = rec["center_hz"] + args.lo_hz
    if rec["format"] == "wav":
        device = {"args": "iqsrc", "iq_file": rec["path"],
                  "iq_seek": rec["data_offset"] // 2, "iq_size": 2, "iq_signed": True,
                  "frequency": centre, "offset": 0, "rate": rec["rate"],
                  "ppm": 0.0, "gains": "", "name": "sdr0", "tunable": False}
    elif rec["format"] == "u8":
        device = {"args": "iqsrc", "iq_file": rec["path"], "iq_seek": 0,
                  "iq_size": 1, "iq_signed": False, "frequency": centre, "offset": 0,
                  "rate": rec["rate"], "ppm": 0.0, "gains": "", "name": "sdr0",
                  "tunable": False}
    else:
        device = {"args": "file=%s,rate=%d,freq=%d,repeat=false,throttle=true"
                          % (rec["path"], rec["rate"], centre),
                  "frequency": centre, "offset": 0, "rate": rec["rate"], "ppm": 0.0,
                  # multi_rx requires name:value gain pairs; a file source ignores them
                  "gains": "rf:0", "name": "sdr0", "tunable": False}
    whitelist = os.path.join(run_dir, "cc_whitelist.tsv")
    with open(whitelist, "w") as f:
        f.write("%d\n" % DUMMY_TGID)

    def chan(name, freq, wl):
        return {"name": name, "device": "sdr0", "trunking_sysname": "SYS",
                "frequency": freq, "demod_type": "cqpsk",
                "destination": "udp://127.0.0.1:%d" % args.udp_port,
                "excess_bw": args.excess_bw, "filter_type": args.filter_type,
                "if_rate": 24000, "symbol_rate": 4800, "enable_analog": "off",
                "plot": "", "meta_stream_name": "", "whitelist": wl, "blacklist": ""}

    channels = [chan("cc", args.cc_hz, whitelist)]
    for i in range(args.voice_receivers):
        channels.append(chan("v%d" % (i + 1), args.cc_hz, ""))
    return {
        "channels": channels,
        "devices": [device],
        "trunking": {"module": "tk_p25.py", "chans": [{
            "nac": "0x0", "sysname": "SYS",
            "control_channel_list": "%.6f" % (args.cc_hz / 1e6),
            "whitelist": "", "blacklist": "", "tgid_tags_file": "",
            "tdma_cc": False, "crypt_behavior": 0}]},
    }


def rx_command(args, rec, fifo):
    """Build the rx.py command line: one receiver parked on --cc-hz (a
    control channel, or any fixed channel, like a conventional receiver)."""
    centre = rec["center_hz"] + args.lo_hz
    cmd = ["rx.py", "-F", fifo or rec["path"], "-S", str(rec["rate"]), "-D", "cqpsk",
           "-c", str(centre - args.cc_hz), "-b", str(args.excess_bw),
           "-v", str(args.verbosity), "-l", str(args.udp_port),
           "-V"]  # -V enables OP25's IMBE decode, which logs per-codeword errors
    if args.gain_mu is not None:
        cmd += ["-G", repr(args.gain_mu)]
    if args.costas_alpha is not None:
        cmd += ["-C", repr(args.costas_alpha)]
    if args.freq_error_tracking:
        cmd += ["-X"]
    return cmd


def wav_to_cf32_pump(rec, fifo, stats):
    """Stream the WAV's int16 IQ into the FIFO as CF32 (unscaled)."""
    chunk = 1 << 20
    remaining = rec["data_bytes"]
    with open(rec["path"], "rb") as src, open(fifo, "wb") as dst:
        src.seek(rec["data_offset"])
        while remaining > 0:
            buf = src.read(min(chunk, remaining))
            if not buf:
                break
            remaining -= len(buf)
            ints = array.array("h")
            ints.frombytes(buf[: len(buf) & ~1])
            # Unscaled int16 values as float: OP25's CQPSK chain starts with
            # an RMS AGC, so a constant gain does not matter, and scaling in
            # pure Python would be too slow to keep up with 6 MS/s.
            floats = array.array("f", ints)
            try:
                dst.write(floats.tobytes())
            except BrokenPipeError:
                break
            stats["bytes_in"] = rec["data_bytes"] - remaining
    stats["done"] = time.time()


def copy_kept_lines(stream, out):
    """Copy the lines matching KEPT_LINES from `stream` to the file `out`."""
    for line in stream:
        if KEPT_LINES.search(line):
            out.write(line)


def find_python_child(time_pid):
    """PID of the python process /usr/bin/time started."""
    for _ in range(200):
        try:
            with open("/proc/%d/task/%d/children" % (time_pid, time_pid)) as f:
                kids = f.read().split()
            if kids:
                return int(kids[0])
        except OSError:
            pass
        time.sleep(0.05)
    return None


def read_position(pid, target):
    """Byte position of pid's open fd on target, or None if not open."""
    fd_dir = "/proc/%d/fd" % pid
    try:
        fds = os.listdir(fd_dir)
    except OSError:
        return None
    for fd in fds:
        try:
            if os.readlink(os.path.join(fd_dir, fd)) == target:
                with open("/proc/%d/fdinfo/%s" % (pid, fd)) as f:
                    for line in f:
                        if line.startswith("pos:"):
                            return int(line.split()[1])
        except OSError:
            continue
    return None


def main():
    args = parse_args()
    rec = detect(args)
    run_dir = os.path.abspath(args.out_dir)
    os.makedirs(run_dir, exist_ok=True)
    env = dict(os.environ)
    prefix = os.path.abspath(args.op25_prefix)
    pyver = "python%d.%d" % sys.version_info[:2]
    env["PYTHONPATH"] = os.path.join(prefix, "lib", pyver, "site-packages")
    env["LD_LIBRARY_PATH"] = os.path.join(prefix, "lib", "x86_64-linux-gnu")

    fifo = None
    pump_stats = {}
    if args.app == "multi":
        cfg = multi_config(args, rec, run_dir)
        cfg_path = os.path.join(run_dir, "op25_config.json")
        with open(cfg_path, "w") as f:
            json.dump(cfg, f, indent=2)
        app_cmd = ["multi_rx.py", "-v", str(args.verbosity), "-c", cfg_path]
        watch = rec["path"]
        config_text = json.dumps(cfg, sort_keys=True)
    else:
        if rec["format"] == "wav":
            fifo = os.path.join(run_dir, "iq.fifo")
            if os.path.exists(fifo):
                os.unlink(fifo)
            os.mkfifo(fifo)
        elif rec["format"] != "cf32":
            raise SystemExit("rx mode reads CF32 or WAV only")
        app_cmd = rx_command(args, rec, fifo)
        watch = fifo or rec["path"]
        config_text = ""
    cmd = ["/usr/bin/time", "-v", "-o", os.path.join(run_dir, "time.txt"),
           args.python] + app_cmd

    meta = {"cmd": cmd, "cwd": os.path.abspath(args.op25_apps), "recording": rec,
            "args": vars(args), "config_text": config_text,
            "env": {k: env[k] for k in ("PYTHONPATH", "LD_LIBRARY_PATH")}}
    stderr_f = open(os.path.join(run_dir, "stderr.log"), "wb")
    meta["launch_epoch"] = time.time()
    proc = subprocess.Popen(cmd, cwd=args.op25_apps, env=env, stdout=subprocess.DEVNULL,
                            stderr=subprocess.PIPE, stdin=subprocess.DEVNULL)
    copier = threading.Thread(target=copy_kept_lines, args=(proc.stderr, stderr_f), daemon=True)
    copier.start()
    pump = None
    if fifo:
        pump = threading.Thread(target=wav_to_cf32_pump, args=(rec, fifo, pump_stats),
                                daemon=True)
        pump.start()
    child = find_python_child(proc.pid)
    meta["op25_pid"] = child
    total = rec["data_bytes"] if not fifo else None
    first_read = eof = None
    last_pos = None
    while proc.poll() is None:
        now = time.time()
        if fifo:
            if first_read is None and pump_stats.get("bytes_in"):
                first_read = now
            if "done" in pump_stats and eof is None:
                eof = pump_stats["done"]
        else:
            pos = read_position(child, watch) if child else None
            if pos is not None:
                if first_read is None and pos > rec["data_offset"]:
                    first_read = now
                last_pos = pos
                if pos >= rec["data_offset"] + total and eof is None:
                    eof = now
            elif last_pos is not None and eof is None:
                eof = now        # file closed after reading
        if eof is not None and now - eof > DRAIN_S:
            break
        time.sleep(POLL_S)
    if proc.poll() is None and child:
        os.kill(child, signal.SIGINT)
        try:
            proc.wait(timeout=STOP_GRACE_S)
        except subprocess.TimeoutExpired:
            os.kill(child, signal.SIGKILL)
            proc.wait()
    meta["first_read_epoch"] = first_read
    meta["eof_epoch"] = eof
    meta["exit_epoch"] = time.time()
    meta["returncode"] = proc.returncode
    copier.join(timeout=STOP_GRACE_S)
    stderr_f.close()
    if fifo and os.path.exists(fifo):
        os.unlink(fifo)
    with open(os.path.join(run_dir, "run_meta.json"), "w") as f:
        json.dump(meta, f, indent=2)
    playback = (eof - first_read) if (eof and first_read) else None
    print("run_dir=%s playback_s=%s duration_s=%.2f" % (run_dir, playback, rec["duration_s"]))


if __name__ == "__main__":
    main()
