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
};

/**
 * The server's sign-in configuration, or null when it needs none: an
 * engine or a LAN gateway answers 404, or a page for any address, so
 * anything but JSON of the right shape means no signing in. No answer at
 * all counts as that too: the connection then says what is wrong.
 */
export async function fetchAuthConfig(url: string, fetch: Fetch = globalThis.fetch): Promise<AuthConfig | null> {
  try {
    const response = await fetch(url, { cache: "no-store", signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
    return response.ok ? parseAuthConfig(await response.json()) : null;
  } catch {
    return null;
  }
}

function parseAuthConfig(value: unknown): AuthConfig | null {
  if (!isObject(value)) return null;
  const { issuer, client_id, resource } = value;
  if (!isText(issuer) || !isText(client_id) || !isText(resource)) return null;
  return { issuer, client_id, resource };
}

/** Whether `value` is a JSON object, whose fields are still unknown. */
export function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** Whether `value` is a string with something in it. */
export function isText(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}
