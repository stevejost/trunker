// What the server says about signing in: `GET /auth/config` (design doc,
// "Signing in to a gateway").

/** Where the server's sign-in configuration is. */
export const AUTH_CONFIG_PATH = "/auth/config";

/** Longest wait for any answer, from the server or the provider, in ms. */
export const REQUEST_TIMEOUT_MS = 10_000;

/** The part of `fetch` used here. */
export type Fetch = (url: string, init?: RequestInit) => Promise<Response>;

/** How to sign in to the server; the names are the contract's. */
export type AuthConfig = {
  /** The provider's issuer identifier, an https URL. */
  issuer: string;
  /** This public client's ID at the provider. */
  client_id: string;
  /** The gateway's URL, which its access tokens must name as their audience. */
  resource: string;
  /** The Clerk JWT template that apps signing in with Clerk's native SDK get their tokens from; absent when the server takes none. */
  token_template?: string;
};

/** Something answered, but not a trunker server: a proxy's error page or a captive portal, say. */
export class NotAGatewayError extends Error {
  constructor() {
    super("This server did not answer as a trunker gateway");
  }
}

/**
 * The server's sign-in configuration, or null when it needs none, which
 * only a 404 says: an engine's answer, or a gateway's without sign-in.
 * Rejects when the server did not say: it cannot be reached, it (or a
 * proxy before it) answers with another error, or with something that is
 * no configuration (`NotAGatewayError`). Ask again then.
 */
export async function fetchAuthConfig(url: string, fetch: Fetch = globalThis.fetch): Promise<AuthConfig | null> {
  const response = await fetch(url, { cache: "no-store", signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(`the server did not say how to sign in (status ${response.status})`);
  const config = parseAuthConfig(parseJson(await response.text()));
  if (config === null) throw new NotAGatewayError();
  return config;
}

function parseAuthConfig(value: unknown): AuthConfig | null {
  if (!isObject(value)) return null;
  const { issuer, client_id, resource, token_template } = value;
  if (!isText(issuer) || !isText(client_id) || !isText(resource)) return null;
  return { issuer, client_id, resource, ...(isText(token_template) ? { token_template } : {}) };
}

/** `text` as JSON; null when there is none or it is not JSON. */
export function parseJson(text: string | null): unknown {
  if (text === null) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/** Whether `value` is a JSON object, whose fields are still unknown. */
export function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** Whether `value` is a string with something in it. */
export function isText(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}
