// The signed-in user of one gateway: the authorization code flow with PKCE
// (RFC 6749 §4.1, RFC 7636) for a public client, and the tokens it yields.
// Opening the provider's page and keeping strings come from the platform.

import { isObject, isText, parseJson } from "./config.ts";
import type { AuthConfig, Fetch } from "./config.ts";
import { codeChallenge, randomString } from "./pkce.ts";
import type { Sha256 } from "./pkce.ts";
import { GrantRefused, discover, requestGrant, revoke } from "./provider.ts";
import type { Grant, Provider } from "./provider.ts";

/** An access token this close to its expiry is refreshed rather than handed out, in ms. */
export const EXPIRY_MARGIN_MS = 10_000;

/** Strings by key, kept where the platform keeps secrets. */
export interface AuthStorage {
  get(key: string): Promise<string | null>;
  set(key: string, value: string): Promise<void>;
  remove(key: string): Promise<void>;
}

/** What signing in needs from the platform: a browser page, or an app with a system browser and a deep link. */
export interface AuthPlatform {
  readonly storage: AuthStorage;
  /** Where the provider sends the user back: registered with it, and without a fragment (RFC 6749 §3.1.2). */
  readonly redirectUri: string;
  /** Show the provider's page at `url`. */
  open(url: string): void | Promise<void>;
  /** For an app whose JavaScript has no WebCrypto; that by default. */
  readonly sha256?: Sha256;
}

/** An access token and what is left of it. */
export type AccessToken = {
  token: string;
  /** Time to its expiry in ms; null when the provider did not say. */
  expiresInMs: number | null;
  /** Whose it is (see `subjectOf`); absent when the token does not say. */
  subject?: string;
};

/** The tokens as kept. */
type Tokens = {
  accessToken: string;
  /** Epoch ms; null when the provider did not say. */
  expiresAt: number | null;
  refreshToken: string | null;
};

/** A sign-in begun and not yet returned from. */
type Pending = { state: string; verifier: string; returnTo: string };

/** Whether `url` is the provider's answer to a sign-in (RFC 6749 §4.1.2). */
export function isSignInCallback(url: string): boolean {
  const { searchParams } = new URL(url);
  return searchParams.has("state") && (searchParams.has("code") || searchParams.has("error"));
}

/** What an app needs of signing in to one gateway: AuthClient's, or a platform's own. */
export type ServerAuth = Pick<AuthClient, "signIn" | "completeSignIn" | "token" | "signOut" | "revoked">;

/** Signs a user in to one gateway and keeps their tokens fresh. */
export class AuthClient {
  readonly #config: AuthConfig;
  readonly #platform: AuthPlatform;
  readonly #fetch: Fetch;
  readonly #now: () => number;
  /**
   * Storage keys name the server as well as its configuration: any server
   * can claim another's configuration, and must not get its tokens.
   */
  readonly #tokensKey: string;
  readonly #pendingKey: string;
  #provider: Promise<Provider> | null = null;
  #loading: Promise<void> | null = null;
  #tokens: Tokens | null = null;
  #refreshing: Promise<Tokens | null> | null = null;
  /** Settles when every revocation asked for so far has. */
  #revocations: Promise<unknown> = Promise.resolve();

  /** `server` is the address `config` was read from, where the tokens will be sent. */
  constructor(options: { server: string; config: AuthConfig; platform: AuthPlatform; fetch?: Fetch; now?: () => number }) {
    this.#config = options.config;
    this.#platform = options.platform;
    this.#fetch = options.fetch ?? ((url, init) => fetch(url, init));
    this.#now = options.now ?? Date.now;
    const { issuer, client_id, resource } = options.config;
    const suffix = JSON.stringify([new URL(options.server).origin, issuer, client_id, resource]);
    this.#tokensKey = `trunker.auth.v1.tokens.${suffix}`;
    this.#pendingKey = `trunker.auth.v1.pending.${suffix}`;
  }

  /** Send the user to the provider's sign-in page; `completeSignIn` gives `returnTo` back. */
  async signIn(returnTo: string): Promise<void> {
    const pending: Pending = { state: randomString(), verifier: randomString(), returnTo };
    const challenge = await codeChallenge(pending.verifier, this.#platform.sha256);
    const provider = await this.#discover();
    await this.#platform.storage.set(this.#pendingKey, JSON.stringify(pending));
    const url = new URL(provider.authorizationEndpoint);
    const parameters = {
      response_type: "code",
      client_id: this.#config.client_id,
      redirect_uri: this.#platform.redirectUri,
      // The ID token that `openid` brings is not used, so there is no nonce
      // to check: the gateway knows the user by the access token alone.
      scope: provider.offlineAccess ? "openid offline_access" : "openid",
      state: pending.state,
      code_challenge: challenge,
      code_challenge_method: "S256",
      resource: this.#config.resource, // RFC 8707 §2.1
    };
    for (const [name, value] of Object.entries(parameters)) url.searchParams.set(name, value);
    await this.#platform.open(url.href);
  }

  /**
   * Finish the sign-in the provider answered at `callbackUrl`, and return
   * its `returnTo`. Each sign-in is answered once, whatever the outcome. An
   * answer to another one leaves it waiting: any page can open an app's
   * address while the user is at the provider.
   */
  async completeSignIn(callbackUrl: string): Promise<string> {
    const { storage, redirectUri } = this.#platform;
    const pending = parsePending(await storage.get(this.#pendingKey));
    const answer = new URL(callbackUrl).searchParams;
    if (pending === null || answer.get("state") !== pending.state) throw new Error("this answer is not to a sign-in begun here");
    await storage.remove(this.#pendingKey);
    const provider = await this.#discover();
    // RFC 9207 §2.4: the answer must come from the provider that was asked.
    const issuer = answer.get("iss");
    if (issuer === null ? provider.sendsIssuer : issuer !== this.#config.issuer) throw new Error("the answer came from another sign-in provider");
    const error = answer.get("error");
    if (error !== null) throw new Error(error === "access_denied" ? "the sign-in was cancelled or not allowed" : `the sign-in provider refused (${error})`);
    const code = answer.get("code");
    if (code === null) throw new Error("the sign-in provider sent no code");
    const grant = await requestGrant(provider, {
      grant_type: "authorization_code",
      code,
      redirect_uri: redirectUri,
      client_id: this.#config.client_id,
      code_verifier: pending.verifier,
      resource: this.#config.resource, // RFC 8707 §2.2
    }, this.#fetch);
    await this.#load();
    await this.#keep(grant, null);
    return pending.returnTo;
  }

  /**
   * A valid access token, refreshed when it is about to expire or is
   * `replace`, one the caller has no more use for. Null when the user must
   * sign in (again); rejects when the provider cannot be reached now.
   */
  async token(replace?: string): Promise<AccessToken | null> {
    await this.#load();
    let tokens = this.#tokens;
    if (tokens === null) return null;
    const left = this.#left(tokens);
    if (tokens.accessToken === replace || (left !== null && left <= EXPIRY_MARGIN_MS)) {
      // One refresh for all who ask: a refresh token may work only once.
      this.#refreshing ??= this.#refresh(tokens).finally(() => {
        this.#refreshing = null;
      });
      tokens = await this.#refreshing;
    }
    if (tokens === null) return null;
    const subject = subjectOf(tokens.accessToken);
    return { token: tokens.accessToken, expiresInMs: this.#left(tokens), ...(subject === null ? {} : { subject }) };
  }

  /** Forget the tokens, and ask the provider to revoke the refresh token, without waiting for it (see `revoked`). */
  async signOut(): Promise<void> {
    await this.#load();
    const refreshToken = this.#tokens?.refreshToken ?? null;
    this.#tokens = null;
    await this.#platform.storage.remove(this.#tokensKey);
    this.#revoke(refreshToken);
  }

  /** Resolves when the provider has answered every revocation, or could not be asked: for a caller about to end the page. */
  async revoked(): Promise<void> {
    await this.#refreshing?.catch(() => {}); // what it brings after a sign-out is revoked too
    await this.#revocations;
  }

  /** Ask the provider to revoke `refreshToken`, if any; the user is signed out here whether or not it hears. */
  #revoke(refreshToken: string | null): void {
    if (refreshToken === null) return;
    const revocation = this.#discover()
      .then((provider) => revoke(provider, this.#config.client_id, refreshToken, this.#fetch))
      .catch(() => {});
    this.#revocations = Promise.all([this.#revocations, revocation]);
  }

  /** Trade the refresh token for new tokens; null when that is no longer possible. */
  async #refresh(old: Tokens): Promise<Tokens | null> {
    if (old.refreshToken === null) return null;
    let grant: Grant;
    try {
      grant = await requestGrant(await this.#discover(), {
        grant_type: "refresh_token",
        refresh_token: old.refreshToken,
        client_id: this.#config.client_id,
        resource: this.#config.resource,
      }, this.#fetch);
    } catch (error) {
      if (!(error instanceof GrantRefused)) throw error;
      if (this.#tokens === old) {
        this.#tokens = null;
        await this.#platform.storage.remove(this.#tokensKey);
      }
      return null;
    }
    // Signed out while the provider answered: stay signed out. Sign-out
    // revoked the token spent here, not the one it was traded for.
    if (this.#tokens !== old) {
      this.#revoke(grant.refreshToken);
      return null;
    }
    return this.#keep(grant, old.refreshToken);
  }

  /** Keep what was granted, unless it is for another server; the provider may leave the refresh token as it was. */
  async #keep(grant: Grant, oldRefreshToken: string | null): Promise<Tokens> {
    if (!mayBeFor(grant.accessToken, this.#config.resource)) throw new Error("the sign-in provider sent a token for another server");
    const tokens: Tokens = {
      accessToken: grant.accessToken,
      expiresAt: grant.lifetimeMs === null ? null : this.#now() + grant.lifetimeMs,
      refreshToken: grant.refreshToken ?? oldRefreshToken,
    };
    this.#tokens = tokens;
    await this.#platform.storage.set(this.#tokensKey, JSON.stringify(tokens));
    return tokens;
  }

  #left(tokens: Tokens): number | null {
    return tokens.expiresAt === null ? null : tokens.expiresAt - this.#now();
  }

  /** Read the kept tokens, once. */
  #load(): Promise<void> {
    this.#loading ??= this.#platform.storage.get(this.#tokensKey).then((text) => {
      const tokens = parseTokens(text);
      // An earlier version kept tokens unchecked: one for another server is as good as none.
      this.#tokens = tokens !== null && mayBeFor(tokens.accessToken, this.#config.resource) ? tokens : null;
    });
    return this.#loading;
  }

  /** The provider's configuration, read once; a failure is not kept. */
  #discover(): Promise<Provider> {
    this.#provider ??= discover(this.#config, this.#fetch).catch((error: unknown) => {
      this.#provider = null;
      throw error;
    });
    return this.#provider;
  }
}

/**
 * The `sub` claim of a JWT access token (RFC 9068 §2.2), or null. Read
 * without verifying the token, which only the gateway can do: good for
 * telling this browser's users apart in its storage, and nothing else.
 */
export function subjectOf(token: string): string | null {
  const subject = unverifiedClaims(token)?.["sub"];
  return isText(subject) ? subject : null;
}

/**
 * Whether `token` may go to the server `resource`. A JWT names whom it is
 * for (RFC 9068 §3): one for another server would let this one act as the
 * user there. Any other token says nothing, and passes.
 */
function mayBeFor(token: string, resource: string): boolean {
  const audience = unverifiedClaims(token)?.["aud"];
  return audience === undefined || (Array.isArray(audience) ? audience : [audience]).includes(resource);
}

/** The claims of a JWT, read without verifying it; null when it is not one. */
export function unverifiedClaims(token: string): Record<string, unknown> | null {
  const payload = (token.split(".")[1] ?? "").replaceAll("-", "+").replaceAll("_", "/");
  let text: string;
  try {
    text = new TextDecoder().decode(Uint8Array.from(atob(payload), (char) => char.charCodeAt(0)));
  } catch {
    return null; // not base64: an opaque token
  }
  const claims = parseJson(text);
  return isObject(claims) ? claims : null;
}

function parsePending(text: string | null): Pending | null {
  const value = parseJson(text);
  if (!isObject(value)) return null;
  const { state, verifier, returnTo } = value;
  return isText(state) && isText(verifier) && typeof returnTo === "string" ? { state, verifier, returnTo } : null;
}

function parseTokens(text: string | null): Tokens | null {
  const value = parseJson(text);
  if (!isObject(value)) return null;
  const { accessToken, expiresAt, refreshToken } = value;
  if (!isText(accessToken)) return null;
  return {
    accessToken,
    expiresAt: typeof expiresAt === "number" ? expiresAt : null,
    refreshToken: isText(refreshToken) ? refreshToken : null,
  };
}
