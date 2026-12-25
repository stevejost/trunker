// Pieces the Library's two editors share.

import { useEffect, useRef } from "react";
import type { ReactNode } from "react";

import { selectLabels } from "../../library/view.ts";
import { SMALL } from "../scanner/bits.tsx";

export const PANEL = "rounded-2xl border border-line bg-panel px-4 py-3.5";
export const INPUT = "rounded-lg border border-edge bg-page px-3 py-2 text-zinc-100 placeholder:text-zinc-500";
export const CELL = "border-b border-line px-2.5 py-2 align-middle";
export const HEAD = `${CELL} sticky top-0 bg-panel text-left text-xs font-medium text-zinc-400`;

/** A chip that is on or off: a department, a type, a service. */
export function Chip(props: { on: boolean; onClick: () => void; children: ReactNode }) {
  const style = props.on ? "border-zinc-50 bg-zinc-50 text-zinc-950" : "border-edge bg-panel text-zinc-300 hover:border-zinc-500";
  return (
    <button type="button" aria-pressed={props.on} onClick={props.onClick} className={`rounded-full border px-3 py-1.5 text-[13px] font-medium ${style}`}>
      {props.children}
    </button>
  );
}

/** A name edited in place; an emptied one goes back to what it was when the field is left. */
export function NameField(props: { label: string; name: string; onChange: (name: string) => void }) {
  const before = useRef(props.name);
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => {
    // Renamed on another device; never under the user's hands.
    if (input.current !== null && input.current !== document.activeElement) input.current.value = props.name;
  }, [props.name]);
  return (
    <input
      ref={input}
      aria-label={props.label}
      defaultValue={props.name}
      onChange={(event) => event.target.value.trim() !== "" && props.onChange(event.target.value)}
      onBlur={(event) => {
        if (event.target.value.trim() !== "") return;
        event.target.value = before.current;
        props.onChange(before.current);
      }}
      onFocus={(event) => {
        before.current = props.name;
        event.target.select();
      }}
      className={`${INPUT} min-w-0 flex-1 text-lg font-semibold`}
    />
  );
}

/** A talkgroup's name over its description. */
export function TalkgroupName(props: { name: string; description: string }) {
  return (
    <>
      <span className="block font-medium">{props.name}</span>
      {props.description !== "" && props.description !== props.name && <span className="block text-xs text-zinc-400">{props.description}</span>}
    </>
  );
}

/** The scrolling box around a talkgroup table: long ones must not push the page down. */
export function TableBox(props: { children: ReactNode }) {
  return <div className="mt-3 max-h-[60vh] overflow-y-auto rounded-xl border border-line [scrollbar-width:thin]">{props.children}</div>;
}

/** Select all and Select none, for the talkgroups the filter shows. */
export function SelectButtons(props: { shown: number; filter: string; onSelect: (on: boolean) => void }) {
  const { all, none } = selectLabels(props.shown, props.filter);
  return (
    <span className="flex gap-1.5">
      <button type="button" disabled={props.shown === 0} onClick={() => props.onSelect(true)} className={SMALL}>
        {all}
      </button>
      <button type="button" disabled={props.shown === 0} onClick={() => props.onSelect(false)} className={SMALL}>
        {none}
      </button>
    </span>
  );
}
