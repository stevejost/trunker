# scanner-web

trunker's React web client: Vite, React, TypeScript and Tailwind. It
holds the scanner (#253), its landing screen at `#/`, the Library (scan
lists and departments, #255) at `#/library`, and the Signal
screen (#203, admin only) at `#/signal`, under a shared header. Design:
`docs/plans/2026-12-20-scanner-clients-design.md`; the approved boards
are `docs/mockups/scanner-clients/ScannerDesktop.dc.html` and
`SignalDebugger.dc.html`. The signal screen is documented in
`docs/TUNING.md` ("Signal page") only.

The scanner runs client-core's `ScannerSession` on `/wire` (calls, Opus
audio, talkgroups, Investigate) for the page's life; the Signal screen
opens `/wire/signal` while it shows, as `docs/TUNING.md` describes. Both
speak trunker-wire over a WebSocket on the page's own origin. On the LAN
there is no login and the page runs as admin (`src/role.ts`).

## Signing in to a gateway

At startup the page asks its server for `/auth/config`. `p25 --web` and a
gateway without auth answer 404 and nothing changes. While the server
does not answer, or fails, the page says so and keeps asking. A gateway that needs
signing in (#204) gives the OpenID provider: the page then shows a sign-in
panel until the user has been to the provider and back, the header shows
the role the gateway gave, with Sign out, and the session authenticates
with `@trunker/auth` as its token source. Signing in needs https (or
localhost). `packages/auth/README.md` has the provider's setup, and why
tokens are kept in `sessionStorage`, so per tab.

## The library and settings, signed in

Signed in to a gateway that keeps profiles (#260), the user's library,
priorities, avoids (Never listen too), Delay and Skip times follow them to
every device; volume and collapsed panels stay on this one. The logic is in
client-core's `profile/`:

- Edits are saved a moment after the last one. Without a connection they
  are kept in this browser and saved later; the Library's Backup panel says
  when something is not saved, and why.
- **Edits on two devices** are merged item by item (`merge.ts`). When both
  changed the same item, the edit saved last wins, but a deletion always
  loses to an edit.
- **First sign-in:** what this browser had moves into a profile that has no
  library. When the profile has one, it wins, and the browser's library and
  settings are kept, unused, under `trunker.before-sign-in.v1.<system>` in
  localStorage. That entry's text, saved to a file, can be imported on the
  Library page. Edits made after signing in go into the profile either way.
- **The copy in this browser** (`trunker.profile.v1.<server and user>`)
  belongs to one user on one server, and all of that user's tabs share it.
  Signing out saves what is not saved yet, for up to 5 s, then removes the
  copy; when it cannot save, as offline, it asks before it loses the edits.
  The user's other tabs in this browser are signed out too, and keep nothing.
- **A gateway that lost its database**, or restored an old backup, gets the
  settings back from each device that reconnects: what either has is kept,
  so something deleted since the backup can come back.
- Settings saved by a newer version of the app are never written over.

On the LAN, with `p25 --web`, and with a gateway that keeps no profiles,
the library and settings stay in this browser, as before.

## Build

From the repository root:

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients --filter @trunker/scanner-web build    # writes dist/
cargo build --release -p p25                           # embeds dist/
```

`p25 --web` then serves the app under `/app/`, and `/` redirects there. The
`web-ui` feature is on by default; without `dist/` the build stops and
names the command above. Builds without the feature never need Node.

## Error reports

A build with `SENTRY_DSN` set reports errors and load times to that
[Sentry](https://sentry.io) project, as version `SENTRY_RELEASE`; any other
build holds no Sentry code. A report has the signed-in user's ID, the IP
address, the browser, the screen shown, and the addresses of requests
without their queries. It leaves out headers, cookies, bodies, console
lines and clicks, and there is no replay and no screenshot
(`src/platform/monitoring.ts`).

The server must let the page connect to the project: a gateway with
`--csp-connect-src` (its README, "Security headers"). `p25 --web` lets the
page connect to itself only, so embed a build without a DSN there.

`dist/` then holds source maps (`*.map`). Upload them and do not serve
them: `sentry sourcemap upload ORG/PROJECT dist`, then delete them.

## Try it without a radio

`tools/web_mock.mjs` serves the built app at `/app/`, with a loop of synthetic calls (an emergency, an encrypted
call, a patch) on `/wire`:

```bash
pnpm -C clients --filter @trunker/scanner-web build
node tools/web_mock.mjs --start-in 5    # http://127.0.0.1:8089/app/
```

`--busy` adds rush-hour traffic (about ten calls at once, some with long
names), for checking that the layout holds still.

Audio starts on Start audio. On `127.0.0.1` the page is a secure context
and plays through an AudioWorklet; from another machine on plain http it
falls back to a ScriptProcessorNode.

## Develop against a running engine

Run a decode with the web server on (for the signal screen, as
`docs/TUNING.md` "Signal page" says), then the Vite dev server, which
proxies `/wire` (and the paths under it) and a gateway's `/auth` to it (`TRUNKER_WEB`, default
`127.0.0.1:8080`):

```bash
p25 trunk --input <file> --center-freq <Hz> --frequency <CC Hz> --web 127.0.0.1:8080
TRUNKER_WEB=127.0.0.1:8080 pnpm -C clients --filter @trunker/scanner-web dev
```

and open `http://localhost:5173/app/`. A file plays at air speed under
`--web`. The proxy keeps the browser's `Origin` and `Host` as the dev
server's, which is what `p25`'s same-origin check on `/wire` compares.
`pnpm … preview` serves a built `dist/` with the same proxy. `--web` has
no authentication: keep it on the LAN.

## Tests

```bash
pnpm -C clients --filter @trunker/scanner-web typecheck
pnpm -C clients --filter @trunker/scanner-web test
```

The tests use `node --test`, like the other packages: Node strips the
types, so there is no test runner to install or configure. The screens'
logic lives in plain `.ts` modules: `src/scanner/` (what each panel shows,
from client-core's Scanner; the store behind React), `src/audio/pull.ts`
(the worklet's buffer sizes and the meter) and `src/signal/` (message to
state, waterfall memory, axis and mirror maths, knob grouping and
sliders, refusals, frame classes, the log). The tests drive them with a
Scanner fed synthetic events, a fake socket and the engine's golden
frames; the React components (`.tsx`, which Node cannot strip) only
render that state. Vitest would add a second toolchain for no test that
needs it.

## Layout

- `src/scanner/`: the scanner's view (`view.ts`) and its store
  (`store.ts`: the session, the output, a version for React), each active
  call's fixed place in Active now (`slots.ts`), and which panels are
  collapsed, kept in storage (`layout.ts`).
- `src/audio/`: the Web Audio output (`output.ts`) and its pure parts
  (`pull.ts`).
- `src/platform/`: the localStorage adapter for client-core's settings,
  and the browser's part of signing in (`browser-auth.ts`).
- `src/sign-in.ts`: what the sign-in panel and Sign out do.
- `src/signal/`: the signal screen's pure logic; `store.ts` turns wire
  messages into the view state and keeps the canvases' bounded buffers
  (waterfall tiers, loop series, point trails).
- `src/components/`: React components; `scanner/` holds the scanner's.
  Canvases and the level meter redraw in an animation frame, never
  through a React render per point (`canvas.ts`).
