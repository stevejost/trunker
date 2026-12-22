// The department editor: rename it, set its service, move or split off
// talkgroups, merge it into another. The filter and "select all shown"
// make splitting a category of a hundred talkgroups a matter of a word.

import { memo, useCallback, useMemo, useState } from "react";

import { DEPARTMENT_SERVICES, canRemoveDepartment, mergeDepartment, moveTalkgroups, removeDepartment, splitDepartment, updateDepartment } from "@trunker/client-core";
import type { Department, Library } from "@trunker/client-core";

import { count, filterRows } from "../../library/view.ts";
import type { TalkgroupRow } from "../../library/view.ts";
import { SERVICE_LABEL } from "../../scanner/view.ts";
import { SECONDARY, SMALL } from "../scanner/bits.tsx";
import type { Picked } from "./LibraryScreen.tsx";
import { CELL, Chip, HEAD, INPUT, NameField, PANEL, TableBox, TalkgroupName } from "./parts.tsx";

/** The department's talkgroups, each with a tick; memoised as the list editor's. */
const Talkgroups = memo(function Talkgroups(props: { rows: readonly TalkgroupRow[]; ticked: ReadonlySet<number>; onTick: (talkgroup: number) => void }) {
  return (
    <table className="w-full border-separate border-spacing-0 text-[13px]">
      <thead>
        <tr>
          <th className={HEAD}>
            <span className="sr-only">Select</span>
          </th>
          <th className={HEAD}>TG</th>
          <th className={HEAD}>Talkgroup</th>
          <th className={HEAD}>Type</th>
        </tr>
      </thead>
      <tbody>
        {props.rows.map((row) => (
          <tr key={row.talkgroup}>
            <td className={CELL}>
              <input type="checkbox" checked={props.ticked.has(row.talkgroup)} onChange={() => props.onTick(row.talkgroup)} aria-label={`Select ${row.name}`} className="h-4 w-4 accent-zinc-50" />
            </td>
            <td className={`${CELL} font-mono text-xs`}>{row.talkgroup}</td>
            <td className={CELL}>
              <TalkgroupName name={row.name} description={row.description} />
            </td>
            <td className={`${CELL} text-zinc-400`}>{row.type}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
});

/** A choice of another department and what to do with it. */
function DepartmentAction(props: { others: readonly Department[]; label: string; verb: string; disabled: boolean; onAct: (id: string) => void }) {
  const [choice, setChoice] = useState("");
  return (
    <span className="flex min-w-0 items-center gap-1.5">
      <select aria-label={props.label} value={choice} onChange={(event) => setChoice(event.target.value)} className={`${INPUT} max-w-[220px] min-w-0 py-[7px]`}>
        <option value="">{props.label}</option>
        {props.others.map((other) => (
          <option key={other.id} value={other.id}>
            {other.name}
          </option>
        ))}
      </select>
      <button type="button" disabled={props.disabled || choice === ""} onClick={() => props.onAct(choice)} className={SMALL}>
        {props.verb}
      </button>
    </span>
  );
}

export function DepartmentEditor(props: { department: Department; library: Library; rows: readonly TalkgroupRow[]; change: (change: (library: Library) => Library) => void; pick: (picked: Picked) => void }) {
  const { department, library, rows, change, pick } = props;
  const { id, name } = department;
  const [filter, setFilter] = useState("");
  const [ticked, setTicked] = useState<ReadonlySet<number>>(new Set());
  const [said, say] = useState("");
  const mine = useMemo(() => rows.filter((row) => row.department === id), [rows, id]);
  const shown = useMemo(() => filterRows(mine, filter), [mine, filter]);
  const onTick = useCallback((talkgroup: number) => {
    setTicked((before) => {
      const next = new Set(before);
      if (!next.delete(talkgroup)) next.add(talkgroup);
      return next;
    });
  }, []);
  const selected = mine.filter((row) => ticked.has(row.talkgroup)).map((row) => row.talkgroup);
  const others = library.departments.filter((other) => other.id !== id);
  const users = library.lists.filter((list) => list.departments.includes(id)).map((list) => list.name);
  const allShown = shown.length > 0 && shown.every((row) => ticked.has(row.talkgroup));
  const tickShown = () => setTicked(new Set(allShown ? selected.filter((talkgroup) => !shown.some((row) => row.talkgroup === talkgroup)) : [...selected, ...shown.map((row) => row.talkgroup)]));
  const move = (to: string) => {
    change((current) => moveTalkgroups(current, selected, to));
    setTicked(new Set());
    say(`Moved ${count(selected.length, "talkgroup")} to ${others.find((other) => other.id === to)?.name ?? "it"}.`);
  };
  const split = () => {
    const made = splitDepartment(library, id, selected, `${name} (split)`);
    change(() => made.library);
    pick({ kind: "department", id: made.id });
  };
  const merge = (into: string) => {
    change((current) => mergeDepartment(current, id, into));
    pick({ kind: "department", id: into });
  };
  const remove = () => {
    change((current) => removeDepartment(current, id));
    pick({ kind: "everything" });
  };
  return (
    <section aria-label={`Department ${name}`} className={PANEL}>
      <div className="flex">
        <NameField label="Department name" name={name} onChange={(next) => change((current) => updateDepartment(current, id, { name: next }))} />
      </div>
      <p className="mt-2 mb-0 text-xs text-zinc-400">
        {department.categories.length > 0 ? `From the talkgroup table: ${department.categories.join(", ")}. ` : "Made by you. "}
        {users.length > 0 ? `In scan lists: ${users.join(", ")}.` : "In no scan list yet."}
      </p>
      <h3 className="mt-4 mb-2 text-[13px] font-semibold">Service</h3>
      <div className="flex flex-wrap gap-1.5">
        <Chip on={department.service === null} onClick={() => change((current) => updateDepartment(current, id, { service: null }))}>
          From its types
        </Chip>
        {DEPARTMENT_SERVICES.map((service) => (
          <Chip key={service} on={department.service === service} onClick={() => change((current) => updateDepartment(current, id, { service }))}>
            {SERVICE_LABEL[service]}
          </Chip>
        ))}
      </div>
      <h3 className="mt-4 mb-2 text-[13px] font-semibold">Talkgroups</h3>
      {mine.length === 0 ? (
        <p className="m-0 text-zinc-400">None here. Move some in from another department.</p>
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-2">
            <input type="search" value={filter} onChange={(event) => setFilter(event.target.value)} placeholder="Filter, such as: tac b" aria-label="Filter talkgroups" className={`${INPUT} min-w-[180px] flex-1`} />
            <button type="button" disabled={shown.length === 0} onClick={tickShown} className={SMALL}>
              {allShown ? "Clear" : "Select"} all {shown.length} shown
            </button>
          </div>
          <div className="mt-2.5 flex flex-wrap items-center gap-2">
            <span className="text-xs text-zinc-400" role="status">
              {said !== "" && selected.length === 0 ? said : `${selected.length} of ${mine.length} selected`}
            </span>
            <span className="flex-1" />
            <DepartmentAction others={others} label="Move selected to…" verb="Move" disabled={selected.length === 0} onAct={move} />
            <button type="button" disabled={selected.length === 0} onClick={split} title="They stay in every scan list that has this department" className={SECONDARY}>
              Split into new department
            </button>
          </div>
          <TableBox>
            <Talkgroups rows={shown} ticked={ticked} onTick={onTick} />
          </TableBox>
        </>
      )}
      <div className="mt-4 flex flex-wrap items-center gap-2 border-t border-line pt-3.5">
        <DepartmentAction others={others} label={`Merge ${name} into…`} verb="Merge" disabled={false} onAct={merge} />
        {canRemoveDepartment(library, id) && (
          <button type="button" onClick={remove} className={SMALL}>
            Delete department
          </button>
        )}
        <span className="text-xs text-zinc-400">Merging moves every talkgroup, and your scan lists follow.</span>
      </div>
    </section>
  );
}
