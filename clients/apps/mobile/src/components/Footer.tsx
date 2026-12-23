// Under every screen of the app, and only there: what a browser has in its
// address bar and developer tools.

import { useState } from "react";

import type { TrunkerNative } from "../native.ts";
import { DiagnosticsPanel } from "./DiagnosticsPanel.tsx";

const LINK = "rounded-lg border-0 bg-transparent px-3 py-2 text-xs font-medium text-zinc-400 hover:text-zinc-50";

export function Footer(props: { native: TrunkerNative; changeServer: () => Promise<void> }) {
  const [open, setOpen] = useState(false);
  return (
    <footer className="mx-auto max-w-[1440px] px-6 pb-5">
      <button type="button" aria-expanded={open} onClick={() => setOpen(!open)} className={LINK}>
        Diagnostics
      </button>
      <button type="button" onClick={() => void props.changeServer()} className={LINK}>
        Change server
      </button>
      {open && <DiagnosticsPanel native={props.native} />}
    </footer>
  );
}
