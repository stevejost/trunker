// Why playing stopped, and the log behind it (diagnostics.ts).

import { useEffect, useState } from "react";

import { Panel } from "@trunker/scanner-web/components/ui.tsx";

import { parseLog, verdict } from "../diagnostics.ts";
import { isIos } from "../native.ts";
import type { TrunkerNative } from "../native.ts";

const BUTTON = "rounded-lg border border-edge bg-line px-3 py-1.5 text-xs font-semibold text-zinc-100";

export function DiagnosticsPanel(props: { native: TrunkerNative }) {
  const { native } = props;
  const [log, setLog] = useState("");
  const read = async () => setLog((await native.readDiagnostics()).log);
  useEffect(() => void read(), []);
  return (
    <Panel label="Diagnostics">
      <p className="m-0 mb-3 text-zinc-300">{verdict(parseLog(log), isIos)}</p>
      <div className="mb-3 flex flex-wrap gap-2">
        <button type="button" onClick={() => void read()} className={BUTTON}>
          Refresh
        </button>
        <button type="button" onClick={() => void native.shareDiagnostics()} className={BUTTON}>
          Share
        </button>
        <button type="button" onClick={() => void native.clearDiagnostics().then(read)} className={BUTTON}>
          Clear
        </button>
        {!isIos && (
          <button type="button" onClick={() => void native.askBatteryExemption()} className={BUTTON}>
            Allow unrestricted battery use
          </button>
        )}
      </div>
      <pre className="m-0 max-h-80 overflow-auto rounded-[10px] border border-line bg-inset p-3 font-mono text-xs text-zinc-400">{log === "" ? "The log is empty." : log}</pre>
    </Panel>
  );
}
