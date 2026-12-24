// Proof Key for Code Exchange (RFC 7636), S256 only, on WebCrypto.

/** What the user reads when the page is not a secure context, where browsers offer no `crypto.subtle`. */
export const INSECURE_CONTEXT = "signing in needs a secure page: open the scanner over https (or on localhost), not plain http";

/** Random bytes in a state or a verifier: 256 bits, as RFC 7636 §4.1 recommends. */
const RANDOM_BYTES = 32;

/** An unguessable string of 43 URL-safe characters. */
export function randomString(): string {
  return base64Url(crypto.getRandomValues(new Uint8Array(RANDOM_BYTES)));
}

/** The SHA-256 digest of `bytes`. */
export type Sha256 = (bytes: Uint8Array<ArrayBuffer>) => Promise<ArrayBuffer>;

/**
 * The S256 challenge of `verifier` (RFC 7636 §4.2), with the platform's own
 * `sha256` where there is no WebCrypto. Throws `INSECURE_CONTEXT` with
 * neither; it never falls back to `plain`.
 */
export async function codeChallenge(verifier: string, sha256: Sha256 = webSha256): Promise<string> {
  return base64Url(new Uint8Array(await sha256(new TextEncoder().encode(verifier))));
}

async function webSha256(bytes: Uint8Array<ArrayBuffer>): Promise<ArrayBuffer> {
  // Typed as always there, but absent outside a secure context.
  const subtle = globalThis.crypto?.subtle as SubtleCrypto | undefined;
  if (subtle === undefined) throw new Error(INSECURE_CONTEXT);
  return subtle.digest("SHA-256", bytes);
}

/** Base64url without padding (RFC 7636 appendix A). */
function base64Url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}
