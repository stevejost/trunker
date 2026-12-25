// The generated types against the JSON the Rust side writes: each golden
// fixture's message, written out as a value of its generated type. tsc
// (pnpm typecheck) checks that the type admits it; the test checks that it
// is the fixture's message. A protocol change shows up in one or the other.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { it } from "node:test";

import type { AudioPacket, CallEndReason, ChannelRow, Command, Event, Hello, SignalEvent } from "../src/index.ts";

const TIMESTAMP_MS = 1_700_000_000_000;
const SYSTEM = "demo";
const patch = { system: SYSTEM, supergroup: 200, members: [200, 210], timestamp_ms: TIMESTAMP_MS };
const callStart = {
  type: "call_start",
  call_id: 7,
  system: SYSTEM,
  talkgroup: 200,
  source: 1001,
  frequency_hz: 851_012_500,
  slot: null,
  timestamp_ms: TIMESTAMP_MS,
  encrypted: false,
  emergency: false,
  priority: 4,
} as const;
const callEnd = (reason: CallEndReason): Event => ({
  type: "call_end",
  call_id: 7,
  reason,
  frame_count: 50,
  timestamp_ms: TIMESTAMP_MS + 1_000,
});

const hello: Hello = {
  protocol: "trunker",
  version: 1,
  audio: { codec: "opus", sample_rate: 8000, channels: 1, frame_ms: 20 },
  systems: [{ name: SYSTEM, investigate: { window_s: 120 } }],
};
const talkgroup = (talkgroup: number, alpha_tag: string, category: string, mode: string) => ({
  talkgroup,
  alpha_tag,
  description: `${alpha_tag} (synthetic)`,
  tag: "",
  category,
  mode,
});
const settings = { scan_lists: ["County"], volume: 0.8 };

const events: Record<string, Event> = {
  "event_call_start.bin": { ...callStart, patched_talkgroups: [200, 210] },
  "event_call_start_encrypted.bin": { ...callStart, call_id: 8, source: null, slot: 1, encrypted: true },
  "event_call_update.bin": { type: "call_update", call_id: 7, source: 1002, emergency: true },
  "event_call_update_encrypted.bin": { type: "call_update", call_id: 7, encrypted: true },
  "event_call_end.bin": callEnd("terminator"),
  "event_call_end_timeout.bin": callEnd("timeout"),
  "event_call_end_displaced.bin": callEnd("displaced"),
  "event_patch_started.bin": { type: "patch_started", ...patch },
  "event_patch_updated.bin": { type: "patch_updated", ...patch },
  "event_patch_ended.bin": { type: "patch_ended", ...patch },
  "event_clear_the_air_started.bin": {
    type: "clear_the_air_started",
    system: SYSTEM,
    talkgroup: 300,
    beeps: 1,
    timestamp_ms: TIMESTAMP_MS,
  },
  "event_clear_the_air_ended.bin": {
    type: "clear_the_air_ended",
    system: SYSTEM,
    talkgroup: 300,
    beeps: 3,
    timestamp_ms: TIMESTAMP_MS,
  },
  "event_talkgroups.bin": {
    type: "talkgroups",
    system: SYSTEM,
    part: 0,
    parts: 1,
    talkgroups: [talkgroup(200, "Dispatch", "County", "D"), talkgroup(210, "Tac 1", "County", "D"), talkgroup(300, "Ops", "", "DE")],
  },
  "event_investigate_reply.bin": {
    type: "investigate_reply",
    call_id: 7,
    accepted: true,
    bundle: "20231114-221320-tg200",
    talkgroup: 200,
  },
  "event_investigate_reply_refused.bin": {
    type: "investigate_reply",
    call_id: 7,
    accepted: false,
    reason: "a save of talkgroup 200 is already in progress",
  },
  "event_unsupported.bin": { type: "unsupported", command: "authenticate" },
  "event_signed_in.bin": { type: "signed_in", role: "listener" },
  "event_auth_failed.bin": { type: "auth_failed", reason: "token signature does not verify" },
  "event_auth_expired.bin": { type: "auth_expired" },
  "event_profile_saved.bin": { type: "profile_saved", version: 4 },
  "event_profile_failed.bin": { type: "profile_failed", reason: "your settings could not be saved; try again later", retry: true },
  "event_profile.bin": { type: "profile", version: 3, settings },
  "event_users.bin": { type: "users", users: [{ user: "user-2", name: "Kitchen" }, { user: "user-3" }] },
  "event_user_profile.bin": { type: "user_profile", user: "user-2", version: 3, settings },
  "event_user_profile_saved.bin": { type: "user_profile_saved", user: "user-2", version: 4 },
  "event_user_failed.bin": { type: "user_failed", reason: "only an admin can do this" },
  "event_gateway_history.bin": { type: "gateway_history", step_ms: 60_000, age_ms: 12_000, connections: [1, 3], audio: [0, 2], sent_bytes: [4_000, 2_900_000] },
  "event_gateway_status.bin": {
    type: "gateway_status",
    user: "user-1",
    uptime_ms: 7_200_000,
    sent_bytes: 90_000_000,
    most_connections: 3,
    too_slow: 1,
    engine: { linked_ms: 7_100_000, received_bytes: 80_000_000 },
    connections: [{ id: 4, user: "user-2", connected_ms: 60_000, audio: true, sent_bytes: 1_500_000 }],
    usage: [{ user: "user-2", connected_ms: 3_600_000, audio_ms: 3_000_000, sent_bytes: 75_000_000 }],
  },
};

const commands: Record<string, Command> = {
  "command_subscribe.bin": {
    type: "subscribe",
    targets: [
      { system: SYSTEM, talkgroup: 200 },
      { system: SYSTEM, talkgroup: 300 },
    ],
  },
  "command_subscribe_all.bin": { type: "subscribe_all" },
  "command_signal_subscribe.bin": { type: "signal_subscribe", window: "5m", inspect_hz: 851_012_500 },
  "command_signal_subscribe_band.bin": { type: "signal_subscribe", window: "1h" },
  "command_signal_unsubscribe.bin": { type: "signal_unsubscribe" },
  "command_signal_tune.bin": { type: "signal_tune", param: "gardner.gain_mu", value: 0.006 },
  "command_signal_tune_reset.bin": { type: "signal_tune_reset" },
  "command_investigate.bin": { type: "investigate", call_id: 7 },
  "command_authenticate.bin": { type: "authenticate", token: "synthetic.access.token" },
  "command_profile_get.bin": { type: "profile_get" },
  "command_profile_put.bin": { type: "profile_put", base_version: 3, settings },
  "command_users_get.bin": { type: "users_get" },
  "command_gateway_history_get.bin": { type: "gateway_history_get" },
  "command_gateway_status_get.bin": { type: "gateway_status_get" },
  "command_user_name.bin": { type: "user_name", user: "user-2", name: "Kitchen" },
  "command_user_profile_get.bin": { type: "user_profile_get", user: "user-2" },
  "command_user_profile_put.bin": { type: "user_profile_put", user: "user-2", base_version: 3, settings },
};

const STREAM_MS = 61_250;
const noFigures = {
  on_s: 0,
  power_dbfs: null,
  snr_db: null,
  mer_db: null,
  phase_error_deg: null,
  evm_pct: null,
  impaired_pct: null,
  frames: 0,
  sync_losses: 0,
  offset_hz: null,
  corrected_bits_per_min: null,
  crc_failures: 0,
};
const rows: ChannelRow[] = [
  {
    frequency_hz: 850_987_500,
    role: "control",
    talkgroup: null,
    encrypted: false,
    algorithm_id: null,
    ...noFigures,
    on_s: 300,
    power_dbfs: -61.2,
    snr_db: 24.5,
    mer_db: 21.3,
    phase_error_deg: 3.4,
    evm_pct: 5.93,
    sync_losses: 1,
    offset_hz: 0.3,
    crc_failures: 2,
    tsbks: 12_150,
    tsbk_per_s: 40.5,
    nac: 0x5fc,
  },
  {
    frequency_hz: 851_012_500,
    role: "voice",
    talkgroup: 200,
    encrypted: false,
    algorithm_id: null,
    on_s: 41,
    power_dbfs: -70.4,
    snr_db: 15.1,
    mer_db: 9.8,
    phase_error_deg: 11.2,
    evm_pct: 19.55,
    impaired_pct: 1.27,
    frames: 2_050,
    sync_losses: 0,
    offset_hz: -1.5,
    corrected_bits_per_min: 312.4,
    crc_failures: 0,
  },
  { frequency_hz: 851_037_500, role: "voice_idle", talkgroup: 300, encrypted: true, algorithm_id: 0x84, ...noFigures },
];
const readouts = {
  agc_gain_db: 41.3,
  afc_offset_hz: -2.1,
  carrier_residual_hz: 0.8,
  carrier_hz: -1.3,
  timing_detector_rms_pct: 4.12,
  timing_clipped_pct: 0,
  symbol_level_db: 1.9,
  c4fm_offset_hz: null,
  c4fm_deviation_hz: null,
};
const inspect = {
  type: "inspect",
  stream_ms: STREAM_MS,
  frequency_hz: 851_012_500,
  state: "receiving",
  profile: "voice",
  modulation: "cqpsk",
  readouts,
  constellation: [
    [45, 46],
    [-44, 45],
    [-46, -45],
    [45, -44],
  ],
  eye: [{ offset: -12, samples: [-60, -40, -10, 20, 50, 93, 50, 20, -10, -40, -60] }],
  sync: { state: "locked", losses: 1 },
} satisfies SignalEvent;
const gainMu = (live: number) => ({
  param: "gardner.gain_mu",
  doc: "Timing loop proportional gain after the first sync, samples per unit of normalised error",
  kind: "real",
  live,
  min: 0.0015,
  max: 0.05,
  scale: "log",
  acquisition: false,
}) as const;
const compareSide = (mer_db: number | null, phase_error_deg: number, tsbks: number) => ({
  acquired_ms: 212,
  symbols: 24_310,
  mer_db,
  phase_error_deg,
  frames: null,
  sync_losses: 0,
  tsbks,
  crc_failures: 1,
});
const tapsOverride = [{ param: "rx_filter.taps", value: 31 }];
const locked = { state: "locked", losses: 0 } as const;
const logEntry = { timestamp_ms: TIMESTAMP_MS, stream_ms: STREAM_MS };

const signalEvents: Record<string, SignalEvent> = {
  "signal_info.bin": {
    type: "info",
    window: "5m",
    system: "srrcs",
    device: "file",
    sample_rate_hz: 6_000_000,
    center_hz: 851_000_000,
    spectrum: { first_hz: 848_696_000, column_hz: 2_250, columns: 4, min_dbfs_hz: -150, step_db: 0.5, interval_ms: 200 },
    inspect_hz: 851_012_500,
    knobs: {
      control: [gainMu(0.012)],
      voice: [
        gainMu(0.003),
        {
          param: "afc.costas_hold_symbols",
          doc: "Consecutive symbols outside a data unit before a confirmed Costas loop is held; 0 = never",
          kind: "integer",
          live: 360,
          min: 0,
          max: 4_800,
          scale: "linear",
          acquisition: false,
        },
      ],
    },
  },
  "signal_refused.bin": { type: "refused", reason: "not_enabled" },
  "signal_refused_no_inspection.bin": { type: "refused", reason: "no_inspection" },
  "signal_refused_unknown_param.bin": { type: "refused", reason: "unknown_param" },
  "signal_refused_out_of_range.bin": { type: "refused", reason: "out_of_range" },
  "signal_refused_shadow_busy.bin": { type: "refused", reason: "shadow_busy" },
  "signal_shadow.bin": { type: "shadow", frequency_hz: 850_987_500, overrides: tapsOverride, active: true },
  "signal_shadow_reset.bin": { type: "shadow", frequency_hz: 850_987_500, overrides: [], active: false },
  "signal_inspect_shadow.bin": {
    ...inspect,
    frequency_hz: 850_987_500,
    profile: "control",
    constellation: [[45, 46]],
    eye: [],
    sync: locked,
    shadow: {
      state: "receiving",
      overrides: tapsOverride,
      epoch_ms: 56_000,
      readouts,
      constellation: [[44, -45]],
      eye: [],
      sync: locked,
      compare: { span_s: 5.25, reference: compareSide(27.1, 2.6, 212), shadow: compareSide(null, 3.1, 211) },
    },
  },
  "signal_table.bin": {
    type: "table",
    stream_ms: STREAM_MS,
    window: "5m",
    coverage_s: 61,
    receiver: {
      sdr_overflows: 0,
      adc_overloads: null,
      dropped_iq_batches: 0,
      lo_ppm: 0.523,
      investigate: { window_s: 120, memory_bytes: 1_048_576 },
      voice_channels: 1,
    },
    rows,
  },
  "signal_inspect.bin": inspect,
  "signal_inspect_frames.bin": {
    ...inspect,
    frames: {
      cells: ["clean", "corrected", "repeated", "muted", "silence", "fill", "source_erasure", "lost", "encrypted"],
      counts: {
        clean: 1_900,
        corrected: 120,
        repeated: 20,
        muted: 4,
        silence: 0,
        fill: 6,
        source_erasure: 2,
        lost: 4,
        encrypted: 0,
      },
    },
  },
  "signal_log.bin": {
    type: "log",
    entries: [
      { ...logEntry, kind: "started", frequency_hz: 851_000_000 },
      { ...logEntry, kind: "lo_correction", ppm: 0.523 },
      { ...logEntry, kind: "encrypted_call", frequency_hz: 851_037_500, talkgroup: 300, algorithm_id: 0x84 },
      { ...logEntry, kind: "voice_sync_lost", frequency_hz: 851_012_500, count: 2 },
    ],
  },
};

const audio: AudioPacket = { call_id: 7, sequence: 0, data: new Uint8Array(31) };

const typed: Record<string, Hello | Event | Command | SignalEvent> = {
  "hello.bin": hello,
  ...events,
  ...commands,
  ...signalEvents,
};

type FixtureFrame = { file: string; kind: string; message: unknown };

const fixtures = JSON.parse(
  readFileSync(join(import.meta.dirname, "..", "fixtures", "fixtures.json"), "utf8"),
) as { frames: FixtureFrame[] };

it("every JSON fixture is a value of its generated type", () => {
  const json = fixtures.frames.filter((frame) =>
    ["hello", "event", "command", "signal_event"].includes(frame.kind),
  );
  assert.deepEqual(json.map((frame) => frame.file).sort(), Object.keys(typed).sort());
  for (const frame of json) {
    assert.deepEqual(typed[frame.file], frame.message, frame.file);
  }
});

it("the audio fixture's header matches the generated AudioPacket", () => {
  const frame = fixtures.frames.find((candidate) => candidate.kind === "audio");
  const message = frame?.message as { call_id: number; sequence: number; data: number[] };
  assert.equal(message.call_id, audio.call_id);
  assert.equal(message.sequence, audio.sequence);
  assert.equal(message.data.length, audio.data.length);
});
