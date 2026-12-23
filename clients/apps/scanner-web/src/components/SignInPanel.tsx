// What stands in for the screens while the user is signed out of a gateway
// that needs signing in (#204): why, and one button.

import { useState } from "react";

import type { SignIn } from "../sign-in.ts";
import { Panel } from "./ui.tsx";

export function SignInPanel(props: { signIn: SignIn; reason: string | null }) {
  const { signIn, reason } = props;
  const [message, setMessage] = useState(() => signIn.message(reason));
  const [starting, setStarting] = useState(false);
  const start = async () => {
    setStarting(true);
    if (!(await signIn.start(window.location.hash))) setMessage(signIn.message(reason));
    setStarting(false);
  };
  return (
    <main className="mx-auto max-w-[420px] px-6 py-20">
      <Panel label="Sign in">
        <h1 className="m-0 mb-2 text-lg font-bold tracking-tight">trunker</h1>
        <p role="status" className="m-0 mb-4 text-zinc-300">
          {message}
        </p>
        <button type="button" disabled={starting} onClick={() => void start()} className="rounded-[10px] border-0 bg-zinc-50 px-4 py-2 font-bold text-zinc-950 hover:bg-white disabled:opacity-50">
          Sign in
        </button>
      </Panel>
    </main>
  );
}
