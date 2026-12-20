// The signal screen's state: wire messages in, a view snapshot out. No
// React and no DOM, so the tests drive it with golden frames.
//
// Following TUNING.md ("Subscribing"): after each `hello` the page asks
// for no audio (`subscribe` with no targets) and subscribes to the signal
// feed; it ignores feed messages until `info`, keeps only the tables of its
// window and the inspect events of its frequency, and may see a log entry
// again after a reconnect. React re-renders from `snapshot` (about 5 times
// a second); the spectrum rows, 5 a second, go only to the canvases
// (`subscribeData`), never through React.

import type { ConnectionStatus } from "@trunker/client-core";
import type {
  Command,
  FrameStrip,
  LogEntry,
  Message,
  ShadowSession,
  SignalEvent,
  SignalInfo,
  SignalInspect,
  SignalRefusal,
  SignalTable,
  SignalWindow,
} from "@trunker/protocol";

import { LoopHistory, clearTrails, newTrails } from "./history.ts";
import type { Trails } from "./history.ts";
import { refusalText } from "./knobs.ts";
import type { PendingTune } from "./knobs.ts";
import { mergeLog } from "./log.ts";
import { WaterfallHistory } from "./waterfall.ts";

/** Where the signal feed is for this page. */
export type FeedState =
  /** No open connection. */
  | "offline"
  /** Subscribed, waiting for `info`. */
  | "subscribing"
  /** `info` received: the feed runs. */
  | "live"
  /** The server has no signal feed. */
  | "not_enabled"
  /** The server already has as many signal subscribers as it takes. */
  | "busy";

/** A message for the user, from a refusal or an accepted tune. */
export type Notice = { tone: "info" | "warning"; text: string };

/** Everything the screen renders, except the canvases' buffers. */
export type SignalState = {
  connection: ConnectionStatus;
  feed: FeedState;
  /** The system name from the call events, once one is seen. */
  system: string | null;
  window: SignalWindow;
  /** The channel this page inspects, in Hz. */
  inspectHz: number | null;
  paused: boolean;
  info: SignalInfo | null;
  table: SignalTable | null;
  inspect: SignalInspect | null;
  /** The inspected voice channel's latest frame strip (sent once a second). */
  frames: FrameStrip | null;
  /** Receiver log, newest first. */
  log: readonly LogEntry[];
  /** This page's shadow session, from the engine's `shadow` replies. */
  session: ShadowSession | null;
  inspectNotice: Notice | null;
  tuneNotice: Notice | null;
};

/** Refusals that answer a tune, not a subscribe. */
const TUNE_REFUSALS: ReadonlySet<SignalRefusal> = new Set(["no_inspection", "unknown_param", "out_of_range", "shadow_busy"]);

const INITIAL: SignalState = {
  connection: { state: "stopped" },
  feed: "offline",
  system: null,
  window: "5m",
  inspectHz: null,
  paused: false,
  info: null,
  table: null,
  inspect: null,
  frames: null,
  log: [],
  session: null,
  inspectNotice: null,
  tuneNotice: null,
};

export class SignalStore {
  readonly #send: (command: Command) => boolean;
  #live: SignalState;
  #frozen: SignalState | null = null;
  #snapshot: SignalState;
  #pendingTune: PendingTune = null;
  readonly #listeners = new Set<() => void>();
  readonly #dataListeners = new Set<() => void>();
  /** The spectrum's history; rebuilt when the axis changes. */
  waterfall: WaterfallHistory | null = null;
  readonly loops = new LoopHistory();
  readonly trails: Trails = newTrails();

  constructor(send: (command: Command) => boolean, initial: Partial<Pick<SignalState, "window" | "inspectHz">> = {}) {
    this.#send = send;
    this.#live = { ...INITIAL, ...initial };
    this.#snapshot = this.#live;
  }

  /** The state to render: while paused, the feed's figures as they were. */
  readonly getSnapshot = (): SignalState => this.#snapshot;

  /** Listen for snapshot changes (React's useSyncExternalStore). */
  readonly subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  /** Listen for new canvas data: spectrum rows, loop readouts, points. */
  readonly subscribeData = (listener: () => void): (() => void) => {
    this.#dataListeners.add(listener);
    return () => this.#dataListeners.delete(listener);
  };

  onStatus(connection: ConnectionStatus): void {
    const open = connection.state === "open";
    this.#update({ connection, ...(open ? {} : { feed: "offline" as const, session: null }) });
  }

  onMessage(message: Message): void {
    switch (message.kind) {
      case "hello":
        this.#subscribeAll();
        return;
      case "event":
        if ("system" in message.event && message.event.system !== this.#live.system) this.#update({ system: message.event.system });
        return;
      case "signal_event":
        this.#onSignalEvent(message.event);
        return;
      case "signal_data":
        if (this.#live.feed !== "live" || this.waterfall === null) return;
        this.waterfall.push(message.spectrum.stream_ms, message.spectrum.levels);
        this.#notifyData();
        return;
      default:
        // Audio (none asked for), heartbeats, commands and kinds newer
        // than this page are not the signal screen's.
        return;
    }
  }

  /** Change the time window of the table, the frame counts and the views. */
  setWindow(window: SignalWindow): void {
    if (window === this.#live.window) return;
    this.#update({ window, table: null });
    this.#subscribeSignal();
  }

  /**
   * Inspect a channel (null: none). The engine ends a shadow session its
   * owner moves away from, so the page drops its own.
   */
  inspect(hz: number | null): void {
    if (hz === this.#live.inspectHz) return;
    const endsSession = this.#live.session !== null;
    this.loops.clear();
    clearTrails(this.trails);
    this.#update({
      inspectHz: hz,
      inspect: null,
      frames: null,
      inspectNotice: null,
      session: null,
      tuneNotice: endsSession ? { tone: "info", text: "Tuning session ended: the inspection moved to another channel." } : this.#live.tuneNotice,
    });
    this.#subscribeSignal();
  }

  /** Set a shadow receiver knob on the inspected channel. */
  tune(param: string, value: number): void {
    this.#pendingTune = { param, value };
    this.#send({ type: "signal_tune", param, value });
  }

  /** End the shadow session: every knob back to live. */
  resetTune(): void {
    this.#pendingTune = null;
    this.#send({ type: "signal_tune_reset" });
  }

  /** Ask for the feed again, after a `busy` refusal. */
  retry(): void {
    this.#subscribeSignal();
  }

  setPaused(paused: boolean): void {
    if (paused === this.#live.paused) return;
    this.#frozen = paused ? this.#live : null;
    this.#update({ paused });
    this.#notifyData();
  }

  #subscribeAll(): void {
    // A fresh connection: the engine knows nothing of this page.
    this.#update({ feed: "subscribing", info: null, table: null, inspect: null, frames: null, session: null });
    this.#send({ type: "subscribe", targets: [] });
    this.#subscribeSignal();
  }

  #subscribeSignal(): void {
    const { window, inspectHz } = this.#live;
    const sent = this.#send(inspectHz === null ? { type: "signal_subscribe", window } : { type: "signal_subscribe", window, inspect_hz: inspectHz });
    if (sent && this.#live.feed === "busy") this.#update({ feed: "subscribing" });
  }

  #onSignalEvent(event: SignalEvent): void {
    switch (event.type) {
      case "info":
        this.#onInfo(event);
        return;
      case "refused":
        this.#onRefused(event.reason);
        return;
      case "table":
        if (this.#live.feed === "live" && event.window === this.#live.window) this.#update({ table: event });
        return;
      case "inspect":
        this.#onInspect(event);
        return;
      case "log":
        this.#update({ log: mergeLog(this.#live.log, event.entries) });
        return;
      case "shadow":
        this.#pendingTune = null;
        this.#update({
          session: event.active ? event : null,
          tuneNotice: event.active
            ? { tone: "info", text: `Shadow receiver retuned on ${(event.frequency_hz / 1e6).toFixed(4)} MHz: a new epoch starts.` }
            : { tone: "info", text: "Shadow session ended: every knob is live again." },
        });
        return;
    }
  }

  #onInfo(info: SignalInfo): void {
    const axis = info.spectrum;
    const current = this.waterfall?.axis;
    const sameAxis =
      current !== undefined &&
      current.first_hz === axis.first_hz &&
      current.column_hz === axis.column_hz &&
      current.columns === axis.columns &&
      current.min_dbfs_hz === axis.min_dbfs_hz &&
      current.step_db === axis.step_db;
    if (!sameAxis) this.waterfall = new WaterfallHistory(axis);
    const inspectNotice = this.#live.inspectHz !== null && info.inspect_hz === null ? this.#live.inspectNotice : null;
    this.#update({ info, feed: "live", inspectNotice });
  }

  #onRefused(reason: SignalRefusal): void {
    if (reason === "not_enabled" && this.#live.feed !== "live") {
      this.#update({ feed: "not_enabled" });
    } else if (reason === "busy") {
      this.#update({ feed: "busy" });
    } else if (reason === "out_of_band") {
      this.#update({ inspectNotice: { tone: "warning", text: refusalText(reason, null) } });
    } else if (TUNE_REFUSALS.has(reason) || reason === "not_enabled") {
      this.#update({ tuneNotice: { tone: "warning", text: refusalText(reason, this.#pendingTune) } });
      this.#pendingTune = null;
    } else {
      this.#update({ tuneNotice: { tone: "warning", text: refusalText(reason, null) } });
    }
  }

  #onInspect(inspect: SignalInspect): void {
    if (this.#live.feed !== "live" || inspect.frequency_hz !== this.#live.inspectHz) return;
    this.loops.push(inspect.stream_ms, inspect.readouts);
    this.trails.points.push(inspect.constellation);
    this.trails.traces.push(inspect.eye);
    if (inspect.shadow === undefined) this.trails.shadowPoints.clear();
    else this.trails.shadowPoints.push(inspect.shadow.constellation);
    this.#update(inspect.frames === undefined ? { inspect } : { inspect, frames: inspect.frames });
    this.#notifyData();
  }

  #update(change: Partial<SignalState>): void {
    this.#live = { ...this.#live, ...change };
    const frozen = this.#frozen;
    this.#snapshot =
      frozen === null
        ? this.#live
        : { ...this.#live, info: frozen.info, table: frozen.table, inspect: frozen.inspect, frames: frozen.frames, log: frozen.log };
    for (const listener of this.#listeners) listener();
  }

  #notifyData(): void {
    for (const listener of this.#dataListeners) listener();
  }
}
