// Small pieces of the scanner screen, styled after the desktop v2 board:
// the service badges, the standard radio colours, icons and buttons.

import { useEffect, useId, useRef, useState } from "react";
import type { ReactNode } from "react";

import type { Section } from "../../scanner/layout.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { SERVICE_LABEL } from "../../scanner/view.ts";
import type { Service, StatusTone } from "../../scanner/view.ts";

/** The board's service badge colours. */
const SERVICE_STYLE: Readonly<Record<Service, string>> = {
  law: "bg-[#172554] text-[#93C5FD]",
  fire: "bg-[#431407] text-[#FDBA74]",
  ems: "bg-[#042F2E] text-[#5EEAD4]",
  other: "bg-line text-zinc-300",
  unknown: "bg-line text-zinc-300",
};

/** LAW, FIRE, EMS, OTHER or UNKNOWN on its colour. */
export function ServiceBadge(props: { service: Service; size?: "large" | "small" }) {
  const size = props.size === "large" ? "px-2 py-[3px] text-[11px] rounded-md" : "px-1.5 py-0.5 text-[10px] rounded-[5px]";
  return <span className={`font-bold tracking-[0.08em] ${size} ${SERVICE_STYLE[props.service]}`}>{SERVICE_LABEL[props.service]}</span>;
}

/** The standard radio colours of call states: emergency red, encrypted violet, priority yellow, playing green. */
export const STATE_COLOUR = {
  emergency: "#DC2626",
  encrypted: "#A78BFA",
  priority: "#FDE047",
  playing: "#4ADE80",
} as const;

/** The colour of each active call status line. */
export const STATUS_COLOUR: Readonly<Record<StatusTone, string>> = {
  playing: STATE_COLOUR.playing,
  encrypted: STATE_COLOUR.encrypted,
  waiting: "#D4D4D8",
  dim: "#A1A1AA",
};

/** The red EMERGENCY label. */
export function EmergencyBadge(props: { size?: "large" | "small" }) {
  const size = props.size === "large" ? "px-2 py-[3px] text-[11px] rounded-md" : "px-1.5 py-0.5 text-[10px] rounded-[5px]";
  return <span className={`bg-[#DC2626] font-bold tracking-[0.06em] text-white ${size}`}>EMERGENCY</span>;
}

/** "★ P1" in priority yellow. */
export function PriorityMark(props: { level: number; boxed?: boolean }) {
  if (props.level === 0) return null;
  const box = props.boxed ? "rounded-md bg-line px-2 py-[3px]" : "";
  return <span className={`font-mono text-[11px] font-semibold text-[#FDE047] ${box}`}>★ P{props.level}</span>;
}

/** The board's five-pointed star; filled when `filled`. */
export function Star(props: { filled: boolean; size?: number }) {
  const size = props.size ?? 16;
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill={props.filled ? "#FDE047" : "none"} stroke="#FDE047" strokeWidth="1.8" strokeLinejoin="round" aria-hidden="true">
      <polygon points="12 3 14.8 8.8 21 9.6 16.5 14 17.6 20.2 12 17.3 6.4 20.2 7.5 14 3 9.6 9.2 8.8 12 3" />
    </svg>
  );
}

/** A padlock: hold. */
export function Lock(props: { size?: number }) {
  const size = props.size ?? 18;
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" aria-hidden="true">
      <rect x="5" y="11" width="14" height="10" rx="2" />
      <path d="M8 11V7a4 4 0 0 1 8 0v4" />
    </svg>
  );
}

/** A circle struck through: avoid, never. */
export function NoEntry(props: { size?: number; colour?: string }) {
  const size = props.size ?? 16;
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke={props.colour ?? "currentColor"} strokeWidth="2" aria-hidden="true">
      <circle cx="12" cy="12" r="9" />
      <line x1="5.6" y1="5.6" x2="18.4" y2="18.4" />
    </svg>
  );
}

/** A small round button with a cross, labelled for screen readers. */
export function RemoveButton(props: { label: string; onClick: () => void }) {
  return (
    <button type="button" onClick={props.onClick} aria-label={props.label} className="grid h-7 w-7 flex-none place-items-center rounded-lg border-0 bg-transparent text-zinc-400 hover:text-zinc-50">
      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" aria-hidden="true">
        <line x1="18" y1="6" x2="6" y2="18" />
        <line x1="6" y1="6" x2="18" y2="18" />
      </svg>
    </button>
  );
}

/** A chevron: down when open, right when collapsed; `left` for the left column. */
export function Chevron(props: { to: "down" | "right" | "left" }) {
  const points = { down: "6 9 12 15 18 9", right: "9 6 15 12 9 18", left: "15 6 9 12 15 18" }[props.to];
  return (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" strokeLinejoin="round" className="flex-none" aria-hidden="true">
      <polyline points={points} />
    </svg>
  );
}

/** A "?" button that shows an explanation over the panel, until Escape, a click elsewhere or focus moving on. */
export function Help(props: { about: string; children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const wrap = useRef<HTMLSpanElement>(null);
  const id = useId();
  useEffect(() => {
    if (!open) return;
    const outside = (event: MouseEvent) => {
      if (!wrap.current?.contains(event.target as Node)) setOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    document.addEventListener("click", outside);
    document.addEventListener("keydown", escape);
    return () => {
      document.removeEventListener("click", outside);
      document.removeEventListener("keydown", escape);
    };
  }, [open]);
  return (
    <span ref={wrap} onBlur={(event) => event.relatedTarget !== null && !wrap.current?.contains(event.relatedTarget) && setOpen(false)}>
      <button
        type="button"
        aria-label={`About ${props.about}`}
        aria-expanded={open}
        aria-controls={id}
        onClick={() => setOpen(!open)}
        className="grid h-5 w-5 place-items-center rounded-full border border-edge bg-transparent text-[11px] font-semibold text-zinc-400 hover:border-zinc-500 hover:text-zinc-50"
      >
        ?
      </button>
      {open && (
        <div id={id} className="absolute top-full right-0 left-0 z-10 mt-1.5 rounded-xl border border-edge bg-line p-3 text-xs font-normal text-zinc-200 shadow-[0_16px_40px_rgba(0,0,0,0.5)]">
          {props.children}
        </div>
      )}
    </span>
  );
}

/** A panel whose heading opens and collapses it. The choice is remembered; `summary` stands in for the content while collapsed. */
export function CollapsiblePanel(props: {
  store: ScannerStore;
  section: Section;
  title: string;
  /** Beside the heading while collapsed. */
  summary: string;
  /** Beside the heading while open. */
  note?: string;
  help?: ReactNode;
  id?: string;
  className?: string;
  children: ReactNode;
}) {
  const { store, section, title } = props;
  const open = store.layout.isOpen(section);
  const beside = open ? props.note : props.summary;
  return (
    <section aria-label={title} id={props.id} tabIndex={props.id === undefined ? undefined : -1} className={`rounded-2xl border border-line bg-panel px-4 py-3.5 ${props.className ?? ""}`}>
      <div className="relative flex items-center gap-2">
        <h2 className="m-0 flex-none text-[15px] font-semibold">
          <button type="button" aria-expanded={open} onClick={() => store.setOpen(section, !open)} className="-ml-1 flex items-center gap-1.5 rounded-md border-0 bg-transparent px-1 py-0.5 hover:text-white">
            <Chevron to={open ? "down" : "right"} />
            {title}
          </button>
        </h2>
        {props.help !== undefined && open && <Help about={title}>{props.help}</Help>}
        {beside !== undefined && <span className="min-w-0 flex-1 truncate text-right text-xs text-zinc-400">{beside}</span>}
      </div>
      {open && props.children}
    </section>
  );
}

/** A secondary button of the board: dark, bordered. */
export const SECONDARY =
  "flex items-center gap-2 rounded-[10px] border border-edge bg-panel px-3.5 py-[9px] font-semibold text-zinc-100 hover:border-zinc-500 disabled:opacity-45 disabled:hover:border-edge";

/** A small button in a row: Listen, Play. */
export const SMALL =
  "flex items-center gap-1.5 rounded-lg border border-edge bg-line px-2.5 py-[5px] text-xs font-semibold text-zinc-100 hover:border-zinc-500 disabled:opacity-45 disabled:hover:border-edge";
