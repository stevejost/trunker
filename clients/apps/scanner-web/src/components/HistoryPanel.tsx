// What the server sent and how many had their sound on over the last hour
// or day: two graphs over one time axis, read together by pointing at
// them or with the arrow keys, and the same by the hour in a table.

import { useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent, PointerEvent, ReactNode } from "react";

import { bytes } from "../signal/format.ts";
import type { StatusFeed } from "../status/feed.ts";
import { bitRate } from "../status/format.ts";
import { axisTop, clock, hoursOf, nearest, pointRate, pointsOf, RANGES, timeTicks } from "../status/history.ts";
import type { Point, Range } from "../status/history.ts";
import { Panel, PanelHeading, Segmented, Table } from "./ui.tsx";

const SERIES = "#338CED";
const GRID = "#27272A";
const AXIS_TEXT = "#A1A1AA";
const POINTER = "#71717A";
const SURFACE = "#18181B";

/** A graph's plot height, and the room for its axis labels, in px. */
const PLOT_HEIGHT = 110;
const LEFT = 64;
const RIGHT = 10;
const TOP = 8;
const TIME_AXIS_HEIGHT = 22;
/** Room below a plot without times, for its lowest label. */
const BOTTOM = 8;

/** Room one time label needs, in px. */
const TIME_LABEL_WIDTH = 80;

/** The lowest top of each axis: 100 kbps, and two people. */
const LEAST_RATE = 100_000;
const LEAST_COUNT = 2;

/** The readout's width, in px, to keep it inside the panel. */
const READOUT_WIDTH = 190;

/** The width of an element, in CSS px; 0 before it is laid out. */
function useWidth() {
  const ref = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const element = ref.current;
    if (element === null) return undefined;
    const measure = () => setWidth(element.clientWidth);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  return { ref, width };
}

type Graph = {
  title: string;
  value: (point: Point) => number;
  label: (value: number) => string;
  least: number;
  /** Counts hold until the next one; a rate runs from point to point. */
  steps: boolean;
};

const GRAPHS: readonly Graph[] = [
  { title: "Data rate to everyone", value: pointRate, label: bitRate, least: LEAST_RATE, steps: false },
  { title: "Sound on", value: (point) => point.audio, label: String, least: LEAST_COUNT, steps: true },
];

function GraphPlot(props: { graph: Graph; points: readonly Point[]; width: number; x: (at: number) => number; ticks: readonly number[]; at: Point | null; times: boolean }) {
  const { graph, points, width, x, ticks, at, times } = props;
  const top = axisTop(Math.max(0, ...points.map(graph.value)), graph.least);
  const y = (value: number) => TOP + PLOT_HEIGHT * (1 - value / top);
  const bottom = TOP + PLOT_HEIGHT;
  const [first] = points;
  // From where the first point's time began, so that one alone shows too.
  const start = first === undefined ? LEFT : Math.max(LEFT, x(first.at - first.ms));
  const line = points
    .map((point, index) => {
      const [px, py] = [x(point.at).toFixed(1), y(graph.value(point)).toFixed(1)];
      if (index === 0) return `M${start.toFixed(1)},${py}H${px}`;
      return graph.steps ? `H${px}V${py}` : `L${px},${py}`;
    })
    .join("");
  return (
    <figure className="m-0">
      <figcaption className="text-xs text-zinc-300">{graph.title}</figcaption>
      <svg width={width} height={bottom + (times ? TIME_AXIS_HEIGHT : BOTTOM)} className="block" aria-hidden="true" fontSize={11}>
        {[0, top / 2, top].map((value) => (
          <g key={value}>
            <line x1={LEFT} x2={width - RIGHT} y1={Math.round(y(value)) + 0.5} y2={Math.round(y(value)) + 0.5} stroke={GRID} />
            <text x={LEFT - 8} y={y(value) + 4} textAnchor="end" fill={AXIS_TEXT}>
              {graph.label(value)}
            </text>
          </g>
        ))}
        {times &&
          ticks.map((tick) => (
            <text key={tick} x={x(tick)} y={bottom + 17} textAnchor="middle" fill={AXIS_TEXT}>
              {clock(tick)}
            </text>
          ))}
        {first !== undefined && (
          <>
            <path d={`${line}V${bottom}H${start.toFixed(1)}Z`} fill={SERIES} fillOpacity={0.1} />
            <path d={line} fill="none" stroke={SERIES} strokeWidth={2} strokeLinejoin="round" strokeLinecap="round" />
          </>
        )}
        {at !== null && (
          <>
            <line x1={x(at.at)} x2={x(at.at)} y1={TOP} y2={bottom} stroke={POINTER} />
            <circle cx={x(at.at)} cy={y(graph.value(at))} r={4} fill={SERIES} stroke={SURFACE} strokeWidth={2} />
          </>
        )}
      </svg>
    </figure>
  );
}

/** "14:00 – 14:05": the time a point covers. */
const span = (point: Point) => `${clock(point.at - point.ms)} – ${clock(point.at)}`;

function Graphs(props: { points: readonly Point[]; range: Range; now: number }) {
  const { points, range, now } = props;
  const { ref, width } = useWidth();
  /** The time pointed at: new points move under it. */
  const [pointed, setPointed] = useState<number | null>(null);
  const from = now - RANGES[range].ms;
  const plot = Math.max(1, width - LEFT - RIGHT);
  const x = (at: number) => LEFT + (plot * (at - from)) / (now - from);
  const index = pointed === null ? null : nearest(points, pointed);
  const at = index === null ? null : (points[index] ?? null);
  const point = (event: PointerEvent<HTMLDivElement>) => {
    const left = event.currentTarget.getBoundingClientRect().left;
    setPointed(from + ((event.clientX - left - LEFT) / plot) * (now - from));
  };
  const step = (event: KeyboardEvent) => {
    const by = event.key === "ArrowLeft" ? -1 : event.key === "ArrowRight" ? 1 : 0;
    if (by === 0) return;
    event.preventDefault();
    const next = (index ?? points.length - 1) + (index === null ? 0 : by);
    setPointed(points[Math.min(points.length - 1, Math.max(0, next))]?.at ?? null);
  };
  const ticks = timeTicks(from, now, Math.max(1, Math.floor(plot / TIME_LABEL_WIDTH)));
  const read = at === null ? "" : `${span(at)}: ${bitRate(pointRate(at))}, ${at.audio} with sound on, ${at.connections} connected`;
  return (
    <div
      ref={ref}
      role="img"
      aria-label={`Graphs of the data rate and of how many had their sound on, ${RANGES[range].label.toLowerCase()}. ${read}`}
      tabIndex={0}
      className="relative flex flex-col gap-3 rounded-lg"
      onPointerMove={point}
      onPointerDown={point}
      onPointerLeave={() => setPointed(null)}
      onBlur={() => setPointed(null)}
      onKeyDown={step}
    >
      {width > 0 &&
        GRAPHS.map((graph, place) => (
          <GraphPlot key={graph.title} graph={graph} points={points} width={width} x={x} ticks={ticks} at={at} times={place === GRAPHS.length - 1} />
        ))}
      {at !== null && (
        <div
          className="pointer-events-none absolute top-6 rounded-[10px] border border-edge bg-inset px-3 py-2 text-xs text-zinc-400"
          style={{ width: READOUT_WIDTH, left: x(at.at) + 12 + READOUT_WIDTH > width ? Math.max(0, x(at.at) - 12 - READOUT_WIDTH) : x(at.at) + 12 }}
        >
          <div>{span(at)}</div>
          <Value of={bitRate(pointRate(at))}>to everyone</Value>
          <Value of={at.audio}>with sound on</Value>
          <Value of={at.connections}>connected</Value>
        </div>
      )}
    </div>
  );
}

function Value(props: { of: ReactNode; children: ReactNode }) {
  return (
    <div>
      <span className="text-[13px] font-semibold text-zinc-100">{props.of}</span> {props.children}
    </div>
  );
}

export function HistoryPanel(props: { feed: StatusFeed; now: number }) {
  const [range, setRange] = useState<Range>("hour");
  const { samples } = props.feed;
  if (samples === null) return null; // not answered yet, or an older server
  const options = Object.entries(RANGES).map(([key, { label }]) => ({ key: key as Range, label }));
  return (
    <Panel label="Over time">
      <PanelHeading title="Over time" note="One reading a minute, kept for a day. A restart clears it." />
      {samples.length === 0 ? (
        <p className="m-0 text-sm text-zinc-400">The server has just started. The first reading comes within a minute.</p>
      ) : (
        <div className="flex flex-col gap-3">
          <Segmented label="Time shown" options={options} value={range} onChange={setRange} small />
          <Graphs points={pointsOf(samples, range, props.now)} range={range} now={props.now} />
          <details>
            <summary className="cursor-pointer text-xs text-zinc-400">By the hour</summary>
            <div className="mt-2">
              <Table
                heads={["Time", "Data sent", "Average data rate", "Most with sound on", "Most connected"]}
                rows={hoursOf(samples).map((hour) => ({
                  key: hour.at,
                  cells: [span(hour), bytes(hour.bytes), bitRate(pointRate(hour)), hour.audio, hour.connections],
                }))}
              />
            </div>
          </details>
        </div>
      )}
    </Panel>
  );
}
