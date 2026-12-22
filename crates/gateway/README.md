# trunker-gateway

The mid-point between a trunker engine and its thin clients (#257): the
engine connects *out* to the gateway, and web clients connect to the
gateway. Design: `docs/plans/2026-12-20-scanner-clients-design.md`
(Architecture; Gateway).

**LAN only.** The gateway can make clients sign in (#204, below), but it
has no TLS and no limits per user yet (#259), so an access token crosses
the LAN in clear. It listens only on a loopback or LAN address, refuses
`0.0.0.0`, `::` and public addresses, and says so at start-up. Do not put
it in front of the internet, through a proxy or otherwise, until those
land.

## Running it on a LAN

```bash
# 1. A credential the engine and the gateway share (keep it out of git).
umask 077; openssl rand -hex 32 > engine.key

# 2. The web app, built once (Node 22.18+, pnpm 12).
pnpm -C clients install --frozen-lockfile
pnpm -C clients --filter @trunker/scanner-web build

# 3. The gateway, on this machine's LAN address.
trunker-gateway --listen 192.168.1.10:7360 --engine-credential-file engine.key \
    --app-dir clients/apps/scanner-web/dist

# 4. The engine, on the receiver machine.
p25 trunk --device ... --system srrcs \
    --gateway ws://192.168.1.10:7360/engine --engine-credential-file engine.key

# 5. A browser on the LAN: http://192.168.1.10:7360/app/
```

Both ends read the credential from `--engine-credential-file`, or else
from the `TRUNKER_ENGINE_CREDENTIAL` environment variable; never from the
command line. It must be at least 32 printable ASCII characters. It is
never logged.

Without `--app-dir` the gateway serves no pages, only `/engine` and
`/wire`; the scanner-web dev server can then proxy to it
(`TRUNKER_WEB=192.168.1.10:7360 pnpm -C clients/apps/scanner-web dev`).

## Signing in

Without the options below everyone on the LAN may listen and save
conversations. With them, clients sign in with an OpenID Connect provider
(Clerk, Keycloak, Authentik, Zitadel and so on) and get nothing but the
hello before:

```bash
trunker-gateway --listen 192.168.1.10:7360 --engine-credential-file engine.key \
    --oidc-issuer https://id.example.com \
    --oidc-client-id CLIENT_ID \
    --oidc-audience https://gateway.example.com \
    --admin-subject SUBJECT
```

- `--oidc-issuer`: the provider's issuer, `https` only and exactly as its
  tokens carry it in `iss`, trailing slash included.
- `--oidc-client-id`: the client the apps sign in as.
- `--oidc-audience`: what tokens must carry in `aud`. Apps ask for it as
  `resource` (RFC 8707). It names this gateway and is never fetched.
- `--admin-subject`: the `sub` of an admin; repeat it for more. Everyone
  else who signs in is a listener. Roles stored on the gateway come later
  (#260).

The first three go together. `GET /auth/config` hands them to the apps, so
none is a secret.

**The provider** needs a **public client** (no secret) for the
authorization code flow with **PKCE required**, with the apps' redirect
URLs. Its access tokens must be JWTs as in RFC 9068: `typ` `at+jwt`, a
`kid`, signed with RS256 or ES256, with `iss`, `sub`, `exp` and the
audience above. Some providers need a setting for the `at+jwt` type. Its
`/.well-known/openid-configuration` and keys must be served over https
with a publicly trusted certificate, without redirects.

**With Clerk**, in the dashboard under OAuth applications, create an
application with:
- **Public** on, so it has no secret;
- **Require PKCE** on, which **Public** does not imply.

In the settings for all OAuth applications there, turn on:
- **Include Audience**, so tokens carry the `resource` as `aud`;
- **JWT access tokens**; opaque ones cannot be checked offline.

The issuer is the instance's Frontend API URL, and an admin's subject is
the user's ID in the dashboard.

**How tokens are checked:** offline, against the provider's published keys,
with 30 s of leeway for clocks. An ID or session token is refused, as it
is not of type `at+jwt`. Keys are fetched at start-up, every hour, and when
a token names an unknown one, at most once a minute. If the provider is
down the gateway keeps the keys it has. The log says why a token was
refused; the client is told only that it was. Tokens and subjects are never
logged.

## The engine link

The engine opens a WebSocket to `/engine` with
`Authorization: Bearer <credential>` in the upgrade request
(`trunker_wire::engine_link`). A missing or wrong credential gets
`401 Unauthorized`, compared in constant time. After the upgrade the
engine speaks trunker-wire exactly as it does to a `/wire` client: hello,
talkgroup table, replay of what is open, then events, audio and
heartbeats. The gateway sends only commands it forwards (`investigate`)
and heartbeats. No new message, so `PROTOCOL_VERSION` stays 1.

The engine refuses `wss://` (no TLS yet), URLs carrying a user name or
password, and gateways that do not resolve to LAN addresses, since plain
`ws://` carries the credential in clear. It reconnects whenever the link
fails or drops: 0.5 s, doubling to 15 s.

One engine per gateway (one system). An engine that connects while
another is linked replaces it.

## What clients get

Clients connect to `/wire` with the same framing as `p25 --web`'s `/wire`
(one wire frame per binary message), so scanner-web works unchanged.

- **Signing in**, where it is needed: the hello comes alone. The client
  sends `authenticate` with its token within 10 s and is answered
  `signed_in` with its role, then the rest of the greeting. Other commands
  are ignored before that. It sends a fresh token, for the same user, on
  the open connection before the old one expires; each is answered
  `signed_in`. A refused token gets `auth_failed` and an expired one
  `auth_expired`, and the connection closes (1008). When the gateway
  cannot check a token, because it has no keys from the provider yet, or
  no token comes in 10 s, it closes with neither (1013) and the client
  tries again.
- **Greeting:** the engine's hello and talkgroup table, then the open
  patches, clear-the-air alerts and calls. Before any engine has said
  hello, `/wire` answers `503` and the client retries.
- **Events** go to every client; **audio** only for what each subscribes
  to (`subscribe`, `subscribe_all`; all by default). The engine's frames
  are relayed byte for byte: Opus is encoded once, by the engine.
  Encrypted calls never carry audio here either.
- **Slow clients:** each client has a bounded queue (240 frames, as the
  engine's); a client that fills it is dropped, and nothing else waits.
- **Engine gone:** every open call ends for the clients (`call_end`,
  reason `timeout`, `frame_count` = the audio packets relayed), as do open
  patches and alerts, and pending investigations are refused. Clients stay
  connected and keep the old hello. When an engine links again its replay
  starts what is still open. If its hello differs (another system name, or
  the investigate buffer turned on or off), clients are closed (1001) so
  they reconnect and are greeted with the new one.
- **Investigate** is forwarded to the engine when its hello offers the
  buffer, and the reply goes to the asking client alone; otherwise it is
  refused at once. It saves raw IQ, so where clients sign in only an admin
  may ask; otherwise every LAN client may, as on `p25 --web`.
- **Origins:** without signing in, a browser page must come from the
  gateway's own origin. With it, any origin may connect: the token is in
  a message, never something the browser adds by itself.
- **Reserved commands:** `profile_get` and `profile_put` are answered
  `unsupported` until #260, and so is `authenticate` where there is no
  signing in.
- **Not relayed:** the signal debugger's feed (`/wire/signal` is `404`,
  and `signal_subscribe` is refused `not_enabled`), and any event type or
  frame kind newer than the gateway: it relays only what it can vet, so a
  gateway must be at least as new as its engine.
- Unit IDs go to every client, as on `p25 --web`: the content rules that
  hide them from listeners are still to come (#258).

## Limits

| What | Limit |
|---|---|
| Clients | 64; more get `503` |
| Client queue | 240 frames |
| Connections reading their request at once | 32 |
| Request head | 16 KiB, 5 s |
| Message from a peer | one frame, at most 64 KiB |
| Investigations awaiting the engine | 64 |
| Signing in | 10 s after connecting; clients doing so count towards the 64 |
| Silent peer | dropped after 30 s (pinged every 10 s) |

A client's connection waits while its token is checked. That is instant
unless the provider has started signing with a key the gateway has not
fetched yet (it refreshes them hourly): then the key is fetched first, at
up to 5 s for each of two requests. If the provider is that slow while many
calls are up, the client's queue can fill and it is dropped, and has to
reconnect.

## Tests

`cargo test -p trunker-gateway`: unit tests per module, and
`tests/gateway.rs`, which runs the gateway in process against a fake
engine and wire clients on loopback. Tokens are signed with keys the tests
generate, for a fake provider; no network is needed.
