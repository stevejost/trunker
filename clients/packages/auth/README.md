# @trunker/auth

Signs a user in to a trunker gateway (#204): the OAuth authorization code
flow with PKCE for a public client, against any OpenID provider. The
contract is in `docs/plans/2026-12-20-scanner-clients-design.md`, "Signing
in to a gateway". No React and no DOM.

- `fetchAuthConfig(url)` reads `/auth/config`; null means the server needs
  no signing in. It rejects when the server cannot be reached or fails:
  ask again, since that says nothing about signing in.
- `AuthClient` does the rest: `signIn(returnTo)` opens the provider's page,
  `completeSignIn(callbackUrl)` checks its answer (state, and the issuer by
  RFC 9207) and trades the code, `token()` gives a valid access token,
  refreshed when needed, and `signOut()` forgets the tokens and asks the
  provider to revoke the refresh token; `revoked()` waits for that, for an
  app about to end its page. It fits client-core's
  `TokenSource`.
- `AuthPlatform` is what an app supplies: storage, its redirect URI, and
  how to show the provider's page. A browser changes the page's address; the
  Android app (`apps/mobile`) opens the system browser, gets the answer by
  deep link and keeps the tokens under a key of the Android Keystore.

## Which server gets a token

`/auth/config` is public, so any server can answer with a copy of another
gateway's. Kept tokens therefore belong to the server they were got for
(`AuthClient`'s `server`), and another one claiming the same configuration
finds the user signed out. That does not stop a user from signing in
again *for* such a server, which would then get a token the real gateway
accepts. A web page is safe: its configuration, socket and storage share
one origin. **An app where the user chooses the server must also refuse a
configuration whose `resource` is not on that server's origin** (as RFC
9728 §3.3 does) before it offers to sign in. The package does not check
this itself: the gateway takes any audience, and a page on `localhost` or
behind the dev server has another origin than its `resource`.

`AuthClient` does check the token it is given: a JWT whose `aud` lacks the
configuration's `resource` is neither kept nor handed out. A token that is
no JWT, or names no audience, passes, as only the gateway can judge it.

## Where tokens are kept

On the web, in `sessionStorage` (scanner-web's `platform/browser-auth.ts`):

- **Not `localStorage`:** refresh tokens can live for years (ten, at
  Clerk), so one should not stay on a shared computer after the tab is
  closed. Most providers also give a new refresh token with each refresh
  and revoke them all when an old one is used again; tabs sharing one
  would have to agree on who refreshes, or sign each other out.
- **Not memory alone:** every reload would go through the provider again.
- **Not a cookie:** the contract keeps the token in the wire message only.

The cost: a new tab signs in by itself, one click while the provider still
knows the user. A *duplicated* tab starts with a copy of the tokens, so
one of the two may have to sign in again. Script running in the page can
read any storage the page can; what protects against that is not running
foreign script (React escapes what it shows, and everything is bundled).

An access token goes to the gateway in `authenticate`, and refresh tokens
only to the provider's token and revocation endpoints. Nothing here logs,
and error messages never contain a token, a code or the provider's text.

`token()` also gives the access token's `sub`, read without verifying it,
so that the client can keep each user's settings apart on a shared browser
(client-core's `profile/`). Nothing may trust it for more: only the gateway
verifies tokens.

## Decisions

- **No library.** `oauth4webapi` is small, maintained and a good fit, but
  what it would replace is a hash, two form posts and the checks on one
  answer; discovery caching, storage, refresh sharing and rotation would be
  ours either way.
- **PKCE needs a secure context** (https, or localhost): browsers have no
  `crypto.subtle` on plain http. Signing in then fails and says so; it
  never falls back to `plain`.
- **The ID token is ignored.** The scope is `openid`, and
  `offline_access` when the provider lists it or lists nothing, but the
  gateway knows the user by the access token alone, so there is no nonce
  to check. PKCE and state tie the code to this sign-in.
- **Signing out does not end the provider's own session**, so on a shared
  computer sign out there too.

## Provider setup

A public client with PKCE required, the app's address as the redirect URI
(for example `https://scanner.example/app/`, exactly), JWT access tokens
whose audience is the `resource` asked for (at Clerk: **Include Audience**
on), and cross-origin requests allowed to its discovery document, token
and revocation endpoints.
