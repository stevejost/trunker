# P25 Decoder Pipeline — Detailed Reference

This document describes every stage of the `trunker` signal processing and protocol decode pipeline, from raw IQ samples to JSON output. Each block includes its source file, input/output types, and key parameters.

To measure a change to the decoder (decode cache, scorer, gold tests), see [TUNING.md](TUNING.md).

---

## Signal Flow Overview

This is the pipeline that every channel runs, control or voice. For how `p25 trunk` runs many of them at once, see [Wideband Trunking Architecture](#wideband-trunking-architecture).

```
IQ Source: SDRplay (native API) · SoapySDR · CF32 / U8 / WAV file
    │
    │  Complex<f32> samples @ input sample rate
    ▼
┌──────────────────────────────────────────────────────────────────────────┐
│  Channelizer (dsp/channelizer.rs, #145)                                  │
│                                                                          │
│  DC blocker (dsp/dc_block.rs, #169): one pole at 0.5 Hz removes the      │
│  receiver's own DC from every sample first.                              │
│                                                                          │
│  One FFT per block of the wideband stream, shared by every channel.      │
│  Each channel takes its bins (offset = channel frequency − capture       │
│  centre + LO correction), weights them with the channel filter, folds    │
│  them onto 128 slots and inverse-transforms them to its 24 kHz IF.       │
│  The channel filter is the decimation cascade below, as one filter.      │
│                                                                          │
│  ┌───────────┐     ┌───────────┐           ┌───────────┐                 │
│  │ Stage 1   │────►│ Stage 2   │──── ···──►│ Stage N   │  (pipeline.rs:  │
│  │ LPF+Dec   │     │ LPF+Dec   │           │ LPF+Dec   │   the cascade,  │
│  └───────────┘     └───────────┘           └───────────┘   as designed)  │
└───────────────────────────────────┬──────────────────────────────────────┘
                                    │
                                    │  Complex<f32> @ 24 kHz
                                    ▼
                     ┌──────────────┴──────────────┐
                     │      Modulation Select      │
                     └──────┬───────────────┬──────┘
                            │               │
                    C4FM    │               │  CQPSK
                            ▼               ▼
┌───────────────────────────────┐ ┌────────────────────────────────────────┐
│  C4FM Demodulation Path       │ │  CQPSK Demodulation Path               │
│  (fm_demod.rs, timing.rs)     │ │  (cqpsk_demod.rs)                      │
│                               │ │                                        │
│  IQ ──► Integrate-and-Dump    │ │  IQ ──► AFC rotator ──► AGC            │
│         (phase change over    │ │     ──► Receive Filter (flat to 4000)  │
│          one symbol, §8.6)    │ │     ──► Gardner TED + Interpolator     │
│     ──► Sync-led Timing       │ │     ──► Differential Decoder           │
│     ──► 4-Level Slicer        │ │     ──► Costas PLL                     │
│                               │ │     ──► arg() ──► Rescale              │
│                               │ │     ──► 4-Level Slicer                 │
└───────────────┬───────────────┘ └──────────────────┬─────────────────────┘
                │                                    │
                │  Dibit + SyncDetected events       │
                └──────────────┬─────────────────────┘
                               │
                               ▼
┌──────────────────────────────────────────────────────────────────────────┐
│  Status Symbol Deinterleaving (status.rs)                                │
│                                                                          │
│  Strips status symbols inserted every 35 data symbols.                   │
│  Status dibits are discarded; data dibits proceed.                       │
└───────────────────────────────────┬──────────────────────────────────────┘
                                    │
                                    │  Data dibits (status-stripped)
                                    ▼
┌──────────────────────────────────────────────────────────────────────────┐
│  Data Unit Receiver (receiver.rs)                                        │
│                                                                          │
│  State machine that accumulates dibits into data units:                  │
│                                                                          │
│  1. NID Decode (32 dibits)                                               │
│     ├── BCH(63,16,23) error correction — up to 11 bit errors (bch.rs)    │
│     ├── Extract NAC (12-bit) and DUID (4-bit)                            │
│     ├── Voice channel: NAC gate, known-NAC candidates (nid.rs)           │
│     └── Route to data-unit-specific handler based on DUID                │
│                                                                          │
│  2. Data Unit Handlers (by DUID):                                        │
│     ┌──────────┬───────────────────────────────────────────────────┐     │
│     │ DUID     │ Handler                                           │     │
│     ├──────────┼───────────────────────────────────────────────────┤     │
│     │ 0x7 TSDU │ Collect 96 coded dibits per TSBK block            │     │
│     │          │ → Deinterleave → Trellis decode → CRC check       │     │
│     │          │ → Parse opcode fields → emit ReceiverEvent::Tsbk  │     │
│     ├──────────┼───────────────────────────────────────────────────┤     │
│     │ 0x0 HDU  │ Voice header: Golay-coded LC + RS parity          │     │
│     │          │ → emit ReceiverEvent::VoiceHeader                 │     │
│     ├──────────┼───────────────────────────────────────────────────┤     │
│     │ 0x5 LDU1 │ 9 IMBE voice frames + Golay-coded Link Control   │     │
│     │          │ → emit ReceiverEvent::VoiceFrame (×9)             │     │
│     │          │ → emit ReceiverEvent::LinkControl                 │     │
│     ├──────────┼───────────────────────────────────────────────────┤     │
│     │ 0xA LDU2 │ 9 IMBE voice frames + Reed-Solomon Crypto Ctrl   │     │
│     │          │ → emit ReceiverEvent::VoiceFrame (×9)             │     │
│     │          │ → emit ReceiverEvent::CryptoControl               │     │
│     ├──────────┼───────────────────────────────────────────────────┤     │
│     │ 0x3 TDU  │ Simple voice terminator (no data)                 │     │
│     │          │ → emit ReceiverEvent::VoiceTerminator             │     │
│     ├──────────┼───────────────────────────────────────────────────┤     │
│     │ 0xF TDULC│ Voice terminator with LC: Golay + RS coded        │     │
│     │          │ → emit ReceiverEvent::VoiceLcTerminator           │     │
│     └──────────┴───────────────────────────────────────────────────┘     │
└───────────────────────────────────┬──────────────────────────────────────┘
                                    │
                                    │  ReceiverEvent variants
                                    ▼
┌──────────────────────────────────────────────────────────────────────────┐
│  Application Layer                                                       │
│                                                                          │
│  ┌─────────────────────────────────────────────┐                         │
│  │ p25 cc (main.rs)                            │                         │
│  │ Single-channel control channel decoder      │                         │
│  │ → IdentTable tracks channel→freq mapping    │                         │
│  │ → to_json_line() serializes to JSON stdout  │                         │
│  └─────────────────────────────────────────────┘                         │
│                                                                          │
│  ┌─────────────────────────────────────────────┐                         │
│  │ p25 trunk (decode/trunked.rs)               │                         │
│  │ Wideband: CC + voice channel decode         │                         │
│  │ → CC follower picks the control channel     │                         │
│  │ → ChannelManager spawns a voice pipeline    │                         │
│  │   thread per granted frequency              │                         │
│  │ → IMBE vocoder decodes voice frames to PCM  │                         │
│  │ → CallStream turns it all into calls        │                         │
│  │ → JSON, --serve, --output-dir, --quality    │                         │
│  └─────────────────────────────────────────────┘                         │
│                                                                          │
│  ┌─────────────────────────────────────────────┐                         │
│  │ p25 find (decode/find.rs)                   │                         │
│  │ Finds the control channels in a band        │                         │
│  │ → Energy screen of the first second         │                         │
│  │ → CQPSK + C4FM CC pipelines per candidate   │                         │
│  │ → Table or JSON, with a p25 trunk command   │                         │
│  └─────────────────────────────────────────────┘                         │
│                                                                          │
│  ┌─────────────────────────────────────────────┐                         │
│  │ p25 listen (crates/p25/src/listen.rs)       │                         │
│  │ Wire client for p25 trunk --serve           │                         │
│  │ → Mixes calls, pans by talkgroup            │                         │
│  │ → Stereo s16le PCM to stdout                │                         │
│  └─────────────────────────────────────────────┘                         │
│                                                                          │
│  ┌─────────────────────────────────────────────┐                         │
│  │ p25 monitor (monitor/)                      │                         │
│  │ TUI that reads JSON from stdin              │                         │
│  │ → Tracks active grants, system info         │                         │
│  │ → Renders terminal UI with ratatui          │                         │
│  └─────────────────────────────────────────────┘                         │
└──────────────────────────────────────────────────────────────────────────┘
```

---

## Stage Details

### 1. IQ Source

**Files:** `sdr/sdrplay_source.rs`, `sdr/soapy_source.rs`, `sdr/cf32_reader.rs`, `sdr/u8_reader.rs`, `sdr/wav_reader.rs`

| Source | Format | Conversion |
|---|---|---|
| SDRplay native (live, `--features sdrplay`) | CS16 from `sdrplay_api` 3.15 | `/ 32768` per component, through a lock-free ring buffer |
| SoapySDR (live) | CF32 via driver auto-convert | Direct: `Complex<f32>` pairs |
| CF32 file | 8 bytes/sample (f32 I, f32 Q) | Direct read as `Complex<f32>` |
| WAV file (SDRconnect or `--record-iq`, RIFF / RF64 / BW64) | 16-bit stereo PCM, left = I | `/ 32768` per component; sample rate from the header, centre frequency and passband from a `--record-iq` sidecar, else the centre from a `_<digits>HZ` filename |
| U8 file (RTL-SDR native) | 2 bytes/sample (u8 I, u8 Q) | `(byte - 127.5) / 128` per component (SoapyRTLSDR's step) |

SDRplay RSPdx native format is CS16; RTL-SDR native is CS8. SoapySDR auto-converts both to CF32. Hardware settings (`rfgain_sel`, `biasT_ctrl`, etc.) must be applied **after** `stream.activate()`.

A 200ms settling discard is applied after stream activation to allow the hardware PLL and AGC to converge.

#### Recording the input (`--record-iq`, #144)

**Files:** `sdr/iq_recorder.rs`, `sdr/wav_writer.rs`, `sdr/iq_sidecar.rs`

`--record-iq PATH` (live `--device` only; with `--input` it is an error)
records every sample the source hands the decoder: after the driver and
the 200 ms settling discard, before the DC blocker and channelizer. The
source passes each chunk to an `IqTap` on the decode thread (SoapySDR:
each chunk from the reader thread; SDRplay: each ring refill), so the
recording and the decode see the same samples. A decode stopped by
Ctrl-C may have read up to one chunk (8192 samples for SDRplay, one MTU
for SoapySDR) into the recording that it did not process.

- **Scale.** Each component is `round(x × 32768)` (half away from zero),
  clamped to 16 bits: the inverse of the WAV reader's `/ 32768`. The
  native SDRplay source's CS16 comes back bit for bit. SoapySDRPlay's
  CF32 should too, if the driver scales by `/ 32768`; that is not yet
  checked on hardware. A float source off the 16-bit grid (an RTL-SDR's
  CF32) comes back within half a step. A component beyond full scale is
  clipped, counted (`clipped_samples`) and warned about at most every
  10 s, since the recording then differs from what the decoder got.
- **Never blocking.** The tap fills 65,536-sample batches (256 KiB) and
  `try_send`s each to a writer thread through a queue of 2 s of batches
  (184 at 6 MS/s, 46 MiB). A full queue drops the whole batch: it is
  counted (`dropped_batches`, `dropped_samples`), placed in `gaps`, and
  warned about at most every 10 s. Nothing is written in its place, so a
  replay sees a time discontinuity there that the live decode did not; no
  zeros are filled in, which would upset the AGC and the DC blocker. A
  write error (a full disk) ends the recording with a warning; the decode
  goes on.
- **Losses before trunker.** `source_overflow_events` counts the radio's
  own losses (SoapySDR overflows, SDRplay dropped packets and
  sample-number gaps) and `adc_overload_events` the SDRplay's ADC power
  overloads (`null` for SoapySDR). The live decode had the same samples,
  so these never make a replay differ from it. Their places are not
  recorded: that would need a marker from the SDRplay callback thread.
- **File.** A 16-bit stereo PCM WAV, I left, Q right, at the radio's rate.
  The 80-byte header is RIFF with a 28-byte `JUNK` chunk where RF64 puts
  `ds64`; when the RIFF size would pass 4 GiB (about 179 s at 6 MS/s) it
  is rewritten in place as RF64 (EBU Tech 3306). Samples start at byte 80
  either way, as in an SDRconnect RF64 file. No tool but trunker has
  opened one yet.
- **Finalising.** At the end of the decode (normal end, Ctrl-C or SIGTERM,
  or a device error) the last partial batch is written, the header gets
  the final sizes and the sidecar is rewritten. While recording, the
  header is rewritten once per second of samples, so a file left by a
  crash or power cut reads up to its last rewrite. Before the first one
  its data size is 0, which trunker's reader reads as "to the end of the
  file" and other tools likely read as empty. The file is not `fsync`ed.
- **Sidecar** `PATH.json`, created at the start (`"complete": false`; an
  existing file is never replaced) and rewritten at the end: `format`
  (`trunker-iq-recording`), `version`, `center_frequency_hz`,
  `sample_rate_hz`, `driver` (`sdrplay_api` or `soapysdr/<driver>`),
  `model`, `antenna`, `ppm`, `gain` (SDRplay: LNA state, IF gain
  reduction, AGC, filter bandwidth; SoapySDR: gain or AGC and `--setting`
  values), `passband` (the analog filter the live decode assumed),
  `device_center_frequency_hz` and `device_sample_rate_hz` (what a
  SoapySDR driver reports back, which a PLL may round; `null` for
  `sdrplay_api`), `start_time_utc`, `end_time_utc`, `complete`,
  `samples_written`, `dropped_batches`, `dropped_samples`, `gaps` (each
  `file_sample_offset`, the file sample the gap comes just before, and
  `samples` missing; back-to-back drops merged, the first 1024 listed),
  `clipped_samples`, `source_overflow_events`, `adc_overload_events`,
  `write_error`, `trunker_version`, `git_sha`. Never a serial number.
  `complete` means only that the header was finalised: check
  `write_error`, the dropped counts and `gaps` for losses.
- **Reading back.** For any `--input`, the centre frequency comes from
  `--center-freq`, else the file's sidecar, else a `_<digits>HZ` file
  name. A sidecar and a file name that disagree are an error, and so is a
  trunker sidecar that cannot be read; `--center-freq` overrides both
  with a warning (and a broken sidecar's passband is then not used). A
  WAV with a sidecar takes the sidecar's `passband` in place of the
  SDRplay default for its rate, so a replay keeps the live decode's
  usable band (an RTL-SDR recording stays `flat`). A `.json` file without
  `"format": "trunker-iq-recording"` is ignored. The sidecar does not
  hold the control channels or the modulation: give the live run's
  `--frequency` and (for `p25 cc`) `--modulation` again.
- **Cost:** run `recorder_cpu_cost_at_6_msps` (an ignored test) for
  current numbers.

No source removes its DC: the channelizer does, for all of them (next
section). So the U8 midpoint is the byte range's, 127.5, and not tuned to
a dongle. An RTL-SDR's zero sits near 127.4 (the project's captures) and
moves with the dongle and its temperature; before the DC blocker that 0.1
step cost a channel at the capture's centre about 6 dB of its SNR (#169).

### 2. Channel Filter and Decimation

**Files:** `dsp/channelizer.rs` (the front end, #145); `pipeline.rs` — `DecimationConfig::compute()` (the filter's design)

Every channel, control and voice, gets to the 24 kHz IF through the
channelizer: an overlap-save fast-convolution filter bank. The wideband
stream is cut into blocks of N = D × 128 samples (D = input rate / 24 kHz),
each overlapping the last by at least the filter's length, and each block
is transformed once. A channel takes the bins around its offset, multiplies
them by its filter's spectrum, folds them onto 128 slots (which is
decimation by D) and inverse-transforms them; a rotation per IF sample
restores the phase of the shift. The module documentation has the
derivation.

| Input rate | D | Block (new samples) | Filter taps | Bins folded per channel |
|---|---|---|---|---|
| 2.4 MS/s | 100 | 12,800 (12,100, 5.0 ms) | 701 | 2,688 (±252 kHz) |
| 6 MS/s | 250 | 32,000 (27,250, 4.5 ms) | 4,523 | 384 (±36 kHz) |

The channel filter is the multi-stage cascade below, unchanged: by the
noble identity a cascade of decimating filters is one filter at the input
rate followed by decimation, and that filter is what the channelizer uses.
So the IF is the old per-channel DDC's to within 1e-4 of the signal's RMS
(−80 dB; f32 rounding and a −120 dB fold floor), and the receive response,
the droop the CQPSK receive filter is matched with (#164, #165) and the
SIR guard below hold as before. Two things differ. The IF is sampled at
input sample m·D rather than m·D − 1 of the DDC, and at fixed instants
rather than from the moment a channel was tuned. And a block's IF arrives
when the block is complete, L / Fs after its first sample (4.5 ms at
6 MS/s, 5.0 ms at 2.4 MS/s), on top of the filter's delay. For live input
that latency is the block, a few milliseconds; the voice threads still
drop whole batches (one block each) when they lag (`DropWhenLagging`), and
their queues hold as many blocks as the 1M-sample reorder window.

The cost no longer grows with the channels at the input rate. Before, each
channel ran an NCO and the cascade at the full rate on its own thread
(about 28 ns per input sample per channel at 6 MS/s, measured on main
25777fd: 6 ns NCO, 21 ns first stage, 1.5 ns the rest). Now the main thread
runs one FFT per block, and a channel's work is a few hundred complex
multiplies and a 128-point inverse FFT per block, then its demodulator at
24 kHz. The global LO correction (#162) is part of each channel's offset,
as it was of the NCO's.

#### DC blocker (#169)

Before a sample goes into a block, a one-pole complex high-pass removes the
receiver's own DC (LO leakage, ADC offset, a U8 midpoint that is not the
dongle's zero): y[n] = x[n] − m[n−1], m[n] = a·m[n−1] + (1 − a)·x[n],
a = exp(−2π·0.5 Hz / Fs), with m in f64. Only a channel at the capture's
centre has that DC on it, but `p25 cc` tuned to the channel (live, or a
capture centred on it) is exactly that case.

The corner (`IQ_DC_BLOCK_CORNER_HZ`, 0.5 Hz) trades two things. A DC step
decays at 27 dB a second, so one 10 dB under the carrier is under −60 dBc
in 1.8 s; 0.5 Hz is about the lowest corner that meets #169's 2 s. And the
notch takes about π·f_c / 4800 of a 4800-baud channel sitting on 0 Hz,
−35 dB at 0.5 Hz. On the CC capture (centred on the CC, its DC already set
by hand with the dongle's 127.4) both modulations keep all 1,226 TSBKs, in
order, at 0.3, 0.5, 1 and 2 Hz, and only the notch shows: CQPSK EVM 8.90%
without the blocker, then 9.01, 9.10, 9.31 and 9.72%; C4FM 5.86%, then
5.90, 5.94, 6.03 and 6.23%. Channels off the centre are untouched: the
blocker's phase shift at 300 Hz is 0.1° and its gain within 0.001 dB.

The estimate is warmed up before it is used (#169 review). For its first
1 / (1 − a) samples, the pole's time constant (0.32 s), it is the mean of
every sample so far, and the samples pass unchanged; then the mean is
subtracted whole and the pole takes over, its gain 1 − a where the mean's
1 / n ended. Two other starts were measured and rejected:

- **From zero** (the first draft): DC present from the first sample, as on
  every live start, decays at 27 dB a second. An RTL-SDR's DC can sit well
  above a weak carrier at the centre, and a synthetic CQPSK control channel
  under DC 20 dB over its carrier took 1.06 s to its first TSBK.
- **Subtracting the running mean from the first sample** (the second): DC
  of any size is gone at once, but on a channel at 0 Hz the early mean is
  mostly the channel's own signal. Averaged for t seconds, a 4800-baud
  channel of power P leaves about P / (4800·t) in the mean: on the wideband
  capture −17 dBc at 20 ms and −31 dBc at 0.1 s, against the receiver's
  real DC of −39 dBc. That bias cost the capture its first TSDU (0.04 s).

Held for the time constant, the mean's error is about −32 dBc by the same
formula when it is first used, near the pole's steady state (the notch,
−35 dB), and until then a centred channel sees its input exactly as with
no blocker: no gold recording loses a TSBK. On a live RTL-SDR capture
with the CC at its centre (`samples/iq/srrcs_live.u8`, 64 s) every TSBK is
kept (2,541) and the CC's EVM falls 6.72 → 4.15%, its SNR 24.6 → 29.4 dB.
DC of any size is gone 0.32 s after the start: the synthetic control
channel acquires at 0.364 s under DC as strong as its carrier and at
0.398 s under DC 20 dB stronger (`tests/dc_start_synthetic.rs`; 0.038 s
with no DC). At +6 dB the receiver, not the blocker, is the limit (#234):
frame syncs found under the DC confirm the AFC with the Costas loop pulled
off by it, and the loop is then held between data units, so it acquires at
0.99 s (0.86 s from zero, 0.038 s with the mean subtracted from the first
sample). The test bounds that case at 1.1 s, against regression only.

It costs about 1.4 ns a sample on the main thread (the channelizer's push
2.43 → 3.9 ns at 6 MS/s, `target-cpu=native`), under 1% of a core live at
6 MS/s; on the gold decodes the wall and CPU times stay within run-to-run
noise. The debug bench cuts its clips through the same channelizer
(`DECIMATOR_REVISION` 5), so its IF is production's.

The per-channel DDC was kept behind a hidden option for A/B comparison
until a live ABBA comparison on the RSPdx-R2 validated the channelizer
(zero dropped samples, impaired 0.72 → 0.42%, CPU 29–43 s → 6–7 s per
minute), then deleted (#194). The developer bench (`p25 debug probe`,
clip cutting) uses the channelizer too, so its IF is production's bit for
bit at the channel's nominal offset (production voice taps, and the CC
once the LO error is known, also carry the LO correction).

#### The cascade (the channel filter's design)

Reduces the input sample rate to the 24 kHz IF rate used by both demodulators. The total decimation factor (`input_rate / 24000`) is split into stages of at most 10x each.

**Algorithm:**
1. Compute total factor: `sample_rate / 24000`
2. Recursively factor into stages ≤ 10x, preferring larger final factors
3. Compute FIR tap count per stage using a scaled reference

**Filter parameters:**

| Stage Position | Reference | Example (6 MSPS) |
|---|---|---|
| First stage | 2.4 MHz / 201 taps | 6 MHz → 503 taps |
| Intermediate | 240 kHz / 61 taps | 1.2 MHz → 305 taps |
| Final stage | 2.4 MHz / 201 taps | 240 kHz → 51 taps (min odd ≥ 51) |

All stages use a uniform 6250 Hz cutoff — half the 12.5 kHz P25 channel bandwidth. This is critical for CQPSK: wider intermediate cutoffs let adjacent-channel energy disrupt the Costas PLL.

**Example factorings:**

| Input Rate | Total | Stages | Taps |
|---|---|---|---|
| 48 kHz | 2x | [2] | [51] |
| 240 kHz | 10x | [10] | [51] |
| 2.4 MHz | 100x | [10, 10] | [201, 51] |
| 6 MHz | 250x | [5, 5, 10] | [503, 305, 51] |
| 9 MHz | 375x | [3, 5, 5, 5] | [755, 305, 61, 51] |

**File:** `dsp/filter.rs` — `DecimatingFilter` (the stages the channelizer's filter is made of)

Each stage is a polyphase FIR low-pass filter. The filter is designed with a Hamming window and processes one input sample per call, producing output only every N-th sample (where N is the decimation factor).

### 3. Demodulation

After decimation, the signal is at 24 kHz — 5 samples per P25 symbol (4800 baud).

#### 3a. C4FM Path

**Files:** `dsp/fm_demod.rs`, `dsp/timing.rs`, `dsp/interpolator.rs`, `dsp/slicer.rs`

This is the receiver BAAA-B §8.6 describes: an FM detector, then an
integrate-and-dump filter over one symbol period, then clock recovery.
The transmitter (§8.4) shapes the frequency with the §8.3 raised cosine
(roll-off 0.2) times the shaping filter P(f) = (πf/4800)/sin(πf/4800);
the integrate-and-dump's response D(f) = sin(πf/4800)/(πf/4800) undoes
P, so the cascade is the Nyquist raised cosine, free of inter-symbol
interference at the symbol instants. `dsp/c4fm_mod.rs` is that
transmitter, for the tests.

```
IQ @ 24 kHz
    │
    ▼
Integrate-and-Dump ► arg(z[n]·conj(z[n−5])) × 4/π: the phase change over
    │                 one symbol, which is the frequency integrated over
    │                 it, in levels (±1 = ±45° = ±600 Hz). Known modulo
    │                 a turn (8 levels), like CQPSK's; no FM clicks
    ▼
Symbol Timing ─────► Before lock: all 5 sampling phases are sliced and
    │                 searched for the frame sync at once, the slicer mid
    │                 following the mean level (carrier offset)
    │                 After lock: one decision per symbol, interpolated
    │                 (4-point Lagrange) at the decision instant; every
    │                 frame sync scores the instants within ±2.5 samples
    │                 (tenth-sample grid) by how tightly its 24 levels
    │                 sit on ±3, and a second-order loop (gains 0.3 and
    │                 0.02) moves the instant towards the best
    │                 Samples are unwrapped against each other before
    │                 interpolating (the raised cosine overshoots ±4
    │                 between instants), the result around the slicer mid
    ▼
4-Level Slicer ────► Maps the level to dibit {0, 1, 2, 3}
    │                 Thresholds calibrated from each frame sync read
    │                 with no bit errors, at the new decision instant
    ▼
Frame Sync ────────► Compares the 48-bit sync word bit by bit
                      Threshold: ≤ 3 of 48 bits differ
```

The discriminator's output has no DC blocker: a carrier offset adds the
same level to every symbol, and the slicer's mid, calibrated from the sync, removes it.

**Capture range.** Before the first sync the slicer mid follows the
linear mean of the levels, each unwrapped to within half a turn of the
mid. A carrier offset pushes the outer peaks past ±4 levels, where they
wrap and pull that mean back towards zero. A circular mean is no cure:
the four levels are evenly spaced on the circle, and an alternating ±3
idle with no offset at all has its circular mean at a half turn (2.4
kHz). No mean of the levels settles the offset; only a sync read at the
right mid does. Measured on the control channel capture tuned off on
purpose (`p25 cc --frequency`): 1,226 TSBKs on frequency; tuned 1 kHz
high 1,223; 1 kHz low, ±1.5 kHz and ±2 kHz 1,214; 2.5 kHz high 929 and
low 1,214; 3 kHz high 1,175 and low 1,214. The old discriminator path
decoded 792, 575, 399 and 92 tuned 1.5, 2.5 and 3 kHz high and 3 kHz
low. On synthetic spec C4FM whose first sync follows 2,000 symbols of
alternating ±3 idle, every symbol a peak, the range is only ±900 Hz
(nothing at ±1 kHz): the wrapped peaks hold the mid near zero.
`c4fm_decodes_carrier_offsets` pins ±700 Hz. A pre-lock offset estimate
that is not a linear mean is a follow-up.

#### 3b. CQPSK Path

**Files:** `dsp/cqpsk_demod.rs`, `dsp/afc.rs`, `dsp/agc.rs`, `dsp/cqpsk_rx_filter.rs`, `dsp/fir_filter.rs`, `dsp/gardner.rs`, `dsp/costas.rs`, `dsp/diff_decoder.rs`, `dsp/interpolator.rs`, `dsp/slicer.rs`

```
IQ @ 24 kHz
    │
    ▼
AFC rotator ───────► Removes the carrier offset estimate (#162):
    │                 alias resolution and tracking (see below)
    ▼
AGC ───────────────► Automatic gain control (normalizes power)
    │                 Running mean from the first sample, then an EMA
    │                 (α = 0.005 per sample; 0.001 on voice
    │                 channels, #201)
    ▼
Receive Filter ────► Flat to 4000 Hz, cosine taper to zero at 6000 Hz
    │                 51 taps, Blackman window, operates on I+jQ
    ▼
Gardner TED ───────► Gardner timing error detector
    │                 Interpolates between samples to find symbol center
    │                 Uses 4-point Lagrange (cubic) interpolation
    │                 Error normalised by symbol power; acquisition
    │                 gain 0.1 until the first sync, then 0.012
    │                 (0.003 on voice channels, #201)
    ▼
Differential ──────► Decodes phase transitions (not absolute phase)
    Decoder            π/4 DQPSK differential mapping
    │
    ▼
Costas PLL ────────► Carrier recovery loop at symbol rate
    │                 α = 0.008, β = 0 (first order: the AFC rotator
    │                 integrates), |z|-weighted detector clipped to ±1
    │                 nominal |product|
    │                 Tracks the residual rotation per symbol, limited
    │                 to ±π/4 around its reference (#108)
    ▼
arg() + Rescale ───► Converts complex point to angle (radians)
    │                 Rescale: 1/(π/4) maps ±π/4, ±3π/4 to ±1, ±3
    ▼
4-Level Slicer ────► Maps to dibit {0, 1, 2, 3} at the nominal
    │                 boundaries, 0 and ±2 levels (0°, ±90°), where the
    │                 Costas loop holds the constellation; never
    │                 recalibrated (#171)
    ▼
Frame Sync ────────► Same 48-bit comparison as C4FM
                      Threshold: ≤ 6 of 48 bits differ (#156)
                      Also the sync rotated by ±90° or 180° (#108)
```

**Carrier recovery (#162, #108).** After the differential decoder, a
carrier `Δf` hertz off turns every symbol's product by
θ = 2π·Δf/4800 rad. The Costas loop estimates θ, but its detector has a
lock point every π/2 (order 4), so on its own it pulls in only within
±π/4, ±600 Hz; beyond that it locks a quadrant off and no sync ever
matches. `dsp/afc.rs` puts an AFC ahead of it:

- **Cold start.** A fresh pipeline with nothing known about its carrier
  relies on the Costas loop, which pulls in ±600 Hz alone, and on the
  rotated frame syncs below, which correct a lock a quadrant off. Every
  SRRCS receiver is within that (+346 to +600 Hz), and
  `tests/cold_start_wideband.rs` acquires 640 of 640 cold starts this
  way (median 0.08 s). Acquiring first would hold the Costas loop for
  75 ms; on OLD that lost the control channel's first TSDU. A start
  further off than 2400 Hz is moved by whole multiples of 4800 Hz after
  its first 20 ms (alias resolution below), which holds nothing.
- **Coarse acquisition.** Only a cold start that found no frame sync
  within its sync timeout acquires, when the pipeline restarts its
  tracking. It holds the Costas loop and estimates the offset from the
  lag-one autocorrelation of the receive filter's output,
  R(1) = Σ y[n]·y*[n−1], whose angle is 2π·Δf/24000: unambiguous to
  ±12 kHz. Each 15 ms block retunes the rotator by its estimate; the
  filter's skirt biases a block low, so the residual shrinks block by
  block. The first three blocks take their whole estimate and the last
  two are averaged in (gains 1/2, 1/3). Five blocks (75 ms) bring 3 kHz
  to within about ±150 Hz, the data's own scatter, well inside the Costas
  basin. A frame sync ends acquisition early. (A fourth-power estimator
  on the symbol-rate products would alias at ±600 Hz, the problem itself;
  an eighth power on the IF samples at ±1.5 kHz.) Coarse acquisition
  never runs on the gold recordings, whose receivers are within
  ±600 Hz, nor on the shifted recordings below: alias resolution brings
  a far-off start into the Costas basin first. It stays as the fallback
  for a start that finds no sync for any other reason; its unit test
  acquires offsets up to ±10 kHz (12 ppm at 850 MHz).
- **Alias resolution.** The symbol-rate detector (differential
  products, Costas loop, rotated syncs) sees the carrier only modulo
  4800 Hz: Δf and Δf ± 4800 Hz turn every product by the same angle. On
  its own a receiver 3 kHz off synced as if 1.8 kHz off the other way,
  with the signal 4.8 kHz off the receive filter's centre (QA: 95
  TSBKs lost, a weak channel 54% impaired, and an LO error of the wrong
  sign committed to every voice channel). The AFC therefore keeps a
  lag-one estimate of the raw IF, R(1) over 20 ms (480 samples,
  exponentially weighted) taken before the rotator and the receive
  filter, unambiguous to ±12 kHz. It is biased towards 0 (about a fifth
  low at 3 kHz: the decimator's droop, the noise and the DC spur are
  symmetric about the channel centre), so it does not set the offset; it
  only picks the branch. At every frame sync until the estimate settles,
  the AFC takes the symbol-rate estimate (rotator plus Costas phase) and
  moves the rotator by the multiple of 4800 Hz that brings it nearest
  the lag-one estimate; that is right while the lag-one error is under
  ±2400 Hz, which a fifth low allows to about ±12 kHz (tested to
  ±10 kHz). At a cold start the same rule runs once after the first
  20 ms, so a carrier more than 2400 Hz from the rotator is inside the
  receive filter for the first sync. Both moves are whole turns per symbol: the Costas loop and the
  symbols do not see them, and nothing is held. An estimate counts as
  settled (and may become the LO error) only once a sync has resolved
  its branch.

  Measured by shifting whole recordings, as an LO error would
  (`afc_hz` is the control channel's `carrier_offset_hz`):

  | Recording (rate) | True offset | Before: `afc_hz`, TSBKs lost | After: `afc_hz`, `lo_ppm`, TSBKs lost | Voice frames |
  |---|---|---|---|---|
  | OLD 60 s (2.4 MS/s) | +555 (none) | 555.3, 0 | 555.3, 0.65, 0 | 4008 |
  | | +2.56 kHz | −2248.6, 127 | 2555.3, 3.00, 3 | 3900 → 4008 |
  | | +3.06 kHz | −1748.8, 95 | 3055.3, 3.58, 3 | 3900 → 4008 |
  | | +4.56 kHz | −247.0, 38 | 4555.3, 5.34, 0 | 3900 → 4008 |
  | | −3.44 kHz | 1370.6, 135 | −3444.6, −4.04, 3 | 3900 → 4008 |
  | | +6.0 / −6.0 kHz | 1198.4 / −1189.5, 250 / 253 | ±6000, ±7.04, 3 | 3900 → 4008 |
  | | ±8, ±10 kHz | not run | ±8000, ±10000, 3 | 4008 |
  | RUSH1M 30 s (6 MS/s) | +450 (none) | | 452.4, 0.53, 0 | 9176 |
  | | ±3 kHz | | ±3000, ±3.52, 0 | 9176 |
  | | ±6 kHz | | ±6000, ±7.03, 0 | 9176 |

  After the fix every shift keeps every voice frame of its unshifted
  decode; a few frames' error counts move (impaired share within
  ±0.5 points per channel). The 3 TSBKs lost on OLD are the capture's
  first TSDU, which 12 of the 15 shifted cold starts miss (−1.94 kHz,
  inside the old range, loses it too, before and after). The control
  channel's phase error grows with the offset, faster at 6 MS/s, whose
  decimator is steeper (−11 dB at 6 kHz against −5 dB at 2.4 MS/s):
  2.8° unshifted and 8° at ±6 kHz on RUSH1M; 3.6° unshifted and 7.3° at
  ±10 kHz on OLD. The tested range is ±10 kHz at 2.4 MS/s and ±6 kHz at
  6 MS/s.
- **Tracking.** Inside a data unit, each symbol moves 1/2400 of the
  Costas phase into the rotator (time constant 0.5 s), so the rotator
  carries the carrier offset and the Costas loop only the jitter. The
  rotator's offset is the pipeline's smooth carrier estimate; it counts
  as settled once seeded, or 1.5 s (three time constants) of tracking
  after a sync.
- **Costas safeguards.** The phase may move only ±π/4 around a
  reference, the seed or the phase at the last sync, so noise cannot
  walk it into the next quadrant. A confirmed loop is held (its state
  kept) after 360 consecutive symbols outside a data unit, so the noise
  between transmissions does not move it either. A frame sync that
  arrives rotated by +90°, −90° or 180° (the sync pattern with every
  dibit moved one, two or three places along the BAAA-B Table 20 order
  00, 01, 11, 10) means the loop did lock a quadrant off: the Costas
  phase steps by that rotation (wrapped into (−π, π]) and the data unit
  is framed. A rotated match is not acted on within four LDUs (3456
  symbols, 0.72 s) of a frame sync, where it can only be a false match,
  nor in a demodulator's first 72 symbols, while the receive filter and
  the timing loop settle. The hold measured neutral on the clips, RUSH1M
  and OLD, where voice channels idle only briefly between calls; it is
  kept as the #108 safeguard for long idle gaps, on which an unheld loop
  random-walks.

C4FM has no AFC: its integrate-and-dump does not care which quadrant,
and the slicer mid takes out the carrier offset.

**LO error.** With the tuner and the sample clock on one reference, a
channel at `f` arrives `ppm × f` off. In `p25 trunk` the control
channel's settled offset (plus any correction its NCO already applies)
gives one global estimate in ppm (`LoError`, updated while the control
channel is locked). The control channel's offset counts only once it
has settled, which needs a sync that resolved its 4800 Hz branch, so an
aliased estimate is never applied to the other channels. Every new
voice channel's NCO is tuned to `f + ppm × f`, and its pipeline starts
settled at 0 Hz: on frequency, no coarse acquisition. A retune to another control channel corrects its NCO
the same way. Before the control channel has settled (its first 1.5 s),
voice channels start cold and acquire on their own. The offset and ppm
are reported in the control channel's `channel_quality` line
(`carrier_offset_hz`, `lo_ppm`) and in the heartbeat (`cc_offset_hz`,
`lo_ppm`). `--ppm` stays a static coarse trim of the tuner. The same
pipelines are seeded with the sample clock error
(`LoError::clock_error_ppm`): the tuner and the ADC share one
reference, so the clock error is the LO error negated, and the Gardner
loop's omega is centred at 5·(1 − ppm·10⁻⁶) samples per symbol with
that ppm. On RUSH the LO error is +0.52 ppm and the control channel's
measured symbol period 4.9999974 IF samples, −0.51 ppm.

TIA-102.BAAA-B §8.3 and §8.5 shape CQPSK with the *full* Nyquist raised
cosine (flat to 1920 Hz, zero from 2880 Hz), which has no intersymbol
interference (ISI) on its own, so the receive filter must not shape the
pulse again: it must be flat wherever the transmitted spectrum is
non-zero. BAAA-B does not specify a CQPSK receive filter. Until #155 we
used a root raised cosine (α = 0.2), the matched filter for an RRC
transmitter, which leaves a symbol signal-to-ISI ratio (SIR) of only
22 dB after the BAAA-B pulse. #155 replaced it with a raised cosine
shaped filter flat over the BAAA-B band (to 2880 Hz, zero at 3840 Hz).

The SRRCS transmitters do not send the BAAA-B pulse. Measured on the
air with the bench (#164: four recordings, two receivers, control and
voice channels, all within 0.2 dB to 4 kHz), their pulse is linear and
Gaussian with B·T 0.423: −3 dB at 2030 Hz, −11.7 dB at 4 kHz, −26 dB at
6 kHz, then a cliff (−30 dB at 6.25 kHz). It is nearly Nyquist on its
own (about −35 dB of ISI), so what creates ISI is a receive filter
narrower than the pulse. Behind the decimators the #155 filter left only
23 to 29 dB of SIR on it (at carrier offsets of 0 to 600 Hz). Since #165
the filter keeps the raised cosine shape and 51 taps but is flat to
4000 Hz and zero at 6000 Hz, edges taken from the measurement:

| Symbol SIR against the measured pulse (channel filter + receive filter) | 0 Hz offset | 600 Hz offset |
|---|---|---|
| #155 filter (2880/3840), 2.4 MS/s | 26.5 dB | 22.6 dB |
| #155 filter (2880/3840), 6 MS/s | 28.8 dB | 23.4 dB |
| #165 filter (4000/6000), 2.4 MS/s | 46.8 dB | 42.2 dB |
| #165 filter (4000/6000), 6 MS/s | 43.1 dB | 38.1 dB |

At every supported rate (2.4 to 9.6 MS/s) it is 37.6 dB or more up to
600 Hz off. `dsp/cqpsk_rx_filter.rs` guards this (≥ 35 dB at 2.4 and
6 MS/s, 0 and 600 Hz) with the pulse modelled in `dsp/cqpsk_mod.rs`
(`TransmitPulse::MeasuredSrrcs`). Since #145 the guard computes it through
the channelizer's channel filter, and the figures are unchanged: 46.8 and
42.2 dB at 2.4 MS/s, 43.1 and 38.1 dB at 6 MS/s. The decimators' in-band
droop needs no compensation: with the wider filter it acts as part of a
near-matched
response, and the loss against a matched filter is only 0.41 dB at
2.4 MS/s and 0.24 dB at 6 MS/s. Against the BAAA-B pulse, which is not
on the air, the same chain gives 25 to 31 dB, because that droop now
falls inside a band the filter passes flat; the test keeps that case
documented. On the clip bench the on-air optimum is flat between edges
of 4000 and 5500 Hz; 4000/6000 ranks first over every SRRCS clip, and
the old edges fail two holdout clips.

##### Level plan and loop gains (#163, #116)

The receive filter has gain in the signal band, so the loops after it
see a mean |symbol|² of about 3.05 at the nominal level (`agc.reference`
0.85) on the measured pulse. Each loop's gain is defined so that it does
not depend on that level:

- **AGC.** Its power estimate weights sample n (from 0) by
  max(α, 1/(n+1)): the running mean until that would weight a sample
  less than α, then the EMA. A channel at −44 dBFS gets its gain from
  the first sample, where the old EMA, seeded at full scale, took about
  80 ms to forget the seed (most of a header data unit). Voice
  channels use α = 0.001 (a 42 ms time constant, #201), which holds the
  gain through simulcast fades instead of raising the noise in them; see
  the fade retune below.
- **Gardner.** The error Re{(last − on) · conj(mid)} is divided by an
  EMA of |on|² (0.01 per symbol) and clipped to ±1, so its slope is
  about 0.68 per sample of timing error at any level. The proportional
  gain 0.012 corrects 0.8% of a timing error per symbol (time constant
  about 25 ms, noise bandwidth about 10 Hz); the integral gain 2e-6
  gives the integrator a time constant of 1.25 s. Until the first frame
  sync the loop acquires at 0.1 (within 0.25 sample in about 35 symbols
  from half a symbol off) with omega held at its centre. Omega is
  bounded to ±100 ppm of that centre, which is 5 samples per symbol or
  a clock-error seed (`ChannelPipeline::seed_clock_error_ppm`). Before
  #163 the error was not normalised and the effective gains were 6 and
  about 170 times these: on weak channels omega swung across its whole
  clamp and the loop slipped symbols. On the measured pulse at 8 dB
  Es/N0 the loop now holds 100 000 symbols without a slip, its jitter
  at 12 dB is 0.03 sample, and it follows a 50 ppm clock to the right
  omega (tests in `dsp/gardner.rs`). Voice channels track at 0.003
  (#201): 0.2% a symbol, a time constant of about 100 ms and a noise
  bandwidth of about 3.3 Hz (2.5 Hz from the proportional path), with
  the integrator's time constant 0.31 s, close to critical damping
  (0.87).
- **Costas.** The detector sgn(I)·Q − sgn(Q)·I is about √2·|z|·φ for a
  small phase error φ, so its slope is √2 times the mean |z|, about 4.3
  per radian at the nominal level. With α = 0.008 that is a proportional
  gain of about 0.035 per symbol. The loop is first order (β = 0, no
  integrator): its phase is already a rotation per symbol, a frequency,
  and the AFC rotator integrates it, taking 1/2400 of the phase per
  symbol inside a data unit. The detector is clipped to ±1 nominal
  |product| (`costas.error_clip`); the nominal is that of the BAAA-B
  pulse (1.96), so on the measured pulse (3.05) a nominal-level symbol
  is clipped beyond about 27° of phase error. Clips 0, 1 and 2 measured
  neutral. The detector is not normalised by default, so the gain scales
  with the level the AGC delivers.

**Fade retune (#201), voice channels only.** What the weak simulcast
channels lost against SDRTrunk was single voice codewords inside short
frequency-selective nulls (they decorrelate in about 20 ms), not
acquisition and not bursts. Inside a null the timing detector's output is
mostly noise and the symbols are weak. Slower loops ride through it: the
timing loop (0.003) averages over the null instead of following its
noise, and the slower AGC (α 0.001) keeps the gain of the surrounding
signal, so the weak symbols in the null steer the Costas loop, whose
detector is not normalised, less than strong ones. A fade gate, a
sync-trained equalizer and sync re-anchoring of timing were tried and did
no better (TUNING.md has the table). The voice pipelines get these
loops from `ReceiverParams::production_voice`, through
`ChannelPipeline::for_voice_channelizer`. The control channel keeps
0.012 and α 0.005: with the slow loops on it too, the recordings' TSBKs
did not change, but live on the CI lab SDR the control channel decoded
about 4.5% fewer TSBKs at a higher phase error in 3 of 4 ABBA pairs, and
no TSBK may be lost. The C4FM path uses neither loop.

The hidden option `--cqpsk-rx-filter rrc` brings the RRC back, for live
A/B comparison only. It reverts the receive filter alone: the sync
flywheel, the LSD fix and NID candidates stay active, so the output is
not the pre-#155 decoder's. Under rrc, `snr_est_db` in the `--quality`
lines is not calibrated, because the SNR estimate's floor and noise
bandwidth are those of the spec filter.

#### 3c. Frame Sync Tolerance and the Flywheel (#156)

**Files:** `dsp/sync.rs`, `pipeline.rs`

The frame sync detector counts the bits that differ from the 48-bit sync
word. CQPSK accepts up to 6 (a fade typically costs a few adjacent-symbol
errors, one bit each). On random data that is a false sync about once
every 70 minutes, and a false sync only starts a data unit if its NID
also decodes. The sync shifted by one or two dibits differs in at least 9
bits, so it cannot be found at the wrong position. C4FM keeps 3: its
symbol timing locks the first of its five sampling phases to see a
sync, and on the old receiver (#156) a looser rule let a neighbouring
phase win. The timing now moves to the eye's optimum at every sync
(#158); the limit has not been measured again.

Once a data unit's NID is accepted, a sync detected before the unit ends
is treated as data. Before that, a new sync replaces the unit (a sync is
sometimes detected twice, one symbol apart, and the later one is right).

Inside a voice transmission the next sync is due at a known position:
396 symbols after an HDU's sync and 864 after an LDU's (TIA-102.BAAA-B
§7.2). When no sync is detected there (±1 symbol), the pipeline *coasts*:
it frames the next data unit as if the sync had been there. A coasted unit
is kept only if its NID decodes, carries the transmission's NAC and is an
LDU1, LDU2, TDU or TDULC; otherwise it is dropped and the pipeline waits
for a real sync. At most 2 syncs in a row are coasted. A terminator, a
NAC change, or any unit that is not voice ends the transmission, so the
control channel never coasts. A failed NID inside a transmission is
assumed to be an LDU, so the next sync is still expected.

On the rush-hour capture the four weak channels missed 55 LDUs before
#156 and 23 after; the control channel decodes the same TSBKs.

### 4. Status Symbol Deinterleaving

**File:** `p25/status.rs` — `StatusDeinterleaver`

After frame sync, the demodulator produces a continuous dibit stream. The P25 air interface inserts a status symbol every 35 data symbols (at every 36th position from the start of the frame sync).

The `StatusDeinterleaver` counts positions modulo 36, separating data dibits from status dibits. Status symbols convey inbound/outbound busy/idle state but are not used for control channel decoding.

### 5. Network Identifier (NID) Decode

**Files:** `p25/nid.rs`, `p25/bch.rs`

The first 32 data dibits after frame sync form the 64-bit NID word:

```
Bit 63                                          Bit 0
┌─────────────────────────────────────────────┬──┐
│         63-bit BCH(63,16,23) codeword       │P │
│                                             │  │
│  ┌──────────────┬────────┬─────────────┐    │  │
│  │ NAC (12 bit) │DUID(4) │ Parity (47) │    │  │
│  │ bits 62-51   │50-47   │ bits 46-0   │    │  │
│  └──────────────┴────────┴─────────────┘    │  │
└─────────────────────────────────────────────┴──┘
```

**BCH(63,16,23) Error Correction:**

The BCH code protects the 16 data bits (NAC + DUID) with 47 parity bits, correcting up to 11 bit errors in the 63-bit codeword. This is essential for CQPSK simulcast systems where multipath interference causes elevated bit error rates.

| Step | Algorithm | File |
|---|---|---|
| Syndrome computation | Evaluate at α¹..α²² over GF(2⁶) | `bch.rs` |
| Error locator | Berlekamp-Massey | `bch.rs` |
| Root finding | Chien search | `bch.rs` |
| Error correction | Flip bits at located positions | `bch.rs` |

GF(2⁶) uses primitive polynomial x⁶ + x + 1. Lookup tables (EXP[126], LOG[64]) are computed at compile time.

**The P bit** (bit 0) is not a parity over the word: TIA-102.BAAA-B
§7.5.1 Table 18 fixes it per DUID (0 for HDU, TDU, PDU and TDULC; 1 for
LDU1 and LDU2; the TSDU is not in Table 18). BCH decoding ignores it. It
counts as one more bit in the distances below, where Table 18 defines it.

**Voice channel NAC lock and candidate decoding (#157):**

The receiver learns what its channel is from the first *clean* NID: one
BCH decodes with at most 4 bit errors, P included (BCH brings a random
word that close to a codeword with probability 4.5e-9, against 5.5e-3
within its full 11). A clean TSDU makes it a control channel, and nothing
below ever applies to it. A clean HDU, LDU1, LDU2, TDU or TDULC makes it a
voice channel locked to that NAC (never to $F7E or $F7F, which are
receiver settings and never transmitted; TIA-102.BAAD-B §2.5). Then:

- **NAC gate.** A NID that BCH decodes to another NAC is rejected. On
  the rush-hour capture such NIDs are 0x7F0 to 0x7F3: the BCH code is
  cyclic, and a NID read one dibit late decodes to the locked NAC's
  codeword shifted by two bits (LDU1 → 0x7F1, LDU2 → 0x7F2, TDULC →
  0x7F3, TDU → 0x7F0 as a PDU). The data unit behind such a NID is
  misaligned by a symbol: its voice frames decoded with 12 to 15 errors
  each, and were emitted under NAC 0x7F1 or 0x7F2.
- **Candidates.** A NID that BCH cannot correct is compared with the
  words for the locked NAC and the DUIDs a call can continue with: LDU1,
  LDU2, TDU and TDULC. The nearest is taken if it is within 16 bits,
  every other codeword with that NAC (all 16 DUIDs) is at least 4 bits
  further away, and no codeword with another NAC (all 65,536 codewords
  are searched) is nearer; otherwise the NID is rejected. A tie with
  another NAC goes to the locked one. A NID that BCH decodes to another
  NAC is not compared: it is nearer that codeword (at most 11 bits) than
  any of the channel's (at least 12), and when it was tried, it turned a
  one-dibit-late LDU2 into an LDU of misaligned frames.

A random word passes the candidate test with probability about 8e-5;
on a locked channel, BCH alone accepted 5.5e-3 of random words (any NAC)
before the gate. A transmitted NID is taken for the wrong DUID only if 14
or more of its errors fall where two codewords differ; in simulation
none was, from 12 to 20 errors. Of the NIDs BCH cannot correct, 100% are
recovered with 12 errors, 94% with 14 and 33% with 16. Another system's
call NID with 12 to 16 errors is accepted about 8e-5 of the time (6e-4
before the other-NAC check). Asking for 4 bits of margin against every
NAC, as for the DUIDs, would leave the candidates almost useless: some
one of the 65,536 codewords is nearly always within 17 bits of a word
with 14 errors, so recovery would fall to 47% at 12 errors and to none
from 14 errors up. Even the 1-bit margin cost 3 genuine LDUs on each of
RUSH and RUSH1M and removed no wrong data. Words BCH corrects with the
locked NAC are accepted as before (t = 11 is kept on purpose: d419cc7).

On the rush-hour capture (304 s) the candidates recover 15 LDUs and 16
TDULCs, at 12 to 16 bits. In 14 of the LDUs the link control or
encryption sync and the low-speed data decode, so the DUID is right, and
the frames are mostly clean (the fade that broke the NID often costs
frame 1 too); every recovered GRP_V_CH_USR names its call's talkgroup.
The 15th, the last LDU1 before a call's TDULCs, decodes as garbage
(frames, link control and low-speed data), most likely because the
transmitter cut it short; BCH-decoded LDUs at call ends do the same. 12 of the 16 TDULCs carry a link
control word that passes Reed-Solomon; the other 4 emit no line. The gate
drops 7 LDUs read one dibit late (63 frames of 12 to 15 errors). Voice
frames 59,071 → 59,143; the weak four's impaired frames 7.27% → 6.64%
(measured after the low-speed data fix, which had moved them from
7.34%), their missed LDUs 23 → 18; the control channel is unchanged.
The other-NAC check, added in review, gives up one of the 12 TDULC link
control words (see the history below).

**NID Integrity Policy** (`NidIntegrityPolicy`):
- **Strict** (default): Reject NIDs that neither BCH nor the candidates
  decode, and (on a voice channel) NIDs with another NAC. The receiver
  skips the data unit.
- **Permissive**: Accept NIDs with BCH failure, log a warning. No NAC
  lock, gate or candidates. For debugging noisy channels.

### 6. TSBK Decode (DUID 0x7)

**Files:** `p25/interleave.rs`, `p25/trellis.rs`, `p25/crc.rs`, `p25/tsbk.rs`

Each TSDU (Trunking Signaling Data Unit) contains one or more TSBKs, each 96 coded dibits:

```
96 coded dibits (from air)
    │
    ▼
Deinterleave ────► Reverse the 96-dibit interleaving pattern
    │               (consts::DEINTERLEAVE table, 4 × 26 structure)
    ▼
Trellis Decode ──► 1/2 rate trellis code, Viterbi-like decoder
    │               49 input dibit pairs → 48 data dibits + flush
    │               Constellation mapping to state transitions
    ▼
96 data bits (48 dibits = 12 bytes)
    │
    ▼
CRC-16 Check ───► CCITT CRC-16 over first 10 bytes
    │               Bytes 10-11 carry the CRC value
    ▼
Parse Header ───► Octet 0: last block (b7), protected (b6),
    │               6-bit opcode (b5-0) (TIA-102.AABC-E §2.1)
    │               Octet 1: MFID; octets 2-9: the arguments
    ▼
TsbkPayload enum
```

**Supported TSBK opcodes** (`p25/tsbk.rs`), standard MFID ($00/$01;
treating $01 like $00 is not backed by AABC-E §2.1, which assumes $00).
Names are the TIA-102.AABC-E aliases; layouts are the AABC-E figures,
checked on SRRCS traffic (#118, #183):

| Opcode | JSON name | Key Fields |
|---|---|---|
| 0x00 | GRP_V_CH_GRANT | service options, channel, talkgroup, source |
| 0x02 | GRP_V_CH_GRANT_UPDT | channel_a, talkgroup_a, channel_b, talkgroup_b |
| 0x03 | GRP_V_CH_GRANT_UPDT_EXP | service options, transmit_channel (T), receive_channel (R), talkgroup |
| 0x04 | UU_V_CH_GRANT | channel, target, source (no service options; not followed, see below) |
| 0x05 | UU_ANS_REQ | service options, target, source |
| 0x06 | UU_V_CH_GRANT_UPDT | as UU_V_CH_GRANT |
| 0x08 | TELE_INT_CH_GRANT | as TELE_INT_CH_GRANT_UPDT |
| 0x09 | TELE_INT_CH_GRANT_UPDT | service options, channel, call_timer_ms (null when not provided), unit (source, or target for a PSTN-initiated call) |
| 0x14 | SN-DATA_CHN_GNT | data service options (with NSAPI), transmit_channel, receive_channel, target |
| 0x15 | SN-DATA_PAGE_REQ | data service options (with NSAPI), data_access_control, target |
| 0x16 | SN-DATA_CHN_ANN_EXP | data service options (with NSAPI), autonomous_access, requested_access, transmit_channel, receive_channel, data_access_control |
| 0x1D | RAD_MON_CMD | transmit_time_s, silent, transmit_multiplier, source (monitoring), target (monitored) |
| 0x1F | CALL_ALRT | target, source |
| 0x20 | ACK_RSP_FNE | service_type (emergency_alarm when $27), source or wacn/system_id (null when AIV = 0), target |
| 0x21 | QUE_RSP | as DENY_RSP, plus queue_time_s (telephone services) |
| 0x24 | EXT_FNCT_CMD | class, operand, function (RADIO_CHECK, RADIO_INHIBIT, ... or null), arguments, target |
| 0x27 | DENY_RSP | service_type, reason, call_options and talkgroup (group service) or call_target (individual service) or raw additional, all null when AIV = 0; target |
| 0x28 | GRP_AFF_RSP | local_global, group_affiliation_value, group, target |
| 0x29 | SCCB_EXP | rfss_id, site_id, transmit_channel (T), receive_channel (R), service_class (an alternate CC) |
| 0x2A | GRP_AFF_Q | target, source |
| 0x2C | U_REG_RSP | response, system_id, source_id, source_address |
| 0x2F | U_DE_REG_ACK | wacn, system_id, source |
| 0x30 | SYNC_BCST | system_time (no zone: the time base need not be UTC), microslot, flags (US, IST, MMU, MC, VL, LTO) |
| 0x33 | IDEN_UP_TDMA | identifier, channel type (bandwidth, slots per carrier), offset, spacing, base_freq |
| 0x34 | IDEN_UP_VU | identifier, BW VU (6.25 or 12.5 kHz), offset, spacing, base_freq |
| 0x35 | TIME_DATE_ANN | UTC date, UTC time, local time offset (each only when valid) |
| 0x38 | SYS_SRV_BCST | wuid_validity (and _minutes), services_available, services_supported, request_priority_level |
| 0x39 | SCCB | rfss_id, site_id, channel_1/2, service_class_1/2 (alternate CCs) |
| 0x3A | RFSS_STS_BCST | lra, roamer_reaccess_control (R), network_active (A), system_id, rfss_id, site_id, channel (current CC), service_class |
| 0x3B | NET_STS_BCST | lra, wacn, system_id, channel, service_class |
| 0x3C | ADJ_STS_BCST | lra, conventional (C), failure (F), valid (V), network_active (A), system_id, rfss_id, site_id, channel, service_class |
| 0x3D | IDEN_UP | identifier, bw, offset, spacing, base_freq |

Trunk mode follows group grants only. Unit-to-unit (UU_V_CH_GRANT,
_UPDT) and telephone (TELE_INT_CH_GRANT, _UPDT) grants are decoded but
not followed: a call is identified by its talkgroup everywhere downstream
(call stream, wire protocol, recorder), and SRRCS sends neither kind in
any recording (#182). SCCB_EXP's Channel (T) is a control channel
candidate, as SCCB's channels are.

Not parsed, by choice: STS_UPDT (0x18), MSG_UPDT (0x1C) and LOC_REG_RSP
(0x2B) wait for a maintainer decision (CLAUDE.md, sensitive data). Until
then their arguments are withheld: each is emitted as UNKNOWN with its
opcode and no `data` (`WITHHELD_STANDARD_OPCODES` in `p25/tsbk.rs`).
RAD_MON_ENH_CMD and the extended (MBT) formats have no single-TSBK form.

Under the Motorola MFID ($90), 0x00, 0x02 and 0x03 are MOT_GRG_ADD_CMD,
MOT_GRG_CN_GRANT and MOT_GRG_CN_GRANT_UPDT. Every other (MFID, opcode)
pair is emitted as UNKNOWN with the raw payload.

A TSBK with the protected bit set (P = 1) has its opcode and arguments
encrypted; only LB, P, MFID and the CRC are clear (TIA-102.AABB-B §5.2).
It is emitted as PROTECTED with the raw opcode bits and argument bytes, and
never field-decoded, whatever the MFID.

**Service options** (AABC-E §2.3.24) are decoded on every grant that
carries them: emergency (b7), protected, i.e. encrypted (b6), duplex (b5),
packet mode (b4) and priority (b2-0: 1 lowest, 4 default, 7 highest; 0 is
reserved but emitted as sent). The SNDCP grant's and announcement's data
service options (§2.3.12) carry the NSAPI in b3-0 instead of a priority.
MOT_GRG_CN_GRANT is a Motorola message with no public layout, so its
octet 2 is emitted raw as `service_options` and not interpreted; its calls
carry no `grant_options`. (Read with the standard layout, every one on RUSH
would be $00, the reserved priority 0, so the assumption would be wrong or
meaningless.) SN-DATA_CHN_ANN_EXP's channel fields are valid only
when AA = 1 (§5.2.7), so its frequencies are null without AA.

**Time.** SYNC_BCST (§6.2.33) carries the system time to the 7.5 ms
microslot, but the standard does not make it UTC, and IST = 1 says the
system time may be unreliable (SRRCS sends IST = 1). TIME_DATE_ANN
(§6.2.27) is UTC, with validity flags per field: prefer it when a system
sends both.

### 7. Voice Frame Decode (DUID 0x5, 0xA)

**Files:** `p25/voice/frame_group.rs`, `p25/voice/frame.rs`, `p25/voice/control.rs`, `p25/voice/crypto.rs`, `p25/coding/`

LDU1 and LDU2 each contain 9 IMBE voice frames (88 bits each) plus interleaved link/crypto control data:

```
LDU1 (DUID 0x5):
    9 × IMBE frames (each 88 bits = 7 chunks + error bits)
    + Link Control word (72 bits, RS + Hamming coded, 6 extra pieces)
    + Low-speed data (16 bits, cyclic coded)

LDU2 (DUID 0xA):
    9 × IMBE frames (same structure)
    + Crypto Control word (96 bits, RS + Hamming coded, 6 extra pieces)
    + Low-speed data (16 bits)
```

**Error correction:**

| FEC Code | Application |
|---|---|
| Golay(23,12) | IMBE chunks u_0 to u_3 |
| Hamming(15,11) | IMBE chunks u_4 to u_6 |
| Hamming(10,6,3) | Each hexbit of the extra pieces (LDU1 and LDU2) |
| Golay(18,6,8) | Each hexbit of the voice header (HDU) |
| Reed-Solomon(24,12,13) | Link Control (LDU1) |
| Reed-Solomon(24,16,9) | Crypto Control (LDU2) |
| Reed-Solomon(36,20,17) | Voice header (HDU) |
| Cyclic(16,8,5) | Low-speed data |

The low-speed data between voice frames 8 and 9 is two cyclic code words
(16 dibits). Both are always read before either is decoded, so a failed
word cannot leave voice frame 9 eight dibits early (it then decoded, as
Golay and Hamming are perfect codes, into a frame with 14 or 15 errors).

**The end-of-transmission fill reaches the extra pieces (#227).**
SRRCS sends the 10-bit word `0x026` in place of a hexbit it marks as
erased. That word is within one bit of no Hamming (10,6,3) codeword, so
the decoder erases it too. Most of these words come in an erased tail:
whole extra pieces of `0x026` from some piece to the end of the LDU.
Every erased tail was in the last LDU before a terminator, and came with
the `FC0` fill (#221,
[QUALITY.md](QUALITY.md#the-end-of-transmission-fill-221)) from the
voice frame just after the first filled piece. The fill starts at voice
frame 4 or 7, so the tail is pieces 2 to 6 (20 erasures) or pieces 5
and 6 (8 erasures, the last 8 parity hexbits). The low-speed data of
such an LDU fails too. The converse does not hold: `FC0` voice in a
final LDU does not by itself mean filled pieces. RUSH has two final
LDUs, both before a TDU, with `FC0` frames and no erased tail.

In LDU1, 8 erasures are the whole RS (24,12,13) erasure budget, so the
link control decodes only if the other 16 hexbits are error-free; 20
never decode. In LDU2 the 8 erasures are all of RS (24,16,9)'s parity,
so the encryption sync is refused: nothing would be left to check it.

The pattern is consistent with how the fixed station interface carries
these fields (TIA-102.BAHA §8.4.2.1.2 to §8.4.2.1.3). The four hexbits
of extra piece k − 2 travel with CAI voice frame k (3 to 8), each with
an error status in which 2 means erasure. The low-speed data travels
with frame 9, also with an erasure status. A transmitter that fills
the records from frame k on would send `FC0` voice from frame k, erased
hexbits in pieces k − 2 to 6, and an erased low-speed data word, which
is what we see. The same reading explains the single `0x026` words in
the middle of transmissions (below). That fits the evidence; it is not
a known fact about SRRCS's equipment.

The erased tails are the transmitter, not a framing or deinterleaving
loss. Measured with a debug-only trace of every LDU (aggregate counts,
main d981dc2):

| Recording | LDUs | Erased tail: pieces 5-6 / 2-6 / other | Next unit a terminator | Raw word `0x026` |
|---|---|---|---|---|
| RUSH | 6,588 | 28 / 25 / 3 | 56 of 56 (55 TDULC) | 187 of 187 pieces |
| RUSH1M | 1,777 | 4 / 3 / 0 | 7 of 7 | 23 of 23 |
| OLD | 1,292 | 9 / 8 / 0 | 17 of 17 | 58 of 58 |

- Every such LDU is complete: its 864 symbols were received and the
  terminator's frame sync came exactly 864 symbols after its own.
- Its status symbols are all valid outbound values (1,288 of 1,288 on
  RUSH).
- The filled pieces' symbols are as clean as the rest of the LDU (mean
  squared level error 0.008 on RUSH, against 0.015 on its other pieces).
  On RUSH and OLD the pieces before a tail from piece 2 or 5 decode with
  no errors. One RUSH1M LDU1 filled from piece 5 also has an RF erasure
  in piece 3, so its link control is rightly lost (9 erasures).
- The three "other" tails on RUSH start at piece 3 or 6: a noise-damaged
  fill frame or `0x026` word (#225) moved the edge the trace sees.
- Outside the tails, `0x026` also appears on single hexbits. On RUSH,
  15 of the 271 scattered erased words are `0x026`, in 8 LDUs, 7 of them
  in the middle of a transmission and 4 with no fill frame at all. Their
  pieces' mean squared level error is 0.05: these too are the
  transmitter's erasures, not RF loss. RUSH1M has one more (level error
  0.00), OLD none. The other 256 scattered erased words on RUSH are RF
  errors, in pieces with a mean squared level error of about 0.3.
- Fill in the middle of a transmission (#224) has no erased tail: of
  the 10 such LDUs on RUSH, 7 carry no `0x026` word and 3 a few,
  scattered.

So the decoder is right to erase these words. The 16 link control lines
that RS erasure decoding (#170) recovered on RUSH are the LDU1s filled
from piece 5.

### 8. IMBE Vocoder

**File:** `vocoder/decode.rs` — `ImbeDecoder`

Decodes 88-bit IMBE voice frames to 160 samples of 8 kHz PCM audio (20ms per frame). The vocoder is a multi-band excitation model:

```
88-bit IMBE frame
    │
    ▼
Bit Unpacking ───► Extract pitch, gain, spectral params
    │
    ▼
Spectral Decode ─► Reconstruct spectral amplitudes from
    │               log-area ratios and prediction
    ▼
Enhancement ─────► Spectral enhancement for clarity
    │
    ▼
Voiced Synthesis ► Pitch-synchronous harmonic oscillators
    + Unvoiced ──── White noise shaped by spectral envelope
    │
    ▼
Overlap-Add ─────► Window and combine voiced + unvoiced
    │
    ▼
160 PCM samples @ 8 kHz (20ms)
```

The vocoder follows TIA-102.BABA-A, including its repeat and mute rules,
and knows nothing of any system. Playback (`output/playback.rs`) feeds it
the received frames, except the transmitter's end-of-transmission fill
(`p25/voice/frame.rs`, `TRANSMITTER_FILL_VECTORS`, #221): those frames
are fed as the IMBE silence frame `040CFD7BFB7DF27B3D9E44`, so the last
speech frame fades out instead of being repeated. See
[QUALITY.md](QUALITY.md#the-end-of-transmission-fill-221).

### 9. Frequency Resolution

**File:** `p25/ident.rs` — `IdentTable`

Channel numbers in TSBKs are 16-bit values encoding an identifier (4 bits) and channel number (12 bits). The `IdentTable` maps identifiers to frequency parameters from `IDEN_UP_TDMA` / `IDEN_UP_VU` / `IDEN_UP` messages (TIA-102.AABC-E §2.3.9):

```
frequency = base_frequency + channel_spacing × ⌊channel_number / slots_per_carrier⌋
slot      = channel_number mod slots_per_carrier
```

`slots_per_carrier` is 1 for `IDEN_UP` and `IDEN_UP_VU`, and comes from the
Channel Type of an `IDEN_UP_TDMA` (§2.3.40: 1, 2 or 4; a reserved type makes
the identifier unusable). This is the downlink, the frequency we listen to.
The transmit offset gives only the subscriber's uplink
(`frequency + transmit_offset`); we never tune it.

In an explicit channel pair, Channel (T) is the FNE transmit, the channel
to follow, and Channel (R) is the FNE receive (the uplink). Channel (R) =
$FFFF means implicit pairing: the uplink is Channel (T)'s frequency plus
its identifier's transmit offset. Voice grants on TDMA identifiers are not
followed, as Phase 2 voice is not decoded.

### 10. JSON Serialization

**File:** `output/json.rs` — `to_json_line()`

Every decoded TSBK and voice event is serialized to a single JSON line on stdout. The `IdentTable` is consulted to resolve channel numbers to frequencies (in MHz). If the identifier hasn't been seen yet, the `frequency` field is `null`.

---

## Wideband Trunking Architecture

**Files:** `decode/trunked.rs` (the loop), `decode/cc_follow.rs` (`CcFollower`), `channel_manager.rs` (`ChannelManager`), `call_stream.rs` (`CallStream`), `output/` and `crates/p25/src/serve*` (sinks)

The `p25 trunk` command uses a single wideband IQ stream to decode both the control channel and every active voice channel at once:

```
Wideband IQ @ input sample rate (e.g. 6 MS/s, covering 851.05–853.90 MHz)
    │
    ▼
    Channelizer: one FFT per block (4.5 ms at 6 MS/s), on the main thread;
    each channel's tap turns the block into that channel's 24 kHz IF
    │
    ├──► Control channel: tap(cc offset) ──► ChannelPipeline ──► TSBKs
    │        ▲                                                     │
    │        │ CcFollower: on loss, probe each candidate for 1 s;  │
    │        │ confirm NAC / SysID / site; rebuild pipeline + tap. │
    │        │ Candidates: --frequency (repeatable), RFSS_STS,     │
    │        └─ SCCB alternates. No hardware retune.               │
    │                                                              ▼
    │                                     grants (GRP_V_CH_GRANT, _UPDT, MOT_GRG_*)
    │                                                              │
    │        ChannelManager: spawn a thread per granted frequency ◄┘
    │        (--max-voices caps them; drops are counted and reported)
    │
    ├──► Voice thread 1: IF of tap(offset) ──► ChannelPipeline ──► IMBE ──┐
    ├──► Voice thread 2: IF of tap(offset) ──► ChannelPipeline ──► IMBE ──┤
    └──► Voice thread N: IF of tap(offset) ──► ChannelPipeline ──► IMBE ──┤
                                                                          │
         Each thread gets its IF one block at a time (109 IF samples at   │
         6 MS/s, 121 at 2.4 MS/s); a new channel starts with the block    │
         its grant was decoded in. Regular-file input is lossless (the    │
         reader waits); live input, a FIFO or a pipe drops blocks when a  │
         thread lags, and counts them.                                    │
                                                                    ▼
    Events released in sample order (sync watermarks; a bounded reorder
    buffer otherwise), so output is deterministic for regular-file input
                                    │
                                    ▼
    CallStream: grants + voice → call start · audio · update · end
    (source from grants and LDU1 link control; quality per call and channel)
                                    │
           ┌────────────────────────┼─────────────────────────┐
           ▼                        ▼                         ▼
    JSON lines (stdout)      wire feed: --serve (TCP),  call recorder
    → p25 monitor, jq        --web /wire (WebSocket)    (--output-dir)
                             → p25 listen, web clients

Each voice channel:
  - A channelizer tap at the channel's offset makes its IF on the main
    thread; once the LO error is known the offset includes ppm × f and
    the AFC starts settled at 0 Hz, otherwise the pipeline acquires its
    carrier cold (#162)
  - Independent ChannelPipeline (demod + protocol) on its own thread
  - IMBE vocoder decodes voice frames
  - Expires once both the last grant and the last voice are older than
    call_timeout, or soon after the grant if no carrier ever appears.
    (A TDU ends the call in CallStream; the channel may carry the next one.)
```

### Call processors (#176)

**Files:** `call_processor/mod.rs` (`CallProcessor`), `call_processor/clear_the_air.rs`

A call processor is a plug-in shown every call event (start, 20 ms audio
blocks, updates, end) as it is delivered, with the stream time (wideband
samples over the sample rate, the clock patches and study logs use too,
never the wall clock), and ticked at every channelizer block so a state
can end when nothing arrives. It only observes: it cannot change a call
or its audio. What it reports is printed as JSON lines and sent to the
servers like patch events. Encrypted calls carry no audio here either.

The one processor, `ClearTheAirDetector`, runs whenever audio is decoded.
It recognises the console's clear-the-air beep, measured on SRRCS as a
call of its own (27 frames, 0.54 s) holding one steady 688.2 Hz tone
for 470 ms, sent every 10 s while the talkgroup is idle, with nothing in
the grant to mark it.

- **Block.** Each 20 ms block is Hann-windowed and its spectrum sampled
  every 10 Hz around the tone (Goertzel). A block is tone when the
  spectrum's peak is within ±20 Hz of 688.2 Hz (on the 10 Hz grid, so in
  effect about ±25 Hz, 664 to 713 Hz) and at least 60% of the block's
  energy, 0 to 4 kHz, lies within ±40 Hz of it (a pure tone gives 82.5%).
- **Call.** A call is a beep when it has at most 36 blocks (four LDUs),
  at least 14 tone blocks (so a beep that lost one of its three LDUs
  still counts), and tone in at least 80% of its non-silent blocks. A
  page or alert tone of a second or more is too long.
- **Alert.** A talkgroup's first beep starts its alert
  (`clear_the_air_started`), so a single beep is reported as an alert.
  The alert ends (`clear_the_air_ended`) after 25 s with no beep and no
  call in progress on the talkgroup, enough for one lost beep, or when
  the decoder stops.
- **Limits.** Only calls the decoder announces count: a beep on a channel
  outside the capture's passband is not heard, and a call there does not
  hold the alert open.

Beep calls stay ordinary calls.

---

## Control Channel Search (`p25 find`, #134)

**File:** `decode/find.rs`

`p25 find` reads one capture's band, without retuning, in three steps:

1. **Screen.** The first second is averaged into a Hann-windowed power
   spectrum (bins of at most 1 kHz). A 6.25 kHz raster channel inside the
   usable band (#168) is a candidate when its power over ±4 kHz is 6 dB
   over the band's median bin and its power over ±2 kHz is a peak against
   both raster neighbours. The narrow peak window keeps a channel 12.5 kHz
   from a stronger one: over ±4 kHz the raster point between them collects
   both carriers' edges. The three bins on 0 Hz are left out, as the
   channelizer's DC blocker (#169) removes what lands there.
2. **Listen.** Each candidate gets a channelizer tap and two production
   control channel pipelines (CQPSK and C4FM) for 4 s, or 2 s if neither
   decodes a TSBK. At most 24 listen at once. The scan stops once every
   candidate is judged (60 s at most).
3. **Judge.** At least 20 CRC-valid TSBKs; TSDUs and PDUs (AABB-B §4.2)
   more than half the decoded data units; one site in the RFSS_STS_BCSTs
   and NET_STS_BCSTs. The CQPSK receiver's settled carrier offset must be
   within half a raster step (3.125 kHz): further out its AFC pulled in a
   carrier that belongs to another raster channel. The frequency reported
   is the site's Primary control channel from its RFSS_STS_BCST
   (AABC-E §6.2.15.1) when that lies within four raster steps (25 kHz) of
   where the carrier was heard, so a radio with a frequency error still
   reports the true channel and logs the error; otherwise the raster
   channel. Channels of one site within 12.5 kHz of each other are one
   transmitter heard twice, and only the one with more TSBKs is kept.

On the recordings the carrier offsets of the found channels are 0.35 to
0.64 kHz, and every found channel is the raster channel listened to.

---

## Data Types Through the Pipeline

| Stage | Type | Width |
|---|---|---|
| IQ source | `Complex<f32>` | 8 bytes/sample |
| After decimation | `Complex<f32>` | 8 bytes/sample |
| After demod | `f32` (baseband) | 4 bytes/sample |
| After slicer | `Dibit` (0-3) | 1 byte (2 bits used) |
| After status strip | `Dibit` | 1 byte |
| NID word | `u64` | 8 bytes |
| TSBK raw | `[u8; 12]` | 12 bytes |
| TSBK parsed | `Tsbk` struct | Variable |
| IMBE frame | 88 bits | 11 bytes |
| PCM audio | `[f32; 160]` | 640 bytes (20ms) |
| JSON output | UTF-8 string | Variable |

---

## Key Constants

| Constant | Value | Source |
|---|---|---|
| Symbol rate | 4800 baud | TIA-102.BAAA |
| Channel rate (IF) | 24 kHz (5 samples/symbol) | `pipeline.rs` |
| Channel bandwidth | 12.5 kHz | TIA-102 |
| Filter cutoff | 6250 Hz | `pipeline.rs` |
| Frame sync pattern | `0x5575F5FF77FF` (48 bits) | TIA-102.BAAA |
| Sync threshold | ≤ 6 of 48 bits (CQPSK), ≤ 3 (C4FM) | `dsp/sync.rs` |
| Flywheel | coast ≤ 2 missed syncs, LDU 864 / HDU 396 symbols | `dsp/sync.rs` |
| NID length | 32 dibits (64 bits) | TIA-102.BAAA |
| BCH code | (63,16,23), t=11 | TIA-102.BAAA |
| TSBK coded length | 96 dibits | TIA-102.AABF |
| TSBK data length | 96 bits (12 bytes) | TIA-102.AABF |
| CRC polynomial | CRC-16-CCITT | TIA-102.AABF |
| IMBE frame | 88 bits → 160 PCM samples | TIA-102.BACA |
| Audio rate | 8000 Hz | TIA-102.BACA |
| Max decimation/stage | 10x | `pipeline.rs` |

---

## Gold Baseline History

Each intended change to the decode re-measures the gold baselines and
explains every difference ([TUNING.md](TUNING.md) shows how to compare two
decodes). The tests keep only the current values and
the last change. Earlier accounts are kept here.

### Rush-hour capture (`tests/rush_hour_gold.rs`)

The first baseline was measured on feat/measure-round (2026-12-17) and was
byte-identical to the epic/live-sdr build's output on the CF32 conversion
of the capture (md5 f83589e142a3ea34cad512f19745b554).

- **#146 (complete Golay (23,12) decoder):** 557 voice frames that the
  old decoder dropped as uncorrectable now decode (56,435 → 56,992), with
  557 more lines. Every frame decoded before is unchanged and every other
  line is identical.
- **#155 (CQPSK receive filter):** voice frames 56,992 → 58,720 (+1,728).
  By channel: the weak four +1,485, 853.6125 +144, 852.6875 +54 (a new
  call, TG 3277), 851.85 +27 (a new 9-frame call, TG 3671, and 18 lost
  frames recovered), 851.8 +9 (an LDU at a call edge: frames expected
  2,097 → 2,106) and 852.3 +9 (lost 9 → 0). In all, 1,368 frames that
  were lost inside calls now decode, 297 more sit at call edges (which
  `lost` does not count) and 63 are in the two new calls. Calls 329 →
  331. 851.8 and 852.3 are good channels, and both improved. No good
  channel's impaired share rose by more than 0.3 points (the most was
  852.6875, 0.33% → 0.49%). The control channel loses no TSBK and gains
  two whole TSDUs (6 TSBKs): one at the start, where it acquires earlier
  (an IDEN_UP that also resolves the frequency fields of 24 earlier
  control channel lines; the #155 commit message says 23), and one
  mid-run. Lines 91,026 → 93,495.
- **#156 (frame sync tolerance and the LDU flywheel):** voice frames
  58,720 → 59,071 (+351): 306 frames lost inside calls now decode and 45
  more sit at call edges. By channel: 853.1625 +126, 852.7375 +90,
  851.825 +72, 851.625 +45, 851.85 +9 and 853.6125 +9. No other channel
  changes. The weak four's missed LDUs fall 55 → 23. The new lines are
  those frames, the link control (+44), the low-speed data (+38), the
  encryption sync (+19) and one header word of the recovered LDUs and
  HDU. One of the link control words is a TDULC on 853.8 between two
  calls (MFID 0x90, opcode 0x05). No line is removed, and no recovered
  GRP_V_CH_USR names a talkgroup other than its call's. The control
  channel is unchanged (12,147 TSBK lines). Lines 93,495 → 93,948.
- **Low-speed data fix:** voice frame 9 no longer starts eight dibits
  early when the first LSD code word fails. 72 frame 9s change in place,
  so only the digest moves: 8 go from 14 or 15 errors to fewer than 10,
  and 63 of the other 64 sit in LDUs whose other frames are noisy too
  (most at a call's end). The weak four's impaired share moves from
  7.34% to 7.27%.
- **#157 (NAC lock and NID candidates):** voice frames 59,071 → 59,143
  (+72), lines 93,948 → 94,053 (+105). The candidates recover 15 LDUs
  (+135 frames, with their link control, encryption sync and low-speed
  data) and 12 TDULC link control words: 851.625 +54, 851.825 +36,
  852.7375 +27, 853.1625 +9, 853.6125 +9. The NAC gate drops 7 LDUs read
  one dibit late (63 frames of 12 to 15 errors that were emitted under
  NAC 0x7F1 or 0x7F2): 851.625 −36, 851.825 −18, 853.6125 −9. Calls,
  talkgroups and the control channel are unchanged. The weak four:
  impaired 7.27% → 6.64%, missed LDUs 23 → 18.
- **Review of the CQPSK receiver round (other-NAC check):** one TDULC link
  control word recovered by #157 (CALL_TERM on 851.825, TG 3585) now has
  another NAC's codeword nearer than its call NID, so it is rejected.
  Lines 94,053 → 94,052. Voice frames, calls, every quality figure but
  that call's measured symbols (9,448 → 9,481, as the data units framed
  after the rejected NID differ), and the control channel are unchanged.
  On RUSH1M the same check drops one LDU1 on 851.675 (TG 4059: 9 frames,
  its link control and low-speed data) and one TDULC link control word.

- **#165 (receive filter matched to the measured on-air pulse):** voice
  frames 59,143 → 59,278 (+135), all on channels that were impaired:
  851.625 +54, 851.825 +27, 852.7375 +27, 853.1625 +9 (the weak four:
  impaired 6.64% → 3.45%, LDUs missed 18 → 5) and 853.6125 +18 (2.93% →
  1.84%; one more LDU found, frames expected +9). No channel loses a
  frame; all voice channels together go from 1.97% to 1.23% impaired.
  The recovered LDUs add 73 link control, 6 encryption sync and 16
  low-speed data lines. The control channel gains one TSBK (an
  RFSS_STS_BCST) and loses none: 12,147 → 12,148. Calls (331),
  talkgroups (42) and voice frequencies (23) are unchanged. Phase error
  drops by 1.3 to 3.2° on every channel. Lines 94,052 → 94,283.
- **Receiver round (#162, #163, #108: AFC and LO error, normalised
  Gardner with the clock seed, AGC cold start and timing gear-shift,
  first-order Costas with a clipped detector):** voice frames 59,278 →
  59,296 (+18), all on weak channels: 851.825 +9 (LDUs missed 1 → 0) and
  853.1625 +9 (2 → 1). The weak four's impaired share falls 3.45% →
  2.03% (851.625 2.43 → 0.99, 851.825 5.05 → 2.64, 852.7375 4.62 → 3.20,
  853.1625 2.81 → 2.43) and 853.6125's 1.84% → 1.34%. Every other channel
  keeps its frames and impaired share; phase error falls 0.1 to 0.9° on
  all but 852.25. No channel loses a frame. The new lines are 38 link
  control, 12 encryption sync, 2 low-speed data and 1 header. The control
  channel gains 3 TSBKs at the start (12,148 → 12,151) and loses none.
  Calls, talkgroups and voice frequencies are unchanged. Lines 94,283 →
  94,357. 851.625 now measures 0.99% impaired, so the test tells the
  weak channels from the good ones by phase error and SNR only.
  On RUSH1M (no gold test) against main: voice frames 15,964 → 16,027
  (+63), the weak four's impaired share 8.48% → 2.84% (LDUs missed
  8 → 2), the good channels' 0.75% → 0.34% (1 → 0), and 2,415 → 2,418
  TSBKs (one TSDU more at the start), none missing, moved or changed.
  The loops alone (Track T, before the AFC was merged) decoded 16,036:
  the integrated receiver misses one LDU of a call on 852.7375 MHz
  (TG 3975, 9 frames) at a sync loss, where every other channel and
  call keeps its frames. The round's A/B build with AFC tracking off
  decodes that LDU (16,036 frames), so the loss is the AFC's tracking on
  this weak simulcast channel, as the AFC track alone already showed
  there (two LDUs lost to NID-failed coasts).
- **#145 (FFT channelizer):** voice frames (59,296), calls (331),
  talkgroups, voice frequencies and every TSBK (12,151, in order and
  unchanged) are the same. 40 link control lines are new, all at the start
  of calls (35 GRP_V_CH_USR naming the call's own talkgroup, 5
  UNT_ANS_REQ), on 19 channels: a channel now starts with the block its
  grant was decoded in, up to 4.5 ms before the grant, where the DDC
  started at the grant. 25 voice frames on weak channels change in place
  (851.625 7, 851.825 11, 851.85 1, 852.7375 3, 853.1625 3; 157 → 154 bit
  errors in all), because each channel's IF is now sampled at fixed
  instants; 851.825's impaired share moves 2.64% → 2.68%. Lines 94,357 →
  94,397. On RUSH1M: the same frames, calls and TSBKs, 5 new GRP_V_CH_USR
  lines and 5 frames changed in place. On OLD: the same frames, calls and
  TSBKs, 4 new link control lines and 4 frames changed in place (851.85).
  The control channel recording decodes the same 1,226 TSBKs (CQPSK); its
  quality line counts 14 fewer symbols (136,983 → 136,969), as the
  input's last partial block (up to 5 ms) is not filtered. Under C4FM it
  gives 785 TSBK lines instead of 741, 38 of the old ones missing: a C4FM
  decode of this CQPSK recording depends on where its first IF sample
  falls. Main's DDC with 99 zero samples put before the recording (so
  its IF falls on the channelizer's instants) decodes the identical
  sequence, 785 TSBK lines in order (`tools/score.py`: none missing,
  moved, extra or changed), where 1 or 2 zero samples change almost
  nothing and a 1 Hz NCO offset changes nothing: the C4FM chain is
  sensitive to its timing phase, about 5% of its TSBKs flipping for
  1/500 of a symbol, which is a C4FM issue, not the channelizer's.
  The FFTs pick SIMD kernels for the CPU at run time, so the gold digest
  is that of an x86_64 host with AVX and FMA; another CPU may differ in
  a few marginal frames.
  Wall time on RUSH (idle machine, `--max-voices 0`): 104.3 s → 26.2 s
  (11.6× real time), user CPU 579 s → 29 s; RUSH1M 21.3 s → 5.5 s.
- **Receiver round, review fixes (4800 Hz alias resolution, 4096-sample
  IQ batches, per-sample trims in the trunked decoder):** the output is
  byte-identical on RUSH, RUSH1M, OLD and the control channel recording
  (CQPSK and C4FM); the change shows only on receivers more than 2.4 kHz
  off (the table under carrier recovery). User CPU on OLD, four ABBA
  pairs: main 44.6 s, this round 32.9 s (−26%), system 12 s → 3 s.
- **#180, #181 (AABC-E protocol fields):** the decode is unchanged
  (voice frames, calls, TSBK lines and lines are the same, and every TSBK
  is in its old place); 3,637 TSBK lines gain or correct fields. IDEN_UP_TDMA
  gains its Channel Type (all %0011, 2-slot); SNDCP grants and
  announcements gain their data service options (all 662 announcements
  raw 0) and, with AA = 1, resolve Channel (R) = $FFFF to the implicit
  uplink instead of null; grants gain the named service options (22
  GRP_V_CH_GRANT encrypted, all TG 947, none emergency); SYNC_BCST drops
  the "Z" and gains its flags (all IST = 1); ACK_RSP_FNE gains
  emergency_alarm (none). No TSBK is protected. The grant's encrypted
  bit matches the frames' encryption vote on every call (11 of 11).
  RUSH1M, OLD and the control channel recording (CQPSK and C4FM) change
  the same way, with no voice frame or TSBK gained or lost. tools/score.py
  says "TSBKs of A in B, in order: NO" against main, with as many
  missing as extra lines (RUSH 3,637, RUSH1M 750, OLD 2,627): its match
  key is every non-frequency field, so a line that gains fields stops
  matching. A line-by-line diff shows no key removed, no line moved, and
  no value changed other than system_time's "Z" and receive_frequency
  going from null to set.
- **#174 (supergroup patches):** the decode is unchanged (voice frames,
  calls, talkgroups, voice frequencies and all 12,151 TSBKs, in place);
  lines 94,397 → 94,407. With the patch lines and `patched_talkgroups`
  removed, the output is byte-identical. 10 lines are new: 3571 (3565,
  3571), 3705 (3705, 3707) and 3327 (3327, 3329) start within 0.6 s and
  last the whole run; 4013 (alone) runs 19.2–49.4 s and 103.6–110.5 s,
  each time ended by the first standard GRP_V_CH_GRANT of 4013. That
  grant follows unparsed 0x01/$90 TSBKs naming 4013 (probably the delete
  command) a few hundred ms after its last announcement. 6,851 lines of
  calls granted on an active supergroup gain `patched_talkgroups` (4,878
  voice_frame, 1,151 link_control, 524 data_fragment, 259 crypto_control,
  39 voice_header), and so do those calls' 42 call_quality lines.
  `tools/score.py --extends` against #180: no TSBK missing, moved, extra
  or changed.
- **#221 (end-of-transmission fill):** the default output is unchanged
  (digest, voice frames, calls, every TSBK), and so is every `--quality`
  line but `call_quality` and `channel_quality`. Those gain `fill`: 302
  frames in 71 of the 320 clear calls, 227 counted repeated before (all
  `FC0`) and 75 silence (all `D80`), move out of every figure, so
  `frames_expected` falls by 302 and no other count but repeated and
  silence changes. Clear calls' mean `mos_estimate` 3.29 → 3.47, calls
  below 3.0 69 → 32, impaired share 0.93 → 0.53%. Per voice channel
  (fill, impaired %): 851.05 11, 0.96 → 0.57; 851.2625 16, 0.61 → 0;
  851.325 13, 0.50 → 0.24; 851.3875 40, 0.92 → 0; 851.4375 11, 0.35 →
  0; 851.625 1 (silence), 0.99 unchanged; 851.65 4, 0.19 → 0; 851.8 31,
  1.14 → 0; 851.825 23, 2.68 → 2.06; 852.25 5, 0.17 → 0; 852.3 13, 0.81
  → 0.53; 852.4625 3, 0.22 → 0; 852.575 21, 0.61 → 0; 852.6875 25, 0.49
  → 0; 852.7375 4, 3.20 → 3.12; 853.1625 2, 2.43 → 2.35; 853.2625 3
  (silence), 0 unchanged; 853.6125 31, 1.34 → 0.50; 853.7125 18, 0.50 →
  0; 853.8 16, 0.31 → 0; 853.9 11, 0.44 → 0; 851.75 and 851.85 none.
  The channels left above 0 on the good side (851.05, 851.325, 852.3,
  853.6125) hold the mid-transmission `FC0` runs, which stay repeated.
  The weak four stay weak by phase error and SNR. RUSH1M moves 35
  frames (22 repeated, 13 silence) and OLD 98 (75, 23), with every other
  line identical. One figure rises: RUSH1M 853.1625's impaired share
  4.04 → 4.05%, as its only fill frame was a silence frame, so only the
  denominator fell (`fec_ber_pct` 0.73 → 0.74% likewise).
- **#170 (Reed-Solomon erasure decoding):** voice frames, calls,
  talkgroups, voice frequencies, every TSBK (in place) and every
  `--quality` line are unchanged; lines 94,407 → 94,384, all
  `link_control` and `crypto_control`. 27 ESS lines are gone, each an
  all-zero ESS (algorithm ID 0x00, an encrypted vote on a clear call)
  that the errors-only decoder made of an LDU2 whose parity hexbits, or
  nearly all of whose hexbits, failed their Hamming words and were read
  as 0; no call's encryption verdict changed. 13 link control lines are
  gone, each an all-zero LC (talkgroup 0, not the grant's) from an LDU1
  with 20 of 24 hexbits erased. 17 link control lines are new, from
  LDU1s with their last 8 hexbits (16) or 4 (1) erased: the 8
  GRP_V_CH_USR name their grant's talkgroup, 4 are GRP_V_CH_UPDT and 5
  adjacent-site broadcasts. Per frequency (MHz: ESS gone / LC gone / LC
  new): 851.05 1/0/1, 851.2625 3/0/0, 851.325 1/0/0, 851.3875 2/3/1,
  851.4375 0/1/1, 851.65 0/0/1, 851.8 1/2/3, 851.825 7/0/1, 852.25
  0/0/1, 852.3 2/0/0, 852.4625 0/0/1, 852.575 3/0/1, 852.6875 2/1/1,
  852.7375 1/1/1, 853.1625 1/0/0, 853.6125 2/2/2, 853.7125 0/2/0, 853.8
  0/1/1, 853.9 1/0/1. RUSH1M: 4 ESS and 1 LC gone (all zero), 2
  GRP_V_CH_UPDT new. OLD: 9 ESS and 3 LC gone (all zero), 5 LC new (3
  GRP_V_CH_USR naming their grant's talkgroup, 2 GRP_V_CH_UPDT), and one
  right GRP_V_CH_USR on 851.85 is lost: a word beyond both new rules
  that the old decoder reached by reading its erased hexbits as 0. The
  CC capture's output is byte-identical.
- **#224 (source erasures):** the default output is unchanged (digest,
  lines, voice frames, calls, every TSBK). Every `call_quality` and
  `channel_quality` line gains `source_erasure` (the CC captures'
  `channel_quality` line too, at 0). 50 `FC0` frames in 20
  mid-transmission runs, each directly followed by a clean frame (none
  of them the IMBE silence frame), move from `repeated` to it, with
  their 15 corrected bits each, in 4 calls: 851.05 13 frames (channel
  impaired 0.57 → 0%), 851.325 12 (0.24 → 0), 851.75 4 (0.18 → 0) and
  852.3 21 (0.53 → 0). In those calls and channels `repeated_pct`,
  `impaired_pct`, `corrected_bits_mean` and `fec_ber_pct` fall with it;
  `frames_expected` and `mos_estimate` are unchanged, as the erasures
  stay expected and still count as loss for the listener. No other count
  changes (restoring εR after a run reclassified no frame). Clear calls'
  impaired share 0.534 → 0.445%. Every channel under 5° phase error now
  reads 0.0% impaired. RUSH1M: 3 frames in 2 calls on 851.2625 (0.48 →
  0%); OLD: none, and only the new field. The fill (#221) is unchanged
  on all three: 302, 35 and 98. Limiting the terminator's proof to the
  run's part in the last LDU (#224 review) changes no output line on the
  three recordings.
- **#171 item 3 (CQPSK decisions at the fixed boundaries):** the CQPSK
  slicer decides at 0 and ±2 levels (0°, ±90°), where the Costas loop
  holds the constellation, instead of thresholds recalibrated on each
  frame sync (`sync.calibrate_slicer` and
  `sync.calibration_max_bit_errors` are gone). Calls (331), talkgroups,
  voice frequencies and all 12,151 TSBKs (in place) are unchanged. Voice
  frames 59,296 → 59,305: 851.625 +9, an LDU found mid-call (LDUs
  missed 1 → 0; lost frames 36 → 27). 474 frames change in place, all
  on channels with 6° or more of phase error (851.625 93, 851.825 101,
  851.85 18, 852.7375 128, 853.1625 110, 853.6125 24); the decode's
  FEC errors 14,496 → 13,985. Lines 94,384 → 94,403: the 9 frames, 3
  ESS more (4 gained on 851.625, 851.825 and 851.85, 1 lost on
  853.1625), 5 LSD words more (2 others change in place), one
  GRP_V_CH_USR naming its grant's talkgroup and one adjacent-site LC
  gained (852.7375, 853.1625), and one adjacent-site LC on 852.7375 now
  attributed to another call. The fill rises 302 → 311 in three calls
  whose last LDU now decodes exactly (851.825 +1 and +3, 852.7375 +5).
  Weak four impaired 1.88% → 1.62% (851.625 0.99 → 0.80, 851.825 2.06
  → 1.76, 852.7375 3.12 → 2.77, 853.1625 2.35 → 2.13); good channels
  unchanged. RUSH1M: the same frames, calls and TSBKs; 232 frames
  change in place (852.7375 143, 851.675 28, 851.625 15, 853.1625 15,
  851.825 14, 851.85 9, 853.6125 8); 6 lines more, all gained (2 ESS, 3
  LSD words, one GRP_V_CH_UPDT; 851.675 and 852.7375); 851.675 4.28% →
  2.41% and 852.7375 3.33% → 3.05% impaired, 851.625 0.98% → 1.15% (one
  frame of 610 more impaired); weak 2.84% → 2.69%, good 0.14% → 0.09%.
  OLD: see the wideband capture below; 12 lines more, all on 851.85 (9
  frames, an ESS, an LSD word and a GRP_V_CH_USR naming its grant's
  talkgroup), 199 frames changed in place (851.85 196, 853.1625 3). The
  control channel capture's output is byte-identical (CQPSK). The C4FM
  path does not use this slicer; its output is unchanged.
- **#169 (wideband DC blocker, U8 step 1/128):** the default output is
  unchanged (digest, lines, voice frames, calls, every TSBK), and with
  `--quality` one figure moves across a rounding edge: 853.8 MHz
  `idle_power_dbfs` −65.9 → −65.8 (the blocker's passband power gain 1/a
  is +2.27e-6 dB at 6 MS/s; the unrounded figure was measured at
  −65.8500004 dB on the main #169 was first measured against). The WAV's
  DC is −85 dBFS and no decoded channel sits on it (the nearest, 852.4625
  MHz, is 9.4 kHz away). Wall and CPU time stay within noise (25.2 s and
  28.2 s against main's 27.0 s and 30.3 s, one run each). RUSH1M is
  byte-identical. The wideband capture: see its section below. The
  control channel capture (centred on the CC) keeps all 1,226 TSBKs in
  both modulations, in order; only the notch shows on its quality line:
  CQPSK `evm_pct` 8.90 → 9.10, `phase_error_rms_deg` 5.1 → 5.2,
  `snr_est_db` 21.9 → 21.7, carrier offset 345.3 → 345.2 Hz; C4FM
  `evm_pct` 5.86 → 5.94, deviation error 78.6 → 79.7 Hz. That capture
  re-encoded as its dongle's bytes (DC −21 dBc, #169's acceptance case)
  keeps all 1,226 TSBKs in both modulations too, at CQPSK EVM 9.21% (main
  17.79%) and C4FM 6.12% (main 10.39%). U8 now reads about 0.03 dB quieter
  (a step of 1/128, not 1/127.5), which the AGC absorbs.
- **#183, #182 (AABC-E field meanings, eleven more TSBKs):** the decode is
  unchanged (voice frames, calls, talkgroups, voice frequencies, all
  12,151 TSBKs in place, 94,407 lines); every `--quality` line is
  byte-identical. 3,021 TSBK lines change: 735 SNDCP_DATA_CH_GRANT and
  662 SNDCP_DATA_CH_ANN_EXP are renamed SN-DATA_CHN_GNT and
  SN-DATA_CHN_ANN_EXP and nothing else changes on them; 524 ADJ_STS_BCST
  gain `lra`, `service_class` and the C/F/V/A flags; 523 RFSS_STS_BCST
  gain `lra`, `service_class`, `roamer_reaccess_control` and
  `network_active`; 523 NET_STS_BCST gain `lra`; 16 DENY_RSP decode
  octets 4–6 by service type (14 group denials gain `call_options` and
  `talkgroup`, 2 unit-to-unit denials `call_target`, and `additional`
  goes from a number to null); 30 UNKNOWN 0x2A become GRP_AFF_Q and 8
  UNKNOWN 0x15 become SN-DATA_PAGE_REQ. No other newly parsed opcode
  occurs. RUSH1M (3 GRP_AFF_Q, 9 SN-DATA_PAGE_REQ, 8 DENY_RSP), OLD (18,
  2, 4) and the CC recording (renames and status fields only) change the
  same way, with voice unchanged.
- **Withheld arguments (#182 review):** the decode is unchanged (voice
  frames, calls, all 12,151 TSBKs in place, 94,407 lines); every
  `--quality` line is byte-identical. The 116 UNKNOWN 0x2B lines (78 with
  `last_block` false, 38 true) lose `data` and nothing else; no 0x18 or
  0x1C occurs. RUSH1M (28), OLD (54) and the CC recording (48) change the
  same way and only so.
- **#183 and #182 merged onto main after #169:** the same 3,137 TSBK
  lines change on RUSH as on the branch's older base, and nothing else
  (59,305 voice frames, 94,403 lines, all 12,151 TSBKs in place; every
  non-TSBK line, `--quality` lines included, byte-identical). RUSH1M
  changes as listed above and only so.
- **#201 (fade retune of the voice channels: `gardner.gain_mu` 0.012 →
  0.003, `agc.alpha` 0.005 → 0.001; the control channel keeps both):**
  every TSBK line and the control channel's quality line are
  byte-identical to main's. Voice frames 59,305 → 59,323 (+18): 852.7375
  +9 and 853.6125 +9, an LDU found mid-call on each (LDUs missed 1 → 0 on
  both, 3 → 1 in all). The weak four's impaired share 1.62% → 1.25%
  (851.625 0.80 → 0.49, 851.825 1.76 → 1.28, 852.7375 2.77 → 2.14,
  853.1625 2.13 → 1.97), the good channels' 0.04% → 0.02% (853.6125 0.50
  → 0.17); 851.85 0.51 → 0.63% (one codeword of 792 more impaired). 490
  frames change in place, all on channels with 6° or more of phase error
  (851.625 133, 851.825 110, 852.7375 120, 853.1625 92, 853.6125 30,
  851.85 5); FEC errors 13,985 → 13,809. Calls (331), talkgroups and
  voice frequencies are unchanged. Lines 94,403 → 94,411: the 18 frames,
  an HDU found on 853.1625, and link control −11 (853.6125 +3 with its
  recovered LDU1 and a TDULC, 853.1625 +1; 852.7375 −8, 851.825 −6 and
  851.625 −1, all TDULCs repeated in hang-time runs but one CALL_TERM
  TDULC on 852.7375); low-speed data words move ±1 or 2 on 851.625,
  851.825 and 852.7375 (net 0). One end-of-transmission frame on 851.825
  that decoded as silence now decodes as the fill (fill 311 → 312,
  frames expected −1). Digest 0x81fd_9138_5610_5405. A first round that
  slowed the control channel's loops too gave the same voice lines (and
  digest 0x10d0_9381_eb65_0127: its control channel's LO estimate, which
  seeds the voice pipelines, differed in the fourth digit, and 4 TSBK
  lines sat one to four lines away among the voice lines).
  RUSH1M: TSBK lines and the control channel's quality line
  byte-identical; voice frames 16,027 → 16,045, 852.7375 +9 and 853.1625
  +9 (LDUs missed 2 → 0; 853.1625 4.05 → 1.01% impaired), weak 2.69% →
  2.33%, good unchanged at 0.09%; 213 frames change in place (852.7375
  139); FEC errors 5,041 → 5,073 (the light errors on 852.7375); lines
  24,629 → 24,646: the 18 frames, link control −3 (TDULC repeats: 851.625
  −1, 851.825 −2), ESS +3 (852.7375 +2, 853.1625 +1) and low-speed data
  words net −1 (851.625 +1, 852.7375 −3, 853.1625 +1). (The first round
  had one link control line fewer on 851.625, a GRP_V_CH_USR.) OLD: see
  the wideband capture below. The control channel capture (CQPSK and
  C4FM) and the live RTL-SDR capture (`srrcs_live.u8`, `p25 cc`) are
  byte-identical, quality lines included.

### Wideband capture (`tests/cc_follow_wideband.rs`, single frequency)

TSBKs:

- **#155:** 9,897 → 9,900. Two whole TSDUs are gained (one at the start,
  where it acquires earlier, and one mid-run), and one is lost at about
  151 s (SYNC_BCST 04:16:17.100Z with its 0x05 and RFSS_STS_BCST blocks).
  That TSDU is never framed (no CRC fails in either run, and a permissive
  NID does not bring it back), so its frame sync or NID was marginal.
- **#156:** 9,900 → 9,903. The frame sync now tolerates 6 of 48 bit
  errors, and the TSDU at about 151 s (3 TSBKs) is back. No other TSBK
  changes.
- **Receiver round (#162, #163, #108):** 9,903 → 9,906: the capture's
  first TSDU (3 TSBKs), which the cold receiver missed while its AGC and
  timing loop settled. No other TSBK changes.
- **#169 (wideband DC blocker):** unchanged (9,906, every line
  identical). The control channel sits on 0 Hz, so its quality line
  moves with the notch: `evm_pct` 6.02 → 6.18, `phase_error_rms_deg`
  3.4 → 3.5, `snr_est_db` 25.6 → 25.4. A draft that subtracted the
  running mean from the first sample lost the capture's first TSDU
  (MOT_GRG_ADD_CMD, SCCB, MOT_GRG_ADD_CMD at 0.04 s) to the mean's early
  bias; the mean is now held until its time constant is complete (see
  the DC blocker above). The 640 cold starts of
  `tests/cold_start_wideband.rs` are unchanged (median 0.076 to
  0.086 s, slowest 0.116 to 0.121 s; every acquisition falls inside the
  0.32 s warm-up). The U8 twin (the same bytes, which the CF32 is with
  the dongle's 127.4 midpoint) keeps all 9,906 TSBKs and decodes like
  the CF32 but for the CC's `snr_est_db` 25.3, the dongle's DC in its
  first 0.32 s; on main it lost a TSDU (3 TSBKs) and its CC read 6.6°
  and 19.6 dB.

Voice frames:

- **#146:** with this test's config and only 852.350 MHz listed, the
  complete Golay (23,12) decoder keeps 103 frames the old one dropped
  (11,102 → 11,205 in `p25 trunk --json-output`, which agrees). The
  constant was 11,064 before.
- **#155:** 11,205 → 11,475. 851.85 MHz +252 (234 lost frames recovered,
  18 more at a call edge) and 853.1625 MHz +18 (lost frames recovered).
  Every other channel and call is unchanged.
- **#156:** 11,475 → 11,592, all on 851.85 MHz (+117: 99 lost frames
  recovered, 18 more at a call edge; LDUs missed 16 → 5).
- **#157:** 11,592 → 11,601. One LDU2 on 851.85 MHz whose NID BCH could
  not correct (LDUs missed 5 → 4). The LSD fix changes 21 voice frame 9s
  in place (4 now decode with fewer than 10 errors) and adds none.
- **Review (other-NAC check):** unchanged; the output is byte-identical.
- **#165:** 11,601 → 11,628, on the two weak channels only: 851.85 MHz
  +18 (impaired 12.48% → 8.30%, LDUs missed 4 → 2) and 853.1625 MHz +9
  (one more LDU found; 3.21% → 1.45%). TSBKs unchanged (9,903, every line
  identical). With the candidate list the first probe of 852.350 MHz now
  acquires (at 1 s, against 3 s).
- **Receiver round (#162, #163, #108):** unchanged (11,628); 851.85 MHz
  impaired 8.30% → 7.43%.
- **#171 item 3 (CQPSK decisions at the fixed boundaries):** 11,628 →
  11,637, all on 851.85 MHz: one more LDU found (LDUs missed 2 → 1,
  impaired 7.43% → 6.13%). TSBKs unchanged (9,906, every line
  identical).
- **#169 (wideband DC blocker):** unchanged (11,637, every line
  identical).
- **#201 (fade retune of the voice channels):** 11,637 → 11,628: one
  LDU1 on 851.85 MHz at about 22 s, missed at a sync loss (LDUs missed 1
  → 2, impaired 6.13% → 6.64%); the probe shows its NID failing. The LDU
  is marginal: every cold `p25 debug probe` of the channel, from eight
  start times and with main's loops too, loses it. On the frames both
  decode, 851.85 has 9 codewords of 11 or more bits that only main has
  and 5 that only this has; 131 frames change in place (851.85 126,
  853.1625 5); FEC errors 4,243 → 4,209. TSBK lines and the control
  channel's quality line are byte-identical, and the same on the U8 twin
  (whose voice changes the same way). On 851.85 link control −2 (the
  lost LDU1's GRP_V_CH_UPDT and one adjacent-site TDULC in a hang-time
  run), ESS +1 (two gained, one lost) and LSD −1 (the lost LDU1's). (The
  first round, with the control channel's loops slowed too, had one more
  FEC error on 851.85, in a frame decoded the same.)

### C4FM path (`--modulation c4fm`; no gold test)

The default is CQPSK, so these decodes are not gold baselines; they are
kept so that C4FM changes are explained too.

- **#158 (BAAA-B §8.6 integrate-and-dump, sync-led timing):** the CQPSK
  output of RUSH, RUSH1M, OLD and the control channel capture is
  byte-identical. Through the C4FM path:
  - Control channel capture: 932 → 1,226 TSBKs. All 932 are kept, in
    order and unchanged (46 now carry the frequency their identifier
    update gives), and the sequence is the CQPSK decode's, line for
    line. EVM 24.9% → 5.9%, deviation error 334 → 79 Hz.
  - RUSH: voice frames 46,786 → 59,287, calls 301 → 331, TSBKs 10,195 →
    12,151 (none missing, moved or changed; the old run's 2 `cc_lost`
    lines are gone). The weak four's impaired share 56.05% → 1.60%
    (LDUs missed 241 → 1), the good channels' 11.13% → 0.02% (251 → 0);
    every channel gains. Against CQPSK (59,296): the same calls and
    TSBKs; 851.625 +9 (one LDU found), 852.7375 +9 (one LDU), 853.6125
    +9 (one LDU), 851.825 −9 and 853.1625 −27 (frames at call edges,
    fewer expected by as many).
  - RUSH1M: voice frames 12,182 → 16,036, calls 83 → 89, TSBKs 2,151 →
    2,418 (none missing or changed); weak 55.00% → 2.81% impaired, good
    21.06% → 0.18%. Against CQPSK (16,027): 852.7375 +9 (one LDU),
    852.6875 +9 (at a call edge), 851.675 −9 (one LDU missed mid-call
    on that weak channel, 11° of CQPSK phase error).
  - OLD: voice frames 10,242 → 11,628, calls 62 → 63, TSBKs 9,504 →
    9,906 (none missing or changed); 851.85 69.15% → 9.16% impaired
    (LDUs missed 26 → 2), 853.1625 47.80% → 0%, every other channel 0%.
    Against CQPSK: the same frames, calls and TSBKs; 851.85 is 9.16%
    impaired against 7.43%.
  - The old receiver's figures depended on where the input began (#145
    entry above); with all five phases searched and the instant
    interpolated, synthetic spec C4FM decodes alike from any start
    sample, with symbol instants on or between IF samples, at ±700 Hz
    of carrier offset and at ±100 ppm of symbol clock error.
- **#158 review (slicer calibrated only from error-free syncs):** a sync
  detected with bit errors has symbols on the wrong level, often an
  outer one wrapped past ±4, which drag the outer means; the levels are
  absolute, so the slicer now keeps its thresholds through such a sync.
  CQPSK output is byte-identical. Through the C4FM path:
  - Control channel capture: byte-identical on frequency and tuned 1
    kHz high. Tuned 2.5 and 3 kHz high and 3 kHz low the TSBKs are
    byte-identical and only the quality line moves (EVM 6.14 → 6.34%,
    6.24 → 6.34% and unchanged; deviation error +3, +1 and +0.1 Hz):
    with fewer calibrations the mid trails the offset a little more.
  - RUSH: voice frames 59,287 → 59,314, frames expected +27 too:
    851.825 +9 and 853.1625 +18, LDUs at call edges that the CQPSK
    decode also finds (851.825 now equals CQPSK; 853.1625 is −9 against
    it, from −27); 851.825 also gains 2 HDUs and 7 LCs. Calls and TSBKs
    unchanged, in order. 220 frames change in place, all on weak
    channels (216 on the weak four, 4 on 851.85), and the low-speed
    data and ESS shift by a few: LSD words +3 on 852.7375 and on
    853.1625, +2 on 851.825, +1 on 851.625; ESS +1 on 852.7375, 851.625
    and 853.1625; LCs +1 on 853.1625, −2 on 851.85. The weak four's
    impaired share 1.60 → 1.49% (851.625 0.43 → 0.39, 851.825 1.73 →
    1.54, 852.7375 3.52 → 3.25, 853.1625 2.11 → 2.09); the good
    channels unchanged.
  - RUSH1M: the same frame count, calls and TSBKs; 113 frames change
    in place, all on weak channels (852.7375 77, 853.1625 23, 851.825
    7, 851.675 3, 851.85 2, 851.625 1); 853.1625 5.41 → 5.07% impaired
    (weak 2.81 → 2.78%); LCs +1 on 852.7375, −1 each on 853.1625 and
    851.825, one LSD word lost on 852.7375.
  - OLD: the same frame count, calls and TSBKs; on 851.85 141 frames
    change in place, 9.16 → 8.95% impaired, 3 LCs gained and 1 lost,
    one LSD word changed in place and one ESS lost.
  - Calibrating the mid alone from every sync, the spread fixed at 3
    levels, was measured too and rejected: RUSH weak 1.60 → 1.47% but
    851.825 −9 frames, RUSH1M weak 2.81 → 2.84% (851.625 0.98 → 1.15%).
- **#169 (wideband DC blocker):** every TSBK kept, in order, on all four
  recordings. Control channel capture: see the rush-hour entry (EVM 5.86
  → 5.94%). OLD: voice frames (11,628) and calls unchanged; one TSBK
  (ADJ_STS_BCST) is printed two lines earlier, ahead of a link control
  and a voice frame from voice channels, the same lines in another
  interleaving; one call's `deviation_error_rms_hz` 47.0 → 46.9 (851.8);
  the control channel's EVM 4.31 → 4.37%. RUSH1M: one voice frame on
  851.85 MHz reads 5 bit errors, not 4 (the same IMBE), and its call's
  `fec_ber_pct` 0.56 → 0.58. RUSH: one call's `deviation_error_rms_hz`
  59.3 → 59.4 (852.4625). On OLD's control channel (at 0 Hz) these are
  the notch; off the centre they are rounding, the blocker's subtraction
  changing the last bit of some samples.
