// Test doubles shared by the connection and session tests: a socket the
// test drives by hand, timers that run only when advanced, and an
// in-process server that speaks trunker-wire over the fake sockets.

import { FRAME_KIND, decodeFrame, encodeFrame, frameFromMessage } from "@trunker/protocol";
import type { Command, Event, Hello, SystemInfo } from "@trunker/protocol";

import type { SocketLike, Timers } from "../src/index.ts";

/** A socket driven by the test: it opens, receives and closes when told. */
export class FakeSocket implements SocketLike {
  binaryType = "blob";
  readyState = 0;
  sent: Uint8Array[] = [];
  closed: { code: number | undefined; reason: string | undefined } | null = null;
  onopen: ((event: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number; reason: string }) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  readonly url: string;

  constructor(url: string) {
    this.url = url;
  }
  send(data: Uint8Array): void {
    this.sent.push(data);
  }
  close(code?: number, reason?: string): void {
    this.closed = { code, reason };
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }
  receive(data: unknown): void {
    this.onmessage?.({ data });
  }
  serverClose(code: number): void {
    this.readyState = 3;
    this.onclose?.({ code, reason: "" });
  }
}

/** Timers run by hand: `advance` fires what is due, in order. */
export class FakeTimers implements Timers {
  now = 0;
  #next = 1;
  #pending = new Map<number, { at: number; callback: () => void }>();
  set(callback: () => void, ms: number): unknown {
    const handle = this.#next++;
    this.#pending.set(handle, { at: this.now + ms, callback });
    return handle;
  }
  clear(handle: unknown): void {
    this.#pending.delete(handle as number);
  }
  advance(ms: number): void {
    const until = this.now + ms;
    for (;;) {
      const due = [...this.#pending.entries()].filter(([, timer]) => timer.at <= until).sort((a, b) => a[1].at - b[1].at)[0];
      if (due === undefined) break;
      this.#pending.delete(due[0]);
      this.now = due[1].at;
      due[1].callback();
    }
    this.now = until;
  }
}

/** One wire frame as a WebSocket message's data. */
function message(kind: number, payload: Uint8Array): ArrayBuffer {
  const bytes = encodeFrame(kind, payload);
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length) as ArrayBuffer;
}

/** A hello frame naming `systems`. */
export function helloMessage(systems: SystemInfo[]): ArrayBuffer {
  const hello: Hello = {
    protocol: "trunker",
    version: 1,
    audio: { codec: "opus", sample_rate: 8000, channels: 1, frame_ms: 20 },
    systems,
  };
  return message(FRAME_KIND.hello, new TextEncoder().encode(JSON.stringify(hello)));
}

/** An event frame. */
export function eventMessage(event: Event): ArrayBuffer {
  return message(FRAME_KIND.event, new TextEncoder().encode(JSON.stringify(event)));
}

/** An audio frame: call id (u64 BE), sequence (u32 BE), then the packet. */
export function audioMessage(callId: number, sequence: number, packet: Uint8Array): ArrayBuffer {
  const payload = new Uint8Array(12 + packet.length);
  const view = new DataView(payload.buffer);
  view.setBigUint64(0, BigInt(callId));
  view.setUint32(8, sequence);
  payload.set(packet, 12);
  return message(FRAME_KIND.audio, payload);
}

/** The commands a socket sent, decoded. */
export function sentCommands(socket: FakeSocket): Command[] {
  return socket.sent.flatMap((bytes) => {
    const decoded = decodeFrame(frameFromMessage(bytes));
    return decoded.kind === "command" ? [decoded.command] : [];
  });
}

/**
 * A server behind every socket the client opens: `accept` opens the latest
 * one and says hello, then calls `onAccept` (to replay calls in progress).
 * With `unsigned` it is a gateway that needs signing in (#326): it says that
 * hello first, and calls `onUnsigned` while it checks the token.
 */
export class FakeServer {
  readonly sockets: FakeSocket[] = [];
  systems: SystemInfo[];
  onAccept: () => void = () => {};
  unsigned: SystemInfo[] | null = null;
  onUnsigned: () => void = () => {};

  constructor(systems: SystemInfo[]) {
    this.systems = systems;
  }

  readonly createSocket = (url: string): FakeSocket => {
    const socket = new FakeSocket(url);
    this.sockets.push(socket);
    return socket;
  };

  /** The socket opened last. */
  get socket(): FakeSocket {
    const socket = this.sockets.at(-1);
    if (socket === undefined) throw new Error("no socket was opened");
    return socket;
  }

  /** Open the latest socket and say hello. */
  accept(): void {
    this.socket.open();
    if (this.unsigned !== null) {
      this.socket.receive(helloMessage(this.unsigned));
      this.onUnsigned();
    }
    this.socket.receive(helloMessage(this.systems));
    this.onAccept();
  }

  send(event: Event): void {
    this.socket.receive(eventMessage(event));
  }

  sendAudio(callId: number, sequence: number, packet: Uint8Array): void {
    this.socket.receive(audioMessage(callId, sequence, packet));
  }

  /** A heartbeat, as the server sends after 15 s idle. */
  heartbeat(): void {
    this.socket.receive(message(FRAME_KIND.heartbeat, new Uint8Array(0)));
  }

  /** The latest socket's commands. */
  commands(): Command[] {
    return sentCommands(this.socket);
  }

  /** The server goes away (an abnormal close). */
  drop(): void {
    this.socket.serverClose(1006);
  }
}
