#!/usr/bin/env python3
"""Turn one OP25 run (made by op25_run.py) into the benchmark's normalised
JSONL (#160; the format is in ../normalized.py).

Clean room: this reads OP25's log text only; it imports nothing from OP25.
Python 3 stdlib only.

Sources in OP25's stderr at verbosity >= 10 (each line carries a wall-clock
timestamp and the receiver id [n]):
  * "NAC 0x... TSBK: op=.. : <12 octets>": printed only after OP25's CRC
    check passed. Octets 0-9 are emitted. Only TSBKs from the receiver that
    holds the control channel are kept, so a voice receiver that is parked on
    the CC frequency after a failed tune does not duplicate them.
  * "NAC 0x... LDU1:" / "LDU2:" followed by nine "IMBE (...) <hex> errs N"
    lines from the same receiver: one voice LDU, with OP25's per-codeword
    error count (Golay + Hamming corrections of u0..u6) as imbe_errors.
    The frequency is the one the receiver is tuned to ("Tuning to frequency",
    "set control channel"; a failed tune leaves it where it was).
    LDUs with identical content on the same frequency within 0.5 s from two
    different receivers (both on one channel, e.g. after a failed tune) are
    counted once.
  * "voice update" / "voice preempt" / "releasing": calls per receiver.
    Calls whose tune failed ("Unable to tune": outside the recording's band)
    are dropped. encrypted comes from the IMBE labels during the call
    (CIPHERTXT vs CLEARTEXT), null if no frame was decoded. source is the
    grant's rid, else the first nonzero LC source address during the call.

Timestamps: OP25 plays the file through a throttle and logs wall-clock time.
t = (wall - first_read) * duration / (eof - first_read), using the times the
runner saw OP25 start and finish reading the file. Timestamp source is
therefore "wall clock, linearly mapped to recording time".
"""

import argparse
import datetime
import json
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import normalized  # noqa: E402

TS = r"(\d\d/\d\d/\d\d \d\d:\d\d:\d\d\.\d{6})"
RE_TSBK = re.compile(TS + r" \[(\d+)\] NAC 0x([0-9a-f]+) TSBK: op=[0-9a-f]{2} : ((?:[0-9a-f]{2} ){11}[0-9a-f]{2})")
RE_LDU = re.compile(TS + r" \[(\d+)\] NAC 0x([0-9a-f]+) (LDU1|LDU2): ")
RE_IMBE = re.compile(TS + r" \[(\d+)\] IMBE \((\w+)\) ((?:[0-9a-f]{2} ){10}[0-9a-f]{2}) errs (\d+)")
RE_TUNE = re.compile(TS + r" \[(\d+)\] Tuning to frequency ([0-9.]+)")
RE_SETCC = re.compile(TS + r" \[(\d+)\] set control channel=([0-9.]+)")
RE_UNABLE = re.compile(TS + r" \[(\d+)\] Unable to tune .* to frequency ([0-9.]+)")
RE_VSTART = re.compile(TS + r" \[(\d+)\] voice (update|preempt): +tg\((\d+)\), rid\((\d+)\), freq\(([0-9.]+)\)")
RE_RELEASE = re.compile(TS + r" \[(\d+)\] releasing: +tg\((\d+)\), freq\(([0-9.]+)\).*reason\((\w+)\)")
RE_LCSRC = re.compile(TS + r" \[(\d+)\] lcw\(0x00\) grp_v_ch_usr: .*ga: (\d+) s: \d+ sa: (\d+)")
RE_RX = re.compile(r"\[rx_ctl\] post initialize receiver\[(\d+)\]")

DUP_WINDOW_S = 0.5


def wall(ts):
    return time.mktime(datetime.datetime.strptime(ts, "%m/%d/%y %H:%M:%S.%f").timetuple()) + \
        int(ts[-6:]) / 1e6


def mhz_to_hz(s):
    return int(round(float(s) * 1e6))


def events(text):
    """All interesting log events in wall-clock order (stable by position)."""
    evs = []
    for kind, rx in (("tsbk", RE_TSBK), ("ldu", RE_LDU), ("imbe", RE_IMBE),
                     ("tune", RE_TUNE), ("setcc", RE_SETCC), ("unable", RE_UNABLE),
                     ("vstart", RE_VSTART), ("release", RE_RELEASE), ("lcsrc", RE_LCSRC)):
        for m in rx.finditer(text):
            evs.append((m.start(), kind, m))
    evs.sort(key=lambda e: e[0])
    return evs


def normalize(run_dir, version):
    with open(os.path.join(run_dir, "run_meta.json")) as f:
        meta = json.load(f)
    with open(os.path.join(run_dir, "stderr.log"), "r", errors="replace") as f:
        text = f.read()
    rec = meta["recording"]
    t0 = meta["first_read_epoch"]
    t1 = meta["eof_epoch"]
    scale = rec["duration_s"] / (t1 - t0) if (t0 and t1 and t1 > t0) else 1.0

    def rt(ts):
        return round(max(0.0, (wall(ts) - t0) * scale), 4)

    app = meta["args"]["app"]
    default_freq = meta["args"]["cc_hz"]
    freq = {}                  # receiver id -> tuned frequency (Hz)
    cc_holder = 0 if app == "rx" else None
    pending_ldu = {}           # id -> [t, type, freq, [errs], [labels], [hex]]
    open_call = {}             # id -> call dict
    lines, calls, dropped_calls = [], [], 0
    recent = []                # (t, freq, type, hex tuple, receiver) for dedupe
    dup_ldus = 0
    stats = {"tsbk": 0, "voice": 0, "partial_ldus": 0}

    def close_call(rid, ts):
        c = open_call.pop(rid, None)
        if c is None:
            return
        c["end"] = rt(ts) if ts else c.get("end_hint", c["start"])
        if c.pop("failed"):
            return
        enc = c.pop("labels")
        c["encrypted"] = (True if "CIPHERTXT" in enc else False) if enc else None
        if c["source"] == 0:
            c["source"] = None
        calls.append(c)

    for _, kind, m in events(text):
        ts, rid = m.group(1), int(m.group(2))
        if kind == "setcc":
            freq[rid] = mhz_to_hz(m.group(3))
            cc_holder = rid
        elif kind == "tune":
            freq[rid] = mhz_to_hz(m.group(3))
        elif kind == "unable":
            if rid in open_call:
                open_call[rid]["failed"] = True
        elif kind == "vstart":
            close_call(rid, ts)
            if cc_holder == rid:
                cc_holder = None
            open_call[rid] = {"kind": "call", "start": rt(ts), "end": None,
                              "freq_hz": mhz_to_hz(m.group(6)), "talkgroup": int(m.group(4)),
                              "source": int(m.group(5)), "encrypted": None,
                              "labels": set(), "failed": False}
        elif kind == "release":
            close_call(rid, ts)
        elif kind == "lcsrc":
            c = open_call.get(rid)
            if c and c["source"] == 0 and int(m.group(3)) == c["talkgroup"]:
                c["source"] = int(m.group(4))
        elif kind == "tsbk":
            if app == "rx" or rid == cc_holder:
                octets = m.group(4).split()
                lines.append({"kind": "tsbk", "t": rt(ts), "octets": "".join(octets[:10])})
                stats["tsbk"] += 1
        elif kind == "ldu":
            if rid in pending_ldu:
                stats["partial_ldus"] += 1
            pending_ldu[rid] = [rt(ts), m.group(4), freq.get(rid, default_freq), [], [], []]
        elif kind == "imbe":
            p = pending_ldu.get(rid)
            if p is None:
                continue
            p[3].append(int(m.group(5)))
            p[4].append(m.group(3))
            p[5].append(m.group(4))
            if len(p[3]) == 9:
                del pending_ldu[rid]
                key = (p[2], p[1], tuple(p[5]))
                recent[:] = [r for r in recent if p[0] - r[0] <= DUP_WINDOW_S]
                if any(r[1:4] == key and r[4] != rid for r in recent):
                    dup_ldus += 1
                    continue
                recent.append((p[0],) + key + (rid,))
                lines.append({"kind": "voice", "t": p[0], "freq_hz": p[2],
                              "frame": p[1], "imbe_errors": p[3]})
                stats["voice"] += 1
                c = open_call.get(rid)
                if c is not None:
                    c["labels"].update(p[4])
    for rid in list(open_call):
        open_call[rid]["end_hint"] = round(rec["duration_s"], 4)
        close_call(rid, None)
    lines.extend(calls)
    lines.sort(key=lambda o: (o.get("t", o.get("start")) or 0))

    tm = normalized.parse_time_v(os.path.join(run_dir, "time.txt"))
    cfg = " ".join(meta["cmd"])
    if meta.get("config_text"):
        cfg += "\n" + meta["config_text"]
    run = {"kind": "run", "decoder": "op25", "version": version, "config": cfg,
           "cpu_user_s": tm.get("cpu_user_s"), "cpu_sys_s": tm.get("cpu_sys_s"),
           "wall_s": tm.get("wall_s"), "max_rss_kb": tm.get("max_rss_kb"), "clock": "wall",
           "timestamps": "wall clock mapped linearly to recording time "
                         "(OP25 throttles file playback to real time)",
           "playback_s": (t1 - t0) if (t0 and t1) else None,
           "recording_s": rec["duration_s"],
           "counts": {"tsbk": stats["tsbk"], "voice": stats["voice"], "calls": len(calls),
                      "duplicate_ldus_dropped": dup_ldus,
                      "incomplete_ldus": stats["partial_ldus"]}}
    return [run] + lines


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--run-dir", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--version", default="boatbod op25 87fb375")
    a = p.parse_args()
    objs = normalize(a.run_dir, a.version)
    normalized.write_jsonl(a.out, objs)
    print(json.dumps(objs[0]["counts"]))


if __name__ == "__main__":
    main()
