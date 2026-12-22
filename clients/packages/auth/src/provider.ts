// The OpenID provider: its discovery document and its token and revocation
// endpoints, for a public client. Errors never carry a token, a code or
// the provider's free text.

import { REQUEST_TIMEOUT_MS, isObject, isText } from "./config.ts";
import type { AuthConfig, Fetch } from "./config.ts";

/** The parts of the discovery document used here. */
export type Provider = {
  authorizationEndpoint: string;
  tokenEndpoint: string;
  revocationEndpoint: string | null;
  /** Whether every authorization response names its issuer (RFC 9207 §3). */
  sendsIssuer: boolean;
  /** Whether `offline_access` may be asked for: listed, or no list given. */
  offlineAccess: boolean;
};

/** What the token endpoint granted. */
export type Grant = {
  accessToken: string;
  /** The access token's lifetime in ms; null when the provider did not say. */
  lifetimeMs: number | null;
  /** Null when there is none, or, on a refresh, when the old one stays good. */
  refreshToken: string | null;
};

/**
 * The provider refused the grant itself (RFC 6749 §5.2), so trying again
 * will not help; any other failure is a plain `Error` and may pass.
 */
export class GrantRefused extends Error {}

/** Read the provider's discovery document (OpenID Connect Discovery 1.0 §4). */
export async function discover(config: AuthConfig, fetch: Fetch): Promise<Provider> {
  const issuer = secureUrl(config.issuer, "issuer").replace(/\/$/, "");
  const response = await fetch(`${issuer}/.well-known/openid-configuration`, { signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
  const metadata: unknown = response.ok ? await response.json() : null;
  if (!isObject(metadata)) throw new Error(`the sign-in provider's configuration could not be read (status ${response.status})`);
  // §4.3: exactly the issuer asked for, or this is another provider's document.
  if (metadata["issuer"] !== config.issuer) throw new Error("the sign-in provider's configuration names another issuer");
  const scopes = metadata["scopes_supported"];
  const revocation = metadata["revocation_endpoint"];
  return {
    authorizationEndpoint: secureUrl(metadata["authorization_endpoint"], "authorization endpoint"),
    tokenEndpoint: secureUrl(metadata["token_endpoint"], "token endpoint"),
    revocationEndpoint: revocation === undefined ? null : secureUrl(revocation, "revocation endpoint"),
    sendsIssuer: metadata["authorization_response_iss_parameter_supported"] === true,
    offlineAccess: !Array.isArray(scopes) || scopes.includes("offline_access"),
  };
}

/** Ask the token endpoint for a grant (RFC 6749 §4.1.3 and §6). */
export async function requestGrant(provider: Provider, form: Record<string, string>, fetch: Fetch): Promise<Grant> {
  const response = await post(provider.tokenEndpoint, form, fetch);
  const body: unknown = await response.json().catch(() => null);
  if (!response.ok) {
    const code = isObject(body) && isText(body["error"]) ? body["error"] : null;
    const message = `the sign-in provider refused (${code ?? `status ${response.status}`})`;
    // §5.2 gives an OAuth error status 400, or 401 for the client's own.
    throw code !== null && (response.status === 400 || response.status === 401) ? new GrantRefused(message) : new Error(message);
  }
  if (!isObject(body) || !isText(body["access_token"]) || String(body["token_type"]).toLowerCase() !== "bearer") {
    throw new Error("the sign-in provider's answer has no bearer token");
  }
  const seconds = body["expires_in"];
  const refreshToken = body["refresh_token"];
  return {
    accessToken: body["access_token"],
    lifetimeMs: typeof seconds === "number" && seconds > 0 ? seconds * 1000 : null,
    refreshToken: isText(refreshToken) ? refreshToken : null,
  };
}

/** Revoke a refresh token (RFC 7009 §2.1), when the provider can. */
export async function revoke(provider: Provider, clientId: string, refreshToken: string, fetch: Fetch): Promise<void> {
  if (provider.revocationEndpoint === null) return;
  await post(provider.revocationEndpoint, { token: refreshToken, token_type_hint: "refresh_token", client_id: clientId }, fetch);
}

function post(url: string, form: Record<string, string>, fetch: Fetch): Promise<Response> {
  return fetch(url, {
    method: "POST",
    body: new URLSearchParams(form),
    credentials: "omit",
    cache: "no-store",
    redirect: "error",
    signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS),
  });
}

/** `value` when it is an https URL, or http on this machine (a provider under development). */
function secureUrl(value: unknown, name: string): string {
  const url = isText(value) && URL.canParse(value) ? new URL(value) : null;
  const local = url !== null && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if (!isText(value) || url === null || (url.protocol !== "https:" && !(url.protocol === "http:" && local))) {
    throw new Error(`the sign-in provider's ${name} is not an https address`);
  }
  return value;
}
