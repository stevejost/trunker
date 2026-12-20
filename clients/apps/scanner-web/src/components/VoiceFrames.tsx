// The inspected voice channel's last 144 frames, one cell per IMBE frame,
// and its class shares over the window (signal feed §3.4).

import { EM_DASH, mhz } from "../signal/format.ts";
import { UNKNOWN_CELL_COLOUR, classShares, frameClass, stripCounts, stripSummary } from "../signal/frames.ts";
import type { SignalState } from "../signal/store.ts";
import { windowPhrase } from "../signal/window.ts";

export function VoiceFrames(props: { state: SignalState }) {
  const { frames, inspect, inspectHz, window } = props.state;
  const shares = frames === null ? null : classShares(frames.counts);
  const summary = frames === null ? "No voice frames yet" : stripSummary(frames.cells);
  const onControl = inspect?.profile === "control";
  return (
    <section aria-label="Voice frames" className="flex min-w-0 flex-[999_1_640px] flex-col gap-3 rounded-2xl border border-line bg-panel p-4">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">
          Voice frames · <span className="font-mono">{inspectHz === null ? EM_DASH : mhz(inspectHz)}</span>
        </h2>
        <span className="text-xs text-zinc-400">last 144 frames, oldest first · one cell per IMBE frame (20 ms)</span>
      </div>
      {onControl && <p className="m-0 text-zinc-400">The control channel carries no voice frames.</p>}
      {!onControl && frames === null && <p className="m-0 text-zinc-400">Inspect a voice channel; its frames show once a second while it carries calls.</p>}
      {frames !== null && (
        <>
          <div role="img" aria-label={summary} className="grid grid-cols-[repeat(36,minmax(0,1fr))] gap-[3px]">
            {frames.cells.map((cell, index) => (
              <span key={index} className="h-4 rounded-[3px]" style={{ background: frameClass(cell)?.colour ?? UNKNOWN_CELL_COLOUR }} />
            ))}
          </div>
          <div className="flex flex-wrap gap-x-[18px] gap-y-2">
            {stripCounts(frames.cells).map((tally) => (
              <span key={tally.cell} className="flex items-center gap-1.5 text-xs">
                <span className="h-3 w-3 rounded-[3px]" style={{ background: tally.colour }} />
                <span className="text-zinc-300">{tally.label}</span>
                <span className="font-mono text-zinc-400">{tally.count}</span>
              </span>
            ))}
          </div>
          <div>
            <div className="mb-1.5 text-xs text-zinc-400">
              Frame classes over {windowPhrase(window)} (encrypted frames are also counted in their class)
            </div>
            <div className="flex h-3.5 overflow-hidden rounded bg-inset" role="img" aria-label={shareSummary(shares)}>
              {(shares ?? [])
                .filter((share) => share.cell !== "encrypted" && share.share > 0)
                .map((share) => (
                  <span key={share.cell} style={{ width: `${share.share * 100}%`, background: share.colour }} title={`${share.label} ${(share.share * 100).toFixed(2)}%`} />
                ))}
            </div>
          </div>
        </>
      )}
    </section>
  );
}

function shareSummary(shares: ReturnType<typeof classShares> | null): string {
  if (shares === null) return "No frame counts yet";
  const parts = shares.filter((share) => share.count > 0).map((share) => `${(share.share * 100).toFixed(1)}% ${share.label.toLowerCase()}`);
  return parts.length === 0 ? "No frames in the window" : `Frame classes: ${parts.join(", ")}`;
}
