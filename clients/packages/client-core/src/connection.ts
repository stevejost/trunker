// The /wire connection every client shares: one WebSocket to the engine
// (later the gateway), one trunker-wire frame per binary message, decoded
// with @trunker/protocol. It reconnects with backoff, and calls a server
// dead when no frame (not even the 15 s heartbeat) arrives for two
// heartbeats. What to send after each `hello` is the caller's: a reconnect
// is a fresh connection, so the caller subscribes again. #252 grows this
// module (resubscription, audio); keep it free of React and the DOM.

import { HEARTBEAT_INTERVAL_MS, PROTOCOL_NAME, decodeFrame, encodeCommand, frameFromMessage } from "@trunker/protocol";
import type { Command, Message } from "@trunker/protocol";

/** Close code for a normal close (RFC 6455 §7.4.1). */
export const CLOSE_NORMAL = 1000;

/** Close code for a protocol violation (RFC 6455 §7.4.1). */
export const CLOSE_PROTOCOL_ERROR = 1002;

/** Close code this client uses when the server went silent (private use, RFC 6455 §7.4.2). */
export const CLOSE_SERVER_SILENT = 4000;

/** `readyState` of an open WebSocket. */
const SOCKET_OPEN = 1;

/** Silence after which the server is presumed dead, in ms: two heartbeat intervals and a margin. */
export const SILENCE_TIMEOUT_MS = 2 * HEARTBEAT_INTERVAL_MS + 5_000;

/**
 * Time a socket may take to open, in ms, before it is given up and
 * retried: a LAN server answers at once, and the browser's own limit can
 * be minutes.
 */
export const CONNECT_TIMEOUT_MS = 10_000;

/** Reconnect delays: `initialMs · factor^(attempt − 1)`, at most `maxMs`, before jitter. */
export type Backoff = {
  /** Delay before the first retry, in ms. */
  initialMs: number;
  /** Longest delay, in ms. */
  maxMs: number;
  /** Growth per failed attempt. */
  factor: number;
};

/** Half a second, doubling to 15 s. */
export const DEFAULT_BACKOFF: Backoff = { initialMs: 500, maxMs: 15_000, factor: 2 };

/**
 * Delay before reconnect attempt `attempt` (1 for the first retry), in ms:
 * exponential and capped, scaled by a jitter between 50% and 100% so that
 * clients dropped together do not return together. `random` is in [0, 1).
 */
export function backoffDelay(attempt: number, backoff: Backoff, random: () => number): number {
  const exponential = backoff.initialMs * backoff.factor ** Math.max(0, attempt - 1);
  return Math.round(Math.min(backoff.maxMs, exponential) * (0.5 + 0.5 * random()));
}

/** Where the connection is. */
export type ConnectionStatus =
  | { state: "connecting"; attempt: number }
  | { state: "open" }
  | { state: "waiting"; attempt: number; retryInMs: number; reason: string }
  | { state: "stopped" };

/** The part of a WebSocket the connection uses; the browser's and Node's fit it. */
export interface SocketLike {
  binaryType: string;
  readonly readyState: number;
  send(data: Uint8Array): void;
  close(code?: number, reason?: string): void;
  onopen: ((event: unknown) => void) | null;
  onmessage: ((event: { data: unknown }) => void) | null;
  onclose: ((event: { code: number; reason: string }) => void) | null;
  onerror: ((event: unknown) => void) | null;
}

/** Timer functions, replaceable in tests. */
export type Timers = {
  set(callback: () => void, ms: number): unknown;
  clear(handle: unknown): void;
};

/** What a connection needs. */
export type ConnectionOptions = {
  /** The `ws:` or `wss:` URL of `/wire` or `/wire/signal`. */
  url: string;
  /** Every decoded message, `hello` first on each connection. */
  onMessage: (message: Message) => void;
  /** Each change of status. */
  onStatus?: (status: ConnectionStatus) => void;
  /** Opens a socket; the global `WebSocket` by default. */
  createSocket?: (url: string) => SocketLike;
  timers?: Timers;
  backoff?: Backoff;
  /** Jitter source in [0, 1). */
  random?: () => number;
};

const SYSTEM_TIMERS: Timers = {
  set: (callback, ms) => setTimeout(callback, ms),
  clear: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

function openWebSocket(url: string): SocketLike {
  return new WebSocket(url) as unknown as SocketLike;
}

/** The trunker-wire endpoint: every event, and audio by subscription. */
export const WIRE_PATH = "/wire";

/**
 * The signal-only endpoint (#280): the hello, heartbeats and the signal
 * feed once subscribed; never an event or audio, so never a unit ID.
 */
export const SIGNAL_WIRE_PATH = "/wire/signal";

/** The URL of `path` (by default `/wire`) on the page's own origin: same host, `wss:` under HTTPS. */
export function wireUrl(location: { protocol: string; host: string }, path: string = WIRE_PATH): string {
  return `${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}${path}`;
}

/** One logical connection to `/wire`, reopened until stopped. */
export class WireConnection {
  readonly #options: ConnectionOptions;
  readonly #timers: Timers;
  #socket: SocketLike | null = null;
  #failures = 0;
  #retry: unknown = null;
  #watchdog: unknown = null;
  #stopped = true;

  constructor(options: ConnectionOptions) {
    this.#options = options;
    this.#timers = options.timers ?? SYSTEM_TIMERS;
  }

  /** Open the connection; it reconnects by itself until `stop`. */
  start(): void {
    if (!this.#stopped) return;
    this.#stopped = false;
    this.#open();
  }

  /** Close the connection and stop reconnecting. */
  stop(): void {
    this.#stopped = true;
    this.#clearRetry();
    this.#clearWatchdog();
    const socket = this.#socket;
    this.#socket = null;
    socket?.close(CLOSE_NORMAL, "client stopped");
    this.#status({ state: "stopped" });
  }

  /** Send a command; false (and nothing sent) unless the socket is open. */
  send(command: Command): boolean {
    const socket = this.#socket;
    if (socket === null || socket.readyState !== SOCKET_OPEN) return false;
    socket.send(encodeCommand(command));
    return true;
  }

  #open(): void {
    this.#retry = null;
    this.#status({ state: "connecting", attempt: this.#failures + 1 });
    const socket = (this.#options.createSocket ?? openWebSocket)(this.#options.url);
    socket.binaryType = "arraybuffer";
    this.#socket = socket;
    this.#armWatchdog(CONNECT_TIMEOUT_MS, `not open after ${CONNECT_TIMEOUT_MS / 1000} s`);
    socket.onopen = () => {
      if (socket !== this.#socket) return;
      this.#armSilenceWatchdog();
      this.#status({ state: "open" });
    };
    socket.onmessage = (event) => {
      if (socket === this.#socket) this.#receive(event.data);
    };
    socket.onclose = (event) => {
      if (socket !== this.#socket) return;
      this.#socket = null;
      this.#retryLater(`closed with code ${event.code}${event.reason ? `: ${event.reason}` : ""}`);
    };
    socket.onerror = () => {
      // A close event follows every error; it schedules the retry.
    };
  }

  #receive(data: unknown): void {
    this.#armSilenceWatchdog();
    if (!(data instanceof ArrayBuffer)) {
      this.#drop(CLOSE_PROTOCOL_ERROR, "a text message: /wire sends binary frames only");
      return;
    }
    let message: Message;
    try {
      message = decodeFrame(frameFromMessage(new Uint8Array(data)));
    } catch (error) {
      this.#drop(CLOSE_PROTOCOL_ERROR, `undecodable frame: ${String(error)}`);
      return;
    }
    if (message.kind === "hello") {
      if (message.hello.protocol !== PROTOCOL_NAME) {
        this.#drop(CLOSE_PROTOCOL_ERROR, `not a trunker-wire server (protocol "${message.hello.protocol}")`);
        return;
      }
      // Only a server that answers resets the backoff, so one that
      // accepts and hangs up at once is not hammered.
      this.#failures = 0;
    }
    this.#options.onMessage(message);
  }

  /** Close the current socket ourselves and schedule a retry. */
  #drop(code: number, reason: string): void {
    const socket = this.#socket;
    this.#socket = null;
    socket?.close(code, reason.slice(0, 120));
    this.#retryLater(reason);
  }

  #retryLater(reason: string): void {
    this.#clearWatchdog();
    if (this.#stopped) return;
    this.#failures += 1;
    const retryInMs = backoffDelay(this.#failures, this.#options.backoff ?? DEFAULT_BACKOFF, this.#options.random ?? Math.random);
    this.#status({ state: "waiting", attempt: this.#failures, retryInMs, reason });
    this.#retry = this.#timers.set(() => this.#open(), retryInMs);
  }

  #armSilenceWatchdog(): void {
    this.#armWatchdog(SILENCE_TIMEOUT_MS, `no frame for ${SILENCE_TIMEOUT_MS / 1000} s`);
  }

  /** Drop the socket unless the watchdog is re-armed within `ms`. */
  #armWatchdog(ms: number, reason: string): void {
    this.#clearWatchdog();
    this.#watchdog = this.#timers.set(() => {
      this.#watchdog = null;
      this.#drop(CLOSE_SERVER_SILENT, reason);
    }, ms);
  }

  #clearWatchdog(): void {
    if (this.#watchdog !== null) this.#timers.clear(this.#watchdog);
    this.#watchdog = null;
  }

  #clearRetry(): void {
    if (this.#retry !== null) this.#timers.clear(this.#retry);
    this.#retry = null;
  }

  #status(status: ConnectionStatus): void {
    this.#options.onStatus?.(status);
  }
}
