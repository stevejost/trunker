// The engine's golden frames (clients/packages/protocol/fixtures/), decoded
// as the page decodes them, so the tests drive the screen's logic with
// exactly what crates/wire writes.

import { readFileSync } from "node:fs";
import { join } from "node:path";

import { decodeFrame, frameFromMessage } from "@trunker/protocol";
import type { Message, SignalEvent } from "@trunker/protocol";

const FIXTURES = join(import.meta.dirname, "..", "..", "..", "packages", "protocol", "fixtures");

/** A fixture file decoded into its message. */
export function message(name: string): Message {
  return decodeFrame(frameFromMessage(new Uint8Array(readFileSync(join(FIXTURES, `${name}.bin`)))));
}

/** A signal event fixture, by file name without `.bin`. */
export function signalEvent<T extends SignalEvent["type"]>(name: string, type: T): Extract<SignalEvent, { type: T }> {
  const decoded = message(name);
  if (decoded.kind !== "signal_event" || decoded.event.type !== type) throw new Error(`${name} is not a ${type} signal event`);
  return decoded.event as Extract<SignalEvent, { type: T }>;
}

/** A signal event as a message, for feeding the store. */
export function asMessage(event: SignalEvent): Message {
  return { kind: "signal_event", event };
}
