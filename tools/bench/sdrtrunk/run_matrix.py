#!/usr/bin/env python3
"""Run the SDRTrunk benchmark configurations over the gold recordings.

Python 3 standard library only; drives bench_sdrtrunk.py (same directory) as a
subprocess for each (config, recording) pair, then normalises the output to
<out>/sdrtrunk_<config>_<recording>.jsonl. Recordings that are not given on the
command line are skipped. Runs are sequential and in the foreground.

Example:
  run_matrix.py --sdrtrunk /path/sdr-trunk-linux-x86_64-v1.1.0 --glue /path/glue \
      --base-home /path/base_home --out /path/out --work /path/work \
      --rush1m RUSH1M.wav --rush RUSH.wav --old OLD.iq --cc CC.iq \
      --configs cqpsk --recordings RUSH1M CC OLD RUSH
"""

import argparse
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
HARNESS = os.path.join(HERE, "bench_sdrtrunk.py")

# name -> (centre Hz, sample rate, control channel Hz)
RECORDINGS = {
    "RUSH1M": (852771968, 6000000, 853450000),
    "RUSH": (852453125, 6000000, 853450000),
    "OLD": (852350000, 2400000, 852350000),
    "CC": (852350000, 2400000, 852350000),
}

# name -> extra bench_sdrtrunk.py run arguments
CONFIGS = {
    # SDRTrunk defaults except the modulation, which SRRCS (simulcast) needs: LSM/CQPSK.
    "cqpsk": ["--modulation", "CQPSK"],
    # Same but the C4FM demodulator, to show what the modulation choice is worth.
    "c4fm": ["--modulation", "C4FM"],
    # CQPSK with the heterodyne channelizer instead of the default polyphase one.
    "cqpsk-het": ["--modulation", "CQPSK", "--channelizer", "HETERODYNE"],
    # CQPSK with the fast-convolution (overlap-save) channelizer.
    "cqpsk-fc": ["--modulation", "CQPSK", "--channelizer", "FAST_CONVOLUTION"],
    # CQPSK, control channel only (no traffic channels): the analogue of `p25 cc`.
    "cqpsk-cconly": ["--modulation", "CQPSK", "--pool", "0"],
}


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--sdrtrunk", required=True)
    p.add_argument("--glue", required=True)
    p.add_argument("--base-home", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--work", required=True)
    for name in RECORDINGS:
        p.add_argument("--" + name.lower(), dest=name, help=f"path of the {name} recording")
    p.add_argument("--configs", nargs="+", default=["cqpsk"], choices=sorted(CONFIGS))
    p.add_argument("--recordings", nargs="+", default=list(RECORDINGS), choices=list(RECORDINGS))
    args = p.parse_args()

    raw = os.path.join(args.out, "raw")
    os.makedirs(raw, exist_ok=True)
    for config in args.configs:
        for rec in args.recordings:
            path = getattr(args, rec)
            if not path:
                print(f"skip {rec}: no path given", file=sys.stderr)
                continue
            center, rate, cc = RECORDINGS[rec]
            name = f"{config}_{rec}"
            run = [sys.executable, "-I", HARNESS, "run", "--sdrtrunk", args.sdrtrunk, "--glue", args.glue,
                   "--base-home", args.base_home, "--recording", path, "--center", str(center),
                   "--rate", str(rate), "--cc", str(cc), "--name", name, "--out", raw, "--work", args.work,
                   *CONFIGS[config]]
            print("+", " ".join(run), flush=True)
            subprocess.run(run, check=True)
            norm = [sys.executable, "-I", HARNESS, "normalize", "--tap", os.path.join(raw, f"{name}.tap.jsonl"),
                    "--meta", os.path.join(raw, f"{name}.meta.json"),
                    "--output", os.path.join(args.out, f"sdrtrunk_{config}_{rec}.jsonl")]
            subprocess.run(norm, check=True)


if __name__ == "__main__":
    main()
