// Export the library to a file, and import one: a backup, and the way to
// another device where no profile holds the library (#260).

import { useRef, useState } from "react";

import { addCategories, exportLibrary, importLibrary } from "@trunker/client-core";
import type { Library } from "@trunker/client-core";

import { backupText } from "../../library/view.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { SMALL } from "../scanner/bits.tsx";
import { PANEL } from "./parts.tsx";

function download(name: string, text: string): void {
  const url = URL.createObjectURL(new Blob([text], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export function Backup(props: { store: ScannerStore; change: (change: (library: Library) => Library) => void }) {
  const { session } = props.store;
  const { scanner, systemName } = session;
  const file = useRef<HTMLInputElement>(null);
  const [said, say] = useState("");
  const [replaced, setReplaced] = useState<Library | null>(null);
  if (systemName === null) return null;
  const { about, problem } = backupText(session.profileStatus);
  const load = async (chosen: File) => {
    const read = importLibrary(await chosen.text(), systemName);
    if ("problem" in read) return say(read.problem);
    setReplaced(props.store.library);
    // The table may have categories the file has never seen.
    props.change(() => addCategories(read.library, scanner.talkgroups.values()));
    say(`Imported ${chosen.name}. Save to use it.`);
  };
  const undo = (library: Library) => {
    props.change(() => library);
    setReplaced(null);
    say("Your library is back as it was.");
  };
  return (
    <section aria-label="Backup" className={PANEL}>
      <h2 className="m-0 text-[15px] font-semibold">Backup</h2>
      <p className="mt-1 mb-2.5 text-xs text-zinc-400">{about}</p>
      {problem !== null && <p className="mt-0 mb-2.5 text-xs font-medium text-[#FBBF24]">{problem}</p>}
      <div className="flex flex-wrap items-center gap-2">
        <button type="button" onClick={() => download(`trunker-library-${systemName.replace(/[^\w-]+/g, "-")}.json`, exportLibrary(systemName, scanner.library))} className={SMALL}>
          Export
        </button>
        <button type="button" onClick={() => file.current?.click()} className={SMALL}>
          Import…
        </button>
        {replaced !== null && (
          <button type="button" onClick={() => undo(replaced)} className={SMALL}>
            Undo import
          </button>
        )}
        <input
          ref={file}
          type="file"
          accept=".json,application/json"
          aria-label="Library file to import"
          className="hidden"
          onChange={(event) => {
            const chosen = event.target.files?.[0];
            event.target.value = "";
            if (chosen !== undefined) void load(chosen);
          }}
        />
      </div>
      <p role="status" className="mt-2 mb-0 text-xs text-zinc-300 empty:hidden">
        {said}
      </p>
    </section>
  );
}
