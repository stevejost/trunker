// Small pieces of the scanner screen, styled after the desktop v2 board:
// the service badges, the standard radio colours, icons and buttons.

import type { ReactNode } from "react";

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

/** A panel of the side columns. */
export function SidePanel(props: { label?: string; children: ReactNode; id?: string }) {
  return (
    <section aria-label={props.label} id={props.id} className="rounded-2xl border border-line bg-panel p-4">
      {props.children}
    </section>
  );
}

/** A side panel's heading, with something on the right. */
export function SideHeading(props: { title: string; children?: ReactNode; level?: 2 | 3 }) {
  const Tag = props.level === 3 ? "h3" : "h2";
  return (
    <div className="mb-1.5 flex items-baseline justify-between gap-2">
      <Tag className={`m-0 font-semibold ${props.level === 3 ? "text-[13px]" : "text-[15px]"}`}>{props.title}</Tag>
      {props.children}
    </div>
  );
}

/** A secondary button of the board: dark, bordered. */
export const SECONDARY =
  "flex items-center gap-2 rounded-[10px] border border-edge bg-panel px-3.5 py-[9px] font-semibold text-zinc-100 hover:border-zinc-500 disabled:opacity-45 disabled:hover:border-edge";

/** A small button in a row: Listen, Play. */
export const SMALL =
  "flex items-center gap-1.5 rounded-lg border border-edge bg-line px-2.5 py-[5px] text-xs font-semibold text-zinc-100 hover:border-zinc-500 disabled:opacity-45 disabled:hover:border-edge";
