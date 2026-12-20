// Small building blocks shared by the screen's sections, styled after the
// boards: panels, segmented toggles, figure tiles.

import type { ReactNode } from "react";

/** A rounded section panel. */
export function Panel(props: { label?: string; className?: string; children: ReactNode }) {
  return (
    <section aria-label={props.label} className={`rounded-2xl border border-line bg-panel p-4 ${props.className ?? ""}`}>
      {props.children}
    </section>
  );
}

/** A panel heading with a note on the right. */
export function PanelHeading(props: { title: ReactNode; note?: ReactNode }) {
  return (
    <div className="mb-2.5 flex flex-wrap items-baseline justify-between gap-2">
      <h2 className="m-0 text-[15px] font-semibold">{props.title}</h2>
      {props.note !== undefined && <span className="text-xs text-zinc-400">{props.note}</span>}
    </div>
  );
}

/** A row of toggle buttons, one pressed. */
export function Segmented<K extends string>(props: {
  label: string;
  options: readonly { key: K; label: string }[];
  value: K;
  onChange: (key: K) => void;
  small?: boolean;
}) {
  return (
    <div role="group" aria-label={props.label} className="flex self-start rounded-[10px] border border-line bg-inset p-[3px]">
      {props.options.map((option) => {
        const pressed = option.key === props.value;
        return (
          <button
            key={option.key}
            type="button"
            aria-pressed={pressed}
            onClick={() => props.onChange(option.key)}
            className={`rounded-lg border-0 font-semibold ${props.small ? "px-3 py-1.5" : "px-3 py-[7px]"} text-[13px] ${
              pressed ? "bg-zinc-50 text-zinc-950" : "bg-transparent text-zinc-400 hover:text-zinc-100"
            }`}
          >
            {option.label}
          </button>
        );
      })}
    </div>
  );
}

/** A labelled figure: name above, value below in mono. */
export function Tile(props: { label: string; value: ReactNode; tone?: "good" | "warn" | "plain"; title?: string }) {
  const colour = props.tone === "good" ? "text-green-300" : props.tone === "warn" ? "text-amber-400" : "text-zinc-100";
  return (
    <div className="min-w-28 rounded-[10px] border border-line bg-inset px-3 py-2" title={props.title}>
      <div className="text-xs text-zinc-400">{props.label}</div>
      <div className={`font-mono text-[13px] font-semibold ${colour}`}>{props.value}</div>
    </div>
  );
}

/** A small figure in a grid: label and value. */
export function Readout(props: { label: string; value: ReactNode; tone?: "warn" | "plain"; title?: string }) {
  return (
    <div className="rounded-[10px] border border-line bg-inset px-2.5 py-2" title={props.title}>
      <div className="text-xs text-zinc-400">{props.label}</div>
      <div className={`font-mono text-[15px] font-semibold ${props.tone === "warn" ? "text-amber-400" : "text-zinc-100"}`}>{props.value}</div>
    </div>
  );
}
