// The channel table: one row per channel the engine knows in the band,
// figures over the window (signal feed §3.2), with Inspect buttons.

import { useState } from "react";

import type { ChannelRow } from "@trunker/protocol";

import { EM_DASH, count, fixed, mhz, signed } from "../signal/format.ts";
import type { SignalState } from "../signal/store.ts";
import { CHANNEL_FILTERS, IMPAIRED_THRESHOLD_PCT, filterRows, roleView } from "../signal/table.ts";
import type { ChannelFilter, RoleTone } from "../signal/table.ts";
import { windowPhrase } from "./ReceiverStrip.tsx";
import { Segmented } from "./ui.tsx";

const TAG_STYLES: Record<RoleTone, string> = {
  control: "bg-[#422006] text-[#FDE68A]",
  alternate: "bg-line text-zinc-300",
  voice: "bg-[#172554] text-[#93C5FD]",
  encrypted: "bg-[#2E1065] text-[#C4B5FD]",
  idle: "bg-line text-zinc-400",
};

const TEXT_STYLES: Record<RoleTone, string> = {
  control: "text-zinc-100",
  alternate: "text-zinc-400",
  voice: "text-zinc-100",
  encrypted: "text-[#C4B5FD]",
  idle: "text-zinc-400",
};

const HEADINGS: readonly { label: string; unit?: string; title: string }[] = [
  { label: "Power", unit: "dBFS", title: "Power within ±6 kHz of the carrier, signal plus noise" },
  { label: "SNR", unit: "dB", title: "Es/N0 from the spectrum; — when no carrier is detected" },
  { label: "MER", unit: "dB", title: "Modulation error ratio from the decisions; well below SNR means distortion (simulcast, multipath)" },
  { label: "Phase err", unit: "°", title: "RMS phase error of the CQPSK decisions" },
  { label: "EVM", unit: "%", title: "RMS error vector magnitude" },
  { label: "Impaired", unit: "%", title: "Voice frames repeated, muted or lost" },
  { label: "Sync lost", title: "Voice transmissions that missed an LDU; control channel sync resets and losses" },
  { label: "Offset", unit: "Hz", title: "Carrier offset from nominal, less the LO correction" },
  { label: "TSBK/s", title: "Control channel messages per second while locked" },
];

function Cell(props: { children: string; warn?: boolean }) {
  return <td className={`px-1.5 py-2 text-right font-mono ${props.warn ? "text-amber-400" : ""}`}>{props.children}</td>;
}

function Row(props: { row: ChannelRow; inspected: boolean; onInspect: (hz: number) => void }) {
  const { row, inspected } = props;
  const role = roleView(row);
  const impaired = row.impaired_pct !== null && row.impaired_pct > IMPAIRED_THRESHOLD_PCT;
  const frequency = mhz(row.frequency_hz);
  return (
    <tr className={`border-t border-row ${inspected ? "bg-row" : ""}`}>
      <td className="px-1.5 py-2 font-mono font-semibold">{frequency}</td>
      <td className="px-1.5 py-2">
        <span className="inline-flex items-center gap-2">
          <span className={`rounded-[5px] px-[7px] py-0.5 text-[11px] font-bold tracking-wider ${TAG_STYLES[role.tone]}`}>{role.tag}</span>
          <span className={TEXT_STYLES[role.tone]}>{role.text}</span>
        </span>
      </td>
      <Cell>{fixed(row.power_dbfs, 1)}</Cell>
      <Cell>{fixed(row.snr_db, 1)}</Cell>
      <Cell>{fixed(row.mer_db, 1)}</Cell>
      <Cell>{fixed(row.phase_error_deg, 1)}</Cell>
      <Cell>{fixed(row.evm_pct, 1)}</Cell>
      <Cell warn={impaired}>{fixed(row.impaired_pct, 2)}</Cell>
      <Cell warn={row.sync_losses > 0}>{count(row.sync_losses)}</Cell>
      <Cell>{signed(row.offset_hz, 1)}</Cell>
      <Cell>{row.role === "control" ? fixed(row.tsbk_per_s, 1) : EM_DASH}</Cell>
      <td className="px-1.5 py-[5px] text-right">
        <button
          type="button"
          aria-pressed={inspected}
          aria-label={`Inspect ${frequency} MHz`}
          onClick={() => props.onInspect(row.frequency_hz)}
          className={`rounded-lg px-3 py-1.5 text-[13px] font-semibold ${
            inspected ? "border border-zinc-50 bg-zinc-50 text-zinc-950" : "border border-edge bg-panel text-zinc-100 hover:border-zinc-400"
          }`}
        >
          Inspect
        </button>
      </td>
    </tr>
  );
}

export function ChannelTable(props: { state: SignalState; onInspect: (hz: number) => void }) {
  const { table, inspectHz, window } = props.state;
  const [filter, setFilter] = useState<ChannelFilter>("all");
  const rows = table === null ? [] : filterRows(table.rows, filter);
  return (
    <section aria-label="Channels" className="min-w-0 flex-[999_1_640px] rounded-2xl border border-line bg-panel p-4">
      <div className="mb-2 flex flex-wrap items-center justify-between gap-2.5">
        <h2 className="m-0 text-[15px] font-semibold">Channels</h2>
        <Segmented label="Show channels" options={CHANNEL_FILTERS} value={filter} onChange={setFilter} small />
      </div>
      <div className="overflow-x-auto">
        <table className="w-full min-w-[860px] border-collapse">
          <thead>
            <tr className="text-left text-xs text-zinc-400">
              <th className="px-1.5 py-2 font-medium">Channel MHz</th>
              <th className="px-1.5 py-2 font-medium">Role</th>
              {HEADINGS.map((heading) => (
                <th key={heading.label} className="px-1.5 py-2 text-right font-medium" title={heading.title}>
                  {heading.label}
                  {heading.unit !== undefined && <span className="text-zinc-500"> {heading.unit}</span>}
                </th>
              ))}
              <th className="px-1.5 py-2">
                <span className="sr-only">Inspect</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row) => (
              <Row key={row.frequency_hz} row={row} inspected={row.frequency_hz === inspectHz} onInspect={props.onInspect} />
            ))}
          </tbody>
        </table>
        {table === null && <p className="py-4 text-center text-zinc-400">Waiting for the first table…</p>}
        {table !== null && rows.length === 0 && <p className="py-4 text-center text-zinc-400">No channel matches this filter.</p>}
      </div>
      <p className="mt-2.5 mb-0 text-xs text-zinc-400">
        Figures over {windowPhrase(window)}. Impaired: share of voice frames repeated, muted or lost. MER well below SNR is distortion the
        spectrum cannot see (simulcast, multipath). Encrypted calls are labelled and never decoded.
      </p>
    </section>
  );
}
