// Who is connected to the server and how much it sends, for an admin
// (#259). It asks while it shows; the server counts since it started and
// keeps no history. What a user listens to is not shown, and not known.

import { useEffect } from "react";
import type { ReactNode } from "react";

import { userLabel } from "../library/view.ts";
import type { ScannerStore } from "../scanner/store.ts";
import { bytes, seconds } from "../signal/format.ts";
import { bitRate } from "../status/format.ts";
import { Panel, PanelHeading, Tile } from "./ui.tsx";

const duration = (ms: number) => seconds(ms / 1000);

function Table(props: { heads: readonly string[]; rows: readonly { key: string | number; cells: readonly ReactNode[] }[] }) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-left text-[13px]">
        <thead>
          <tr className="text-xs text-zinc-400">
            {props.heads.map((head) => (
              <th key={head} scope="col" className="whitespace-nowrap py-1.5 pr-5 font-medium">
                {head}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {props.rows.map((row) => (
            <tr key={row.key} className="border-t border-line">
              {row.cells.map((cell, index) => (
                <td key={props.heads[index]} className={`whitespace-nowrap py-2 pr-5 ${index === 0 ? "font-semibold" : "font-mono text-zinc-300"}`}>
                  {cell}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export function StatusScreen(props: { store: ScannerStore }) {
  const { gateway: feed, session, connected } = props.store;
  useEffect(() => {
    feed.start();
    return () => feed.stop();
  }, [feed]);
  const status = feed.latest;
  if (status === null) {
    const text = feed.unsupported ? "This server cannot say who is connected." : "Asking the server…";
    return <main className="px-6 py-10 text-center text-sm text-zinc-400">{text}</main>;
  }
  const name = (user: string | undefined) => {
    if (user === undefined) return "Not signed in";
    if (user === status.user) return "You";
    return userLabel(session.others.users?.find((other) => other.user === user) ?? { user });
  };
  const { engine, connections } = status;
  const usage = status.usage.toSorted((a, b) => b.audio_ms - a.audio_ms);
  return (
    <main className="mx-auto flex w-full max-w-[1440px] flex-col gap-4 px-6 py-5">
      {!connected && <p className="m-0 text-sm text-[#FBBF24]">Not connected to the server: these numbers are old.</p>}
      <Panel label="Connected now">
        <PanelHeading title="Connected now" note="Data rates are averages over the last 30 seconds." />
        <div className="mb-3 flex flex-wrap gap-2">
          <Tile label="Sound on" value={connections.filter(({ audio }) => audio).length} />
          <Tile label="Connected" value={connections.length} />
          <Tile label="Sending" value={bitRate(feed.sentRate)} />
          <Tile label="Scanner" value={engine === undefined ? "Not connected" : `Connected ${duration(engine.linked_ms)}`} tone={engine === undefined ? "warn" : "good"} />
          {engine !== undefined && <Tile label="From the scanner" value={bitRate(feed.receivedRate)} />}
        </div>
        <Table
          heads={["Who", "Sound", "Connected for", "Data rate", "Data sent"]}
          rows={connections.map((connection) => ({
            key: connection.id,
            cells: [
              name(connection.user),
              connection.audio ? <span className="text-green-300">On</span> : "Off",
              duration(connection.connected_ms),
              bitRate(feed.connectionRate(connection)),
              bytes(connection.sent_bytes),
            ],
          }))}
        />
      </Panel>
      <Panel label="Since the server started">
        <PanelHeading title="Since the server started" note={`${duration(status.uptime_ms)} ago. A restart sets these back to zero.`} />
        <div className="mb-3 flex flex-wrap gap-2">
          <Tile label="Most connected at once" value={status.most_connections} />
          <Tile label="Data sent" value={bytes(status.sent_bytes)} />
          <Tile label="Dropped: too slow" value={status.too_slow} tone={status.too_slow > 0 ? "warn" : "plain"} title="Connections closed because the client could not keep up" />
        </div>
        <Table
          heads={["Who", "Sound on", "Connected", "Data sent"]}
          rows={usage.map((user) => ({ key: user.user, cells: [name(user.user), duration(user.audio_ms), duration(user.connected_ms), bytes(user.sent_bytes)] }))}
        />
        <p className="mb-0 mt-3 text-xs text-zinc-400">
          Two devices at once count twice. Muted still counts as on. Data is an estimate that includes the network's own overhead.
        </p>
      </Panel>
    </main>
  );
}
