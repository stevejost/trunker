// The trunker-wire frame codec, mirroring crates/wire/src/frame.rs and the
// audio payload in crates/wire/src/message.rs:
//
//   frame := length:u32 (big-endian, counts kind + payload) | kind:u8 | payload
//
// A WebSocket binary message carries exactly one frame (frameFromMessage);
// a TCP stream carries them back to back (readFrame). The bytes are the
// same on both transports. The signal debugger's kinds 6 and 7 (#203) are
// decoded too, with the spectrum row of crates/wire/src/signal.rs.

import type {
  AudioPacket,
  CallEndReason,
  Command,
  Event,
  Hello,
  SignalEvent,
  SpectrumRow,
} from "./generated/index.ts";
import { FRAME_KIND, MAX_FRAME_LENGTH, SIGNAL_DATA_SPECTRUM } from "./generated/constants.ts";

/** Size of the big-endian length prefix in bytes. */
const LENGTH_PREFIX_BYTES = 4;

/** Size of the kind byte that follows the length prefix. */
const KIND_BYTES = 1;

/** Size of the call id at the start of an audio payload, in bytes. */
const CALL_ID_BYTES = 8;

/** Size of the sequence number after the call id, in bytes. */
const SEQUENCE_BYTES = 4;

/** Size of the fixed audio header: call id + sequence. */
const AUDIO_HEADER_BYTES = CALL_ID_BYTES + SEQUENCE_BYTES;

/** Size of the subtype byte at the start of a signal data payload. */
const SUBTYPE_BYTES = 1;

/** Size of the stream time after the subtype, in bytes. */
const STREAM_MS_BYTES = 8;

/** Size of the fixed signal data header: subtype + stream time. */
const SIGNAL_DATA_HEADER_BYTES = SUBTYPE_BYTES + STREAM_MS_BYTES;

/** What went wrong, one code per `WireError` variant in crates/wire. */
export type WireErrorCode =
  | "truncated"
  | "frame_too_long"
  | "frame_too_short"
  | "trailing_bytes"
  | "json"
  | "audio_too_short"
  | "call_id_too_large"
  | "signal_data_too_short";

/** An error reading, writing or decoding a wire frame. */
export class WireError extends Error {
  readonly code: WireErrorCode;

  constructor(code: WireErrorCode, message: string) {
    super(message);
    this.name = "WireError";
    this.code = code;
  }
}

/** One frame: its kind byte and raw payload. */
export type Frame = {
  /** The kind byte; see `FRAME_KIND`. Other values are kinds added by a later revision. */
  kind: number;
  /** Payload bytes, excluding the length prefix and kind byte. */
  payload: Uint8Array;
};

/** Every event type this package knows. tsc checks it against `Event`. */
const KNOWN_EVENT_TYPES: Record<Event["type"], true> = {
  call_start: true,
  call_update: true,
  call_end: true,
  patch_started: true,
  patch_updated: true,
  patch_ended: true,
  clear_the_air_started: true,
  clear_the_air_ended: true,
  talkgroups: true,
  investigate_reply: true,
  unsupported: true,
  signed_in: true,
  auth_failed: true,
  auth_expired: true,
  profile: true,
  profile_saved: true,
  profile_failed: true,
  users: true,
  user_profile: true,
  user_profile_saved: true,
  user_failed: true,
  gateway_status: true,
  gateway_history: true,
};

/** Every signal event type this package knows. tsc checks it against `SignalEvent`. */
const KNOWN_SIGNAL_EVENT_TYPES: Record<SignalEvent["type"], true> = {
  info: true,
  refused: true,
  table: true,
  inspect: true,
  log: true,
  shadow: true,
};

/** Every call end reason this package knows. tsc checks it against `CallEndReason`. */
const KNOWN_END_REASONS: Record<CallEndReason, true> = {
  terminator: true,
  timeout: true,
  displaced: true,
  unknown: true,
};

/**
 * A decoded frame. A frame of a kind this version does not know is
 * `unknown`, and an event of a type it does not know is `unknown_event`:
 * receivers skip both, as the protocol's forward-compatibility rule
 * requires. Likewise for the signal debugger: `unknown_signal_event` and
 * `unknown_signal_data` (a newer subtype). So `event` is always one of the `Event` types, and a
 * `switch` over them can be exhaustive. A call end reason newer than this
 * package reads as `"unknown"`; the call still ends.
 */
export type Message =
  | { kind: "hello"; hello: Hello }
  | { kind: "event"; event: Event }
  | { kind: "unknown_event"; eventType: string }
  | { kind: "audio"; audio: AudioPacket }
  | { kind: "command"; command: Command }
  | { kind: "heartbeat" }
  | { kind: "signal_event"; event: SignalEvent }
  | { kind: "unknown_signal_event"; eventType: string }
  | { kind: "signal_data"; spectrum: SpectrumRow }
  | { kind: "unknown_signal_data"; subtype: number }
  | { kind: "unknown"; kindByte: number };

/**
 * Read one frame starting at `offset`. Returns the frame and the offset
 * just past it, so a stream of frames can be read in a loop.
 *
 * Throws `truncated` when the bytes end inside the frame; a stream reader
 * keeps the bytes and waits for more. The payload is a view into `bytes`,
 * not a copy.
 */
export function readFrame(bytes: Uint8Array, offset = 0): { frame: Frame; end: number } {
  const available = bytes.length - offset;
  if (available < LENGTH_PREFIX_BYTES) {
    throw truncated(LENGTH_PREFIX_BYTES, available);
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset + offset, available);
  const length = view.getUint32(0);
  if (length === 0) {
    throw new WireError("frame_too_short", `frame length ${length} is too short to contain a kind byte`);
  }
  if (length > MAX_FRAME_LENGTH) {
    throw new WireError("frame_too_long", `frame length ${length} exceeds maximum ${MAX_FRAME_LENGTH} bytes`);
  }
  const frameBytes = LENGTH_PREFIX_BYTES + length;
  if (available < frameBytes) {
    throw truncated(frameBytes, available);
  }
  const kindAt = offset + LENGTH_PREFIX_BYTES;
  const end = offset + frameBytes;
  // The bounds check above guarantees the kind byte exists.
  const kind = bytes[kindAt] ?? 0;
  return { frame: { kind, payload: bytes.subarray(kindAt + KIND_BYTES, end) }, end };
}

/**
 * Decode a message that holds exactly one frame, such as one WebSocket
 * binary message. Bytes after the frame's end are `trailing_bytes`.
 */
export function frameFromMessage(message: Uint8Array): Frame {
  const { frame, end } = readFrame(message);
  if (end !== message.length) {
    const extra = message.length - end;
    throw new WireError("trailing_bytes", `${extra} bytes after the end of the frame; a message holds exactly one frame`);
  }
  return frame;
}

/** Encode one frame: length prefix, kind byte, payload. */
export function encodeFrame(kind: number, payload: Uint8Array): Uint8Array {
  const length = payload.length + KIND_BYTES;
  if (length > MAX_FRAME_LENGTH) {
    throw new WireError("frame_too_long", `frame length ${length} exceeds maximum ${MAX_FRAME_LENGTH} bytes`);
  }
  const bytes = new Uint8Array(LENGTH_PREFIX_BYTES + length);
  new DataView(bytes.buffer).setUint32(0, length);
  bytes[LENGTH_PREFIX_BYTES] = kind;
  bytes.set(payload, LENGTH_PREFIX_BYTES + KIND_BYTES);
  return bytes;
}

/** Decode a frame's payload by its kind. */
export function decodeFrame(frame: Frame): Message {
  switch (frame.kind) {
    case FRAME_KIND.hello:
      return { kind: "hello", hello: parseJson(frame.payload) as Hello };
    case FRAME_KIND.event:
      return decodeEvent(frame.payload);
    case FRAME_KIND.audio:
      return { kind: "audio", audio: decodeAudio(frame.payload) };
    case FRAME_KIND.command:
      return { kind: "command", command: parseTagged(frame.payload) as Command };
    case FRAME_KIND.heartbeat:
      return { kind: "heartbeat" };
    case FRAME_KIND.signal_event:
      return decodeSignalEvent(frame.payload);
    case FRAME_KIND.signal_data:
      return decodeSignalData(frame.payload);
    default:
      return { kind: "unknown", kindByte: frame.kind };
  }
}

/** Decode an event payload, setting aside types and end reasons newer than this package. */
function decodeEvent(payload: Uint8Array): Message {
  const value = parseTagged(payload);
  const eventType = value["type"] as string;
  if (!Object.hasOwn(KNOWN_EVENT_TYPES, eventType)) {
    return { kind: "unknown_event", eventType };
  }
  const reason = value["reason"];
  if (eventType === "call_end" && !(typeof reason === "string" && Object.hasOwn(KNOWN_END_REASONS, reason))) {
    value["reason"] = "unknown";
  }
  return { kind: "event", event: value as Event };
}

/** Decode a signal event payload, setting aside types newer than this package. */
function decodeSignalEvent(payload: Uint8Array): Message {
  const value = parseTagged(payload);
  const eventType = value["type"] as string;
  if (!Object.hasOwn(KNOWN_SIGNAL_EVENT_TYPES, eventType)) {
    return { kind: "unknown_signal_event", eventType };
  }
  return { kind: "signal_event", event: value as SignalEvent };
}

/**
 * Decode a signal data payload: subtype (u8), stream time (u64), body. A
 * spectrum row's body is one level byte per column; other subtypes are
 * set aside for the caller to skip.
 */
export function decodeSignalData(payload: Uint8Array): Message {
  if (payload.length < SIGNAL_DATA_HEADER_BYTES) {
    throw new WireError(
      "signal_data_too_short",
      `signal data payload is ${payload.length} bytes, need at least ${SIGNAL_DATA_HEADER_BYTES}`,
    );
  }
  const subtype = payload[0] ?? 0;
  if (subtype !== SIGNAL_DATA_SPECTRUM) {
    return { kind: "unknown_signal_data", subtype };
  }
  const view = new DataView(payload.buffer, payload.byteOffset, payload.length);
  // Stream milliseconds stay far below 2^53 (285,000 years).
  const streamMs = Number(view.getBigUint64(SUBTYPE_BYTES));
  return { kind: "signal_data", spectrum: { stream_ms: streamMs, levels: payload.subarray(SIGNAL_DATA_HEADER_BYTES) } };
}

/** Decode an audio payload: call id (u64), sequence (u32), Opus packet. */
export function decodeAudio(payload: Uint8Array): AudioPacket {
  if (payload.length < AUDIO_HEADER_BYTES) {
    throw new WireError("audio_too_short", `audio payload is ${payload.length} bytes, need at least ${AUDIO_HEADER_BYTES}`);
  }
  const view = new DataView(payload.buffer, payload.byteOffset, payload.length);
  const callId = view.getBigUint64(0);
  // Event JSON carries call ids as numbers, so ids past 2^53 could not be
  // matched to their call. The engine counts calls from 1.
  if (callId > BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new WireError("call_id_too_large", `call id ${callId} exceeds ${Number.MAX_SAFE_INTEGER}`);
  }
  return {
    call_id: Number(callId),
    sequence: view.getUint32(CALL_ID_BYTES),
    data: payload.subarray(AUDIO_HEADER_BYTES),
  };
}

/**
 * Encode a command as one frame, byte for byte as the Rust side encodes
 * it (serde's field order).
 */
export function encodeCommand(command: Command): Uint8Array {
  return encodeFrame(FRAME_KIND.command, new TextEncoder().encode(commandJson(command)));
}

/** A command's JSON, with the keys in the order serde writes them. */
function commandJson(command: Command): string {
  switch (command.type) {
    case "subscribe": {
      const targets = command.targets.map(({ system, talkgroup }) => ({ system, talkgroup }));
      return JSON.stringify({ type: command.type, targets });
    }
    case "subscribe_all":
    case "signal_unsubscribe":
    case "signal_tune_reset":
    case "profile_get":
    case "users_get":
    case "gateway_status_get":
    case "gateway_history_get":
      return JSON.stringify({ type: command.type });
    case "investigate": {
      const { type, call_id } = command;
      return JSON.stringify({ type, call_id });
    }
    case "authenticate": {
      const { type, token } = command;
      return JSON.stringify({ type, token });
    }
    case "user_name": {
      const { type, user, name } = command;
      return JSON.stringify({ type, user, name });
    }
    case "user_profile_get": {
      const { type, user } = command;
      return JSON.stringify({ type, user });
    }
    case "user_profile_put": {
      const { type, user, base_version, settings } = command;
      return JSON.stringify({ type, user, base_version, settings });
    }
    case "profile_put": {
      // serde_json writes the settings' keys sorted; JSON.stringify keeps
      // their order, so the bytes match when the client's keys are sorted.
      const { type, base_version, settings } = command;
      return JSON.stringify({ type, base_version, settings });
    }
    case "signal_tune": {
      // A whole value is written 31 here and 31.0 by serde: both parse.
      const { type, param, value } = command;
      return JSON.stringify({ type, param, value });
    }
    case "signal_subscribe": {
      const { type, window, inspect_hz } = command;
      return JSON.stringify(inspect_hz === undefined ? { type, window } : { type, window, inspect_hz });
    }
    default: {
      // A command added in crates/wire fails to typecheck here.
      const unhandled: never = command;
      throw new TypeError(`unknown command ${JSON.stringify(unhandled)}`);
    }
  }
}

/** Parse a JSON payload that must be an object. */
function parseJson(payload: Uint8Array): Record<string, unknown> {
  let value: unknown;
  try {
    value = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(payload));
  } catch (error) {
    throw new WireError("json", `invalid JSON payload: ${String(error)}`);
  }
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new WireError("json", "invalid JSON payload: not an object");
  }
  return value as Record<string, unknown>;
}

/** Parse an event or command: an object with a string `type`. */
function parseTagged(payload: Uint8Array): Record<string, unknown> {
  const value = parseJson(payload);
  if (typeof value["type"] !== "string") {
    throw new WireError("json", "invalid JSON payload: missing field `type`");
  }
  return value;
}

function truncated(needed: number, available: number): WireError {
  return new WireError("truncated", `frame needs ${needed} bytes, ${available} available`);
}
