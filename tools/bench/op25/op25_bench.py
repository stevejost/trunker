#!/usr/bin/env python3
"""Run OP25's best benchmark configuration on the trunker gold recordings
and write one normalised JSONL per recording (#160).

Clean room: drives OP25's own multi_rx.py as a separate process through
op25_run.py, and parses its logs with op25_normalize.py. Imports nothing from
OP25. Python 3 stdlib only.

Best configuration (chosen on RUSH1M, see the sweep notes in the report):
  multi_rx.py -v 10, one device reading the file, one CQPSK receiver
  dedicated to the control channel (whitelisted to a non-existent talkgroup so
  tk_p25 never pulls it off the CC) and 16 CQPSK voice receivers that follow
  grants. Demodulator settings are OP25's defaults (gain_mu 0.025,
  costas_alpha 0.008, FLL on, excess_bw 0.2, if_rate 24 kHz), which the sweep
  found as good as any alternative. No LO correction: the FLL absorbs it.
  The CC recording runs with the CC receiver only, matching `p25 cc`.

Example:
  op25_bench.py --op25-apps <op25>/op25/gr-op25_repeater/apps \\
      --op25-prefix <install prefix> --rush1m <wav> --cc <cf32> --old <cf32> \\
      --rush <wav> --runs-dir <dir> --out-dir <dir>
Recordings not given are skipped; they run in the order RUSH1M, CC, OLD, RUSH.
"""

import argparse
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
VOICE_RECEIVERS = 16

# name -> (extra op25_run.py arguments)
RECORDINGS = [
    ("rush1m", ["--cc-hz", "853450000", "--voice-receivers", str(VOICE_RECEIVERS)]),
    ("cc", ["--cc-hz", "852350000", "--rate", "2400000", "--center-hz", "852350000",
            "--voice-receivers", "0"]),
    ("old", ["--cc-hz", "852350000", "--rate", "2400000", "--center-hz", "852350000",
             "--voice-receivers", str(VOICE_RECEIVERS)]),
    ("rush", ["--cc-hz", "853450000", "--voice-receivers", str(VOICE_RECEIVERS)]),
]


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--op25-apps", required=True)
    p.add_argument("--op25-prefix", required=True)
    p.add_argument("--version", default="boatbod op25 87fb375")
    for name, _ in RECORDINGS:
        p.add_argument("--" + name, help="%s recording path" % name.upper())
    p.add_argument("--runs-dir", required=True, help="raw OP25 logs go here")
    p.add_argument("--out-dir", required=True, help="normalised JSONL goes here")
    a = p.parse_args()
    os.makedirs(a.out_dir, exist_ok=True)
    for name, extra in RECORDINGS:
        path = getattr(a, name)
        if not path:
            continue
        run_dir = os.path.join(a.runs_dir, "best_" + name)
        cmd = [sys.executable, os.path.join(HERE, "op25_run.py"),
               "--op25-apps", a.op25_apps, "--op25-prefix", a.op25_prefix,
               "--recording", path, "--app", "multi", "--out-dir", run_dir] + extra
        subprocess.run(cmd, check=True)
        out = os.path.join(a.out_dir, "op25_%s.jsonl" % name)
        subprocess.run([sys.executable, os.path.join(HERE, "op25_normalize.py"),
                        "--run-dir", run_dir, "--out", out, "--version", a.version],
                       check=True)


if __name__ == "__main__":
    main()
