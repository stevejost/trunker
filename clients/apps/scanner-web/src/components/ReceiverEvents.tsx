// The receiver log, newest first: receiver events only (no unit IDs,
// nothing from a user's library).

import { logChannel, logText, logTime, logTone } from "../signal/log.ts";
import type { LogTone } from "../signal/log.ts";
import type { SignalState } from "../signal/store.ts";

const TONES: Record<LogTone, string> = {
  warning: "text-amber-400",
  encrypted: "text-[#C4B5FD]",
  normal: "text-zinc-300",
  quiet: "text-zinc-400",
};

export function ReceiverEvents(props: { state: SignalState }) {
  const { log } = props.state;
  return (
    <section aria-label="Receiver events" className="flex min-w-0 flex-[1_1_420px] flex-col gap-2 rounded-2xl border border-line bg-panel p-4">
      <div className="flex items-baseline justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">Receiver events</h2>
        <span className="text-xs text-zinc-400">newest first · wall-clock time</span>
      </div>
      {log.length === 0 && <p className="m-0 text-zinc-400">No receiver events yet.</p>}
      <ol className="m-0 flex max-h-80 list-none flex-col overflow-y-auto p-0">
        {log.map((entry) => (
          <li
            key={`${entry.timestamp_ms}|${entry.stream_ms}|${entry.kind}|${entry.frequency_hz ?? ""}|${entry.count ?? ""}`}
            className="grid grid-cols-[64px_78px_minmax(0,1fr)] gap-2 border-t border-row py-[7px] text-xs"
          >
            <span className="font-mono text-zinc-400">{logTime(entry)}</span>
            <span className="font-mono text-zinc-300">{logChannel(entry)}</span>
            <span className={TONES[logTone(entry)]}>{logText(entry)}</span>
          </li>
        ))}
      </ol>
    </section>
  );
}
