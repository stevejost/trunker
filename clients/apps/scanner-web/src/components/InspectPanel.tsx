// The inspected channel: constellation, eye and loop trends from the
// engine's inspect events (4 a second), and its loop readouts.

import { useState } from "react";

import type { SignalInspect } from "@trunker/protocol";

import { EM_DASH, count, fixed, mhz, signed } from "../signal/format.ts";
import { LOOP_SERIES, sparklineSpan } from "../signal/history.ts";
import { READOUTS, readoutText } from "../signal/readouts.ts";
import type { SignalState, SignalStore } from "../signal/store.ts";
import { roleView } from "../signal/table.ts";
import { WINDOW_MS, windowPhrase } from "../signal/window.ts";
import { useCanvas } from "./canvas.ts";
import { drawConstellation, drawEye, drawSparkline } from "./plots.ts";
import { Readout, Segmented } from "./ui.tsx";

type Plot = "constellation" | "eye" | "loops";

const PLOTS: readonly { key: Plot; label: string }[] = [
  { key: "constellation", label: "Constellation" },
  { key: "eye", label: "Eye" },
  { key: "loops", label: "Loops over time" },
];

const TRACE = "#67E8F9";

function Constellation(props: { store: SignalStore; inspect: SignalInspect }) {
  const { store, inspect } = props;
  const ref = useCanvas(store, (context, width, height) => drawConstellation(context, width, height, store.trails.points.items, inspect.modulation, TRACE), [inspect.modulation]);
  const cqpsk = inspect.modulation === "cqpsk";
  return (
    <>
      <canvas ref={ref} className="mx-auto block aspect-square w-full max-w-[300px] rounded-[10px]" role="img" aria-label="Symbol constellation of the inspected channel" />
      <p className="m-0 text-center text-xs text-zinc-400">
        {cqpsk
          ? "π/4-DQPSK after the differential decoder: four points at ±45° and ±135°, on a ring of the running mean amplitude. Spread along the ring is phase error, across it amplitude (fading, noise)."
          : "C4FM soft levels: a histogram of the decisions; the dashed lines are ±1 and ±3."}
      </p>
    </>
  );
}

function Eye(props: { store: SignalStore }) {
  const { store } = props;
  const ref = useCanvas(store, (context, width, height) => drawEye(context, width, height, store.trails.traces.items, TRACE), []);
  return (
    <>
      <canvas ref={ref} className="mx-auto block h-[200px] w-full max-w-[340px] rounded-[10px]" role="img" aria-label="Eye diagram of the inspected channel" />
      <p className="m-0 text-center text-xs text-zinc-400">Soft levels ±1, ±3 over two symbols; the dashed line is the decision instant.</p>
    </>
  );
}

function Sparkline(props: { store: SignalStore; series: (typeof LOOP_SERIES)["cqpsk"][number]; state: SignalState }) {
  const { store, series, state } = props;
  const windowMs = WINDOW_MS[state.window];
  const ref = useCanvas(
    store,
    (context, width, height) => {
      const ring = store.loops.series.get(series.key);
      const span = sparklineSpan(store.getSnapshot().inspect?.stream_ms ?? 0, windowMs, ring?.oldestMs ?? null);
      drawSparkline(context, width, height, ring, span.fromMs, span.toMs, series.colour);
    },
    [series.key, windowMs],
  );
  const spec = READOUTS[state.inspect?.modulation ?? "cqpsk"].find((candidate) => candidate.key === series.key);
  const latest = spec === undefined ? EM_DASH : readoutText(spec, state.inspect?.readouts ?? null);
  return (
    <div>
      <div className="flex justify-between text-xs">
        <span className="text-zinc-400">{series.label}</span>
        <span className="font-mono">{latest}</span>
      </div>
      <canvas ref={ref} className="block h-10 w-full rounded-md" role="img" aria-label={`${series.label} over ${windowPhrase(state.window)}`} />
    </div>
  );
}

function Loops(props: { store: SignalStore; state: SignalState; inspect: SignalInspect }) {
  return (
    <div className="flex flex-col gap-2.5">
      {LOOP_SERIES[props.inspect.modulation].map((series) => (
        <Sparkline key={series.key} store={props.store} series={series} state={props.state} />
      ))}
      <p className="m-0 text-xs text-zinc-400">Since this channel was inspected, at most {windowPhrase(props.state.window)}; each scaled to its own range.</p>
    </div>
  );
}

function description(state: SignalState): string {
  const row = state.table?.rows.find((candidate) => candidate.frequency_hz === state.inspectHz) ?? null;
  if (row === null) return "Not in the channel table";
  return [roleView(row).text, fixed(row.power_dbfs, 1, "dBFS"), `SNR ${fixed(row.snr_db, 1, "dB")}`, `MER ${fixed(row.mer_db, 1, "dB")}`].join(" · ");
}

export function InspectPanel(props: { store: SignalStore; state: SignalState }) {
  const { store, state } = props;
  const [plot, setPlot] = useState<Plot>("constellation");
  const { inspect, inspectHz } = state;
  const row = state.table?.rows.find((candidate) => candidate.frequency_hz === inspectHz) ?? null;
  return (
    <section aria-label="Inspected channel" className="flex min-w-0 flex-[1_1_420px] flex-col gap-3 rounded-2xl border border-line bg-panel p-4">
      <div>
        <div className="flex flex-wrap items-baseline gap-2.5">
          <h2 className="m-0 text-[15px] font-semibold">Inspecting</h2>
          <span className="font-mono text-lg font-semibold">{inspectHz === null ? EM_DASH : mhz(inspectHz)}</span>
        </div>
        <div className="text-[13px] text-zinc-400">{inspectHz === null ? "Pick a channel's Inspect button." : description(state)}</div>
      </div>
      {state.inspectNotice !== null && (
        <div role="status" className="rounded-lg border border-amber-700 bg-amber-950 px-2.5 py-2 text-xs text-amber-100">
          {state.inspectNotice.text}
        </div>
      )}
      {inspectHz !== null && inspect === null && state.inspectNotice === null && <p className="m-0 text-zinc-400">Waiting for the receiver's readouts…</p>}
      {inspect !== null && (
        <>
          <Segmented label="Plot" options={PLOTS} value={plot} onChange={setPlot} />
          {inspect.state === "no_receiver" && <p className="m-0 text-xs text-zinc-400">No receiver runs on this channel now; plots resume with its next call.</p>}
          {plot === "constellation" && <Constellation store={store} inspect={inspect} />}
          {plot === "eye" && <Eye store={store} />}
          {plot === "loops" && <Loops store={store} state={state} inspect={inspect} />}
          <div className="grid grid-cols-2 gap-2">
            <Readout
              label="Sync"
              value={inspect.sync === undefined ? EM_DASH : `${inspect.sync.state} · ${inspect.sync.losses} ${inspect.sync.losses === 1 ? "loss" : "losses"}`}
              tone={inspect.sync !== undefined && (inspect.sync.state !== "locked" || inspect.sync.losses > 0) ? "warn" : "plain"}
              title="Locked while the receiver decided a data symbol in the last 100 ms; losses since it (or the inspection) started"
            />
            <Readout label="Loop profile" value={inspect.profile} />
            <Readout label="Demodulator" value={inspect.modulation.toUpperCase()} />
            <Readout label="Receiver" value={inspect.state === "receiving" ? "receiving" : "no receiver"} />
            {READOUTS[inspect.modulation].map((spec) => (
              <Readout key={spec.key} label={spec.label} value={readoutText(spec, inspect.readouts)} title={spec.title} />
            ))}
            <Readout label="Bits corrected" value={fixed(row?.corrected_bits_per_min, 0, "/ min")} title={`FEC bit errors corrected per minute of voice, over ${windowPhrase(state.window)}`} />
            <Readout label="Offset (table)" value={signed(row?.offset_hz, 1, "Hz")} title="The transmitter's offset from nominal over the window, less the LO correction" />
            {row?.role === "control" && <Readout label="CRC failures" value={count(row.crc_failures)} title={`TSBK CRC failures over ${windowPhrase(state.window)}`} />}
          </div>
        </>
      )}
      <div className="flex flex-wrap gap-2">
        <button type="button" disabled className="flex-[1_1_160px] rounded-[10px] border border-edge bg-line px-3 py-2.5 font-semibold text-zinc-500">
          Save last 2 min (Investigate)
        </button>
        <button type="button" disabled className="flex-[1_1_160px] rounded-[10px] border border-edge bg-inset px-3 py-2.5 font-semibold text-zinc-500">
          Record 30 s IF clip
        </button>
      </div>
      <p className="m-0 text-xs text-zinc-400">Investigate and IF clips from this page: coming soon (#251).</p>
    </section>
  );
}
