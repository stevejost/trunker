# Scanner Clients Design: Gateway, Thin Clients and the Fat Client

Date: 2026-12-20
Status: accepted (maintainer, 2026-12-20): the architecture and the desktop
mockups are approved. UX design (screens, controls, interaction) stays the
maintainer's call; the phone layout and the focus-model UI are still open.
Epic: #264, with one issue per task (see Phases). Related: #177 (focus
model), #203 (signal page), #189 (archive), #147 (receiver puck).
Mockups: `docs/mockups/scanner-clients/`.

## Problem

Today a listener has two ways to hear trunker:

- `p25 trunk --web`: a vanilla JS desk scanner page (about 1,900 lines, no
  build step, `node --test` suite) with scan lists, hold, hold department,
  priority, avoid with expiry, Continue, replay 10 s, emergency acknowledge
  and Investigate. Its selection logic (`crates/p25/web/scanner.js`) runs in
  the browser and its settings live in `localStorage`. It speaks *web
  protocol v1*: the wire events as JSON text, plus raw 8 kHz PCM for every
  call to every client (128 kbit/s per active call).
- `p25 trunk --serve` plus `p25 listen`: the trunker-wire protocol (framed
  JSON events plus Opus audio) over TCP.

Both servers have no authentication and are LAN only. Neither works for a
phone away from home, for more than one user, or for settings that follow a
user across devices. The page is also growing feature by feature, so it is
becoming the client design by accident. This doc sets the long-term shape
before it grows further.

## Decisions so far (maintainer, 2026-12-20)

1. **Public access.** Thin clients reach trunker over the internet, behind
   OIDC authentication and TLS, with no VPN. A server without both auth and
   TLS stays LAN only (CLAUDE.md, "Network exposure").
2. **One React codebase.** The scanner UI is React + Tailwind, built as a
   static single-page app with Vite. It is not a Next.js app: Capacitor and
   Tauri load a static bundle, and Next.js's static export drops cookies,
   Server Actions, middleware and request-time route handlers, which is
   where a Next.js app's auth would live. Next.js stays optional for a
   public site later.
3. **Mobile is Capacitor** (iOS and Android), wrapping the same bundle.
4. **Desktop is the fat client**: one install that runs the engine against
   a local SDR, or connects to a gateway as a thin client.
5. **Terminology:** *thin client* and *fat client*, defined below.
6. **The gateway is mainly a hosted public service.** The maintainer runs
   one public instance for others first; self-hosting is supported but
   secondary. The MVP needs account handling, abuse limits, multi-system
   support and operations (monitoring, backups of profiles, updates).
7. **Unit IDs are for operators and admins only.** Listeners never receive
   them (see "Content rules").
8. **Clients live in this repository**, so a protocol change lands in one PR.
9. **WebSocket, not WebRTC.** The 2026-02-22 managed feeder plan (a
   `trunker-web` API with LiveKit audio for the legacy `p25-server`) is
   superseded and removed. Calls are discrete, buffered and replayable, and
   Opus over a WebSocket fits that without a media server.

## Terms

| Term | Meaning |
|---|---|
| **Engine** | `p25 trunk`: SDR or IQ in, calls, events and audio out. Unchanged by this design. |
| **Gateway** | The new mid-point server. It faces the internet, checks auth, keeps profiles and fans calls out to clients. Named *gateway* because `crates/p25/src/hub.rs` already names the engine's client registry. |
| **Thin client** | Any client that receives calls from a server: web, mobile, and desktop in remote mode. It never touches RF. |
| **Fat client** | The desktop app running the engine in-process against a local SDR. |

## Architecture

```
            LAN (no auth)                         Internet (OIDC + TLS)
 ┌────────┐  outbound   ┌──────────┐  WSS  ┌───────────────────────────────┐
 │ engine │ ──────────▶ │          │ ◀──── │ web (browser, Vite SPA)       │
 │ p25    │  wire/WSS   │ gateway  │ ◀──── │ mobile (Capacitor)            │
 └────────┘             │          │ ◀──── │ desktop, remote mode (Tauri)  │
 ┌────────┐             │ profiles │       └───────────────────────────────┘
 │ engine │ ──────────▶ │ fan-out  │
 │ (puck) │             │ archive* │
 └────────┘             └──────────┘
                                             desktop, local mode (fat):
                                             Tauri + engine in-process + SDR
```
`*` later (#189).

- **Engines connect out to the gateway.** A home receiver or a Pi puck (#147)
  needs no port forwarding and no public address. Each engine authenticates
  to the gateway with its own credential, not a user token.
- **Only the gateway faces the internet.** `--serve` and `--web` stay as they
  are, LAN only, for people who run trunker at home with no gateway.
- **Clients never talk to an engine directly** in the public setup. In the
  LAN-only setup, `--web` serves the same React bundle the gateway does.

## Gateway

A new Rust crate in this workspace (`crates/gateway`), so it shares
`trunker-wire` with the engine and the protocol cannot drift.

Responsibilities, in build order:

1. **Engine link.** Accept engines over WSS, authenticated by a per-engine
   credential. Keep each system's open calls and patches for late joiners,
   as `feed.rs`'s `CallBook` does today.
2. **Client fan-out.** Accept thin clients over WSS. Send audio only for what
   each client subscribes to (`Command::Subscribe` already exists), so a
   phone on cellular gets only the calls it plays. Bounded per-client
   queues: a slow client never slows the engine link.
3. **Auth (#204).** Clerk is the provider for development and the hosted
   gateway (maintainer, 2026-12-20), used only as a standard OIDC provider:
   every client is a public client with PKCE required, and the gateway
   verifies Clerk's JWT access tokens offline against the JWKS (signature,
   expiry, issuer, `typ` = `at+jwt`, audience). Any other OIDC provider works
   by configuration; a local mode stays for self-hosters. Token refresh over
   the open socket; drop the connection when the token expires.
4. **Roles held and enforced by the gateway**, keyed by the token's subject,
   not read from token claims; the first admin is named in configuration.
   Listener: calls and audio. Operator: shared settings. Admin: signal page
   (#203), any raw IQ. An admin-only message is never sent to a listener's
   socket.
5. **Profiles.** Stored on the gateway: scan lists, priorities, avoids with
   expiry, Continue time, per-talkgroup volume, focus settings (#177). A
   profile is the provider's subject ID, a display name and settings; no
   email or real name.
6. **Limits.** Per-user connection count, message rate and bandwidth limits,
   in place before the gateway is first exposed.
7. **Later:** push notifications through APNs/FCM (#184 step 3), the call
   archive (#189), the signal page feed (#203).

**Engine link and fan-out (#257, done).**
`crates/gateway` builds the `trunker-gateway` binary, with no SDR or DSP
code. Its README has the details; the decisions:

- The engine (`p25 trunk --gateway ws://HOST:PORT/engine`) opens a
  WebSocket to `/engine` with its credential as
  `Authorization: Bearer` in the upgrade, read from
  `--engine-credential-file` or `TRUNKER_ENGINE_CREDENTIAL` on both ends
  and compared in constant time; a wrong one gets `401`. After the upgrade
  the engine is the server of an ordinary `/wire` connection (it joins its
  own hub as one more client), so the link adds no message and the
  protocol version stays 1. The engine reconnects with backoff (0.5 s
  doubling to 15 s), refuses `wss://` until #259, and sends the
  credential only to LAN addresses.
- The gateway relays the engine's frames byte for byte and keeps what a
  late joiner needs: the hello, the talkgroup table, and the open calls
  (updates applied), patches and alerts. Audio goes by subscription
  through bounded per-client queues (240 frames); a client that fills its
  queue is dropped.
- **Engine gone:** the gateway ends every open call (`call_end` with
  reason `timeout`), patch and alert for its clients, who stay connected.
  A returning engine's replay starts what is still open; if its hello
  differs, clients are closed so they reconnect to the new one. Before any
  engine has said hello, `/wire` answers `503`.
- `investigate` is forwarded and the reply routed to the asking client
  alone. The signal feed is not relayed yet (`/wire/signal` is
  `404`, `signal_subscribe` is refused), nor are event types or frame
  kinds newer than the gateway, whose content it cannot vet.
- With `--app-dir` the gateway serves the built scanner-web under `/app/`,
  read at start-up; scanner-web needed no change.
- It listens only on loopback or LAN addresses (`0.0.0.0`, `::` and
  public addresses are refused): its port is plain HTTP, for the engine and
  the TLS proxy. Without sign-in it starts only with `--no-sign-in` (#326).

**TLS** terminates at a reverse proxy (Caddy or similar) in front of the
gateway, which handles certificates. The gateway itself speaks plain WS on
localhost. The container image (#205) ships both.

**Storage:** PostgreSQL (maintainer, 2026-12-21), for users' roles and
profiles (#260): the subject, a role, and the settings with a version, so a
save based on an older version is refused with the stored profile instead of
overwriting it. The gateway migrates its own schema when it connects;
backups are `pg_dump`'s job. The engine credential stays in configuration.
Calls and audio stay in memory until the archive exists.

**Profiles and stored roles (#260, gateway side done; the clients are not).**
The README of `crates/gateway` has the details; the decisions:

- The database is optional and needs signing in. Its URL comes from
  `--database-url-file` or `TRUNKER_DATABASE_URL`.
- Calls and audio never depend on it. The gateway starts while the database
  is down and connects later, since after a power cut the two may come up
  in any order. Each signed-in client's store calls run on a thread of
  their own, so a slow database never holds up the client's audio.
- Signing in waits at most 2 s for the stored role. Without it a user is a
  listener, or an admin if `--admin-subject` names them, until their next
  token.
- `--admin-subject` always wins over the stored role, and is not itself
  stored. Others are recorded as listeners when they first sign in; roles
  are changed in the database until there is a screen for it.
- One client's answers keep the order of its commands, as `profile_failed`
  does not name the one that failed.

**Hosted first.** Because the first deployment is one public instance for
other people, the MVP also needs: sign-up through the OIDC provider (no
passwords held by the gateway), a way to suspend an account, health and
load metrics, and a backup of the profile database. Self-hosters run the
same container with their own provider or the local mode.

## Protocol

One client protocol: **trunker-wire over WebSocket, one binary message per
frame**, Opus audio. Web protocol v1 (raw PCM to every client) retired
with the vanilla page (#253).

**Framing on WebSocket (#250, done).** `--web` serves it at `/wire`. Each
binary message is one whole wire frame, length prefix and kind byte
included: byte for byte what `--serve` writes on TCP, so there is one codec
(and one set of golden fixtures, `clients/packages/protocol/fixtures/`) for
both transports. Client commands travel the same way. A text message, or a
binary one that is not exactly one frame, is a protocol violation and
closes the connection (WebSocket close code 1002); a message longer than
the largest frame closes it with 1009. The server also sends the wire
heartbeat frame after 15 s idle, so a browser client, which cannot see
WebSocket pings, can detect a dead server. Servers accept heartbeat frames
from clients too and ignore them, so a client or gateway may send its own
keepalive. `tools/web_mock.mjs` serves `/wire` as well, from the golden
fixtures, and the protocol package's tests decode it.

**One feed for both transports.** `--serve`'s TCP clients and `/wire`'s
WebSocket clients register in the same hub (`crates/p25/src/hub.rs`):
the same hello, replay of open patches, alerts and calls to late joiners,
subscriptions (`hub::apply_frame`), bounded per-client queues and dropping
of a lagging client. Each frame is encoded once and its bytes shared, so
Opus runs once per call whichever transports are on. `--web` runs the wire
feed even without `--serve`, and a call's audio is encoded only while some
client subscribes to it; a call nobody hears loses its encoder, so a
later subscriber gets a fresh Opus stream.

The per-client queue (240 frames, about 0.45 s of every call's audio at
SRRCS's peak) was sized for wired TCP clients. A phone on Wi-Fi that
stalls longer is dropped and reconnects. Measure it with a phone before
#252 settles on a size (time-based, or larger for WebSocket clients).

**Convergence with web protocol v1 (#251, done).** Everything the vanilla
page reads from `/ws` is on trunker-wire too, so the React app can speak
wire alone. Each addition is an optional field or a new `Command`/`Event`
variant, which older peers skip, so the protocol version stays 1:

- **Systems:** `Hello.systems` lists the systems a server decodes, each
  with its name (as in `CallStart.system` and subscription targets) and,
  when it has an investigate buffer, `investigate.window_s`. An engine
  lists one; a gateway serving several must keep the names unique across
  engines. v1's hello `system` and `investigate` map onto it.
- **Talkgroup table:** a `talkgroups` event after the hello (`--talkgroups`,
  now allowed with `--serve` alone too), in parts of at most 32 KiB of
  JSON so a large table fits the 64 KiB frame limit: part 0 starts a new
  table for its system, and the table is whole at part `parts - 1`. The
  table is loaded at startup and never changes while the engine runs, so
  it is sent on connect only. `/wire/signal` gets the hello alone.
- **Investigate (#236):** the `investigate { call_id }` command; the reply
  is an `investigate_reply` event (v1's JSON) to the asking client alone,
  from the same engine path as v1's request. Without the buffer it is
  refused, as on v1.
- **For the gateway only:** `authenticate { token }` (#204), `profile_get`
  and `profile_put { base_version, settings }` (#260); an engine answers
  each with an `unsupported { command }` event to the sender. What the
  gateway answers is in the two contracts below.
- **Signing in to a gateway (#204, the contract):**
  - `GET /auth/config` answers `{ "issuer", "client_id", "resource" }` when
    the server needs signing in, readable from any origin; `404` means it
    does not (an engine, or a gateway run with `--no-sign-in`). Any other
    answer is an error, never "no sign-in" (#326). The client
    finds the provider's endpoints from the issuer's
    `/.well-known/openid-configuration` and sends `resource` with its
    authorization and token requests.
  - After the upgrade a gateway that needs signing in sends a hello
    alone, with the systems' names but no investigate window (#326; the
    names stay for clients built before it). The client sends
    `authenticate { token }` within 10 s; the gateway answers with the full
    hello and `signed_in { role }`, then the talkgroup table and the
    replay, as it greets a client without auth. The full hello comes before
    `signed_in` so that a client knows the system when it starts.
  - The client sends a fresh token on the open connection before the old
    one expires, for the same user; each is answered `signed_in`.
  - `auth_failed` or `auth_expired` comes just before the gateway closes
    the connection. The client gets a new token before it reconnects.
    `auth_failed` always means the token was refused. A connection closed
    with neither says nothing about the token: the client keeps it and
    tries again with backoff.
  - The access token is in the wire message only: never in a URL, a
    cookie or a log.
- **Profiles over the wire (#260, the contract):** only once signed in, and
  only the user's own. A gateway without a profile store answers
  `unsupported`.
  - `profile_get` is answered `profile { version, settings }`; version 0
    with null settings means none is stored.
  - `profile_put { base_version, settings }` is answered
    `profile_saved { version }`, or `profile` with the stored one when
    `base_version` is no longer current. The client merges its unsaved
    edits into that and puts again.
  - After a save the user's other connections get `profile`.
  - A client takes any `profile` newer than the version it knows and
    ignores the rest, so the order of replies and pushes does not matter.
  - `profile_failed { reason, retry }`: it could not be done.
  - The settings are the clients' JSON; the gateway checks only their size.
- **An admin and other users' libraries (maintainer, 2026-12-25; website
  only for now):** the Library page's "Whose library" menu.
  - `users_get` is answered `users`: everyone but the admin, by the
    provider's subject and the name an admin gave them (`user_name`, at most
    40 characters, empty for none). The name is typed by an admin, never
    taken from the provider; only admins get it.
  - `user_profile_get` and `user_profile_put` are answered `user_profile`,
    `user_profile_saved` as the user's own are, and the user's connections
    then get `profile`. So an admin's save is one more device's save: it
    names itself in `saves`, and everyone's edits merge.
  - `user_failed { reason }` answers what could not be done, and everything
    here from a client that is no admin. The gateway checks the role on
    each command; it follows the user's latest token.
- **Who is connected (maintainer, 2026-12-25; website only):** an admin's
  Status page, `#/status`, asks `gateway_status_get` every 5 s while it
  shows and is answered `gateway_status`; anyone else gets `unsupported`.
  - Per connection: the user, how long, whether it is subscribed to audio,
    bytes sent. Per user: the sums since the gateway started. Nothing is
    stored, and there are no addresses and nothing about what a user
    listens to.
  - Bytes include the network's overhead (76 bytes a message), more than
    half of an audio frame's cost: a call is about 49 kbps, not Opus's 12.
  - So that "subscribed" means something, a client subscribes to no audio
    while its sound is off. With it on it still gets every call (Listen,
    priorities and Replay need them), so a client costs as much as the
    system is busy.
  - Over time (maintainer, 2026-12-25): the gateway notes once a minute how
    many are connected, how many have their sound on and what it sent, for
    everyone together, and keeps a day of it in memory. The page asks
    `gateway_history_get` once a minute and draws the last hour or day.
  - For Prometheus and Grafana, `--metrics-listen` serves the same kind of
    totals on a port of its own, so that a proxy which passes on the whole
    web port does not publish them.
- **Who gets an event:** `investigate_reply`, `unsupported`, `signed_in`,
  `auth_failed`, `auth_expired`, `profile_saved`, `profile_failed`, `users`
  and the `user_...` events go to
  the one client they are about. `profile` goes to the client that asked
  and, after a save, to the same user's other connections. Every other
  event goes to every client.

**Engine link (#257, done):** the same framing, with the engine's
credential in the WebSocket upgrade (see Gateway); engines send events and
audio, the gateway sends heartbeats and the commands it forwards
(`investigate`, later others such as retune, #25).

**TypeScript types are generated from the Rust types** in `trunker-wire`
with ts-rs (decided 2026-12-20; #246, done), so a protocol change is one PR
that updates both sides. `clients/packages/protocol` holds:

- `src/generated/`: one file per wire type, plus `constants.ts` (protocol
  name and version, heartbeat interval, maximum frame length, frame kind
  bytes, audio format). A unit test in `crates/wire` fails when the
  checked-in files differ from a fresh generation.
- `src/framing.ts`: the frame codec, mirroring `crates/wire/src/frame.rs`:
  read a frame from a message or a stream, decode it by kind, encode a
  command with serde's key order so its bytes match Rust's. Unknown frame
  kinds decode as `unknown` and event types newer than the package as
  `unknown_event`, both for the caller to skip, so `Event` stays exact and
  a client's `switch` over it can be exhaustive. A newer call end reason
  reads as `"unknown"`.
- Tests that decode every golden fixture byte for byte, re-encode it, and
  check each fixture's JSON against its generated type, and that decode
  the mock's `/wire`.

The bindings describe the JSON as `JSON.parse` returns it: 64-bit integers
(call ids, hertz, Unix milliseconds) are `number`, fields the server omits
when empty are optional (`?:`), as are the `call_start` fields older
servers left out. `Event::Unknown` is left out (the codec's
`unknown_event` stands for it); `CallEndReason::Unknown` is `"unknown"`.
The wire JSON did not change. Bare integers in Rust get TypeScript names (`TalkgroupId`,
`UnitId`, `Frequency`, `TimestampMs`; `CallId` is already a Rust newtype)
through `#[ts(as = ...)]`, so the Rust API is unchanged too.

### Browser Opus decoding (#249, spike done)

**Decision: libopus in WASM everywhere, WebCodecs only as a fallback.**
The spike set out to prefer WebCodecs `AudioDecoder` and fall back to
WASM; the measurements reversed that order. The module is
`clients/packages/client-core/src/audio/` (`createOpusDecoder`), one
decoder per call, fed that call's packets in order:

- **WASM** (default): the `opus-decoder` package (wasm-audio-decoders,
  0.7.12), libopus compiled to WebAssembly and inlined in its JavaScript,
  so it loads over plain http with no extra fetch. It is imported on first
  use, so Vite puts it in its own chunk: 87 KB, 66 KB gzipped. It decodes
  straight to 8 kHz, bit for bit as native libopus (`p25 listen`) does.
- **WebCodecs** (fallback): used only when WASM will not load (a CSP
  without `'wasm-unsafe-eval'`, iOS Lockdown Mode, which blocks
  WebAssembly) and WebCodecs supports Opus. It also needs a secure
  context. Chromium and Firefox output Opus at 48 kHz whatever rate is
  configured, so this path decimates to 8 kHz with a stateful 180-tap
  Kaiser FIR (`Decimator`) that carries its state across packets.

Why WASM first: WebCodecs costs 10–25 times the CPU of WASM for this
stream. Chromium spends about 131 µs per packet, Firefox about 290 µs, and
the WASM decoder 8–15 µs. About 35 µs of the WebCodecs cost is the
decimation, and the rest is per-chunk overhead (AudioData objects, thread
hops). WASM is also the only backend that works on `p25 trunk --web`,
because a LAN IP over http is not a secure context and WebCodecs and
AudioWorklet need one. It is one code path whose output matches the
native client exactly. Only the fallback depends on a secure context.

Both backends present one interface: `decode(packet)`, `onPcm(samples)`
with 160 Float32 samples at 8 kHz per packet in packet order, `flush()`
and `close()`. A packet that will not decode gives 20 ms of silence and
`onError`, so the cadence holds. A WebCodecs decoder that fails closes and
reports once. Packets never go missing on the wire (TCP, WebSocket), so
there is no loss concealment. A client that joins mid-call starts a fresh
decoder at whatever packet comes first, and libopus converges within a
packet or two.

**Test packets come from the Rust encoder.**
`crates/wire/tests/opus_fixtures.rs` encodes 3 s of synthetic signal with
`p25 trunk`'s encoder settings:

| Time | Segment |
|------|---------|
| 0–1 s | Chirp from 300 Hz to 3.4 kHz |
| 1–2.4 s | IMBE-like harmonic voice with formants |
| 2.4–2.6 s | Silence |
| 2.6–3 s | 1 kHz tone |

The packets are written as wire audio frames to
`clients/packages/client-core/test/fixtures/opus/`, with the source PCM
and native libopus's decode beside them. Encoders are not bit-exact
across platforms, so the packets are checked in and re-encoded only with
`TRUNKER_REGENERATE=1 cargo test -p trunker-wire --test opus_fixtures`.
The Rust test checks that this build's libopus still decodes them to the
reference. `trunker-wire` has libopus as a dev-dependency only.

**Measured** (2026-12-21) with the fixture packets, headless Playwright
browsers on Linux (WSL2, 32 threads), `opus-decoder` 0.7.12. CPU is the
whole browser process tree while it decodes 30,000 packets (600 s of
audio). Latency is the time from one packet's `decode()` to its `onPcm`.

| Browser, context | Backend | CPU per packet | One live call | Latency (median / p95 / max) | Output vs native libopus 8 kHz |
|---|---|---|---|---|---|
| Chromium 156, localhost (secure) | WASM | 9.7 µs | 0.05% of a core | <0.1 / 0.1 / 2 ms | bit-identical |
| Chromium 156, localhost (secure) | WebCodecs | 131 µs | 0.66% | 0.1 / 0.2 / 4.9 ms | same spectrum (54–65 dB), different phase |
| Chromium 156, LAN IP over http | WASM (WebCodecs absent) | 8.3 µs | 0.04% | <0.1 / 0.1 / 0.8 ms | bit-identical |
| Firefox 157, localhost (secure) | WASM | 12.0 µs | 0.06% | 0 / 0 / 1 ms (1 ms timer) | bit-identical |
| Firefox 157, localhost (secure) | WebCodecs | 290 µs | 1.45% | 0 / 1 / 16 ms | same as Chromium |
| Firefox 157, LAN IP over http | WASM (WebCodecs absent) | 14.7 µs | 0.07% | 0 / 0 / 1 ms | bit-identical |

- **Raw WebCodecs output.** At 48 kHz, both browsers' WebCodecs output
  is bit-identical to libopus's own 48 kHz decode: they run libopus too.
  Its phase differs from the 8 kHz decode because libopus's upsampler
  does not have linear phase. That is inaudible, so the comparison uses
  magnitude spectra.
- **Packet edges.** No packet boundary has a sample step larger than the
  steps inside packets, on either backend. The largest edge step is 0.83
  to 0.99 times the largest inner step on the chirp, voice and tone.
- **Decoder creation.** Creating a WASM decoder takes 4–13 ms cold
  (compiling the module) and 0.1 ms warm (the module is cached). The
  first call pays the cold cost.

Phones are slower than this desktop. Even at 10 to 20 times slower, the
WASM path stays well under 1% of a core per call. Measure on the
maintainer's Android phone during #252, on the LAN page, which uses WASM.

**Support** ("measured" rows are the table above; the rest are from
documentation, with sources below the table):

| Target | WASM decoder | WebCodecs `AudioDecoder` (secure context only) | AudioWorklet (secure context only) | Status |
|---|---|---|---|---|
| Chrome / Edge desktop | yes | yes, Opus, 48 kHz out | yes | measured (Chromium 156) |
| Firefox desktop | yes | yes since 130, Opus, 48 kHz out | yes | measured (Firefox 157) |
| Safari macOS | yes | since 26; Opus not documented | yes since 14.1 | documented, not measured |
| Safari iOS / iPadOS | yes, except in Lockdown Mode | since 26; Opus not documented | yes since 14.5 | documented, not measured |
| Android Chrome | yes | yes since 94 | yes | documented, not measured |
| Android WebView (Capacitor) | yes | yes since 94, follows Chrome | yes | documented, not measured |
| Firefox Android | yes | no | yes | documented, not measured |
| WebView2 (Tauri, Windows) | yes | yes, follows Chromium Edge | yes | documented, not measured |
| WKWebView (Tauri macOS, Capacitor iOS) | yes, except in Lockdown Mode | follows Safari 26; Opus not documented | yes | documented, not measured |

Sources:
[MDN browser-compat-data, `api/AudioDecoder.json`](https://github.com/mdn/browser-compat-data/blob/main/api/AudioDecoder.json)
and `api/AudioWorklet.json`;
[WebKit, Safari 26.0 features](https://webkit.org/blog/17333/webkit-features-in-safari-26-0/),
which adds AudioDecoder but names no codecs;
[WebKit bug 273824](https://bugs.webkit.org/show_bug.cgi?id=273824),
WebAssembly blocked in Lockdown Mode.

Every target runs the WASM path, so Safari's unclear Opus support in
WebCodecs matters only for the fallback. A Capacitor or Tauri app serves
its page from a secure origin (`https://localhost`, `capacitor://`,
`tauri://`), so it would get AudioWorklet too.

**Playout** stays as `crates/p25/web/audio.js` does it today: one
continuous stream that pulls samples from a per-call queue (jitter buffer,
fades, a stateful resampler when the context will not run at 8 kHz). It
never plays one AudioBuffer per packet, because the browser resamples each
buffer on its own and every 20 ms edge clicks. Where AudioWorklet exists
(a secure context), the stream is an AudioWorkletNode. On plain http it is
a ScriptProcessorNode, which is deprecated but still in every engine. The
decoder runs on the main thread either way: about 10 µs a packet does not
need a worker. #252 builds this playout in `client-core`.

**Licences.** `opus-decoder` and `@wasm-audio-decoders/common` are MIT,
`simple-yenc` is MIT, `@eshaz/web-worker` is Apache-2.0, and libopus,
compiled into the WASM, is BSD-3-Clause. The inflate code (puff) is under
the zlib licence. All of these are compatible with MIT OR Apache-2.0, and
no GPL code is involved. BSD-3-Clause requires that binary redistribution
carry libopus's copyright notice, and the npm tarball ships no LICENSE
file. The built web app therefore needs a third-party notice before it
ships beyond the LAN.

## Clients

### Repository layout

The clients live in this repository, in a plain pnpm workspace next to the
Cargo workspace. Turborepo is left out until build times call for a cache
(decided 2026-12-20):

```
clients/
  apps/
    scanner-web/   Vite SPA: the scanner. Served by the gateway and by --web
    mobile/        Capacitor shell around scanner-web's build
    desktop/       Tauri shell: same build; engine in-process (fat) or remote (thin)
  packages/
    protocol/      TS types generated from trunker-wire
    client-core/   connection, reconnect, scanner/focus logic, audio scheduling; no React
    ui/            React + Tailwind components
    auth/          OIDC + PKCE, with web, Capacitor and Tauri redirect adapters
    platform/      interface: audio output, storage, notifications, secure token storage
```

Only `apps/mobile`, `apps/desktop` and the adapters in `platform/` and
`auth/` know which wrapper they run in. Because the UI is plain web, a
wrapper can be swapped (for example Tauri mobile instead of Capacitor)
without touching the rest.

### Where scanner logic runs

- **On the device:** the moment-to-moment choice of what plays (scan, hold,
  priority, Continue, replay). It needs low latency and differs per device.
  `scanner.js` is already pure logic with no DOM; it ports to TypeScript in
  `client-core` with its tests.
- **On the gateway:** the profile data that drives it, and anything that must
  work while the app is closed: deciding which emergency or priority events
  deserve a push notification.

### Scanner core in client-core (#252, done)

`scanner.js` and the DOM-free half of `audio.js` and `app.js` are ported to
TypeScript in `clients/packages/client-core`, behaviour unchanged, with every
test of `scanner.test.mjs` and `audio.test.mjs` ported one for one. The
vanilla page kept its own copies until #253 removed it.

- `src/scanner/`: `Scanner` (scan, hold, Hold dept., priority, Continue,
  Delay, avoid, emergency alerts, Recent, investigate state), `AudioStore`
  (decoded PCM per call for Replay), settings (`parseSettings`, stored under
  `trunker.scanner.v1.<system>` as before, so a browser's settings carry
  over), and `ScannerSession`, which joins them to a connection and runs the
  scanner's clock.
- `src/audio/`: `Stream`, `Mixer8k` and `Resampler` (`playout.ts`), and
  `ScannerAudio`: one Opus decoder per call (closed at call end, after a
  flush), every clear call's PCM kept for Replay, the playing call or a
  replay clip mixed into one 8 kHz stream behind `render(out)`. The
  AudioWorklet or ScriptProcessor, the volume and the anti-image lowpass
  stay in the app (#253).
- `src/platform/storage.ts`: a `KeyValueStorage` (get and set a string by
  key) with an in-memory implementation.
- `WireConnection` sends a given audio subscription after every hello (so a
  reconnect resubscribes), changes it with `subscribe`, retries at once with
  `retryNow` (a phone waking up), and pairs `investigate(callId)` with its
  `investigate_reply` by call id. The scanner subscribes to every call, as
  v1 sent every client all audio: it may switch to any call at once, and
  Replay covers every clear call heard.

The inputs changed with the protocol, not the selection: call events are
trunker-wire's (the same JSON as v1); the system name and investigate window
come from `hello.systems` (the first system, or one named); `talkgroups`
parts build one table, part 0 starting it afresh; a scanner following one
system ignores another system's calls and tables; audio is Opus, decoded
per call, where v1 sent PCM.

Still open: the per-client queue size for WebSocket clients (measure a
phone on Wi-Fi at peak) and the Android and Safari decoder numbers, both on
the maintainer's phone with #253's page.

### The React scanner (#253)

Done: `clients/apps/scanner-web` has the scanner screen of the desktop v2
board on client-core's `ScannerSession`. The maintainer signed it off on
2026-12-21, and the vanilla page, web protocol v1 and `/ws` are gone.
`p25 --web` serves it at `/app/`, where `/` redirects; the signal
debugger moved to `/app/#/signal` (hash routes, so the server serves one
`index.html`). `tools/web_mock.mjs` serves the build at `/app/` and speaks
#251's `/wire`.

- **Role.** No login on the LAN: the page runs as admin (`LAN_ROLE`); the
  role decides panels and controls (Signal and Investigate are admin
  only), never data. Behind the gateway the role comes from the profile
  (#204). Unit IDs show wherever the server sent them.
- **Audio.** One AudioContext pulls `ScannerAudio.render`: an AudioWorklet
  in a secure context (the worklet keeps about 100 ms queued and asks the
  page for 25 ms chunks), a ScriptProcessorNode on plain http; 8 kHz when
  the browser allows, else client-core's `Resampler` and two 3.6 kHz
  lowpasses, as `audio.js`. Started by a click on Start audio.
- **Settings** go to localStorage through a `KeyValueStorage` adapter under
  the vanilla page's keys, so they carry over between the two pages.
- The screen's logic is plain `.ts` (`src/scanner/view.ts`, `store.ts`)
  that the tests drive with a Scanner and a fake socket; the components
  only render it.

### Auth in each client

Every client is a public OIDC client using the authorization-code flow with
PKCE:

- web: redirect to the provider and back;
- mobile: the system browser, returning through a deep link;
- desktop (remote mode): the system browser, returning through a deep link or
  a loopback redirect.

The access token goes to the gateway in `authenticate`. Mobile and desktop
keep the refresh token in the platform's secure storage.

### Desktop fat client

Tauri, because its backend is Rust: the engine runs in-process (or as a `p25`
sidecar), with SDR access through the existing `soapy`/`sdrplay` features.
In local mode the UI talks to the in-process engine over the same protocol,
so the React app does not know which mode it is in. The Windows build keeps
its file-and-SDRplay-only constraint.

### Mobile

Capacitor, from the same bundle. Native work (#184):

- background audio with the screen locked: the iOS `audio` background mode,
  an Android foreground service with a media notification;
- lock-screen and media controls;
- staying connected in the background;
- push notifications (later).

**Background audio with the screen locked is the biggest risk in this
design**, on iOS most of all. Spike it before building the mobile app:
Android first (#247, the device on hand), then iOS (#248).

#### Android (#247, built; no phone has run it yet)

`clients/apps/mobile` builds, and its logic is tested off the device. That it
plays for 30 minutes behind a locked screen is argued from the source code of
Chromium and Android, not observed. Its README has the trial to run.

Everything stays in the WebView: socket, scanner logic, Opus and Web Audio.
Three things can stop it, and each has one answer:

| What stops it | Answer |
|---|---|
| Chromium freezes a page that has been hidden and silent for a minute, and a scanner is silent between calls. This is most likely what ended the Chrome tab trials (#286). | While it plays, the WebView does not pass on that its window is hidden (`ScannerWebView`). |
| Android freezes or ends an app in the background, and Doze cuts its network. | A `mediaPlayback` foreground service, started when the app connects, in sight. |
| The processor sleeps: Web Audio closes the sound device after 30 s of silence. | The service holds a wake lock. |

- **The session says "playing" through silences and reconnects.** Android
  stops treating a service as a media service after ten minutes of pause.
  Pause is mute, and a pause of nine minutes ends the service.
- **The first answer leans on behaviour, not on a documented promise.** The
  WebView updates by itself, so the app logs its version and whether the page
  was visible, frozen, silent or disconnected. Diagnostics, at the bottom of
  the app's page, turns the log into a sentence.
- **If that log shows the page alive but the sound dead,** a native audio
  output takes the place of `AudioOutput`; if it shows sockets dying, a
  native socket goes in through `createSocket`. Neither helps a frozen page,
  so neither was built first.
- **The server must have sign-in.** `/wire` takes a foreign origin only then,
  and the app's origin is `https://localhost`. The app also refuses a server
  whose `resource` is on another origin. Requests for signing in use native
  HTTP, which no cross-origin rule touches.
- **It targets Android 16.** Apps that target 17 need a further permission to
  reach a server on the local network. A public build would have to ask.
- **Whatever restarts the activity ends the sound**, since the page goes with
  it. The manifest declares every configuration change that can be. A new
  wallpaper or theme (`assetsPaths`) is declarable only since Android 16, so
  on older versions it may still stop the scanner at the next look at it.
- **Not measured:** battery use overnight, and whether the first syllable
  after a long silence is lost while the sound device opens. **Known gap:**
  the Library's Backup download probably does nothing in a WebView.

#### iOS (#248, built; simulator only)

The same page and the same plugin interface (`native.ts`), with the native
side in Swift. **It has not run on a device, so the question of #248 is still
open.** What is there:

- The `audio` background mode, an `AVAudioSession` of category playback, Now
  Playing and the lock screen's buttons.
- The page declares its sound as playback (`navigator.audioSession`), because
  Web Audio is otherwise ambient sound to iOS, which locking the screen stops.
- Tokens in the Keychain, readable while locked, and cleared at the first
  start after installing, since the Keychain outlives a deleted app.
- Signing in through `ASWebAuthenticationSession`, with Android's redirect URI.
- The same log and Diagnostics as Android.

A device can fail in ways Android does not:

| What may stop it | What to try next |
|---|---|
| WebKit suspends a hidden page's process that makes no sound, and a scanner is silent between calls. Unlike on Android, an app cannot tell its web view that it is still visible. | Keep the output just above silence, below hearing. If the page still stops: socket, scanner logic, Opus and `AVAudioEngine` in Swift, a far larger job. |
| WebKit plays from a process of its own, so iOS may not take the app for the one playing: no lock screen controls, or none that work. | A native output fed by the page. |

## Library, scan lists and re-import

Terms, as the desktop mockups use them:

- **Department**: who talks. Starts from a RadioReference category; the user
  can rename, split, merge, reorder and move talkgroups between departments.
- **Type**: what kind of traffic (Law Dispatch, Fire Tac), from
  RadioReference's Tag column.
- **Scan list**: what the user wants to hear: departments × types, minus
  talkgroups unticked by hand. *Everything* is a special list: every call,
  including talkgroups not in the library.
- **Never listen**: per talkgroup, left out of every list, Everything included.

**Ownership (maintainer, 2026-12-20):** one library per user, stored in their
profile. Each user imports RadioReference data themselves: nothing imported
by one user is served to another. A library keeps the values of its own last
import plus the user's overrides. Everything is keyed by talkgroup number,
never by name.
Until the gateway exists, the library is stored on the device (#255);
it moves into the profile with #260.

**On the device (#255).** `client-core/src/library/` holds the model as pure
functions, an overlay on the talkgroup table stored under
`trunker.library.v1.<system>`; the Library screen is `#/library`. Where it
goes beyond the terms above:

- Types only narrow a list, and none picked means every type: a table may
  have an empty Tag column, as RadioReference's web service leaves it.
- "Not in a department" can be picked like a department.
- Several lists may be on; a call plays when any of them has it. Turning a
  list on turns Everything off.
- The order of the lists is the order waiting calls play in, after
  emergencies and priorities (maintainer, 2026-12-21). It never cuts into
  a playing call or the Delay.
- The first library keeps what played before: Everything, or one list of
  the departments the user had left ticked.
- Talkgroups without a category cannot be moved into a department yet; the
  inbox (#262) is where they will be placed.
- A category that appears later gets a department in no list.
- The department editor has a filter and "select all shown", for splitting
  a category of a hundred talkgroups.
- Edits are a draft until Save (maintainer, 2026-12-24): what plays changes
  only then, and leaving with unsaved edits asks first. Saving merges the
  draft as two devices' edits are merged. In the app this covers the list
  and department screens; order, on or off, and import on the Library's
  first screen apply at once.
- A scan list splits as a department does: the picked talkgroups move to a
  new list beside it, and the original leaves them out.

**RadioReference import (maintainer, 2026-12-20):** the web service takes the
application's API key plus the user's own RadioReference credentials (#206).

- The API key is the gateway operator's secret, in gateway configuration:
  never in this repository (it is public, so self-hosters bring their own
  key) and never sent to a client.
- The user's credentials are entered for each import, used for that request
  and discarded. They are never stored or logged. Scheduled re-imports would
  need stored, encrypted credentials; not planned.
- A RadioReference CSV upload (the export `--talkgroups` reads) stays as the
  path without a premium account, through the same review.

**Splitting a department** adds the new department to every scan list that
used the original, so nothing the user listens to goes quiet (maintainer
approved).

**Re-import is a reviewed diff (option B, maintainer, 2026-12-20).** A new
import is compared with the same user's previous import and their overrides:

| RadioReference changed the field | The user overrode it | Shown as |
|---|---|---|
| no | either | nothing |
| yes | no | a change, ticked |
| yes | yes | a conflict, side by side, unticked |

- A new talkgroup goes to the department its category maps to, or to the
  **inbox** when the user has split that category.
- A removed talkgroup is labelled "No longer in RadioReference", never
  deleted for the user.
- A declined change is remembered by its value, so it returns only if
  RadioReference changes the field again.
- The RadioReference CSV carries category names, not ids: a category rename
  looks like every member moving. The review groups that as one rename.
- The inbox also holds talkgroups **heard on air but not in the library**.
  The gateway records first and last heard once; each user's inbox shows the
  ones they have not placed.

The diff is one pure function (previous import, new import, overrides) → changes,
covered by table-driven tests. It needs the gateway's storage, so it lands
with or after the gateway MVP.

**Managing for someone else.** A user can grant another user edit rights on
their profile ("manage my profile"), and revoke them. The manager switches to "Managing: <name>" and edits
that library, its scan lists and priorities, and does its reviews. The
manager sees with their own role; the profile's owner keeps theirs. Changes
are labelled with who made them. A live link (following another library) is
deferred.

**Imports and copies across profiles (maintainer, 2026-12-20):**

- An import into a managed profile may use the manager's RadioReference
  credentials. Credentials are never stored, so an import succeeds exactly
  when the account behind them has premium access and the web service
  returns data.
- "Copy my setup to" copies a user's library, scan lists, priorities and
  avoids to a profile they manage. The copy is independent afterwards.

## Content rules the gateway enforces

Going public raises the stakes of the existing rules, so the gateway enforces
them, not just the clients:

- Encrypted calls carry no audio, from the engine onward. Labelled, silent.
- No location data in any message, log or profile.
- No unit-ID-to-person table: profiles hold talkgroup names and settings,
  never unit aliases.
- **Unit IDs only to operators and admins.** For a listener's socket the
  gateway sends `call_start` with `source` cleared and drops any
  `call_update` whose only change is `source` (built, #258: the gateway
  encodes a listener's events itself, from the fields it knows). Clients never hide unit IDs
  themselves: a listener's client never receives them.
- Admin and debug data (signal page, raw IQ) only to the admin role.

## Toolchain impact

- CLAUDE.md's gates gain `pnpm -C clients install --frozen-lockfile`,
  `pnpm -C clients -r typecheck` and `pnpm -C clients -r test` (#245; a
  `build` gate joins when `scanner-web` exists). Until #245's hosted CI
  workflow lands, the local gates are the gates: "CI fails" in the client
  issues means they fail.
- **Node runs TypeScript directly** (type stripping, Node 22.18+), so
  packages need no build step for their tests, and `tsc` only checks
  (`noEmit`). The price: only erasable syntax (`erasableSyntaxOnly`), and
  relative imports name the `.ts` file. TypeScript and `@types/node` are
  pinned exactly; pnpm is pinned with `packageManager`, and Node 22 with
  `clients/.nvmrc`.
- **ts-rs, not schemars plus a JSON Schema generator** (#246): one derive
  on the types that already define the JSON, which reads their `serde`
  attributes, so there is no intermediate schema and no second tool to
  pin. It is a dev-dependency used only under `cfg(test)`, so
  `trunker-wire` gains no dependency for its users (the WASM and desktop
  clients included). `CallId` is a plain newtype, which serde_json writes
  as its number, so ts-rs reads every serde attribute on the wire types
  and the wire crate's tests build without warnings. The generated files
  and fixtures are checked out with LF line endings (`.gitattributes`), so
  the byte-for-byte staleness tests pass on Windows too.
- `--web` embeds the built `scanner-web` bundle through a `web-ui` Cargo
  feature that embeds `clients/apps/scanner-web/dist` and fails the build
  with a clear message if it is missing. Decided 2026-12-20: the feature is
  **on by default** since the vanilla page retired (#253);
  `--no-default-features` builds (Windows among them) never need Node and
  have no page unless they add it. `dist/` is built, never checked
  in.
- `tools/web_mock.mjs` stays the no-radio development server: it serves
  synthetic calls over trunker-wire at `/wire`, replaying the golden fixtures' hello and Opus packet, so it
  needs no Opus encoder.

## Phases

Each phase is a round with the usual gates. The epic (#264) tracks them;
issues inside a phase can run in parallel unless one says it depends on
another.

0. **Design.** This doc and the desktop mockups (`docs/mockups/scanner-clients/`).
   Done; the phone layout is #256.
1. **Spikes:** Android background audio (#247) first, then iOS (#248);
   Opus decoding in browsers and WebViews (#249).
2. **Foundations and protocol convergence:** the `clients/` workspace and CI
   (#245); TS types generated from wire (#246); wire over WebSocket with Opus
   on `--web` (#250); talkgroups, Investigate and reserved auth and profile
   messages in wire (#251).
2b. **Signal debugger first (#203, maintainer, 2026-12-20).** The engine's
   signal feed (below), then the debugger as the first React screen: it
   needs no scanner logic, library or profiles, exercises the whole new
   stack (wire over WebSocket, generated types, Vite), and feeds the
   decoder work (#201). On the LAN it sits behind the hidden debug flag;
   behind the gateway it is admin only (#258).
3. **React scanner on the LAN:** `client-core` (#252); scanner-web at parity,
   retiring the vanilla page and web protocol v1 (#253); the `web-ui` Cargo
   feature (#254); the library UI with device storage (#255); the phone
   layout, designed with the maintainer (#256).
4. **Gateway MVP, first public exposure:** engine link and fan-out (#257);
   auth and roles (#204); content rules (#258); TLS, limits and operations
   (#259); profiles (#260); container (#205).
5. **Library on the gateway, and mobile:** RadioReference import and reviewed
   re-import (#206); heard-on-air registry for the inbox (#262); managed
   profiles (#261); the Capacitor app (#184).
6. **Desktop fat client** (Tauri, #263).
7. **Later:** push notifications (#184 step 3), focus model hold-busting
   (#177), archive (#189).

## Signal debugger (#203)

Decided with the maintainer, 2026-12-20, on the approved board
(`docs/mockups/scanner-clients/SignalDebugger.dc.html`; the board's numbers
and labels are illustrative, the engine's are the truth):

- **Developer tuning never touches what listeners hear.** The knobs drive a
  **shadow receiver**: a second receive chain for the inspected channel, fed
  the same channelizer output, alive only while the panel is open. The page
  shows live and shadow side by side (constellation, MER, frame classes).
  Listeners keep the live receiver. Knob changes are session only and
  logged, and the knobs appear only with the hidden debug flag; a default
  changes only through a measured round on the gold recordings.
- **SNR and MER are separate measurements.** SNR comes from the spectrum
  (carrier against the noise floor around it); MER from the constellation
  (symbol error vector). On simulcast the gap between them is the
  diagnosis: high SNR with poor MER is multipath distortion (#201), low SNR
  is a weak signal.
- **Knob names and values come from the engine**, for the inspected
  channel's loop profile (control or voice), not from the client.
- **Frame classes** come from the decoder's own frame quality: clean,
  corrected, repeated, fill and encrypted directly; *lost* is frames missed
  in a sync loss; *muted* is frames the vocoder silenced after too many
  repeats. Counted only while an admin subscribes (quality stays a debug
  tool).
- **The receiver log holds receiver events only**: nothing about a user's
  library, and no unit IDs.
- The feed costs nothing when nobody watches: off until subscribed, capped
  rates, frames dropped for a lagging client.

## Open questions for the maintainer

Answered 2026-12-20: the February plan is superseded; the gateway is both
hosted and self-hosted, hosted first; clients live in this repository; unit
IDs go to operators and admins only. See "Decisions so far".

**UX (to design together, with mockups)**

1. Which scene leads: the desk (stereo hold, many panels) or the phone in a
   pocket (lock screen, one hand)? It sets the layout every other screen
   follows.
2. Screen map: Scanner (now playing, active, recent); Talkgroups and
   departments; History and replay; Settings and profile; Signal (admin).
   Anything missing or not wanted?
3. How the #177 focus model (hold at system, department or talkgroup;
   hold-busting policies; instant replay) appears in the UI.
4. ~~Multiple systems~~: one system per gateway for now (maintainer,
   2026-12-20); a gateway fed by several SDRs on different systems is later.
5. ~~Desktop mockups~~: approved (maintainer, 2026-12-20). The boards
   (scanner, library, import, inbox, people and access) are in
   `docs/mockups/scanner-clients/`, with the admin signal debugger (#203),
   which is desktop only: no phone layout (maintainer, 2026-12-20). The
   phone layout is next (#256).
