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
therefore "wall clock, linearly mapped to recording time". OP25's log stamps
are local time: the runner records the UTC offset (log_utc_offset_s); for an
older run without it, the offset is the whole number of quarter hours between
the first log stamp and the launch time. So the result does not depend on the
time zone the normaliser runs in. A TSBK or LDU that maps outside the
recording (by more than OUTSIDE_S) stops the normaliser with an error.
"""

import argparse
import calendar
import datetime
import json
import os
import re
import sys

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
# UTC offsets are whole quarter hours.
QUARTER_HOUR_S = 900
# A TSBK or LDU mapped further than this outside the recording means a bad clock.
OUTSIDE_S = 1.0
IMBE_PER_LDU = 9


def stamp_seconds(ts):
    """An OP25 log stamp read as if it were UTC, in seconds since the epoch."""
    moment = datetime.datetime.strptime(ts, "%m/%d/%y %H:%M:%S.%f")
    return calendar.timegm(moment.timetuple()) + moment.microsecond / 1e6


def log_utc_offset(meta, text):
    """Seconds the log's local time is ahead of UTC."""
    if meta.get("log_utc_offset_s") is not None:
        return meta["log_utc_offset_s"]
    first = re.search(TS, text)
    if first is None or meta.get("launch_epoch") is None:
        return 0
    ahead = stamp_seconds(first.group(1)) - meta["launch_epoch"]
    return round(ahead / QUARTER_HOUR_S) * QUARTER_HOUR_S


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
    utc_offset = log_utc_offset(meta, text)

    def raw_t(ts):
        return (stamp_seconds(ts) - utc_offset - t0) * scale

    def rt(ts):
        return round(max(0.0, raw_t(ts)), 4)

    def checked_t(ts):
        """rt() of a decoded TSBK or LDU, which must fall inside the recording."""
        t = raw_t(ts)
        if not -OUTSIDE_S <= t <= rec["duration_s"] + OUTSIDE_S:
            raise SystemExit("%s: log stamp %s maps to %.1f s, outside the %.1f s recording: "
                             "wrong clock or time zone" % (run_dir, ts, t, rec["duration_s"]))
        return round(max(0.0, t), 4)

    app = meta["args"]["app"]
    default_freq = meta["args"]["cc_hz"]
    freq = {}                  # receiver id -> tuned frequency (Hz)
    cc_holder = 0 if app == "rx" else None
    pending_ldu = {}           # receiver id -> the LDU whose IMBE lines are still arriving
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
                lines.append({"kind": "tsbk", "t": checked_t(ts), "octets": "".join(octets[:10])})
                stats["tsbk"] += 1
        elif kind == "ldu":
            if rid in pending_ldu:
                stats["partial_ldus"] += 1
            pending_ldu[rid] = {"t": checked_t(ts), "frame": m.group(4), "freq": freq.get(rid, default_freq),
                                "errors": [], "labels": [], "codewords": []}
        elif kind == "imbe":
            p = pending_ldu.get(rid)
            if p is None:
                continue
            p["errors"].append(int(m.group(5)))
            p["labels"].append(m.group(3))
            p["codewords"].append(m.group(4))
            if len(p["errors"]) == IMBE_PER_LDU:
                del pending_ldu[rid]
                key = (p["freq"], p["frame"], tuple(p["codewords"]))
                recent[:] = [r for r in recent if p["t"] - r[0] <= DUP_WINDOW_S]
                if any(r[1:4] == key and r[4] != rid for r in recent):
                    dup_ldus += 1
                    continue
                recent.append((p["t"],) + key + (rid,))
                lines.append({"kind": "voice", "t": p["t"], "freq_hz": p["freq"],
                              "frame": p["frame"], "imbe_errors": p["errors"]})
                stats["voice"] += 1
                c = open_call.get(rid)
                if c is not None:
                    c["labels"].update(p["labels"])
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
