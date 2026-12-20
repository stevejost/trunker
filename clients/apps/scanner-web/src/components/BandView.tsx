// The band: the latest spectrum row above a waterfall over the time
// window, from the engine's spectrum rows (kind 7), with the capture
// centre, the inspected channel and its mirror marked.

import { useRef } from "react";

import { bandEdges, carrierOnAxis, fractionOf, niceTicks, tickDecimals } from "../signal/axis.ts";
import { fixed, mhz } from "../signal/format.ts";
import { mirrorOf } from "../signal/mirror.ts";
import type { Mirror } from "../signal/mirror.ts";
import type { SignalState, SignalStore } from "../signal/store.ts";
import { WATERFALL_STOPS, buildPalette, colourIndex, levelToDb } from "../signal/waterfall.ts";
import { windowPhrase } from "../signal/window.ts";
import { useCanvas } from "./canvas.ts";
import { Panel } from "./ui.tsx";

const PALETTE = buildPalette(WATERFALL_STOPS);

/**
 * dB shown above and below the noise floor on the spectrum: carriers
 * stand 25 to 35 dB above it in dBFS/Hz, so they fill the plot.
 */
const SPECTRUM_ABOVE_FLOOR_DB = 40;
const SPECTRUM_BELOW_FLOOR_DB = 8;
const SPECTRUM_GRID_DB = 10;
const SPECTRUM_LABEL_DB = 20;

/** A grid label's text height in CSS px: labels closer than this to an edge are left out. */
const LABEL_HEIGHT_PX = 12;

/** Most frequency labels under the waterfall. */
const MAX_TICKS = 11;

const COLOURS = { trace: "#67E8F9", grid: "#27272A", centre: "#71717A", mirror: "#FBBF24", selection: "#FAFAFA", label: "#A1A1AA" };

/** Markers both plots draw, as fractions across the band (null: not shown). */
type Markers = { centre: number | null; inspected: number | null; mirror: number | null };

function drawMarkers(context: CanvasRenderingContext2D, width: number, height: number, markers: Markers, withSelection: boolean): void {
  const line = (fraction: number | null, colour: string, dash: number[], lineWidth: number) => {
    if (fraction === null || fraction < 0 || fraction > 1) return;
    const x = Math.round(fraction * width) + 0.5;
    context.strokeStyle = colour;
    context.lineWidth = lineWidth;
    context.setLineDash(dash);
    context.beginPath();
    context.moveTo(x, 0);
    context.lineTo(x, height);
    context.stroke();
  };
  line(markers.centre, COLOURS.centre, [2, 3], 1);
  line(markers.mirror, COLOURS.mirror, [6, 4], 1.5);
  context.setLineDash([]);
  if (withSelection && markers.inspected !== null && markers.inspected >= 0 && markers.inspected <= 1) {
    const x = markers.inspected * width;
    context.strokeStyle = COLOURS.selection;
    context.lineWidth = 1.5;
    context.strokeRect(Math.round(x - 5) + 0.5, 0.5, 10, height - 1);
  }
}

export function BandView(props: { store: SignalStore; state: SignalState }) {
  const { store, state } = props;
  const { info, table, inspectHz, window } = state;
  const loPpm = table?.receiver.lo_ppm ?? null;
  const mirror: Mirror | null = info !== null && inspectHz !== null ? mirrorOf(inspectHz, info, table) : null;
  const centre = info === null ? null : fractionOf(info.center_hz, info.spectrum);
  const inspected = info === null || inspectHz === null ? null : fractionOf(carrierOnAxis(inspectHz, loPpm), info.spectrum);
  const mirrored = info === null || mirror === null || !mirror.inBand ? null : fractionOf(mirror.hz, info.spectrum);
  const markers: Markers = { centre, inspected, mirror: mirrored };

  const spectrumRef = useCanvas(
    store,
    (context, width, height) => {
      context.fillStyle = "#0F0F12";
      context.fillRect(0, 0, width, height);
      const history = store.waterfall;
      const row = history?.latest;
      if (history === null || row === null || row === undefined || history.floorLevel === null) return;
      const axis = history.axis;
      const floorDb = levelToDb(history.floorLevel, axis);
      const topDb = floorDb + SPECTRUM_ABOVE_FLOOR_DB;
      const span = SPECTRUM_ABOVE_FLOOR_DB + SPECTRUM_BELOW_FLOOR_DB;
      const y = (db: number) => (height * (topDb - db)) / span;
      context.font = "10px ui-monospace, monospace";
      context.fillStyle = COLOURS.label;
      for (let db = Math.ceil((topDb - span) / SPECTRUM_GRID_DB) * SPECTRUM_GRID_DB; db <= topDb; db += SPECTRUM_GRID_DB) {
        context.strokeStyle = COLOURS.grid;
        context.lineWidth = 1;
        context.beginPath();
        context.moveTo(0, Math.round(y(db)) + 0.5);
        context.lineTo(width, Math.round(y(db)) + 0.5);
        context.stroke();
        if (db % SPECTRUM_LABEL_DB === 0 && y(db) > LABEL_HEIGHT_PX && y(db) < height - LABEL_HEIGHT_PX / 2) context.fillText(`${fixed(db, 0)} dBFS/Hz`, 4, y(db) - 2);
      }
      context.strokeStyle = COLOURS.trace;
      context.lineWidth = 1.5;
      context.beginPath();
      row.forEach((level, column) => {
        const x = ((column + 0.5) / row.length) * width;
        const yy = y(levelToDb(level, axis));
        if (column === 0) context.moveTo(x, yy);
        else context.lineTo(x, yy);
      });
      context.stroke();
      drawMarkers(context, width, height, markers, false);
    },
    [centre, inspected, mirrored],
  );

  const image = useRef<{ data: ImageData; canvas: HTMLCanvasElement } | null>(null);
  const waterfallRef = useCanvas(
    store,
    (context, width, height) => {
      context.fillStyle = "#0A0A0C";
      context.fillRect(0, 0, width, height);
      const history = store.waterfall;
      if (history === null || history.floorLevel === null) return;
      const tier = history.tiers[window];
      if (image.current === null || image.current.data.width !== tier.columns || image.current.data.height !== tier.rows) {
        const canvas = document.createElement("canvas");
        canvas.width = tier.columns;
        canvas.height = tier.rows;
        image.current = { data: new ImageData(tier.columns, tier.rows), canvas };
      }
      const colours = new Uint32Array(256);
      for (let level = 0; level < 256; level += 1) colours[level] = PALETTE[colourIndex(level, history.floorLevel, history.axis.step_db)] ?? 0;
      const pixels = new Uint32Array(image.current.data.data.buffer);
      pixels.fill(PALETTE[0] ?? 0);
      for (let age = 0; age < tier.rows; age += 1) {
        const levels = tier.row(age, history.axis.step_db);
        if (levels === null) break;
        const offset = age * tier.columns;
        for (let column = 0; column < tier.columns; column += 1) pixels[offset + column] = colours[levels[column] ?? 0] ?? 0;
      }
      const offscreen = image.current.canvas.getContext("2d");
      if (offscreen === null) return;
      offscreen.putImageData(image.current.data, 0, 0);
      context.imageSmoothingEnabled = true;
      context.drawImage(image.current.canvas, 0, 0, width, height);
      drawMarkers(context, width, height, markers, true);
    },
    [centre, inspected, mirrored, window],
  );

  const edges = info === null ? null : bandEdges(info.spectrum);
  const ticks = edges === null ? [] : niceTicks(edges.lowHz, edges.highHz, MAX_TICKS);
  const decimals = ticks.length > 1 ? tickDecimals((ticks[1] ?? 0) - (ticks[0] ?? 0)) : 1;
  const note =
    edges === null
      ? "waiting for the feed"
      : `${mhz(edges.lowHz, 3)} – ${mhz(edges.highHz, 3)} MHz · channelizer FFT · ${windowPhrase(window)} · dashed amber: the inspected channel's mirror`;

  return (
    <Panel>
      <div className="mb-2.5 flex flex-wrap items-baseline justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">Band · spectrum and waterfall</h2>
        <span className="text-xs text-zinc-400">{note}</span>
      </div>
      <canvas ref={spectrumRef} className="block h-[100px] w-full rounded-t-[10px]" role="img" aria-label="Spectrum across the band, the latest 200 ms" />
      <canvas
        ref={waterfallRef}
        className="block h-[200px] w-full rounded-b-[10px]"
        role="img"
        aria-label={`Waterfall: the band over ${windowPhrase(window)}, newest at the top`}
      />
      <div className="relative mt-1.5 h-4 font-mono text-xs text-zinc-400" aria-hidden="true">
        {edges !== null &&
          info !== null &&
          ticks.map((tick) => (
            <span key={tick} className="absolute -translate-x-1/2" style={{ left: `${fractionOf(tick, info.spectrum) * 100}%` }}>
              {(tick / 1e6).toFixed(decimals)}
            </span>
          ))}
      </div>
      <div className="mt-2.5 flex flex-wrap gap-4 text-xs text-zinc-400">
        <span className="flex items-center gap-1.5">
          <span className="h-2 w-7 rounded-sm bg-[linear-gradient(90deg,#1E3A8A,#0891B2,#67E8F9,#FDE047)]" />
          weak → strong (from the noise floor)
        </span>
        <span className="flex items-center gap-1.5">
          <span className="w-4 border-t border-dashed border-zinc-500" />
          centre (DC, blocked)
        </span>
        <MirrorLegend inspectHz={inspectHz} mirror={mirror} />
      </div>
    </Panel>
  );
}

function MirrorLegend(props: { inspectHz: number | null; mirror: Mirror | null }) {
  const { inspectHz, mirror } = props;
  if (inspectHz === null || mirror === null) return <span>Inspect a channel to mark its mirror.</span>;
  const state = !mirror.inBand ? "outside the band" : mirror.busy ? "busy: leakage possible" : "idle";
  return (
    <span className="flex items-center gap-1.5" title="A zero-IF tuner's IQ imbalance images a carrier at 2 × centre − carrier">
      <span className="w-4 border-t-2 border-dashed border-amber-400" />
      mirror (IQ image) of {mhz(inspectHz)}: <span className="font-mono text-amber-200">{mhz(mirror.hz)}</span> · {state}
    </span>
  );
}
