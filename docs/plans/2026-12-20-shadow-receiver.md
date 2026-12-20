# Shadow Receiver Design: Developer Tuning for the Signal Debugger (#203, #274)

Date: 2026-12-20
Status: design, for the four gates. Scope: the shadow receiver, its knobs
and wire messages, and #274's two readouts; not the React page or the
gateway (#258). Background: the scanner clients design ("Signal debugger"),
`2026-12-20-signal-feed.md` (#270), and the board `SignalDebugger.dc.html`
("Developer tuning"; its knob names and values are illustrative).

## 1. Decisions in brief

One **shadow chain** for the inspected channel: a second `ChannelPipeline`
on its own thread, fed bit-identical IF, built from the live profile's
`ReceiverParams` plus session overrides, yielding readouts only. A
**session** (owner, frequency, overrides) outlives its chains: the chain
restarts **in lockstep** with each new live receiver there. Knobs are an
**allowlist over `params::registry`**, sent by the engine. Nothing reaches
the live chain; all of it sits behind the hidden `--signal-debug`, is
never persisted, and is documented in `docs/TUNING.md` only.

## 2. The shadow receiver

### 2.1 Input

- **Control channel:** a copy of the block's `if_samples` that
  `process_cc_block` already extracted for the live CC pipeline. A block in
  which the CC retuned is not sent (the old chain ends at its last whole
  block; §2.3).
- **Voice channel:** the feed's own `ChannelTap` at the live tap's offset
  (nominal offset plus the `lo_correction_hz` the live receiver started
  with). `ChannelTap::extract` is a pure function of the channelizer block
  and the offset (phase from `last_block()`), so the samples equal the live
  voice thread's batch bit for bit; a test proves it (§8, test 2). The
  voice threads and `IqBatch` path are untouched.
- Each block goes to the shadow thread as `ShadowBlock {first_sample,
  stride, second, samples}`, where `second` is the feed clock's second the
  block closes in, so both sides close seconds at the same block.
- **Delivery** follows the decode's `IqDelivery`: `Lossless` (files) waits
  on a full queue, so file measurements are deterministic; live uses
  `try_send` on `SHADOW_QUEUE_BLOCKS` = 64 (about 0.3 s at 6 MS/s) and
  reports drops (`dropped_blocks`): a slow shadow never stalls the SDR.

### 2.2 Build

- Params: `ReceiverParams::production()` (control) or `production_voice()`
  (voice), then each override through `registry::set`, then
  `registry::validate`. Pipeline: `ChannelPipeline::with_params_at_if` with
  the live receiver's `PipelineConfig` (same modulation, NID policy and
  sync timeout), seeded exactly as the live receiver was: `seed_lo_error`
  with the live receiver's seed, and `set_voice_frequency` for voice.
- **Outputs, and nothing else:** a `SignalProbe` (constellation, eye,
  loops, lock), a `VoiceQualityTap` and `FrameStrip` (frame classes, sync
  and lost frames), its `SymbolQuality` (MER), and TSBK and CRC counts
  (CC). Every `ReceiverEvent` is dropped on the shadow thread after
  counting: no call stream, audio, vocoder, CC follower, grants, JSON,
  recorder or investigate. Link control (unit IDs) never leaves the
  thread; encrypted frames are classed `encrypted`, never decoded.
- The thread writes into an `Arc<ShadowScope>` (a `Mutex` of `ScopeData`
  plus closed per-second compare records, §2.4) once per block; the decode
  thread takes it at the 4 Hz inspect cadence, as with voice scopes.

### 2.3 Lifecycle

`SignalControl` holds `shadow: Mutex<Option<ShadowSession>>` (owner key,
frequency, profile, overrides, a session generation). The decode thread's
`SignalFeed` reads it on a generation change and owns the `ShadowRunner`
(thread, sender, tap, scope, the live receiver it shadows).

| event | session | chain |
|---|---|---|
| first accepted `signal_tune` | created, owner = this subscription | built at the next block if a live receiver runs, else `no_receiver` |
| later `signal_tune` | override replaced | rebuilt cold at the next block (new epoch) |
| new live receiver on the frequency (voice spawn, CC tune) | kept | rebuilt at the receiver's first block: lockstep |
| live receiver torn down (call ends, CC retunes away) | kept | dropped; state `no_receiver` |
| `signal_tune_reset`; owner changes `inspect_hz`; owner unsubscribes or disconnects | ended | dropped |
| the frequency's profile changes (a voice frequency becomes the CC) | ended | dropped |

- **Cap:** one session in the engine (`MAX_SHADOWS` = 1). Other subscribers
  inspecting the same frequency see its readouts but cannot tune it.
- **Profile:** control if the frequency is the followed CC or one of
  `CcFollower::candidates`, otherwise voice. The feed publishes the CC and
  candidates into `SignalControl` on change, so the connection thread can
  check a tune without the decode thread.
- **Live receiver identity:** `ReceiverView` gains the CC receiver's
  `ReceiverStart {id: cc_tune, first_sample, tap_offset_hz, lo_seed}`;
  `ChannelManager::receiver_start(frequency)` returns the same for a voice
  receiver (id = spawn count). Both read only; `ControlReceiver` keeps its
  seed. A voice chain starts at the block whose first IF sample is the
  live receiver's first.
- **Stopping:** a stop flag and a dropped sender; the thread discards its
  queue, so the join waits at most one block.

### 2.4 Warm-up and comparison

Cloning the live state was rejected: the stages are not `Clone`, and a
state built for other params is not that chain's state anyway. Instead:

- **Lockstep** (the normal case for voice, whose receivers live one call):
  live and shadow start cold on the same block with the same seed. With no
  effective override they are the same computation, so every readout and
  per-second record is identical, not just close.
- **Mid-stream** (a knob set during a call, or on a long-running CC): the
  chain starts cold beside a warm live one; its time to first frame sync
  is reported (`acquired_ms`), and both sides are compared from the first
  whole second after it.
- **Per-second compare records**, both sides keyed by RF time: symbol
  sums, frame classes (`CallQuality` plus the tap's `FillFrames`, moved
  alike on both sides), sync losses, TSBKs, CRC failures. The shadow
  closes them per `ShadowBlock.second`. Live: the CC's sums from
  `control_second`; for voice, the shadowed frequency's events keyed by
  their own wideband sample index (passed from the manager's reorder
  buffer), not dispatch time. A second counts once both sides closed it;
  totals reset with each epoch.

## 3. Knobs

`signal/knobs.rs` holds `SHADOW_KNOBS`: registry key, short label, unit,
safe min, max, step, scale (`linear` or `log`), and the modulations it
applies to. The registry supplies kind (real, integer, flag), get, set and
validation; every safe range lies inside the registry's (tested). Keys are
the registry's, so `p25 debug probe --set <key>=<value>` reproduces a
session offline. Proposed ranges (the RF gate checks them):

| key | live control / voice | unit | safe range, scale |
|---|---|---|---|
| `costas.alpha` | 0.008 / 0.008 | rad per unit error | 0.001 to 0.05, log |
| `costas.beta` | 0 / 0 | rad/symbol per unit error | 0 to 2e-4, linear |
| `costas.error_clip` | 1.0 / 1.0 | nominal products (0 off) | 0 to 4, linear |
| `costas.normalize_detector` | 0 / 0 | flag | 0 or 1 |
| `gardner.gain_mu` | 0.012 / 0.003 | samples per unit error | 0.0005 to 0.05, log |
| `gardner.gain_omega` | 2e-6 / 2e-6 | samples/symbol per unit error | 0 to 2e-5, linear |
| `gardner.acquisition_gain_mu` | 0.1 / 0.1 | samples per unit error | 0.01 to 0.3, log |
| `agc.alpha` | 0.005 / 0.001 | per IF sample | 1e-4 to 0.05, log |
| `afc.tracking_gain` | 1/2400 / 1/2400 | share per symbol (0 off) | 0 to 0.004, linear |
| `afc.costas_hold_symbols` | 360 / 360 | symbols (0 never) | 0 to 4800, step 36 |
| `afc.coarse_blocks` | 5 / 5 | blocks (0 none) | 0 to 20, step 1 |
| `rx_filter.passband_edge_hz` | 4000 / 4000 | Hz | 2500 to 5500, step 50 |
| `rx_filter.stopband_edge_hz` | 6000 / 6000 | Hz | 4500 to 8000, step 50 |
| `rx_filter.taps` | 51 / 51 | taps | 21 to 101, step 2 |
| `rx_filter.rrc` | 0 / 0 | flag (1 = old RRC) | 0 or 1 |
| `c4fm.initial_outer_deviation_hz` | 1800 / 1800 | Hz | 1200 to 2400, step 10 (C4FM only) |

All but the last are CQPSK only. Live values are read from the live
profile's params (`rx_filter.rrc` follows the process switch), never
hard-coded. Left out: `decimation.*` (the shared channelizer feeds the IF;
channelized pipelines have no decimation), the bench-only sync timeouts,
`agc.reference`, the Costas clamps, sync and framing thresholds and
`voice.soft_decision` (decoder policy, not RF; one table row each later).

## 4. Protocol

`PROTOCOL_VERSION` stays 1: new command variants, a `SignalEvent` type,
refusal reasons and optional fields, all in the existing kinds 4, 6 and 7.

**Commands (kind 4)**; an older server ignores them (`Command::Unknown`),
and a client treats an `info` without `knobs` as "no tuning".

```jsonc
{"type":"signal_tune","param":"gardner.gain_mu","value":0.006}
{"type":"signal_tune_reset"}
```

**Replies.** An accepted tune or reset gets `{type: "shadow", frequency_hz,
profile, overrides: [{param, value, live}], active}` (kind 6; `active`
false after a reset). Refusals use `refused` with new reasons:

| reason | when |
|---|---|
| `not_enabled` | no `--signal-debug` (existing) |
| `no_inspection` | no subscription, or one without `inspect_hz` |
| `unknown_param` | not a knob of the inspected channel's profile and modulation |
| `out_of_range` | outside the knob's safe range, NaN or infinite, a fraction for an integer or flag, or inconsistent with the other overrides (`registry::validate`) |
| `shadow_busy` | another subscription owns the session |
| `too_fast` | under 250 ms since this session's last accepted tune (clients send on release, not while dragging) |

**`info`** gains `knobs: {control: [Knob], voice: [Knob]}` for the decode's
modulation, with `Knob {param, label, unit, kind, live, min, max, step,
scale}`. Live values are fixed per profile for the life of the process, so
`info` carries them once.

**`inspect`** gains two optional fields:
- `sync: {state: "locked" | "searching", losses}` (#274, §6);
- `shadow` while a session is on the frequency: `state` (`acquiring`,
  `receiving`, `no_receiver`), `overrides`, `epoch_ms`, `acquired_ms`,
  `dropped_blocks`, the shadow's `readouts`, `constellation`, `eye` and
  `sync` (same scales as live), and once a second its `frames` strip and
  `compare: {span_s, live: CompareSide, shadow: CompareSide}`, a side being
  `{symbols, mer_db, phase_error_deg, evm_pct, frames: FrameCounts,
  impaired_pct, sync_losses, tsbks, crc_failures}` (TSBK and CRC fields
  `null` for voice).

**`table` rows** gain `tsbks` and `tsbk_per_s` (#274, §6). **`log`** gains
kinds `shadow_tune` and `shadow_ended`, and optional entry fields `param`,
`old_value`, `new_value` (a registry key and numbers: no free text).

Types in `crates/wire/src/signal.rs`, new fields `serde(default)`; TS by
`TRUNKER_REGENERATE=1 cargo test -p trunker-wire --lib typescript`; golden
fixtures for each new command, event, refusal and field.
`tools/signal_client.py` gains `--tune key=value` and `--reset`.

## 5. Logging

Each accepted tune, in `SignalControl` on the connection thread:
`tracing::info!(target: "trunker::signal", param, old, new, frequency_hz,
profile, "shadow knob changed")`, `old` being the session's previous value
(the live one at first). Session start and end log likewise, with the
reason. The hub's line carries the peer, as for subscribes. The receiver
log ring gets `shadow_tune` (`param`, `old_value`, `new_value`,
`frequency_hz`) and `shadow_ended`, exempt from the 10 s limit (`too_fast`
bounds them). No unit ID, talkgroup or call content in any of these.

## 6. #274: TSBK rate and lock state

- **TSBK rate.** `ChannelSecond` gains `tsbks`: CRC-good TSBKs the CC
  pipeline decoded that second (`ReceiverEvent::Tsbk`, counted in
  `process_cc_event` before follower filtering: a receiver figure). Rows of
  the control channel carry `tsbks` (window sum) and `tsbk_per_s` (that
  sum over the seconds it was locked, to 0.1); `null` on other rows.
- **Lock state** comes from the probe, with no pipeline change:
  `SignalProbe` counts IF samples (`if_sample`) and notes the last
  `data_symbol`: `locked` if one came within `LOCK_HOLD_SAMPLES` = 2,400
  (100 ms, well over a sync plus NID), else `searching` (also a voice
  channel between transmissions).
- **Losses** count from the live receiver's start: CC
  `sync_timeout_resets` since its tune plus `cc_lost`; voice the sum of
  `EventQuality.sync_losses` since the receiver started, the table's
  definitions. The shadow's own come from its pipeline and tap.

## 7. Safety, determinism, cost

- **No mutable path to live objects.** `ReceiverView` stays all shared
  references; the shadow owns its pipeline, tap and probe, and `tap` and
  `extract` take `&Channelizer`. Nothing under `dsp/`, `p25/`, `vocoder/`,
  `params/` or `pipeline.rs` changes.
- **Listeners.** Live params are compile-time; no command reaches them.
  **Determinism.** In file mode the comparison is the same every run; the
  4 Hz readouts depend on thread timing, like the voice scopes'.
- **Cost.** No session: one `Option` check per block, no thread, tap or
  copy. A session: a copy or one tap extraction per block on the decode
  thread, and one 24 kHz pipeline on the shadow thread.

## 8. Tests and measurements (the implementer delivers)

Tests: end to end in `tests/trunk_synthetic.rs`; unit, wire and hub tests.

1. **Output byte identity:** stdout and call events equal with no flag, a
   subscriber without a session, and sessions on the voice channel and on
   the CC with knobs changed at 1 s and 2 s and reset at 3 s.
2. **Same IF:** the feed's voice tap yields the live batch's samples bit for
   bit; the CC copy equals the live block.
3. **No overrides, lockstep:** tune a knob to its live value before the
   voice call starts (and before the first CC block): every shadow
   per-second record, `FrameCounts`, symbol sum, sync loss and TSBK count
   equals the live side's exactly.
4. **A knob changes only the shadow:** an extreme `gardner.gain_mu` (0.05)
   raises the shadow's phase error and timing rms; the live sums equal
   those of the run without a session.
5. **Refusals:** each reason in §4, including a C4FM knob on CQPSK, a
   `decimation.*` key, inconsistent filter edges, NaN, and `too_fast`.
6. **Lifecycle and cap:** every row of §2.3 (voice teardown, lockstep
   restart on the next call, CC retune, a window-only change keeping the
   session, the owner's disconnect ending it while another inspects); a
   second tuner gets `shadow_busy`, and succeeds after the owner's reset.
7. **Logging:** one captured `trunker::signal` line per change (param,
   old, new); ring entries; no synthetic unit ID in any message.
8. **#274 on the synthetic capture:** `tsbks` and `tsbk_per_s` match the
   TSBKs injected; `locked` in the call, `searching` from 100 ms after the
   terminator; an injected dropout gives `losses` = 1, live and shadow.
9. **Protocol:** round trips, fixtures, TS; old-shape `info` and `inspect`
   parse; knob ranges lie inside the registry's and hold the live values.

Measurements for the PR (release, cached decodes per CLAUDE.md):
- RUSH1M paced with `--serve --signal-debug`: stdout byte-identical
  with a session on the CC and on 852.7375 MHz, knobs moved during the run;
  then full RUSH's digest.
- No overrides, mid-stream session on the RUSH1M CC over 30 settled
  seconds: MER within 0.2 dB and TSBK totals within 1% of live; on a voice
  call started after the session: exact equality. Report both.
- `agc.alpha` on a weak voice channel (`score.py --weak`), live against
  shadow, as the worked example in TUNING.md's new "Shadow receiver"
  section; no default changes from it.
- User CPU on RUSH1M, ABBA: subscriber without a session against a session
  on the CC (target at most +5%).

## 9. Deferred

Several sessions, more knobs, presets, a shadow IF clip download, the
React panel; admin-only tuning behind the gateway is #258.

## 10. Questions for the maintainer

1. **Sessions outlive calls.** A voice session keeps its knobs across calls
   on its frequency, the chain restarting in lockstep with each new call;
   the issue's "destroyed on channel teardown" is applied to the chain, not
   the knobs. Acceptable?
2. **Read-only viewers.** Other subscribers inspecting the shadowed channel
   see its readouts but cannot tune. Acceptable, or owner only?
3. **Knob set.** Loops and the receive filter only this round; sync and
   framing thresholds and soft-decision voice later. Agreed?
