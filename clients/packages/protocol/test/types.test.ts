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
};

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
const inspect = {
  type: "inspect",
  stream_ms: STREAM_MS,
  frequency_hz: 851_012_500,
  state: "receiving",
  profile: "voice",
  modulation: "cqpsk",
  readouts: {
    agc_gain_db: 41.3,
    afc_offset_hz: -2.1,
    carrier_residual_hz: 0.8,
    carrier_hz: -1.3,
    timing_detector_rms_pct: 4.12,
    timing_clipped_pct: 0,
    symbol_level_db: 1.9,
    c4fm_offset_hz: null,
    c4fm_deviation_hz: null,
  },
  constellation: [
    [45, 46],
    [-44, 45],
    [-46, -45],
    [45, -44],
  ],
  eye: [{ offset: -12, samples: [-60, -40, -10, 20, 50, 93, 50, 20, -10, -40, -60] }],
} satisfies SignalEvent;
const logEntry = { timestamp_ms: TIMESTAMP_MS, stream_ms: STREAM_MS };

const signalEvents: Record<string, SignalEvent> = {
  "signal_info.bin": {
    type: "info",
    window: "5m",
    device: "file",
    sample_rate_hz: 6_000_000,
    center_hz: 851_000_000,
    spectrum: { first_hz: 848_696_000, column_hz: 2_250, columns: 4, min_dbfs_hz: -150, step_db: 0.5, interval_ms: 200 },
    inspect_hz: 851_012_500,
  },
  "signal_refused.bin": { type: "refused", reason: "not_enabled" },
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
