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

## Receiver parameters

Every number the receive chain is tuned by lives in one plain struct,
`ReceiverParams` (`crates/trunker/src/params/`), with one nested struct
per stage. Its defaults are the stages' own constants, so production
decodes exactly as before; each stage constructor takes its struct. A
registry names every tunable with a dotted key, a range and a meaning.

Only `p25 debug probe` and `p25 debug params` accept parameters:

```text
p25 debug params                          # every key, value, range, meaning
p25 debug params --set agc.alpha=0.01     # values after a change
p25 debug params --format json > p.json   # a --params file to edit
p25 debug params --format markdown        # the table below
```

`--set KEY=VALUE` may be repeated and is applied after `--params FILE`.
A params file is one JSON object, flat (`{"agc.alpha": 0.01}`) or nested
(`{"agc": {"alpha": 0.01}}`); flags take `true`/`false` or 0/1. Every
error names the key and the value: an unknown key gets the nearest keys
(`did you mean agc.alpha?`), a value out of range gets the range, and a
fractional value for an integer key is refused rather than rounded.

The table is generated by `p25 debug params --format markdown`; a unit
test fails when it no longer matches the registry.

| Key | Default | Range | Meaning |
|-----|---------|-------|---------|
| `decimation.cutoff_hz` | 6250 | 1000 to 12000 | Cutoff (-6 dB) of every decimation stage, Hz |
| `decimation.max_stage_factor` | 10 | 2 to 25 | Largest decimation factor of one stage |
| `decimation.primary_ref_taps` | 201 | 11 to 4001 | Taps of the first and final stages at 2.4 MS/s input (scaled with the rate) |
| `decimation.intermediate_ref_taps` | 61 | 11 to 1001 | Taps of intermediate stages at 240 kS/s input (scaled with the rate) |
| `decimation.min_taps` | 51 | 3 to 1001 | Fewest taps of any decimation stage |
| `agc.alpha` | 0.005 | 0.000001 to 1 | AGC power smoothing factor, per 24 kHz IF sample |
| `agc.reference` | 0.85 | 0.01 to 10 | AGC target RMS amplitude (full scale 1.0) |
| `rx_filter.rrc` | 0 | 0 or 1 | CQPSK receive filter: 0 the #155 spec filter, 1 the old RRC (alpha 0.2) |
| `rx_filter.passband_edge_hz` | 2880 | 500 to 6000 | Spec receive filter: end of the flat passband, Hz |
| `rx_filter.stopband_edge_hz` | 3840 | 600 to 12000 | Spec receive filter: where the cosine taper reaches zero, Hz |
| `rx_filter.taps` | 51 | 5 to 255 | Receive filter taps at the 24 kHz IF (spec or RRC) |
| `gardner.gain_mu` | 0.025 | 0 to 1 | Timing loop proportional gain, samples per unit of error |
| `gardner.gain_omega` | 0.0000625 | 0 to 0.01 | Timing loop integral gain, samples/symbol per unit of error x |symbol| |
| `gardner.omega_limit` | 0.002 | 0 to 1 | Largest deviation of samples per symbol from 5, samples (absolute) |
| `gardner.error_clip` | 1 | 0.01 to 100 | Timing error clipped to +/- this |
| `gardner.acquisition_gain_mu` | 0 | 0 to 1 | Proportional gain until the first frame sync; 0 = gain_mu throughout (off) |
| `gardner.ted_power_alpha` | 0 | 0 to 1 | Timing error normalisation: symbol power smoothing per symbol; 0 = off |
| `gardner.ted_power_reference` | 0.7225 | 0.01 to 100 | Timing error normalisation: symbol power the error is scaled to |
| `costas.alpha` | 0.008 | 0 to 1 | Costas proportional gain, rad per unit of detector output |
| `costas.beta` | 0.000016000002 | 0 to 0.1 | Costas integral gain, rad/symbol per unit of detector output |
| `costas.max_phase` | 1.5707964 | 0.01 to 3.1415927 | Costas phase clamp, +/- rad |
| `costas.max_frequency` | 0.01 | 0.000001 to 1 | Costas frequency clamp, +/- rad/symbol |
| `costas.clamp_wall_symbols` | 100 | 1 to 1000000 | Symbols at the frequency clamp before the loop resets |
| `costas.normalize_detector` | 0 | 0 or 1 | Divide the Costas detector by |product| and clip it to +/-1 |
| `sync.cqpsk_max_bit_errors` | 6 | 0 to 24 | Most bit errors (of 48) in a CQPSK frame sync |
| `sync.c4fm_max_bit_errors` | 3 | 0 to 24 | Most bit errors (of 48) in a C4FM frame sync |
| `sync.calibration_max_bit_errors` | 3 | 0 to 48 | Most bit errors of a CQPSK sync that recalibrates the slicer |
| `sync.calibrate_slicer` | 1 | 0 or 1 | Recalibrate the CQPSK slicer from sync symbols (0 = fixed +/-2, 0) |
| `framing.sync_tolerance_symbols` | 1 | 0 to 100 | Symbols a voice frame sync may be late before the flywheel coasts |
| `framing.max_coasted_syncs` | 2 | 0 to 100 | Most consecutive frame syncs the flywheel coasts through |
| `framing.sync_timeout_samples` | 24000 | 240 to 2400000 | Probe only: IF samples without frame sync before the demodulator restarts |
| `c4fm.dc_block_alpha` | 0.999 | 0.9 to 0.99999 | C4FM DC blocker pole |
| `c4fm.rrc_rolloff` | 0.2 | 0.05 to 1 | C4FM RRC receive filter roll-off |
| `c4fm.rrc_span_symbols` | 5 | 1 to 20 | C4FM RRC receive filter span each side, symbols |
| `c4fm.initial_outer_deviation_hz` | 1800 | 100 to 5000 | C4FM slicer's starting outer-symbol deviation, Hz |
| `c4fm.search_window_symbols` | 96 | 24 to 10000 | C4FM symbols tried at one sampling phase before the next |

Some experiments of the receiver audit are code changes, not keys: the
Kaiser flat decimator (`TRUNKER_DEC`), an AGC after the receive filter
(`TRUNKER_AGC_POST`), and an FLL. They change the structure of the chain,
so they stay as branches until one wins and becomes the code.

## The probe

`p25 debug probe` decodes **one** channel with the chosen parameters,
prints the decoded events as JSON lines on stdout (as `p25 debug
decode-cc` does), and records the test points asked for.

```text
p25 debug probe --input <recording> --frequency 851625000 \
    [--center-freq HZ] [-s RATE] [--format cf32|u8] \
    [--modulation cqpsk|c4fm] [--set KEY=VALUE]... [--params FILE] \
    [--tap all|TP1,TP4,...] [--tap-dir DIR] [--stats] [--seconds S]

p25 debug probe --clip DIR/tp1_if.cf32 [same options]
```

- **Input.** A wideband recording (CF32, U8, or an SDRconnect WAV, whose
  header gives the rate and whose name gives the centre frequency) plus
  `--frequency`; or a 24 kHz IF clip (below). The channel is shifted to
  0 Hz by the NCO and decimated exactly as in `p25 trunk`.
- **Framing.** The probe uses control-channel framing: strict NID and a
  sync timeout of `framing.sync_timeout_samples`. Voice channels decode
  with it as well; the voice pipeline's shorter timeout and NID seeding
  are not reproduced.
- **`--stats`** prints, for every second of IF, one JSON line per stage
  (`"type": "probe_stats"`, `"stage"`, `"second"`), then one
  `probe_summary` line per stage over the whole run, then the channel's
  `channel_quality` line as `--quality` prints it ([QUALITY.md](QUALITY.md)).
  The stages are `if` (power dBFS), `agc` (gain dB and its spread, output
  RMS), `gardner` (error mean and RMS, % of symbols at the clip, omega
  deviation), `carrier` (Costas phase per symbol and the offset in Hz it
  implies, detector RMS), `slicer` (level error RMS, as phase error for
  CQPSK), `sync` (count, ignored, mean bit errors), `framing` (NIDs,
  NID failures, coasts, rejected coasts, sync-timeout resets, TSBKs,
  voice frames and their mean FEC corrections) and `pulse` (median EVM
  and |P(f)| of the TP5 fits).
- **`--seconds`** stops after that much input.

The tap directory also gets `params.json`, the parameters of the run.

### Cost when off

The stages call a `Probe` trait at each test point (`dsp/probe.rs`). The
pipeline and demodulators are generic over it: production passes
`NoProbe`, whose methods are empty, so the hooks compile away and there
is no test-point branch at all, per sample or per block. Only the probe
pays for its recorder. Defaults are checked byte-identical on the gold
samples (CC, OLD, RUSH1M, and the RUSH gold digest), and the CPU time of
OLD is compared with alternate runs of main and the branch.

## Test points

A stream tap writes `tpN_name.bin`: packed little-endian records, one per
IF sample or per symbol, and `tpN_name.json`, its header:

```json
{"tap": "TP4", "name": "gardner", "data_file": "tp4_gardner.bin",
 "records": 48210, "record_bytes": 32, "rate_hz": 4800,
 "fields": [["if_time", "f64"], ["re", "f32"], ...],
 "modulation": "cqpsk", "frequency_hz": 851625000, "source": {...},
 "params": {...}, "changed": ["agc.alpha=0.01"]}
```

`fields` maps straight onto a numpy structured dtype:
`np.fromfile(bin, dtype=[(n, '<' + t[0] + str(int(t[1:]) // 8)) for n, t in fields])`.
Event taps write `tpN_name.jsonl`, one JSON object per event, each
stamped with `if_index` (IF samples so far) and `symbol` (symbols so
far). IF sample indices count from the first IF sample of the run.

| Tap | Name | Rate | Contents |
|-----|------|------|----------|
| TP1 | `if` | 24 kHz | IF after the NCO and decimator: `tp1_if.cf32` plus `tp1_if.json`, which is a clip sidecar, so the pair is an IF clip |
| TP2 | `agc` | 24 kHz | CQPSK AGC output `re`, `im` and its `gain` |
| TP3 | `rxf` | 24 kHz | CQPSK receive filter output `re`, `im` |
| TP4 | `gardner` | symbol | `if_time` (the symbol's on-time instant in IF samples: newest IF index minus the Gardner delay and the receive filter's group delay), interpolated symbol `re`, `im`, `mu` (fraction), `omega` (samples per symbol), `raw_error` (before normalisation and clip), `error` (as used) |
| TP5 | `pulse` | per TSDU | Data-aided pulse records, below |
| TP6 | `carrier` | symbol | Differential product `product_re`, `product_im`; Costas `phase` (rad), `frequency` (rad/symbol), `detector` output |
| TP7 | `slicer` | symbol | Soft `level` (±1, ±3 ideal) and the `dibit` decided (u8) |
| TP8 | `sync` | event | Every frame sync: `bit_errors`, slicer thresholds `upper`, `mid`, `lower`, `spacing_symbols` since the last, `ignored` (inside an open data unit) |
| TP9 | `framing` | event | `nid` (NAC, DUID, integrity), `tsbk` (opcode, last block), `voice_frame` (FEC corrections per codeword), `link_control`, `crypto_control`, `voice_header`, `data_fragment`, `error`, and the flywheel's `coast`, `coast_rejected`, `sync_timeout_reset` |
| TP10 | `c4fm` | 24 kHz | C4FM `discriminator` output and the matched-filtered `baseband` (the eye, at every sampling phase) |

TP2, TP3, TP4, TP5 and TP6 exist on CQPSK only, TP10 on C4FM only;
`--tap all` selects the taps of the modulation decoded.

Not covered by a tap: the raw recording (read it directly for a wideband
PSD), trellis path metrics (only the decoded result is exposed), and the
status symbols as a stream (they are in the TP5 records and at every 36th
symbol of TP7 from each TP8 sync).

### TP5: the data-aided pulse tap (#164)

For every TSDU whose NID decodes and whose TSBKs all pass the CRC, the
tap rebuilds what was sent: the frame sync is the known pattern, the NID
is re-encoded from its NAC and DUID (BCH), each TSBK is trellis-encoded
again from its checked bytes and interleaved, and the status symbols,
which carry no FEC, are the receiver's decisions. It writes:

- `tp5_pulse.cf32`: the raw IF of each unit (before the AGC and receive
  filter), with 25 samples of margin each side;
- `tp5_pulse.jsonl`: per unit `nac`, `blocks`, `if_start` (absolute IF
  index of its first sample), `file_offset` and `if_samples` (where it
  is in the `.cf32`), `first_symbol_offset` (the first symbol's on-time
  instant within the unit, from a fit of the Gardner instants to a
  5-sample grid), `timing_rms_samples` (jitter about that grid),
  `cfo_rad_per_sample` (the mean Costas rotation per symbol / 5),
  `symbol_errors` (decisions that differ from what was sent), `dibits`
  (the sent dibits as a string of 0-3), and `fit`.

`fit` is a least-squares fit of a complex FIR of ±4 symbols (41 taps at
5 samples per symbol) from the unit's π/4-DQPSK symbols (TIA-102.BAAA-B
Table 21, the differential phase from the sent dibits) to its IF:
`evm_db` (residual over fitted power) and `magnitude_db` of |P(f)|
relative to DC at `frequencies_hz`. Before the fit the carrier is
removed in two steps: the Costas offset, then a data-aided phase track
(the phase of s*ₖ·y(tₖ) averaged over ±12 symbols, linear between
symbols). The second step is needed: on the SRRCS simulcast control
channel the carrier phase wanders by 1 to 3 rad within one TSDU, and
without the track the fit's EVM is about +5 dB; with it, about −20 dB.
The constant phase of the differential encoding and the IF gain fall into
the complex taps. The tap's IF includes the decimator, so the fit is
transmitter plus decimator: divide the decimator's response out, or cut
the clip with a flat decimator. On a synthetic signal with a known pulse,
a 100 Hz offset and a carrier phase wandering ±2 rad at 8 Hz, the fit
recovers the pulse to within 0.5 dB out to 4 kHz (unit test
`the_pulse_tap_recovers_the_transmit_pulse_to_4_khz`).

On the first 20 s of the rush-hour control channel (853.450 MHz,
`--tap pulse --stats`), 264 TSDUs fit with a median EVM of −20.0 dB and
a median |P(f)| (transmitter, simulcast channel and 6 MS/s decimator) of
−1.05, −3.87, −6.00, −8.58, −12.79 and −16.91 dB at 960, 1920, 2400,
2880, 3500 and 4000 Hz.

## IF clips

A clip is one channel's 24 kHz IF as CF32 (`x.cf32`) with a sidecar
(`x.json`):

```json
{"format": "cf32", "sample_rate_hz": 24000, "frequency_hz": 851625000,
 "modulation": "cqpsk", "decimation_fingerprint": "6c1f0e2a9b3d4c57",
 "source": {"path": "...", "center_frequency_hz": 852453125,
            "sample_rate_hz": 6000000, "start_sample": 0}}
```

`format` and `sample_rate_hz` must be `cf32` and 24000; other fields
may be added and are ignored. `decimation_fingerprint` is a hash of the
`decimation.*` keys that cut the clip; probing a clip with different
ones warns, because the decimator does not run on a clip. A clip runs
straight into the demodulator, so it decodes exactly as the channel did
inside the wideband decode, in a fraction of the time. TP1 writes a clip.
