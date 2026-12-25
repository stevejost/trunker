// The Library screen, laid out as the Library board: scan lists on the
// left, the picked list or department in the middle, departments on the
// right. Edits are a draft: they play once saved.

import { useEffect, useMemo } from "react";

import { addDepartment, addList, reorderDepartment, reorderList } from "@trunker/client-core";
import type { Library, ScanList } from "@trunker/client-core";

import { talkgroupRows } from "../../library/view.ts";
import type { Picked, TalkgroupRow } from "../../library/view.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { isNever, scanListRows } from "../../scanner/view.ts";
import { Chevron, RemoveButton, SECONDARY, SMALL } from "../scanner/bits.tsx";
import { DepartmentEditor } from "./DepartmentEditor.tsx";
import { ListEditor } from "./ListEditor.tsx";
import { Backup } from "./Backup.tsx";
import { WhoseLibrary, libraryState } from "./WhoseLibrary.tsx";
import { PANEL } from "./parts.tsx";

const ROW = "flex w-full min-w-0 items-start gap-2 rounded-[10px] border px-2.5 py-2 text-left";
const rowStyle = (picked: boolean) => `${ROW} ${picked ? "border-zinc-600 bg-line" : "border-transparent bg-transparent hover:bg-[#1F1F23]"}`;

/** The rows, made again only when something in them may have changed: the page renders on every call event. */
function useRows(store: ScannerStore): TalkgroupRow[] {
  const { draft, libraryScanner: scanner } = store;
  const never = Object.keys(scanner.settings.avoids).filter((talkgroup) => isNever(scanner, Number(talkgroup))).join();
  return useMemo(() => talkgroupRows(scanner, draft), [scanner, draft, scanner.library, scanner.talkgroups, scanner.talkgroups.size, never]);
}

/** Up and down buttons for a row the user orders. */
function Order(props: { name: string; first: boolean; last: boolean; onMove: (by: -1 | 1) => void }) {
  const button = "grid h-6 w-6 place-items-center rounded-md border-0 bg-transparent text-zinc-400 hover:text-zinc-50 disabled:opacity-25";
  return (
    <span className="flex flex-none">
      <button type="button" disabled={props.first} onClick={() => props.onMove(-1)} aria-label={`Move ${props.name} up`} className={`${button} rotate-180`}>
        <Chevron to="down" />
      </button>
      <button type="button" disabled={props.last} onClick={() => props.onMove(1)} aria-label={`Move ${props.name} down`} className={button}>
        <Chevron to="down" />
      </button>
    </span>
  );
}

function Lists(props: { store: ScannerStore; picked: Picked; pick: (picked: Picked) => void; change: (change: (library: Library) => Library) => void }) {
  const { store, picked, pick } = props;
  const rows = scanListRows(store.libraryScanner, store.library);
  const add = () => {
    const { library, id } = addList(store.library, "New scan list");
    props.change(() => library);
    pick({ kind: "list", id });
  };
  return (
    <section aria-label="Scan lists" className={PANEL}>
      <div className="flex items-center justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">Scan lists</h2>
        <button type="button" onClick={add} className={SMALL}>
          + New
        </button>
      </div>
      <p className="mt-1 mb-2.5 text-xs text-zinc-400">What you want to hear. Turn several on at once on the Scanner page. When several calls wait, the list nearest the top plays first.</p>
      <ul className="m-0 flex list-none flex-col gap-1 p-0">
        {rows.map((row, index) => (
          <li key={row.id} className="flex items-center">
            <button type="button" aria-pressed={picked.kind === "list" && picked.id === row.id} onClick={() => pick({ kind: "list", id: row.id })} className={rowStyle(picked.kind === "list" && picked.id === row.id)}>
              <span className="min-w-0 flex-1">
                <span className="block font-semibold">
                  {row.name}
                  {row.enabled && <span className="ml-2 text-[11px] font-semibold text-[#4ADE80]">ON</span>}
                </span>
                {row.silent ? <span className="block text-xs font-medium text-[#FBBF24]">Plays nothing yet: pick its departments</span> : <span className="block text-xs text-zinc-400">{row.rule}</span>}
              </span>
              <span className="font-mono text-xs text-zinc-400">{row.count}</span>
            </button>
            <Order name={row.name} first={index === 0} last={index === rows.length - 1} onMove={(by) => props.change((library) => reorderList(library, row.id, by))} />
          </li>
        ))}
        <li>
          <button type="button" aria-pressed={picked.kind === "everything"} onClick={() => pick({ kind: "everything" })} className={rowStyle(picked.kind === "everything")}>
            <span className="min-w-0 flex-1">
              <span className="block font-semibold">
                Everything
                {store.library.everything && <span className="ml-2 text-[11px] font-semibold text-[#4ADE80]">ON</span>}
              </span>
              <span className="block text-xs text-zinc-400">Every call, unknown talkgroups included</span>
            </span>
          </button>
        </li>
      </ul>
    </section>
  );
}

function NeverListen(props: { rows: readonly TalkgroupRow[]; onListen: (talkgroup: number) => void }) {
  const never = props.rows.filter((row) => row.never);
  return (
    <section aria-label="Never listen" className={PANEL}>
      <h2 className="m-0 text-[15px] font-semibold">Never listen</h2>
      <p className="mt-1 mb-1.5 text-xs text-zinc-400">Left out of every scan list, Everything included.</p>
      {never.length === 0 && <p className="m-0 text-xs text-zinc-400">None.</p>}
      {never.map((row) => (
        <div key={row.talkgroup} className="flex items-center gap-2 border-t border-line py-1.5">
          <span className="min-w-0 flex-1">{row.name}</span>
          <RemoveButton label={`Listen to ${row.name} again`} onClick={() => props.onListen(row.talkgroup)} />
        </div>
      ))}
    </section>
  );
}

function Departments(props: { library: Library; rows: readonly TalkgroupRow[]; picked: Picked; pick: (picked: Picked) => void; change: (change: (library: Library) => Library) => void }) {
  const { library, picked, pick } = props;
  const counts = new Map<string, number>();
  for (const row of props.rows) counts.set(row.department, (counts.get(row.department) ?? 0) + 1);
  const add = () => {
    const added = addDepartment(library, "New department");
    props.change(() => added.library);
    pick({ kind: "department", id: added.id });
  };
  return (
    <section aria-label="Departments" className={PANEL}>
      <div className="flex items-center justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">Departments</h2>
        <button type="button" onClick={add} className={SMALL}>
          + New
        </button>
      </div>
      <p className="mt-1 mb-2.5 text-xs text-zinc-400">Who talks. Click one to rename, split or merge it.</p>
      {library.departments.length === 0 && <p className="m-0 text-xs text-zinc-400">The server has no talkgroup table to start from.</p>}
      <ul className="m-0 flex list-none flex-col gap-0.5 p-0">
        {library.departments.map((department, index) => {
          const current = picked.kind === "department" && picked.id === department.id;
          return (
            <li key={department.id} className="flex items-center">
              <button type="button" aria-pressed={current} onClick={() => pick({ kind: "department", id: department.id })} className={rowStyle(current)}>
                <span className="min-w-0 flex-1">{department.name}</span>
                <span className="font-mono text-xs text-zinc-400">{counts.get(department.id) ?? 0}</span>
              </button>
              <Order name={department.name} first={index === 0} last={index === library.departments.length - 1} onMove={(by) => props.change((now) => reorderDepartment(now, department.id, by))} />
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function Everything(props: { on: boolean; onToggle: () => void }) {
  return (
    <section aria-label="Everything" className={PANEL}>
      <div className="flex items-center justify-between gap-2">
        <h2 className="m-0 text-lg font-semibold">Everything</h2>
        <button type="button" aria-pressed={props.on} onClick={props.onToggle} className={SMALL}>
          {props.on ? "Turn off" : "Turn on"}
        </button>
      </div>
      <p className="mt-2 mb-0 text-zinc-300">Plays every call on the system, including talkgroups that are not in a department. Turning on a scan list turns this off.</p>
      <p className="mt-2 mb-0 text-xs text-zinc-400">Never-listen talkgroups stay silent here too. Encrypted calls are labelled and never play.</p>
    </section>
  );
}

/** What the user's edits wait for: always in sight, so that Save is never looked for. */
function SaveBar(props: { store: ScannerStore }) {
  const { store } = props;
  const { text, alert, canSave, canCancel } = libraryState(store);
  return (
    <div className="sticky bottom-0 z-10 mt-auto border-t border-line bg-page/95 px-6 py-3">
      <div className="mx-auto flex max-w-[1440px] flex-wrap items-center justify-end gap-2.5">
        <span role="status" className={`mr-auto text-[13px] ${alert ? "font-semibold text-[#FBBF24]" : "text-zinc-400"}`}>
          {text}
        </span>
        <button type="button" disabled={!canCancel} onClick={store.discardLibrary} aria-label="Cancel changes" className={SECONDARY}>
          Cancel
        </button>
        <button type="button" disabled={!canSave} onClick={store.saveLibrary} className="rounded-[10px] border border-zinc-50 bg-zinc-50 px-5 py-[9px] font-semibold text-zinc-950 disabled:opacity-45">
          Save
        </button>
      </div>
    </div>
  );
}

export function LibraryScreen(props: { store: ScannerStore }) {
  const { store } = props;
  const { library, other, pick, showLibraryOf, editLibrary: change } = store;
  const rows = useRows(store);
  useEffect(() => () => showLibraryOf(null), [showLibraryOf]); // the next visit starts at the first list of the user's own
  const unsaved = store.libraryUnsaved;
  useEffect(() => {
    if (!unsaved) return;
    const ask = (event: BeforeUnloadEvent) => event.preventDefault(); // the browser asks before the tab closes
    window.addEventListener("beforeunload", ask);
    return () => window.removeEventListener("beforeunload", ask);
  }, [unsaved]);

  const first: Picked = library.lists[0] === undefined ? { kind: "everything" } : { kind: "list", id: library.lists[0].id };
  const picked = store.picked ?? first;
  const list: ScanList | undefined = picked.kind === "list" ? library.lists.find((other) => other.id === picked.id) : undefined;
  const department = picked.kind === "department" ? library.departments.find((other) => other.id === picked.id) : undefined;
  if (other !== null && other.stored === null) {
    return (
      <>
        <WhoseLibrary store={store} />
        <p role="status" className="mx-auto w-full max-w-[1440px] px-6 py-5 text-zinc-400">
          {other.state.at === "failed" ? `This library could not be read: ${other.state.reason}.` : "Loading…"}
        </p>
      </>
    );
  }
  return (
    <>
      <WhoseLibrary store={store} />
      <div className="mx-auto box-border flex w-full max-w-[1440px] flex-wrap items-start gap-5 px-6 py-5">
        <div className="flex max-w-[340px] min-w-0 flex-[1_1_280px] flex-col gap-3">
          <Lists store={store} picked={picked} pick={pick} change={change} />
          <NeverListen rows={rows} onListen={(talkgroup) => store.editNever(talkgroup, false)} />
          {other === null && <Backup store={store} change={change} />}
        </div>
        <main className="min-w-0 flex-[999_1_520px]">
          {list !== undefined && <ListEditor key={list.id} store={store} list={list} rows={rows} pick={pick} />}
          {department !== undefined && <DepartmentEditor key={department.id} department={department} library={library} rows={rows} change={change} pick={pick} />}
          {list === undefined && department === undefined && <Everything on={library.everything} onToggle={() => change((now) => ({ ...now, everything: !now.everything }))} />}
        </main>
        <div className="max-w-[360px] min-w-0 flex-[1_1_280px]">
          <Departments library={library} rows={rows} picked={picked} pick={pick} change={change} />
        </div>
      </div>
      <SaveBar store={store} />
    </>
  );
}
