# trunker-gateway

The mid-point between a trunker engine and its thin clients (#257): the
engine connects *out* to the gateway, and web clients connect to the
gateway. Design: `docs/plans/2026-12-20-scanner-clients-design.md`
(Architecture; Gateway).

**LAN only.** The gateway has no client authentication (#204) and no TLS
(#259) yet. It listens only on a loopback or LAN address, refuses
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
  refused at once. Every LAN client may ask, as on `p25 --web`; roles
  come with #204.
- **Reserved commands:** `authenticate`, `profile_get` and `profile_put`
  are answered `unsupported` until #204 and #260.
- **Not relayed:** the signal debugger's feed (`/wire/signal` is `404`,
  and `signal_subscribe` is refused `not_enabled`), and any event type or
  frame kind newer than the gateway: it relays only what it can vet, so a
  gateway must be at least as new as its engine.
- Unit IDs go to every client, as on `p25 --web`: the content rules that
  hide them from listeners come with roles (#258).

## Limits

| What | Limit |
|---|---|
| Clients | 64; more get `503` |
| Client queue | 240 frames |
| Connections reading their request at once | 32 |
| Request head | 16 KiB, 5 s |
| Message from a peer | one frame, at most 64 KiB |
| Investigations awaiting the engine | 64 |
| Silent peer | dropped after 30 s (pinged every 10 s) |

## Tests

`cargo test -p trunker-gateway`: unit tests per module, and
`tests/gateway.rs`, which runs the gateway in process against a fake
engine and wire clients on loopback.
