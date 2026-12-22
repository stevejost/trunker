// What client-core needs to sign in to a gateway (#204): access tokens.
// @trunker/auth's AuthClient is one.

/** An access token and what is left of it. */
export type AccessToken = {
  token: string;
  /** Time to its expiry in ms; null when it is not known. */
  expiresInMs: number | null;
  /** Whose it is, to keep users' settings apart on the device; without it there is no profile (#260). */
  subject?: string;
};

/** Gives access tokens for the server the connection is to. */
export interface TokenSource {
  /**
   * A valid access token, and not `replace`: one that is about to expire
   * or that the server refused. Null when the user must sign in (again);
   * rejects when a token cannot be had now but may be later.
   */
  token(replace?: string): Promise<AccessToken | null>;
}
