#!/usr/bin/env python3
"""Run the head-to-head benchmark (#160): trunker and every installed
competitor on the gold recordings, then the scoreboard.

  run_bench.py --p25 <p25 binary> --work <dir> --out-dir <dir> [--cache <dir>]
      [--op25-apps <dir> --op25-prefix <dir>]
      [--sdrtrunk <dir> --sdrtrunk-glue <dir> --sdrtrunk-base-home <dir>]
      [--dsdfme <binary>] [--recordings rush1m cc old rush] [--rerun]

RECORDINGS below is the one table of recording facts (file, sample rate,
centre, control channel); each harness gets them on its command line.
trunker decodes through tools/decode.py and its cache, so a decode made
before returns at once. Each competitor runs through its own harness under
tools/bench/<tool>/ as a separate process: one run and one normalise per
recording. A competitor whose paths are not given, or do not exist, is
skipped with a message; a requested recording that is missing stops the
run. Competitors replay at real time, so their normalised outputs are kept
in <work>/normalized and reused unless --rerun: a trunker change is scored
against those fixed competitor outputs.

The scoreboard goes to --out-dir (docs/benchmark to publish it).
How to install the competitors, and why each runs as it does, is in
docs/BENCHMARK.md.

Python 3 standard library only. Clean room: nothing here imports a
competitor's code.
"""

import argparse
import collections
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SAMPLES = os.path.join(REPO, "samples", "iq")
sys.path.insert(0, HERE)
import normalized  # noqa: E402

# The one table of recording facts; every harness gets them from here.
Recording = collections.namedtuple("Recording", "file rate centre cc command")
RECORDINGS = {
    "rush1m": Recording("SDRconnect_IQ_20261217_100226_852771968HZ.wav", 6_000_000, 852_771_968, 853_450_000,
                        "trunk"),
    "cc": Recording("srrcs_cc_852350000_2400k_cf32.iq", 2_400_000, 852_350_000, 852_350_000, "cc"),
    "old": Recording("srrcs_wideband_852350000_2400k_cf32.iq", 2_400_000, 852_350_000, 852_350_000, "trunk"),
    "rush": Recording("SDRconnect_IQ_20261217_101353_852453125HZ.wav", 6_000_000, 852_453_125, 853_450_000,
                      "trunk"),
}
# Printed at the top of a recording's scoreboard.
NOTES = {
    "old": "OP25's voice and transmission figures here are dominated by a capture artefact. Two OP25 voice "
           "receivers are sent to grants outside this 2.4 MHz recording; the tune fails and each receiver and "
           "its talkgroup stay stuck for the rest of the run, so OP25 never follows those talkgroups (3769 and "
           "3577) again. They carry about a third of the voice. trunker skips the three band-edge channels: "
           "they lie within 250 kHz of the band edge, where the RTL-SDR folds in channels from beyond the "
           "other edge. See docs/BENCHMARK.md.",
}
CF32_BYTES = 8
INT16_IQ_BYTES = 4
# OP25: voice receivers besides the one kept on the control channel. 16 were
# never all busy on RUSH (docs/BENCHMARK.md).
OP25_VOICE_RECEIVERS = 16


def seconds(path, rate):
    """Length of a recording: an int16 IQ WAV/RF64, or raw CF32."""
    wav = normalized.wav_layout(path)
    if wav:
        return wav[1] / INT16_IQ_BYTES / rate
    return os.path.getsize(path) / CF32_BYTES / rate


def trunker_args(name, path):
    """p25's arguments; a WAV's centre comes from its file name, as in the cached decodes."""
    rec = RECORDINGS[name]
    args = [rec.command, "--input", path]
    if not path.lower().endswith(".wav"):
        args += ["--center-freq", str(rec.centre)]
    if rec.command == "trunk":
        args += ["--frequency", str(rec.cc), "--modulation", "cqpsk", "--json-output", "--quality"]
    else:
        args += ["--modulation", "cqpsk", "--quality"]
    return args


def run(cmd):
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True)


def harness(*parts):
    return [sys.executable, "-I", os.path.join(HERE, *parts)]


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
        normalize = harness("trunker_normalize.py") + ["--entry", entry, "--out", out]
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


def git_head(path):
    """Short commit of the git checkout holding `path`, or 'unknown'."""
    result = subprocess.run(["git", "-C", path, "rev-parse", "--short=7", "HEAD"], capture_output=True, text=True)
    return result.stdout.strip() or "unknown"


def run_op25(a, paths, normalized_dir):
    gap = missing([("--op25-apps", a.op25_apps), ("--op25-prefix", a.op25_prefix)])
    if gap:
        print(f"skip OP25: {gap}", file=sys.stderr)
        return
    version = f"boatbod op25 {git_head(a.op25_apps)}"
    for n in todo("op25", paths, normalized_dir, a.rerun):
        rec = RECORDINGS[n]
        run_dir = os.path.join(a.work, "op25", n)
        # The CC recording runs the control-channel receiver alone, the counterpart of `p25 cc`.
        voice = 0 if rec.command == "cc" else OP25_VOICE_RECEIVERS
        run(harness("op25", "op25_run.py") + [
            "--op25-apps", a.op25_apps, "--op25-prefix", a.op25_prefix, "--recording", paths[n],
            "--app", "multi", "--rate", str(rec.rate), "--center-hz", str(rec.centre), "--cc-hz", str(rec.cc),
            "--voice-receivers", str(voice), "--out-dir", run_dir])
        run(harness("op25", "op25_normalize.py") + ["--run-dir", run_dir, "--version", version,
                                                    "--out", os.path.join(normalized_dir, f"op25_{n}.jsonl")])


def run_sdrtrunk(a, paths, normalized_dir):
    gap = missing([("--sdrtrunk", a.sdrtrunk), ("--sdrtrunk-glue", a.sdrtrunk_glue),
                   ("--sdrtrunk-base-home", a.sdrtrunk_base_home)])
    if gap:
        print(f"skip SDRTrunk: {gap}", file=sys.stderr)
        return
    raw = os.path.join(a.work, "sdrtrunk", "raw")
    for n in todo("sdrtrunk", paths, normalized_dir, a.rerun):
        rec = RECORDINGS[n]
        # The CC recording runs control channel only, the counterpart of `p25 cc`.
        config = "cqpsk-cconly" if rec.command == "cc" else "cqpsk"
        run(harness("sdrtrunk", "bench_sdrtrunk.py") + [
            "run", "--sdrtrunk", a.sdrtrunk, "--glue", a.sdrtrunk_glue, "--base-home", a.sdrtrunk_base_home,
            "--recording", paths[n], "--center", str(rec.centre), "--rate", str(rec.rate), "--cc", str(rec.cc),
            "--config", config, "--name", n, "--out", raw, "--work", os.path.join(a.work, "sdrtrunk", "work")])
        run(harness("sdrtrunk", "bench_sdrtrunk.py") + [
            "normalize", "--tap", os.path.join(raw, f"{n}.tap.jsonl"), "--meta", os.path.join(raw, f"{n}.meta.json"),
            "--output", os.path.join(normalized_dir, f"sdrtrunk_{n}.jsonl")])


def run_dsdfme(a, paths, normalized_dir):
    gap = missing([("--dsdfme", a.dsdfme)])
    if gap:
        print(f"skip DSD-FME: {gap}", file=sys.stderr)
        return
    out = os.path.join(a.work, "dsdfme")
    bench = harness("dsdfme", "dsdfme_bench.py")
    for n in todo("dsdfme", paths, normalized_dir, a.rerun):
        rec = RECORDINGS[n]
        # A one-receiver decoder: `cc` parks on the control channel, `trunk` follows calls.
        for config in ("cc", "trunk"):
            label = f"dsdfme-{config}_{n}"
            run(bench + ["run", "--dsdfme", a.dsdfme, "--recording", paths[n], "--centre", str(rec.centre),
                         "--fs", str(rec.rate), "--cc", str(rec.cc), "--config", config, "--label", label,
                         "--out-dir", out])
            run(bench + ["normalize", "--raw-dir", os.path.join(out, "raw"), "--label", label,
                         "--out", os.path.join(out, f"{label}.jsonl")])
        run(bench + ["merge", "--cc", os.path.join(out, f"dsdfme-cc_{n}.jsonl"),
                     "--trunk", os.path.join(out, f"dsdfme-trunk_{n}.jsonl"),
                     "--out", os.path.join(normalized_dir, f"dsdfme_{n}.jsonl")])


def parse_args(argv):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--p25", required=True, help="the p25 binary (copy it out of the cargo target dir)")
    p.add_argument("--p25-version", help="label for it in the scoreboard, e.g. 'main 808a962'")
    p.add_argument("--cache", help="tools/decode.py cache (default: $TRUNKER_DECODE_CACHE)")
    p.add_argument("--work", required=True, help="competitor runs and normalised outputs go here")
    p.add_argument("--out-dir", required=True, help="the scoreboard goes here (docs/benchmark to publish it)")
    p.add_argument("--recordings", nargs="+", default=list(RECORDINGS), choices=list(RECORDINGS))
    for name, rec in RECORDINGS.items():
        p.add_argument(f"--{name}", default=os.path.join(SAMPLES, rec.file), help=f"{name.upper()} recording")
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
    absent = [f"{n.upper()} {getattr(a, n)}" for n in a.recordings if not os.path.exists(getattr(a, n))]
    if absent:
        sys.exit("recordings not found: " + "; ".join(absent)
                 + ". Pass their paths (absolute in a worktree), or leave them out with --recordings.")
    paths = {n: getattr(a, n) for n in a.recordings}
    normalized_dir = os.path.join(a.work, "normalized")
    os.makedirs(normalized_dir, exist_ok=True)
    run_trunker(a, paths, normalized_dir)
    run_op25(a, paths, normalized_dir)
    run_sdrtrunk(a, paths, normalized_dir)
    run_dsdfme(a, paths, normalized_dir)
    # Every recording found, so the summary's earlier recordings keep their lengths.
    found = {n: getattr(a, n) for n in RECORDINGS if os.path.exists(getattr(a, n))}
    lengths = [arg for n, path in found.items()
               for arg in ("--seconds", f"{n}={seconds(path, RECORDINGS[n].rate):.3f}")]
    notes = [arg for n, note in NOTES.items() for arg in ("--note", f"{n}={note}")]
    run(harness("scoreboard.py") + ["--in-dir", normalized_dir, "--out-dir", a.out_dir] + lengths + notes)


if __name__ == "__main__":
    main()
