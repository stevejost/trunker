// The left column, "What you listen to": scan lists, priority, avoided and
// never-listen talkgroups, and the scanner's two timings.

import { useState } from "react";

import { MAX_CONTINUE_SECONDS, MAX_DELAY_SECONDS, MIN_CONTINUE_SECONDS } from "@trunker/client-core";

import type { ScannerStore } from "../../scanner/store.ts";
import { avoidRows, scanListRows } from "../../scanner/view.ts";
import { NoEntry, RemoveButton, SideHeading, SidePanel, Star } from "./bits.tsx";

function ScanLists(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  return (
    <SidePanel label="Scan lists">
      <SideHeading title="Scan lists" />
      <p className="m-0 mb-2 text-xs text-zinc-400">What you want to hear: the departments of the talkgroup table. Turn several on at once.</p>
      {scanListRows(scanner).map((row) => (
        <button
          key={row.name}
          type="button"
          aria-pressed={row.enabled}
          onClick={() => store.act((t) => scanner.setListEnabled(row.name, !row.enabled, t))}
          className="flex w-full items-start gap-3 rounded-[10px] border-0 bg-transparent px-2 py-2.5 text-left text-zinc-100 hover:bg-[#1F1F23]"
        >
          <span aria-hidden="true" className={`relative mt-0.5 h-5 w-[34px] flex-none rounded-full ${row.enabled ? "bg-zinc-50" : "bg-edge"}`}>
            <span className={`absolute top-0.5 h-4 w-4 rounded-full ${row.enabled ? "left-4 bg-zinc-950" : "left-0.5 bg-zinc-400"}`} />
          </span>
          <span className="min-w-0 flex-1">
            <span className="block font-semibold">{row.name}</span>
            <span className="block text-xs text-zinc-400">{row.rule}</span>
          </span>
          <span className="mt-0.5 font-mono text-xs text-zinc-400">{row.count}</span>
        </button>
      ))}
    </SidePanel>
  );
}

function Priority(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const entries = scanner.priorityList();
  return (
    <SidePanel label="Priority">
      <SideHeading title="Priority" />
      <p className="m-0 mb-1.5 text-xs text-zinc-400">Priority calls play first. P1 cuts into a call with no priority.</p>
      {entries.length === 0 && <p className="m-0 text-xs text-zinc-400">Make a talkgroup priority from Now playing.</p>}
      {entries.map((entry) => {
        const name = scanner.label(entry.talkgroup);
        const next = entry.level === 1 ? 2 : 1;
        return (
          <div key={entry.talkgroup} className="flex items-center gap-2.5 border-t border-line py-[7px]">
            <Star filled />
            <span className="min-w-0 flex-1">{name}</span>
            <button
              type="button"
              onClick={() => store.act((t) => scanner.setPriority(entry.talkgroup, next, t))}
              aria-label={`${name} is P${entry.level}. Change to P${next}`}
              className="rounded-md border border-edge bg-line px-2 py-[3px] font-mono text-xs font-semibold text-[#FDE047]"
            >
              P{entry.level}
            </button>
            <RemoveButton label={`Remove ${name} from priority`} onClick={() => store.act((t) => scanner.setPriority(entry.talkgroup, 0, t))} />
          </div>
        );
      })}
    </SidePanel>
  );
}

function Avoided(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const { timed, never } = avoidRows(scanner, store.now());
  const unavoid = (talkgroup: number) => store.act((t) => scanner.unavoid(talkgroup, t));
  return (
    <SidePanel label="Avoided">
      <SideHeading title="Avoided for now" />
      {timed.map((row) => (
        <div key={row.talkgroup} className="flex items-center gap-2.5 border-t border-line py-[7px]">
          <span className="min-w-0 flex-1">{row.name}</span>
          <span className="font-mono text-xs text-zinc-400">{row.left}</span>
          <RemoveButton label={`Stop avoiding ${row.name}`} onClick={() => unavoid(row.talkgroup)} />
        </div>
      ))}
      {timed.length === 0 && <p className="m-0 text-xs text-zinc-400">Nothing avoided.</p>}
      <div className="mt-3.5">
        <SideHeading title="Never listen" level={3} />
      </div>
      <p className="m-0 mb-1 text-xs text-zinc-400">Left out of every scan list.</p>
      {never.map((row) => (
        <div key={row.talkgroup} className="flex items-center gap-2.5 border-t border-line py-[7px]">
          <NoEntry size={14} colour="#A1A1AA" />
          <span className="min-w-0 flex-1 text-zinc-300">{row.name}</span>
          <RemoveButton label={`Listen to ${row.name} again`} onClick={() => unavoid(row.talkgroup)} />
        </div>
      ))}
    </SidePanel>
  );
}

/** A whole-seconds field that commits on change (blur or Enter), as the vanilla page's; the setting shows when not being edited. */
function SecondsField(props: { id: string; value: number; min: number; max: number; onCommit: (value: string) => void }) {
  const [draft, setDraft] = useState<string | null>(null);
  const commit = () => {
    if (draft !== null) props.onCommit(draft);
    setDraft(null);
  };
  return (
    <input
      id={props.id}
      type="number"
      min={props.min}
      max={props.max}
      step={1}
      value={draft ?? String(props.value)}
      onChange={(event) => setDraft(event.target.value)}
      onBlur={commit}
      onKeyDown={(event) => {
        if (event.key === "Enter") commit();
      }}
      className="w-[4.5em] rounded-md border border-edge bg-page px-1.5 py-1 font-mono text-zinc-100"
    />
  );
}

function Timings(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  return (
    <SidePanel label="Timing">
      <SideHeading title="Timing" />
      <label htmlFor="continue-seconds" className="block text-xs text-zinc-400">
        Skip passes a talkgroup over for
        <span className="mt-1.5 flex items-center gap-1.5 text-sm text-zinc-100">
          <SecondsField id="continue-seconds" value={scanner.settings.continueSeconds} min={MIN_CONTINUE_SECONDS} max={MAX_CONTINUE_SECONDS} onCommit={(value) => store.act(() => scanner.setContinueSeconds(value))} />
          seconds
        </span>
      </label>
      <label htmlFor="delay-seconds" className="mt-3 block text-xs text-zinc-400">
        Delay: after a call, wait for a reply for
        <span className="mt-1.5 flex items-center gap-1.5 text-sm text-zinc-100">
          <SecondsField id="delay-seconds" value={scanner.settings.delaySeconds} min={0} max={MAX_DELAY_SECONDS} onCommit={(value) => store.act((t) => scanner.setDelaySeconds(value, t))} />
          seconds
        </span>
      </label>
      <p className="m-0 mt-2 text-xs text-zinc-400">0 turns the delay off. Emergencies always cut in; a P1 talkgroup cuts in unless the one being waited on has a priority too.</p>
    </SidePanel>
  );
}

export function SidePanels(props: { store: ScannerStore }) {
  return (
    <aside aria-label="What you listen to" className="flex max-w-[300px] flex-[1_1_260px] flex-col gap-4">
      <ScanLists store={props.store} />
      <Priority store={props.store} />
      <Avoided store={props.store} />
      <Timings store={props.store} />
    </aside>
  );
}
