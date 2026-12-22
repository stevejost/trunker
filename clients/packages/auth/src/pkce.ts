// Proof Key for Code Exchange (RFC 7636), S256 only, on WebCrypto.

/** What the user reads when the page is not a secure context, where browsers offer no `crypto.subtle`. */
export const INSECURE_CONTEXT = "signing in needs a secure page: open the scanner over https (or on localhost), not plain http";

/** Random bytes in a state or a verifier: 256 bits, as RFC 7636 §4.1 recommends. */
const RANDOM_BYTES = 32;

/** An unguessable string of 43 URL-safe characters. */
export function randomString(): string {
  return base64Url(crypto.getRandomValues(new Uint8Array(RANDOM_BYTES)));
}

/**
 * The S256 challenge of `verifier` (RFC 7636 §4.2). Throws
 * `INSECURE_CONTEXT` without WebCrypto; it never falls back to `plain`.
 */
export async function codeChallenge(verifier: string): Promise<string> {
  // Typed as always there, but absent outside a secure context.
  const subtle = globalThis.crypto?.subtle as SubtleCrypto | undefined;
  if (subtle === undefined) throw new Error(INSECURE_CONTEXT);
  return base64Url(new Uint8Array(await subtle.digest("SHA-256", new TextEncoder().encode(verifier))));
}

/** Base64url without padding (RFC 7636 appendix A). */
function base64Url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}
