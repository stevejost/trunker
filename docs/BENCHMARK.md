# Head-to-head benchmark

This page compares trunker with the open-source P25 decoders OP25, SDRTrunk
and DSD-FME on the same recordings (#160). DSD+ is excluded: it is closed
source. Every decoder runs as its own process from its own CLI and config
files. Its output is turned into one common format, and one script scores
them all. The scoreboards are in [benchmark/](benchmark/). This page gives
the method, the metrics, the limits and how to run it again.

The benchmark is also a gate. A change that loses ground on any metric
needs an explanation before it merges.

## Scoreboard

trunker is main 808a962. Each recording's full scoreboard is
`benchmark/<recording>.md`, with the same figures in `.json`.

| Recording | Decoder | TSBKs | Only this decoder | LDUs | Clean % | Impaired % | Transmissions captured % | Grant to voice, median s | First LDU lost % | CPU s | x real time, one core |
|---|---|---|---|---|---|---|---|---|---|---|---|
| CC | trunker | 1226 | 2 | - | - | - | - | - | - | 0.48 | 64.2 |
| CC | op25 | 1221 | 0 | - | - | - | - | - | - | 8.86 | 3.5 |
| CC | sdrtrunk | 1219 | 0 | - | - | - | - | - | - | 5.63 | 5.4 |
| CC | dsd-fme | 701 | 0 | - | - | - | - | - | - | 1 | 30.7 |
| OLD | trunker | 9906 | 0 | 1292 | 94.21 | 1.41 | 84.51 | 0.617 | 16.9 | 10.85 | 22.8 |
| OLD | op25 | 9900 | 0 | 941 | 94.43 | 1.28 | 66.2 | 0.81 | 84.51 | 322.1 | 0.8 |
| OLD | sdrtrunk | 9891 | 3 | 1523 | 94.56 | 1.28 | 100 | 0.617 | 4.23 | 20.3 | 12.2 |
| OLD | dsd-fme | 8863 | 0 | 634 | 74.48 | 0.77 | 29.58 | 0.568 | 77.46 | 9.34 | 26.5 |
| RUSH | trunker | 12151 | 0 | 6582 | 95.58 | 0.85 | 100 | 0.636 | 2.05 | 30.04 | 10.1 |
| RUSH | op25 | 12150 | 0 | 6066 | 95.78 | 1 | 95.89 | 0.815 | 66.1 | 1171.45 | 0.3 |
| RUSH | sdrtrunk | 12148 | 0 | 6590 | 95.22 | 0.79 | 100 | 0.634 | 3.08 | 55.21 | 5.5 |
| RUSH | dsd-fme | 11302 | 0 | 860 | 68.66 | 1.07 | 6.85 | 0.65 | 95.55 | 11.93 | 25.5 |
| RUSH1M | trunker | 2418 | 0 | 1775 | 93.07 | 0.8 | 100 | 0.624 | 12.5 | 6.56 | 9.2 |
| RUSH1M | op25 | 2412 | 0 | 1622 | 93.23 | 1 | 93.06 | 0.824 | 68.06 | 318.46 | 0.2 |
| RUSH1M | sdrtrunk | 2414 | 0 | 1776 | 92.61 | 0.64 | 98.61 | 0.626 | 8.33 | 15.51 | 3.9 |
| RUSH1M | dsd-fme | 2393 | 0 | 121 | 39.76 | 2.11 | 6.94 | 0.65 | 95.83 | 2.27 | 26.7 |

What it shows:

- **Control channel.** On CC, RUSH1M and RUSH, trunker has every
  CRC-valid TSBK that any other decoder found, in the same order. On OLD,
  SDRTrunk found 3 that trunker lacks: an RFSS_STS_BCST and two
  IDEN_UP_TDMA. OP25 and SDRTrunk come within 1 to 18 TSBKs of trunker.
  DSD-FME misses 1% to 43%; it does worst on the weak CC recording.
- **Voice.** trunker and SDRTrunk recover the same voice to within one LDU
  per channel. On RUSH, SDRTrunk has 8 more complete LDUs, spread one each
  over 8 channels, and trunker has 14 LDUs it decoded only in part. Their
  codeword quality is close: trunker has more clean codewords, SDRTrunk
  fewer impaired ones.
  - OP25 decodes as cleanly but loses voice at the start of each
    transmission.
  - DSD-FME follows only a few calls, and its CQPSK voice is poor.
- **Coverage on OLD.** trunker misses 11 of 71 transmissions, all on
  851.2625, 851.325 and 851.3875 MHz. Those channels sit outside the 80% of
  the 2.4 MHz band that trunker uses. SDRTrunk uses the whole band and
  catches them.
- **Grant to voice.** trunker and SDRTrunk get the first LDU equally fast.
  The median from grant to the end of the first LDU is 0.62 to 0.64 s,
  which is the system's own delay plus one LDU.
  - OP25 is about 0.2 s later, and its first LDU is late on 63% to 77% of
    transmissions. It releases a voice receiver at the end of every
    transmission and re-follows on the next grant update.
  - On RUSH1M, trunker's first LDU is impaired more often than SDRTrunk's
    (12.5% against 7.0% of 72 transmissions). On RUSH the two are level
    (2.1% against 2.7%). The voice-channel acquisition work in #116 and
    #162/#163 targets this.
- **Cost.** trunker uses the least CPU of the three decoders that follow
  every channel: 0.04 to 0.11 core for the whole band. SDRTrunk uses 0.08 to
  0.26 core and OP25 1.3 to 5.3 cores. trunker's figure is user time only
  (see Limits). DSD-FME uses about 0.04 core, but it follows one channel at
  a time.

## Recordings

| Name | File | Format | Length | Centre | Control channel |
|---|---|---|---|---|---|
| RUSH | `SDRconnect_IQ_20261217_101353_852453125HZ.wav` | RF64 WAV, int16 IQ, 6 MS/s (RSPdx-R2) | 303.9 s | 852.453125 MHz | 853.450 |
| RUSH1M | `SDRconnect_IQ_20261217_100226_852771968HZ.wav` | RF64 WAV, int16 IQ, 6 MS/s | 60.5 s | 852.771968 MHz | 853.450 |
| OLD | `srrcs_wideband_852350000_2400k_cf32.iq` | CF32, 2.4 MS/s (RTL-SDR) | 247.7 s | 852.350 MHz | 852.350 |
| CC | `srrcs_cc_852350000_2400k_cf32.iq` | CF32, 2.4 MS/s | 30.7 s | 852.350 MHz | 852.350 |

All four recordings are of SRRCS (Sacramento): P25 Phase 1 with CQPSK
simulcast (LSM), NAC 0x5FC, WACN 0xBEE00, system 0x5F2. The recordings live
in `samples/iq/`, which git ignores.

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
Decodes go through the `tools/decode.py` cache.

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
  `rc` filter with excess_bw 0.2, 24 kHz IF.

The CC recording uses the control-channel receiver alone, to match
`p25 cc`.

multi_rx cannot set the loop gains, so the sweep used `rx.py`. On RUSH1M it
covered:

- parked on one voice channel: gain_mu 0.0125 to 0.05, costas_alpha 0.001 to 0.02,
  frequency-error tracking (`-X`), and ±500 Hz LO;
- on the control channel alone: ±500 Hz LO;
- 12 or 16 voice receivers.

Every setting landed within noise of the defaults, except gain_mu 0.05,
which was clearly worse. OP25 reads the SDRconnect WAV directly ("iqsrc")
and the CF32 files through gr-osmosdr.

### SDRTrunk

SDRTrunk is the v1.1.0 release for Linux x86-64, sha256
e79d184bd6eef53a7cc35b194d88cd4a4d6215d4ea8def63929861bfad74a79b. It runs
headless with its bundled JRE.

The configuration is:

- one P25 Phase 1 channel on the control channel;
- modulation CQPSK ("Simulcast (LSM)");
- SDRTrunk's defaults otherwise: the polyphase channelizer and 20 traffic
  channels.

The C4FM demodulator decodes nothing on this simulcast system. The
heterodyne and fast-convolution channelizers matched the polyphase one
within noise. The CC recording runs with no traffic channels, to match
`p25 cc`.

SDRTrunk disables every recording tuner at startup, and only its GUI can
enable one. So a small Java launcher, BenchTap, is needed. It:

- starts SDRTrunk and enables the recording tuner;
- starts the channel;
- writes the decoded TSBKs, LDUs and call events, with the replay's sample
  positions, to a JSONL file.

BenchTap links against SDRTrunk, so it stays outside this repository.
`tools/bench/sdrtrunk/bench_sdrtrunk.py` writes the tuner configuration
and playlist, runs BenchTap, and normalises its output. SDRTrunk replays
files at real time.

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
- applies a slow AGC and quantises to 8 bits;
- paces the output at real time.

Stock DSD-FME prints standard TSBKs only after interpreting them. The
benchmark build therefore adds a 7-line patch that only prints each TSBK
block, as `BENCHTSBK <block> <crc error> <fec error> <24 hex digits>`. The
patch changes no decode logic: on the CC recording, stock and patched
output are identical line for line. The patch stays outside this
repository.

A one-receiver decoder cannot watch the control channel and follow voice at
the same time, so each recording runs twice:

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

The settings above were the best of these. On the 2.4 MS/s recordings,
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
competitor outputs). The harnesses filter each competitor's log as it is
written:

- OP25 and DSD-FME keep only the log lines the normaliser reads. DSD-FME's
  other lines are blanked, keeping only their arrival time.
- SDRTrunk runs with its event logs off.

**TSBK identity.** trunker prints decoded fields, while the competitors
give the raw octets 0-9. The scorer parses octets the way trunker does
(AABC-E, the same layouts as `p25/tsbk.rs`). It compares messages by MFID,
opcode, last-block flag and the message's own fields. Frequencies are left
out, because they depend on the band plan. Every competitor TSBK on all
four recordings maps to a trunker message with the same key.

**Times.** Each record's time is when the decoder had the message
complete; for an LDU, that is its end.

- SDRTrunk's times come from the replay's sample position.
- OP25's and DSD-FME's times are the wall clock of their real-time replay,
  mapped to the recording.
- trunker prints no times, so `tools/bench/trunker_normalize.py` takes them
  from the system's own clock. SYNC_BCST carries the system time to 7.5 ms
  (AABC-E). TSBKs between SYNC_BCSTs are placed by count, and every
  other line by its place in the output.

The scorer then puts every decoder on one clock. Each decoder decodes
SYNC_BCST, so the median of (system time − t) aligns it with SDRTrunk's
sample clock. The "Time vs sdrtrunk" column measures what is left, over
the TSBKs both decoders share: at the 90th percentile it is 29 to 35 ms for
trunker, 28 to 58 ms for OP25 and 58 to 66 ms for DSD-FME.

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
- **In-order superset.** Each competitor's TSBK sequence is aligned with
  trunker's by key (difflib's matcher, as in `tools/score.py`).
  - "Found in trunker, in order" counts the competitor's TSBKs that align.
  - "trunker has them all" means every one of them aligned.
- **Only this decoder.** These are messages no other decoder found. Two
  copies of a message count as the same if their keys match and they are
  within 0.5 s on the shared clock.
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

**Calls.**

- Call counts are not comparable, because each decoder defines a call
  differently:
  - trunker counts one call per call on a channel;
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

Only transmissions at least one decoder followed to voice are counted, so
TDMA grants and channels outside every recording drop out.

## Limits

- **Competitors are not deterministic.** OP25 and SDRTrunk replay at real
  time, and their trunking timers run on the wall clock.
  - Repeat runs differ by a few TSBKs (RUSH1M: OP25 2412 every time;
    SDRTrunk 2412 and 2414) and by a few LDUs (OP25 1611 to 1622).
  - DSD-FME repeats exactly under equal load. Its trunk-following results
    shift with machine load.
- **The scorer is deterministic.** Its outputs are byte-identical for the
  same inputs.
- **CPU figures are provisional.** The competitor runs shared the machine
  with each other.
- **trunker's system time is missing.** The trunker decodes in the cache
  were made before `tools/decode.py` recorded system CPU and peak memory,
  so trunker's CPU here is user time only.
- **OP25's memory for the WAV recordings** (1.6 GB on RUSH1M, 7.2 GB on
  RUSH) comes from its iqsrc file reader, which grows with the bytes read.
  Through gr-osmosdr on CF32 input, the same RUSH1M decode used 230 MB.
- **The DSD-FME emulator is not part of its cost.** DSD-FME's figures
  leave out the emulator's own CPU, which stands in for an RTL dongle.
  DSD-FME's times have a resolution of about 0.1 s.
- **SDRTrunk can lose the first 10 to 30 ms of a file.** The replay starts
  a moment before the channel does.
- **trunker uses 80% of the captured band.** That is why it misses the
  three band-edge channels on OLD.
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
   2. Build a BenchTap launcher against it with JDK 27 or later.
   3. Run SDRTrunk's vector calibration once:
      `tools/bench/sdrtrunk/bench_sdrtrunk.py calibrate --sdrtrunk <release> --base-home <dir>`.
3. **DSD-FME.** Build dsd-fme d2b36f9a and mbelib 30dc7907 with the TSBK
   print patch.

Then run everything that is installed, and the scorer:

```text
python3 tools/bench/run_bench.py --p25 <p25 binary> --p25-version "main <commit>" \
    --cache <decode cache> --work <work dir> \
    --op25-apps <op25>/src/op25/gr-op25_repeater/apps --op25-prefix <op25>/install \
    --sdrtrunk <release dir> --sdrtrunk-glue <BenchTap dir> --sdrtrunk-base-home <calibrated home> \
    --dsdfme <dsd-fme binary>
```

- A competitor whose paths are missing is skipped, with a message.
- The recordings default to `samples/iq/`; `--rush` and the others override
  them. Use absolute paths in a worktree.
- Competitor outputs are kept in `<work>/normalized` and reused, because
  each run takes as long as the recording. `--rerun` runs them again.
- The scoreboard is written to `docs/benchmark/`.
- Each harness can also run alone; see the docstrings in `tools/bench/`.

The scorer needs only the normalised files:

```text
python3 tools/bench/scoreboard.py --in-dir <work>/normalized --out-dir docs/benchmark \
    --seconds rush1m=60.502 --seconds cc=30.676 --seconds old=247.671 --seconds rush=303.858
```

Tests: `python3 -m unittest discover -s tools`.
