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
land; a TLS proxy that admits the LAN only is fine.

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

## In a container

The `Dockerfile` at the top of the repository builds the gateway with the
web app in it; the radio stays with `p25` on its own machine.

```bash
docker build -t trunker-gateway .
```

- It runs as user 65532, needs no writable files and no capabilities, and
  serves the app by itself. Every other option goes after the image name.
- `TRUNKER_ENGINE_CREDENTIAL` and `TRUNKER_DATABASE_URL` carry the secrets.
- Errors in the page can go to a [Sentry](https://sentry.io) project of your
  own: `--build-arg SENTRY_DSN=… --build-arg SENTRY_RELEASE=…`. Without them
  the page holds no Sentry. What a report holds is in
  `clients/apps/scanner-web/README.md`.
- It must listen on the container's own address, as `0.0.0.0` is refused: in
  Kubernetes `--listen=$(POD_IP):7360`, with `POD_IP` from
  `status.podIP`; in Docker a fixed `--ip` on a network of your own.
- Run one replica: it holds the live calls, and an engine links to one
  gateway.
- Behind a TLS proxy, forward `/app`, `/auth` and `/wire` (a WebSocket), not
  `/engine`, and admit your own network only, until the limits land (#259).

**When the app was built with a `SENTRY_DSN`, start the gateway with
`--csp-connect-src` and the DSN's origin**
(`--csp-connect-src=https://errors.example.com`: the part after `@`, without
the project number), or the browser blocks every report and nothing arrives
in Sentry. The gateway cannot tell that the option is missing; its start-up
log prints the origins in force as `connect_src`. See "Security headers".

## Security headers

Every response tells the browser what the page may do, by a
`Content-Security-Policy` made for the app as built (`src/headers.rs`):
scripts from the gateway only, no framing by another site, and connections
only to
- the gateway itself;
- the origin of `--oidc-issuer`;
- each `--csp-connect-src`, an https origin without a path. A page built
  with a `SENTRY_DSN` needs the DSN's origin (see "In a container"). A
  provider whose token or revocation endpoint is on another origin than its
  issuer needs that one, or signing in fails.

The gateway logs these origins when it starts. A blocked connection shows
in the browser's console only. `X-Frame-Options: DENY`,
`Referrer-Policy: no-referrer` and `X-Content-Type-Options: nosniff` are
sent too. The TLS proxy adds `Strict-Transport-Security`, as the gateway
speaks plain HTTP.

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
  else who signs in is a listener, unless the database below says
  otherwise.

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

## Roles and profiles

With a PostgreSQL database the gateway keeps, for each user who signs in,
a role and a profile: the settings their clients share (#260). It stores
the provider's subject, the role and the settings with a version, and
nothing else about a person. Without a database, or without signing in,
profile commands are answered `unsupported`.

```bash
# A database for this machine only, its data in a named volume.
umask 077; password=$(openssl rand -hex 24)
echo "POSTGRES_PASSWORD=$password" > postgres.env
echo "postgres://trunker:$password@localhost:5432/trunker" > database.url
docker run --detach --name trunker-postgres --restart unless-stopped \
    --publish 127.0.0.1:5432:5432 --volume trunker-postgres:/var/lib/postgresql \
    --env-file postgres.env --env POSTGRES_USER=trunker postgres:18-alpine

trunker-gateway ... --oidc-issuer ... --database-url-file database.url
```

- **The URL** holds a password, so it comes from `--database-url-file` or
  the `TRUNKER_DATABASE_URL` environment variable, never from the command
  line, and is never logged. An empty variable counts as not set. For a database on another machine add
  `?sslmode=require`: the certificate and host name are then verified. The
  default, `prefer`, falls back to plain text.
- **The schema** is made and migrated by the gateway itself, when it
  connects. A schema from a newer gateway is refused.
- **Roles:** a user's first sign-in records them as a `listener`. An
  `--admin-subject` is always an admin, whatever is stored, and is recorded
  as a listener too, so without the option they are one. There is no screen
  for roles yet; change one in the database:

  ```bash
  docker exec trunker-postgres psql -U trunker \
      -c "UPDATE users SET role = 'operator' WHERE subject = 'SUBJECT'"
  ```

  The roles are `listener`, `operator` and `admin`. A change counts from
  the user's next token, which connected clients send before the old one
  expires.
- **Backups** are `pg_dump`'s job; the gateway makes none:

  ```bash
  docker exec trunker-postgres pg_dump -U trunker trunker > trunker-profiles.sql
  ```

**When the database is down,** calls and audio go on as if nothing
happened, and so does signing in:
- The gateway starts without it, with a warning, and connects when it can:
  after a power cut the two may come up in any order, and the calls should
  not wait for the profiles. Only what waiting cannot mend stops the start:
  a URL that cannot be read or names no host, or a schema from a newer gateway. A database
  that accepts connections but never answers delays the start by 8 s.
- A user who signs in, or sends a fresh token, waits at most 2 s for their
  stored role. Then they get the one known without it: admin for an
  `--admin-subject`, otherwise listener, never a higher one. The stored
  role returns with their next token.
- `profile_get` and `profile_put` are answered `profile_failed` with
  `retry` true, within about 8 s each.

## Metrics

`--metrics-listen=192.168.1.10:7361` serves `http://192.168.1.10:7361/metrics`
in Prometheus's text format, for Grafana to draw. It is off by default, on a
port of its own, and anyone who reaches that port can read it: keep it on
the LAN, and out of what the TLS proxy forwards. It holds totals only, with
no users, addresses, talkgroups or units.

| `trunker_gateway_…` | |
|---|---|
| `connections`, `audio_connections` | clients now, and those subscribed to audio |
| `sent_bytes_total` | sent to clients, network overhead included |
| `slow_disconnects_total` | clients dropped because they could not keep up |
| `engine_linked`, `engine_links_total` | whether a receiver is linked, and how often one linked |
| `engine_received_bytes_total` | received from receivers |
| `open_calls` | calls in progress |
| `start_time_seconds` | when the gateway started |

```yaml
scrape_configs:
  - job_name: trunker-gateway
    static_configs:
      - targets: ["192.168.1.10:7361"]
```

The data rate in bits per second is
`rate(trunker_gateway_sent_bytes_total[5m]) * 8`.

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
  to (`subscribe`, `subscribe_all`; all by default). The engine's audio
  is relayed byte for byte: Opus is encoded once, by the engine.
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
- **Profiles**, for signed-in clients of a gateway with a database:
  `profile_get` is answered `profile`; `profile_put` is answered
  `profile_saved`, or `profile` with what is stored when it was based on
  another version. After a save the user's other connections get
  `profile`. If the database stored a save but its answer was lost, they
  get it when the saver next reads the profile or conflicts with it on the
  same connection; if the saver leaves instead, they see it only when they
  next ask, save or reconnect. `profile_failed` says why not, and whether trying again may
  help. A client's answers come in the order of its commands, which is how
  it tells what a `profile_failed` is about. Each client's store calls have
  a thread of their own, so a slow database never holds up its audio. When
  a client leaves, the saves it had queued are still made, up to the first
  that the database fails; the rest is dropped.
- **Unsupported commands:** `profile_get` and `profile_put` without a
  database, and `authenticate` where there is no signing in.
- **Not relayed:** the signal debugger's feed (`/wire/signal` is `404`,
  and `signal_subscribe` is refused `not_enabled`), and any event type or
  frame kind newer than the gateway: it relays only what it can vet, so a
  gateway must be at least as new as its engine.
- **Unit IDs** go to operators and admins only (#258). A listener's
  `call_start` has no `source`, and a `call_update` that only names the
  talker is not sent to it. Its events are encoded by the gateway from the
  fields it knows, never the engine's bytes. A changed role applies from the
  client's next sign-in or fresh token; calls already open gain their unit
  IDs with the next talker or connection. Where there is no signing in,
  everyone on the LAN is an admin, as on `p25 --web`.

## Limits

| What | Limit |
|---|---|
| Clients | 64; more get `503` |
| Client queue | 240 frames |
| Connections reading their request at once | 32; more are closed |
| Request head | 16 KiB, 5 s for the whole of it |
| Response | 30 s for the whole of it, and 5 s without any progress |
| Files of the app being sent at once | 128; more get `503`. Engines and clients connect regardless |
| Metrics | one request at a time, 5 s to send it and 5 s to take the answer |
| Message from a peer | one frame, at most 64 KiB |
| Investigations awaiting the engine | 64 |
| Settings in a profile | 60 KiB of JSON |
| Profile commands | 10 per 10 s and connection, 4 waiting for the database; more get `profile_failed`. A client with 64 waiting, refused ones included, is closed (1013) |
| Threads for store calls | 128: one per client, and those finishing the saves of clients who left; at the limit signing in is put off (1013) |
| Fresh tokens, with a database | 10 per 10 s and connection; more close it (1013) |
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

`python3 tools/gateway_store_tests.py` runs the tests that need a database,
marked `#[ignore]`: `src/store.rs` and `tests/gateway/profiles.rs`. It
starts a PostgreSQL container of its own, which some of the tests stop and
start, and removes it at the end. It needs Docker and the
`postgres:18-alpine` image.
