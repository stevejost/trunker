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
tools/decode.py --cache <cache-dir> \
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
| `meta.json` | Arguments, binary path, SHA-256 and `--version`, `cwd_git_describe` (`git describe` of the directory decode.py ran in, which says nothing about the binary's source), input path/size/mtime, wall seconds, user and system CPU seconds, peak RSS in KiB (`max_rss_kb`; entries made before #160 have only wall and user CPU) |

The key is a hash over the SHA-256 of the binary, the exact argument list,
the input file's resolved path, size and modification time, the SHA-256
of every other argument that names a file (`--params`, `--clip`, `--plan`,
`--clip-set`: edit one and it is a new decode) and of the input's
`--record-iq` sidecar (`INPUT.json`, which sets the centre and passband),
and `RUST_LOG` and any `TRUNKER_*` variables that are set. Hashing the
binary rather than naming a commit keys an uncommitted build correctly. Change any argument (even
its order) and it is a new entry.

On a hit the script returns at once. On a miss it runs the decode in the
foreground, writes the entry into a temporary directory and renames it into
place: a failed or interrupted decode leaves no entry, and the error shows
the tail of its stderr. The binary is hashed again after the decode; if it
was rebuilt in place meanwhile, nothing is cached. Only file decodes can
be cached (an `--input` file is required), and only stdout and stderr are
kept, so a decode that writes files of its own (`--tap-dir`,
`--audio-file`, `--output-dir`, `-o`) is refused: a hit would not write
them.

`--cache` may be left out when `TRUNKER_DECODE_CACHE` names the directory.
Copy a binary you want to keep comparing against out of the cargo target
directory (for example to `<bin-dir>/p25-main-<commit>`, outside it):
the next build overwrites it in place.

### Scoring and comparing

```text
tools/score.py RUN [RUN_B] [--weak 851.625,851.825,852.7375,853.1625] [--extends] [--json]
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
are allowed. The exit status is 2 when it fails, 0 otherwise. It also
lists the line kinds (a `type`, or a TSBK's message name) that only one
run has, so new event lines such as `patch_started` show as added kinds.

For a round that adds JSON fields (#196), `--extends` matches B's TSBKs
to A's on the keys A uses for that message name only. It lists the keys B
adds, per message name or line type, with B line counts and example
values. Unmatched lines of the same name in the same gap are paired, and
their differing values (a key B dropped shows as `"(absent)"`) are listed
per key under `values changed`, so an intended change such as a
`system_time` format stands out; changed values still fail the check.
Example values are kept only for keys on the allowlist in `score.py`
(`SHOWN_KEYS`: talkgroups, channels and frequencies, system and site,
times, call flags and quality figures). Every other key shows
`(values not shown)`: unit addresses (`source`, `target`, DENY_RSP's
`additional`), raw payloads that can embed them (`data`, `lc_data`) and
any key a round adds that is not on the list. A line of A found
elsewhere in B is `moved` and takes that B line, so it is neither paired
nor extra.

`--json` prints the same figures as one JSON object (`channels`, `classes`,
`totals` for one run; `a`, `b`, `delta`, `kinds` and `tsbk` for two, plus
`added_keys` with `--extends`) for scripts.

### Gold tests on a cached decode

The Rust gold tests stay the authority for digests and counts. The
rush-hour test can check a cached `--quality` decode instead of decoding
again:

```text
TRUNKER_RUSH_JSONL=<entry>/stdout.jsonl \
    cargo test --release -p trunker --test rush_hour_gold -- --ignored --nocapture
```

That checks the digest, the counts, the frame totals and the channel
classes **of a decode some binary made earlier, not of the code under
test**: the test says so, and prints the binary and its hash from the
entry's `meta.json`. Make sure the entry is from the binary you mean. The call-event checks (start/end contract, sourced calls, peak
calls) need the decoder's event sink, so only a full run of the test
checks them.

### Tests of the tools

```text
python3 -m unittest discover -s tools
```

## Front end (#145, #194)

Production takes every channel's IF from the FFT channelizer
(`dsp/channelizer.rs`, see DECODER.md). The per-channel DDC it replaced
(an NCO and the decimation cascade per channel) was kept behind a hidden
`--front-end ddc` option until a live ABBA comparison validated the
channelizer, then deleted (#194). The bench below (`p25 debug probe`,
`p25 debug filter`) cuts its channels with the same channelizer, run from
the recording's first sample as `p25 trunk` runs it, so a clip is the IF
`p25 trunk` cuts at the channel's nominal offset, bit for bit (a trunk
voice channel's offset also carries the LO correction, see the probe's
differences below).

## Receiver parameters

Every number the receive chain is tuned by lives in one plain struct,
`ReceiverParams` (`crates/trunker/src/params/`), with one nested struct
per stage. Its defaults are the stages' own constants, so production
decodes exactly as before; each stage constructor takes its struct. A
registry names every tunable with a dotted key, a range and a meaning.

Production has one set per channel role. The defaults (and the table
below) are the control channel's; a voice channel's
(`ReceiverParams::production_voice`) differ in the two tracking loops of
the fade retune (#201): `agc.alpha` 0.001 and `gardner.gain_mu` 0.003.

Only `p25 debug` subcommands accept parameters: `probe` and `params`
(`--set`, `--params`), `filter` (the `decimation.*` keys a clip is cut
with) and `sweep` (its plan):

```text
p25 debug params                          # every key, value, range, meaning
p25 debug params --set agc.alpha=0.01     # values after a change
p25 debug params --role voice             # a voice channel's values
p25 debug params --format json > p.json   # a --params file to edit
p25 debug params --format markdown        # the table below
```

`--set KEY=VALUE` may be repeated and is applied after `--params FILE`.
Both apply on top of the production parameters of the role (`--role`,
`control` by default; a sweep, each clip's role), so a key set
explicitly has the same value for either role, and a key left alone
keeps its role's production value.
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
| `rx_filter.passband_edge_hz` | 4000 | 500 to 6000 | Spec receive filter: end of the flat passband, Hz |
| `rx_filter.stopband_edge_hz` | 6000 | 600 to 12000 | Spec receive filter: where the cosine taper reaches zero, Hz |
| `rx_filter.taps` | 51 | 5 to 255 | Receive filter taps at the 24 kHz IF (spec or RRC) |
| `gardner.gain_mu` | 0.012 | 0 to 1 | Timing loop proportional gain after the first sync, samples per unit of normalised error |
| `gardner.gain_omega` | 0.000002 | 0 to 0.01 | Timing loop integral gain after the first sync, samples/symbol per unit of normalised error |
| `gardner.omega_limit` | 0.0005 | 0 to 0.5 | Largest deviation of samples per symbol from its centre (5 or the clock seed), samples |
| `gardner.error_clip` | 1 | 0.01 to 100 | Normalised timing error clipped to +/- this |
| `gardner.acquisition_gain_mu` | 0.1 | 0 to 1 | Timing loop proportional gain until the first sync (omega held until then) |
| `gardner.power_alpha` | 0.01 | 0.000001 to 1 | Smoothing per symbol of the symbol power that normalises the timing error |
| `costas.alpha` | 0.008 | 0 to 1 | Costas proportional gain, rad per unit of detector output |
| `costas.beta` | 0 | 0 to 0.1 | Costas integral gain, rad/symbol per unit of detector output |
| `costas.max_phase` | 0.7853982 | 0.01 to 3.1415927 | Costas phase limit around its reference (seed or last sync), +/- rad |
| `costas.max_frequency` | 0.01 | 0.000001 to 1 | Costas frequency clamp, +/- rad/symbol |
| `costas.clamp_wall_symbols` | 100 | 1 to 1000000 | Symbols at the frequency clamp before the loop resets |
| `costas.normalize_detector` | 0 | 0 or 1 | Costas detector over abs(product), times the nominal abs(product) (gain-neutral) |
| `costas.error_clip` | 1 | 0 to 100 | Costas detector clipped to +/- this many nominal abs(product); 0 = no clip |
| `afc.coarse_block_samples` | 360 | 24 to 24000 | AFC coarse acquisition: IF samples per block |
| `afc.coarse_blocks` | 5 | 0 to 100 | AFC coarse acquisition blocks after a cold start finds no sync within its timeout; 0 = none |
| `afc.tracking_gain` | 0.00041666668 | 0 to 1 | AFC: share of the Costas phase moved into the rotator per symbol in a data unit; 0 = off |
| `afc.costas_hold_symbols` | 360 | 0 to 1000000 | Consecutive symbols outside a data unit before a confirmed Costas loop is held; 0 = never |
| `sync.cqpsk_max_bit_errors` | 6 | 0 to 24 | Most bit errors (of 48) in a CQPSK frame sync |
| `sync.c4fm_max_bit_errors` | 3 | 0 to 24 | Most bit errors (of 48) in a C4FM frame sync |
| `framing.sync_tolerance_symbols` | 1 | 0 to 100 | Symbols a voice frame sync may be late before the flywheel coasts |
| `framing.max_coasted_syncs` | 2 | 0 to 100 | Most consecutive frame syncs the flywheel coasts through |
| `framing.cc_sync_timeout_samples` | 24000 | 240 to 2400000 | Bench only: control channel IF samples without frame sync before a restart |
| `framing.voice_sync_timeout_samples` | 12000 | 240 to 2400000 | Bench only: voice channel IF samples without frame sync before a restart |
| `c4fm.initial_outer_deviation_hz` | 1800 | 100 to 5000 | C4FM slicer's starting outer-symbol deviation, Hz |
| `voice.soft_decision` | 0 | 0 or 1 | Voice frame Golay/Hamming decoded by Chase-2 on soft levels (0 = hard decisions, #167) |

### The CQPSK level plan (#163, #116)

The loops see symbols far above the AGC reference: the spec receive
filter passes the signal band with gain, so |symbol|² is about 3.05 on
the measured on-air pulse (#164) at the nominal level (`agc.reference`
0.85, AGC output power 0.72), and about 1.96 on the BAAA-B raised
cosine. The pipeline derives this nominal from `agc.reference` and the
receive filter's taps; `costas.normalize_detector` uses it.

- **AGC.** The power estimate is the running mean of every sample until
  that would weight a sample less than `agc.alpha`, then the EMA. So the
  gain is right from the first sample after a start or a reset, instead
  of ramping for about 80 ms from unity (#116). With the cold start
  fixed, 0.0005 to 0.005 were equal within the noise on the #163 clips
  (voice impaired 2.8 to 3.0%), and a slower AGC follows a keyup more
  slowly; `agc.alpha` stays 0.005 on the control channel, and the fade
  retune below set it to 0.001 on voice channels.
- **Timing loop.** The Gardner error is divided by a mean of |on-time
  symbol|² (`gardner.power_alpha`, about 100 symbols), so its gains are in
  samples per unit of normalised error and do not depend on the level.
  The normalised detector's slope is about 0.68 per sample of timing
  error on the measured pulse. Until the first frame sync the loop
  acquires at `gardner.acquisition_gain_mu` (0.1: within 0.25 sample in
  about 35 symbols from half a symbol off) with omega held at its centre;
  after it, it tracks at `gardner.gain_mu` and `gardner.gain_omega`
  (0.012 and 2e-6; on voice channels 0.003 since the fade retune
  below).
  Omega's centre is 5 samples per symbol, or a clock-error seed
  (`ChannelPipeline::seed_clock_error_ppm`), and `gardner.omega_limit`
  (100 ppm) bounds it around that centre. Every trunk pipeline after the
  control channel settles is seeded from the LO error
  (`ChannelPipeline::seed_lo_error`): the symbol clock and the LO share
  one reference, so the clock error is the LO error negated
  (`LoError::clock_error_ppm`). On RUSH the control channel's LO error is
  +0.52 ppm and its measured symbol period 4.9999974 IF samples, -0.51
  ppm, as the sign predicts.
- **Carrier loop.** The Costas loop is first order (`costas.beta` 0):
  the AFC carries the frequency, so the loop's own frequency integrator
  only added noise, and at `costas.alpha` 0.004, 0.008 and 0.012 with
  beta 0 or alpha²/4 the 16 clips scored within 0.03 points of each
  other. Its detector is clipped to ±1 nominal |product|
  (`costas.error_clip`), which bounds what one impulse or fade can do and
  measured neutral on the clips and on RUSH1M and OLD.

Before #163 the error was not normalised: the old proportional gain
0.025 was 0.076 in normalised units at the nominal level (six times
today's control channel gain, 25 times the voice channels'), and the
integral gain about 170 times today's. On the weak voice clips that
swung omega across its whole ±0.002 clamp (pinned at 10 to 17% of the
frame syncs) and clipped 9 to 16% of the timing errors, with 4 symbol
slips a minute on two of them; on the branch none is pinned, 2 to 3.4%
clip, and the probe finds no slips.

`tools/bench/gardner_gain_plan.json` is the gain sweep, 165 decodes in
3 s over every clip of the SRRCS set:

```text
point  gardner.gain_mu  gardner.gain_omega  impaired_pct(voice)  tsbks(control)  holdout
1      0.006            0                   2.82                 12324            ok
4      0.012            0                   2.88                 12324            ok
0      0.012            0.000002            2.90                 12324            ok
2      0.006            0.000002            2.98                 12324            ok
8      0.018            0.00001             2.99                 12324            ok
6      0.018            0                   3.02                 12324            ok
5      0.012            0.00001             3.22                 12324            ok
9      0.025            0                   3.33                 12324            REJECTED (rush1m_853162500)
12     0.05             0                   4.57                 12324            ok
```

The proportional gain is flat from 0.006 to 0.018 and worse above; the
default, 0.012, is in the middle of the flat range (a finer grid, 0.006
to 0.016 in steps of 0.002, spanned 2.8 to 3.2%; #201 has since set
0.003 on voice channels, see the fade retune below). The integral gain
is equal within the noise from 0 to 1e-5 (8e-5 was worse); 2e-6 keeps a
small integrator for a receiver whose clock is off, time constant 1.25 s
at 0.012 (0.31 s at the voice channels' 0.003). `gardner.omega_limit`
(1e-4 to 2e-3) and `gardner.acquisition_gain_mu` (0.012 to 0.2) make no
difference on the clips, which decode continuously; the acquisition gain
is set by the tests of a cold burst in `pipeline.rs` instead, which on
the old gains found a -44 dBFS burst's first NID only 240 to 600 symbols
in, and now within the first frame at every sampling phase.

One clip moves the other way: the OLD 853.1625 holdout decodes 333
voice frames at every point of the plan, against 405 before #163. A
call there is found 1.4 s late, after three sync-timeout restarts,
although its syncs have no bit errors. Of everything swept only
`agc.alpha` 0.05 recovers it, so this is the cold carrier loop: OLD's
voice channels are about 570 Hz off, and after a restart the AGC's
gain is now right at once, which changes how the Costas loop acquires
that offset. In a full trunk decode the voice channels are seeded from
the control channel and keep their AGC across restarts, and OLD's
853.1625 decodes the same 414 frames as before. The cure is frequency
acquisition (an FLL), not an AGC setting.

Some experiments of the receiver audit are code changes, not keys: the
Kaiser flat decimator (`TRUNKER_DEC`), an AGC after the receive filter
(`TRUNKER_AGC_POST`), an FLL (since #162 the AFC, `afc.*`), and
receive-filter taps from a file (an MMSE design). They change the
structure of the chain, so they stay as branches until one wins and
becomes the code.

### The fade retune (#201)

On voice channels, `gardner.gain_mu` 0.012 → 0.003 and `agc.alpha`
0.005 → 0.001 (`gardner::VOICE_GAIN_MU`, `agc::VOICE_ALPHA`, applied by
`ReceiverParams::for_voice`): a timing loop of about 100 ms (about 3.3
Hz noise bandwidth: 2.5 Hz from the proportional path, the rest from the
integrator at damping 0.87) instead of 25 ms (10 Hz), and an AGC of 42
ms instead of 8 ms. The #163 sweeps scored all impaired voice, which is
dominated by noise-like errors, and found both flat (0.006 was already
the best timing gain it tried). What separated trunker from SDRTrunk on
RUSH was a different population: 81 voice codewords that only trunker
lost, nearly all single codewords inside short frequency-selective
simulcast nulls (they decorrelate in about 20 ms) on the weak four. In a
null the timing detector's output is mostly noise; slow loops ride
through it. The control channel keeps 0.012 and 0.005 (the live check
below); the C4FM path uses neither loop.

Variants on 24 kHz IF clips around those events (round/eq-sync, not
merged), with good channels as controls and RUSH1M as holdout:

| Variant | 81 trunker-only events still impaired (mean bits) | 24 SDRTrunk-only events impaired | impaired codewords, RUSH event clips | impaired codewords, RUSH1M clips |
|---|---|---|---|---|
| production (0.012, 0.005) | 62 (12.1) | 6 | 257 | 91 |
| `gardner.gain_mu` 0.003 | 47 (10.9) | 6 | 236 | 87 |
| **`gain_mu` 0.003 + `agc.alpha` 0.001** | **44 (10.4)** | **5** | **228** | **79** |
| fade gate, hard −3 dB, all loops | 48 (10.6) | 3 | 239 | 81 |
| sync-trained equalizer, T/2 ±1 | 47 (10.9) | 8 | 308 | 108 |
| sync-trained equalizer, T-spaced | 63 (12.2) | 5 | 272 | 92 |
| sync re-anchor of timing, 0.5 | 61 (11.9) | 6 | 265 | 97 |
| narrower rx filter | 70 (12.7) | 6 | 296 | 102 |

The grid of the two keys is a flat plateau over 0.002 to 0.006 ×
0.0005 to 0.002; the voice values sit inside it.

Full decodes against main 1c9a3bf of a first round that set both loops
on every CQPSK channel, and of each constant alone:

| Decode | weak four impaired, RUSH | voice frames, RUSH | weak four impaired, RUSH1M | voice frames, RUSH1M | OLD 851.85 impaired (LDUs missed) |
|---|---|---|---|---|---|
| main | 1.62% | 59,305 | 2.69% | 16,027 | 6.13% (1) |
| `gain_mu` 0.003 alone | 1.40% | +9 | 2.36% | +18 | 6.64% (2) |
| `agc.alpha` 0.001 alone | 1.36% | +9 | 2.78% | +0 | 6.28% (1) |
| both | 1.25% | +18 | 2.33% | +18 | 6.64% (2) |

- **RUSH:** +18 frames, two LDUs found (852.7375 and 853.6125; LDUs
  missed 3 → 1); 851.625 0.80 → 0.49%, 851.825 1.76 → 1.28%, 852.7375
  2.77 → 2.14%, 853.1625 2.13 → 1.97%, 853.6125 0.50 → 0.17%; 851.85
  0.51 → 0.63% (one codeword of 792). All 12,151 TSBKs in place.
  Shared LDUs against SDRTrunk: 0.78% impaired against its 0.76% (main
  0.84% against 0.74%); first LDU impaired 2.05 → 1.71%.
- **RUSH1M:** +18 frames (852.7375 and 853.1625, LDUs missed 2 → 0);
  all 2,418 TSBKs in place.
- **OLD:** −9 frames: one LDU on 851.85 at about 22 s, missed at a sync
  loss (the probe shows its NID failing). It is marginal: every cold
  `p25 debug probe` of that channel, from eight start times and main's
  loops included, loses the same LDU. On the frames both decode, 851.85
  has 9 codewords of 11 or more bits that only main has and 5 that only
  this has. All 9,906 TSBKs in place, and the same on the U8 twin.
- **CC capture:** CQPSK 1,226 TSBKs, byte-identical but for the quality
  line (EVM 9.10 → 9.05%); C4FM byte-identical.

**Live, and the scope.** On the CI lab's RSPdx-R2 (8 × 60 s slices in
ABBA order, main against the first round), voice confirmed the
recordings: impaired 0.31 → 0.13%, LDUs missed 2 → 0, sync losses 2 → 0.
The control channel did not: in 3 of the 4 adjacent pairs the first
round decoded fewer TSBKs (−103, −175, −119, +18; about −4.5%) at a
slightly higher phase error (8.4 to 11.3° against 9.4 to 12.2°), which no
recording had shown. No TSBK may be lost, so the slow loops are scoped
to voice pipelines (`ChannelPipeline::for_voice_channelizer`, built by
the channel manager, and `p25 debug decode-voice`); `p25 cc`, the trunk
decoder's control channel and every other pipeline keep the defaults.

Scoped, against main 1c9a3bf: every TSBK line and every control
channel quality line is byte-identical on RUSH, RUSH1M, OLD and its U8
twin, and the whole output is byte-identical on the CC capture (CQPSK
and C4FM) and the live RTL-SDR capture (`srrcs_live.u8`, `p25 cc`, 2,541
TSBKs). The voice is the first round's: on RUSH every voice, link
control and quality line is identical (4 TSBK lines sit one to four
lines away among them, so the digest differs); on RUSH1M one link
control line more on 851.625 (a GRP_V_CH_USR) and on OLD one FEC error
fewer in one frame on 851.85. Those come from the voice pipelines'
seed: the control channel's LO estimate, which differed in the fourth
digit with its loops slowed.

- **Costs.** Link control lines on the weak channels: net −11 on RUSH,
  −3 on RUSH1M, −2 on OLD (hang-time TDULC repeats, one CALL_TERM on
  852.7375, and on OLD the lost LDU1's); calls are unchanged. A voice
  pipeline's slower AGC follows a downward step in level more slowly:
  from 20 dB above the signal to within 2x of its amplitude in 0.15 s
  against 0.03 s, as after the DC blocker switches on in the first 0.32
  s of a decode (`tests/dc_start_synthetic.rs` measures this on a control
  channel, which keeps 0.005). The slower timing loop follows a timing
  step after lock more slowly: one sample back within 0.25 sample after
  526 symbols (110 ms) against 171, and within 0.1 after 0.57 s past a
  0.17-sample overshoot of the integrator (test
  `recovers_from_a_timing_step_while_tracking`). Without a clock seed (a
  voice pipeline started before the control channel's first LO estimate,
  and the bench's voice clips) its static error at 50 ppm is 0.12 sample
  until the integrator removes it (0.03 at 0.012). The recordings are all
  within 0.6 ppm and exercise neither. User CPU on RUSH was flat for the
  first round (ABBA: main 30.4 and 30.1 s, it 30.0 and 29.5 s).

### Soft-decision TSBK trellis (#167)

TSBKs are Viterbi-decoded on the soft levels, with the squared distance
round the phase circle as branch metric (`p25/trellis.rs`, `p25/soft.rs`);
a block whose soft decode fails its CRC is decoded again on the hard
decisions, so soft decoding adds TSBKs and never loses one. On the
control-channel recording through the C4FM path, hard decisions decoded
785 TSBKs; soft decisions with a line metric (+3 and −3 six levels apart)
221, and on the circle 932, a strict superset of the 785; OLD through
the C4FM path gains 135 TSBKs and, with the hard retry, loses none.
Synthetic constant-envelope C4FM favours the circle too. Through the
CQPSK path the output of RUSH, RUSH1M and the control-channel recording
is byte-identical to hard decoding. (Those C4FM figures are from the old
receiver: discriminator, RRC filter. The §8.6 integrate-and-dump (#158)
reads the phase change over a symbol, which lies on the circle by
construction, and decodes 1,226 TSBKs there.)

### Soft-decision voice FEC (#167)

With `voice.soft_decision=1`, voice frames decode their Golay (23,12)
chunks u_0..u_3 and Hamming (15,11) chunks u_4..u_6 with Chase-2 on the
symbols' soft levels (`p25/coding/chase.rs`). Each bit's reliability is
its symbol's distance from the bit's decision boundary on the phase
circle (`p25/soft.rs`), taken through the same zigzag as the bit; a bit
whose level disagrees with the hard decision would count as undecided
(0); since #171 that happens on neither path. The error count per chunk
stays the Hamming distance from the received hard word to the chosen
codeword, so the BABA repeat and mute rules read it as before. Per chunk
Chase-2 can only raise it, and a chunk received as a codeword decodes
the same on both paths. Per frame the total can fall: a soft u_0 that
differs from the hard one is a different PN seed, so u_1..u_6 are
descrambled, and counted, against other masks. In the round's clip A/B
7 frames went from repeated to played that way, about 4 of them
probably garbage.

**The default is hard (0).** On the recordings soft voice decoding did
not meet #167's acceptance: weak-four impaired rose 2.84→2.98% on RUSH1M
and 2.04→2.13% on RUSH; the synthetic whole-frame gain was 0.36–0.48 dB
against the 1.5 dB target; on a real-signal pitch check u_0 favoured
soft (17 to 3) but u_1..u_3 favoured hard (68 to 51). On the C4FM path
(OLD with `--modulation c4fm`) it changed 9.8% of frames and raised
impaired 8.49→9.47%. Re-decide once a real-signal arbiter with ground
truth exists (#147, #151).

A tried variant, reliabilities scaled by each symbol's IF amplitude
(the scale of a differential product), gained nothing on the synthetic
sweep (−0.11 to +0.14 dB) and was removed; it is in the history of
`crates/trunker/tests/soft_decision.rs`.

Untested cases: C4FM voice on a constant-envelope channel (no
recording); there a confident outer symbol that overshoots past ±4 is
clamped to ±4 and gets MSB reliability 0.

**Benchmark caveat.** Soft decoding reports error counts above the hard
radius (up to 7 per Golay and 5 per Hamming chunk); hard decoders,
competitors included, cap them at 3 and 1. The benchmark's impaired
figure applies the BABA repeat rule to the totals, so with
`voice.soft_decision=1` it is not like-for-like: score capped counts, or
wrong frames played against truth, before comparing.

`voice.soft_decision=1` is reachable on the bench only (`p25 debug probe
--set voice.soft_decision=1`, or a sweep point); there is no `p25 trunk`
option.

Two ignored tests in `crates/trunker/tests/soft_decision.rs` measure it
(`cargo test --release -p trunker --test soft_decision -- --ignored
--nocapture`):

- `synthetic_sweep` sends known voice LDUs and TSDUs through the CQPSK
  modulator, white noise (and a flat 10 Hz two-ray beat) and the real
  receiver, decodes every frame and TSBK hard and soft from the same
  received symbols, and prints error rates against the truth and the
  Es/N0 gain at 1% (about a minute).
- `clip_frame_pairs` decodes the IF clips named in
  `TRUNKER_SOFT_AB_CLIPS` (comma-separated) with `voice.soft_decision` 1
  and 0, and writes one JSON line per voice frame with both decodes and
  their vocoder classes to `TRUNKER_SOFT_AB_OUT`.

## The probe

`p25 debug probe` decodes **one** channel with the chosen parameters,
prints the decoded events as JSON lines on stdout (as `p25 debug
decode-cc` does), and records the test points asked for.

```text
p25 debug probe --input <recording> --frequency 851625000 \
    [--center-freq HZ] [-s RATE] [--format cf32|u8] \
    [--modulation cqpsk|c4fm] [--role control|voice] \
    [--set KEY=VALUE]... [--params FILE] \
    [--tap all|TP1,TP4,...] [--tap-dir DIR] [--stats] [--start S] [--seconds S] \
    [--pulse-track-symbols N] [--pulse-amplitude-track]

p25 debug probe --clip DIR/tp1_if.cf32 [same options]
```

- **Input.** A wideband recording (CF32, U8, or an SDRconnect WAV, whose
  header gives the rate and whose name gives the centre frequency) plus
  `--frequency`; or a 24 kHz IF clip (below). The channel is cut to the
  IF by the channelizer exactly as in `p25 trunk`: run from the
  recording's first sample, so `--start` skips IF samples, not the
  channelizer's input, and the IF is a clip's of the same range.
- **Framing.** `--role` says what the channel carries, `control`
  (default) or `voice`, and the probe decodes it with that role's
  production parameters (`--set` and `--params` apply on top) and frames
  it as `p25 trunk` frames that channel: strict NID, and the sync
  timeout of
  `framing.cc_sync_timeout_samples` (24,000 IF samples, production's) or
  `framing.voice_sync_timeout_samples` (12,000, production's voice
  timeout). Two differences stay: a voice channel is decoded continuously
  rather than from each grant, and it is not tuned by the control
  channel's LO error, so its Costas loop pulls in the carrier cold
  (with the AFC's coarse acquisition only after a start that found no
  sync, #162), where a trunk voice pipeline starts settled on frequency
  and timing. The probe's voice framing is not the trunk
  voice pipeline's, so per channel `frames_expected` can differ by whole
  LDUs at call acquisition; score trunk-level acceptance (frames, calls,
  gold) on full decodes.
- **`--stats`** prints, for every second of IF, one JSON line per stage
  (`"type": "probe_stats"`, `"stage"`, `"second"`), then one
  `probe_summary` line per stage over the whole run, then the channel's
  `channel_quality` line as `--quality` prints it ([QUALITY.md](QUALITY.md)).
  The stages are `if` (power dBFS), `agc` (gain dB and its spread, output
  RMS), `gardner` (error mean and RMS, % of symbols at the clip, omega
  deviation), `carrier` (the carrier's rotation per symbol, the AFC's
  offset plus the Costas phase, and the offset in Hz it implies, detector
  RMS), `slicer` (level error RMS, as phase error for
  CQPSK), `sync` (count, ignored, mean bit errors), `framing` (NIDs,
  NID failures, coasts, rejected coasts, sync-timeout resets, TSBKs,
  voice frames and their mean FEC corrections) and `pulse` (median EVM
  and |P(f)| of the TP5 fits).
- **`--start`** skips that much input first (read, not decoded), and
  **`--seconds`** stops after that much more. TP1's sidecar records the
  range decoded.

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

**Indices across taps.** The per-symbol taps (TP4, TP6, TP7) write one
record per symbol, so record *i* is symbol *i*: the `symbol` stamp of an
event tap counts the same symbols. A TP8 sync event is stamped after its
last symbol, so its 24 sync symbols are records `symbol - 24` to
`symbol - 1` of TP4, TP6 and TP7. The per-sample taps (TP1, TP2, TP3,
TP10) write one record per IF sample, so record *n* is `if_index` *n*.

| Tap | Name | Rate | Contents |
|-----|------|------|----------|
| TP1 | `if` | 24 kHz | IF from the channelizer: `tp1_if.cf32` plus `tp1_if.json`, which is a clip sidecar, so the pair is an IF clip |
| TP2 | `agc` | 24 kHz | CQPSK AGC output `re`, `im` and its `gain` |
| TP3 | `rxf` | 24 kHz | CQPSK receive filter output `re`, `im` |
| TP4 | `gardner` | symbol | `if_time` (the symbol's on-time instant in IF samples: newest IF index minus the Gardner delay and the receive filter's group delay), interpolated symbol `re`, `im`, `mu` (fraction), `omega` (samples per symbol), `raw_error` (before normalisation and clip), `error` (as used) |
| TP5 | `pulse` | per TSDU | Data-aided pulse records, below |
| TP6 | `carrier` | symbol | Differential product `product_re`, `product_im`; Costas `phase` (rad), `frequency` (rad/symbol), `detector` output; `afc_hz`, the offset the AFC removed ahead of the AGC (#162) |
| TP7 | `slicer` | symbol | Soft `level` (±1, ±3 ideal) and the `dibit` decided (u8) |
| TP8 | `sync` | event | Every frame sync: `bit_errors`, slicer thresholds `upper`, `mid`, `lower`, `spacing_symbols` since the last, `ignored` (inside an open data unit) |
| TP9 | `framing` | event | `nid` (NAC, DUID, integrity), `tsbk` (opcode, last block), `voice_frame` (FEC corrections per codeword), `link_control`, `crypto_control`, `voice_header`, `data_fragment`, `error`, and the flywheel's `coast`, `coast_rejected`, `sync_timeout_reset` |
| TP10 | `c4fm` | 24 kHz | C4FM integrate-and-dump output `baseband`, in levels (the eye, at every sampling phase) |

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
  `cfo_rad_per_sample` (the mean carrier rotation per symbol, the AFC's
  offset plus the Costas phase, / 5),
  `symbol_errors` (decisions that differ from what was sent), `dibits`
  (the sent dibits as a string of 0-3), and `fit`.

`fit` is a least-squares fit of a complex FIR of ±4 symbols (41 taps at
5 samples per symbol) from the unit's π/4-DQPSK symbols (TIA-102.BAAA-B
Table 21, the differential phase from the sent dibits) to its IF:
`evm_db` (residual over fitted power), and `magnitude_db` and
`magnitude_negative_db` of |P(+f)| and |P(-f)| relative to DC at
`frequencies_hz`. Before the fit the carrier is removed in two steps:
the Costas offset, then a data-aided track (the mean of s*ₖ·y(tₖ) over
±`track_half_window_symbols` symbols, 12 by default, linear between
symbols). The track always removes the phase; with
`--pulse-amplitude-track` it also divides out the amplitude relative to
the unit's mean (`amplitude_track` in the record), so simulcast fading
within a unit is not counted as residual. `--pulse-track-symbols N` sets
the half window. The phase step is needed: on the SRRCS simulcast
control channel the carrier phase wanders by 1 to 3 rad within one TSDU,
and without the track the fit's EVM is about +5 dB; with it, about −20
dB. On seconds 5 to 10 of the CC sample the amplitude track takes the
median EVM from −11.7 to −14.6 dB (65 TSDUs).
The constant phase of the differential encoding and the IF gain fall into
the complex taps. The tap's IF includes the decimator, so the fit is
transmitter plus decimator: divide the decimator's response out, or cut
the clip with a flat decimator. The decimator acts at f plus the carrier
offset, and the pulse is complex, so |P(+f)| and |P(-f)| differ (up to
0.3 dB at a 500 Hz offset): compare both. The summary's
`magnitude_db_median` is |P(+f)|. The fit covers TSDUs only: voice units
have no re-encoder yet. On a synthetic signal with a known pulse,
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
 "modulation": null, "decimator_fingerprint": "6c1f0e2a9b3d4c57",
 "source": {"path": "...", "center_frequency_hz": 852771968,
            "sample_rate_hz": 6000000, "start_sample": 0, "end_sample": null,
            "file_bytes": 1452038800, "modified_ns": 1766001234000000000},
 "if_samples": 1452038}
```

`format` and `sample_rate_hz` must be `cf32` and 24000; other fields
may be added and are ignored. `decimator_fingerprint` is a hash of the
decimator as built from the recording's rate: every stage's factor and
the bits of its taps, and `DECIMATOR_REVISION` (`debug/probe/clip.rs`),
which is bumped when the channelizer or the filtering code changes in a
way the taps do not show (2: cut by the channelizer, #194). So a clip cut by another decimator, whether from other
`decimation.*` keys or from changed code, is stale. Probing a clip with
other `decimation.*` keys warns, because the decimator does not run on a
clip. A clip runs
straight into the demodulator, so it decodes exactly as the channel did
inside the wideband decode, in a fraction of the time. TP1 writes a clip.

### Cutting clips

`p25 debug filter` cuts clips: every channel asked for is cut to the IF
by the channelizer as `p25 trunk` cuts it, all of them from one
channelizer in one pass over the recording, and written raw (no
normalisation). As in `p25 trunk`, the recording's last partial block (up
to 5 ms) is never filtered, so a clip to the end of a recording ends up
to a block short of it.

```text
p25 debug filter --input <recording> --frequency 851625000,853450000 \
    --clip-dir <clip dir> \
    [--center-freq HZ] [-s RATE] [--format cf32|u8] \
    [--start S] [--seconds S] [--set decimation.KEY=VALUE]... [--force]

p25 debug filter --clip-set tools/bench/srrcs_clips.json [--force]
```

An SDRconnect WAV (RIFF or RF64) gives its own rate and, by its name, its
centre; CF32 and U8 need `-s` and `--center-freq`. With `--clip-dir`, a
clip is named `<recording stem>_<frequency>.cf32`. The sidecar records
the source path, size and modification time, the centre, the channel,
the recording's rate,
the range cut (`start_sample`, `end_sample` in recording samples), the
decimator's fingerprint and `if_samples`.

**The cache rule.** A clip whose sidecar matches all of these, and whose
data file holds `if_samples` samples, is fresh and is kept (`clip fresh:`
on stderr). Anything else (another decimator, another range, a recording
of another size or modification time, a clip cut short) is cut again. A
clip is written to `x.cf32.part` and renamed when complete; its sidecar
is written last. `--force` cuts again regardless. Keep clips on disk
(`samples/if_clips/`, git-ignored, is the SRRCS set's), never in a
RAM-disk scratchpad: a 61 s channel is 11.7 MB, a 234 s one 45 MB.

Cutting the whole SRRCS clip set (11 clips from RUSH1M, OLD and the CC
sample, 6.4 GB of recordings) takes 6 s of wall time from the page cache
(one channelizer per recording; 30 s with the DDC's thread per clip). `filter -o FILE
--output-rate HZ --offset HZ` still writes one channel at any rate,
normalised to 0.5 RMS unless `--no-normalize`; it is not a clip.

**Clips match full decodes.** With the production parameters, the probe
on a control-channel clip prints exactly the TSBK lines of the full
decode: the CC sample's clip is byte-identical to `p25 cc` (1,220 lines),
and the RUSH1M (2,415) and OLD (9,903) control channel clips give the
same lines, in order, as `p25 trunk`.

## Clip sets

A clip set names recordings and the clips to cut from them, and tags each
clip `tune` or `holdout`. `tools/bench/srrcs_clips.json` is the set for
the SRRCS gold recordings:

| Recording | Tune | Holdout |
|-----------|------|---------|
| RUSH1M (6 MS/s, 61 s) | CC 853.45; weak 851.625, 851.825, 852.7375; good 852.575 | weak 853.1625; good 853.6125 |
| OLD (2.4 MS/s, 234 s) | CC 852.35; weak 851.85 | weak 853.1625 |
| CC sample (2.4 MS/s, 29 s) | | CC 852.35 |

```json
{
  "clip_dir": "../../samples/if_clips",
  "recordings": {
    "old": {"path": "../../samples/iq/srrcs_wideband_852350000_2400k_cf32.iq", "format": "cf32",
            "sample_rate_hz": 2400000, "center_frequency_hz": 852350000}
  },
  "clips": [
    {"name": "old_851850000", "recording": "old", "frequency_hz": 851850000,
     "role": "voice", "tag": "tune", "start_seconds": 0, "seconds": 60, "note": "weak"}
  ]
}
```

- `clip_dir` and recording paths may be relative to the set file. The
  SRRCS set's are: the recordings in `samples/iq/`, the clips in
  `samples/if_clips/`. A checkout without the samples (a worktree) copies
  the set and points the paths at a checkout that has them.
- A recording has `path`, and `format` (`cf32` or `u8`; a WAV is
  recognised by its header), `sample_rate_hz` and `center_frequency_hz`
  where the file does not give them.
- A clip has a unique `name` (its file name, letters, digits, `_`, `-`,
  `.`), its `recording`, `frequency_hz`, `role` (`control` or `voice`)
  and `tag` (`tune` or `holdout`); `start_seconds` and `seconds` cut a
  range (the whole recording by default); `note` is free text.
- Unknown fields are refused, so a typo is an error, not a silent default.

The SRRCS clips are whole recordings so that a clip's figures can be put
next to the same channel in a full decode.

**The holdout rule.** Every recording has at least one holdout clip, and
a sweep only tunes on `tune` clips. A holdout clip is never looked at to
choose a point; it only vetoes points that make it worse. Do not move a
clip from holdout to tune because a sweep's result disappoints. If the
holdout clips stop telling you anything new, add new ones from a new
recording.

## Sweeps

`p25 debug sweep --plan PLAN [--jobs N]` decodes every clip of the plan
at every parameter point, judges the points, and picks the best one that
no holdout clip vetoes. Missing or stale clips are cut first (the plan's
base decimator is the one checked). Each (point, clip) pair is one decode
on a thread pool of `--jobs` threads (half the cores by default); the
results do not depend on the number of threads. A clip decodes as the
probe decodes it with the clip's role: that role's production
parameters, strict NID, the control or voice sync timeout
(`framing.cc_sync_timeout_samples`,
`framing.voice_sync_timeout_samples`), no decimator. This is the bench's
sweep runner; there is no need for a script that runs probes in
parallel.

### Writing a plan

```json
{
  "clip_set": "srrcs_clips.json",
  "clips": ["rush1m_cc_853450000", "rush1m_851625000", "rush1m_852737500",
            "rush1m_853162500"],
  "modulation": "cqpsk",
  "base": {"costas": {"alpha": 0.008}},
  "grid": {"agc.alpha": [0.001, 0.002, 0.005, 0.05]},
  "objective": {
    "terms": [
      {"metric": "impaired_pct", "role": "voice", "weight": 1},
      {"metric": "tsbks", "role": "control", "weight": 0.01}
    ],
    "tie_break": {"metric": "phase_error_rms_deg", "role": "any"}
  },
  "guards": [{"metric": "impaired_pct", "role": "voice", "tolerance": 0.5}]
}
```

- `clip_set` is relative to the plan. `clips` picks clips by name (all
  of the set if absent). `modulation` is `cqpsk` (default) or `c4fm`.
- `base` is a parameter object (flat or nested, as a `--params` file)
  applied to the production parameters of each clip's role; every point
  starts from it. It may set `decimation.*` keys: the clips are then cut
  again with that decimator.
- `grid` gives values per key and the points are every combination (the
  first key in alphabetical order varies slowest); or `points` lists
  key-value objects. Not both. Keys and values go through the registry,
  so an unknown key gets `did you mean ...?` and a value out of range gets
  the range. `decimation.*` keys cannot be swept: clips are cut after the
  decimator. Tune those on full decodes.
- Point 0 is always the base. A grid point equal to the base, or to an
  earlier point, on every role the plan's clips have, is dropped, so the
  base's own value in a grid is not decoded twice.
- A point's keys apply to both roles, so the voice and control clips
  differ only in keys no point sets. A swept key whose production value
  differs by role (`agc.alpha`, `gardner.gain_mu`) differs only at the
  base, which the label and table show as `0.005(voice:0.001)`; a grid
  point at either production value is then a new point for the other
  role. A plan whose clips all have one role uses that role's production
  parameters for both, so nothing is split or labelled by the other. To
  tune one role's value, sweep clips of that role (`clips`, or terms and
  guards on that `role`) and move that role's constant.

**Metrics** (each knows which way is better): `impaired_pct` (lower),
`voice_frames` (higher), `tsbks` (higher), `ldus_missed` (lower),
`phase_error_rms_deg` (lower), `snr_est_db` (higher), `evm_pct` (lower).
Over several clips a metric is pooled from the sums, as `score.py`
pools classes: impaired is all impaired frames over all frames expected,
counts are summed, phase error and EVM are symbol-weighted RMS.

**The objective** is minimised over the **tune** clips only: the sum of
each term's weight times its pooled value, signed so that smaller is
better (a `tsbks` term counts negatively). `role` (`voice`, `control`,
`any`) picks the clips a term pools. The weights turn unlike units into
one number; with the weights above, 100 TSBKs on the control channel are
worth one point of voice impairment. The `tie_break` decides between
points with equal objectives.

**Guards** apply to the **holdout** clips only. For each guard and each
holdout clip of its role, the point's value may be worse than the base's
by at most `tolerance`, in the metric's unit (percentage points for
`impaired_pct`, TSBKs for `tsbks`). A point that breaks a guard on any
holdout clip is rejected, whatever its objective. A holdout clip that
had a value at the base and has none at the point (nothing decoded) also
rejects it.

A plan is refused unless it has at least one term and one guard, every
term has a tune clip to measure and every guard a holdout clip to check,
weights are above 0 and tolerances at least 0. Unknown fields are
refused.

### Reading the results

Standard output gets JSON lines: one `sweep_result` per (point, clip)
with `tsbks`, `voice_frames`, `calls` and the clip's `quality` figures as
`--quality` prints them; then one `sweep_point` per point with its
`label`, `changed` (keys of the control clips' parameters that differ
from the defaults; in a plan of voice clips only, those parameters are
the voice set, so even the base lists `agc.alpha=0.001` and
`gardner.gain_mu=0.003`), `objective`, each
term's value, `tie_break`, `rejected`, `violations` and `rank` (1 is the
best accepted point; `null` if rejected). Standard error gets the table.

The #172 acceptance sweep, `tools/bench/agc_alpha_plan.json` (four AGC
alphas: main's 0.005, the audit's 0.002 and 0.05, and 0.001; three
RUSH1M tune clips and one holdout), 16 decodes on 16 threads in 0.2 s
of wall time (2.1 s of CPU):

```text
point  rank  agc.alpha  objective  impaired_pct(voice)  tsbks(control)  tie:phase_error_rms_deg  holdout
0      3     0.005      -14.683    9.47                 2415.00         10.60                    ok
1      2     0.001      -16.020    8.04                 2406.00         10.72                    ok
2      1     0.002      -16.219    7.90                 2412.00         10.61                    ok
3      4     0.05       -13.139    10.65                2379.00         10.75                    ok

per clip: voice impaired_pct / phase error deg, control TSBKs / phase error deg
point  rush1m_cc_853450000[tune]  rush1m_851625000[tune]  rush1m_852737500[tune]  rush1m_853162500[holdout]
0      2415 / 4.3                 9.34 / 12.5             9.50 / 14.0             4.27 / 12.4
1      2406 / 4.4                 6.56 / 13.0             8.44 / 14.0             4.27 / 14.0
2      2412 / 4.4                 6.89 / 12.5             8.17 / 13.9             4.27 / 12.8
3      2379 / 4.4                 11.64 / 12.7            10.38 / 14.1            4.27 / 12.1
```

This agrees with the receiver audit's direction (0.002 better than
0.005, 0.05 worse on every clip), on the current receiver rather than
the audit's prototype. It is one minute of one recording: a candidate for
full decodes, not yet a default.

Since #201 the same plan has five points: the base decodes its voice
clips at the voice channels' 0.001 and its control clip at 0.005, and
the grid's 0.005 is a new point for the voice clips. On the scoped
retune's receiver (all four clips start from production for their role,
so the voice clips also track at `gardner.gain_mu` 0.003):

```text
point  rank  agc.alpha           objective  impaired_pct(voice)  tsbks(control)  tie:phase_error_rms_deg  holdout
0      1     0.005(voice:0.001)  -21.813    2.37                 2418.00         8.29                     ok
1      2     0.001               -21.813    2.37                 2418.00         8.29                     ok
2      3     0.002               -21.709    2.47                 2418.00         8.30                     ok
3      4     0.005               -21.604    2.58                 2418.00         8.32                     ok
4      5     0.05                -21.569    2.61                 2418.00         8.35                     ok
```

**Clips against full decodes.** At the base point a clip's figures match
the same channel in the full decode, with differences that come from
where the clip starts and how it acquires, not from the receiver:

| Clip | Voice frames (full / clip) | Impaired % | LDUs missed | Phase error ° |
|------|---------------------------|------------|-------------|---------------|
| RUSH1M 851.625 | 592 / 592 | 9.34 / 9.34 | 2 / 2 | 12.6 / 12.4 |
| RUSH1M 851.825 | 315 / 297 | 3.81 / 4.04 | 0 / 0 | 11.4 / 11.7 |
| RUSH1M 852.7375 | 2,119 / 2,218 | 9.47 / 9.50 | 5 / 5 | 13.9 / 14.0 |
| RUSH1M 853.1625 | 288 / 333 | 4.38 / 4.39 | 1 / 1 | 12.2 / 12.2 |
| RUSH1M 852.575 | 1,795 / 1,876 | 0.00 / 0.00 | 0 / 0 | 5.7 / 5.8 |
| RUSH1M 853.6125 | 2,790 / 2,835 | 0.36 / 0.35 | 0 / 0 | 8.9 / 8.8 |
| OLD 851.85 | 1,350 / 1,341 | 12.48 / 12.56 | 4 / 4 | 15.5 / 15.4 |
| OLD 853.1625 | 405 / 405 | 3.21 / 3.21 | 0 / 0 | 11.7 / 11.7 |

Control channel clips give exactly the full decode's TSBKs (2,415, 9,903
and 1,220). The voice differences:

- **Clip boundaries: more frames on the clip.** The clip runs from the
  first sample of the recording. `p25 trunk` starts a voice pipeline only
  on a grant, so a transmission already on the air when the recording
  began is decoded on the clip and not in the full decode. On 852.7375
  the clip decodes 98 frames in the first two seconds, where the full
  decode has none until the first grant about 3 s in; the same accounts
  for 853.1625, 852.575 and 853.6125.
- **Acquisition: fewer frames on the clip.** The clip's pipeline starts
  cold (no LO-error seed: the Costas loop pulls in the carrier alone,
  and omega starts at its nominal centre). A voice pipeline
  in `p25 trunk` starts on frequency, tuned by the control channel's LO
  error (#162). So on 851.825 and OLD 851.85 the clip misses an LDU or
  two at call starts.
  (The table above was measured with the control channel's 1 s sync
  timeout on voice clips; voice clips now use production's 0.5 s.)
- **Calls** count voice transmissions on the clip, and calls of the call
  tracker in the full decode, so they can differ by one.

So use clips to compare parameter points with each other, and full
decodes to measure the decoder.

**A former scoring hazard on OLD's control channel.** OLD's control
channel sits about +520 to +600 Hz off (the receiver drifted 0.1 ppm
over the recording; 41 to 45° per symbol, close to the π/4 ambiguity).
Before the AFC (#162) the Costas loop sometimes locked at start-up to
the wrong side (about -554 Hz); sync-timeout resets in seconds 1 to 3
followed, and OLD's TSBK count moved (9,903 against 9,825, 9,780, 9,702
or 9,621) for reasons that had nothing to do with the point being
scored. Now a rotated frame sync steps a loop that locked a quadrant
off, a start that still finds no sync runs the AFC's coarse acquisition
before it retries, and `tests/cold_start_wideband.rs` checks 640 cold
starts. (Coarse acquisition at every start was tried and dropped: its
estimate on OLD's control channel came out about 390 Hz against a true
600 Hz, and holding the Costas loop for its 75 ms lost the first TSDU,
three TSBKs.) A rotated sync in a pipeline's first 72 symbols
(`ROTATED_SYNC_SETTLE_SYMBOLS`, while the filter and the timing loop
settle) is ignored: on RUSH one such match, 27 symbols after a voice
pipeline spawned, stepped its loop by π and lost a clean call's HDU and
first LDU. If a TSBK difference on OLD still looks like start-up, check
for sync-timeout resets in the first seconds (TP9's
`sync_timeout_reset` events, or the `framing` stats of second 0 to 3).

**The AFC keys (#162, #108).** `afc.coarse_block_samples` and
`afc.coarse_blocks` set the coarse acquisition that runs after a cold
start found no sync within its timeout (0 blocks: none, the Costas loop
pulls in alone, ±600 Hz; a fresh pipeline never acquires first).
`afc.tracking_gain` is the share of the Costas phase moved into the
rotator per symbol inside a data unit (0: the rotator stays where
acquisition or the seed put it). `afc.costas_hold_symbols` is how long a
confirmed loop may sit outside a data unit before it is held. A sweep
over the 16 SRRCS clips (RUSH1M, OLD, CC and RUSH weak channels) at
tracking gains 0, 1/9600, 1/4800, 1/2400 and 1/1200 gave pooled voice
impairment 3.81% at 0 and 3.99 to 4.01% for the others: gain 0 wins on
the RUSH clips (852.7375 4.36 against 5.16%) and loses on RUSH1M and
OLD (OLD 851.85 10.88 against 8.37%). Clips start cold, unlike trunk
voice pipelines, so the default stays 1/2400 until full decodes show a
difference. The joint retune of the integrated receiver round (AFC,
normalised Gardner and the clock seed together) swept the same 16 clips
again: `afc.coarse_blocks`, `afc.costas_hold_symbols` and
`costas.max_phase` made no difference, tracking gain 0 lost on the
holdouts, `agc.alpha` and `gardner.gain_omega` were flat, and
`gardner.gain_mu` from 0.005 to 0.014 scored 2.11 to 2.31% pooled with
no consistent winner per clip (0.018 was worse), so the defaults stayed
(`agc.alpha` 0.005, `gardner.gain_mu` 0.012, `gardner.gain_omega` 2e-6,
`costas.alpha` 0.008). The fade retune (#201) later moved the first two
on voice channels only.

## Workflow: from a sweep to a default

1. **Clips.** `p25 debug filter --clip-set tools/bench/srrcs_clips.json`
   (or let the sweep cut them). Add clips to the set when a new
   recording shows a new problem; give each recording a holdout.
2. **Sweep.** Write a plan around the question (one stage's keys, a
   coarse grid first, then a finer one around the best point) and run
   `p25 debug sweep --plan PLAN > results.jsonl`. Iterate in seconds.
3. **Pick a point.** Take the best accepted point. Prefer a point whose
   neighbours in the grid are also good to a lone best; a narrow optimum
   on one minute of audio is usually noise. Look at the per-clip table:
   a point that wins on one clip and loses on the others is not a
   default.
4. **Change the compiled-in default.** Change the stage's constant (the
   registry's default follows it), regenerate the table above with
   `p25 debug params --format markdown`, and say in the commit which
   sweep chose the value.
5. **Confirm with full decodes through the cache.** Decode RUSH1M, OLD
   and the CC sample with the new binary and the old one through
   `tools/decode.py`, compare with `tools/score.py A B` (the TSBK check
   must pass; look at the weak, good and control classes), then decode
   RUSH once for acceptance and update the gold digest in
   `rush_hour_gold.rs` with the reason. A new default changes production
   output by design, so the gold changes in the same commit, never
   silently.

Never expose a swept parameter as a user option: the sweep's product is
a constant in the code.

## Investigations: replaying a saved conversation (#236)

With `p25 trunk --web`, the server keeps the last `--investigate-buffer`
seconds (120 by default; 0 turns it off) of every channel's 24 kHz IF,
the voice frames, the control channel's TSBKs and the audio the page
received. A page that sends `{"type":"investigate","call_id":N}` saves
the conversation of that call's talkgroup: every call of the talkgroup
in the window, on any channel, and the control channel over the same
span, gathered forward until the talkgroup has been idle 10 s or 5
minutes have passed. Encrypted calls are never saved.

Saves go to `$XDG_DATA_HOME/trunker/investigations` (else
`~/.local/share/trunker/investigations`; `%LOCALAPPDATA%\trunker\investigations`
on Windows), one directory per save, named from the UTC time of the
press and the talkgroup:

| File | Contents |
|---|---|
| `manifest.json` | talkgroup, calls, channels, time range (wideband sample indices and UTC), binary version, decoder settings, status (`recording`, `complete`, `incomplete`) |
| `heard.wav` | the 8 kHz PCM the page received for the calls, back to back |
| `frames.jsonl` | every voice frame on the saved channels: sample, codewords (`imbe`), per-chunk FEC errors, class; never a frame its voice thread labelled encrypted |
| `cc.jsonl` | the control channel's TSBK lines, as `--json-output` prints them, each with its `sample` |
| `if/<hz>.cs16` | a channel's IF: little-endian i16 I/Q, block floating point |
| `if/<hz>.json` | its sidecar (compact JSON): `sample_rate` 24000, `stride` (wideband samples per IF sample), `start_sample`, the receiver runs (`epochs`: start sample, LO error seed in ppm) and one `[first_sample, samples, exponent, epoch]` per block; a sample is `(i, q) × 2^exponent` |

The buffer holds at most 256 MB of IF, in blocks every channel shares:
a block that ages out of one channel's window is refilled by the next
busy one, and under the cap quiet channels give theirs up first (#282).
The audio the page heard is kept besides, per call, until 10 s past the
window after the call ends (about 16 KB/s per call). The folder is
capped at 2 GB (further saves are refused, none is deleted to make
room; each save in progress holds 64 KB back for its final manifest
and sidecars) and saves older than 14 days (by their manifest's time)
are deleted. At the cap, a request counts the folder again first, so
bundles deleted by hand free room. A bundle name taken already (a
second save of the talkgroup in the same second, as a fast file decode
can make) gets a `-2`, `-3`, ... suffix.

The writer takes data 2 s behind the decoder. Every encrypted call on a
saved channel, of any talkgroup, is cut out of that channel's IF and
frames, from 1 s before its start (it is announced at its first voice
frame, after its header) to its end; a save whose channel carried a
call that was labelled encrypted only after the save took part of it is
dropped and its bundle deleted (logged as a warning).

`p25 debug replay <BUNDLE> [--out DIR]` decodes each saved voice
channel again with the current voice pipeline and vocoder: a fresh
pipeline per receiver run, seeded as the decoder seeded it, with the
CQPSK receive filter the manifest records. Encrypted transmissions stay
silent as in the decoder: their frames and audio are left out
(`encrypted_frames` counts them), and the frames of a transmission whose
encryption never became known are written without audio. It writes,
into `<BUNDLE>/replay` by default:

- `<hz>.wav`: the channel's replayed audio, leveled as the servers level
  a call: a fresh leveler per transmission, reset at each terminator. A
  call the servers ended without a terminator (a timeout or the next
  grant) is leveled on into the next one here, so compare `gain_db`
  with `heard.wav` only for calls that ended with a terminator;
- `frames.jsonl`: per replayed frame, its `sample`, codewords, `class`,
  `pitch_hz` (from the IMBE fundamental, BABA-A Eq 46) and `gain_db`
  (the leveler's gain at the end of the frame's block): the series for
  the low-voice investigation;
- `replay.json`: per channel, frames saved, replayed, matching (same
  sample, codewords and errors), differing, missing and extra; the runs
  the window cut off (`partial_runs`), whose first frames can differ
  because the live pipeline had already settled; and the holes in the
  saved IF inside a run (`gaps`: blocks the live decoder dropped, or
  that left the buffer before the save took them), after which frames
  can differ too.

A saved channel's IF covers each receiver run whole from the
talkgroup's first call in it to its last, other talkgroups' clear calls
in between included, so the replay is not spliced; an encrypted call cut
out leaves a gap.

A run saved whole replays to the live decode's frames: the stored IF is
the voice thread's input, quantized to 16 bits per block. Use replay to
try a receiver or vocoder change on the exact signal a listener
flagged, then compare its `frames.jsonl` with the bundle's.

## Signal feed (#203)

`p25 trunk --signal-debug` (hidden; needs `--serve` or `--web`) offers wire
clients a live view of the receiver: a spectrum of the band, a per-channel
table, one or more inspected channels' loops, constellation and eye, and a
receiver log. It is an admin diagnostic, not a user feature: it is in no
help text, and the vanilla web page does not use it; the React signal
page does ("Signal page" below). Without the flag nothing
is built, and a client that asks gets `refused` / `not_enabled`. With the
flag and no subscriber the feed keeps only its clock and the receiver log;
the spectrum, the per-second records and the probes run only while someone
subscribes, and the records are dropped when the last subscriber leaves. Nothing it does changes the decode: `tests/trunk_synthetic.rs`
checks the output is byte-identical without the feed, with it idle, and
with the voice channel and the control channel inspected.

### Subscribing

```bash
p25 trunk --input rush.wav --serve 127.0.0.1:7355 --signal-debug
tools/signal_client.py 127.0.0.1:7355 --window 5m --inspect 852737500 --count 50
```

`tools/signal_client.py` (standard library) subscribes over TCP and prints
one JSON line per message; spectrum rows are summarised by their peak
(`--rows` prints every level in dBFS/Hz). Any wire client can do the same
with two commands (kind 4):

```jsonc
{"type":"signal_subscribe","window":"5m","inspect_hz":852737500} // inspect_hz optional
{"type":"signal_unsubscribe"}
```

`window` (`30s`, `5m`, `1h`) sets the span of the table and of the
inspected channel's frame counts. The reply is `info` (the `--system`
name, device, sample rate, centre, the spectrum axis), then `log` with
the backlog of the receiver log. A new subscribe on a connection that
already has one changes it in place: the reply is `info` alone, the
backlog already sent. A disconnect unsubscribes. At most 4 connections subscribe (`refused` /
`busy`), so at most 4 channels are inspected. An `inspect_hz` outside the
usable band gets `out_of_band` and the rest of the feed still comes; any
other value is accepted, and one off the channel raster reads
`no_receiver`.

A client that wants the feed alone opens `/wire/signal` on `--web`
instead of `/wire` (#280): the same protocol, but the connection gets the
hello, heartbeats and the signal feed, and never an event or audio, not
even the replay of the calls open when it connects; `subscribe` and
`subscribe_all` are ignored there. So its socket never carries a unit ID.
The choice is the path's because the replay goes out as the connection
registers, before any command could arrive. TCP has no such endpoint:
`--serve` clients, `tools/signal_client.py` included, get every event.

Clients ignore feed messages until `info`, keep only the tables of their
window and the inspect events of their frequency, and may see a backlog
entry again after a reconnect. On TCP the reply is queued together with
the subscription, so `info` comes first; on `/wire`, and when a full queue
drops a reply, feed messages of the old subscription can still arrive
after it.

Messages are kind 6 (`signal_event`, JSON: `info`, `refused`, `table`,
`inspect`, `log`, `shadow`) and kind 7 (`signal_data`, binary: subtype 1, a
big-endian u64 stream time in ms, then one byte per spectrum column).
Clients that do not subscribe never get either. A client whose queue holds
24 frames or more skips feed frames (the next one supersedes them); it is
never dropped for them and keeps its audio.

### What each figure measures

All levels are dBFS with 0 dBFS = `|x|²` of 1.0 at the wideband input,
the `--quality` reference.

- **Spectrum** (5 rows a second): the channelizer's own N-point FFT of
  every 4th block, Hann-windowed in the frequency domain, averaged over
  200 ms as PSD = mean `|X_h|²` / (0.375·N²·Δ), Δ = Fs/N. Columns cover
  the usable band (at most 2048; bins averaged per column). Level byte
  `l` is `min_dbfs_hz + step_db · l` from `info`: −150 to −22.5 dBFS/Hz in
  0.5 dB steps, so a CW interferer clips only above about −9 dBFS in a
  2250 Hz column (6 MS/s).
- **Table** (once a second, per window in use), one row per channel: the
  followed control channel, its alternates, voice channels running or
  heard in the window. Window figures are ratios of per-second sums. A
  second's spectrum, symbols and lock state cover the same stream second;
  voice events count in the second the decoder dispatched them, up to a
  batch (about 200 ms) after their RF.
  - *power dBFS*: Σ PSD·Δ within ±6 kHz of the carrier (signal plus
    noise), from the one-second PSD at bin resolution.
  - *SNR dB*: Es/N0 from the spectrum. N0 is the 20th percentile of the
    reference bins 6.25 to 100 kHz either side (other channels, ±2 kHz
    around the centre and out-of-band bins excluded), over its bias for
    the number of spectra averaged; C = P − N0·band; SNR = ΣC/(ΣN0·4800
    Hz). `null` under 64 reference bins, and unless a carrier is detected
    (ΣC at least ΣN0·band, in-band C/N ≥ 0 dB, about Es/N0 ≥ 4 dB): on an
    empty channel C is only the estimators' noise. N0 can read a few
    tenths of a dB low on a floor that is not white, which raises every
    SNR as much. A 12.5 kHz noise bandwidth would read 4.2 dB lower.
  - *MER dB*, phase error, EVM: the `--quality` symbol figures
    (`SymbolQuality`), from the voice events and, for the control channel,
    the pipeline's running sums read without taking them; `null` under
    1,000 symbols. CQPSK MER is the Es/N0-equivalent of the phase error:
    the demodulator's own floor removed, the noise bandwidth accounted for,
    at most 40 dB. So it reads above −20·log10(EVM): 27.0 dB beside an EVM
    of 5.2% (−25.7 dB) on the RUSH1M control channel. On a clean CQPSK
    channel MER ≈ SNR; MER well below SNR is distortion the spectrum
    cannot see (simulcast delay spread, multipath, co-channel). C4FM MER
    is plain −EVM in dB of the discriminator output, not Es/N0-referred,
    so it is not comparable with SNR.
  - Power and SNR count only the seconds a channel was on: the control
    channel while locked, alternates always, voice with at least 45 of 50
    frames expected.
  - *impaired %*, *frames*, *bits corrected/min*: `CallQuality`, as
    `--quality`. *sync losses*: voice transmissions that missed an LDU;
    control channel sync resets and losses. *offset Hz*: the carrier's
    offset from its nominal frequency (the tap's LO correction plus what
    the AFC removes) less the LO correction there now: how far the
    transmitter is off, comparable between rows whenever each receiver
    was tapped. The LO correction is measured on the control channel, so
    that row reads about 0, and GPS-locked simulcast carriers should too.
    The inspect loops keep the raw AFC offset, relative to the receiver's
    tap. *CRC failures*: control channel TSBKs. *NAC*: the control
    channel row only, the NAC of the site the follower locked on, once it
    has.
  - Receiver strip: SDR overflows and ADC overloads (SDRplay only) and
    dropped IQ batches over the window, the LO correction in ppm, the
    investigate buffer, the voice channels running.
- **Inspect** (4 a second per inspected channel), from probe test points
  on the channel's own thread:
  - constellation: every 19th data symbol, the Costas output's phase θ
    (TP7's level) at a radius of the symbol amplitude `√|y·y*₋₁|` (TP6's
    product), normalised by its running mean over about 256 data symbols
    (64 units). The product's own magnitude is the product of two
    amplitudes, amplitude squared: it doubled every fade in dB and drew a
    fading channel as a radial X (#278). The root is linear in amplitude,
    so the spread along the ring is the phase error the decisions see and
    the spread across it the amplitude's (fading, noise); a point past the
    i8 range sits at its edge on its own angle. The ring is 64 by
    construction, so it shows the spread, not the level (the loops'
    symbol level does). On RUSH1M's 852.575 MHz voice channel the radial
    spread fell from 23.8 to 12.4 units rms (5th to 95th percentile 28–105
    to 43–84, 1.04% to 0.02% at the edge), the angular spread unchanged
    (95th percentile 6.5° off the diagonal). C4FM: the calibrated soft
    level × 21, outer symbols at ±3.
  - eye: every 49th data symbol, 11 samples of the lag-5 differential
    phase of the receive filter output (TP3) minus the Costas phase,
    centred on the Gardner's on-time sample, 31 units per level; C4FM: the
    integrate-and-dump output (TP10) minus the slicer midpoint, around the
    timing lock's decision instant. The C4FM eye is in raw levels (600 Hz
    of deviation per level), not calibrated like its points, so a low
    deviation shows as a smaller eye.
  - loops: AGC gain (TP2), AFC offset and Costas residual (TP6; the carrier
    is their sum), timing detector rms in % of a symbol at the detector's
    slope and the share clipped (TP4), symbol level against the nominal
    (TP6); C4FM offset and outer deviation from the sync thresholds (TP8).
    The timing detector rms is mostly the detector's own pattern noise at
    correct timing, not timing jitter.
  - voice frames (once a second): the last 144 frames' classes, fill and
    source erasures relabelled when proven, lost frames inserted,
    encrypted frames as `encrypted` alone; with the window's counts.
- **Log**: typed state transitions (`cc_acquired`, `cc_lost`,
  `cc_sync_reset`, `voice_sync_lost`, `lo_correction`, `encrypted_call`,
  `voice_cap`, ...), at most one per kind and channel per 10 s, the rest
  counted into the next. Recorded whenever the flag is on.

The spectrum rows and the tables depend only on the stream: two runs of a
file give the same (`tests/trunk_synthetic.rs`). Inspect events read the
voice threads at their own pace, and log entries carry wall-clock times,
so those differ between runs. The decoder's output never does.

Cost: the spectrum is most of it, about 5 ms of decode-thread CPU per
stream second at 6 MS/s (+3.3% on RUSH1M with one subscriber, +4.3% with
two inspecting). The 1 h window re-sums its seconds once a second, about
1 ms for 20 channels; its records take about 250 bytes per channel and
second, so 18 MB for 20 channels over the hour, held only while someone
subscribes.

The feed carries no unit IDs, no location and nothing from a call's
content. A voice row and an `encrypted_call` log entry carry the
talkgroup; an encrypted call is labelled with its algorithm ID and
nothing more.

### Signal page

The React client (`clients/apps/scanner-web`) renders the feed and the
shadow receiver: receiver strip, band spectrum and waterfall, channel
table, the inspected channel's constellation, eye and loop trends, its
voice frames, the receiver log and the tuning panel. `p25` serves the
client at `/app/` on `--web` when built with the `web-ui` feature (off by
default; build the client first, see its README); the scanner is its
landing screen and the signal page is `/app/#/signal`, the header's
Signal link:

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients --filter @trunker/scanner-web build
cargo build --release -p p25 --features web-ui
p25 trunk --input rush.wav --web 127.0.0.1:8080 --signal-debug
# open http://127.0.0.1:8080/app/#/signal
```

The page opens `/wire/signal`, so its socket carries no events, no
audio and no unit IDs: on a paced RUSH1M run it got 1 hello, 297
`signal_event` and 297 `signal_data` frames, where a `/wire` socket beside
it got 191 events (96 carrying a source) and 16,037 audio packets. The
header shows the `--system` name from `info` and the control channel, its
NAC and its TSBK rate from the table. Without `--signal-debug` the page
says the feed is not enabled. What the page adds to the engine's figures,
all client side:

- The waterfall keeps its own history (the engine sends none): 200 rows
  per window, each the linear-power mean of the rows in its slice (150 ms
  at 30 s, 1.5 s at 5 min, 18 s at 1 h), coloured from the noise floor (a
  running 20th percentile of the columns) up 35 dB. A slice no row fell
  in holds the row before; only a step of more than two row intervals
  (400 ms) is drawn as a gap. Its history and the loop trends start when
  the page subscribes (the trends span from their first readout, at
  least 10 s); `coverage_s` in the strip says how much of the window the
  engine measured.
- The dashed amber line is the inspected channel's IQ image, 2c − d on
  the nominal axis (signal feed §7), marked busy when a channel there has
  a receiver or a detected carrier. The true alias is past the band edge
  and never drawn.
- The tuning panel shows the knobs of the inspected receiver's profile,
  grouped by loop (the key's prefix); sliders follow each knob's scale and
  send one `signal_tune` on release, or 0.4 s after the last arrow key. A
  value sent shows until the reply, and is never sent twice while in
  flight (each tune restarts the shadow and twin). Refusals are explained
  in words.
  Twin and shadow totals sit side by side, with the live receiver's loops
  beside the shadow's (no twin loops are sent).

## Shadow receiver (#203)

With `--signal-debug`, the client inspecting a channel can tune a
**shadow receiver** on it: a copy of the channel's receiver built with a
few receiver parameters changed, run beside it on the same samples. Next
to it runs a **twin**: the same receiver with no change. The feed compares
the shadow against the twin. Nothing the two do reaches the decode: their
events are counted and dropped, their link control (unit IDs) never leaves
them, and encrypted frames are only classed `encrypted`. Changes last for
the session, are logged, and are never saved; a value becomes a default
only through a measured round on the gold recordings, like any other.
Design: `docs/plans/2026-12-20-shadow-receiver.md`.

```bash
p25 trunk --input rush1m.wav --serve 127.0.0.1:7355 --signal-debug
tools/signal_client.py 127.0.0.1:7355 --inspect 853450000 \
    --tune gardner.gain_mu=0.02 --tune 20000@costas.alpha=0.02 --reset 40000
```

`--tune [MS@]KEY=VALUE` sends a tune once the stream reaches MS
milliseconds (at once without `MS@`); `--reset MS` ends the session.
On the wire (kind 4):

```jsonc
{"type":"signal_tune","param":"gardner.gain_mu","value":0.02}
{"type":"signal_tune_reset"}
```

The reply is `shadow` (`frequency_hz`, `overrides`, `active`) or
`refused`: `not_enabled` (no flag), `no_inspection` (not subscribed, or
not inspecting a channel), `unknown_param`, `out_of_range`, `shadow_busy`
(another client owns the session). One session runs at a time, owned by
the client that opened it; others inspecting the channel see its
readouts. It ends on reset, when its owner inspects another channel,
unsubscribes or disconnects; a window change keeps it. Every tune starts
the shadow and the twin again (a new epoch).

### The knobs

`info.knobs` lists them per profile (`control`, `voice`) with the live
value, range, scale (`linear`, `log`) and whether they act only while the
receiver acquires (`acquisition`). Values are absolute, applied over
whichever receiver runs on the channel.

| knob | range | notes |
|---|---|---|
| `agc.alpha` | 1e-4 to 0.02, log | |
| `rx_filter.rrc` | 0 or 1 | 1 is the old RRC; the edges below then refused |
| `rx_filter.passband_edge_hz` | 2,500 to 5,500 | the edges must stay 500 Hz or more apart (see below) |
| `rx_filter.stopband_edge_hz` | 4,500 to 7,000 | |
| `rx_filter.taps` | 21 to 101, odd | 21 taps cannot make the 4 to 6 kHz taper |
| `gardner.gain_mu` | 0.0015 to 0.05, log | |
| `gardner.gain_omega` | 0 to 1e-5 | refused if the loop's damping falls below 0.3 |
| `gardner.acquisition_gain_mu` | 0.01 to 0.3, log | acquisition only |
| `costas.alpha` | 0.001 to 0.05, log | |
| `costas.normalize_detector` | 0 or 1 | also scales the loop gain, by about 0.64 |
| `costas.error_clip` | 0.25 to 4 | |
| `afc.tracking_gain` | 0 to 0.004 | |
| `afc.costas_hold_symbols` | 0 to 4,800 | offered for CQPSK voice; on a control channel, 1 to 23 hold the loop through part of each 24-symbol frame sync, and any value acts after a sync loss |
| `c4fm.initial_outer_deviation_hz` | 1,200 to 2,400 | C4FM only; acquisition only |

The other CQPSK knobs are the CQPSK receiver's only; a C4FM decode offers
the last alone. A tune is refused unless the result passes the registry's
checks and the two above (filter edges, Gardner damping
ζ = μ·S/(2·√(ω·S)), S the detector slope 0.68) for both profiles.

- The 500 Hz between the filter edges is a sanity floor on the designed
  taper, not the realised transition: the Blackman window that truncates
  the design limits that to about 5.5 × 24 kHz / taps (2.6 kHz at 51
  taps, 1.3 kHz at 101). Edges closer than that mostly move the filter's
  centre, (passband + stopband) / 2, not its sharpness.
- The damping floor uses the detector slope through the default filter;
  with a filter knob set too, ζ is approximate.

### What the shadow reports

The inspected channel's `inspect` carries `sync` (the live receiver's
lock: `locked` while it decided a data symbol in the last 100 ms, and the
losses) and, during a session, `shadow`:

- `state`: `acquiring` (built, no accepted NID yet), `receiving`, or
  `no_receiver` (no live receiver on the channel: the session waits and
  the chains start with the next one).
- `overrides`, `epoch_ms` (stream time the chains started), the shadow's
  own `readouts`, `constellation`, `eye` and `sync`.
- `compare`: `span_s` since the epoch and, for the twin (`reference`)
  and the shadow, totals since then: `acquired_ms` (to the first NID that
  passed its integrity check), `symbols`, `mer_db`, `phase_error_deg`,
  voice `frames` by class, `sync_losses` (voice: missed LDUs; control:
  lock losses), control `tsbks` and `crc_failures`. Clients derive the
  rates.

How to read it:

- Compare the shadow with the twin, not with the live receiver. With no
  effective change the two are identical; a session opened before the
  receiver started (a voice call yet to come, or `--tune` with no `MS@`)
  runs the twin in lockstep with it, so the twin then is the live
  receiver. Started mid-stream, both chains acquire from the same seed
  (the live LO estimate and carrier), so their difference is the knob's.
- The shadow's `mer_db` is `null` while any `rx_filter.*` knob is set:
  the CQPSK MER is calibrated for the default filter. Use
  `phase_error_deg`. The receive filter also changes the Costas loop's
  gain; keep an eye on `symbol_level_db`.
- Acquisition-only knobs show only in `acquired_ms` and the first
  seconds; a later epoch (another tune) acquires again.

The table's control row also counts `tsbks` and `tsbk_per_s` (#274): the
TSBKs the control channel's receiver decoded, before the follower filters
them, and the rate over the seconds it was locked.

Each change is logged at info under the target `trunker::signal`
(`shadow knob changed param=... old=... new=... frequency_hz=...`), as
are the session's start and end, and the connection's tunes under the
server's. Cost: the shadow and the twin are two more receivers on the
inspected channel's thread, so that thread does about three times the
work of the channel while a session runs; nothing runs without one.

## Study logs (#176)

Some messages are logged only to study them, at info under the tracing
target `trunker::study`. `p25`'s default log filter turns them off
(`trunker::study=off`); any `RUST_LOG` replaces that default, so
`RUST_LOG=info` shows them too. `RUST_LOG=info,trunker::study=info`
turns them on, `RUST_LOG=trunker::study=info` shows them alone, and
`RUST_LOG=info,trunker::study=off` hides them. They go to stderr with
the other logs. They carry stream times and short fingerprints, never
message contents or unit IDs.

A study ends when its question is answered (here: does 0x0B track
clear-the-air alerts?). A confirmed signal moves into the decoder
proper; then, or if none is found, `study.rs` and its filter entry are
removed.

- `motorola 0x0B payload changed`: the Motorola ($90) opcode 0x0B
  broadcast normally repeats one fixed payload; in the one capture with a
  clear-the-air alert a second payload appeared about 6 s after the beeps
  stopped. Each change is logged with `stream_seconds` and `fingerprint`,
  the top 24 bits of the new payload's FNV-1a hash in hex (`first` marks
  the first payload heard). Its fields are not decoded.
- `clear_the_air_started` and `clear_the_air_ended`: the alert changes,
  with `talkgroup`, `beeps` and `stream_seconds`, so they line up with the
  0x0B changes in one log.
