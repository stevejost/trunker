// The app shell: the shared header, then the Signal screen, the only
// screen so far (the scanner's screens come with #253).

import { useSyncExternalStore } from "react";

import { BandView } from "./components/BandView.tsx";
import { ChannelTable } from "./components/ChannelTable.tsx";
import { Header } from "./components/Header.tsx";
import { InspectPanel } from "./components/InspectPanel.tsx";
import { ReceiverEvents } from "./components/ReceiverEvents.tsx";
import { ReceiverStrip } from "./components/ReceiverStrip.tsx";
import { TuningPanel } from "./components/TuningPanel.tsx";
import { VoiceFrames } from "./components/VoiceFrames.tsx";
import { refusalText } from "./signal/knobs.ts";
import type { SignalState, SignalStore } from "./signal/store.ts";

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

export function App(props: { store: SignalStore }) {
  const { store } = props;
  const state = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const live = state.feed === "live";
  // Once the feed has run, a lost connection keeps the screen (dimmed,
  // with its filters and tabs) under the message, rather than blanking it.
  const screen = state.info !== null && state.feed !== "not_enabled";
  return (
    <div className="min-h-screen">
      <Header state={state} />
      <main className="mx-auto box-border flex max-w-[1440px] flex-col gap-5 px-6 py-5">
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
    </div>
  );
}
