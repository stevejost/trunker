// Signing in from the app: which links are an answer, the secret store,
// and a whole sign-in through @trunker/auth.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, it } from "node:test";

import { AuthClient } from "@trunker/auth";

import { appAuth, signInAnswer } from "../src/app-auth.ts";
import { nativeFetch } from "../src/native-fetch.ts";

const REDIRECT = "com.example.trunker.dev://signed-in";

function fakeNative() {
  const secrets = new Map<string, string>();
  const opened: string[] = [];
  return {
    secrets,
    opened,
    openSignIn: async ({ url }: { url: string }) => void opened.push(url),
    secretGet: async ({ key }: { key: string }) => ({ value: secrets.get(key) ?? null }),
    secretSet: async ({ key, value }: { key: string; value: string }) => void secrets.set(key, value),
    secretRemove: async ({ key }: { key: string }) => void secrets.delete(key),
  };
}

describe("signInAnswer", () => {
  it("takes the provider's answer at the exact address only", () => {
    const answer = `${REDIRECT}?code=c&state=s`;
    assert.equal(signInAnswer(answer, REDIRECT), answer);
    assert.equal(signInAnswer(`${REDIRECT}?error=access_denied&state=s`, REDIRECT), `${REDIRECT}?error=access_denied&state=s`);
    for (const other of [null, REDIRECT, `${REDIRECT}?code=c`, `${REDIRECT}/x?code=c&state=s`, "com.example.trunker.dev://other?code=c&state=s", "https://a.example/signed-in?code=c&state=s"]) {
      assert.equal(signInAnswer(other, REDIRECT), null, String(other));
    }
  });
});

describe("appAuth", () => {
  it("signs in through the system browser and keeps the tokens in the secret store", async () => {
    const native = fakeNative();
    const fetch = nativeFetch({
      request: async ({ url, data }) => {
        const answer = url.endsWith("/token")
          ? { access_token: "access", token_type: "bearer", refresh_token: "refresh", expires_in: 60, sent: new URLSearchParams(String(data)).get("redirect_uri") }
          : { issuer: "https://id.example", authorization_endpoint: "https://id.example/authorize", token_endpoint: "https://id.example/token" };
        if (url.endsWith("/token")) assert.equal(answer.sent, REDIRECT);
        return { status: 200, data: answer, headers: {}, url };
      },
    });
    const config = { issuer: "https://id.example", client_id: "app", resource: "https://scanner.example" };
    const client = () => new AuthClient({ server: "https://scanner.example", config, platform: appAuth(native, REDIRECT), fetch });
    await client().signIn("#/library");
    const asked = new URL(native.opened[0] ?? "").searchParams;
    assert.equal(asked.get("redirect_uri"), REDIRECT);
    // A new client, as after Android ended the app behind the browser.
    const restarted = client();
    assert.equal(await restarted.completeSignIn(`${REDIRECT}?code=c&state=${asked.get("state")}`), "#/library");
    assert.equal((await restarted.token())?.token, "access");
    assert.match([...native.secrets.values()].join(), /refresh/);
    await restarted.signOut();
    assert.equal(native.secrets.size, 0);
  });

  it("is signed out while the Keystore fails", async () => {
    const native = { ...fakeNative(), secretGet: () => Promise.reject(new Error("keystore")) };
    assert.equal(await appAuth(native, REDIRECT).storage.get("k"), null);
  });
});

describe("the Android manifest", () => {
  it("declares every configuration change: one left out restarts the activity, which ends the sound", () => {
    const manifest = readFileSync(new URL("../android/app/src/main/AndroidManifest.xml", import.meta.url), "utf8");
    const declared = /android:configChanges="([^"]*)"/.exec(manifest)?.[1]?.split("|").sort();
    // attrs_manifest.xml of platform 37, without mcc and mnc, which restart nothing since Android 8, and resourcesUnused, not for apps.
    assert.deepEqual(declared, [
      "assetsPaths", "colorMode", "density", "fontScale", "fontWeightAdjustment", "grammaticalGender", "keyboard", "keyboardHidden", "layoutDirection", "locale",
      "navigation", "orientation", "screenLayout", "screenSize", "smallestScreenSize", "touchscreen", "uiMode",
    ]);
  });
});

describe("the iOS project", () => {
  it("answers at Android's redirect URI, the only one registered", () => {
    const project = readFileSync(new URL("../ios/App/App.xcodeproj/project.pbxproj", import.meta.url), "utf8");
    const ids = [...project.matchAll(/PRODUCT_BUNDLE_IDENTIFIER = "([^"]*)"/g)].map(([, id]) => id ?? "").filter((id) => !id.endsWith(".tests"));
    const { appId } = JSON.parse(readFileSync(new URL("../capacitor.config.json", import.meta.url), "utf8")) as { appId: string };
    assert.equal(ids.length, 2); // Debug and Release
    // build.gradle and TrunkerPlugin.swift each make the URI's scheme this way.
    for (const id of ids) assert.equal(id.replaceAll("-", "."), appId.replaceAll("_", "."));
  });
});

describe("the Capacitor configuration", () => {
  it("logs nothing: a debug build would write each plugin call to the system log, tokens included", () => {
    const config = JSON.parse(readFileSync(new URL("../capacitor.config.json", import.meta.url), "utf8")) as { loggingBehavior?: string };
    assert.equal(config.loggingBehavior, "none");
  });
});
