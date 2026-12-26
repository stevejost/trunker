// fetch over Capacitor's native HTTP, as @trunker/auth uses it.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { HttpOptions } from "@capacitor/core";
import { NotAGatewayError, fetchAuthConfig } from "@trunker/auth";

import { nativeFetch } from "../src/native-fetch.ts";

function server(status: number, data: unknown) {
  const asked: HttpOptions[] = [];
  const fetch = nativeFetch({
    request: async (options) => {
      asked.push(options);
      return { status, data, headers: {}, url: options.url };
    },
  });
  return { fetch, asked };
}

describe("nativeFetch", () => {
  it("gives the text back of an answer Capacitor parsed", async () => {
    const config = { issuer: "https://id.example", client_id: "app", resource: "https://scanner.example" };
    const { fetch, asked } = server(200, config);
    assert.deepEqual(await fetchAuthConfig("https://scanner.example/auth/config", fetch), config);
    assert.equal(asked[0]?.method, "GET");
    assert.equal("data" in (asked[0] ?? {}), false);
    assert.equal(await (await server(200, "<html>").fetch("https://a.example")).text(), "<html>");
  });

  it("says a missing configuration and a failing server apart", async () => {
    assert.equal(await fetchAuthConfig("https://scanner.example/auth/config", server(404, "").fetch), null);
    await assert.rejects(fetchAuthConfig("https://scanner.example/auth/config", server(503, "").fetch), /503/);
    await assert.rejects(fetchAuthConfig("https://scanner.example/auth/config", server(200, "<html>").fetch), NotAGatewayError);
  });

  it("sends a form as a string with its content type", async () => {
    const { fetch, asked } = server(200, {});
    await fetch("https://id.example/token", { method: "POST", body: new URLSearchParams({ code: "a b&c" }), redirect: "error" });
    assert.equal(asked[0]?.data, "code=a+b%26c");
    assert.equal(asked[0]?.headers?.["Content-Type"], "application/x-www-form-urlencoded");
    assert.equal(asked[0]?.disableRedirects, true);
    await assert.rejects(fetch("https://id.example/token", { method: "POST", body: "{}" }), /form bodies/);
  });

  it("fails on a redirect the caller refuses", async () => {
    await assert.rejects(server(302, "").fetch("https://id.example/token", { redirect: "error" }), /redirected/);
  });

  it("answers without a body where there may be none", async () => {
    const response = await server(204, "").fetch("https://id.example/revoke");
    assert.equal(response.status, 204);
    assert.equal(response.body, null);
  });

  it("gives up when the signal aborts, before and during the request", async () => {
    const never = nativeFetch({ request: () => new Promise(() => {}) });
    await assert.rejects(never("https://a.example", { signal: AbortSignal.timeout(5) }), { name: "TimeoutError" });
    await assert.rejects(never("https://a.example", { signal: AbortSignal.abort(new Error("gone")) }), /gone/);
  });
});
