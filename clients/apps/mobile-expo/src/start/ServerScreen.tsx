// The app's first screen: which server to use.

import { useState } from "react";

import { siteStore } from "../app-site.ts";
import { Button, Field, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";
import { StartPage } from "./StartPage.tsx";

export function ServerScreen(props: { address: string; error: string | null }) {
  const [address, setAddress] = useState(props.address);
  const [error, setError] = useState(props.error);
  const [busy, setBusy] = useState(false);
  const connect = async () => {
    setBusy(true);
    setError(null);
    try {
      await siteStore.connect(address);
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
      setBusy(false);
    }
  };
  return (
    <StartPage>
      <Say>Your scanner server's address</Say>
      <Field kind="url" label="Your scanner server's address" placeholder="https://" value={address} onChange={setAddress} onDone={() => void connect()} />
      {error !== null && (
        <Say colour={COLOUR.danger} accessibilityLiveRegion="assertive">
          {error}.
        </Say>
      )}
      <Button label={busy ? "Connecting" : "Connect"} look="strong" disabled={busy} onPress={() => void connect()} />
    </StartPage>
  );
}
