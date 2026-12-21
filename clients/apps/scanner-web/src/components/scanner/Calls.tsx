// The two call lists: Active now (right column) with the colour key, and
// Recent calls (under Now playing) with per-call replay.

import { mayInvestigate } from "../../role.ts";
import type { Role } from "../../role.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { activeRows, activeSummary, investigateText, investigateTitle, recentRows } from "../../scanner/view.ts";
import type { ActiveRow } from "../../scanner/view.ts";
import { EmergencyBadge, PriorityMark, SMALL, STATE_COLOUR, STATUS_COLOUR, ServiceBadge, SidePanel } from "./bits.tsx";

function rowStyle(row: ActiveRow): string {
  if (row.status.tone === "playing") return "border-[#166534] bg-[#1F2A22]";
  if (row.status.tone === "dim") return "border-[#1F1F23] bg-[#141417] opacity-75";
  return "border-line bg-[#1F1F23]";
}

/** The colour key: what each standard radio colour means. */
function ColourKey() {
  const dot = (colour: string, label: string) => (
    <li className="flex items-center gap-1.5">
      <span className="h-2 w-2 rounded-full" style={{ background: colour }} aria-hidden="true" />
      {label}
    </li>
  );
  return (
    <div className="mt-3 border-t border-line pt-2.5">
      <h3 className="m-0 mb-1.5 text-xs font-semibold text-zinc-400">Colour key</h3>
      <ul className="m-0 flex list-none flex-wrap gap-x-3.5 gap-y-1 p-0 text-xs text-zinc-300">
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
    </div>
  );
}

export function ActiveCalls(props: { store: ScannerStore; say: (text: string) => void }) {
  const { store, say } = props;
  const scanner = store.session.scanner;
  const rows = activeRows(scanner, store.now(), scanner.settings.muted);
  const listen = (row: ActiveRow) => {
    store.act((t) => scanner.listen(row.call.id, t));
    say(`Listening to ${row.title}. Skip returns you to scanning.`);
  };
  return (
    <SidePanel>
      <div className="mb-2 flex items-baseline justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">Active now</h2>
        <span className="text-xs text-zinc-400">{activeSummary(rows.map((row) => row.call))}</span>
      </div>
      {rows.length === 0 && <p className="m-0 text-xs text-zinc-400">No active calls.</p>}
      <ul className="m-0 flex list-none flex-col gap-1.5 p-0">
        {rows.map((row) => (
          <li key={row.call.key} className={`flex items-start gap-2.5 rounded-xl border p-2.5 ${rowStyle(row)} ${row.call.emergency ? "shadow-[inset_3px_0_0_#DC2626]" : ""}`}>
            <div className="flex min-w-0 flex-1 flex-col gap-[3px]">
              <div className="flex flex-wrap items-center gap-1.5">
                <ServiceBadge service={row.service} />
                <span className="font-semibold">{row.title}</span>
                {row.call.emergency && <EmergencyBadge />}
                <PriorityMark level={row.priority} />
              </div>
              {row.sub !== "" && <div className="text-xs text-zinc-400">{row.sub}</div>}
              {row.patch !== null && (
                <div className="flex items-center gap-1.5 text-xs text-zinc-300">
                  <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
                    <path d="M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.7 1.7" />
                    <path d="M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7" />
                  </svg>
                  {row.patch}
                </div>
              )}
              <div className="flex items-center gap-1.5 text-xs font-semibold" style={{ color: STATUS_COLOUR[row.status.tone] }}>
                <span className="h-[7px] w-[7px] rounded-full" style={{ background: STATUS_COLOUR[row.status.tone] }} aria-hidden="true" />
                {row.status.text}
              </div>
            </div>
            <div className="flex flex-col items-end gap-1.5">
              <span className="font-mono text-xs text-zinc-300">{row.duration}</span>
              {row.canListen && (
                <button type="button" onClick={() => listen(row)} aria-label={`Listen to ${row.title}`} className={SMALL}>
                  Listen
                </button>
              )}
            </div>
          </li>
        ))}
      </ul>
      <ColourKey />
    </SidePanel>
  );
}

export function RecentCalls(props: { store: ScannerStore; role: Role }) {
  const { store } = props;
  const scanner = store.session.scanner;
  const rows = recentRows(scanner);
  const investigate = mayInvestigate(props.role) && scanner.investigateAvailable();
  return (
    <section id="recent" aria-labelledby="recent-heading" tabIndex={-1} className="rounded-2xl border border-line bg-panel px-[18px] py-4">
      <div className="mb-1 flex flex-wrap items-baseline justify-between gap-2">
        <h2 id="recent-heading" className="m-0 text-[15px] font-semibold">
          Recent calls
        </h2>
        <span className="text-xs text-zinc-400">Last 50 calls of this visit · replay any call from its start</span>
      </div>
      {rows.length === 0 && <p className="m-0 border-t border-line pt-2.5 text-xs text-zinc-400">No calls yet.</p>}
      <ul className="m-0 list-none p-0">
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
    </section>
  );
}
