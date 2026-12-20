// The shared header: logo, the system pill (the engine's system name,
// the control channel and its NAC), the main navigation. Only the
// Signal screen exists so far; the scanner's screens (#253, #255) show as
// "coming soon".

import { controlRow, controlSummary } from "../signal/table.ts";
import type { SignalState } from "../signal/store.ts";

const NAVIGATION = ["Scanner", "Library", "History"] as const;

function statusWord(state: SignalState): { word: string; dot: string; pulse: boolean } {
  if (state.connection.state !== "open") {
    return { word: state.connection.state === "waiting" ? "Reconnecting" : "Connecting", dot: "bg-zinc-400", pulse: false };
  }
  if (state.paused) return { word: "Paused", dot: "bg-zinc-400", pulse: false };
  if (state.feed !== "live") return { word: "Connected", dot: "bg-zinc-400", pulse: false };
  return { word: "Live", dot: "bg-green-400", pulse: true };
}

export function Header(props: { state: SignalState }) {
  const { state } = props;
  const status = statusWord(state);
  const control = controlRow(state.table);
  return (
    <header className="flex flex-wrap items-center gap-5 border-b border-line bg-header px-6 py-3">
      <div className="flex items-center gap-2.5">
        <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="#F4F4F5" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
          <circle cx="12" cy="12" r="2" />
          <path d="M8.5 8.5a5 5 0 0 0 0 7" />
          <path d="M15.5 8.5a5 5 0 0 1 0 7" />
          <path d="M5.6 5.6a9 9 0 0 0 0 12.8" />
          <path d="M18.4 5.6a9 9 0 0 1 0 12.8" />
        </svg>
        <span className="text-lg font-bold tracking-tight">trunker</span>
      </div>
      <div className="flex items-center gap-2 rounded-full border border-line bg-panel px-3 py-[5px]">
        <span className={`h-2 w-2 rounded-full ${status.dot} ${status.pulse ? "live-dot" : ""}`} aria-hidden="true" />
        {/* The engine's --system name, from info; servers before #280 send none. */}
        <span className="font-semibold">{state.info?.system ? state.info.system.toUpperCase() : "trunker"}</span>
        {/* Only the state is announced, not the figures that change every table. */}
        <span className="text-zinc-400" role="status" aria-live="polite">
          {status.word}
        </span>
        {control !== null && <span className="font-mono text-xs text-zinc-400">· {controlSummary(control)}</span>}
      </div>
      <nav aria-label="Main" className="flex gap-0.5">
        {NAVIGATION.map((name) => (
          <span key={name} aria-disabled="true" title="Coming soon" className="cursor-not-allowed rounded-lg px-3.5 py-2 font-medium text-zinc-600">
            {name}
            <span className="sr-only"> (coming soon)</span>
          </span>
        ))}
        <a href="./" aria-current="page" className="rounded-lg bg-line px-3.5 py-2 font-semibold text-zinc-50 no-underline">
          Signal
        </a>
      </nav>
      <div className="flex-1" />
      <span className="rounded-md border border-edge px-2.5 py-1 text-xs font-semibold tracking-wider text-zinc-300">ADMIN ONLY</span>
    </header>
  );
}
