// The app's first screen: which server to use. In the sign-in panel's
// style, which usually follows it.

import { useState } from "react";
import type { FormEvent } from "react";

import { Panel } from "@trunker/scanner-web/components/ui.tsx";

/** `connect` rejects, in words for the user, when the address will not do. */
export function ServerScreen(props: { address: string; error: string | null; connect: (address: string) => Promise<void> }) {
  const [address, setAddress] = useState(props.address);
  const [error, setError] = useState(props.error);
  const [busy, setBusy] = useState(false);
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await props.connect(address);
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
      setBusy(false);
    }
  };
  return (
    <main className="mx-auto max-w-[420px] px-6 py-20">
      <Panel label="Server">
        <h1 className="m-0 mb-2 text-lg font-bold tracking-tight">trunker</h1>
        <form onSubmit={(event) => void submit(event)}>
          <label htmlFor="server" className="mb-2 block text-zinc-300">
            Your scanner server's address
          </label>
          <input
            id="server"
            type="text"
            inputMode="url"
            autoCapitalize="none"
            autoCorrect="off"
            spellCheck={false}
            placeholder="https://"
            value={address}
            onChange={(event) => setAddress(event.target.value)}
            className="mb-4 box-border w-full rounded-[10px] border border-edge bg-inset px-3 py-2 text-zinc-100"
          />
          {error !== null && (
            <p role="alert" className="m-0 mb-4 text-[#FCA5A5]">
              {error}.
            </p>
          )}
          <button type="submit" disabled={busy} className="rounded-[10px] border-0 bg-zinc-50 px-4 py-2 font-bold text-zinc-950 hover:bg-white">
            {busy ? "Connecting" : "Connect"}
          </button>
        </form>
      </Panel>
    </main>
  );
}
