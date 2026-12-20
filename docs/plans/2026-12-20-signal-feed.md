# Signal Feed Design: the Engine Side of the Signal Debugger (#203)

Date: 2026-12-20
Status: proposed. Scope: the engine's signal feed, its wire messages and the
generated TypeScript types. Not in scope: the shadow receiver and tuning
knobs (next round), the React page (the round after), the gateway.
Background: `docs/plans/2026-12-20-scanner-clients-design.md` ("Signal
debugger", "Protocol"), board `docs/mockups/scanner-clients/SignalDebugger.dc.html`
(its numbers and labels are illustrative; the engine's are the truth).

## 1. Enablement

- **Flag:** `--signal-debug` on `p25 trunk`. It is hidden (`hide = true`),
  `requires = "server"` (`--serve` or `--web`), and documented only in
  `docs/TUNING.md` ("Signal feed"). The next round's knobs will use the same
  flag.
- **Built:** `TrunkedDecoderConfig.signal: Option<SignalFeedConfig>`, like
  `investigate`. `None` builds nothing: no spectrum buffers, no rings, no
  probes, no channel scopes.
- **Sources:** both live SDR and `--input`. With `--input`, `--web` and
  `--serve` already imply `--realtime`, so a recording plays at air speed
  and the page can be tested on RUSH. With `--no-realtime` the stream clock
  runs fast, so the rates scale with it and the hub drops the excess (§2.5).
- **Advertised:** `Hello` gains `features: Vec<String>` (`serde(default)`,
  left out when empty). It holds `"signal"` when the flag is on, so a client
  knows without probing. Old servers send no field, which reads as no feed.
- **Refused without the flag:** a `signal_subscribe` gets
  `signal_event {type: "refused", reason: "not_enabled"}`. The reason is a
  code; the message never names the hidden flag.

## 2. Protocol

`PROTOCOL_VERSION` stays 1: every addition is a new frame kind, a new
command variant or an optional field. The Rust types live in a new
`crates/wire/src/signal.rs`. Only one connection-level type changes:
`Command` gains `#[serde(other)] Unknown` (`ts(skip)`), so a newer command
is ignored, not logged as malformed. `hub::apply_frame` changes with it: it
now matches on the command, because `AudioFilter::from(Command)` stops
being total.

### 2.1 Commands (kind 4, JSON)

```jsonc
{"type":"signal_subscribe","window":"5m","inspect_hz":852737500} // inspect_hz optional
{"type":"signal_unsubscribe"}
```

- `window` is `"30s" | "5m" | "1h"` (`SignalWindow`). It sets the span of
  the table and of the frame class shares.
- Each `signal_subscribe` replaces the connection's previous one. Changing
  the inspected channel or the window means sending it again.
- An `inspect_hz` outside the usable band gets
  `refused {reason: "out_of_band"}`; the band feed continues uninspected.
  An in-band frequency with no receiver on it now (an idle voice channel, an
  alternate CC) is accepted. Its inspect state reads `"no_receiver"` until
  a pipeline runs there.
- Caps: at most **4 signal subscribers** (`refused {reason: "busy"}`) and
  **4 distinct inspected channels** engine-wide (`refused {reason:
  "inspect_busy"}`, band feed kept).
- A disconnect counts as an unsubscribe.

### 2.2 `signal_event` (kind 6, JSON, server to client)

`SignalEvent` is tagged by `type`, with `#[serde(other)] Unknown`. It is a
separate enum from `Event` because its floats would break `Event`'s `Eq`,
and because a separate kind lets a gateway filter it.

| type | when | content |
|---|---|---|
| `info` | reply to each subscribe | window; device (driver and model, or `"file"`: never a path or a serial number); sample rate; centre; spectrum axis (`first_hz`, `column_hz`, `columns`, `min_dbfs_hz`, `step_db`, `interval_ms`); constellation and eye scales; inspected channel, its modulation and state |
| `refused` | reply | `reason`: `not_enabled`, `busy`, `inspect_busy`, `out_of_band` |
| `table` | 1 Hz | `stream_ms`, window, `coverage_s`, the receiver strip (§3.5), and one row per channel (§3.2) |
| `inspect` | 4 Hz | `stream_ms`, frequency, loop profile, one loop point (§3.3), readouts |
| `frames` | 1 Hz | the inspected voice channel's last 144 frame cells and its class shares over the window (§3.4) |
| `log` | on subscribe (backlog), then as entries arrive | receiver log entries (§3.6) |

Numbers are rounded at the source: dB and hertz to 0.1, percentages to
0.01. That keeps the JSON short and the fixtures stable.

### 2.3 `signal_data` (kind 7, binary, server to client)

The payload is `subtype: u8 | stream_ms: u64 BE | body`. Receivers skip
unknown subtypes.

| subtype | body | scale |
|---|---|---|
| 1 spectrum row | `columns × u8` | dBFS/Hz = `min_dbfs_hz + step_db·q`; −170 and 0.5, so 0 to 255 covers −170 to −42.5 dBFS/Hz; clamped at both ends |
| 2 constellation | `channel_hz: u64 BE`, then `(i8 I, i8 Q)` pairs | CQPSK: 64 = the nominal magnitude of the differential product; C4FM: I = 21 × soft level, Q = 0 (the client draws a level histogram) |
| 3 eye | `channel_hz: u64 BE`, `samples_per_trace: u8` (11), then traces of `fraction: i8` and `samples_per_trace × i8` | 32 per level; `fraction` is the decision instant's offset from the centre sample, in 1/100 IF sample |

### 2.4 Rates and caps (stream clock)

| stream | rate | per message | source cap |
|---|---|---|---|
| spectrum row | 5/s (200 ms average) | 2,048 columns | n/a |
| table | 1 Hz | ≤ 64 rows | channels in the band |
| inspect | 4 Hz | 1 loop point | n/a |
| constellation | ~252 points/s (every 19th data symbol), sent at 4 Hz | ≤ 64 points | the scope keeps the newest 64 |
| eye | ~100 traces/s (every 48th symbol), sent at 4 Hz | ≤ 25 traces | the scope keeps the newest 25 |
| frames | 1 Hz | 144 cells | n/a |

`columns` is fixed at `min(2048, bins in the usable band)`. At 6 MS/s that
is 2.34 kHz per column, about five columns per 12.5 kHz channel; the client
resamples for display. Longer waterfalls (5 min, 1 h) are averaged by the
client from the 5/s rows, so the engine keeps no spectrum history.

### 2.5 Delivery and lagging clients

- The decode thread hands each snapshot to the sink
  (`DecoderEvent::Signal(Box<SignalSnapshot>)`). `Servers` in
  `crates/p25/src/feed.rs` passes it to a new `crates/p25/src/signal.rs`,
  which encodes it once per variant: one spectrum row; one table per window
  in use; inspect, frames and binary data once per inspected channel.
- `Hub::send_signal(frame, wants)` sends to the clients whose subscription
  `wants` it (its window, its inspected channel), with `try_send`, and only
  while the client's queue holds fewer than **`SIGNAL_QUEUE_WATERMARK` = 24
  frames**. Otherwise the frame is skipped for that client and counted. It
  never blocks and never disconnects. Audio and call events keep the queue's
  existing policy (240 frames, then drop the client).
- In effect the newest snapshot wins: a lagging client is at most 24 frames
  stale, and once its queue drains it gets the next snapshot, never a
  backlog. Clients spot gaps by `stream_ms`.
- **Bandwidth per subscriber**, inspecting a voice channel: spectrum
  10.3 kB/s, table about 6 kB/s (30 rows), inspect 1.6, frames 1.5,
  constellation 0.6, eye 1.3. That totals about 21 kB/s (170 kbit/s), or
  about 16 kB/s with nothing inspected. One Opus call is about 1.5 kB/s.

## 3. Measurements

The library gets `crates/trunker/src/signal/`: `mod.rs` (`SignalFeed`,
`SignalControl`, `SignalSnapshot`), `spectrum.rs` (`BandSpectrum`),
`history.rs` (`SecondRing`, window aggregates), `probe.rs`
(`SignalProbe`), `strip.rs` (`FrameStrip`) and `log.rs` (`ReceiverLog`).
The p25 crate maps snapshots to wire types, as `CallBook` does for calls;
the library does not depend on `trunker-wire`.

### 3.1 Band spectrum and waterfall

- **Tap.** Add `Channelizer::last_spectrum(&self) -> &[Complex<f32>]`. It
  returns the N-point forward FFT the channelizer already computes for
  every block (`push_to_filter_bank`). `TrunkedDecoder::process_cc_block`
  reads it right after `completed_block()`, only while the feed is active,
  and only on every **4th block** by block index (`SPECTRUM_BLOCK_STRIDE`).
  That is about 55 spectra/s at 6 MS/s (N = 32,000) and 50/s at 2.4 MS/s
  (N = 12,800). The bin spacing is Δ = 24 kHz / M = 187.5 Hz at the
  supported rates.
- **Window.** The block's FFT is rectangular. A periodic Hann window is
  applied in the frequency domain:
  `Xh[k] = 0.5·X[k] − 0.25·(X[k−1] + X[k+1])` (indices circular). This is
  exact for the N-sample block, costs O(N), and brings the sidelobes from
  −13 dB to −31 dB, so a strong carrier does not raise the floor 50 kHz
  away. A second, windowed FFT would cost as much as the channelizer's own.
- **Average.** `|Xh[k]|²` accumulates in `f32` per bin. Every 200 ms the
  accumulator becomes a PSD,
  `PSD[k] = mean|Xh[k]|² / (0.375·N²·Δ)` in units/Hz, with 0 dBFS = `|x|²`
  of 1.0 (the `SymbolQuality` reference; 0.375 is the Hann power sum).
  Then it is reset.
- **Columns.** The PSD is fftshifted (negative offsets on the left) and cut
  to the usable band (`sdr::passband::UsableBand`). Bins are split
  integer-evenly into `columns`, each column is the mean of its bins'
  linear PSD, and that mean is quantized as in §2.3. The axis is the
  radio's nominal axis, without the LO correction; the table's channel
  frequencies are corrected (§3.2).
- **Cost when subscribed:** 3 taps, a norm and an add on about 1.8 M bins/s
  at 6 MS/s, about 0.3% of a core. To be measured (§6). When unsubscribed
  nothing is read.

### 3.2 Channel table (1 Hz, window aggregates)

**Rows.** A row is every channel the engine knows in the usable band: the
control channel being followed (`CcFollower::frequency`), the alternates
(`CcFollower::candidates`), every voice channel with a running pipeline,
and every voice channel heard within the window. Each row has a role:
`control`, `alternate_control`, `voice` (with `talkgroup`, and `encryption
{algorithm_id, algorithm}` when the call is labelled encrypted) or
`voice_idle`. Rows never carry a source unit, and nothing from a user's
library.

**Per-second records.** `SecondRing` keeps up to 3,600 seconds of
`ChannelSecond` per channel, sparse: only channels with data that second.
At SRRCS load that is about 5 MB. Window figures are ratios of sums over
the seconds in the window, never means of dB. `coverage_s` is the number
of seconds actually measured: records exist only while someone subscribed.

| column | tap | computation |
|---|---|---|
| power dBFS | §3.1 PSD, 1 s average | `P = Σ PSD[k]·Δ` over \|f − f_c\| ≤ 6.0 kHz (the receive filter's zero, #165), where f_c = nominal frequency + LO correction (`LoError::offset_hz`), as the channelizer taps it. Signal plus noise. |
| SNR dB | same | N0 = the noise density from the reference bins: offsets 6.25 to 100 kHz on both sides of f_c, minus ±6.25 kHz around every known channel, ±2 kHz around the capture centre (DC blocker), and bins outside the usable band. N0 is the **20th percentile** of those bins' 1 s PSD, divided by the Gamma(K) bias of that percentile (Wilson–Hilferty: `(1 − 1/(9K) − 0.8416/(3√K))³`, K = spectra averaged). The low percentile tolerates other systems' carriers in up to 80% of the region. `C = P − N0·(band bins·Δ)`, `SNR = C / (N0·4800 Hz)`: Es/N0. `null` with fewer than 64 reference bins or C ≤ 0. |
| MER dB | `ChannelPipeline`, per data symbol (§3.3, `data_symbol` hook) | CQPSK: y = the differential product after the Costas loop; u = the nearest ideal point (±45°, ±135°) on the unit circle. Sums n, `S2 = Σ\|y\|²`, `C = Σ Re(y·u*)`. With the least-squares scale R = C/n, MER = `10·log10((C²/n) / (S2 − C²/n))`. C4FM: the same on the soft level x against d ∈ {±1, ±3}: sums of x², x·d, d². The sums merge exactly. `null` under 1,000 symbols. |
| impaired % | voice events' `EventQuality` on the decode thread | `CallQuality` semantics, the same as `--quality`: (repeated + muted + lost) / expected. Per-second records keep the class counts and the fill and source-erasure moves apart, and the window applies the moves after summing; only a run that straddles the window's start is miscounted. |
| sync losses | voice: `EventQuality.sync_losses`; CC: `ChannelPipeline::sync_timeout_resets` delta plus `CcLost` | Voice counts transmissions that missed at least one LDU; the CC counts sync resets plus losses. |
| offset Hz | `ChannelPipeline::carrier_offset_hz()`, read per block or batch while synced | Mean over synced seconds. This is the carrier's offset after the LO correction. |

Power, SNR, MER and offset are averaged over the seconds the channel was
*on*: voice with at least one voice event in the second, the CC while
locked, alternates always (so a stray carrier there shows).

**Expected relation (measured for this design).** Clean CQPSK with the
SRRCS pulse plus AWGN, through `CqpskDemodulator`, gives complex MER
≈ Es/N0 − 3.7 dB from 10 to 25 dB Es/N0: 3.0 dB because the differential
product carries two symbols' noise, 0.7 dB from the receive filter's noise
bandwidth (`RX_EFFECTIVE_NOISE_BANDWIDTH_DB`). Measured: Es/N0 10, 20 and
25 dB gave MER 6.4, 16.2 and 20.9 dB; noise-free gave 30.5 dB, the floor of
the pulse's ISI and the loops' jitter (the phase-only floor is 34.8 dB,
the 1.1° of `CQPSK_PHASE_ERROR_FLOOR_RAD`).

So on a clean channel MER reads about 4 dB below SNR. A larger gap is
distortion the spectrum cannot see: simulcast delay spread, multipath or
co-channel interference. TUNING.md states this next to the table.

### 3.3 Inspected channel (4 Hz)

**Where it runs.** The CC in `ControlReceiver` on the decode thread; a
voice channel in `VoiceChannel` on its voice thread. Each measured channel
has an `Arc<ChannelScope>`: `mode: AtomicU8` (`Off`, `Measure` for the
table's MER and offset, `Inspect` for everything here) and
`Mutex<ScopeBuffers>` (pending MER sums, offset samples, constellation
points, eye traces, loop points, each capped per §2.4). The
`ChannelManager` hands a new voice thread the scope for its frequency at
spawn, so a channel respawned on the same frequency stays inspected.

**Zero cost when off.** Per block (CC) or IQ batch (voice), one `Relaxed`
load of `mode`. `Off` runs the existing `process_sample` (`NoProbe`).
Otherwise `process_sample_probed(&mut SignalProbe)` runs, a second
monomorphization of the same code: per-sample work happens only inside
`SignalProbe` (inspect-only work behind its `Option<InspectState>`), and
after the batch the thread locks the scope once to append. Without the
flag there is no scope: an `Option::None` branch per block.

**New hook.** One addition to `dsp/probe.rs`:
`fn data_symbol(&mut self, level: f32, corrected: Option<Complex<f32>>)`.
`ChannelPipeline` calls it where it adds to `symbol_quality`, so only for
symbols inside data units. `corrected` comes from a new
`CqpskDemodulator::last_corrected()`, the Costas output that is stored per
symbol as `last_level_error` already is. That store is the only change on
the production path, and it does not touch any decision.

| readout | probe hook | computation |
|---|---|---|
| constellation | `data_symbol` | every 19th data symbol, scaled per §2.3 |
| eye (CQPSK) | TP3 `rx_filter`, TP4 `gardner`, TP6 `carrier` | per IF sample, `s[n] = wrap(arg(y[n]·conj(y[n−5])) − φ_costas)·4/π`. y is the receive filter output (the AFC is ahead of it); φ_costas is the Costas phase, a rotation per symbol. Every 48th symbol a trace of 11 samples centred on the sample nearest the Gardner on-time instant (`GardnerTed::on_time_delay`), completed as later samples arrive, with the fractional offset. |
| eye (C4FM) | TP10 `c4fm`, TP7 `slicer` | TP10's integrate-and-dump output is already in levels; traces centre on the sample where TP7 fires |
| AFC offset Hz | TP6 `afc_offset_hz` | mean over the 250 ms |
| Costas error, ° rms | TP6 `CostasLoop::last_error` | rms over the 250 ms, radians to degrees |
| timing error | TP4 `GardnerTed::last_error` | rms over the 250 ms, in TED units as TP4 records them |
| AGC gain dB | TP2 `Agc::gain` | mean of 20·log10(gain) |
| symbol rate error, ppm | TP4 `GardnerTed::omega` | `(5 / mean ω − 1)·10⁶`: positive means the transmitter's clock is fast against ours. It should track the LO ppm, since one crystal drives both. |
| bits corrected / min | `FrameQuality.corrected_bits` (decode thread) | voice: Σ eT over the window per on-minute |
| CRC failures / min | CC `ReceiverEvent::Error(CrcMismatch)` (decode thread) | CC only; TSBK trellis corrections are not exposed (deferred) |
| loop profile | which constructor built the pipeline | `control` (`ReceiverParams::production`) or `voice` (`production_voice`, #201) |
| sync, NAC | `ChannelPipeline::current_nac`, sync events | as the pipeline sees them |

Loops a modulation lacks (C4FM has no Costas loop and no AGC) are `null`.

### 3.4 Voice frame classes

`FrameStrip` runs on the decode thread from the voice events'
`EventQuality`, in sample order: the decoder's own frame quality,
unchanged.

- Cells: `clean`, `corrected`, `repeated`, `muted`, `silence`, `fill`,
  `source_erasure`, `lost`, `encrypted`. A frame of a transmission counted
  as encrypted is shown as `encrypted` alone: labelled, nothing else shown,
  never decoded.
- **Lost** is what the code counts in `EventQuality.lost_frames` (the
  `LduTracker`): frames of LDUs missed within a transmission, and frames
  missing from LDUs that synced but decoded fewer than 9 (a failed Golay
  decode, or sync lost mid-LDU). They are inserted as `lost` cells before
  the frame that reported them.
- **Muted** is `FrameClass::Muted`: the vocoder replaces the frame with
  comfort noise because its error-rate term εR exceeds 0.0875
  (TIA-102.BABA-A §7.8). εR climbs with consecutive bad frames, so "muted
  after too many repeats" (#203) is how this rule shows on air.
- **Fill and source erasures** (#221, #224) are proven only after the fact.
  When an event moves frames, the strip relabels its newest cells of those
  classes, walking back.
- **Shares** over the window come from the same per-second `CallQuality`
  records as the table (§3.2), plus the encrypted frame count.

### 3.5 Receiver strip (in `table`)

| field | source |
|---|---|
| device, sample rate, centre | `RadioDescription` (driver, model), or `"file"`; sent in `info` |
| ADC overloads (window) | SDRplay's `overload_count`, exposed by adding `overload_count: Option<Arc<AtomicU64>>` to `SdrStatsHandles`; `null` for Soapy and files (not reported) |
| SDR overflows (window) | `SdrStatsHandles::overflow_count` deltas. These are overflow *events*: no source counts the samples lost. `null` for files. |
| dropped IQ batches (window) | `ChannelManager` (voice threads lagging, live only) |
| LO correction ppm | `ChannelManager::lo_error()` |
| investigate buffer | `InvestigateHandle::window_seconds`, `memory_bytes`, or `null` |
| voice channels active | `ChannelManager` |
| CPU | **omitted.** std has no portable process CPU time: it would take `/proc` on Linux and `GetProcessTimes` on Windows, platform code for a figure `top` already shows. The overflow and dropped-batch counts are the symptoms of falling behind, and they are shown. |

### 3.6 Receiver log

`ReceiverLog` is a ring of 256 typed entries. It records whenever the flag
is on, so a page opened later sees recent history; entries are rare and
cost nothing measurable. Each entry has `timestamp_ms` (wall),
`stream_ms`, `kind` and optional `frequency_hz`, `talkgroup`,
`algorithm_id`, `algorithm`, `count` and `ppm`. There is no free text, so
no field can carry a unit ID or a library name. Kinds: `started` (rate,
centre, channel count); `cc_acquired`, `cc_lost` (`FollowEvent`);
`cc_sync_reset`; `voice_sync_lost` (count = LDUs missed); `crc_failures`
(a per-minute summary of the CC's count); `lo_correction` (when it moves
by ≥ 0.05 ppm); `encrypted_call` (frequency, talkgroup, ALGID, from the
call's crypto fields); `sdr_overflow`, `adc_overload`, `voice_cap` (calls
dropped), `iq_batches_dropped`.

Each kind per channel is limited to one entry per 10 s, with the rest
summed into `count`, so a fading channel cannot flood the log. Nothing
from a user's library, no grants per call, no unit IDs.

## 4. Threading and state

| thread | owns | talks to |
|---|---|---|
| decode | `SignalFeed`: `BandSpectrum`, `SecondRing`, `FrameStrip`s, `ReceiverLog` writer, CC `SignalProbe`, the cadence clock | reads `SignalControl.generation` (atomic) each block; locks each scope once per 250 ms; emits snapshots to the sink |
| voice (each) | its `SignalProbe` | appends to its scope once per batch (≈ every 4.5 ms) |
| TCP reader / WebSocket session | nothing new | `apply_frame` updates the client's subscription and `SignalControl`, and returns replies (`info`, `refused`, the log backlog) |
| TCP / WebSocket writer | unchanged | drains the client queue |

- **`SignalControl`** (`Arc`, built only with the flag) holds the
  subscribers by client, the static `SignalInfo`, the log ring,
  `active: AtomicBool` and `generation: AtomicU64`. A subscription change
  bumps `generation`. At the next block the decode thread reads the
  inspected set and sets each scope's mode. No lock is taken per block when
  nothing changed.
- **Replies.** `apply_frame` returns them. The TCP reader `try_send`s them
  on the client's queue (it gets a clone of the sender); the WebSocket
  session returns `Reply::Send`. Replies are built from `SignalControl`
  alone, so they never wait on the decode thread.
- **History is cheap:** per-second aggregates (§3.2), not samples. The ring
  keeps its records after the last unsubscribe (memory only, no CPU), so a
  reopened page shows what was measured before, with `coverage_s` showing
  the gap. The loop time series is not kept by the engine: the client
  holds what it received (1 h at 4 Hz is 14,400 points).
- **Never blocking:** every path the decode thread or a voice thread takes
  is a `try_send`, an atomic, or a short uncontended mutex held to copy a
  few hundred bytes. No allocation in steady state: buffers are reused and
  the ring recycles its oldest second.

## 5. Determinism and gold safety

- The feed never writes to the decoder's `out` (JSON lines, stats). It
  only emits `DecoderEvent::Signal` to the sink, which every other sink
  ignores.
- `SignalProbe` only reads. The `NoProbe` and `SignalProbe` instances run
  the same float operations in the same order: Rust neither reorders nor
  fuses them. So decisions, events and audio cannot differ. The one new
  production store (`last_corrected`) is never read on the decode path.
- `IqDelivery::Lossless` file decodes stay ordered by the existing sync
  points. The feed adds no sync and no wait.
- Tested three ways (§6, test 1), then on the gold recordings (§6,
  measurement 1).

## 6. Tests and measurements the implementer delivers

Unit and integration tests:

1. **Byte-identical output.** `crates/trunker/tests/signal_feed.rs` decodes
   the synthetic wideband capture of `trunk_synthetic.rs` (CC plus voice,
   synthetic unit IDs) with `--json-output --quality` semantics three
   ways: `signal: None`; the feed with no subscriber; the feed with a
   subscriber (set through `SignalControl`) inspecting the voice channel
   and the CC. The `out` bytes are equal, and the subscribed run produced
   spectrum rows (5 per stream second ± 1), tables (1/s), inspect events
   and frames.
2. **No unit IDs.** Every signal snapshot of that run, serialized, lacks
   the synthetic unit ID's decimal form.
3. **MER.** Clean CQPSK (`cqpsk_modulate_with`, `MeasuredSrrcs`) plus AWGN
   at Es/N0 of 10, 15, 20 and 25 dB through `CqpskDemodulator` with
   `SignalProbe`: MER within ±1 dB of Es/N0 − 3.7 dB; noise-free MER
   ≥ 29 dB. C4FM (`c4fm_mod`): MER falls monotonically with Es/N0; the
   measured curve goes in TUNING.md and is checked to ±1 dB.
4. **Spectrum.** A tone at a set offset lands in the expected column (±1),
   negative offsets included; a −30 dBFS tone reads −30 ± 0.2 dB of band
   power; white noise of known density reads it to ±0.3 dB per column;
   quantization clamps at 0 and 255; Hann sidelobes 50 kHz from a
   full-scale tone are 60 dB down.
5. **SNR.** A synthetic CQPSK carrier plus white noise at Es/N0 of 10, 20
   and 30 dB reads SNR to ±1 dB, also with other carriers covering half of
   the reference bins; fewer than 64 reference bins give `null`.
6. **Inspect.** Noise-free constellation points lie within 8 units of the
   four ideal points; eye traces at the centre sample within 0.2 level of
   ±1 and ±3; a +300 Hz carrier offset reads within ±10 Hz once settled;
   point and trace rates are 4800/19 and 4800/48 per second (±2%).
7. **Frame strip.** Scripted `EventQuality`s give exactly the expected 144
   cells: lost insertion, fill and source-erasure relabels, encrypted.
8. **Window aggregates.** Ratio-of-sums against hand sums; window edges;
   `coverage_s` with gaps; the fill move inside and across the window
   start.
9. **Protocol.** Round trips of every new command, `SignalEvent` and
   `SignalData` subtype; an unknown command is ignored and keeps the audio
   filter; an unknown `SignalEvent` type and subtype are skipped. Hub
   tests: `not_enabled`; the subscriber and inspect caps; unsubscribe and
   disconnect clear `SignalControl.active`; per-window and per-channel
   routing; a **lagging client** (queue at the watermark) gets no signal
   frames, is not dropped, keeps its audio, and gets the next snapshot
   once it drains.
10. **Fixtures and TypeScript.** New golden fixtures for each new command,
    each `SignalEvent` type, each `SignalData` subtype and a `hello` with
    `features` (`TRUNKER_REGENERATE=1 cargo test -p trunker-wire`).
    `constants.ts` gains kinds 6 and 7, the subtypes and the scales;
    `framing.ts` decodes them into `signal_event` and `signal_data` (with
    `unknown_signal_event`) through a new `src/signal.ts`; `pnpm test`
    decodes every fixture.
11. **Python client.** `tools/signal_client.py` (stdlib, TCP `--serve`)
    subscribes, counts frames per kind and subtype per second and prints a
    summary; unit tests under `tools/`.

Measurements, with the results in the PR:

1. **Gold.** RUSH1M through `tools/decode.py` with `--signal-debug --serve
   127.0.0.1:<port> --no-realtime --json-output --quality`, with
   `signal_client.py` subscribed and inspecting a busy voice channel:
   stdout byte-identical to the baseline entry. Then once on full RUSH:
   the `rush_hour_gold` digest unchanged (`TRUNKER_RUSH_JSONL`).
2. **Cost.** CPU time on RUSH1M in ABBA order: main, flag off, and flag on
   with no subscriber agree within noise (≤ 1%). Flag on and inspecting:
   reported, target ≤ 3%, with the spectrum's share.
3. **Memory.** `SecondRing` after an hour at RUSH load (or extrapolated
   from RUSH), target ≤ 8 MB.
4. **Live.** One run on the lab SDR at 6 MS/s with `signal_client.py`:
   rates as specified, no drops at one subscriber, SNR and MER of the CC
   and of a voice channel noted.

## 7. Deferred

The shadow receiver and the tuning knobs (next round, same flag). The React
Signal page (the round after); its Investigate save and "record 30 s IF
clip" buttons wait for the investigate request to move into wire.
Admin-only filtering of kinds 6 and 7 at the gateway. TSBK trellis
corrections per minute (needs `p25/trellis.rs` to report them). Spectrum
zoom and span selection, engine-side waterfall history, and the
image-frequency ("alias mirror") flag, which the client can compute from
the rows. A CPU readout. Signal history across restarts. Several systems
per engine.

## Questions for the maintainer

1. **History when nobody watches.** Following "off until subscribed", the
   table's 5 min and 1 h windows fill only while someone subscribes
   (`coverage_s` shows how much). Should the cheap per-channel aggregates
   (about 0.3% of a core, to be measured) run whenever `--signal-debug` is
   on, so the 1 h window is full when the page opens?
2. **MER display.** The design sends the measured MER of the differential
   product, which reads about 3.7 dB below SNR on a clean channel. TUNING.md
   documents that gap, and a larger one is the diagnosis. Show it raw (the
   plan), or as an Es/N0 equivalent (+3.7 dB) so a clean channel reads
   MER ≈ SNR? The board's "EVM" column would show MER in dB, or
   −MER as EVM dB.
3. **Log always on.** The receiver log records whenever the flag is on (it
   is rare and cheap), not only while subscribed. Is that acceptable?
4. **Flag name.** Is `--signal-debug` the name for both this feed and the
   next round's knobs?
