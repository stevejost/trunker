#!/usr/bin/env python3
"""Run the head-to-head benchmark (#160): trunker and every installed
competitor on the gold recordings, then the scoreboard.

  run_bench.py --p25 <p25 binary> --work <dir> [--cache <dir>]
      [--op25-apps <dir> --op25-prefix <dir>]
      [--sdrtrunk <dir> --sdrtrunk-glue <dir> --sdrtrunk-base-home <dir>]
      [--dsdfme <binary>] [--recordings rush1m cc old rush] [--rerun]

trunker decodes through tools/decode.py and its cache, so a decode made
before returns at once. Each competitor runs through its own harness under
tools/bench/<tool>/ as a separate process. A competitor whose paths are not
given, or do not exist, is skipped with a message. Competitors replay at
real time, so their normalised outputs are kept in <work>/normalized and
reused unless --rerun.

The scoreboard goes to --out-dir (default docs/benchmark of this checkout).
How to install the competitors, and why each runs as it does, is in
docs/BENCHMARK.md.

Python 3 standard library only. Clean room: nothing here imports a
competitor's code.
"""

import argparse
import os
import shutil
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SAMPLES = os.path.join(REPO, "samples", "iq")

# name -> recording file, sample rate (None: from the WAV header), centre and
# control channel in Hz, and trunker's command.
RECORDINGS = {
    "rush1m": ("SDRconnect_IQ_20261217_100226_852771968HZ.wav", None, 852_771_968, 853_450_000, "trunk"),
    "cc": ("srrcs_cc_852350000_2400k_cf32.iq", 2_400_000, 852_350_000, 852_350_000, "cc"),
    "old": ("srrcs_wideband_852350000_2400k_cf32.iq", 2_400_000, 852_350_000, 852_350_000, "trunk"),
    "rush": ("SDRconnect_IQ_20261217_101353_852453125HZ.wav", None, 852_453_125, 853_450_000, "trunk"),
}
CF32_BYTES = 8
INT16_IQ_BYTES = 4


def wav_seconds(path):
    """Length of a 16-bit stereo IQ RIFF/RF64 WAV in seconds."""
    with open(path, "rb") as f:
        head = f.read(4096)
    pos, rate, ds64 = 12, None, None
    while pos + 8 <= len(head):
        chunk, size = head[pos:pos + 4], struct.unpack("<I", head[pos + 4:pos + 8])[0]
        if chunk == b"ds64":
            ds64 = struct.unpack("<Q", head[pos + 16:pos + 24])[0]
        elif chunk == b"fmt ":
            rate = struct.unpack("<I", head[pos + 12:pos + 16])[0]
        elif chunk == b"data":
            data = ds64 if size == 0xFFFFFFFF and ds64 else size
            data = min(data, os.path.getsize(path) - pos - 8)
            return data / INT16_IQ_BYTES / rate
        pos += 8 + size + (size & 1)
    raise ValueError(f"{path}: no data chunk")


def seconds(path, rate):
    return wav_seconds(path) if rate is None else os.path.getsize(path) / CF32_BYTES / rate


def trunker_args(name, path):
    _, rate, centre, cc, command = RECORDINGS[name]
    args = [command, "--input", path]
    if rate is not None:
        args += ["--center-freq", str(centre)]
    if command == "trunk":
        args += ["--frequency", str(cc), "--modulation", "cqpsk", "--json-output", "--quality"]
    else:
        args += ["--modulation", "cqpsk", "--quality"]
    return args


def run(cmd):
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True)


def run_trunker(a, paths, normalized_dir):
    decode = os.path.join(REPO, "tools", "decode.py")
    for name, path in paths.items():
        cmd = [sys.executable, "-I", decode, "--bin", a.p25]
        if a.cache:
            cmd += ["--cache", a.cache]
        print("+ trunker " + name, flush=True)
        entry = subprocess.run(cmd + ["--"] + trunker_args(name, path), check=True,
                               capture_output=True, text=True).stdout.strip()
        out = os.path.join(normalized_dir, f"trunker_{name}.jsonl")
        normalize = [sys.executable, "-I", os.path.join(HERE, "trunker_normalize.py"), "--entry", entry,
                     "--out", out]
        run(normalize + (["--version", a.p25_version] if a.p25_version else []))


def missing(paths):
    """The first of `paths` that is unset or does not exist, else None."""
    for label, path in paths:
        if not path or not os.path.exists(path):
            return f"{label} {path or '(not given)'}"
    return None


def todo(tool, names, normalized_dir, rerun):
    """The recordings `tool` still has to run."""
    return [n for n in names if rerun or not os.path.exists(os.path.join(normalized_dir, f"{tool}_{n}.jsonl"))]


def run_op25(a, paths, normalized_dir):
    gap = missing([("--op25-apps", a.op25_apps), ("--op25-prefix", a.op25_prefix)])
    if gap:
        print(f"skip OP25: {gap}", file=sys.stderr)
        return
    names = todo("op25", paths, normalized_dir, a.rerun)
    if not names:
        return
    out = os.path.join(a.work, "op25", "out")
    cmd = [sys.executable, "-I", os.path.join(HERE, "op25", "op25_bench.py"), "--op25-apps", a.op25_apps,
           "--op25-prefix", a.op25_prefix, "--runs-dir", os.path.join(a.work, "op25", "runs"), "--out-dir", out]
    run(cmd + [arg for n in names for arg in (f"--{n}", paths[n])])
    for n in names:
        shutil.copy(os.path.join(out, f"op25_{n}.jsonl"), os.path.join(normalized_dir, f"op25_{n}.jsonl"))


def run_sdrtrunk(a, paths, normalized_dir):
    gap = missing([("--sdrtrunk", a.sdrtrunk), ("--sdrtrunk-glue", a.sdrtrunk_glue),
                   ("--sdrtrunk-base-home", a.sdrtrunk_base_home)])
    if gap:
        print(f"skip SDRTrunk: {gap}", file=sys.stderr)
        return
    out = os.path.join(a.work, "sdrtrunk", "out")
    base = [sys.executable, "-I", os.path.join(HERE, "sdrtrunk", "run_matrix.py"), "--sdrtrunk", a.sdrtrunk,
            "--glue", a.sdrtrunk_glue, "--base-home", a.sdrtrunk_base_home, "--out", out,
            "--work", os.path.join(a.work, "sdrtrunk", "work")]
    for n in todo("sdrtrunk", paths, normalized_dir, a.rerun):
        # The CC recording runs control channel only, the counterpart of `p25 cc`.
        config = "cqpsk-cconly" if RECORDINGS[n][4] == "cc" else "cqpsk"
        run(base + [f"--{n}", paths[n], "--configs", config, "--recordings", n.upper()])
        shutil.copy(os.path.join(out, f"sdrtrunk_{config}_{n.upper()}.jsonl"),
                    os.path.join(normalized_dir, f"sdrtrunk_{n}.jsonl"))


def run_dsdfme(a, paths, normalized_dir):
    gap = missing([("--dsdfme", a.dsdfme)])
    if gap:
        print(f"skip DSD-FME: {gap}", file=sys.stderr)
        return
    names = todo("dsdfme", paths, normalized_dir, a.rerun)
    if not names:
        return
    out = os.path.join(a.work, "dsdfme", "out")
    flags = {"cc": "--cc-file"}
    cmd = [sys.executable, "-I", os.path.join(HERE, "dsdfme", "run_all.py"), "--dsdfme", a.dsdfme,
           "--out-dir", out, "--only", ",".join(names)]
    run(cmd + [arg for n in names for arg in (flags.get(n, f"--{n}"), paths[n])])
    for n in names:
        shutil.copy(os.path.join(out, f"dsdfme_{n}.jsonl"), os.path.join(normalized_dir, f"dsdfme_{n}.jsonl"))


def parse_args(argv):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--p25", required=True, help="the p25 binary (copy it out of the cargo target dir)")
    p.add_argument("--p25-version", help="label for it in the scoreboard, e.g. 'main 808a962'")
    p.add_argument("--cache", help="tools/decode.py cache (default: $TRUNKER_DECODE_CACHE)")
    p.add_argument("--work", required=True, help="competitor runs and normalised outputs go here")
    p.add_argument("--out-dir", default=os.path.join(REPO, "docs", "benchmark"))
    p.add_argument("--recordings", nargs="+", default=list(RECORDINGS), choices=list(RECORDINGS))
    for name, (filename, *_rest) in RECORDINGS.items():
        p.add_argument(f"--{name}", default=os.path.join(SAMPLES, filename), help=f"{name.upper()} recording")
    p.add_argument("--op25-apps", help="OP25 apps dir (op25/gr-op25_repeater/apps of the bench build)")
    p.add_argument("--op25-prefix", help="OP25 install prefix of the bench build")
    p.add_argument("--sdrtrunk", help="unzipped SDRTrunk release dir")
    p.add_argument("--sdrtrunk-glue", help="BenchTap dir (outside this repo)")
    p.add_argument("--sdrtrunk-base-home", help="home holding SDRTrunk's calibration")
    p.add_argument("--dsdfme", help="DSD-FME binary (the bench build prints raw TSBKs)")
    p.add_argument("--rerun", action="store_true", help="run competitors even if their output exists")
    return p.parse_args(argv)


def main(argv=None):
    a = parse_args(argv)
    paths = {}
    for name in a.recordings:
        path = getattr(a, name)
        if os.path.exists(path):
            paths[name] = path
        else:
            print(f"skip {name.upper()}: {path} not found", file=sys.stderr)
    normalized_dir = os.path.join(a.work, "normalized")
    os.makedirs(normalized_dir, exist_ok=True)
    run_trunker(a, paths, normalized_dir)
    run_op25(a, paths, normalized_dir)
    run_sdrtrunk(a, paths, normalized_dir)
    run_dsdfme(a, paths, normalized_dir)
    lengths = [arg for n, path in paths.items()
               for arg in ("--seconds", f"{n}={seconds(path, RECORDINGS[n][1]):.3f}")]
    run([sys.executable, "-I", os.path.join(HERE, "scoreboard.py"), "--in-dir", normalized_dir,
         "--out-dir", a.out_dir] + lengths)


if __name__ == "__main__":
    main()
