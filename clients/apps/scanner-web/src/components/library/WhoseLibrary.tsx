// Whose library the Library screen shows: an admin may pick another user of
// the server, give them a name, and edit theirs as their own.

import { useState } from "react";

import { userLabel } from "../../library/view.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { SMALL } from "../scanner/bits.tsx";

const FIELD = "rounded-lg border border-edge bg-inset px-2.5 py-1.5 text-zinc-100";

/** What the Save bar says and offers. */
export function libraryState(store: ScannerStore): { text: string; alert: boolean; canSave: boolean; canCancel: boolean } {
  const { draft, other } = store;
  if (other?.state.at === "saving") return { text: "Saving…", alert: false, canSave: false, canCancel: false };
  if (other?.state.at === "failed") return { text: `Not saved: ${other.state.reason}`, alert: true, canSave: true, canCancel: true };
  if (draft !== null) return { text: "Not saved yet", alert: true, canSave: true, canCancel: true };
  return { text: "No unsaved changes", alert: false, canSave: false, canCancel: false };
}

function Name(props: { store: ScannerStore; user: string; name: string }) {
  const [name, setName] = useState(props.name);
  const { nameProblem } = props.store.session.others;
  return (
    <form
      className="flex flex-wrap items-center gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        props.store.nameUser(props.user, name.trim());
      }}
    >
      <label className="flex items-center gap-2 text-zinc-400">
        Name
        <input value={name} maxLength={40} placeholder="Only admins see it" onChange={(event) => setName(event.target.value)} className={FIELD} />
      </label>
      <button type="submit" disabled={name.trim() === props.name} className={SMALL}>
        Set name
      </button>
      {nameProblem !== null && <span className="text-xs text-[#FBBF24]">Not named: {nameProblem}</span>}
    </form>
  );
}

/** Nothing for a user who is no admin, or the only one. */
export function WhoseLibrary(props: { store: ScannerStore }) {
  const { store } = props;
  const { other } = store;
  const { users } = store.session.others;
  if (users === null || users.length === 0) return null;
  const open = other === null ? undefined : users.find((user) => user.user === other.user);
  const choose = (user: string) => {
    if (store.libraryUnsaved && !window.confirm("Open another library without saving? Your changes will be lost.")) return;
    store.showLibraryOf(user === "" ? null : user);
  };
  return (
    <section aria-label="Whose library" className={`border-b px-6 py-2.5 ${other === null ? "border-line" : "border-[#92400E] bg-[#1C1407]"}`}>
      <div className="mx-auto flex max-w-[1440px] flex-wrap items-center gap-x-5 gap-y-2 text-[13px]">
        <label className="flex items-center gap-2 text-zinc-400">
          Whose library
          <select value={other?.user ?? ""} onChange={(event) => choose(event.target.value)} className={FIELD}>
            <option value="">Mine</option>
            {users.map((user) => (
              <option key={user.user} value={user.user}>
                {userLabel(user)}
              </option>
            ))}
          </select>
        </label>
        {open !== undefined && <Name key={`${open.user} ${open.name ?? ""}`} store={store} user={open.user} name={open.name ?? ""} />}
        {open !== undefined && <span className="font-medium text-[#FBBF24]">You are editing {userLabel(open)}'s library. Saving changes what they hear.</span>}
      </div>
    </section>
  );
}
