# Tuning the Decoder (developer bench)

This is developer documentation. It describes how we measure a change to
the receiver and how the compiled-in defaults are chosen. None of it is a
user feature: `p25 cc`, `p25 trunk` and live mode take no tuning
parameters, and the bench lives under `p25 debug` and hidden flags only.
Sweeps end as new compiled-in defaults (#172).

For what the stages do, see [DECODER.md](DECODER.md). For the quality
figures the bench scores, see [QUALITY.md](QUALITY.md).

## Decode cache and scorer

A full decode of the rush-hour capture takes about 5.5 minutes, and the
same baseline used to be decoded several times by different people and
agents. `tools/decode.py` runs a file decode once and keeps its output;
`tools/score.py` reads one or two outputs and prints the figures that
matter. Both are Python 3, standard library only.

### Running a decode through the cache

```text
tools/decode.py --cache ~/source/trunker-targets/decode_cache \
    --bin <path to a p25 binary> -- \
    trunk --input <capture> --frequency 853450000 --modulation cqpsk --json-output --quality
```

Everything after `--` goes to the binary unchanged. The script prints the
entry's directory on stdout (and `hit` or `miss: decoded` on stderr). An
entry holds:

| File | Contents |
|------|----------|
| `stdout.jsonl` | The decode's JSON lines |
| `stderr.log` | Its stderr |
| `meta.json` | Arguments, binary path and SHA-256, `git describe` of the working directory, input path/size/mtime, wall and user CPU seconds |

The key is a hash over the SHA-256 of the binary, the exact argument list,
and the input file's resolved path, size and modification time. Hashing
the binary rather than naming a commit keys an uncommitted build
correctly. Change any argument (even its order) and it is a new entry.

On a hit the script returns at once. On a miss it runs the decode in the
foreground, writes the entry into a temporary directory and renames it into
place: a failed or interrupted decode leaves no entry, and the error shows
the tail of its stderr. Only file decodes can be cached (an `--input` file
is required), and only stdout and stderr are kept, not audio files.

`--cache` may be left out when `TRUNKER_DECODE_CACHE` names the directory.
Copy a binary you want to keep comparing against out of the cargo target
directory (for example to `~/source/trunker-targets/bin/p25-main-<commit>`):
the next build overwrites it in place.

### Scoring and comparing

```text
tools/score.py RUN [RUN_B] [--weak 851.625,851.825,852.7375,853.1625] [--json]
```

A run is a JSONL file or a cache entry directory. For one run it prints:

- **per voice channel:** voice frames (`voice_frame` lines), and from its
  `channel_quality` line frames expected, `impaired_pct`, `ldus_missed`,
  `phase_error_rms_deg` and `snr_est_db`; then the control channel;
- **classes:** `weak` (the `--weak` frequencies; the default is the
  rush-hour weak four, pass `--weak ''` for none), `good` (every other
  voice channel) and `control`. Class figures are recomputed from the
  channel counts: impaired is (lost + repeated + muted) / frames expected,
  phase error is the symbol-weighted RMS, SNR the symbol-weighted mean in
  dB;
- **totals:** voice frames, calls (`call_quality` lines, so `--quality`
  runs only), TSBK lines (lines without a `type`) and all lines.

Quality figures need a `--quality` decode; without one they print as `-`.

Given two runs A and B it prints every figure as `A>B` with `B - A`, and
checks that **the TSBKs of A appear in B, in order**. Frequencies that a
grant or status message derives from the band plan (every field with
`frequency` in its name except `base_frequency`) are left out when lines
are matched, so a frequency that was `null` in A and has a value in B
counts as `filled`, not as a difference. It reports:

| Name | Meaning |
|------|---------|
| `missing` | A's TSBK is nowhere among B's unmatched lines (A line numbers) |
| `moved` | A's TSBK is in B, but out of order (A line numbers) |
| `extra` | B's TSBK has no match in A (B line numbers) |
| `changed` | Matched, but a frequency changed other than from `null` (A/B line numbers) |

The check passes when nothing is missing, moved or changed; extra lines
are allowed. The exit status is 2 when it fails, 0 otherwise.

`--json` prints the same figures as one JSON object (`channels`, `classes`,
`totals` for one run; `a`, `b`, `delta` and `tsbk` for two) for scripts.

### Gold tests on a cached decode

The Rust gold tests stay the authority for digests and counts. The
rush-hour test can check a cached `--quality` decode instead of decoding
again:

```text
TRUNKER_RUSH_JSONL=<entry>/stdout.jsonl \
    cargo test --release -p trunker --test rush_hour_gold -- --ignored --nocapture
```

That checks the digest, the counts, the frame totals and the channel
classes. The call-event checks (start/end contract, sourced calls, peak
calls) need the decoder's event sink, so only a full run of the test
checks them.

### Tests of the tools

```text
python3 -m unittest discover -s tools
```
