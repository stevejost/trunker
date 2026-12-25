// The Signal screen (#203, admin only): the receiver strip, band view,
// channel table, inspection, voice frames, receiver log and tuning, from
// the signal-only endpoint.

import { useSyncExternalStore } from "react";

import { controlRow, controlSummary } from "../signal/table.ts";
import { refusalText } from "../signal/knobs.ts";
import type { SignalState, SignalStore } from "../signal/store.ts";
import { BandView } from "./BandView.tsx";
import { ChannelTable } from "./ChannelTable.tsx";
import { InspectPanel } from "./InspectPanel.tsx";
import { ReceiverEvents } from "./ReceiverEvents.tsx";
import { ReceiverStrip } from "./ReceiverStrip.tsx";
import { TuningPanel } from "./TuningPanel.tsx";
import { VoiceFrames } from "./VoiceFrames.tsx";
import { SystemPill } from "./Header.tsx";

function statusWord(state: SignalState): { word: string; dot: string; pulse: boolean } {
  if (state.connection.state !== "open") {
    return { word: state.connection.state === "waiting" ? "Reconnecting" : "Connecting", dot: "bg-zinc-400", pulse: false };
  }
  if (state.paused) return { word: "Paused", dot: "bg-zinc-400", pulse: false };
  if (state.feed !== "live") return { word: "Connected", dot: "bg-zinc-400", pulse: false };
  return { word: "Live", dot: "bg-green-400", pulse: true };
}

/** The header pill on the Signal screen: the engine's system name, the feed's state, the control channel. */
export function SignalPill(props: { store: SignalStore }) {
  const state = useSyncExternalStore(props.store.subscribe, props.store.getSnapshot);
  const status = statusWord(state);
  const control = controlRow(state.table);
  return (
    <SystemPill dot={status.dot} pulse={status.pulse}>
      {/* The engine's --system name, from info; servers before #280 send none. */}
      <span className="font-semibold">{state.info?.system ? state.info.system.toUpperCase() : "trunker"}</span>
      {/* Only the state is announced, not the figures that change every table. */}
      <span className="text-zinc-400" role="status" aria-live="polite">
        {status.word}
      </span>
      {control !== null && <span className="font-mono text-xs text-zinc-400">· {controlSummary(control)}</span>}
    </SystemPill>
  );
}

/** What stands in for the screen until the feed runs. */
function FeedMessage(props: { store: SignalStore; state: SignalState }) {
  const { store, state } = props;
  const connection = state.connection;
  let text: string;
  let retry = false;
  if (state.feed === "not_enabled") {
    text = "Signal feed not enabled on this server.";
  } else if (state.feed === "busy") {
    text = refusalText("busy", null);
    retry = true;
  } else if (connection.state === "waiting") {
    text = `Lost the connection to the engine (${connection.reason}). Reconnecting…`;
  } else if (connection.state === "open") {
    text = "Connected. Waiting for the signal feed…";
  } else {
    text = "Connecting to the engine…";
  }
  return (
    <div role="status" className="flex flex-wrap items-center gap-3 rounded-2xl border border-line bg-panel px-4 py-6 text-zinc-300">
      <span>{text}</span>
      {retry && (
        <button type="button" onClick={() => store.retry()} className="rounded-[10px] border border-edge bg-line px-3.5 py-2 font-semibold text-zinc-50">
          Retry
        </button>
      )}
    </div>
  );
}

export function SignalScreen(props: { store: SignalStore }) {
  const { store } = props;
  const state = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const live = state.feed === "live";
  // Once the feed has run, a lost connection keeps the screen (dimmed,
  // with its filters and tabs) under the message, rather than blanking it.
  const screen = state.info !== null && state.feed !== "not_enabled";
  return (
    <main className="mx-auto box-border flex w-full max-w-[1440px] flex-col gap-5 px-6 py-5">
      <h1 className="sr-only">Signal debugger</h1>
      {!live && <FeedMessage store={store} state={state} />}
      {screen && (
        <div className={`flex flex-col gap-5 ${live ? "" : "opacity-50"}`} aria-busy={!live}>
          <ReceiverStrip state={state} onWindow={(window) => store.setWindow(window)} onPause={(paused) => store.setPaused(paused)} />
          <BandView store={store} state={state} />
          <div className="flex flex-wrap items-start gap-5">
            <ChannelTable state={state} onInspect={(hz) => store.inspect(hz)} />
            <InspectPanel store={store} state={state} />
          </div>
          <div className="flex flex-wrap items-start gap-5">
            <VoiceFrames state={state} />
            <ReceiverEvents state={state} />
          </div>
          <TuningPanel store={store} state={state} />
        </div>
      )}
    </main>
  );
}
