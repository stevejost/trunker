# scanner-web

trunker's React web client: Vite, React, TypeScript and Tailwind. It will
hold the scanner (#253); so far it holds the Signal screen (#203) and
the shared header. Design:
`docs/plans/2026-12-20-scanner-clients-design.md`; the approved board is
`docs/mockups/scanner-clients/SignalDebugger.dc.html`. The signal screen
is documented in `docs/TUNING.md` ("Signal page") only.

The page talks trunker-wire over a WebSocket at `/wire/signal` on its own
origin (`@trunker/client-core`'s connection, `@trunker/protocol`'s codec):
the signal-only endpoint, which sends no events and no audio, so the
socket never carries a unit ID (#280). It subscribes to the signal feed; a
server without the feed answers `refused` / `not_enabled`, and the page
says so.

## Build

From the repository root:

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients --filter @trunker/scanner-web build    # writes dist/
cargo build --release -p p25 --features web-ui         # embeds dist/
```

`p25 --web` then serves the app under `/app/` (the vanilla page stays at
`/`). The `web-ui` feature is off by default, so builds without it never
need Node; with it and no `dist/`, the build stops and names the command
above.

## Develop against a running engine

Run a decode with the web server on (for the signal screen, as
`docs/TUNING.md` "Signal page" says), then the Vite dev server, which
proxies `/wire` and `/wire/signal` to it (`TRUNKER_WEB`, default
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
types, so there is no test runner to install or configure. The screen's
logic lives in plain `.ts` modules under `src/signal/` (message to state,
waterfall memory, axis and mirror maths, knob grouping and sliders,
refusals, frame classes, the log), which the tests drive with the
engine's golden frames; the React components (`.tsx`, which Node cannot
strip) only render that state. Vitest would add a second toolchain for no
test that needs it.

## Layout

- `src/signal/`: the pure logic; `store.ts` turns wire messages into the
  view state and keeps the canvases' bounded buffers (waterfall tiers,
  loop series, point trails).
- `src/components/`: React components. Canvases redraw in an animation
  frame when their data changes, never through a React render per point
  (`canvas.ts`).
