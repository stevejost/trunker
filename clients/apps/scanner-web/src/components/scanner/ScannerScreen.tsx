// The scanner screen, laid out as the desktop v2 board: what you listen to
// on the left, Now playing and Recent calls in the middle, Active now on
// the right; the emergency, audio and connection strips under the header.

import { useEffect, useRef, useState } from "react";

import type { Role } from "../../role.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { ActiveCalls, RecentCalls } from "./Calls.tsx";
import { AudioGate, ConnectionBanner, EmergencyBanner } from "./Banners.tsx";
import { NowPlaying } from "./NowPlaying.tsx";
import { SidePanels } from "./SidePanels.tsx";

/** How long a toast stays, in ms. */
const TOAST_MS = 6_000;

/** A message under the controls that goes away by itself. */
function useToast(): [string, (text: string) => void] {
  const [toast, setToast] = useState("");
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => {
    if (timer.current !== null) clearTimeout(timer.current);
  }, []);
  const say = (text: string) => {
    setToast(text);
    if (timer.current !== null) clearTimeout(timer.current);
    timer.current = setTimeout(() => setToast(""), TOAST_MS);
  };
  return [toast, say];
}

export function ScannerScreen(props: { store: ScannerStore; role: Role }) {
  const { store, role } = props;
  const [toast, say] = useToast();
  return (
    <>
      <EmergencyBanner store={store} say={say} />
      <AudioGate store={store} />
      <ConnectionBanner store={store} />
      <div className="mx-auto box-border flex w-full max-w-[1440px] flex-wrap items-start gap-5 px-6 py-5">
        <SidePanels store={store} />
        <main className="flex min-w-0 flex-[999_1_560px] flex-col gap-5">
          <NowPlaying store={store} role={role} toast={toast} say={say} />
          <RecentCalls store={store} role={role} />
        </main>
        <aside aria-label="Calls on the air" className="sticky top-5 max-w-[380px] min-w-0 flex-[1_1_300px]">
          <ActiveCalls store={store} say={say} />
        </aside>
      </div>
    </>
  );
}
