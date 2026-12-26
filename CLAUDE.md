# CLAUDE.md

Guidance for AI agents working on trunker. Keep this file short and factual. Detailed design lives in `docs/`.

## What trunker is

trunker is a clean-room Rust decoder for APCO Project 25 (P25) trunked radio. It aims to be the best open P25 implementation, proven by measurement against the gold recordings and, later, by a head-to-head benchmark (#160). It has grown from a control-channel CLI into a scanner engine:

```
SDR or IQ file → channelizer (per-channel NCO + decimation) → CQPSK/C4FM demod → P25 protocol
  → CallStream (calls, events, IMBE audio) → JSON lines / wire feed (--serve TCP, --web /wire) / recorder
  → clients: p25 listen (audio), p25 monitor (TUI), the --web page; later a public gateway
    with web, Capacitor mobile and Tauri desktop clients (docs/plans/2026-12-20-scanner-clients-design.md)
```

The binary is `p25`. Its commands:
- `cc`: decode one control channel.
- `trunk`: decode a wideband capture or a live SDR, following the CC and every voice channel in the band.
- `listen`: a wire client that plays calls.
- `monitor`: a TUI.
- `devices`: list SDRs.
- `find`: scan a capture or live band for P25 control channels and print a `trunk` command for each site.
- `debug`: developer diagnostics and the tuning bench.

The first target system is Sacramento SRRCS: P25 Phase 1, CQPSK simulcast, NAC 0x5FC. Its CC rotates among 852.350, 853.1875, 853.450 and 853.875 MHz.

## Project rules (decided by the maintainer; do not relitigate)

- **Clean room.** OP25, SDRTrunk and DSD-FME are GPL. Read them only to compare *behaviour*; never transcribe their code. Derive from the TIA-102 specs and your own reasoning. DSD+ is excluded entirely, as a reference and as a benchmark. The project is MIT OR Apache-2.0.
- **Licensed specs stay private.** TIA-102 PDFs live in the private submodule `docs/external-refs` (stevejost/trunker-refs; run `git submodule update --init`). Never commit a PDF to this public repo. Cite section and table numbers, not long passages.
- **No user RF knobs.** Users get no calibration or tuning settings. RF parameters are compiled-in defaults chosen by measurement and adaptive loops. Tuning tools live under `p25 debug` and hidden flags, documented in `docs/TUNING.md` only, never in README or user help.
- **Encryption: detect, label, stay silent.** Never decrypt, and make no legal claims in docs. This wins over every other rule, research included.
- **Privacy.** Never put personal details (names, emails, radio serial numbers, addresses) in public issues, commits or docs.
- **Network exposure.** The target is public access over the internet, behind OIDC authentication and TLS, for the thin clients (web, mobile, remote desktop); no VPN required (maintainer decision, 2026-12-20). The gateway is deployed that way: behind a TLS proxy, with sign-in required. Its own port is plain HTTP, for the engine and the proxy only. A server without both auth and TLS stays on the LAN: that is `p25`'s `--serve` and `--web`, and a gateway run with `--no-sign-in`, so never suggest exposing those to the internet.
- **Location data.** Never decode, log, label or emit unit location, and never write down how or where it is carried: that helps forks unmask it. If you find data that is, or probably is, location, finish the immediate task, put the details in a file outside the repo, and ask the maintainer without quoting them. Location research happens only in the maintainer's private, access-controlled fork.
- **Other sensitive data.** Stop and ask the same way for any unexpected personal content (text or status messages, anything tied to a person). Never ship or help build a table from unit IDs to people; talkgroup names are fine. Committed tests and docs use synthetic unit IDs. Never build transmitter geolocation (signal strength, arrival time or similar).
- **Research scope needs the maintainer's approval first:** receiving the subscriber uplink, and decoding data-channel contents. The location rule applies inside it.
- **Competitor outputs:** the benchmark keeps only control-channel messages, voice and calls from other decoders. Anything else they emit is discarded and never reported.
- **Observation logs** with unit IDs stay on CI lab machines, with no cloud sync or backup, and are deleted when the study ends. Only aggregate findings are published.
- **Correct output beats more output.** A decoder that emits wrong data is worse than one that emits nothing. Every RF or protocol change is checked against the spec text and measured on the gold recordings before it lands.

## Workspace

- `crates/trunker`: the library.
  - `sdr/`: file readers (CF32, U8, WAV/RF64), SoapySDR, native SDRplay.
  - `dsp/`: NCO, decimation, AGC, filters, Gardner, Costas, slicers, sync.
  - `pipeline.rs`: one channel's receive chain.
  - `p25/`: NID, BCH, trellis, Golay/Hamming/RS, TSBK, voice framing, link control.
  - `vocoder/`: IMBE.
  - `decode/`: cc, trunked, cc_follow, quality.
  - `channel_manager.rs`, `call_stream.rs`, `output/`, `monitor/`, `debug/`.
- `crates/p25`: the CLI.
- `crates/wire`: the call-level wire protocol (length-prefixed JSON events plus Opus audio).
- `crates/gateway`: `trunker-gateway`, which engines link to (`p25 trunk --gateway`) and clients connect to (#257), signing in through an OIDC provider (#204); it refuses to start without one unless given `--no-sign-in` (#326). Public behind a TLS proxy; its README lists the limits. Any database is PostgreSQL; `tools/gateway_store_tests.py` runs the profile store's tests on a throwaway container.
- `crates/p25-server`: legacy. **Never build it**; it is outside default-members.
- `clients/`: the TypeScript clients, a pnpm workspace (no Turborepo).
  - `packages/protocol`: types generated from `crates/wire` by ts-rs, the frame codec, and golden frames from the Rust side.
  - `packages/client-core`: what every client shares, without React or the DOM; the `/wire` connection and scanner session, the scanner logic, the library (departments and scan lists, #255), audio playout with the Opus decoders (libopus in WASM first, WebCodecs as fallback, #249), and settings storage (#252).
  - `packages/auth`: signing in to a gateway (OIDC with PKCE), without React or the DOM (#204).
  - `apps/mobile`: the Capacitor app (#247 Android, #248 iOS): the scanner page plus each system's native part (`android/`, Java; `ios/`, Swift). Its README has the builds, and the native checks to run after a change to it.
  - `apps/scanner-web`: the React app (Vite, Tailwind); the scanner (`#/`, #253), the library (`#/library`, #255) and the signal debugger (`#/signal`, #203). `p25` embeds its `dist/` with the `web-ui` feature and serves it at `/app/`, where `/` redirects.

## Build and test

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients -r typecheck
pnpm -C clients -r test
pnpm -C clients -r build
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo clippy -p trunker -p p25 --no-default-features --all-targets -- -D warnings
cargo clippy -p trunker -p p25 --features sdrplay --all-targets -- -D warnings
cargo test
python3 -m unittest discover -s tools
```

All of these must be clean before a change is done; there is no hosted CI, so these local runs are the gates.
- `tools/web_mock.mjs` serves the page with synthetic calls, no radio needed.
- The `pnpm` gates need Node 22.18+ (it runs the `.ts` files directly) and pnpm 12. Only erasable TypeScript syntax: no enums, namespaces or parameter properties.
- The client is built first because the default build embeds it (`pnpm -C clients -r build` writes `clients/apps/scanner-web/dist/`, never checked in). The `--no-default-features` lines cover the build without it.
- `clients/packages/protocol/src/generated/` and `fixtures/` are generated by `crates/wire` tests, which fail when they are stale. After a wire change, regenerate both: `TRUNKER_REGENERATE=1 cargo test -p trunker-wire`.

- Features: `soapy` (default), `sdrplay` (native SDRplay API 3.15) and `web-ui` (default: embeds the React app's `dist/` and serves it at `/app/` on `--web`; the build fails, naming the pnpm command, when `dist/` is missing). Builds without `web-ui` never need Node and have no page.
- The Windows build is file and SDRplay only: `cargo build --release -p p25 --no-default-features --features sdrplay`.
- **Gold tests** are `#[ignore]` and need local recordings passed through environment variables:
  - `TRUNKER_RUSH_WAV`: the 304 s rush-hour capture, 6 MS/s, used by `tests/rush_hour_gold.rs` (digest plus counts).
  - `TRUNKER_WIDEBAND_IQ`: the older 2.4 MS/s wideband capture.
  - Run them with `cargo test --release -p trunker --test <name> -- --ignored`.
  - The current baseline numbers live in those tests. When a baseline changes, the commit explains every difference: voice frames per frequency, and CC TSBKs (zero may be lost).
- Recordings are in `samples/iq/` (git-ignored). Worktrees don't have them, so use absolute paths.

## Measuring decoder changes

Decodes are slow (RUSH takes about 5.5 min), so never decode the same thing twice. Details are in `docs/TUNING.md`.

- **Use the cache.** Run every file decode through `tools/decode.py --cache <dir> --bin <p25> -- <p25 args>`, or set `TRUNKER_DECODE_CACHE`. A hit returns at once. Copy a baseline binary out of the cargo target dir first, so a rebuild can't replace it.
- **Iterate on the 61 s RUSH1M recording, and decode full RUSH once for acceptance.** For receiver parameters, use the bench instead: `p25 debug sweep` over 24 kHz IF clips takes seconds.
- **Run decodes in the foreground.** Never background one and sleep-poll it.
- **Compare runs** with `tools/score.py <A> <B>`. It gives per-channel and per-class deltas (`--weak` names the weak channels) and checks that A's TSBKs appear in B in order. Decodes need `--quality` for this.
- **The gold numbers live in the gold tests**, not in notes. `TRUNKER_RUSH_JSONL=<entry>/stdout.jsonl` checks a cached decode; that tests the binary that made the entry.
- Python tool tests: `python3 -m unittest discover -s tools`.
- Live checks on the SDR use alternating A/B slices in ABBA order, never one before/after pair.

## Review gates

Work is done when it passes these gates. In workflows each gate is a separate agent.

- **RF expert:** the change matches the TIA-102 text and the signal theory. A DSP problem is diagnosed as DSP, and a protocol problem as protocol.
- **QA:** tests cover the happy path and the error paths; gold outputs are explained; determinism holds (repeat runs are byte-identical).
- **Graybeard:** the code is simple, idiomatic Rust, and the simplest form that works. No clever tricks or premature abstraction.
- **Product owner:** scope. Does this need to exist now?

A round merges into `main` once its gates pass and every output change is explained. Two kinds of change need the maintainer first: UX design (web UI layout and controls, how users interact) and dramatic changes in functionality, such as changing what users hear by default or removing a major capability.

## Code conventions

- **Newtypes** for domain values (`Frequency(u64)` in Hz, `TalkgroupId`, `Nac`); never bare primitives.
- **No `.unwrap()` or `.expect()` in library code.** The exceptions are `main.rs`, tests, and proven-safe cases with a comment.
- **Errors:** a `thiserror` enum per module, and `anyhow` only in the CLI. Messages carry values, e.g. "CRC mismatch: expected 0x1A3F, got 0x0000".
- **Named constants** for every protocol or tuning value, with the spec reference (e.g. `// TIA-102.BAAA-B §8.3`).
- Use full words (`talkgroup_id`, `frequency`) and TIA-102 terminology.
- Keep functions to about 40 lines. Every public item gets a doc comment with units.
- Unit tests go in `#[cfg(test)] mod tests` in the same file.
- Unknown opcodes and values decode to `Unknown(..)`, never a panic. The RF world is noisy.

## P25 facts that are easy to get wrong

- **TSBK** (TIA-102.AABB-B / AABC-E §2.1): 12 octets after trellis decoding.
  - Octet 0: last block (b7), protected (b6), opcode (b5–0, **6 bits**).
  - Protected (P = 1): the opcode and arguments are encrypted (AABB-B §5.2). Never field-decode it; it is emitted as PROTECTED.
  - Octet 1: MFID (0x00 standard; 0x90 Motorola, dispatched separately).
  - Octets 2–9: arguments.
  - Octets 10–11: CRC-16 (polynomial 0x1021, init 0, final XOR 0xFFFF).
- **Opcode names** follow AABC-E (see `p25/tsbk.rs`):
  - 0x20 is ACK_RSP_FNE, not an identifier update.
  - 0x39 is SCCB.
  - Identifier updates are 0x3D IDEN_UP, 0x34 IDEN_UP_VU and 0x33 IDEN_UP_TDMA.
- **Channel to frequency:** downlink = base + spacing × channel number. For TDMA identifiers the channel number is first divided by the slots per carrier. The transmit offset gives only the subscriber's *uplink*; we never tune it. In explicit grants, Channel (T) is the FNE transmit, i.e. the frequency we listen to; Channel (R) = $FFFF means implicit pairing, not invalid (#180).
- **SYNC_BCST time is not guaranteed to be UTC** (AABC-E §6.2.33: the system picks the time base); SRRCS sets IST = 1 (time may be unreliable). TIME_DATE_ANN (0x35) is the UTC message (#181).
- **CQPSK** is π/4-DQPSK, compatible with C4FM: ±45°/±135° map to ±1/±3. BAAA-B specifies a full raised cosine (α = 0.2), so the receive filter must not be an RRC (#155). But SRRCS's measured on-air pulse is a wider Gaussian (B·T ≈ 0.42, #164), and the receive filter is matched to that: flat to 4 kHz, zero at 6 kHz.
- **Soft levels** from both demodulators lie on one 8-level phase circle (±1/±3 are ±45°/±135°, ±4 is ±π), so +3 and −3 are neighbours, and distances and reliabilities go the short way round. This holds for C4FM too: a line metric took the C4FM CC decode from 785 TSBKs to 221, and the circle took it to 932 (#167).
- **IF rate** is fixed at 24 kHz (5 samples per symbol). Input sample rates must be multiples of 24 kHz.
- **Receiver DC** is removed by a 0.5 Hz one-pole blocker in front of the channelizer, for every source (`dsp/dc_block.rs`, #169). Its estimate is the mean of the first 0.32 s, applied only after that. RTL-SDR U8 is read as `(byte − 127.5) / 128` (`sdr/u8_reader.rs`), with no tuned midpoint: the dongle's own zero is the blocker's job.
- **SDRconnect WAVs** store the centre frequency only in the filename.
