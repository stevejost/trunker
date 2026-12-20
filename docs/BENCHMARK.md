# Head-to-head benchmark

This page compares trunker with the open-source P25 decoders OP25, SDRTrunk
and DSD-FME on the same recordings (#160). DSD+ is excluded: it is closed
source. Every decoder runs as its own process from its own CLI and config
files. Its output is turned into one common format, and one script scores
them all. The scoreboards are in [benchmark/](benchmark/). This page gives
the method, the metrics, the limits and how to run it again.

## The benchmark as a gate

A trunker change is scored by re-running trunker alone, which is cheap
through the decode cache, against a frozen set of competitor outputs. The
competitors are not re-run: they replay at real time and are not
deterministic, so re-running them would move trunker's own figures (see
Limits). The frozen set is the `normalized/` directory of a full run. It
stays on the CI lab machines and is not committed, because its grants and
calls carry unit IDs.

A change that loses ground on one of these metrics needs an explanation
before it merges:

- CRC-valid TSBKs, and the superset check (trunker has every TSBK any
  competitor found);
- complete LDUs, per recording and per frequency;
- clean % and impaired % over the LDUs trunker shares with each competitor
  (not over each decoder's own LDUs, which a gain in weak LDUs would lower);
- transmissions captured, and first LDU lost.

CPU is not gated by these numbers: the scoreboards' CPU columns come from
single runs that shared the machine. The CPU comparison is the ABBA table
under [Cost, measured](#cost-measured); a CPU claim for a change needs its
own ABBA measurement (docs/TUNING.md).

## Scoreboard

trunker is main 78dbb46 (2026-12-19, after #240). Each recording's full scoreboard is
`benchmark/<recording>.md`, with the same figures in `.json`. "Shared LDUs"
are the LDUs trunker and that competitor both recovered.

| Recording | Decoder | TSBKs | Only this decoder | LDUs | Clean % | Impaired % | Shared LDUs clean %, trunker / this | Shared LDUs impaired %, trunker / this | Transmissions captured % | Grant to voice, median s | First LDU lost % | CPU s | x real time, one core |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| CC | trunker | 1226 | 3 | - | - | - | - | - | - | - | - | 0.48 | 64.2 |
| CC | op25 | 1221 | 0 | - | - | - | - | - | - | - | - | 8.86 | 3.5 |
| CC | sdrtrunk | 1221 | 0 | - | - | - | - | - | - | - | - | 5.52 | 5.6 |
| CC | dsd-fme | 701 | 0 | - | - | - | - | - | - | - | - | 1 | 30.7 |
| OLD | trunker | 9906 | 0 | 1292 | 94.21 | 1.41 | - | - | 84.51 | 0.617 | 16.9 | 10.85 | 22.8 |
| OLD | op25 | 9900 | 0 | 941 | 94.43 | 1.28 | 94.17 / 93.4 | 1.27 / 1.44 | 66.2 | 0.81 | 84.51 | 322.1 | 0.8 |
| OLD | sdrtrunk | 9878 | 0 | 1519 | 94.7 | 1.21 | 94.43 / 93.85 | 1.35 / 1.36 | 100 | 0.624 | 5.63 | 22.42 | 11 |
| OLD | dsd-fme | 8863 | 0 | 634 | 74.48 | 0.77 | - | - | 29.58 | - | - | 9.34 | 26.5 |
| RUSH | trunker | 12151 | 0 | 6588 | 95.57 | 0.86 | - | - | 100 | 0.636 | 2.05 | 30.04 | 10.1 |
| RUSH | op25 | 12150 | 0 | 6066 | 95.78 | 1 | 95.75 / 95.8 | 0.82 / 1 | 95.89 | 0.815 | 66.78 | 1171.45 | 0.3 |
| RUSH | sdrtrunk | 12148 | 0 | 6588 | 95.28 | 0.76 | 95.58 / 95.3 | 0.86 / 0.74 | 100 | 0.633 | 3.08 | 61.1 | 5 |
| RUSH | dsd-fme | 11302 | 0 | 860 | 68.66 | 1.07 | - | - | 6.85 | - | - | 11.93 | 25.5 |
| RUSH1M | trunker | 2418 | 0 | 1777 | 93.08 | 0.8 | - | - | 100 | 0.624 | 12.5 | 6.56 | 9.2 |
| RUSH1M | op25 | 2412 | 0 | 1622 | 93.23 | 1 | 93.65 / 93.25 | 0.67 / 1 | 93.06 | 0.824 | 68.06 | 318.46 | 0.2 |
| RUSH1M | sdrtrunk | 2413 | 0 | 1776 | 92.59 | 0.68 | 93.1 / 92.62 | 0.8 / 0.67 | 98.61 | 0.626 | 9.72 | 18.41 | 3.3 |
| RUSH1M | dsd-fme | 2393 | 0 | 121 | 39.76 | 2.11 | - | - | 6.94 | - | - | 2.27 | 26.7 |

DSD-FME's timing columns are blank: its times are good to about 0.1 s
only (see Metrics).

What it shows:

- **Control channel.** On all four recordings, trunker has every CRC-valid
  TSBK that any other decoder found. OP25 and SDRTrunk come within 1 to 28
  TSBKs of trunker. DSD-FME misses 1% to 43%; it does worst on the weak CC
  recording. trunker's 3 TSBKs on CC that no other decoder has sit at the
  two ends of the file.
- **Voice.** trunker and SDRTrunk recover nearly the same voice. trunker
  has 3 more complete LDUs on RUSH (6591 against 6588) and on RUSH1M
  (1779 against 1776). No channel differs by more than two LDUs, and every
  difference is in trunker's favour.
  - On the LDUs both decoded, trunker has more clean codewords than
    SDRTrunk on all three trunked recordings. Impaired codewords:
    - RUSH: SDRTrunk 0.76%, trunker 0.78%; the difference is not
      significant (#201).
    - RUSH1M: SDRTrunk 0.68%, trunker 0.73%.
    - OLD: trunker 1.32%, SDRTrunk 1.38%.
  - Against OP25, on the LDUs both decoded, trunker has fewer impaired
    codewords on all three recordings. Clean codewords are level on RUSH
    and higher for trunker on OLD and RUSH1M.
  - Over each decoder's own LDUs, OP25 has the highest clean % on RUSH and
    RUSH1M, and SDRTrunk on OLD. Those figures favour a decoder that drops
    weak LDUs (OP25 loses many first LDUs) or decodes extra clean ones
    (SDRTrunk's band-edge channels on OLD), so the shared-LDU columns are
    the comparison.
  - OP25 loses voice at the start of most transmissions (see Grant to
    voice).
  - DSD-FME follows only a few calls, and its CQPSK voice is poor.
- **Coverage on OLD.** trunker misses 11 of 71 transmissions, all on
  851.2625, 851.325 and 851.3875 MHz. Those channels lie within 250 kHz of
  the recording's band edge, where the RTL-SDR folds in channels from
  beyond the other edge: on this recording a channel 162.5 kHz past the
  edge shows at its mirror 6.6 dB over the noise floor, and one 62.5 kHz
  past 20 dB over. trunker skips channels there rather than risk decoding
  another transmitter's voice (#168). SDRTrunk uses the whole band and
  catches them; the three channels' own mirrors (853.6625, 853.725 and
  853.7875 MHz) are not used by SRRCS.
- **OP25 on OLD.** Two of OP25's voice receivers are sent, early in the
  run, to grants outside the 2.4 MHz recording (853.900 and 853.800 MHz).
  The tune fails, and each receiver and its talkgroup (3769 and 3577) stay
  stuck for the rest of the run: OP25 never follows those talkgroups again,
  although they carry 415 of trunker's 1292 LDUs. They account for 22 of
  OP25's 24 missed transmissions. Without them, OP25 captures 95.9% of
  the other 49 transmissions. OP25's OLD voice and transmission rows
  therefore mostly measure this narrow-capture artefact; a live,
  tunable SDR would not hit it.
- **Grant to voice.** trunker and SDRTrunk get the first LDU equally fast.
  The median from grant to the end of the first LDU is 0.62 to 0.64 s,
  which is the system's own delay plus one LDU.
  - OP25 is about 0.2 s later, and its first LDU is late on 64% to 77% of
    the transmissions it captured. The delays fall on whole LDUs, so they
    are lost LDUs, not clock error. In OP25's log, the receiver often
    tunes on a later repeat of the grant rather than the first one (about
    0.14 s later at the median, 0.6 s at the 90th percentile), and its
    first LDU is logged about 0.28 s after the tune.
  - On RUSH1M, trunker's first LDU is impaired more often than SDRTrunk's:
    9 of 72 transmissions (12.5%) against 6 of the 71 SDRTrunk captured
    (8.5%). On RUSH the two are close (2.1% against 2.7%). The
    voice-channel acquisition work in #116 and #162/#163 targets this.
- **Cost.** Measured ABBA on an idle machine (below), trunker uses the
  least CPU of the three decoders that follow every channel: 0.13 core on
  RUSH1M and 0.05 core on OLD for the whole band, user plus system.
  SDRTrunk uses 2.3 to 2.7 times as much (0.30 and 0.13 core) and OP25 26
  to 38 times as much (5.0 and 1.2 cores). DSD-FME uses about 0.05 core,
  but it follows one channel at a time.

## Cost, measured

The scoreboards' CPU columns come from the frozen runs, which shared the
machine with each other, and trunker's there is user time only. This table
is a separate measurement. Each decoder ran alone on an otherwise idle
32-thread machine, on RUSH1M and OLD, twice, in ABBA order: trunker, OP25,
SDRTrunk, DSD-FME, then the reverse. trunker ran through `tools/decode.py`
with a fresh cache key, so it really decoded; both runs' outputs were
byte-identical to the cached decodes the scoreboards use. The competitors
ran through the same harnesses and configurations as the scoreboard runs.
CPU is user plus system from `/usr/bin/time -v` (trunker: `tools/decode.py`'s
accounting). User and system are the means of the two runs; cores used and
"x real time, one core" use the mean total.

| Recording | Decoder | CPU user s | CPU sys s | CPU s, run 1 / run 2 | Cores used | x real time, one core | Wall s, run 1 / run 2 | Max RSS MB |
|---|---|---|---|---|---|---|---|---|
| RUSH1M | trunker | 6.41 | 1.49 | 8.05 / 7.76 | 0.131 | 7.7 | 6.0 / 5.7 | 23 |
| RUSH1M | op25 | 93.31 | 210.43 | 307.36 / 300.11 | 5.020 | 0.2 | 66.0 / 65.9 | 1610 |
| RUSH1M | sdrtrunk | 16.99 | 0.97 | 17.34 / 18.58 | 0.297 | 3.4 | 60.5 / 60.5 | 596 |
| RUSH1M | dsd-fme | 2.42 | 0.35 | 2.72 / 2.82 | 0.046 | 21.8 | 60.5 / 60.5 | 22 |
| OLD | trunker | 9.77 | 1.87 | 12.55 / 10.73 | 0.047 | 21.3 | 11.1 / 9.3 | 23 |
| OLD | op25 | 101.42 | 202.96 | 304.34 / 304.43 | 1.229 | 0.8 | 253.1 / 253.2 | 218 |
| OLD | sdrtrunk | 26.80 | 4.57 | 30.08 / 32.64 | 0.127 | 7.9 | 249.8 / 249.9 | 275 |
| OLD | dsd-fme | 12.11 | 1.78 | 13.84 / 13.94 | 0.056 | 17.8 | 247.7 / 247.7 | 26 |

- The competitors replay at real time, so their wall time is the
  recording's length. trunker's wall time is its decode time.
- DSD-FME's figures add its `cc` and `trunk` runs, and leave out the
  rtl_tcp emulator's CPU, which stands in for the dongle.
- SDRTrunk's figures include JVM start-up and leave out the harness's
  CF32-to-int16 conversion on OLD.
- OP25's system time is two thirds of its CPU. GNU Radio runs a thread per
  block across its 17 receiver chains. Its RUSH1M memory is the iqsrc
  reader artefact (see Limits).
- RUSH and CC were not re-timed; their CPU columns in the scoreboards are
  the single shared-machine runs.

## Recordings

| Name | File | Format | Length | Centre | Control channel |
|---|---|---|---|---|---|
| RUSH | `SDRconnect_IQ_20261217_101353_852453125HZ.wav` | RF64 WAV, int16 IQ, 6 MS/s (RSPdx-R2) | 303.9 s | 852.453125 MHz | 853.450 |
| RUSH1M | `SDRconnect_IQ_20261217_100226_852771968HZ.wav` | RF64 WAV, int16 IQ, 6 MS/s | 60.5 s | 852.771968 MHz | 853.450 |
| OLD | `srrcs_wideband_852350000_2400k_cf32.iq` | CF32, 2.4 MS/s (RTL-SDR) | 247.7 s | 852.350 MHz | 852.350 |
| CC | `srrcs_cc_852350000_2400k_cf32.iq` | CF32, 2.4 MS/s | 30.7 s | 852.350 MHz | 852.350 |

All four recordings are of SRRCS (Sacramento): P25 Phase 1 with CQPSK
simulcast (LSM), NAC 0x5FC, WACN 0xBEE00, system 0x5F2. The recordings live
in `samples/iq/`, which git ignores. `tools/bench/run_bench.py` holds the
one table of these facts and passes them to every harness.

## How each decoder runs

Clean room: the competitors are GPL, so we run them and compare
behaviour, and never take their code. The harnesses in `tools/bench/` write
the competitors' own config files and command lines, run them as separate
processes, and parse their logs. No harness imports a competitor's code.
Two pieces cannot meet that rule and stay outside this repository: the
SDRTrunk launcher (BenchTap) and the DSD-FME print patch. Both are
described below, so either can be rebuilt.

Each competitor gets its best fair configuration. That is its documented
mode for a CQPSK simulcast system, plus whatever its own settings sweep
showed to be best on RUSH1M. Nobody gets per-recording tuning: there is no
LO correction or ppm for any decoder. trunker itself has no RF settings.

### trunker

`p25 trunk --input <file> [--center-freq <hz>] --frequency <cc> --modulation cqpsk --json-output --quality`.
The CC recording uses `p25 cc --input <file> --center-freq 852350000 --modulation cqpsk --quality`.
Decodes go through the `tools/decode.py` cache. Without `--decode-audio`,
`--output-dir` or `--serve`, trunker does not synthesise audio.

### OP25

boatbod OP25 at commit 87fb375, built with `tools/bench/op25/op25_build.sh`.
The build changes the build system only: it comments out two
`cmake_policy(... OLD)` lines that CMake 4 rejects. No decoder code changes.

The harness runs `multi_rx.py -v 10` with:

- one file device;
- one CQPSK receiver kept on the control channel, through a whitelist that
  holds only a talkgroup that does not exist;
- 16 CQPSK voice receivers that follow grants, driven by tk_p25.
  Receiver 16 was never needed;
- OP25's demodulator defaults: gain_mu 0.025, costas_alpha 0.008, FLL on,
  24 kHz IF. OP25's CQPSK demodulator is a cutoff low-pass filter, the FLL
  with its band-edge filter, Gardner timing recovery and a Costas loop. The
  harness passes OP25's defaults `excess_bw` 0.2 and `filter_type` rc;
  in the CQPSK path `excess_bw` only shapes the FLL's band-edge filter, and
  `filter_type` does not apply (it selects the FM path's symbol filter).

The CC recording uses the control-channel receiver alone, to match
`p25 cc`.

multi_rx cannot set the loop gains, so the sweep used `rx.py`. On RUSH1M it
covered:

- parked on one voice channel: gain_mu 0.0125 to 0.05, costas_alpha 0.001 to 0.02,
  frequency-error tracking (`-X`), and ±500 Hz LO;
- on the control channel alone: ±500 Hz LO;
- 12 or 16 voice receivers.

Every setting landed within noise of the defaults, except gain_mu 0.05,
which was clearly worse. `excess_bw` was not swept. OP25 reads the
SDRconnect WAV directly ("iqsrc") and the CF32 files through gr-osmosdr.
It decodes IMBE to audio, sent over UDP to a port nothing listens on.

### SDRTrunk

SDRTrunk is the v1.1.0 release for Linux x86-64, sha256
e79d184bd6eef53a7cc35b194d88cd4a4d6215d4ea8def63929861bfad74a79b. It runs
headless with its bundled JRE.

The configuration is:

- one P25 Phase 1 channel on the control channel;
- modulation CQPSK ("Simulcast (LSM)");
- data calls ignored (`ignore_data_calls`), so SDRTrunk never follows a
  data channel;
- SDRTrunk's defaults otherwise: the polyphase channelizer and 20 traffic
  channels.

The C4FM demodulator decodes nothing on this simulcast system. The
heterodyne and fast-convolution channelizers matched the polyphase one
within noise. The CC recording runs with no traffic channels, to match
`p25 cc`. These configurations are `CONFIGS` in
`tools/bench/sdrtrunk/bench_sdrtrunk.py`. The JMBE codec is not bundled,
so SDRTrunk synthesises no audio.

SDRTrunk disables every recording tuner at startup, and only its GUI can
enable one. So a small Java launcher, BenchTap, is needed. It:

- starts SDRTrunk and enables the recording tuner;
- starts the channel;
- writes the control channel's TSBKs, the traffic channels' LDUs and the
  voice call events, with the replay's sample positions, to a JSONL file.
  It drops every other message and event, and every free-text field,
  before writing.

BenchTap links against SDRTrunk, so it stays outside this repository.
`tools/bench/sdrtrunk/bench_sdrtrunk.py` writes the tuner configuration
and playlist, runs BenchTap, and normalises its output. SDRTrunk's own
application log is deleted after a successful run. SDRTrunk replays files
at real time.

### DSD-FME

DSD-FME is lwvmobile/dsd-fme branch audio_work at commit d2b36f9a, built
with mbelib (lwvmobile/mbelib ambe_tones 30dc7907). Its build needed two
apt packages: `libpulse-dev` and `liblapack-dev`.

DSD-FME cannot read an IQ file. To test its own front end, the harness
serves each recording as an emulated RTL-SDR over the rtl_tcp protocol.
That emulator is `tools/bench/dsdfme/iq_rtltcp_replay.c`, original code
that speaks only the public rtl_tcp protocol. It:

- honours DSD-FME's retunes and sample-rate requests;
- mixes and resamples the recording to the requested rate;
- applies an AGC like a tuner's: one gain per input block, with a time
  constant of about 25 ms at 6 MS/s and 60 ms at 2.4 MS/s;
- quantises to 8 bits;
- paces the output at real time.

The emulator is transparent: trunker decodes its output as well as the
recording itself. `dsdfme_bench.py capture` records the emulator's U8
stream at the rate and LO DSD-FME asks for (1.008 MS/s, 252 kHz above the
channel). trunker 808a962 decoded those captures through the decode cache:

- CC: 1226 of 1226 TSBKs, control-channel EVM −20.5 dB against −21.0 dB
  from the recording (cache entries 6ec03e74fa229893b37b0fc4 and
  1fe8853f78bb7331545c32eb).
- RUSH1M, LO 853.1 MHz: 2418 of 2418 TSBKs. The three voice channels inside
  the emulated band (852.7375, 853.1625 and 853.2625 MHz) give the same
  voice frames as the recording, 2155, 288 and 279, with 70.1%, 75.3% and
  98.9% clean against 70.3%, 75.0% and 98.9% (cache entry
  d85514301fa8e2e326889960).

So DSD-FME's results reflect DSD-FME's own front end on an 8-bit RTL
stream, not the emulation.

Stock DSD-FME prints standard TSBKs only after interpreting them. The
benchmark build therefore adds a 7-line patch that only prints each TSBK
block, as `BENCHTSBK <block> <crc error> <fec error> <24 hex digits>`. The
patch changes no decode logic: on the CC recording, stock and patched
output are identical line for line. The patch stays outside this
repository.

A one-receiver decoder cannot watch the control channel and follow voice at
the same time, so each recording runs twice (`CONFIGS` in
`tools/bench/dsdfme/dsdfme_bench.py`):

- `cc` runs `-ft -mq`, with a 16 kHz RTL bandwidth, parked on the control
  channel. This run gives the TSBKs.
- `trunk` runs `-f1 -mq -T`, with a 16 kHz bandwidth, following calls as a
  scanner user would. This run gives the voice and calls.

The two runs are merged, with their CPU times added. The sweep covered:

- frame types `-f1`, `-ft` and `-fa`;
- modulation optimisations `-mq`, `-ma` and `-mc`;
- bandwidths of 6 to 24 kHz;
- ±1 ppm;
- volume 1 to 3.

The settings above were the best of these. The trunk hang time (`-t`) was
left at DSD-FME's default and not swept. DSD-FME decodes IMBE through
mbelib with its audio output set to null. On the 2.4 MS/s recordings,
DSD-FME sometimes tunes to channels outside the recording, and the emulator
sends noise for those.

## The common format

Every decoder's output becomes one JSONL file per recording. The format is
documented in `tools/bench/normalized.py`. The record kinds are:

- `run`: version, exact configuration, CPU, wall time, memory, and the
  clock its times come from;
- `tsbk`: one per CRC-valid TSBK;
- `voice`: one per LDU, with the corrected bit errors of each of its nine
  IMBE codewords;
- `call`: one per call.

Only control-channel messages, voice and calls are kept (CLAUDE.md,
competitor outputs). The harnesses filter each competitor's output before
it reaches the disk:

- OP25 and DSD-FME keep only the log lines the normaliser reads. DSD-FME's
  other lines are blanked, keeping only their arrival time.
- SDRTrunk ignores data calls, BenchTap writes only TSBKs, LDUs and voice
  call events, and SDRTrunk's own event logs are off.

**TSBK identity.** trunker prints decoded fields, while the competitors
give the raw octets 0-9. The scorer parses octets the way trunker does
(AABC-E, the same layouts as `p25/tsbk.rs`). It compares messages by MFID,
opcode, last-block flag and the message's own fields. Frequencies are left
out, because they depend on the band plan. Every TSBK a competitor
decoded, on all four recordings, parses to a message type trunker decodes.

**Times.** Each record's time is when the decoder had the message
complete; for an LDU, that is its end.

- SDRTrunk's times come from the replay's sample position, to the
  millisecond. They can run 1 ms backwards across replay buffers, so its
  TSBKs are kept in the order SDRTrunk emitted them.
- OP25's and DSD-FME's times are the wall clock of their real-time replay,
  mapped to the recording. OP25's log stamps are local time; the harness
  records the UTC offset, so the result does not depend on the time zone
  the normaliser runs in. DSD-FME's lines are stamped on arrival, which is
  good to about 0.1 s.
- trunker prints no times, so `tools/bench/trunker_normalize.py` takes them
  from the system's own clock. SYNC_BCST carries the system time to 7.5 ms
  (AABC-E). TSBKs between SYNC_BCSTs are placed by count, and every
  other line by its place in the output.

The scorer then puts every decoder on one clock. Each decoder decodes
SYNC_BCST, so the median of (system time − t) aligns it with SDRTrunk's
sample clock. The "Time vs sdrtrunk" column measures what is left, over
the TSBKs both decoders share: at the 90th percentile it is 29 to 34 ms for
trunker, 28 to 58 ms for OP25 and 58 to 69 ms for DSD-FME.

**trunker's LDUs.** trunker prints one line per IMBE frame, plus each
LDU's link control or encryption sync right after its seventh frame. The
normaliser treats each frequency's frames as one stream, cut only by a
voice header or a gap of 0.1 s, and the markers set the LDU boundaries. It
does not cut at trunker's call boundaries, because trunker can close one
call and open the next inside an LDU. A link control with no frame after
it belongs to the terminator, not to an LDU.

## Metrics

**Cost.** CPU is user plus system seconds from `/usr/bin/time -v`. trunker
gets the same figures from `tools/decode.py`'s resource accounting.

- "Cores used" is CPU over the recording's length.
- "x real time, one core" is the recording's length over CPU.
- "CPU s per channel" divides CPU by the control channel plus each voice
  frequency the decoder produced LDUs on.

Wall time means little for the competitors, because they replay at real
time.

**Control channel.**

- **CRC-valid TSBKs.** Each decoder applies its own CRC check. The DSD-FME
  harness checks the CRC again itself.
- **Superset.** A competitor's TSBK is found in trunker when trunker has a
  message with the same key within 0.5 s of it on the shared clock. Each
  trunker message pairs with at most one competitor message, and the
  pairing is the largest possible. So a repeated broadcast pairs only with
  its own nearby copy, and two messages a few milliseconds apart may swap
  order.
  - "Found in trunker" counts the competitor's TSBKs that pair.
  - "trunker has them all" means every one of them paired.
- **Only this decoder.** These are messages no other decoder found within
  0.5 s. With one decoder there is no comparison, and the column is blank.
- **Examples.** These show the message name, its talkgroup and channel
  fields, and the system's own IDs. Unit IDs and undecoded octets are left
  out.

**Voice.**

- **LDUs** are LDUs with all nine codewords.
- **Partial LDUs** lost their end. trunker reports them; the competitors
  drop them.
- **Codewords.** Each decoder reports the FEC bit errors it corrected per
  IMBE codeword. OP25 counts Golay and Hamming corrections over u0-u6, and
  SDRTrunk/JMBE, DSD-FME/mbelib and trunker count the same total. "Clean"
  means zero corrected errors.
- **Impaired** must mean the same thing for every decoder, but only the
  total error count is common to all of them. So impaired applies the parts
  of the TIA-102.BABA-A repeat and mute rules that need only that total:
  - the error rate εR of Eq 96;
  - the repeat threshold εT ≥ 10 + 40·εR of Eq 98;
  - the mute rule εR > 0.0875.

  Eq 97's condition on u0 alone needs per-vector errors, so it is left
  out, and this marks at least as many codewords as BABA would. Each
  frequency's codewords form one stream in time order, which restarts
  after a gap of 1 s. This is not trunker's `--quality` figure, which also
  uses u0 and counts lost frames.
- **Shared LDUs.** Each decoder's clean % and impaired % cover its own
  LDUs, and those sets differ: a decoder that drops weak LDUs looks
  cleaner. The shared columns compare the LDUs trunker and the competitor
  both recovered: the same frequency, and ends within 90 ms on the shared
  clock (trunker's and SDRTrunk's LDU times agree to ±30 ms from the 5th
  to the 95th percentile). Impaired flags come from each decoder's own
  stream. These are the quality figures to compare.

**Calls.**

- Call counts are not comparable, because each decoder defines a call
  differently:
  - trunker counts one call per voice grant it follows on a channel, from
    its first voice to the terminator or the call timeout. A re-grant of
    the same talkgroup can start a new call;
  - OP25 counts one per transmission. It also counts a patched talkgroup
    and its supergroup separately;
  - SDRTrunk splits a call at a new grant.
- So the scorer compares attribution instead. A competitor call is matched
  to every trunker call on the same frequency that overlaps it, with 0.5 s
  of slack. "Talkgroup agrees" is the share of matched calls whose
  talkgroup is among those trunker reported. "Source agrees" is the same
  for sources, counted where both decoders report one.

**Transmissions.** A transmission starts with a voice grant:
GRP_V_CH_GRANT, or the Motorola patch-group grant.

- The grants come from every decoder's control channel. Copies of the same
  grant (same frequency, talkgroup and source, within 2 s) are merged.
- A grant to a channel that any decoder already heard voice on in the
  0.36 s before it is left out, since it is not a new channel acquisition.
- A decoder **captured** the transmission if it has an LDU on that
  frequency within 2 s after the grant. "Grant to first LDU" is the time
  from the grant to the end of that LDU.
- The first LDU is **late** if it ends at least one LDU (180 ms) after the
  earliest any decoder recovered, less 45 ms for timestamp jitter.
- The first LDU is **impaired** if any of its codewords is impaired.
- **First LDU lost** counts transmissions that were missed, late or
  impaired.
- A decoder whose times are coarser than the 45 ms jitter allowance
  (DSD-FME, about 0.1 s) gets no latency, late, lost or shared-LDU figures,
  and its LDUs do not set the earliest first LDU.

Only transmissions at least one decoder followed to voice are counted, so
TDMA grants and channels outside every recording drop out. The list
therefore depends on the competitors' outputs too, which is why the gate
uses a frozen competitor set.

## Limits

- **Competitors are not deterministic.** OP25 and SDRTrunk replay at real
  time, and their trunking timers run on the wall clock.
  - Repeat runs differ by a few TSBKs (RUSH1M: OP25 2412 every time;
    SDRTrunk 2412, 2414, 2413, 2415 and 2415; OLD: SDRTrunk 9891, 9878,
    9878 and 9878) and by a few LDUs (RUSH1M: OP25 1611 to 1622; OLD:
    OP25 937 to 941).
  - A competitor's run-to-run change also moves trunker's transmission
    figures: re-scoring RUSH1M with another OP25 run turned 72
    transmissions into 71. Hence the frozen set for the gate.
  - DSD-FME repeats exactly under equal load. Its trunk-following results
    shift with machine load: on OLD the frozen run, made with other
    decoders running, has 634 LDUs, and two runs on an idle machine had
    567 each. Its control-channel runs did not change (RUSH1M 2393, OLD
    8863).
  - trunker's repeat decodes of RUSH1M and OLD were byte-identical.
- **The scorer is deterministic.** Its outputs are byte-identical for the
  same inputs.
- **The scoreboards' CPU columns are single runs.** The competitor runs
  there shared the machine with each other. The CPU comparison is the ABBA
  table under [Cost, measured](#cost-measured), which covers RUSH1M and
  OLD only.
- **trunker's system time is missing from the scoreboards.** The trunker
  decodes in the cache were made before `tools/decode.py` recorded system
  CPU and peak memory, so trunker's CPU there is user time only, while the
  competitors' is user plus system. The ABBA table has it: system time is
  16% to 19% of trunker's CPU.
- **Audio synthesis differs.** OP25 and DSD-FME decode IMBE to audio;
  SDRTrunk (without JMBE) and trunker (without `--decode-audio`) do not.
  Their CPU figures include or leave out that work accordingly.
- **OP25's memory for the WAV recordings** (1.6 GB on RUSH1M, 7.2 GB on
  RUSH) comes from its iqsrc file reader, which grows with the bytes read.
  Through gr-osmosdr on CF32 input, the same RUSH1M decode used 230 MB.
- **OP25 on OLD** loses two receivers and two talkgroups to grants outside
  the 2.4 MHz recording (see the scoreboard notes above). A tunable SDR
  would not.
- **DSD-FME's results depend on the emulated 8-bit RTL front end.** The
  emulator is transparent to trunker (see DSD-FME above), but DSD-FME is
  tested only as an RTL-SDR user would run it. Its figures leave out the
  emulator's own CPU, which stands in for the dongle. Its times have a
  resolution of about 0.1 s, so its timing figures are blank.
- **SDRTrunk can lose the first 10 to 30 ms of a file.** The replay starts
  a moment before the channel does.
- **trunker skips channels within 250 kHz of an RTL-SDR capture's band
  edge** (#168), where the dongle folds in what lies beyond the other edge.
  That is why it misses the three band-edge channels on OLD, whose mirrors
  SRRCS happens not to use.
- **"Impaired" is an approximation.** It is the total-error part of the
  BABA rules (see Metrics) and does not replace trunker's own `--quality`
  classes.

## Running it again

Install the competitors outside the repository:

1. **OP25.** Run
   `tools/bench/op25/op25_build.sh <op25 git source> 87fb375 <dest>`.
   It needs GNU Radio 3.10 development packages and gr-osmosdr (the script
   lists them).
2. **SDRTrunk.**
   1. Unzip the v1.1.0 release.
   2. Build a BenchTap launcher against it with JDK 27 or later. It must
      write only the records listed above.
   3. Run SDRTrunk's vector calibration once:
      `tools/bench/sdrtrunk/bench_sdrtrunk.py calibrate --sdrtrunk <release> --base-home <dir>`.
3. **DSD-FME.** Build dsd-fme d2b36f9a and mbelib 30dc7907 with the TSBK
   print patch.

Then run everything that is installed, and the scorer:

```text
python3 tools/bench/run_bench.py --p25 <p25 binary> --p25-version "main <commit>" \
    --cache <decode cache> --work <work dir> --out-dir docs/benchmark \
    --op25-apps <op25>/src/op25/gr-op25_repeater/apps --op25-prefix <op25>/install \
    --sdrtrunk <release dir> --sdrtrunk-glue <BenchTap dir> --sdrtrunk-base-home <calibrated home> \
    --dsdfme <dsd-fme binary>
```

- A competitor whose paths are missing is skipped, with a message.
- The recordings default to `samples/iq/`; `--rush` and the others override
  them. Use absolute paths in a worktree. A requested recording that is
  missing stops the run before anything is written; `--recordings` picks a
  subset.
- Each competitor runs once per recording: its harness's `run`, then its
  `normalize` (and for DSD-FME, `merge`). Competitor outputs are kept in
  `<work>/normalized` and reused, because each run takes as long as the
  recording. `--rerun` runs them again.
- To score a trunker change, point `--work` at a copy of the frozen set and
  leave the competitor paths out.
- Each harness can also run alone, including the sweep configurations; see
  the docstrings in `tools/bench/`.

The scorer needs only the normalised files:

```text
python3 tools/bench/scoreboard.py --in-dir <work>/normalized --out-dir docs/benchmark \
    --seconds rush1m=60.502 --seconds cc=30.676 --seconds old=247.671 --seconds rush=303.858
```

Tests: `python3 -m unittest discover -s tools`.
