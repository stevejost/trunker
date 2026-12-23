// Change server: what it does and in which order, and when it does nothing.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { REVOKE_WAIT_MS, changeServer } from "../src/change-server.ts";
import type { ChangeServerParts } from "../src/change-server.ts";

function rig(change: Partial<ChangeServerParts> = {}) {
  const done: string[] = [];
  const step = (name: string) => async () => void done.push(name);
  const native = {
    stopPlayback: async ({ why }: { why: string }) => void done.push(`stop: ${why}`),
    secretClear: step("secrets"),
  };
  const signIn = {
    signOut: async () => {
      done.push("sign out");
      return true;
    },
  };
  const parts: ChangeServerParts = {
    app: { signIn, revoked: step("revoked") },
    native,
    confirm: () => true,
    alert: (message) => done.push(message),
    forgetNativeSignIn: step("native sign-in"),
    forgetServer: () => done.push("server"),
    reload: () => done.push("reload"),
    wait: () => new Promise(() => {}), // for ever
    ...change,
  };
  return { done, parts, native };
}

const ALL = ["sign out", "stop: server changed", "secrets", "server"];

describe("changeServer", () => {
  it("signs out, forgets everything, and reloads once the sign-in is revoked", async () => {
    const { done, parts } = rig();
    await changeServer(parts);
    assert.deepEqual(done, [...ALL, "revoked", "reload"]);
  });

  it("does not wait for a provider that does not answer longer than its limit", async () => {
    const { done, parts } = rig({
      wait: async (ms) => {
        assert.equal(ms, REVOKE_WAIT_MS);
        done.push("waited");
      },
    });
    await changeServer({ ...parts, app: { signIn: parts.app?.signIn ?? null, revoked: () => new Promise(() => {}) } });
    assert.deepEqual(done, [...ALL, "waited", "reload"]);
  });

  it("needs no sign-in, and no running app", async () => {
    for (const app of [null, { signIn: null, revoked: async () => {} }]) {
      const { done, parts } = rig({ app });
      await changeServer(parts);
      assert.deepEqual(done, [...(app === null ? ["native sign-in"] : []), ...ALL.slice(1), "reload"]);
    }
  });

  it("changes nothing when the user declines, at the question or with unsaved edits", async () => {
    const declined = rig({ confirm: () => false });
    await changeServer(declined.parts);
    assert.deepEqual(declined.done, []);
    const unsaved = rig({ app: { signIn: { signOut: async () => false }, revoked: async () => {} } });
    await changeServer(unsaved.parts);
    assert.deepEqual(unsaved.done, []);
  });

  it("keeps the server, and says so, when the secure storage fails", async () => {
    const fail = () => Promise.reject(new Error("The phone's secure storage failed"));
    const { done, parts, native } = rig();
    await changeServer({ ...parts, native: { ...native, secretClear: fail } });
    assert.deepEqual(done, ["sign out", "stop: server changed", "The server was not changed: The phone's secure storage failed"]);
    const early = rig({ app: { signIn: { signOut: fail }, revoked: async () => {} } });
    await changeServer(early.parts);
    assert.deepEqual(early.done, ["The server was not changed: The phone's secure storage failed"]);
  });
});
