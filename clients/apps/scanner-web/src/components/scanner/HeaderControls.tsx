// The scanner's parts of the header: the system pill with the connection,
// mute and volume, and the account: the role, and Sign out when signed in.

import { ROLE_LABEL } from "../../role.ts";
import type { Role } from "../../role.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import type { SignIn } from "../../sign-in.ts";
import { SystemPill } from "../Header.tsx";

/** The pill: status dot, the system's name, and Live or where the connection is. */
export function ScannerPill(props: { store: ScannerStore }) {
  const { store } = props;
  const status = store.status;
  let word: string;
  let dot = "bg-zinc-400";
  if (status.state === "open") {
    word = "Live";
    dot = "bg-green-400";
  } else if (status.state === "waiting") {
    const seconds = Math.max(0, Math.ceil(((store.retryAt ?? store.now()) - store.now()) / 1000));
    word = `Reconnecting in ${seconds} s`;
    dot = "bg-red-400";
  } else if (status.state === "connecting") {
    word = "Connecting";
  } else {
    word = "Offline";
  }
  return (
    <SystemPill dot={dot} pulse={status.state === "open"}>
      <span className="font-semibold">{store.session.systemName ?? "trunker"}</span>
      {/* Only the state is announced; the countdown beside it is not. */}
      <span className="text-zinc-400" role="status" aria-live="polite">
        {status.state === "waiting" ? (
          <>
            Reconnecting<span aria-hidden="true">{word.slice("Reconnecting".length)}</span>
          </>
        ) : (
          word
        )}
      </span>
    </SystemPill>
  );
}

export function ScannerHeaderControls(props: { store: ScannerStore; role: Role; signIn: SignIn | null }) {
  const { store, signIn } = props;
  const { muted, volume } = store.session.scanner.settings;
  return (
    <>
      <div className="flex items-center gap-2.5">
        <button
          type="button"
          onClick={() => store.toggleMuted()}
          aria-pressed={muted}
          aria-label="Mute all audio"
          className={`grid h-10 w-10 place-items-center rounded-[10px] border border-line bg-panel ${muted ? "text-[#FCA5A5]" : "text-zinc-100"}`}
        >
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" />
            <path d={muted ? "M23 9l-6 6M17 9l6 6" : "M15.5 8.5a5 5 0 0 1 0 7M19 5a10 10 0 0 1 0 14"} />
          </svg>
        </button>
        <label htmlFor="volume" className="text-xs text-zinc-400">
          Volume
        </label>
        <input
          id="volume"
          type="range"
          min={0}
          max={100}
          step={1}
          value={Math.round(volume * 100)}
          onChange={(event) => store.setVolume(Number(event.target.value) / 100)}
          className="w-[110px] accent-zinc-50"
        />
      </div>
      <span className="flex items-center gap-2.5 rounded-full border border-line bg-panel py-[5px] pr-3 pl-[5px]" title={signIn === null ? "No sign-in on the LAN: this receiver's owner" : undefined}>
        <span className="grid h-[30px] w-[30px] place-items-center rounded-full bg-edge" aria-hidden="true">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
            <circle cx="12" cy="8" r="4" />
            <path d="M4 21a8 8 0 0 1 16 0" />
          </svg>
        </span>
        <span className="text-left leading-tight">
          <span className="block font-semibold">{signIn === null ? "This receiver" : "Signed in"}</span>
          <span className="block text-xs text-zinc-400">{ROLE_LABEL[props.role]}</span>
        </span>
        {signIn !== null && (
          <button type="button" onClick={() => void signIn.signOut()} className="rounded-lg border border-edge bg-line px-3 py-1.5 text-xs font-semibold text-zinc-100">
            Sign out
          </button>
        )}
      </span>
    </>
  );
}
