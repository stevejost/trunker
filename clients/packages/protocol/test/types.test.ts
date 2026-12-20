// The generated types against the JSON the Rust side writes: each golden
// fixture's message, written out as a value of its generated type. tsc
// (pnpm typecheck) checks that the type admits it; the test checks that it
// is the fixture's message. A protocol change shows up in one or the other.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { it } from "node:test";

import type { AudioPacket, CallEndReason, Command, Event, Hello } from "../src/index.ts";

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
};

const audio: AudioPacket = { call_id: 7, sequence: 0, data: new Uint8Array(31) };

const typed: Record<string, Hello | Event | Command> = { "hello.bin": hello, ...events, ...commands };

type FixtureFrame = { file: string; kind: string; message: unknown };

const fixtures = JSON.parse(
  readFileSync(join(import.meta.dirname, "..", "fixtures", "fixtures.json"), "utf8"),
) as { frames: FixtureFrame[] };

it("every JSON fixture is a value of its generated type", () => {
  const json = fixtures.frames.filter((frame) => ["hello", "event", "command"].includes(frame.kind));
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
