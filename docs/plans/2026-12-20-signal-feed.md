# Signal Feed Design: the Engine Side of the Signal Debugger (#203)

Date: 2026-12-20
Status: revised after the RF and Graybeard design reviews (see "Review
outcome" at the end). Scope: the engine's signal feed, its wire messages and
the generated TypeScript types. Not in scope: the shadow receiver and tuning
knobs (next round), the React page (the round after), the gateway.
Background: `docs/plans/2026-12-20-scanner-clients-design.md` ("Signal
debugger", "Protocol"), board `docs/mockups/scanner-clients/SignalDebugger.dc.html`
(its numbers and labels are illustrative; the engine's are the truth).

## 1. Enablement

- **Flag:** `--signal-debug` on `p25 trunk`. It is hidden (`hide = true`),
  `requires = "server"` (`--serve` or `--web`), and documented only in
  `docs/TUNING.md` ("Signal feed"). The next round's knobs will use the same
  flag.
- **Built:** `TrunkedDecoderConfig.signal: Option<Arc<SignalControl>>`, like
  `investigate`. `None` builds nothing: no spectrum buffers, no ring, no
  probes, no channel scopes.
- **Sources:** both live SDR and `--input`. With `--input`, `--web` and
  `--serve` already imply `--realtime`, so a recording plays at air speed.
  With `--no-realtime` the stream clock runs fast; the rates scale with it
  and the hub skips what a client cannot take (§2.5).
- **Refused without the flag:** a `signal_subscribe` gets
  `signal_event {type: "refused", reason: "not_enabled"}`. The reason is a
  code; the message never names the hidden flag. `Hello` is unchanged.

## 2. Protocol

`PROTOCOL_VERSION` stays 1: every addition is a new frame kind, a new
command variant or an optional field. The Rust types live in
`crates/wire/src/signal.rs`. `Command` gains `#[serde(other)] Unknown`
(`ts(skip)`), so a newer command is ignored, not logged as malformed.
`hub::apply_frame` matches on the command, because `AudioFilter::from(Command)`
stops being total.

### 2.1 Commands (kind 4, JSON)

```jsonc
{"type":"signal_subscribe","window":"5m","inspect_hz":852737500} // inspect_hz optional
{"type":"signal_unsubscribe"}
```

- `window` is `"30s" | "5m" | "1h"`. It sets the span of the table and of
  the inspected channel's frame counts.
- A `signal_subscribe` on a connection that has a subscription changes it
  in place (reply `info` alone, no log backlog).
- An `inspect_hz` outside the usable band gets `refused {reason:
  "out_of_band"}`; the band feed continues uninspected. An in-band
  frequency with no receiver on it now is accepted; its inspect events say
  `state: "no_receiver"` until a pipeline runs there.
- Cap: at most **4 signal subscribers** (`busy`), so at most 4 inspected
  channels.
- A disconnect counts as an unsubscribe.

### 2.2 `signal_event` (kind 6, JSON, server to client)

`SignalEvent` is tagged by `type`, with `#[serde(other)] Unknown`. It is a
separate enum from `Event` because its floats would break `Event`'s `Eq`,
and a separate kind lets a gateway filter it.

| type | when | content |
|---|---|---|
| `info` | reply to each subscribe | window; device (driver and model, or `"file"`: never a path or a serial number); sample rate; centre; spectrum axis (`first_hz`, `column_hz`, `columns`, `min_dbfs_hz`, `step_db`, `interval_ms`); the inspected frequency |
| `refused` | reply | `reason`: `not_enabled`, `busy`, `out_of_band` |
| `table` | 1 Hz per window in use | `stream_ms`, window, `coverage_s`, the receiver strip (§3.5), one row per channel (§3.2) |
| `inspect` | 4 Hz per inspected channel | `stream_ms`, frequency, state, loop profile, modulation, readouts (§3.3), constellation points and eye traces as JSON integer arrays; once a second also `frames` (§3.4) |
| `log` | on subscribe (backlog), then as entries arrive | receiver log entries (§3.6) |

Numbers are rounded at the source: dB and hertz to 0.1, percentages to
0.01, LO ppm to 0.001 (0.01 ppm is 8.5 Hz at 852 MHz).

### 2.3 `signal_data` (kind 7, binary, server to client)

Binary only where the volume demands it. The payload is
`subtype: u8 | stream_ms: u64 BE | body`. Receivers skip unknown subtypes.

| subtype | body | scale |
|---|---|---|
| 1 spectrum row | `columns × u8` | dBFS/Hz = `min_dbfs_hz + step_db·q`; −150 and 0.5, so 0 to 255 covers −150 to −22.5 dBFS/Hz; clamped at both ends |

Scales of the inspect arrays, also exported as constants:
- constellation `[I, Q]` as i8: CQPSK, at the Costas output's phase and a
  radius of the symbol amplitude `√|y·y*₋₁|`, 64 = its running mean (so
  the ring sits at 64 whatever the pulse; #278 below);
  C4FM, I = 21 × soft level, Q = 0 (the client draws a level histogram);
- eye traces: 11 samples as i8, 31 per level (±4 is ±124); `offset` is the
  decision instant's offset from the centre sample, in 1/100 IF sample.

### 2.4 Rates and caps (stream clock)

| stream | rate | per message |
|---|---|---|
| spectrum row | 5/s (200 ms average) | `min(2048, bins in the usable band)` columns |
| table | 1 Hz | ≤ 64 rows |
| inspect | 4 Hz | ≤ 64 points (every 19th data symbol), ≤ 25 traces (every 49th data symbol) |

19 and 49 are coprime with the 36-symbol status cadence and the 864-symbol
LDU, so the samples do not lock onto fixed fields. The feed never carries
more than 2–3 contiguous symbols (a point is one symbol, a trace spans 11
IF samples), so no data unit, encrypted or not, and no PDU can be rebuilt
from it.

Spectrum columns at 6 MS/s are 2.25 kHz wide, about five per 12.5 kHz
channel; the client resamples. Longer waterfalls are averaged by the client.

### 2.5 Delivery and lagging clients

- The decode thread emits `DecoderEvent::Signal(Box<SignalSnapshot>)`.
  `Servers` passes it to the wire feed, which encodes each snapshot once and
  routes it: spectrum and log to every subscriber, a table to those of its
  window, an inspect event to those inspecting its frequency.
- `Hub::send_signal` uses `try_send`, and only while the client's queue
  holds fewer than **`SIGNAL_QUEUE_WATERMARK` = 24 frames**; otherwise the
  frame is skipped and counted. It never blocks and never disconnects.
  Audio and call events keep the queue's existing policy.
- A lagging client is at most 24 frames stale and gets no backlog; clients
  spot gaps by `stream_ms`.
- **Bandwidth per subscriber** inspecting a voice channel: spectrum
  10.3 kB/s, table about 6 kB/s (30 rows), inspect about 6 kB/s (points,
  traces and readouts as JSON at 4 Hz, frames once a second). About
  22 kB/s, or 16 kB/s with nothing inspected.

## 3. Measurements

The library gets `crates/trunker/src/signal/`: `mod.rs` (`SignalControl`,
snapshots), `feed.rs` (`SignalFeed`, the decode thread's side),
`spectrum.rs` (`BandSpectrum`), `history.rs` (per-second records and window
aggregates), `probe.rs` (`SignalProbe`, `ChannelScope`), `strip.rs`
(`FrameStrip`) and `log.rs` (`ReceiverLog`). The feed builds the wire types
itself; see the implementation notes (the library depends on
`trunker-wire`).

### 3.1 Band spectrum and waterfall

- **Tap.** `Channelizer::last_spectrum()` returns the N-point forward FFT
  the channelizer already computes per block. `process_cc_block` reads it
  only while someone subscribes, on every **4th block** (non-overlapping
  windows, since 4L > N): about 55 spectra/s at 6 MS/s.
- **Window.** A periodic Hann in the frequency domain,
  `Xh[k] = 0.5·X[k] − 0.25·(X[k−1] + X[k+1])`, exact for the N-sample
  block. Only the usable band's bins are computed.
- **Average.** `|Xh[k]|²` accumulates per bin. Every 200 ms the sum becomes
  a PSD row, `PSD[k] = mean|Xh[k]|² / (0.375·N²·Δ)` (0 dBFS = `|x|²` of 1.0,
  the `SymbolQuality` reference; Parseval holds), and is added to a one
  second accumulator. Δ = Fs/N is taken from the channelizer.
- **Columns.** Bins of the usable band are split integer-evenly into the
  columns (the remainder trimmed from both edges); a column is the mean of
  its bins' linear PSD, quantized per §2.3. The axis is the radio's nominal
  axis; channels sit at nominal + `LoError::offset_hz`, where the
  channelizer taps them.

### 3.2 Channel table (1 Hz, window aggregates)

**Rows.** The control channel followed, its alternates
(`CcFollower::candidates`), every voice channel running now, and every
voice channel heard within the window. Roles: `control`,
`alternate_control`, `voice` (with talkgroup and `encrypted`, plus
`algorithm_id` once the call's crypto fields name it) or `voice_idle`
(heard in the window, no receiver now). Rows never carry a source unit, and
nothing from a user's library.

**Per-second records.** A ring keeps up to 3,600 seconds of per-channel
records, sparse: only channels with data that second. A record is the
existing `CallQuality` (frame classes, with the fill and source-erasure
moves kept apart as `FillFrames` and applied after the window's merge, so a
run straddling seconds is moved right), the symbols' `SymbolQuality`, the
spectral power and noise density, an offset `Moments`, and CC counters.
Records exist only while someone subscribes; `coverage_s` counts them.
Window figures are ratios of sums, never means of dB.

| column | source | computation |
|---|---|---|
| power dBFS | 1 s PSD (bin resolution, never the 2048 columns) | `P = Σ PSD[k]·Δ` over \|f − f_c\| ≤ 6.0 kHz (the receive filter's zero, #165). Signal plus noise. |
| SNR (Es/N0) dB | same | N0 = the noise density of the reference bins: offsets 6.25 to 100 kHz either side of f_c, minus ±6.25 kHz around every row's channel, ±2 kHz around the capture centre, and bins outside the usable band. N0 is the **20th percentile** of those bins' 1 s PSD over the Gamma(K) bias of that percentile (Wilson–Hilferty `(1 − 1/(9K) − 0.8416/(3√K))³`, K = spectra averaged). `C = P − N0·(band bins·Δ)`; window: `SNR = ΣC / (ΣN0·4800 Hz)`. `null` with fewer than 64 reference bins or C ≤ 0. |
| MER dB | `SymbolQuality` (voice: `EventQuality.symbols`; CC: the pipeline's running sums, read without taking them) | CQPSK: `snr_est_db`, the Es/N0-equivalent of the rms phase error of the differential decision variable (noise doubling, receiver floor and filter ENBW accounted for; ±0.25 dB of Es/N0 from 10 to 30 dB). C4FM: −`evm_db`. With phase error ° rms (CQPSK) and EVM % beside it, the `--quality` figures. `null` under 1,000 symbols. |
| impaired % | voice events' `EventQuality` | `CallQuality::impaired_pct`, as `--quality` |
| sync losses | voice: `EventQuality.sync_losses`; CC: `sync_timeout_resets` delta plus `CcLost` | |
| offset Hz | voice: `EventQuality.carrier_offset_hz` (new, set beside `symbols`, never serialized: the tap's LO correction plus the AFC's offset); CC: `ControlReceiver::offset_hz()` per second (the same) | mean, less the LO correction at the channel now: the carrier's offset from nominal after the current LO estimate, so about 0 on the CC by construction |
| bits corrected / min | `CallQuality.corrected_bits` | per minute of seconds with frames |
| CRC failures | CC `ReceiverEvent::Error(CrcMismatch)` | CC only |

Power and SNR average over the seconds the channel was *on*: the CC while
locked, alternates always, a voice channel only in seconds with at least 45
of 50 frames (decoded plus lost), so key-up and de-key seconds do not bias
them low.

**Expected relation.** On a clean AWGN channel MER ≈ SNR: both are Es/N0.
A gap (SNR high, MER low) is distortion the spectrum cannot see: simulcast
delay spread, multipath, co-channel interference. TUNING.md says so, and
that an SNR in a 12.5 kHz noise bandwidth would read 4.2 dB lower.

### 3.3 Inspected channel (4 Hz)

**Where it runs.** The CC on the decode thread; a voice channel on its
voice thread. Each voice frequency has an `Arc<ChannelScope>`: an
`inspect: AtomicBool` and a `Mutex` of pending points, traces and loop
sums. The `ChannelManager` hands a new voice thread its frequency's scope,
so a respawned channel stays inspected.

**Zero cost when off.** Per IQ batch, one `Relaxed` load. Off runs the
existing `process_sample` (`NoProbe`); on runs `process_sample_probed(&mut
SignalProbe)`, a second monomorphization of the same code, and the thread
locks the scope once per batch to append. Without the flag there is no
scope: an `Option::None` per batch.

**Hook.** `Probe::data_symbol()`, no arguments: `ChannelPipeline` calls it
when `measure_symbol` counted the symbol (inside a data unit). Nothing on
the decode path changes: the constellation point is rebuilt from TP6's
product and TP7's level, `|y|·e^{j·level·π/4}`, exactly the Costas output.

| readout | hook | computation |
|---|---|---|
| constellation | TP6, TP7, `data_symbol` | every 19th data symbol, scaled per §2.3 |
| eye (CQPSK) | TP3, TP4, TP6 | per IF sample `s[n] = wrap(arg(y[n]·y*[n−5]) − φ_costas)·4/π` on the receive filter output (after the AFC); every 49th data symbol a trace of 11 samples centred on the sample nearest the on-time instant (`GardnerTed::on_time_delay()`, in TP3 samples), completed as later samples arrive |
| eye (C4FM) | TP10, TP7, TP8 | TP10's integrate-and-dump output minus the slicer mid, centred on the sample where TP7 fires |
| AFC offset Hz | TP6 | mean |
| carrier residual Hz | TP6 `CostasLoop::phase` | `φ·4800/2π` (first-order loop: the phase is a rotation per symbol); total carrier = AFC + residual |
| timing error | TP4 `last_error` | rms / 0.68 / 5, % of a symbol, including the Gardner's pattern self-noise; and the share of symbols clipped at ±`error_clip` |
| AGC gain dB | TP2 | mean of 20·log10(gain), at symbols |
| symbol level dB | TP6 | mean \|y\| against `nominal_symbol_power` |
| C4FM offset, deviation | TP8 thresholds | offset = mid × 600 Hz; outer deviation = 0.75 × (upper − lower) × 600 Hz (nominal 1800) |

`CostasLoop::last_error` (not radians) and `frequency()` (always 0) are
never shown. Loops a modulation lacks are `null`. The loop sums reuse
`debug::probe::stats::Moments`.

### 3.4 Voice frame classes

A `FrameStrip` per inspected voice channel runs on the decode thread from
the voice events' `EventQuality`, in sample order.

- Cells: `clean`, `corrected`, `repeated`, `muted`, `silence`, `fill`,
  `source_erasure`, `lost`, `encrypted`; the last 144 are sent. A frame of
  a transmission counted as encrypted is `encrypted` alone.
- **Lost** cells (`EventQuality.lost_frames`, the `LduTracker`) are
  inserted before the frame that reported them.
- **Muted** is `FrameClass::Muted`: BABA-A §7.8 mutes once the error rate
  εR, an exponential average of the total bit errors (Eq 96,
  εR ← 0.95·εR + 0.000365·εT), exceeds 0.0875. That follows εT above about
  12 bits per frame sustained over about 20 frames (0.4 s), whether or not
  frames were repeated.
- **Fill and source erasures** (#221, #224) are proven after the fact: the
  strip relabels its newest cells of the moved classes, walking back.
- **Counts** over the window come from the per-second `CallQuality`
  records (§3.2); the client computes shares.

### 3.5 Receiver strip (in `table`)

| field | source |
|---|---|
| device, sample rate, centre | `RadioDescription` (driver, model) or `"file"`; in `info` |
| ADC overloads (window) | new `SdrStatsHandles::adc_overload_count` (SDRplay's counter becomes an `Arc`); `null` for Soapy and files |
| SDR overflows (window) | `SdrStatsHandles::overflow_count` deltas (events, not samples); `null` for files |
| dropped IQ batches (window) | `ChannelManager::dropped_iq_batches` deltas |
| LO correction ppm | `ChannelManager::lo_error()` |
| investigate buffer | `window_seconds`, `memory_bytes`, or `null` |
| voice channels active | `ChannelManager` |

CPU is omitted: std has no portable process CPU time; overflows and
dropped batches are the symptoms of falling behind, and they are shown.

### 3.6 Receiver log

A ring of 256 typed entries in `SignalControl`. Each has `timestamp_ms`
(wall), `stream_ms`, `kind` and optional `frequency_hz`, `talkgroup`,
`algorithm_id`, `count` and `ppm`; no free text. Kinds are state
transitions only (the strip already counts overflows and drops): `started`,
`cc_acquired`, `cc_lost`, `cc_sync_reset`, `voice_sync_lost`,
`lo_correction` (moved ≥ 0.05 ppm), `encrypted_call`, `voice_cap`. Each
(kind, frequency) is limited to one entry per 10 s, the rest summed into
the next entry's `count`. It records while the flag is on (question 2).

## 4. Threading and state

| thread | owns | talks to |
|---|---|---|
| decode | `SignalFeed`: spectrum, ring, strips, CC probe, cadence | reads `SignalControl.generation` each block; locks each inspected scope every 250 ms; emits snapshots |
| voice (each) | its `SignalProbe` while inspected | appends to its scope once per batch |
| TCP reader / WebSocket session | nothing new | `apply_frame` updates `SignalControl` and returns the replies (`info`, `refused`, log backlog) |

- **`SignalControl`** (`Arc`, built only with the flag) holds the
  subscriptions by subscriber key, the static info, the log ring and a
  `generation: AtomicU64` bumped on every change. On a new generation the
  decode thread locks once and reads the windows and inspected set; an
  empty set means inactive.
- **Replies** are built from `SignalControl` alone: the TCP reader
  `try_send`s them on the client's queue, the WebSocket session returns
  them.
- **Never blocking:** every path the decode or a voice thread takes is a
  `try_send`, an atomic or a short uncontended mutex.
- **Memory:** a record is about 220 bytes; at about 15 channels on per
  second, an hour is about 12 MB.

## 5. Determinism and gold safety

- The feed never writes to the decoder's `out`. It only emits
  `DecoderEvent::Signal`, which every other sink ignores.
- `SignalProbe` only reads. `NoProbe` and `SignalProbe` instances run the
  same float operations in the same order. The CC's symbol sums are read,
  never taken, so `--quality`'s sums are unchanged. Nothing on the decode
  path changes.
- Tested three ways (§6, test 1), then on the gold recordings.

## 6. Tests and measurements

1. **Byte-identical output** (in `tests/trunk_synthetic.rs`, which builds
   the CC-plus-voice signal): `signal: None`; the feed with no subscriber;
   the feed with a subscriber inspecting the voice channel and the CC. The
   `out` bytes and the sink's call events are equal; the subscribed run
   produced spectrum rows (5 per stream second ± 1), tables and inspect
   events with points.
2. **No unit IDs.** Every snapshot of that run, serialized, lacks the
   synthetic unit ID.
3. **MER.** The table's MER for a span equals `SymbolQuality::metrics` of
   the same symbols.
4. **Spectrum.** Bin placement (negative offsets too), a −30 dBFS tone's
   power to 0.2 dB, white noise density to 0.3 dB, quantization clamps.
5. **SNR.** CQPSK plus white noise at Es/N0 of 10, 20 and 30 dB reads SNR
   to ±1 dB, also with other carriers over half the reference bins; fewer
   than 64 reference bins give `null`. A channel's spectral power agrees
   with `SymbolQuality`'s `power_dbfs` to 0.5 dB.
6. **Inspect.** Noise-free points within 8 units of the four ideal points;
   eye centre samples within 0.2 level of ±1 and ±3; the AFC readout equals
   `carrier_offset_hz()`; point and trace rates 4800/19 and 4800/49 per
   second (±2%).
7. **Frame strip.** Scripted `EventQuality`s give the expected cells: lost
   insertion, fill and source-erasure relabels, encrypted.
8. **Window aggregates.** Ratio of sums against hand sums; window edges;
   `coverage_s` with gaps; a fill move across seconds.
9. **Protocol.** Round trips of every new command, `SignalEvent` type and
   the spectrum row; an unknown command is ignored and keeps the audio
   filter; an unknown `SignalEvent` type and subtype are skipped. Hub:
   `not_enabled`; both caps; unsubscribe and disconnect clear the
   subscription; per-window and per-channel routing; a lagging client gets
   no signal frames, is not dropped, keeps its audio, and gets the next
   snapshot once it drains.
10. **Fixtures and TypeScript.** Golden fixtures for each new command,
    `SignalEvent` type and the spectrum row; `constants.ts` gains kinds 6
    and 7, the subtype and the scales; `framing.ts` decodes them.
11. **Python client.** `tools/signal_client.py` (stdlib, TCP `--serve`)
    with a parsing test.

Measurements for the PR: RUSH1M byte-identical with the flag and a
subscriber, then full RUSH's digest; CPU on RUSH1M in ABBA order (flag off
and on without subscriber within 1%; inspecting reported, target ≤ 3%);
ring memory at RUSH load (target ≤ 12 MB); one live run on the lab SDR.

## 7. Deferred

The shadow receiver and tuning knobs (next round, same flag). The React
page; its Investigate save and IF clip buttons. Admin-only filtering of
kinds 6 and 7 at the gateway. TSBK trellis corrections per minute. Spectrum
zoom, engine-side waterfall history, a CPU readout, history across
restarts, several systems per engine, a symbol-rate readout (ω is centred
on the LO-derived seed, so it is no independent check, and its wander
exceeds the signal).

**Alias mirror (#214).** In complex baseband a carrier at offset o′ beyond
±Fs/2 lands at o′ ∓ Fs, so the mirror of an in-band channel at offset o is
o − sign(o)·Fs, just past the opposite band edge: it never appears in the
spectrum rows, and only the CC's grants can say whether it is keyed, so a
future flag must be computed by the engine from grants. The image a
zero-IF tuner's IQ imbalance makes (SDRplay) is another impairment, visible
in the rows: a carrier drawn at d has its image at 2c − d on the nominal
axis (d = f + `LoError::offset_hz(f)`), valid only when the hardware LO is
the nominal centre.

## Gate fixes

From the four gate reviews of the first implementation:

- **A second's spectrum is the second's.** The row due at a second's end
  is taken before the second closes, so the spectrum covers the same
  stream second as the symbols and lock state (it had covered the 200 ms
  before; the first second had only 0.8 s). Tested with a carrier keyed on
  at a second boundary.
- **SNR needs a carrier**: `null` unless ΣC ≥ ΣN0·band (in-band C/N ≥
  0 dB). Idle alternates had read −5.5 and −13 dB.
- **Control channel baselines and probe are keyed by the receiver's tune**,
  not its frequency: a fresh receiver on the same frequency counts from
  its start.
- **Spectrum levels** span −150 to −22.5 dBFS/Hz (was −170 to −42.5), so
  strong narrowband interferers stay below the top.
- **Subscriptions**: a resubscribe changes the subscription in place
  (`info` only, no backlog again, no transient zero-subscriber state);
  TCP replies are queued under the hub lock with the subscription, so
  `info` comes first; the signal feed is handed to the wire server when it
  starts, so no early client is told `not_enabled`; scopes of channels
  neither inspected nor running are forgotten.
- **History is dropped** when the last subscriber leaves, matching "only
  while subscribed". The 1 h window re-sums its seconds every second:
  measured 0.96 ms for 20 channels (release), against 5 ms for the
  spectrum, so no per-minute partial sums. About 250 bytes per channel
  and second: 18 MB for 20 channels over the hour.
- **The loop readout** `timing_error_pct` is `timing_detector_rms_pct`:
  the detector's output rms, mostly its pattern noise, not jitter.
- Constants shared with the DSP (`DETECTOR_SLOPE`, `SAMPLES_PER_SYMBOL`,
  `HERTZ_PER_LEVEL`, `SYMBOL_RATE`), and `Channelizer::block_len` instead
  of building a channelizer to learn N.

Re-measured after the fixes (release): stdout byte-identical to the first
implementation's on RUSH1M and RUSH, with and without `--decode-audio`, and
on RUSH1M paced with a subscriber inspecting the control channel. In that
run's last 30 s table every row's offset was within ±1 Hz (the control
channel −0.1 Hz) while the inspect loops still read the 451 Hz AFC offset,
and the three idle alternates read SNR `null` (−66 dBFS of noise).

## Questions for the maintainer

1. **History when nobody watches.** The recorded decision is "off until
   subscribed", so the 5 min and 1 h windows fill only while someone
   subscribes (`coverage_s` shows how much). The per-event sums already
   reach the decode thread, so keeping them whenever the flag is on would
   cost almost nothing; only the spectrum costs CPU. Reopen the decision?
2. **Log always on.** The receiver log records whenever the flag is on, not
   only while subscribed. Acceptable?
3. **Flag name.** Is `--signal-debug` the name for both this feed and the
   next round's knobs?

## Review outcome

Accepted from the RF review: MER from `SymbolQuality` (no complex-product
fit); constellation normalised by the running mean magnitude; eye every
49th symbol at 31 per level, centred with `on_time_delay()`; Costas shown
as a residual frequency from its phase, never `last_error` or
`frequency()`; timing error in % of a symbol with the clip share; the alias
text; SNR at bin resolution with Δ from the channelizer, the 45-frame gate,
window ratio of sums, the Es/N0 label and the power cross-check; C4FM
offset and deviation from the slicer thresholds; the εR wording; LO ppm to
0.001; the contiguous-symbol invariant. The symbol-rate readout is dropped
(the review allowed it). `carrier_estimate_hz` stays test-only: the probe
gets the AFC offset and the Costas phase at TP6 and adds them itself.

Accepted from the Graybeard review: no production change and no
`last_corrected`; `data_symbol()` without arguments; constellation, eye and
frames in the `inspect` JSON, kind 7 for the spectrum alone; no
`Hello.features`; reuse of `CallQuality`, `FillFrames`, `Moments` and the
`SourceCounts` shape; `generation` alone; questions reworded; the log cut
to transitions; the memory estimate raised to 12 MB rather than narrowing
the record; the trimmed tests. Rejected: none. One deviation: the
byte-identical test lives in `tests/trunk_synthetic.rs`, which already
builds the signal, rather than a new file.

## Implementation notes

Where the code departs from the text above:

- **`trunker` depends on `trunker-wire`.** The feed builds the wire types
  (`SignalTable`, `SignalInspect`, `SpectrumRow`, `LogEntry`) directly, so
  there is one type tree, not an engine copy mapped field by field in the
  CLI. The wire crate has no dependencies beyond serde and thiserror.
- **TCP replies go through the hub** (`Hub::reply(id, frame)`), not a
  sender clone held by the reader thread: a clone would keep the client's
  queue open after `Hub::close`, and shutdown would wait for the reader.
  A reply that does not fit is dropped, like a skipped feed frame.
- **C4FM eye** is centred on the timing lock's decision instant: 4
  samples (the integrate-and-dump decision delay) less the lock's
  fractional offset, which the timing block reports through a new probe
  hook, `Probe::c4fm_timing` (empty in production).
- **Scopes of inspected channels are made eagerly.** A subscriber may
  inspect an idle voice channel; its scope is created with the flag on, so
  the voice thread that starts there later inherits it.
- **No inspection cap** beyond the subscriber cap: with 4 subscribers an
  inspection cap of 4 could never bind, so it and `inspect_busy` were
  dropped (gate review). The shadow-receiver round adds a cap if it needs
  one; `SignalRefusal` takes new reasons without breaking clients.
- **Power cross-check.** On the synthetic capture the table's power and
  `--quality`'s symbol power cover different spans (the first stream
  second, idle warmup included, against the symbols after sync), which
  differ by 0.4 dB in true power. The test checks each against the
  signal's own power over its span (±0.2 dB; measured 0.1 and 0.07 dB).
- **Offset Hz** first shipped relative to each receiver's tap, so the
  control channel read the whole LO error (452 Hz on RUSH1M) and so did
  voice receivers started before the estimate, beside about 0 on the
  others. The gate review moved it to the §3.2 definition: the tap's
  correction is added back and the current correction taken off, so
  every row reads its transmitter's offset and the control channel about
  0. The inspect loops keep the raw AFC offset.
- **Measured on RUSH1M** (release, `--serve --no-realtime`): stdout
  byte-identical without the flag, with it idle, and with two subscribers
  inspecting the control channel and 852.7375. User CPU, ABBA: flag off
  9.59 s, idle 9.59 s; BCCB: idle 9.54 s, two inspecting subscribers
  9.95 s (+4.3%); one band-only subscriber 9.88 s, so the spectrum is most
  of it. Max RSS 13.0 MB off, 13.6 MB subscribed for 60 s. The hour-long
  ring at RUSH load and a live run were not measured.

## Signal-only endpoint and system identity (#280)

The signal page's socket carried call events: about 67 `call_start` and
`call_update` frames with `source` (unit IDs) in 45 s, never rendered but
visible in DevTools, and a problem behind the gateway (#258).

**Decision: a WebSocket path, `/wire/signal`.** It speaks trunker-wire
unchanged, but its connection is registered signal-only: the hello,
heartbeats, and the signal feed once it sends `signal_subscribe`; never a
kind 2 event (calls, patches, alerts) or kind 3 audio. `subscribe` and
`subscribe_all` are ignored there, so the guarantee holds whatever the
client sends. In the hub this is one flag on the connection's
`Subscriptions`: the replay of open patches, alerts and calls at
registration and `broadcast` skip it, and its audio filter starts empty
and stays so.

Why not a command, such as a subscribe option or a `signal_subscribe`
that implies "no calls"? A command arrives after the server registered
the connection, and registration is when the open calls are replayed:
every `call_start` in progress, `source` included, would already be on
the socket. Holding the replay back until a client's first command would
change every existing client's start. The choice has to come with the
connection, and on a WebSocket that is the path. `/wire/signal` rather
than a query string: the router matches paths, and the dev server's
`/wire` proxy already covers it.

Existing clients are untouched: `/wire`, TCP `--serve` (`p25 listen`,
`tools/signal_client.py`) and the vanilla page's `/ws` behave byte for
byte as before (the hub tests and the WebSocket/TCP identity test). TCP
has no signal-only form; it is LAN only, and the gateway will filter
kinds per user anyway.

**`PROTOCOL_VERSION` stays 1.** The endpoint adds no frame, kind or
command, only leaves frames out, as a quiet system would. `info.system`
and the control row's `nac` are optional fields: old clients ignore them,
and new ones default them (`""`, absent) for old servers.

**System name in `info`, NAC on the control row.** The page took the
system name from call events, which it no longer gets, so `info` carries
the `--system` name. The NAC is not known when the feed starts, only once
the control channel follower locks (`CcFollower::nac`, the first lock's
NAC, which every later lock must carry). `info` is sent once per
subscribe, so a page opened before the lock would never learn it; the
table comes every second, and the header already reads the control row
for the channel and the TSBK rate. So the control row carries `nac`, and
the header reads "CC 853.4500 · NAC 5FC · 39.9 msg/s" from it. This
departs from the issue's "NAC in `info`" for that reason.

Measured on a paced RUSH1M `--web --signal-debug --system srrcs` run, the
page's store and connection driven from Node: its socket got 1 hello, 297
`signal_event` (3 `info`, 2 `log`, 59 `table`, 233 `inspect`) and 297
`signal_data` frames, and no event, no audio and no frame containing
`source`. A `/wire` socket beside it got 191 events (89 `call_start`, 89
`call_end`, 7 `call_update`, 6 patch), 96 of them carrying `source`, and
16,037 audio packets. stdout was byte-identical to the RUSH1M baseline.

## Constellation radius (#278)

The point was `|p|/mean|p| · 64` at the decision's phase, with `p =
y·y*₋₁` the differential product. `|p| = A₋₁·A`, amplitude squared, so a
fade of 2 drew a point at 4× (and a 6 dB fade at 12 dB): voice channels,
whose AGC holds through simulcast nulls on purpose (#201), streaked
radially to the i8 clamp and the four clusters became an X.

BAAA-B's CQPSK carries its information in the phase change between
symbols (±45°, ±135°); the differential detector decides on the phase of
`p` alone. The constellation should show that phase as it is decided, and
the amplitude as the amplitude it is. Three options:

- phase only (unit radius): exact for the decision, but a deep fade and a
  clean symbol look alike, and the spread that tells noise from fading is
  gone;
- a wider span: still squared, only clipped later;
- **the square root**, `√|p| = √(A₋₁·A)`: the geometric mean of the two
  symbols' amplitudes, linear in amplitude. Chosen.

The radius is `√|p|` over its running mean (1/256 per data symbol, about
53 ms), times 64, at most 127, then projected at the Costas phase, so a
point past the edge keeps its angle (the old per-axis clamp pulled it to
a corner). Spread along the ring is phase error, the MER the decisions
see; spread across it is relative amplitude error, half what the product
showed. With white noise of rms σ per dimension and symbol, relative to
the amplitude, the radial spread is about σ/√2 (the mean of two
amplitudes' errors) and the angular spread about √2·σ radians (the
difference of two phases' errors): a channel with noise alone draws
clusters longer along the ring than across it, which is the differential
detector's noise doubling, not an artefact. Flat fading adds across the ring
only.

Tests: the radius scales linearly (1.5× amplitude to 96 units, 0.5× to
32) and a point far past the edge keeps its 22.5°; a CQPSK signal faded
0.5–1.5 at 40 Hz through the pipeline draws four clusters within 10° of
the diagonals, none clipped, with a radial spread equal to the symbols'
amplitude spread (the product's is over 1.7× it); noise-free points sit
within 2 units rms of the ideal (was 4).

A/B on RUSH1M, paced, inspecting 852.575 MHz for the whole run (10,162
points each; the same binary but for the mapping): radial spread 23.8 →
12.4 units rms, 5th–95th percentile 28–105 → 43–84, points at the edge
1.04% → 0.02%; 95th percentile off the diagonal 6.5° both. On 852.6875
(busier, cleaner) 8.2 → 4.1 rms, none at the edge either way.
