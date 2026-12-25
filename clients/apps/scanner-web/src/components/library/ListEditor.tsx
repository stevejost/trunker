// The scan list editor: its departments, its types when the talkgroup
// table gives any, and the talkgroups that makes, each with a tick to
// leave it out, or to pick it for a new list.

import { memo, useCallback, useMemo, useState } from "react";

import { OTHER_DEPARTMENT, copyList, departmentName, enableList, removeList, splitList, updateList } from "@trunker/client-core";
import type { Library, ScanList } from "@trunker/client-core";

import { count, filterRows, listRows, listSentence, tableTypes, toggled, withRows } from "../../library/view.ts";
import type { Picked, TalkgroupRow } from "../../library/view.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { SECONDARY, SMALL } from "../scanner/bits.tsx";
import { CELL, Chip, HEAD, INPUT, NameField, PANEL, SelectButtons, TableBox, TalkgroupName } from "./parts.tsx";

/** The list's talkgroups. Memoised: the page renders on every call event, and a list may hold hundreds. */
const Talkgroups = memo(function Talkgroups(props: { rows: readonly TalkgroupRow[]; list: ScanList; library: Library; splitting: ReadonlySet<number> | null; onToggle: (talkgroup: number) => void; onNever: (talkgroup: number, never: boolean) => void }) {
  const { list, library, splitting } = props;
  return (
    <table className="w-full border-separate border-spacing-0 text-[13px]">
      <thead>
        <tr>
          <th className={HEAD}>{splitting === null ? "In list" : "Move"}</th>
          <th className={HEAD}>TG</th>
          <th className={HEAD}>Talkgroup</th>
          <th className={HEAD}>Department</th>
          <th className={HEAD}>
            <span className="sr-only">Never listen</span>
          </th>
        </tr>
      </thead>
      <tbody>
        {props.rows.map((row) => {
          const on = !list.out.includes(row.talkgroup) && !row.never;
          return (
            <tr key={row.talkgroup} className={on ? "" : "text-zinc-500"}>
              <td className={CELL}>
                <input type="checkbox" checked={splitting === null ? on : splitting.has(row.talkgroup)} disabled={splitting === null && row.never} onChange={() => props.onToggle(row.talkgroup)} aria-label={splitting === null ? `Include ${row.name} in this list` : `Move ${row.name} to the new list`} className="h-4 w-4 accent-zinc-50" />
              </td>
              <td className={`${CELL} font-mono text-xs`}>{row.talkgroup}</td>
              <td className={CELL}>
                <TalkgroupName name={row.name} description={row.description} />
              </td>
              <td className={CELL}>
                {departmentName(library, row.department)}
                {row.type !== "" && <span className="block text-xs text-zinc-400">{row.type}</span>}
              </td>
              <td className={`${CELL} text-right`}>
                <button type="button" aria-pressed={row.never} onClick={() => props.onNever(row.talkgroup, !row.never)} aria-label={row.never ? `Listen to ${row.name} again` : `Never listen to ${row.name}`} className={`rounded-md border px-2 py-0.5 text-xs ${row.never ? "border-[#F87171] bg-[#450A0A] text-[#FECACA]" : "border-edge bg-transparent text-zinc-400 hover:text-zinc-50"}`}>
                  Never
                </button>
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
});

export function ListEditor(props: { store: ScannerStore; list: ScanList; rows: readonly TalkgroupRow[]; pick: (picked: Picked) => void }) {
  const { store, list, rows } = props;
  const { library, editLibrary: change, editNever } = store;
  const [filter, setFilter] = useState("");
  const [removing, setRemoving] = useState(false);
  /** The talkgroups picked for a new list; null while none is being made. */
  const [splitting, setSplitting] = useState<ReadonlySet<number> | null>(null);
  const matched = useMemo(() => listRows(library, list, rows), [library, list, rows]);
  const shown = useMemo(() => filterRows(matched, filter), [matched, filter]);
  const types = useMemo(() => [...new Set([...tableTypes(rows), ...list.types])], [rows, list.types]);
  const id = list.id;
  const onToggle = useCallback(
    (talkgroup: number) => change((current) => updateList(current, id, { out: toggled(current.lists.find((other) => other.id === id)?.out ?? [], talkgroup) })),
    [change, id],
  );
  const onPick = useCallback((talkgroup: number) => setSplitting((before) => new Set(toggled([...(before ?? [])], talkgroup))), []);
  const moving = splitting === null ? [] : matched.filter((row) => splitting.has(row.talkgroup)).map((row) => row.talkgroup);
  /** Tick or untick what is shown: in this list, or for the new one. */
  const select = (on: boolean) => {
    if (splitting !== null) return setSplitting(new Set(withRows(moving, shown, on)));
    change((current) => updateList(current, id, { out: withRows(list.out, shown.filter((row) => !row.never), !on) }));
  };
  const split = () => {
    const made = splitList(library, id, moving, matched, `${list.name} (split)`);
    change(() => made.library);
    props.pick({ kind: "list", id: made.id });
  };
  const copy = () => {
    const copied = copyList(library, id);
    change(() => copied.library);
    props.pick({ kind: "list", id: copied.id });
  };
  const remove = () => {
    change((current) => removeList(current, id));
    props.pick({ kind: "everything" });
  };
  const chips = [...library.departments.map(({ id: department, name }) => ({ department, name })), { department: OTHER_DEPARTMENT, name: "Not in a department" }];
  return (
    <section aria-label={`Scan list ${list.name}`} className={PANEL}>
      <div className="flex flex-wrap items-center gap-2">
        <NameField label="Scan list name" name={list.name} onChange={(name) => change((current) => updateList(current, id, { name }))} />
        <button type="button" aria-pressed={list.enabled} onClick={() => change((current) => enableList(current, id, !list.enabled))} className={SMALL}>
          {list.enabled ? "Turn off" : "Turn on"}
        </button>
        <button type="button" onClick={copy} title="Start a wider or narrower list from this one" className={SMALL}>
          Copy
        </button>
        {removing ? (
          <button type="button" onClick={remove} onBlur={() => setRemoving(false)} className={`${SMALL} border-[#F87171] text-[#FECACA]`}>
            Really delete?
          </button>
        ) : (
          <button type="button" onClick={() => setRemoving(true)} className={SMALL}>
            Delete
          </button>
        )}
      </div>
      <h3 className="mt-4 mb-2 text-[13px] font-semibold">Departments</h3>
      <div className="flex flex-wrap gap-1.5">
        {chips.map(({ department, name }) => (
          <Chip key={department} on={list.departments.includes(department)} onClick={() => change((current) => updateList(current, id, { departments: toggled(list.departments, department) }))}>
            {name}
          </Chip>
        ))}
      </div>
      {types.length > 0 && (
        <>
          <h3 className="mt-4 mb-2 text-[13px] font-semibold">Types</h3>
          <div className="flex flex-wrap gap-1.5">
            <Chip on={list.types.length === 0} onClick={() => change((current) => updateList(current, id, { types: [] }))}>
              Every type
            </Chip>
            {types.map((type) => (
              <Chip key={type} on={list.types.includes(type)} onClick={() => change((current) => updateList(current, id, { types: toggled(list.types, type) }))}>
                {type}
              </Chip>
            ))}
          </div>
        </>
      )}
      <p className="mt-4 mb-0 rounded-lg bg-inset px-3 py-2 text-zinc-300">{listSentence(list, matched)}</p>
      {matched.length > 0 && (
        <>
          <input type="search" value={filter} onChange={(event) => setFilter(event.target.value)} placeholder="Find a talkgroup in this list" aria-label="Find a talkgroup in this list" className={`${INPUT} mt-3 box-border w-full`} />
          <div className="mt-2.5 flex flex-wrap items-center gap-2">
            <SelectButtons shown={shown.length} filter={filter} onSelect={select} />
            {splitting === null ? (
              <>
                <span className="flex-1" />
                <button type="button" onClick={() => setSplitting(new Set())} className={SMALL}>
                  Split into a new list…
                </button>
              </>
            ) : (
              <>
                <span className="text-xs text-zinc-400" role="status">
                  {moving.length === 0 ? "Tick the talkgroups to move to a new list" : `${moving.length} of ${matched.length} picked`}
                </span>
                <span className="flex-1" />
                <button type="button" onClick={() => setSplitting(null)} className={SMALL}>
                  Don't split
                </button>
                <button type="button" disabled={moving.length === 0} onClick={split} title="They leave this list and start a new one" className={SECONDARY}>
                  Move {count(moving.length, "talkgroup")} to a new list
                </button>
              </>
            )}
          </div>
          <TableBox>
            <Talkgroups rows={shown} list={list} library={library} splitting={splitting} onToggle={splitting === null ? onToggle : onPick} onNever={editNever} />
          </TableBox>
        </>
      )}
    </section>
  );
}
