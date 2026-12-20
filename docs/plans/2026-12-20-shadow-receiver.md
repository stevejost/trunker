# Shadow Receiver Design: Developer Tuning for the Signal Debugger (#203, #274)

Date: 2026-12-20
Status: design, revised after the RF and Graybeard reviews (§11). Scope:
the shadow receiver, its knobs and wire messages, and #274's two
readouts; not the React page or the gateway (#258). Background: the
scanner clients design ("Signal debugger"), `2026-12-20-signal-feed.md`
(#270), and the board `SignalDebugger.dc.html` ("Developer tuning"; its
knob names and values are illustrative).

## 1. Decisions in brief

A **session** (owner, frequency, overrides) runs a **reference twin** and a
**shadow** beside the inspected channel's live receiver, **inline on the
live receiver's own thread**, fed the very slice of IF the live receiver
just consumed. The twin is built from the live profile's
`ReceiverParams`; the shadow from the same plus the session's overrides.
Both start on the same block with the same seed, so the comparison is
shadow against twin, like for like, from wherever they start; when they
start with the live receiver (lockstep), the twin *is* the live receiver,
computation for computation. They yield readouts only. Knobs are an
**allowlist over `params::registry`**, sent by the engine. Nothing reaches
the live chain; all of it sits behind the hidden `--signal-debug`, is
never persisted, and is documented in `docs/TUNING.md` only.

## 2. The shadow receiver

### 2.1 Input: inline, the same samples

- **Control channel:** `process_cc_block` hands the feed the
  `if_samples[..consumed]` the live CC pipeline just ran (a retune in
  mid block ends the slice there), with the block's first wideband sample
  and stride. This is where the probe already runs (`take_cc_probe` /
  `return_cc_probe`).
- **Voice channel:** the voice thread runs the pair over each `IqBatch`
  right after the live pipeline, next to its probe. A batch dropped under
  live delivery is dropped for all three alike.
- No thread, queue, second tap or copy. A slow shadow slows the thread
  it runs on; the cost (§7) is small and measured.

### 2.2 Build

- Params: `ReceiverParams::production()` (control) or
  `production_voice()` (voice); the shadow's then take each override
  through `registry::set`. Pipeline: `ChannelPipeline::with_params_at_if`
  with the live receiver's `PipelineConfig` (modulation, NID policy, sync
  timeout); `set_voice_frequency` for voice.
- **Seed.** In lockstep (the live pipeline has run no sample yet) both get
  the live receiver's own seed, exactly (`ControlReceiver` and the voice
  scope keep the `LoError` they started with). Mid-stream, once the live
  AFC is settled, both get `seed_lo_error(LoError::from_offset(tap
  correction + AFC, f))` then `seed_carrier_offset(AFC)`: the carrier
  where live has it, the clock ppm kept. Before that, the original seed.
  Seeding reads live; nothing flows back (§7).
- **Outputs, and nothing else:** each chain has a `SignalProbe`
  (constellation, eye, loops, lock), a `VoiceQualityTap` (voice), and
  cumulative totals: `CallQuality` (frame classes, sync losses, symbols),
  TSBKs and CRC failures (CC), and the time to its first accepted NID.
  Voice symbol sums are taken at the chain's own quality events, as live
  takes them. Every `ReceiverEvent` is dropped after counting: no call
  stream, audio, vocoder, CC follower, grants, JSON, recorder or
  investigate. Link control (unit IDs) never leaves the chain; encrypted
  frames are classed `encrypted`, never decoded.
- Voice: the thread writes the shadow's probe data and both totals into
  its `ChannelScope` once per batch; the decode thread takes them at the
  4 Hz inspect cadence, as it takes the live probe's.

### 2.3 Lifecycle

`SignalControl` holds `shadow: Mutex<Option<Session>>` (owner key,
frequency, overrides, generation). Every change bumps the feed's
generation; the feed's `refresh` hands the session to the inspected scopes
(`inspect_only`), and keeps it for the CC.

| event | session | chains |
|---|---|---|
| first accepted `signal_tune` | created, owner = this subscription | built at the next block (CC) or batch (voice) if a live receiver runs, else `no_receiver` |
| later `signal_tune` | override set or replaced | rebuilt cold at the next block (new epoch) |
| new live receiver on the frequency (voice spawn, CC tune) | kept | built with it: lockstep |
| live receiver torn down (call ends, CC retunes away) | kept | gone with it; state `no_receiver` |
| `signal_tune_reset`; owner changes `inspect_hz`; owner unsubscribes or disconnects | ended | dropped |
| owner changes only its window | kept | kept |

- **One session** in the engine (an `Option`). Other subscribers
  inspecting the same frequency see its readouts but cannot tune it
  (`shadow_busy`).
- The session has no profile: overrides are absolute registry values over
  whichever receiver runs on the frequency (control or voice).

### 2.4 Comparison: cumulative totals, shadow against twin

- Totals count from the epoch (the block the chains were built on). The
  `compare` carries `span_s` and one side per chain; clients derive rates.
- With no effective override, shadow == twin always; in lockstep, twin ==
  live (exactly: same samples, params, seed and code).
- Mid-stream, both chains acquire alike from the same seed, so their
  difference is the knobs', not the warm-up's. Each side reports
  `acquired_ms`, the time from the epoch to its first accepted NID
  (`ReceiverEvent::Nid`, integrity ok; not the first frame sync, which
  can be rotated or false in the first 72 symbols).
- CQPSK `mer_db` is calibrated for the default receive filter on the
  measured pulse (`RX_EFFECTIVE_NOISE_BANDWIDTH_DB`,
  `CQPSK_PHASE_ERROR_FLOOR_RAD`): the shadow side sends it `null` while
  any `rx_filter.*` override is active; compare `phase_error_deg` then,
  the sensitive figure above about 30 dB MER anyway.

## 3. Knobs

`signal/knobs.rs` holds `SHADOW_KNOBS`: registry key, safe min and max,
scale (`linear` or `log`), modulation, whether it acts only while
acquiring, and whether the control channel gets it. The registry supplies
the doc (with the unit), kind (real, integer, flag), get, set and range;
every safe range lies inside the registry's and holds the live values
(tested). Keys are the registry's, so `p25 debug probe --set <key>=<value>`
reproduces a session offline.

| key | live control / voice | safe range, scale | note |
|---|---|---|---|
| `costas.alpha` | 0.008 / 0.008 | 0.001 to 0.05, log | |
| `costas.error_clip` | 1 / 1 | 0.25 to 4, linear | |
| `costas.normalize_detector` | 0 / 0 | 0 or 1 | also scales the loop gain by about 0.64 on SRRCS |
| `gardner.gain_mu` | 0.012 / 0.003 | 0.0015 to 0.05, log | damping floor |
| `gardner.gain_omega` | 2e-6 / 2e-6 | 0 to 1e-5, linear | damping floor |
| `gardner.acquisition_gain_mu` | 0.1 / 0.1 | 0.01 to 0.3, log | acquisition only |
| `agc.alpha` | 0.005 / 0.001 | 1e-4 to 0.02, log | |
| `afc.tracking_gain` | 1/2400 / 1/2400 | 0 to 0.004, linear | |
| `afc.costas_hold_symbols` | — / 360 | 0 to 4800, linear | voice only |
| `rx_filter.passband_edge_hz` | 4000 / 4000 | 2500 to 5500, linear | spec filter only |
| `rx_filter.stopband_edge_hz` | 6000 / 6000 | 4500 to 7000, linear | spec filter only |
| `rx_filter.taps` | 51 / 51 | 21 to 101, linear, odd | |
| `rx_filter.rrc` | 0 / 0 | 0 or 1 | |
| `c4fm.initial_outer_deviation_hz` | 1800 / 1800 | 1200 to 2400, linear | C4FM only, acquisition only |

All but the last are CQPSK only. Live values are read from the live
profile's params (`rx_filter.rrc` follows the process switch), never
hard-coded. Checks beyond the ranges, each refused as `out_of_range`, on
the params the overrides make over both profiles:

- `registry::validate`; `rx_filter.taps` odd;
- stopband − passband ≥ 500 Hz, a sanity floor on the designed taper
  (the Blackman window limits the realised transition to about
  5.5 × IF / taps, 2.6 kHz at 51 taps; below that the edges mostly move
  the centre);
- with `rx_filter.rrc` 1, no passband or stopband override (no-ops);
- Gardner damping ζ = μ·S / (2·√(ω·S)) ≥ 0.3 when ω > 0, S the detector
  slope 0.68 (live: 3.5 control, 0.87 voice).

Left out: `decimation.*` (the shared channelizer feeds the IF), the
bench-only sync timeouts, `agc.reference`, the Costas clamps,
`costas.beta` (rings into the clamp at low alpha; the AFC already
integrates; #108 measured no gain), `afc.coarse_blocks` (acts only on an
unseeded chain with no sync, which a seeded shadow never is), sync and
framing thresholds and `voice.soft_decision` (decoder policy; later).

## 4. Protocol

`PROTOCOL_VERSION` stays 1: new command variants, a `SignalEvent` type,
refusal reasons and optional fields, all in the existing kinds 4, 6 and 7.

**Commands (kind 4)**; an older server ignores them (`Command::Unknown`),
and a client treats an `info` without `knobs` as "no tuning".

```jsonc
{"type":"signal_tune","param":"gardner.gain_mu","value":0.006}
{"type":"signal_tune_reset"}
```

**Replies.** An accepted tune or reset gets `{type: "shadow",
frequency_hz, overrides: [{param, value}], active}` (kind 6; `active`
false after a reset). Refusals use `refused`
with new reasons:

| reason | when |
|---|---|
| `not_enabled` | no `--signal-debug` (existing) |
| `no_inspection` | no subscription, or one without `inspect_hz` |
| `unknown_param` | not a knob for the decode's modulation |
| `out_of_range` | outside the knob's safe range, NaN or infinite, a fraction for an integer or flag, or failing a check of §3 |
| `shadow_busy` | another subscription owns the session |

**`info`** gains `knobs: {control: [Knob], voice: [Knob]}` for the decode's
modulation, `Knob {param, doc, kind, live, min, max, scale,
acquisition}`. Live values are fixed per profile for the life of the
process, so `info` carries them once.

**`inspect`** gains two optional fields:
- `sync: {state: "locked" | "searching", losses}` (#274, §6), while a
  receiver runs;
- `shadow` while a session is on the frequency: `state` (`acquiring`,
  `receiving`, `no_receiver`), `overrides`, `epoch_ms`, the shadow's
  `readouts`, `constellation`, `eye` and `sync` (same scales as live), and
  `compare: {span_s, reference: CompareSide, shadow: CompareSide}`, a side
  being `{acquired_ms, symbols, mer_db, phase_error_deg, frames:
  FrameCounts | null, sync_losses, tsbks, crc_failures}` (frames `null`
  on the CC, TSBK and CRC fields `null` on voice).

**`table` rows** gain `tsbks` and `tsbk_per_s` (#274, §6), on control
rows only.

Types in `crates/wire/src/signal.rs`, new fields `serde(default)`; TS by
`TRUNKER_REGENERATE=1 cargo test -p trunker-wire --lib typescript`; golden
fixtures for each new command, event, refusal and field.
`tools/signal_client.py` gains `--tune [MS@]key=value` and `--reset MS`.

## 5. Logging

Each accepted tune, in `SignalControl` on the connection thread:
`tracing::info!(target: "trunker::signal", param, old, new, frequency_hz,
"shadow knob changed")`, `old` being the session's previous override or
"live". Session start and end log likewise, with the reason. The hub's
line carries the peer, as for subscribes. The receiver log ring holds
receiver events only, so tunes are not in it: they are in
`inspect.shadow.overrides` and the tracing log. No unit ID, talkgroup or
call content in any of these.

## 6. #274: TSBK rate and lock state

- **TSBK rate.** `ChannelSecond` gains `tsbks`: CRC-good TSBKs the CC
  pipeline decoded that second (`ReceiverEvent::Tsbk`, counted in
  `process_cc_event` before follower filtering: a receiver figure).
  Control rows carry `tsbks` (window sum) and `tsbk_per_s`: the TSBKs of
  the seconds the follower was locked on that frequency over those seconds
  (the row's `locked`, not the symbol framing), to 0.1; absent on other
  rows.
- **Lock state** comes from the probe, with no pipeline change:
  `SignalProbe` counts IF samples (`if_sample`) and notes the last
  `data_symbol` (which fires only in a data unit): `locked` if one came
  within `LOCK_HOLD_SAMPLES` = 2,400 (100 ms; a CC's sync gaps are 5 ms, a
  voice coast about 7 ms, a missed LDU 180 ms), else `searching` (also a
  voice channel between transmissions). This is symbol framing, not the
  follower's lock.
- **Losses**, one definition for live, twin and shadow, counted from the
  receiver's (or the inspection's) start: CC, transitions of the 100 ms
  detector from locked to searching; voice, the `VoiceQualityTap`'s
  `sync_losses` (transmissions that missed an LDU), since the detector
  cannot tell a loss from the end of a transmission.

## 7. Safety, determinism, cost

- **No mutable path to live objects.** `ReceiverView` stays all shared
  references; the chains own their pipelines, taps and probes, and read
  the live pipeline only to seed. The shadow's carrier estimate never
  reaches `update_lo_error`, `heartbeat.record_carrier` or
  `ChannelManager::set_lo_error` (tested: the LO ppm is unchanged with a
  session open). Nothing under `dsp/`, `p25/`, `vocoder/`, `params/` or
  `pipeline.rs` changes.
- **No panic inline.** A chain runs on the live thread, so a panic would
  take the live receiver with it: a test builds and runs a chain at every
  knob's safe minimum and maximum, singly, on synthetic CQPSK and C4FM.
- **Listeners.** Live params are compile-time; no command reaches them.
- **Determinism.** In file mode the totals are the same every run; the
  4 Hz readouts depend on thread timing, like the voice scopes'.
- **Cost.** No session: one `Option` check per block or batch. A session:
  two 24 kHz pipelines on the thread of the receiver they shadow.

## 8. Tests and measurements (the implementer delivers)

Tests: end to end in `tests/trunk_synthetic.rs`; unit, wire and hub tests.

1. **Output byte identity:** stdout and call events equal with no flag, a
   subscriber without a session, and sessions on the voice channel and on
   the CC with knobs changed at stream seconds 0.5 and 1 and reset after.
2. **No effective override:** `costas.alpha` tuned to its live value
   (the same on both profiles) before the decode: shadow == twin exactly
   on both channels; twin == live in lockstep (TSBKs, frame counts and
   the voice row's figures).
3. **A knob changes only the shadow:** an extreme `gardner.gain_mu` (0.05)
   changes the shadow's totals; the decode is unchanged.
4. **Refusals:** each reason in §4, including a C4FM knob on CQPSK, a
   `decimation.*` key, inconsistent filter edges, a low damping, an even
   tap count, NaN.
5. **Lifecycle:** the rows of §2.3 (voice teardown, lockstep restart on
   the next call, a window-only change keeping the session, the owner's
   disconnect ending it while another inspects); a second tuner gets
   `shadow_busy`, and succeeds after the owner's reset. The CC retune row
   has no test yet: the synthetic capture has one control channel (a
   follow-up). Unit tests prove a lockstep twin is the live receiver
   (same events, symbols and loop state on both profiles and
   modulations), and that a pair started mid-stream takes the live
   carrier and clock seed.
6. **Logging:** one captured `trunker::signal` line per change (param,
   old, new); no synthetic unit ID in any message. The capture is the
   only test in its binary (`tests/shadow_log.rs`), as it installs the
   global subscriber.
7. **#274 on the synthetic capture:** `tsbks` and `tsbk_per_s` match the
   TSBKs decoded; `locked` in the call, `searching` from 100 ms after it.
8. **Every knob at its extremes** builds and runs without a panic.
9. **Protocol:** round trips, fixtures, TS; old-shape `info`, `inspect` and
   rows parse; knob ranges lie inside the registry's and hold the live
   values.

Measurements for the PR (release, cached decodes per CLAUDE.md):
- RUSH1M with `--serve --signal-debug`: stdout byte-identical with a
  session on the CC, knobs moved during the run.
- No overrides, mid-stream on the RUSH1M CC: shadow == twin exactly.
- User CPU on RUSH1M, ABBA: a subscriber inspecting the CC without a
  session against one with a session (target at most +5%).

**Measured** (release, RUSH1M, `--json-output --serve --signal-debug
--no-realtime`, CC 853.450 inspected; the client connects about 9 s into
the stream):
- stdout byte-identical (SHA-256 `a3bec708...`, 24,534 lines, 2,418
  TSBKs) to the same binary without the flag in every served run: a
  session with `gardner.gain_mu` 0.05 from 9 s, `rx_filter.taps` 31 added
  at 20 s and a reset at 45 s; a session from 20 s; four CPU runs.
- Mid-stream, `costas.alpha` tuned to its live value at 20 s: shadow ==
  twin in all 161 comparisons to the end (40.25 s, 179,560 symbols, 1,608
  TSBKs each, acquired 63 ms after the epoch), and the shadow's loop
  readouts equal the live receiver's at the end.
- The extreme timing gain moved the shadow's readouts (detector rms 1.9 to
  2.7% against the live 2.2 to 3.0%) but not its totals on this 28 dB
  channel (MER within 0.1 dB, the same TSBKs); 31 taps moved the symbol
  count by 2 and nulled the shadow's MER as designed.
- User CPU, ABBA: inspecting without a session 10.52 s and 10.65 s, with
  one (from about 9 s to the end) 10.88 s and 10.93 s: +3.0%.

## 9. Deferred

Several sessions, more knobs (sync thresholds, soft-decision voice),
presets, figures derived from the knobs (loop bandwidths, damping, time
constants), a shadow IF clip download, the React panel; admin-only tuning
behind the gateway is #258. The `agc.alpha` worked example on a weak voice
channel waits for the panel.

## 10. Questions for the maintainer

1. **Sessions outlive calls.** A voice session keeps its knobs across calls
   on its frequency, the chains restarting in lockstep with each new call;
   the issue's "destroyed on channel teardown" applies to the chains, not
   the knobs. (RF and Graybeard: yes.)
2. **Read-only viewers.** Other subscribers inspecting the shadowed channel
   see its readouts but cannot tune. (Both: yes.)
3. **Knob set.** Loops and the receive filter only this round. (Both: yes,
   with §3's removals.)

## 11. Review record

**RF (accepted):** the reference twin (shadow compared with a twin started
on the same block and seed, not with warm live); mid-stream seeding from
the live AFC; `acquired_ms` at the first accepted NID; voice symbol sums at
the chain's own quality events; CQPSK `mer_db` null under `rx_filter.*`
overrides; one loss definition for all chains (CC detector transitions,
voice tap losses) and `tsbk_per_s` over follower-locked seconds;
`afc.coarse_blocks` and `costas.beta` dropped, `afc.costas_hold_symbols`
voice only, acquisition-only labels; every range of the review; odd taps,
the 500 Hz transition, RRC with edges, and the damping floor refused; the
no-feedback test. Drops on either side need no voiding: inline, a dropped
batch is dropped for live, twin and shadow alike. **Deferred:** the
derived loop figures (§9).

**Graybeard (accepted):** inline on the live thread, no shadow thread,
queue, second tap, `ShadowBlock`, `ReceiverStart` or block alignment;
cumulative totals; no profile in the session; tunes out of the receiver
log ring, no `too_fast`, no `MAX_SHADOWS`; trimmed wire fields
(`dropped_blocks`, the shadow's frame strip, `evm_pct`, `impaired_pct`,
`profile` and `live` in the reply); the thin knob table (the registry's
`doc`, no label, unit or step); session storage and `tune` /
`tune_reset` on the subscription; the extremes smoke test. **Kept against
the review:** `phase_error_deg` in `CompareSide`, because `mer_db` is null
under filter overrides (RF 4); the twin, which costs one more pipeline
but replaces the live-sums baseline and makes every comparison exact.
