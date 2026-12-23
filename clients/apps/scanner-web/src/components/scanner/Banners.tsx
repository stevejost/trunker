// The strips under the header: the emergency banner, the audio gate
// (browsers need a click before a page plays sound) and the lost
// connection.

import type { ScannerStore } from "../../scanner/store.ts";
import { emergencyView } from "../../scanner/view.ts";

export function EmergencyBanner(props: { store: ScannerStore; say: (text: string) => void }) {
  const { store, say } = props;
  const scanner = store.session.scanner;
  const view = emergencyView(scanner, store.now());
  if (view === null) return null;
  const listen = () => {
    store.act((t) => {
      scanner.listen(view.callId, t);
      scanner.acknowledge();
    });
    say(`Listening to the emergency on ${view.title}.`);
  };
  return (
    <div role="alert" className="flex flex-wrap items-center gap-3.5 border-b border-[#991B1B] bg-[#450A0A] px-6 py-3">
      <span className="rounded-md bg-[#DC2626] px-2.5 py-1 text-xs font-bold tracking-[0.08em] text-white">EMERGENCY</span>
      <span className="font-semibold text-[#FEE2E2]">{view.title}</span>
      <span className="text-[#FECACA]">{view.detail}</span>
      <div className="flex-1" />
      {view.canListen && (
        <button type="button" onClick={listen} className="rounded-[10px] border-0 bg-white px-4 py-[9px] font-bold text-[#450A0A]">
          Listen
        </button>
      )}
      <button type="button" onClick={() => store.act(() => scanner.acknowledge())} className="rounded-[10px] border border-[#F87171] bg-transparent px-4 py-[9px] font-semibold text-[#FEE2E2]">
        Dismiss
      </button>
    </div>
  );
}

export function AudioGate(props: { store: ScannerStore }) {
  const { store } = props;
  if (store.output.running) return null;
  return (
    <div className="flex flex-wrap items-center gap-3.5 border-b border-line bg-[#111113] px-6 py-2.5">
      <button type="button" onClick={() => void store.startAudio()} className="rounded-[10px] border-0 bg-zinc-50 px-4 py-2 font-bold text-zinc-950 hover:bg-white">
        Start audio
      </button>
      <span className="text-[13px] text-zinc-400">
        {store.audioError === null ? (store.output.offText ?? "Browsers need a click before a page can play sound.") : `Audio unavailable: ${store.audioError}`}
      </span>
    </div>
  );
}

export function ConnectionBanner(props: { store: ScannerStore }) {
  const { store } = props;
  const status = store.status;
  if (status.state !== "waiting") return null;
  const seconds = Math.max(0, Math.ceil(((store.retryAt ?? store.now()) - store.now()) / 1000));
  return (
    <div className="flex flex-wrap items-center gap-3.5 border-b border-line bg-[#1C1917] px-6 py-2.5 text-[13px] text-zinc-300">
      <span>
        Lost the connection to the receiver ({status.reason}). Reconnecting in {seconds} s; calls and audio resume when it is back.
      </span>
      <button type="button" onClick={() => store.retryNow()} className="rounded-lg border border-edge bg-line px-3 py-1.5 text-xs font-semibold text-zinc-100">
        Retry now
      </button>
    </div>
  );
}
