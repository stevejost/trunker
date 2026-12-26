// The /wire connection every client shares: one WebSocket to the engine
// (later the gateway), one trunker-wire frame per binary message, decoded
// with @trunker/protocol. It reconnects with backoff, and calls a server
// dead when no frame (not even the 15 s heartbeat) arrives for two
// heartbeats. A reconnect is a fresh connection, so the audio subscription
// given (`subscription`, `subscribe`) is sent again after every `hello`.
// `investigate` pairs a save request with its reply by call id (#252).
// With a token source it signs in to a gateway (#204): it authenticates
// after the hello, which says little of the systems then (#326), gets the
// full hello when the token is accepted, is open once `signed_in`, and sends a fresh token
// before the old one expires.
// Keep it free of React and the DOM.

import { HEARTBEAT_INTERVAL_MS, PROTOCOL_NAME, decodeFrame, encodeCommand, frameFromMessage } from "@trunker/protocol";
import type { Command, Event, InvestigateReply, Message, Role } from "@trunker/protocol";

import type { AccessToken, TokenSource } from "./platform/tokens.ts";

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

/** A token is replaced on the open connection this long before it expires, in ms, or half-way when it lives less than twice that. */
export const TOKEN_MARGIN_MS = 60_000;

/** Shortest wait before a token is replaced, or a failed replacement tried again, in ms. */
export const TOKEN_RETRY_MS = 10_000;

/** Longest wait before a token is replaced, in ms: a day, well within what a timer can hold. */
const TOKEN_MAX_WAIT_MS = 24 * 60 * 60 * 1000;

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
  | { state: "stopped" }
  /** The user must sign in (again); `reason` is null when they never had. It reconnects only on `start`. */
  | { state: "signed_out"; reason: string | null };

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

/** The commands that choose which calls' audio a connection gets. */
export type SubscriptionCommand = Extract<Command, { type: "subscribe" | "subscribe_all" }>;

/** The reason given when a server answers `investigate` with `unsupported`. */
export const INVESTIGATE_UNSUPPORTED = "this server cannot save conversations";

/** What a connection needs. */
export type ConnectionOptions = {
  /** The `ws:` or `wss:` URL of `/wire` or `/wire/signal`. */
  url: string;
  /** Every decoded message, `hello` first on each connection; one that names no system before signing in is left out. */
  onMessage: (message: Message) => void;
  /** Each change of status. */
  onStatus?: (status: ConnectionStatus) => void;
  /** Opens a socket; the global `WebSocket` by default. */
  createSocket?: (url: string) => SocketLike;
  timers?: Timers;
  backoff?: Backoff;
  /** Jitter source in [0, 1). */
  random?: () => number;
  /**
   * The audio subscription to send after every `hello`; none by default
   * (the signal-only endpoint takes none). Change it with `subscribe`.
   */
  subscription?: SubscriptionCommand;
  /** Signs in to a gateway that needs it; without one the connection never authenticates. */
  tokens?: TokenSource;
};

/** One `investigate` waiting for its reply. */
type PendingInvestigate = {
  resolve: (reply: InvestigateReply) => void;
  reject: (error: Error) => void;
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
  /** The server serves this socket: it said hello and, with a token source, `signed_in`. */
  #greeted = false;
  #subscription: SubscriptionCommand | null;
  /** This socket's first hello came; with a token source another follows it, once signed in. */
  #heardHello = false;
  /** Counts openings, so that a token that comes after `stop` opens nothing. */
  #opening = 0;
  /** The access token this socket authenticates with; null without a token source. */
  #token: AccessToken | null = null;
  #tokenTimer: unknown = null;
  /** The token the server refused last, and why, until it accepts one. */
  #refusal: { token: string; reason: string } | null = null;
  #role: Role | null = null;
  /** Investigate requests sent on this socket, by call id, oldest first. */
  #investigations = new Map<number, PendingInvestigate[]>();

  constructor(options: ConnectionOptions) {
    this.#options = options;
    this.#timers = options.timers ?? SYSTEM_TIMERS;
    this.#subscription = options.subscription ?? null;
  }

  /** What the user may do, as the gateway said when last signed in; null without signing in. */
  get role(): Role | null {
    return this.#role;
  }

  /** The user the current token is for, unverified (see AccessToken); null without one. */
  get user(): string | null {
    return this.#token?.subject ?? null;
  }

  /** Whether the socket is open and its server has said hello, and `signed_in` with a token source. */
  get ready(): boolean {
    return this.#greeted && this.#socket?.readyState === SOCKET_OPEN;
  }

  /** Open the connection; it reconnects by itself until `stop`. */
  start(): void {
    if (!this.#stopped) return;
    this.#stopped = false;
    this.#open();
  }

  /** Close the connection and stop reconnecting. */
  stop(): void {
    this.#end({ state: "stopped" });
  }

  /**
   * While waiting to reconnect, try again now with the backoff reset: a
   * phone that wakes up should not sit out the delay it built up asleep.
   */
  retryNow(): void {
    if (this.#stopped || this.#retry === null) return;
    this.#clearRetry();
    this.#failures = 0;
    this.#open();
  }

  /**
   * Choose which calls' audio to get: sent now when the connection is
   * `ready`, and again after every reconnect.
   */
  subscribe(command: SubscriptionCommand): void {
    this.#subscription = command;
    if (this.ready) this.send(command);
  }

  /**
   * Ask the server to save the conversation of call `callId` (#236). Resolves
   * with its `investigate_reply` for that call (also passed to `onMessage`);
   * rejects when the request cannot be sent or the socket closes first.
   */
  investigate(callId: number): Promise<InvestigateReply> {
    if (!this.ready || !this.send({ type: "investigate", call_id: callId })) {
      return Promise.reject(new Error("not connected"));
    }
    return new Promise((resolve, reject) => {
      const waiting = this.#investigations.get(callId) ?? [];
      waiting.push({ resolve, reject });
      this.#investigations.set(callId, waiting);
    });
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
    const { tokens } = this.#options;
    if (tokens === undefined) this.#openSocket();
    else void this.#openSignedIn(tokens);
  }

  /** Get a token first, then open: a gateway waits only seconds for it after its hello. */
  async #openSignedIn(tokens: TokenSource): Promise<void> {
    this.#opening += 1;
    const opening = this.#opening;
    let token: AccessToken | null;
    try {
      token = await tokens.token(this.#refusal?.token);
    } catch (error) {
      if (opening === this.#opening) this.#retryLater(`could not renew the sign-in: ${error instanceof Error ? error.message : String(error)}`);
      return;
    }
    if (opening !== this.#opening) return;
    if (token === null) {
      this.#end({ state: "signed_out", reason: this.#refusal?.reason ?? null });
      return;
    }
    this.#token = token;
    this.#openSocket();
  }

  #openSocket(): void {
    const socket = (this.#options.createSocket ?? openWebSocket)(this.#options.url);
    socket.binaryType = "arraybuffer";
    this.#socket = socket;
    this.#greeted = false;
    this.#heardHello = false;
    this.#armWatchdog(CONNECT_TIMEOUT_MS, `not open after ${CONNECT_TIMEOUT_MS / 1000} s`);
    socket.onopen = () => {
      if (socket !== this.#socket) return;
      this.#armSilenceWatchdog();
      if (this.#token === null) this.#status({ state: "open" });
    };
    socket.onmessage = (event) => {
      if (socket === this.#socket) this.#receive(event.data);
    };
    socket.onclose = (event) => {
      if (socket !== this.#socket) return;
      this.#socket = null;
      this.#socketGone();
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
      if (this.#token === null) this.#greet();
      else if (!this.#heardHello) {
        this.#heardHello = true;
        this.#authenticate(this.#token);
        // One that names the systems is passed on: an older gateway sends no second hello.
        if ((message.hello.systems ?? []).length === 0) return;
      }
    } else if (message.kind === "event") {
      if (this.#token !== null && this.#answerSignIn(message.event)) return;
      this.#answerInvestigate(message.event);
    }
    this.#options.onMessage(message);
  }

  /** The server serves this socket from here on. */
  #greet(): void {
    // Only a server that answers resets the backoff, so one that
    // accepts and hangs up at once is not hammered.
    this.#failures = 0;
    this.#greeted = true;
    if (this.#subscription !== null) this.send(this.#subscription);
  }

  /** Sign this socket in with `token`, and replace it before it expires. */
  #authenticate(token: AccessToken): void {
    this.#token = token;
    this.send({ type: "authenticate", token: token.token });
    if (token.expiresInMs === null) return; // the server says when: `auth_expired`
    const wait = Math.max(token.expiresInMs - TOKEN_MARGIN_MS, token.expiresInMs / 2, TOKEN_RETRY_MS);
    this.#replaceTokenIn(Math.min(wait, TOKEN_MAX_WAIT_MS));
  }

  #replaceTokenIn(ms: number): void {
    this.#clearTokenTimer();
    this.#tokenTimer = this.#timers.set(() => void this.#replaceToken(), ms);
  }

  /**
   * Send a fresh token on the open connection. While none can be had the
   * old one serves until the server ends the connection.
   */
  async #replaceToken(): Promise<void> {
    const socket = this.#socket;
    try {
      const token = await this.#options.tokens?.token(this.#token?.token);
      if (socket === this.#socket && token) this.#authenticate(token);
    } catch {
      if (socket === this.#socket) this.#replaceTokenIn(TOKEN_RETRY_MS);
    }
  }

  /** Act on the gateway's answer to a token; true when it ended the socket. */
  #answerSignIn(event: Event): boolean {
    if (event.type === "signed_in") {
      this.#refusal = null;
      this.#role = event.role;
      if (this.#greeted) return false; // a replaced token
      this.#greet();
      this.#status({ state: "open" });
      return false;
    }
    if (event.type !== "auth_failed" && event.type !== "auth_expired") return false;
    const reason = event.type === "auth_failed" ? event.reason : "the sign-in expired";
    // A second token refused in a row: another would be too.
    const again = this.#refusal !== null;
    this.#refusal = { token: this.#token?.token ?? "", reason };
    if (again) this.#end({ state: "signed_out", reason });
    else this.#drop(CLOSE_NORMAL, "the sign-in was refused or expired");
    return true;
  }

  /**
   * Settle the `investigate` an event answers: an `investigate_reply` names
   * its call; an `unsupported` one answers the oldest request (a server
   * answers commands in order).
   */
  #answerInvestigate(event: Event): void {
    if (event.type === "investigate_reply") {
      const { type: _type, ...reply } = event;
      this.#takeInvestigate(event.call_id)?.resolve(reply);
    } else if (event.type === "unsupported" && event.command === "investigate") {
      const [callId] = this.#investigations.keys();
      if (callId === undefined) return;
      this.#takeInvestigate(callId)?.resolve({ call_id: callId, accepted: false, reason: INVESTIGATE_UNSUPPORTED });
    }
  }

  /** Remove and return the oldest request waiting for call `callId`. */
  #takeInvestigate(callId: number): PendingInvestigate | undefined {
    const waiting = this.#investigations.get(callId);
    const first = waiting?.shift();
    if (waiting?.length === 0) this.#investigations.delete(callId);
    return first;
  }

  /** The socket is gone: no reply to a request sent on it will come. */
  #socketGone(): void {
    this.#greeted = false;
    this.#clearTokenTimer();
    const waiting = [...this.#investigations.values()].flat();
    this.#investigations.clear();
    for (const request of waiting) request.reject(new Error("the connection closed before the reply"));
  }

  /** Close the connection for good, until `start`. */
  #end(status: ConnectionStatus): void {
    this.#stopped = true;
    this.#opening += 1;
    this.#refusal = null;
    this.#role = null;
    this.#clearRetry();
    this.#clearWatchdog();
    const socket = this.#socket;
    this.#socket = null;
    socket?.close(CLOSE_NORMAL, "client stopped");
    this.#socketGone();
    this.#status(status);
  }

  /** Close the current socket ourselves and schedule a retry. */
  #drop(code: number, reason: string): void {
    const socket = this.#socket;
    this.#socket = null;
    socket?.close(code, reason.slice(0, 120));
    this.#socketGone();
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

  #clearTokenTimer(): void {
    if (this.#tokenTimer !== null) this.#timers.clear(this.#tokenTimer);
    this.#tokenTimer = null;
  }

  #clearRetry(): void {
    if (this.#retry !== null) this.#timers.clear(this.#retry);
    this.#retry = null;
  }

  #status(status: ConnectionStatus): void {
    this.#options.onStatus?.(status);
  }
}
