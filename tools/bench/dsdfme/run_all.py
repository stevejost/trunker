#!/usr/bin/env python3
"""Reproduce the DSD-FME benchmark runs for trunker #160.

Runs DSD-FME (benchmark build, see dsdfme_bench.py) on each recording in two
configurations, because a single-receiver decoder cannot do both at once:

  cc     parked on the control channel (no -T): CC TSBK metric
  trunk  trunk-following (-T): voice LDUs and calls, as a scanner user runs it

and writes, per recording, under --out-dir:
  dsdfme-cc_<rec>.jsonl, dsdfme-trunk_<rec>.jsonl   one per configuration
  dsdfme_<rec>.jsonl   merged: TSBKs from `cc`, voice and calls from `trunk`

The replay is paced at 1x real time, so runs take as long as the recording;
--jobs runs them in parallel (each needs well under one core).

Usage:
  run_all.py --dsdfme BIN --out-dir DIR [--jobs N] [--only rec,...]
      --rush1m WAV --cc-file CF32 --old CF32 --rush WAV

Python 3 standard library only. Drives DSD-FME as a separate process.
"""

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import normalized  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
BENCH = os.path.join(HERE, "dsdfme_bench.py")
REPLAY_SRC = os.path.join(HERE, "iq_rtltcp_replay.c")

# Chosen by the sweeps reported with the results: RTL bandwidth 16 kHz and
# DSD-FME's QPSK optimisations gave the most CRC-valid TSBKs; for trunk
# following, -f1 gave more voice than -ft on RUSH1M. Gain 0 = tuner AGC,
# ppm 0 (no per-recording calibration), volume 2 (DSD-FME default).
CONFIGS = {
    "cc": ["--bw", "16", "--mod", "q", "--frame", "t"],
    "trunk": ["--bw", "16", "--mod", "q", "--frame", "1", "--trunk"],
}

# recording -> (centre Hz or None for WAV, sample rate or None for WAV, CC Hz)
RECORDINGS = {
    "rush1m": (None, None, 853450000),
    "cc": (852350000, 2400000, 852350000),
    "old": (852350000, 2400000, 852350000),
    "rush": (None, None, 853450000),
}


def one(args, rec, path, cfg):
    centre, fs, cc = RECORDINGS[rec]
    label = f"dsdfme-{cfg}_{rec}"
    cmd = [sys.executable, BENCH, "run", "--dsdfme", args.dsdfme, "--replay-src", REPLAY_SRC,
           "--recording", path, "--cc", str(cc), "--label", label, "--out-dir", args.out_dir]
    if centre:
        cmd += ["--centre", str(centre), "--fs", str(fs)]
    subprocess.run(cmd + CONFIGS[cfg], check=True)
    out = os.path.join(args.out_dir, label + ".jsonl")
    subprocess.run([sys.executable, BENCH, "normalize", "--raw-dir", os.path.join(args.out_dir, "raw"),
                    "--label", label, "--out", out], check=True)
    return rec, cfg, out


def merge(out_dir, rec, cc_path, trunk_path):
    def load(p):
        with open(p) as f:
            return [json.loads(ln) for ln in f]
    cc, trunk = load(cc_path), load(trunk_path)
    run_cc, run_tr = cc[0], trunk[0]
    run = {"kind": "run", "decoder": "dsd-fme", "version": run_cc["version"],
           "config": {"tsbk_from": run_cc["config"], "voice_and_calls_from": run_tr["config"],
                      "note": "single-receiver decoder: TSBKs from the run parked on the CC, voice and "
                              "calls from the trunk-following run; CPU and RSS summed / maxed over both"},
           "clock": "wall", "timestamps": run_cc["timestamps"], "imbe_errors": run_cc["imbe_errors"]}
    for k in ("cpu_user_s", "cpu_sys_s"):
        run[k] = round((run_cc.get(k) or 0) + (run_tr.get(k) or 0), 2)
    run["wall_s"] = max(run_cc.get("wall_s") or 0, run_tr.get("wall_s") or 0)
    run["max_rss_kb"] = max(run_cc.get("max_rss_kb") or 0, run_tr.get("max_rss_kb") or 0)
    rows = [r for r in cc[1:] if r["kind"] == "tsbk"] + [r for r in trunk[1:] if r["kind"] in ("voice", "call")]
    rows.sort(key=lambda r: r.get("t", r.get("start")) or 0.0)
    path = os.path.join(out_dir, f"dsdfme_{rec}.jsonl")
    normalized.write_jsonl(path, [run] + rows)
    return path


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dsdfme", required=True)
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--jobs", type=int, default=1)
    ap.add_argument("--only", default="rush1m,cc,old,rush")
    ap.add_argument("--rush1m", help="RUSH1M SDRconnect WAV")
    ap.add_argument("--cc-file", dest="cc", help="CC CF32 recording (2.4 MS/s, centre 852.350 MHz)")
    ap.add_argument("--old", help="OLD CF32 recording (2.4 MS/s, centre 852.350 MHz)")
    ap.add_argument("--rush", help="RUSH SDRconnect RF64 WAV")
    args = ap.parse_args()
    wanted = [r for r in args.only.split(",") if r]
    jobs = []
    for rec in wanted:
        path = getattr(args, rec)
        if not path:
            sys.exit(f"--{rec} path missing")
        jobs += [(rec, path, cfg) for cfg in CONFIGS]
    os.makedirs(args.out_dir, exist_ok=True)
    # build the replay server once, before the parallel runs look for it
    raw = os.path.join(args.out_dir, "raw")
    os.makedirs(raw, exist_ok=True)
    subprocess.run(["cc", "-O3", "-o", os.path.join(raw, "iq_rtltcp_replay"), REPLAY_SRC, "-lm"], check=True)
    done = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as ex:
        for rec, cfg, out in ex.map(lambda j: one(args, *j), jobs):
            done[(rec, cfg)] = out
    for rec in wanted:
        print(merge(args.out_dir, rec, done[(rec, "cc")], done[(rec, "trunk")]))


if __name__ == "__main__":
    main()
