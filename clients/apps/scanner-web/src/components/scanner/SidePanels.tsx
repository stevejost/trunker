// The left column, "What you listen to": scan lists, priority, avoided and
// never-listen talkgroups, and the scanner's two timings. Each panel
// collapses, and so does the whole column, to a strip.

import { useState } from "react";

import { MAX_CONTINUE_SECONDS, MAX_DELAY_SECONDS, MIN_CONTINUE_SECONDS } from "@trunker/client-core";

import { ROUTE_HREF } from "../../routes.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { avoidRows, scanListRows } from "../../scanner/view.ts";
import { Chevron, CollapsiblePanel, NoEntry, RemoveButton, Star } from "./bits.tsx";

/** A scan list's switch. `dim`: Everything is on, so this one changes nothing for now. */
function ListToggle(props: { name: string; rule: string; count: string; on: boolean; dim: boolean; silent?: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      aria-pressed={props.on}
      onClick={props.onClick}
      className={`flex w-full items-start gap-3 rounded-[10px] border-0 bg-transparent px-2 py-2.5 text-left text-zinc-100 hover:bg-[#1F1F23] ${props.dim ? "opacity-55" : ""}`}
    >
      <span aria-hidden="true" className={`relative mt-0.5 h-5 w-[34px] flex-none rounded-full ${props.on ? "bg-zinc-50" : "bg-edge"}`}>
        <span className={`absolute top-0.5 h-4 w-4 rounded-full ${props.on ? "left-4 bg-zinc-950" : "left-0.5 bg-zinc-400"}`} />
      </span>
      <span className="min-w-0 flex-1">
        <span className="block font-semibold">{props.name}</span>
        {props.silent === true ? (
          <span className="block text-xs font-medium text-[#FBBF24]">Plays nothing yet: pick departments in the Library</span>
        ) : (
          <span className="block text-xs text-zinc-400">{props.rule}</span>
        )}
      </span>
      <span className="mt-0.5 font-mono text-xs text-zinc-400">{props.count}</span>
    </button>
  );
}

function ScanLists(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const rows = scanListRows(scanner);
  const { everything } = scanner.library;
  const on = rows.filter((row) => row.enabled).length;
  return (
    <CollapsiblePanel
      store={store}
      section="lists"
      title="Scan lists"
      summary={everything ? "Everything" : `${on} of ${rows.length} on`}
      help="What you want to hear. Turn several on at once: a call plays when any of them has it. When several calls wait, the list nearest the top plays first. Turning one on turns Everything off. Make and change them in the Library."
    >
      {rows.map((row) => (
        <ListToggle key={row.id} name={row.name} rule={row.rule} count={row.count} on={row.enabled} silent={row.silent} dim={everything} onClick={() => store.act((t) => scanner.setListEnabled(row.id, !row.enabled, t))} />
      ))}
      <ListToggle name="Everything" rule="Every call, unknown talkgroups included" count="all" on={everything} dim={false} onClick={() => store.act((t) => scanner.setEverything(!everything, t))} />
      <a href={ROUTE_HREF.library} className="mt-1.5 block px-2 text-xs font-semibold text-zinc-300 hover:text-zinc-50">
        Edit in Library
      </a>
    </CollapsiblePanel>
  );
}

function Priority(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const entries = scanner.priorityList();
  return (
    <CollapsiblePanel store={store} section="priority" title="Priority" summary={entries.length === 0 ? "None" : String(entries.length)} help="Priority calls play first. P1 cuts into a call with no priority.">
      {entries.length === 0 && <p className="m-0 mt-2 text-xs text-zinc-400">Make a talkgroup priority from Now playing.</p>}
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
    </CollapsiblePanel>
  );
}

function Avoided(props: { store: ScannerStore }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const { timed, never } = avoidRows(scanner, store.now());
  const unavoid = (talkgroup: number) => store.act((t) => scanner.unavoid(talkgroup, t));
  return (
    <CollapsiblePanel
      store={store}
      section="avoided"
      title="Avoided"
      summary={never.length === 0 ? `${timed.length} for now` : `${timed.length} for now · ${never.length} never`}
      help="Avoided talkgroups come back when their time is up. Never listen leaves a talkgroup out of every scan list."
    >
      <h3 className="m-0 mt-2 mb-1.5 text-[13px] font-semibold">For now</h3>
      {timed.map((row) => (
        <div key={row.talkgroup} className="flex items-center gap-2.5 border-t border-line py-[7px]">
          <span className="min-w-0 flex-1">{row.name}</span>
          <span className="font-mono text-xs text-zinc-400">{row.left}</span>
          <RemoveButton label={`Stop avoiding ${row.name}`} onClick={() => unavoid(row.talkgroup)} />
        </div>
      ))}
      {timed.length === 0 && <p className="m-0 text-xs text-zinc-400">Nothing avoided.</p>}
      <h3 className="m-0 mt-3.5 mb-1.5 text-[13px] font-semibold">Never listen</h3>
      {never.length === 0 && <p className="m-0 text-xs text-zinc-400">None.</p>}
      {never.map((row) => (
        <div key={row.talkgroup} className="flex items-center gap-2.5 border-t border-line py-[7px]">
          <NoEntry size={14} colour="#A1A1AA" />
          <span className="min-w-0 flex-1 text-zinc-300">{row.name}</span>
          <RemoveButton label={`Listen to ${row.name} again`} onClick={() => unavoid(row.talkgroup)} />
        </div>
      ))}
    </CollapsiblePanel>
  );
}

/** A whole-seconds field that commits on change (blur or Enter); the setting shows when not being edited. */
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
    <CollapsiblePanel
      store={store}
      section="timing"
      title="Timing"
      summary={`Skip ${scanner.settings.continueSeconds} s · delay ${scanner.settings.delaySeconds} s`}
      help="A delay of 0 turns it off. Emergencies always cut in; a P1 talkgroup cuts in unless the one being waited on has a priority too."
    >
      <label htmlFor="continue-seconds" className="mt-2 block text-xs text-zinc-400">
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
    </CollapsiblePanel>
  );
}

export function SidePanels(props: { store: ScannerStore }) {
  const { store } = props;
  if (!store.layout.isOpen("side")) {
    return (
      <aside aria-label="What you listen to" className="max-sm:w-full">
        <button
          type="button"
          aria-expanded={false}
          onClick={() => store.setOpen("side", true)}
          className="flex w-11 flex-col items-center gap-3 rounded-2xl border border-line bg-panel py-3.5 text-[13px] font-semibold text-zinc-400 hover:text-zinc-50 max-sm:w-full max-sm:flex-row max-sm:px-4"
        >
          <Chevron to="right" />
          <span className="sm:[writing-mode:vertical-rl]">What you listen to</span>
        </button>
      </aside>
    );
  }
  return (
    <aside aria-label="What you listen to" className="flex max-w-[300px] flex-[1_1_260px] flex-col gap-3">
      <button
        type="button"
        aria-expanded={true}
        onClick={() => store.setOpen("side", false)}
        className="flex items-center justify-between rounded-md border-0 bg-transparent px-1 text-xs font-semibold text-zinc-400 hover:text-zinc-50"
      >
        What you listen to
        <Chevron to="left" />
      </button>
      <ScanLists store={store} />
      <Priority store={store} />
      <Avoided store={store} />
      <Timings store={store} />
    </aside>
  );
}
