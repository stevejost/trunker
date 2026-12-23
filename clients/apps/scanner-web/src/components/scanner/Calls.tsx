// The two call lists: Active now (right column), where each call keeps its
// place and the panel its height, and Recent calls (under Now playing) with
// per-call replay.

import { useEffect, useRef } from "react";

import { mayInvestigate } from "../../role.ts";
import type { Role } from "../../role.ts";
import { emergencies, isFree } from "../../scanner/slots.ts";
import type { Slot } from "../../scanner/slots.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { activeRow, activeSummary, investigateText, investigateTitle, recentRows } from "../../scanner/view.ts";
import type { ActiveRow } from "../../scanner/view.ts";
import { CollapsiblePanel, EmergencyBadge, PriorityMark, SMALL, STATE_COLOUR, STATUS_COLOUR, ServiceBadge } from "./bits.tsx";

/** Active now fills the window below the one-line header (71 px), with the page's 20 px above it and 16 px to spare. */
const PANEL_HEIGHT = "h-[calc(100dvh-107px)] min-h-[320px]";

/** Every place in Active now has this height, whatever it holds. */
const CARD = "box-border h-[62px] flex-none rounded-xl border";

function cardStyle(row: ActiveRow): string {
  if (row.call.emergency) return "border-[#B91C1C] bg-[#3B0F12] shadow-[inset_3px_0_0_#DC2626]";
  if (row.status.tone === "playing") return "border-[#166534] bg-[#1F2A22]";
  if (row.status.tone === "dim") return "border-[#1F1F23] bg-[#141417] opacity-75";
  return "border-line bg-[#1F1F23]";
}

/** What Active now shows and what each standard radio colour means. */
function ActiveHelp() {
  const dot = (colour: string, label: string) => (
    <li className="flex items-center gap-1.5">
      <span className="h-2 w-2 rounded-full" style={{ background: colour }} aria-hidden="true" />
      {label}
    </li>
  );
  return (
    <>
      <p className="m-0 mb-2">A call keeps its place until it ends; the next new call takes the gap.</p>
      <ul className="m-0 flex list-none flex-wrap gap-x-3.5 gap-y-1 p-0">
        {dot(STATE_COLOUR.emergency, "Emergency")}
        {dot(STATE_COLOUR.encrypted, "Encrypted, no audio")}
        <li className="flex items-center gap-1.5">
          <span className="text-[#FDE047]" aria-hidden="true">
            ★
          </span>
          Priority
        </li>
        {dot(STATE_COLOUR.playing, "Playing")}
      </ul>
    </>
  );
}

/** A patched call's mark; the members are in its tooltip. */
function PatchIcon(props: { patch: string }) {
  return (
    <span role="img" aria-label={props.patch} title={props.patch} className="flex-none text-zinc-300">
      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
        <path d="M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.7 1.7" />
        <path d="M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7" />
      </svg>
    </span>
  );
}

/**
 * One call; `past` when it is not known to be active, and why. Its name, marks and time, then its status, where it belongs and
 * Listen. Two lines whatever the call; what does not fit is in the tooltips.
 * A service badge only when it says something: OTHER would cost the name its room.
 */
function ActiveCard(props: { row: ActiveRow; past: "Ended" | "Connection lost" | null; onListen: () => void }) {
  const { row, past } = props;
  const ended = past !== null;
  const status = past ?? row.status.text;
  const colour = ended ? STATUS_COLOUR.dim : STATUS_COLOUR[row.status.tone];
  return (
    <li
      data-call={row.call.key}
      className={`${CARD} flex flex-col justify-center gap-0.5 px-2.5 transition-opacity duration-500 motion-reduce:transition-none ${ended ? "border-line bg-[#141417] opacity-40" : cardStyle(row)}`}
    >
      <div className="flex items-center gap-1.5 whitespace-nowrap">
        {row.service !== "other" && row.service !== "unknown" && <ServiceBadge service={row.service} />}
        <span className="min-w-0 truncate font-semibold" title={row.title}>
          {row.title}
        </span>
        <PriorityMark level={row.priority} />
        {row.patch !== null && <PatchIcon patch={row.patch} />}
        {!ended && <span className="ml-auto pl-1 font-mono text-xs text-zinc-300">{row.duration}</span>}
      </div>
      <div className="flex h-6 items-center gap-1.5 text-xs whitespace-nowrap">
        {row.call.emergency && !ended ? <EmergencyBadge /> : <span className="h-[7px] w-[7px] flex-none rounded-full" style={{ background: colour }} aria-hidden="true" />}
        <span className="min-w-0 truncate font-semibold" style={{ color: colour }} title={status}>
          {status}
        </span>
        <span className="min-w-0 flex-1 truncate text-zinc-400" title={row.sub || undefined}>
          {row.sub !== "" && `· ${row.sub}`}
        </span>
        {!ended && row.canListen && (
          <button type="button" onClick={props.onListen} aria-label={`Listen to ${row.title}`} className={`${SMALL} flex-none py-[2px]`}>
            Listen
          </button>
        )}
      </div>
    </li>
  );
}

/** Scroll the list (never the page) to each emergency that starts, or is there when the panel opens, out of sight. */
function useEmergencyInView(slots: readonly Slot[], open: boolean) {
  const list = useRef<HTMLUListElement>(null);
  const shown = useRef<ReadonlySet<string>>(new Set());
  useEffect(() => {
    const box = list.current;
    if (!open || box === null) {
      shown.current = new Set();
      return;
    }
    const { active, unshown } = emergencies(slots, shown.current);
    shown.current = active;
    const card = unshown === null ? null : box.querySelector(`[data-call="${unshown}"]`);
    if (card === null) return;
    const above = card.getBoundingClientRect().top - box.getBoundingClientRect().top;
    const below = card.getBoundingClientRect().bottom - box.getBoundingClientRect().bottom;
    if (above < 0) box.scrollTop += above;
    else if (below > 0) box.scrollTop += below;
  }); // every render: the slots change in place
  return list;
}

export function ActiveCalls(props: { store: ScannerStore; say: (text: string) => void }) {
  const { store, say } = props;
  const scanner = store.session.scanner;
  const now = store.now();
  const slots = store.slots.slots;
  const list = useEmergencyInView(slots, store.layout.isOpen("active"));
  const summary = store.connected ? activeSummary([...scanner.calls.values()]) : "Not connected";
  const listen = (row: ActiveRow) => {
    store.act((t) => scanner.listen(row.call.id, t));
    say(`Listening to ${row.title}. ${scanner.isVisiting() ? "Your hold resumes after it." : "Skip returns you to scanning."}`);
  };
  return (
    <CollapsiblePanel
      store={store}
      section="active"
      title="Active now"
      summary={summary}
      note={summary}
      help={<ActiveHelp />}
      className={store.layout.isOpen("active") ? `box-border flex flex-col ${PANEL_HEIGHT}` : ""}
    >
      {slots.length === 0 && store.connected && <p className="m-0 mt-2.5 text-xs text-zinc-400">No active calls.</p>}
      <ul ref={list} className="m-0 mt-2.5 -mr-3 flex min-h-0 flex-1 list-none flex-col gap-1.5 overflow-x-hidden overflow-y-auto p-0 pr-px [scrollbar-gutter:stable] [scrollbar-width:thin]">
        {slots.map((slot, index) => {
          if (isFree(slot, now)) return <li key={`free-${index}`} aria-hidden="true" className={`${CARD} border-dashed border-line`} />;
          const row = activeRow(scanner, slot.call, now, scanner.settings.muted);
          return <ActiveCard key={slot.call.key} row={row} past={slot.endedAt !== null ? "Ended" : store.connected ? null : "Connection lost"} onListen={() => listen(row)} />;
        })}
      </ul>
    </CollapsiblePanel>
  );
}

export function RecentCalls(props: { store: ScannerStore; role: Role }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const rows = recentRows(scanner);
  const investigate = mayInvestigate(props.role) && scanner.investigateAvailable();
  return (
    <CollapsiblePanel
      store={store}
      section="recent"
      id="recent"
      title="Recent calls"
      summary={`${rows.length} ${rows.length === 1 ? "call" : "calls"}`}
      help="The last 50 calls of this visit. Play replays a call from its start."
    >
      {rows.length === 0 && <p className="m-0 mt-2.5 border-t border-line pt-2.5 text-xs text-zinc-400">No calls yet.</p>}
      <ul className="m-0 mt-2.5 list-none p-0">
        {rows.map((row) => (
          <li key={row.call.key} className="flex flex-wrap items-center gap-3 border-t border-line py-2.5">
            <span className="min-w-[66px] font-mono whitespace-nowrap text-zinc-400">{row.at}</span>
            <ServiceBadge service={row.service} />
            <span className="min-w-0 flex-[1_1_160px] font-semibold">
              {row.title} <span className="font-normal text-zinc-400">· {row.dept}</span>
              {row.call.emergency && (
                <>
                  {" "}
                  <EmergencyBadge />
                </>
              )}
            </span>
            {row.unit !== "" && <span className="font-mono text-xs text-zinc-400">{row.unit}</span>}
            <span className="w-11 text-right font-mono">{row.duration}</span>
            {row.call.encrypted ? (
              <span className="text-xs font-semibold" style={{ color: STATE_COLOUR.encrypted }}>
                Encrypted · no audio
              </span>
            ) : (
              <>
                <button
                  type="button"
                  onClick={() => store.replayCall(row.call.key, `${row.title} from ${row.at}`)}
                  disabled={!store.canReplay(row.call.key)}
                  aria-label={`Play ${row.title} call from ${row.at}`}
                  title={store.output.running ? undefined : "Start audio first"}
                  className={`${SMALL} px-3 py-1.5 text-[13px]`}
                >
                  <svg width="12" height="12" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                    <polygon points="6 4 20 12 6 20 6 4" />
                  </svg>
                  Play
                </button>
                {investigate && (
                  <button
                    type="button"
                    onClick={() => store.investigate(row.call)}
                    disabled={!scanner.canInvestigate(row.call)}
                    title={investigateTitle(scanner, row.call)}
                    aria-label={`Investigate ${row.title} call from ${row.at}`}
                    className={`${SMALL} px-3 py-1.5 text-[13px]`}
                  >
                    {investigateText(scanner, row.call)}
                  </button>
                )}
              </>
            )}
          </li>
        ))}
      </ul>
    </CollapsiblePanel>
  );
}
