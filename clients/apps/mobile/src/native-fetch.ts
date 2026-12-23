// @trunker/auth's `fetch` over Capacitor's native HTTP. The page's origin
// is the app's own (https://localhost, on iOS capacitor://localhost), so the WebView's fetch could read a
// server's answer only if it allowed foreign origins; native requests have
// no such rule. Only signing in uses this, not the app's other traffic.

import type { HttpOptions, HttpResponse } from "@capacitor/core";
import { REQUEST_TIMEOUT_MS } from "@trunker/auth";
import type { Fetch } from "@trunker/auth";

/** The part of CapacitorHttp used here. */
export type NativeHttp = { request(options: HttpOptions): Promise<HttpResponse> };

/** Statuses whose Response may have no body (Fetch standard, "null body status"). */
const NO_BODY: readonly number[] = [204, 205, 304];

/** `fetch` with what @trunker/auth asks of it: method, form body, `redirect` and `signal`. */
export function nativeFetch(http: NativeHttp): Fetch {
  return async (url, init = {}) => {
    const { method = "GET", body, redirect, signal } = init;
    if (body !== undefined && !(body instanceof URLSearchParams)) throw new TypeError("only form bodies are supported");
    signal?.throwIfAborted();
    const response = await orAborted(signal, http.request({
      url,
      method,
      headers: { Accept: "application/json", ...(body === undefined ? {} : { "Content-Type": "application/x-www-form-urlencoded" }) },
      ...(body === undefined ? {} : { data: body.toString() }),
      disableRedirects: redirect === "error",
      connectTimeout: REQUEST_TIMEOUT_MS,
      readTimeout: REQUEST_TIMEOUT_MS,
    }));
    const { status, data } = response;
    if (redirect === "error" && status >= 300 && status < 400) throw new TypeError("the server redirected");
    // Capacitor parses JSON answers; the caller expects the text.
    const text = typeof data === "string" ? data : JSON.stringify(data);
    return new Response(NO_BODY.includes(status) ? null : text, { status });
  };
}

/** `promise`, or a rejection as soon as `signal` aborts. The native request then runs into its own timeout. */
function orAborted<T>(signal: AbortSignal | null | undefined, promise: Promise<T>): Promise<T> {
  if (!signal) return promise;
  return new Promise((resolve, reject) => {
    const abort = () => reject(signal.reason as Error);
    signal.addEventListener("abort", abort, { once: true });
    promise.then(resolve, reject).finally(() => signal.removeEventListener("abort", abort));
  });
}
