// An OpenID provider and a platform, in memory. The provider checks what a
// real one checks (the PKCE verifier, the redirect URI, single use of codes
// and refresh tokens) and records every request. No real token appears.

import { codeChallenge } from "../src/pkce.ts";
import { AuthClient } from "../src/index.ts";
import type { AuthConfig, AuthPlatform, AuthStorage } from "../src/index.ts";

export const CONFIG: AuthConfig = { issuer: "https://id.example", client_id: "scanner", resource: "https://scanner.example" };
export const SERVER = "https://scanner.example";
export const REDIRECT_URI = "https://scanner.example/app/";
export const LIFETIME_S = 3600;

export class FakeStorage implements AuthStorage {
  readonly values = new Map<string, string>();
  async get(key: string): Promise<string | null> {
    return this.values.get(key) ?? null;
  }
  async set(key: string, value: string): Promise<void> {
    this.values.set(key, value);
  }
  async remove(key: string): Promise<void> {
    this.values.delete(key);
  }
}

type TokenAnswer = { status: number; body: unknown };

export class FakeProvider {
  metadata: Record<string, unknown> = {
    issuer: CONFIG.issuer,
    authorization_endpoint: `${CONFIG.issuer}/authorize`,
    token_endpoint: `${CONFIG.issuer}/token`,
    revocation_endpoint: `${CONFIG.issuer}/revoke`,
  };
  /** Whether a refresh gives a new refresh token and spends the old one. */
  rotates = true;
  /** Whether it gives refresh tokens at all. */
  offline = true;
  /** Set to answer the token endpoint with this instead. */
  answer: TokenAnswer | null = null;
  /** The next access tokens; made up when there is none. */
  readonly accessTokens: string[] = [];
  /** Every form posted, by path. */
  readonly posted: { path: string; form: Record<string, string> }[] = [];
  readonly fetched: string[] = [];
  #issued = 0;
  #refreshToken = "";
  #code: { code: string; challenge: string; redirectUri: string } | null = null;

  readonly fetch = async (url: string, init?: RequestInit): Promise<Response> => {
    this.fetched.push(url);
    const { pathname } = new URL(url);
    if (init?.method !== "POST") return Response.json(pathname === "/.well-known/openid-configuration" ? this.metadata : null);
    const form = Object.fromEntries(init.body as URLSearchParams);
    this.posted.push({ path: pathname, form });
    if (pathname === "/revoke") return new Response(null);
    const { status, body } = this.answer ?? (await this.#token(form));
    return Response.json(body, { status });
  };

  /** The user signs in at `authorizationUrl`: where the provider sends them. */
  approve(authorizationUrl: string, extra: Record<string, string> = {}): string {
    const asked = new URL(authorizationUrl).searchParams;
    const code = `code-${(this.#issued += 1)}`;
    const redirectUri = asked.get("redirect_uri") ?? "";
    this.#code = { code, challenge: asked.get("code_challenge") ?? "", redirectUri };
    return callback(redirectUri, { code, state: asked.get("state") ?? "", ...extra });
  }

  async #token(form: Record<string, string>): Promise<TokenAnswer> {
    const refused = { status: 400, body: { error: "invalid_grant" } };
    if (form["grant_type"] === "authorization_code") {
      const code = this.#code;
      this.#code = null;
      if (code === null || form["code"] !== code.code || form["redirect_uri"] !== code.redirectUri) return refused;
      if ((await codeChallenge(form["code_verifier"] ?? "")) !== code.challenge) return refused;
      this.#refreshToken = `refresh-${(this.#issued += 1)}`;
      return this.#grant(this.offline);
    }
    if (form["refresh_token"] !== this.#refreshToken) return refused;
    if (this.rotates) this.#refreshToken = `refresh-${(this.#issued += 1)}`;
    return this.#grant(this.rotates);
  }

  #grant(withRefreshToken: boolean): TokenAnswer {
    const body = { access_token: this.accessTokens.shift() ?? `access-${(this.#issued += 1)}`, token_type: "Bearer", expires_in: LIFETIME_S };
    return { status: 200, body: withRefreshToken ? { ...body, refresh_token: this.#refreshToken } : body };
  }
}

export function callback(redirectUri: string, parameters: Record<string, string>): string {
  return `${redirectUri}?${new URLSearchParams(parameters)}`;
}

/** A client on a fake platform; `client()` makes another on the same storage, as a reload does. */
export function rig() {
  const provider = new FakeProvider();
  const storage = new FakeStorage();
  const opened: string[] = [];
  const clock = { now: Date.UTC(2026, 0, 15) };
  const platform: AuthPlatform = {
    storage,
    redirectUri: REDIRECT_URI,
    open: (url) => {
      opened.push(url);
    },
  };
  const client = (config = CONFIG, server = SERVER) => new AuthClient({ server, config, platform, fetch: provider.fetch, now: () => clock.now });
  /** The provider's page last opened. */
  const page = (): string => opened.at(-1) ?? "";
  /** A client signed in by the whole flow, its page reloaded on the way back. */
  const signedIn = async (): Promise<AuthClient> => {
    await client().signIn("#/library");
    const back = client();
    await back.completeSignIn(provider.approve(page()));
    return back;
  };
  return { provider, storage, opened, clock, client, page, signedIn };
}
