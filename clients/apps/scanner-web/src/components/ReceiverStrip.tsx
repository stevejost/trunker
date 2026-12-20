// The receiver strip: the radio and its health over the window (signal
// feed §3.5), the time window selector and pause.

import type { SignalWindow } from "@trunker/protocol";

import { EM_DASH, bytes, count, seconds, signed } from "../signal/format.ts";
import type { SignalState } from "../signal/store.ts";
import { WINDOW_MS } from "../signal/waterfall.ts";
import { Segmented, Tile } from "./ui.tsx";

export const WINDOWS: readonly { key: SignalWindow; label: string }[] = [
  { key: "30s", label: "30 s" },
  { key: "5m", label: "5 min" },
  { key: "1h", label: "1 h" },
];

/** "the last 5 min", for notes under the panels. */
export function windowPhrase(window: SignalWindow): string {
  return { "30s": "the last 30 s", "5m": "the last 5 min", "1h": "the last hour" }[window];
}

function events(value: number | null): { value: string; tone: "good" | "warn" | "plain" } {
  if (value === null) return { value: EM_DASH, tone: "plain" };
  return { value: count(value), tone: value === 0 ? "good" : "warn" };
}

export function ReceiverStrip(props: {
  state: SignalState;
  onWindow: (window: SignalWindow) => void;
  onPause: (paused: boolean) => void;
}) {
  const { info, table, paused, window } = props.state;
  const receiver = table?.receiver ?? null;
  const overloads = events(receiver?.adc_overloads ?? null);
  const overflows = events(receiver?.sdr_overflows ?? null);
  const dropped = events(receiver?.dropped_iq_batches ?? null);
  const investigate = receiver?.investigate;
  return (
    <section aria-label="Receiver" className="flex flex-wrap items-center gap-3 rounded-2xl border border-line bg-panel px-4 py-3.5">
      <div className="flex flex-[1_1_700px] flex-wrap gap-2">
        <Tile label="Device" value={info?.device ?? EM_DASH} />
        <Tile label="Sample rate" value={info === null ? EM_DASH : `${(info.sample_rate_hz / 1e6).toFixed(3)} MS/s`} />
        <Tile label="Centre" value={info === null ? EM_DASH : `${(info.center_hz / 1e6).toFixed(4)} MHz`} />
        <Tile label="ADC overloads" value={overloads.value} tone={overloads.tone} title="Over the window; only SDRplay reports them" />
        <Tile label="SDR overflows" value={overflows.value} tone={overflows.tone} title="Overflow events over the window: samples lost before the decoder" />
        <Tile label="Dropped IQ batches" value={dropped.value} tone={dropped.tone} title="Batches dropped for voice threads that fell behind, over the window" />
        <Tile label="LO correction" value={signed(receiver?.lo_ppm, 3, "ppm")} title="Measured on the control channel" />
        <Tile
          label="Investigate buffer"
          value={investigate === undefined ? EM_DASH : investigate === null ? "off" : `${seconds(investigate.window_s)} · ${bytes(investigate.memory_bytes)}`}
        />
        <Tile label="Voice channels" value={count(receiver?.voice_channels)} title="Voice receivers running now" />
        <Tile
          label="Coverage"
          value={table === null ? EM_DASH : `${seconds(table.coverage_s)} of ${seconds(WINDOW_MS[table.window] / 1000)}`}
          title="Seconds of the window measured: the feed measures only while someone subscribes"
        />
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <Segmented label="Time window" options={WINDOWS} value={window} onChange={props.onWindow} />
        <button
          type="button"
          aria-pressed={paused}
          onClick={() => props.onPause(!paused)}
          className="flex items-center gap-2 rounded-[10px] border border-edge bg-line px-3.5 py-[9px] font-semibold text-zinc-50"
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <path d={paused ? "M7 4l13 8-13 8z" : "M8 4v16M16 4v16"} />
          </svg>
          {paused ? "Resume" : "Pause"}
        </button>
      </div>
    </section>
  );
}
