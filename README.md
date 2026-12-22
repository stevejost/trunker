# trunker

**Unix-philosophy P25 trunked radio tools for software-defined radios.**

`trunker` is a suite of focused, composable command-line tools for decoding APCO Project 25 trunked radio systems using commodity SDR hardware. Think `dump1090` for P25 — RF in, structured data out.

---

## Why This Exists

The P25 SDR ecosystem is a mess. Every existing application tries to be a complete scanner — bundling DSP, protocol decode, audio playback, and UI into a single monolithic package with poor interfaces, worse documentation, and no composability. There is no `rtl_adsb` equivalent for P25.

`trunker` fills that gap. Each tool does one thing well, emits structured JSON, and gets out of the way. Pipe the output to `jq`, a database, a web service, Home Assistant, or whatever you want. Your radio infrastructure, your rules.

For how trunker compares with OP25, SDRTrunk and DSD-FME on the same recordings, see [docs/BENCHMARK.md](docs/BENCHMARK.md).

---

## Tools

### `p25 cc` — Control Channel Decoder

Monitors a P25 control channel frequency, demodulates C4FM or CQPSK, decodes Trunking Signaling Blocks (TSBKs), and emits structured JSON lines to stdout.

```bash
# Live decode with an RTL-SDR (C4FM)
p25 cc --device "driver=rtlsdr" --frequency 852350000 --gain 40

# Simulcast system with CQPSK modulation (SDRplay RSPdx)
p25 cc --device "driver=sdrplay" --frequency 852350000 --gain 40 \
  --modulation cqpsk --setting rfgain_sel=24 --setting hdr_ctrl=false

# Decode from a recorded IQ file
p25 cc --input capture.cf32

# Pipe to jq for live filtering
p25 cc --device "driver=rtlsdr" -f 852350000 --gain 40 \
  | jq 'select(.name == "GRP_V_CH_GRANT")'
```

**Output (one JSON object per line):**

```jsonl
{"nac":"0x5FC","opcode":"0x00","name":"GRP_V_CH_GRANT","last_block":true,"manufacturer_id":0,"service_options":4,"emergency":false,"encrypted":false,"duplex":false,"packet":false,"priority":4,"channel":24841,"frequency":851.0625,"talkgroup":3769,"source":12345}
{"nac":"0x5FC","opcode":"0x3A","name":"RFSS_STS_BCST","last_block":true,"manufacturer_id":0,"system_id":"0x5F2","rfss_id":1,"site_id":1,"channel":56691,"frequency":852.35}
{"nac":"0x5FC","opcode":"0x3D","name":"IDEN_UP","last_block":true,"manufacturer_id":0,"identifier":6,"bandwidth":12500,"transmit_offset":-45000000,"channel_spacing":6250,"base_frequency":851006250}
```

### `p25 trunk` — Wideband Trunked Decoder

Decodes both the control channel and active voice channels from a single wideband IQ capture. Watches for channel grants on the CC and automatically spawns voice channel pipelines at the granted frequencies.

```bash
# Live decode with SDRplay (wideband capture centered on system)
p25 trunk --device "driver=sdrplay" --center-freq 852350000 --gain 40 \
  --modulation cqpsk --setting rfgain_sel=24

# From a recorded wideband IQ file
p25 trunk --input wideband.cf32 --center-freq 852350000

# With custom call timeout (default 3 seconds)
p25 trunk --input wideband.cf32 --center-freq 852350000 --call-timeout 5.0

# From an SDRconnect IQ recording (16-bit stereo WAV or RF64)
p25 trunk --input SDRconnect_IQ_20261217_101353_852453125HZ.wav --frequency 853450000
```

**WAV IQ input.** A 16-bit stereo IQ WAV (RIFF, RF64 or BW64, I in the left
channel) is detected by its header; no `--format` is needed. The sample rate
comes from the header (`-s` may only repeat it), and when `--center-freq` is
not given it is taken from a `_<digits>HZ` suffix of the file name, as
SDRconnect writes it. Raw files without a WAV header are still read as CF32
unless `--format u8` is given, at `-s` or 2400000 by default.

**Recording while decoding.** `--record-iq PATH` on `p25 cc` or `p25 trunk`
with `--device` saves the radio's IQ, exactly as the decoder receives it, to
a 16-bit stereo WAV at PATH (RF64 past 4 GiB, like SDRconnect's), with the
radio's settings and any dropped or clipped samples in `PATH.json`. It never
overwrites PATH or `PATH.json`. To decode the recording later, give `--input
PATH` and the same `--frequency` (and, for `p25 cc`, `--modulation`) as the
live run; no `--center-freq` is needed, as it comes from `PATH.json`:

```bash
p25 trunk --input rec.wav --frequency 853450000
```

A slow disk drops samples from the recording, never from the decode, and the
sidecar counts them and says where they are missing.

**Following a moving control channel.** Some sites rotate their control
channel (SRRCS uses 852.350, 853.1875, 853.450 and 853.875 MHz). Repeat
`--frequency` to list the candidates; the decoder probes each for 1 s in
order, locks the first that sends TSBKs, and after 2 s without one probes
the others (the lost one last). It also learns the alternates the site
announces (RFSS_STS_BCST, SCCB). After a switch it holds TSBKs back until an
RFSS_STS_BCST shows the same system, RFSS and site. There is no retuning, so
every candidate must be inside the usable band of the capture; others are
skipped with a warning. Voice channels outside it are skipped too, and
counted. The usable band stops 25 kHz inside the SDRplay's filter
passband (SDRconnect WAVs are taken to use the default filter for their
rate), and 250 kHz per 2.4 MS/s short of the sampled band's edge, where
an RTL-SDR folds in channels from beyond the other edge. RTL-SDR
dongles, and CF32 or U8 files, have only the second limit: ±944 kHz at
2.4 MS/s. With no `--frequency`, the control channel is
`--center-freq`. In `--json-output` mode each lock and loss is a line:

```bash
p25 trunk --device sdrplay -s 6000000 -f 852453125 --modulation cqpsk --json-output \
  --frequency 853450000 --frequency 852350000 --frequency 853187500 --frequency 853875000
```

```jsonl
{"type":"cc_acquired","frequency":852.35,"nac":"0x5FC","system_id":null,"rfss_id":null,"site_id":null}
{"type":"cc_lost","frequency":852.35,"seconds_since_tsbk":2.0}
{"type":"cc_acquired","frequency":853.45,"nac":"0x5FC","system_id":"0x5F2","rfss_id":1,"site_id":12}
```

The first `cc_acquired` comes before the first TSBK, so its site fields are
null. To compare with older output, drop these lines:
`jq -c 'select(.type // "" | startswith("cc_") | not)'`.

Voice events include call context (frequency, talkgroup, source) from the CC grant:

```jsonl
{"nac":"0x5FC","type":"voice_frame","frequency":851.0625,"talkgroup":3769,"source":12345,"imbe":"1234567890ABCDEF123456","errors":2}
{"nac":"0x5FC","type":"voice_frame","frequency":851.0625,"talkgroup":3769,"source":12345,"imbe":"1234567890ABCDEF123456","errors":0}
```

**Patches.** A Motorola system can patch talkgroups together into a
supergroup (MOT_GRG_ADD_CMD) and then grant the patched calls to the
supergroup. `p25 trunk` tracks the active patches and prints a line when
one starts, gains or loses members, or ends:

```jsonl
{"type":"patch_started","supergroup":3571,"members":[3565,3571],"stream_seconds":1.08}
{"type":"patch_ended","supergroup":3571,"members":[3565,3571],"stream_seconds":60.501}
```

`stream_seconds` is the time into the recording or stream. A patch's
members are the talkgroups announced for it within the last 30 s; a
patch not announced for 30 s ends (the control channel's outages do not
count). The system's delete command (MOT_GRG_DEL_CMD) takes members out
and ends the patch when none are left. A patch also ends as soon as its
supergroup is granted as a plain talkgroup (a standard group grant), and
every patch ends when the decoder stops. Voice events and
`call_quality` lines of a call on a patched supergroup carry its members
after `talkgroup`, as in
`"talkgroup":3571,"source":12345,"patched_talkgroups":[3565,3571]`; the
field is absent otherwise. To compare with older output, drop the patch
lines and the field:
`jq -c 'select(.type // "" | startswith("patch_") | not) | del(.patched_talkgroups)'`.

**Clear the air.** While a dispatcher holds a talkgroup clear for
priority traffic, some consoles send a short alert tone on it every 10 s.
Each beep is an ordinary call, and you hear it as one. When audio is
decoded (`--decode-audio`, which `--serve`, `--web` and `--output-dir`
imply), `p25 trunk` recognises the tone and prints a line when a
talkgroup's alert starts (at its first beep) and when it ends (25 s with
no beep and no call on the talkgroup, or when the decoder stops):

```jsonl
{"type":"clear_the_air_started","talkgroup":3775,"beeps":1,"stream_seconds":12.54}
{"type":"clear_the_air_ended","talkgroup":3775,"beeps":6,"stream_seconds":87.62}
```

`beeps` counts the beeps heard so far. The tone is recognised from the
audio alone, since nothing in the grant marks it. trunker knows the tone
measured on SRRCS; other consoles' tones may not be recognised. To
compare with older output, drop these lines:
`jq -c 'select(.type // "" | startswith("clear_the_air_") | not)'`.

**Measuring voice quality.** Add `--quality` to see how each call sounded
and why. With `--json-output` it adds a `call_quality` line as each call
ends, and a `channel_quality` line per channel at the end. The lines show
what the listener hears (frames clean, corrected, repeated, muted or lost)
and what caused it (EVM, phase error, SNR estimate, received power, and the
idle power between calls). A `call_quality` line also has `grant_options`:
the service options (emergency, encrypted, priority) of the call's latest
grant, or `null` when only grant updates, which carry none, set it up. In
stats mode it adds a `quality:` part to each stats line and prints a
per-channel table on stderr. `p25 cc --quality` prints the control
channel's figures. Without the flag the output is unchanged. See [docs/QUALITY.md](docs/QUALITY.md) for every field.

```bash
# The ten worst channels of a run, by impaired frames
p25 trunk --input wideband.cf32 --center-freq 852350000 --modulation cqpsk \
  --json-output --quality \
  | jq -s -c 'map(select(.type == "channel_quality" and .role == "voice"))
      | sort_by(-.impaired_pct) | .[:10][]
      | {frequency, impaired_pct, snr_est_db, idle_power_dbfs}'
```

### `p25 monitor` — Terminal Monitor

Real-time TUI that displays control channel activity. Reads JSON lines from stdin (piped from `p25 cc`) and renders active grants, system info, and talkgroup activity.

```bash
# Pipe control channel output to the monitor
p25 cc --device "driver=rtlsdr" --frequency 852350000 --gain 40 | p25 monitor

# With custom grant expiry timeout (default 3 seconds)
p25 cc --input capture.cf32 | p25 monitor --grant-timeout 5
```

### `p25 find` — Find Control Channels

Finds the P25 control channels in a capture or a live band, so you do not
need to know their frequencies first. It screens the band for channels above
the noise floor, listens to each with both receivers (CQPSK and C4FM), and
reports only channels that carry a continuous stream of valid TSBKs; a voice
channel is rejected because it carries none. For each it gives the
frequency, NAC, WACN, system, RFSS, site, the receiver that decoded it best,
and the TSBK count, then the other control channels the site announces
(announced, not found) and a `p25 trunk` command line for the site. It takes
the same input options as `p25 trunk`, and stops once every channel it
screened has been checked, usually about five seconds into the signal.

```bash
# A recording
p25 find --input SDRconnect_IQ_20261217_101353_852453125HZ.wav

# Live; one JSON line per control channel, then a find_summary line
p25 find --device sdrplay -s 6000000 -f 852453125 --json-output
```

The whole output of the first command (that capture holds two other sites'
control channels besides SRRCS on 853.45 MHz):

```text
Scanned 5.0 s around 852.453125 MHz: 13 candidates, 13 checked, 3 control channel(s) found.

Frequency MHz    NAC    WACN     System  RFSS  Site  Receiver  TSBKs
853.35000        0x73B  0xBEE01  0x73B      1     1  CQPSK       158
853.45000        0x5FC  0xBEE00  0x5F2      1    12  CQPSK       158
854.75625        0x942  0xBEE00  0x94C      1     2  CQPSK       157

System 0x73B RFSS 1 site 1:
  other control channels it announces (announced, not found): 851.57500, 852.37500, 852.82500 MHz
  p25 trunk --input SDRconnect_IQ_20261217_101353_852453125HZ.wav -f 852453125 --frequency 853350000 --frequency 851575000 --frequency 852375000 --frequency 852825000

System 0x5F2 RFSS 1 site 12:
  other control channels it announces (announced, not found): 852.35000, 853.18750, 853.87500 MHz
  p25 trunk --input SDRconnect_IQ_20261217_101353_852453125HZ.wav -f 852453125 --frequency 853450000 --frequency 852350000 --frequency 853187500 --frequency 853875000

System 0x94C RFSS 1 site 2:
  other control channels it announces (announced, not found): 855.75625, 856.33125, 857.30625 MHz
  p25 trunk --input SDRconnect_IQ_20261217_101353_852453125HZ.wav -f 852453125 --frequency 854756250
```

The Receiver column (`receiver` in the JSON) names the receiver to decode
the channel with, which is not always the transmitter's modulation: the
CQPSK receiver decodes C4FM transmitters too, so when both receivers decode
a channel equally well it is listed as CQPSK.

When the radio's frequency is off, a control channel can be heard a raster
step or more from where it really is. `find` then reports the channel the
site itself names as its control channel (in its RFSS_STS_BCST) and logs
the radio's frequency error.

Limitations: a site is identified by the single-block RFSS_STS_BCST. A site
that sends only the extended (multiple block) form, which the standard
describes for VHF and UHF, is rejected as "no single-block RFSS_STS_BCST"
in the log and not reported.

### `p25 devices` — List SDR Hardware

Lists all SoapySDR-compatible devices detected on the system.

```bash
p25 devices
```

### `p25 trunk --serve` + `p25 listen` — Live Call Streaming

`--serve` streams every call as its own Opus stream over TCP. Each listener
subscribes to the talkgroups it wants and mixes them locally; the server
never mixes. A served recording plays at real speed, as live SDR input
would; `--no-realtime` reads it as fast as possible instead, which is only
useful for tests and benchmarks because listeners cannot keep up.

```bash
# Server: decode a recording (or --device for live SDR) and serve calls
p25 trunk --input samples/iq/srrcs_wideband_852350000_2400k_cf32.iq \
  -f 852350000 --modulation cqpsk --serve 127.0.0.1:7355 --system srrcs

# Listener: talkgroup 3769 in the left ear, 3773 in the right
# (omit --talkgroup to hear every call centred)
p25 listen 127.0.0.1:7355 --system srrcs --talkgroup 3769:L --talkgroup 3773:R \
  | ffplay -nodisp -f s16le -ar 8000 -ch_layout stereo -i -
```

`p25 listen` writes 8 kHz stereo s16le PCM to stdout and one JSON line per
call event to stderr. Any player that reads raw PCM works
(`aplay -f S16_LE -r 8000 -c 2` on Linux).

A `--talkgroup` also plays the calls of any patch it is in: when the
system patches 3565 into supergroup 3571, `--talkgroup 3565:L` plays the
calls on 3571 on the left too. The server sends `patch_started`,
`patch_updated` and `patch_ended` events, and each `call_start` on a
patched supergroup lists its `patched_talkgroups`. It also sends
`clear_the_air_started` and `clear_the_air_ended` events, with the
`talkgroup` and its `beeps`; a client that joins during an alert gets its
`clear_the_air_started` first.

trunker does not decrypt encrypted traffic; encrypted calls are labelled
and produce no audio.

### `p25 trunk --web` — Scanner in the Browser

`--web HOST:PORT` serves the scanner and its live call feed to a browser
on your LAN. It runs alongside or instead of `--serve`. Like `--serve`, it
is plain HTTP with no authentication: keep it on your LAN.

Live, on the machine with the SDR:

```bash
p25 trunk --device sdrplay -s 6000000 -f 852453125 --modulation cqpsk \
  --frequency 853450000 --frequency 852350000 --frequency 853187500 --frequency 853875000 \
  --web 0.0.0.0:8080 --talkgroups talkgroups.csv --system srrcs
```

Then, in the browser on your desk PC, open `http://<SDR machine's LAN name
or IP>:8080/` (not `0.0.0.0`, which only tells the server to listen on every
interface). A recording works the same way, played in real time:

```bash
p25 trunk --input samples/iq/srrcs_wideband_852350000_2400k_cf32.iq \
  -f 852350000 --modulation cqpsk --web 0.0.0.0:8080 --talkgroups talkgroups.csv
```

The same port also serves the trunker-wire protocol at `ws://<host>:8080/wire`:
the events and per-call Opus audio `--serve` sends, one wire frame per
WebSocket binary message, with the same subscriptions. Use it for your own
tools; `--serve` is not needed for it. It has no authentication either, so it stays on your LAN.

`--talkgroups FILE` is optional. Without it every talkgroup shows as
`TG <number>`. With it, the page shows each talkgroup's Alpha Tag, and the
Library page starts with a department for each Category. There you can
rename, split and merge departments, and build scan lists from them: a list
may cover several departments, and several lists may be on at once. Your
library is kept in the browser; Export and Import there make a backup or
move it to another device.
A RadioReference talkgroup CSV export works as is; a hand-written file needs
only a `Decimal` column, plus `Alpha Tag` and `Category` to name and group
talkgroups:

```csv
Decimal,Alpha Tag,Category
4101,Sheriff Dispatch,Sheriff
5201,Fire Dispatch,Fire
```

A call on a patched supergroup is shown with all its talkgroups, the
supergroup first: "Sheriff Tac 2 + Fire Tac 5". The page treats it as a call
on each of them. Hold on Fire Tac 5, or Hold dept. on Fire, plays it; a
priority on any of them counts, the best one winning; it is passed over
when every one of its talkgroups is skipped or in no scan list that is on.
Continue on such a call skips all of its talkgroups. Avoid is a hard no:
if any of its talkgroups is avoided, the patched call is not played and
raises no emergency alert. Avoid on a patched call avoids the supergroup
only, so the other members' own calls still play.

With `--web`, `p25 trunk` keeps the last stretch of every channel it
follows in memory, so a conversation can be saved for investigation after
you hear something odd. `--investigate-buffer SECONDS` sets how far back
it reaches: 120 by default, at most 600, and 0 turns it off. The buffer
holds at most 256 MB of memory. Saves go to
`$XDG_DATA_HOME/trunker/investigations` (`~/.local/share/trunker/investigations`
without it; `%LOCALAPPDATA%\trunker\investigations` on Windows), a folder
capped at 2 GB: once it is full, new saves are refused and nothing is
deleted to make room. Saves older than 14 days are deleted. Encrypted
calls are never saved. The page offers the feature only while the buffer
is on.

With `--web` or `--serve`, `p25 trunk` always logs to stderr (its
listening address, warnings and errors), so run it under systemd or with
`2>scanner.log` to keep them.

---

## Building

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients -r build          # the scanner page, embedded in p25
cargo build --release -p p25      # binary at target/release/p25
cargo test
pnpm -C clients -r test           # the scanner page's tests
```

The scanner page needs Node 22.18+ and pnpm 12 to build. To build without
them, leave it out: `cargo build --release -p p25 --no-default-features
--features soapy`. `--web` then serves only the `/wire` feed. (The
`web-ui` feature is the page.)

To work on the scanner page without a radio, `node tools/web_mock.mjs`
serves it with a scripted loop of synthetic calls.

Linux needs `libopus-dev` and, for live SDR hardware, SoapySDR with the
module for your radio (`libsoapysdr-dev`, `soapysdr-module-rtlsdr`, ...).

### Windows (file playback and listening)

SDR hardware support needs SoapySDR, which is awkward on Windows, so build
without it. Recorded IQ files, `--serve`, and `p25 listen` all work:

1. Install Rust via [rustup](https://rustup.rs) (default MSVC toolchain, Rust 1.85+).
2. Install Visual Studio Build Tools with the **Desktop development with C++** workload.
3. Install [CMake](https://cmake.org) (the Opus codec is built from source) and
   ffmpeg for `ffplay` (`winget install Kitware.CMake Gyan.FFmpeg`).
4. Build: `cargo build --release -p p25 --no-default-features`

   CMake 4 (the version bundled with Visual Studio 2026) rejects the bundled
   Opus build script by default; the repo's `.cargo/config.toml` sets
   `CMAKE_POLICY_VERSION_MINIMUM=3.5` to allow it.

Run the server and listener as above with `target\release\p25.exe`. Pipe the
listener into `ffplay` from **cmd.exe** or **PowerShell 7.4+**: Windows
PowerShell 5.1 re-encodes bytes passed between programs and corrupts the
audio.

### SDRplay (native API, no SoapySDR)

The `sdrplay` feature talks to an RSPdx or RSPdx-R2 through the SDRplay API
3.15 directly. Install the API from sdrplay.com first; its service must be
running, and SDRconnect (or any other SDRplay app) must be closed, because
the device is exclusive.

- **Windows:** `cargo build --release -p p25 --no-default-features --features sdrplay`.
  The build links `sdrplay_api.lib` from `SDRPLAY_API_DIR\x64` (default
  `C:\Program Files\SDRplay\API`). At run time `sdrplay_api.dll` must be next
  to `p25.exe` or on `PATH`, otherwise the exe does not start at all (error
  0xC0000135), not even for file decodes:
  `copy "C:\Program Files\SDRplay\API\x64\sdrplay_api.dll" target\release\`
- **Linux:** `cargo build --release -p p25 --features sdrplay` links
  `libsdrplay_api.so` from `/usr/local/lib` (or `$SDRPLAY_API_DIR/lib`).

`p25 devices` lists each SDRplay device with the `--device` value to use.
`--device sdrplay` opens the first one; `--device driver=sdrplay,serial=X`
picks one by serial. In a build without the feature, these go to SoapySDR.

```bash
p25 trunk --device sdrplay -s 6000000 -f 852453125 --frequency 852350000 \
  --modulation cqpsk --antenna A --lna-state 5 --if-gain-reduction 40 \
  --decode-audio --json-output
```

- Tune a little off the control channel (here 103 kHz): the radio runs
  zero-IF, and its DC spike would land on a channel tuned exactly.
- `-s` is 2 to 10 MS/s and a multiple of 24 kHz. At 6 MS/s trunker uses
  channels within about ±2.37 MHz of `-f` (850.08 to 854.82 MHz here).
  Below 6 MS/s the default 1.536 MHz filter limits it to channels within
  about ±737 kHz of `-f`; grants outside are skipped and counted. Use
  6 MS/s to cover all of SRRCS.
- Gain: `--lna-state` (0 is the most gain, 0-20 at 852 MHz, default 5) and
  `--if-gain-reduction` (20-59 dB, default 40). Hardware AGC is off unless
  `--auto-gain` is given. `--gain` and `--setting` are SoapySDR-only.
- Also: `--bandwidth KHZ`, `--ppm F`, `--antenna A|B|C`, `--buffer-ms`.
- Exit code 2 means the device was removed or failed, or the stream stalled.
- Hardware tests (run on the machine with the radio; H7 asks you to unplug
  the radio and H8 needs SDRconnect open, so run those two on their own).
  On Windows, first put the DLL on `PATH` for the test binary
  (`set PATH=%PATH%;C:\Program Files\SDRplay\API\x64`):
  `cargo test -p trunker --release --no-default-features --features sdrplay --lib -- --ignored --nocapture --test-threads=1 hardware_h1 hardware_h2 hardware_h3 hardware_h9`

---

## Filtering JSON Output

All messages include fields suitable for filtering with `jq` or any JSON-aware tool. No built-in filter flags are needed -- the Unix pipeline is the filter mechanism.

**Fields present on every TSBK message:**

| Field | Type | Example | Description |
|---|---|---|---|
| `nac` | string | `"0x5FC"` | Network Access Code (identifies the system) |
| `opcode` | string | `"0x00"` | Raw opcode hex value |
| `name` | string | `"GRP_V_CH_GRANT"` | Human-readable opcode name |
| `manufacturer_id` | integer | `0` | Manufacturer ID (0 = standard) |
| `last_block` | boolean | `true` | Whether this is the last TSBK in a TSDU |

**Fields only on specific opcodes (not available for per-message filtering):**

| Field | Opcodes |
|---|---|
| `system_id` | `NET_STS_BCST`, `RFSS_STS_BCST`, `ADJ_STS_BCST`, `U_REG_RSP`, `U_DE_REG_ACK`, `ACK_RSP_FNE` |
| `lra`, `service_class` | `NET_STS_BCST`, `RFSS_STS_BCST`, `ADJ_STS_BCST` (the site's Location Registration Area and System Service Class) |
| `network_active`, `roamer_reaccess_control` | `RFSS_STS_BCST` (`network_active` also on `ADJ_STS_BCST`) |
| `conventional`, `failure`, `valid` | `ADJ_STS_BCST`: the adjacent site is conventional, has failed, or (`valid` false) is not being heard and the rest is its last known data |
| `wacn` | `NET_STS_BCST`, `U_DE_REG_ACK`, `ACK_RSP_FNE` |
| `rfss_id`, `site_id` | `RFSS_STS_BCST`, `ADJ_STS_BCST`, `SCCB`, `SCCB_EXP` |
| `talkgroup` | `GRP_V_CH_GRANT`, `GRP_V_CH_GRANT_UPDT_EXP`; on `DENY_RSP` and `QUE_RSP` the talkgroup of the denied or queued group call (with `call_options`), else `null` |
| `source` | `GRP_V_CH_GRANT`, `UU_ANS_REQ`, `U_DE_REG_ACK`, `ACK_RSP_FNE` (`null` when `additional_info_valid` is false) |
| `call_target` | `DENY_RSP`, `QUE_RSP`: the unit a denied or queued individual call was for, else `null` (`talkgroup` and `call_options` likewise for a group call) |
| `queue_time_s` | `QUE_RSP`: the expected wait of a queued telephone call, else `null` |
| `target`, `source` | Unit IDs: also `UU_V_CH_GRANT`, `UU_V_CH_GRANT_UPDT` (a private call's two units), `CALL_ALRT`, `GRP_AFF_Q`, `RAD_MON_CMD` (`source` monitors `target`) |
| `unit` | `TELE_INT_CH_GRANT`, `TELE_INT_CH_GRANT_UPDT`: the subscriber on the telephone call (its source address, or its target address for a call from the telephone network) |
| `call_timer_ms` | `TELE_INT_CH_GRANT`, `TELE_INT_CH_GRANT_UPDT`, `null` when the system gives no call timer |
| `class`, `operand`, `function`, `arguments` | `EXT_FNCT_CMD`: `function` names the unit control commands (`RADIO_CHECK`, `RADIO_INHIBIT`, `RADIO_UNINHIBIT`, `RADIO_DETACH` and their `_ACK`s), `null` for a reserved one |
| `wuid_validity_minutes`, `services_available`, `services_supported`, `request_priority_level` | `SYS_SRV_BCST` (`null` minutes: the validity timer is off). `request_priority_level` is 1-7 as in `priority`, 0 reserved but shown as sent |
| `frequency_1`, `frequency_2` | `SCCB` (the site's alternate control channels, MHz; `SCCB_EXP` gives one as `transmit_frequency`) |
| `service_options`, `emergency`, `encrypted`, `duplex`, `packet`, `priority` | Every grant that carries service options: `GRP_V_CH_GRANT`, `GRP_V_CH_GRANT_UPDT_EXP`, `UU_ANS_REQ`, `TELE_INT_CH_GRANT`, `TELE_INT_CH_GRANT_UPDT`. `service_options` is the raw octet; `encrypted` is its protected bit. `priority` is 0-7: 1 lowest, 4 default, 7 highest, 0 reserved but shown as sent. `MOT_GRG_CN_GRANT` (a Motorola message with no public layout) carries only the raw `service_options` octet, uninterpreted |
| `nsapi` | `SN-DATA_CHN_GNT`, `SN-DATA_PAGE_REQ`, `SN-DATA_CHN_ANN_EXP` (with `service_options`, `emergency`, `encrypted`, `duplex`, `packet`) |
| `slot` (`slot_a`, `slot_b`) | Grants on a TDMA channel only: the slot, whose carrier `frequency` gives |
| `transmit_frequency`, `receive_frequency` | Explicit channel pairs. `transmit_frequency` is the frequency to listen to; `receive_frequency` is the subscriber uplink (with `receive_channel` 65535 it is the implicit pair of the transmit channel). On `SN-DATA_CHN_ANN_EXP` both are `null` unless `autonomous_access` is set, as the channel fields are valid only then |
| `bandwidth`, `transmit_offset` | `IDEN_UP`, `IDEN_UP_VU`, `IDEN_UP_TDMA`. `null` for a reserved bandwidth, or for an identifier with no transmit offset |
| `channel_type`, `slots_per_carrier` | `IDEN_UP_TDMA` |
| `emergency_alarm` | `ACK_RSP_FNE` (the acknowledged service is an emergency alarm) |
| `system_time` | `SYNC_BCST`, in the system's own time base, which need not be UTC, so it carries no zone (e.g. `"2026-02-17T04:17:53.700"`). `system_time_unreliable` is `true` when the system says its time may be wrong. Also `tdma_unsynced`, `microslot_unlocked`, `minute_correction_us`, `local_time_offset_minutes` |
| `utc_date`, `utc_time`, `local_time_offset_minutes` | `TIME_DATE_ANN`: UTC, each `null` unless the system marks it valid. Prefer it to `SYNC_BCST` when a system sends both |
| `data` | `PROTECTED` (the name of every protected line): a TSBK whose opcode and arguments are encrypted. Its `opcode` is shown raw; nothing else is decoded. `UNKNOWN` lines also carry the raw `data`, except standard opcodes 0x18, 0x1C and 0x2B, whose arguments are withheld |

**Fields present on every voice event:**

| Field | Type | Example | Description |
|---|---|---|---|
| `nac` | string | `"0x5FC"` | Network Access Code |
| `type` | string | `"voice_frame"` | Event type: `voice_frame`, `link_control`, `crypto_control`, `voice_header`, `data_fragment` |

**Example `jq` filters:**

```bash
# Filter by NAC (isolate one system on a shared frequency)
p25 cc ... | jq 'select(.nac == "0x5FC")'

# Only channel grants
p25 cc ... | jq 'select(.name == "GRP_V_CH_GRANT")'

# Only non-standard manufacturer messages
p25 cc ... | jq 'select(.manufacturer_id != 0)'

# Channel grants for a specific talkgroup
p25 cc ... | jq 'select(.name == "GRP_V_CH_GRANT" and .talkgroup == 3769)'

# System identity messages only
p25 cc ... | jq 'select(.name == "NET_STS_BCST" or .name == "RFSS_STS_BCST")'

# The site's alternate control channels
p25 cc ... | jq 'select(.name == "SCCB") | [.frequency_1, .frequency_2]'

# Emergency grants
p25 cc ... | jq 'select(.emergency == true)'

# Voice frames from trunk mode
p25 trunk ... | jq 'select(.type == "voice_frame")'
```

---

## Project Goals

1. **Composability over completeness.** Each tool is a building block. No built-in UI, no audio player, no talkgroup database. Emit structured data and let downstream consumers handle presentation.

2. **Correctness over speed.** P25 protocol decode must be bit-accurate. Every TSBK opcode, every field, every edge case. Performance matters but never at the cost of correctness.

3. **Testability as a first-class concern.** Every layer of the stack — from dibit streams through TSBK parsing — must be testable in isolation with deterministic inputs. IQ file replay enables full end-to-end regression testing with no hardware in the loop.

4. **Readability over cleverness.** This is a protocol decoder, not a DSP research project. Code should read like documentation of the P25 specification. Someone with TIA-102 open on one monitor should be able to follow the code on the other.

5. **Hardware agnostic.** SoapySDR means any supported SDR works, and SDRplay devices also have a native driver. Develop with a $25 RTL-SDR, deploy with an SDRplay RSPdx. Same code, same results.

---

## Architecture

### System (`p25 trunk`)

One wideband capture covers the control channel and every voice channel the system uses. The control channel says who talks where. The decoder opens a pipeline on each granted voice frequency. The call engine turns everything into calls.

```
┌────────────────────────────────────────────────────────────────────────┐
│ Sample source                                                          │
│ SDRplay (native API) · SoapySDR · CF32 / U8 / WAV (RIFF, RF64) file    │
└──────────────────────────────────┬─────────────────────────────────────┘
                                   │ Complex<f32> @ input rate (e.g. 6 MS/s)
                ┌──────────────────┴─────────────────────┐
                ▼                                        ▼
┌───────────────────────────────┐        ┌───────────────────────────────┐
│ Control channel               │ grants │ Voice channels                │
│ channel pipeline (below)      ├───────►│ channel pipeline + IMBE       │
│ + CC follower: probe the      │        │ vocoder, one thread per       │
│   candidates, confirm         │        │ granted frequency, started    │
│   NAC / SysID / site, switch  │        │ and expired by the            │
│   within the capture          │        │ ChannelManager                │
└───────────────┬───────────────┘        └───────────────┬───────────────┘
                │ TSBKs, cc_lost / cc_acquired           │ voice frames, LC, PCM
                └──────────────────┬─────────────────────┘
                                   ▼ released in sample order
┌────────────────────────────────────────────────────────────────────────┐
│ Call engine (CallStream)                                               │
│ grants + voice → calls: start · audio · update · end                   │
│ per-call and per-channel quality metrics (--quality)                   │
└───────┬──────────────────────────┬───────────────────────────┬─────────┘
        ▼                          ▼                           ▼
┌────────────────────┐  ┌──────────────────────┐  ┌──────────────────────┐
│ JSON lines, stdout │  │ Wire server          │  │ Call recorder        │
│ → p25 monitor, jq, │  │ (--serve, TCP)       │  │ (--output-dir)       │
│   files, anything  │  │ → p25 listen clients │  │ {talkgroup}_{call}   │
│                    │  │   mix and pan calls  │  │ .wav / .opus         │
└────────────────────┘  └──────────────────────┘  └──────────────────────┘
```

`p25 cc` is the left column on its own: one channel pipeline on the control channel, printing JSON lines.

### Channel pipeline

Every channel, control or voice, runs the same pipeline:

```
┌──────────────────────────────────────────────────────────────┐
│  Channelizer (shared by every channel)                       │
│  DC blocker (0.5 Hz) → FFT filter bank → channel's bins      │
│  channel frequency − capture centre → 0 Hz, decimated        │
│  through the multi-stage cascade, as one filter              │
└───────────────────────────┬──────────────────────────────────┘
                            │ Complex<f32> @ 24 kHz
                            ▼
              ┌─────────────┴──────────────┐
              │                            │
      C4FM    ▼                            ▼   CQPSK
┌──────────────────────┐    ┌──────────────────────────────┐
│  Integrate-and-Dump  │    │  AFC → AGC → RX filter       │
│  Sync-led Timing     │    │  Gardner → Diff Decoder      │
│  4-Level Slicer      │    │  Costas → arg() → Slicer     │
└──────────┬───────────┘    └──────────────┬───────────────┘
           │                               │
           └───────────┬───────────────────┘
                       │ Dibits + Sync
                       ▼
┌──────────────────────────────────────────────────────────────┐
│                    Protocol Decoder                          │
│  Status Deinterleave → NID [BCH(63,16,23)] → Route by DUID   │
│                                                              │
│  TSDU: Deinterleave → Trellis → CRC → TSBK parser            │
│  Voice: LDU1/LDU2 → Golay/RS FEC → IMBE vocoder → PCM        │
└───────────────────────────┬──────────────────────────────────┘
                            │ Decoder events
                            ▼
                 Call engine and outputs (above)
```

For a detailed description of every pipeline stage with parameters, see [docs/DECODER.md](docs/DECODER.md).

### Layer Responsibilities

| Layer | Input | Output | Testable With |
|---|---|---|---|
| SDR Source | Hardware/File | Complex IQ samples | Recorded `.iq`/`.cf32`/`.u8`/`.wav` files |
| Channelizer | IQ @ input rate | IQ @ 24 kHz per channel | Synthetic tones, DDC equivalence tests |
| Demodulator (C4FM or CQPSK) | IQ @ 24 kHz | Dibit stream | Synthetic IQ, CQPSK modulator |
| Frame Sync | Dibit stream | Aligned data units | Recorded dibit streams |
| NID + BCH | 32 dibits | NAC + DUID (corrected) | BCH encode/decode roundtrips |
| Trellis Decoder | 96 coded dibits | 12 corrected bytes | Known test vectors from spec |
| TSBK Parser | 12 bytes | Typed message structs | Hex-encoded TSBK fixtures |
| IMBE Vocoder | 88-bit frames | PCM audio (8 kHz) | Bit-exact reference frames |
| CC Follower | TSBKs, sync state | Which control channel to decode | Scripted TSBK timelines, recording fall-over |
| ChannelManager | Grants, wideband IQ | Voice pipelines, events in sample order | Lagging-thread and drop tests |
| Call Engine (CallStream) | Grants, voice events | Call start/audio/update/end, quality | State-machine table tests, gold samples |
| JSON Serializer | Event structs | JSON lines | Unit tests on structs |
| Wire Server / Listen | Call events | TCP frames → mixed stereo PCM | Wire round-trips, serve + listen end-to-end |
| Call Recorder | Call events | One WAV/Opus file per call | Deterministic recordings |

Each layer boundary is a clean interface with a well-defined data type. No layer reaches into another layer's internals.

---

## Technology

| Component | Choice | Rationale |
|---|---|---|
| Language | Rust | Performance of C, safety guarantees, excellent tooling, `cargo install` distribution |
| SDR Interface | SoapySDR (via `soapysdr` crate) | Hardware-agnostic, supports all major SDR devices |
| SDRplay | Native `sdrplay_api` 3.15 (FFI, `--features sdrplay`) | Full RSPdx control on Windows and Linux without SoapySDR |
| DSP Math | `num-complex` | Standard Rust numerics for complex IQ samples |
| Serialization | `serde` + `serde_json` | Industry-standard, zero-boilerplate JSON output |
| CLI | `clap` | Derive-based arg parsing, subcommand support |
| Logging | `tracing` | Structured logging with levels, filterable at runtime |
| Testing | Built-in (`cargo test`) | No external test framework needed |

---

## P25 Concepts

A brief primer on the P25 trunking concepts this project deals with. See TIA-102 for the full specification.

### Trunked Radio

Unlike conventional radio where each group gets a dedicated frequency, a trunked system shares a pool of voice frequencies across all users. A **control channel** broadcasts continuously, coordinating which talkgroup gets which frequency for each transmission. Radios monitor the control channel and jump to the assigned voice frequency when their talkgroup is granted a channel.

### Control Channel

The control channel transmits **Trunking Signaling Blocks (TSBKs)** — short data messages that describe system activity. Key TSBK message types include:

- **Channel Grants** (`GRP_V_CH_GRANT`) — assigns a voice frequency to a talkgroup. This is the core message that tells a scanner where to tune.
- **Channel Grant Updates** (`GRP_V_CH_GRANT_UPDT`) — updates for ongoing calls.
- **Unit Registrations** (`U_REG_RSP`) — a radio registering on the system.
- **Affiliations** (`GRP_AFF_RSP`) — a radio joining a talkgroup.
- **Identifier Updates** (`IDEN_UP`) — maps logical channel numbers to actual RF frequencies.
- **Adjacent Site** (`ADJ_STS_BCST`) — information about neighboring sites in a multi-site system.
- **System Info** (`RFSS_STS_BCST`, `NET_STS_BCST`) — system identity and configuration.
- **Alternate Control Channels** (`SCCB`) — the other frequencies this site's control channel can move to.

### C4FM Modulation

P25 Phase I uses Compatible 4-level FM (C4FM) — a 4FSK modulation scheme transmitting at 4800 symbols/second, with each symbol encoding 2 bits (a "dibit"), for a raw data rate of 9600 bps. The four deviation levels map to dibit values 0, 1, 2, 3.

### Simulcast

In simulcast systems, multiple towers transmit the same signal on the same frequency simultaneously for seamless coverage. This causes multipath interference at locations equidistant from two towers. Control channel data is resilient to this due to error correction, but voice audio can be severely degraded without equalization.

---

## Development

### Prerequisites

- Rust toolchain (stable, latest): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- SoapySDR development libraries: `sudo apt install libsoapysdr-dev`
- SoapySDR driver for your hardware (e.g., `soapysdr-module-rtlsdr`)
- An SDR device or recorded IQ files for testing

### Building

```bash
git clone https://github.com/youruser/trunker.git
cd trunker
cargo build --release
```

### Running Tests

```bash
# Full test suite
cargo test

# With output for debugging
cargo test -- --nocapture

# Run a specific test module
cargo test tsbk::tests

# Run integration tests with IQ fixtures
cargo test --test decode_pipeline

# Run the sample-file regression tests (needs the git-ignored captures in samples/iq/)
cargo test --release -p trunker -- --ignored --skip rtlsdr_reads_nonzero_samples
```

An ignored test whose sample file is missing fails, and the message names the
path and the environment variable that overrides it (for example
`TRUNKER_WIDEBAND_IQ`). To skip missing samples instead, set
`TRUNKER_ALLOW_MISSING_SAMPLES=1`; each skipped test prints
`SKIPPED: <test>: missing <path>` to stderr.

### Recording IQ Files for Development

Capture raw IQ samples for offline development and regression testing:

```bash
# Using SoapySDR's command-line utility
SoapySDRUtil --probe  # verify your device is detected

# Using rx_sdr (from soapy-tools)
rx_sdr -d "driver=rtlsdr" -f 853450000 -s 2400000 -g 40 -n 57600000 capture_30s.iq

# This gives you 30 seconds of IQ at 2.4 MSPS in u8 format (~144 MB)
# Note: rx_sdr produces u8 (RTL-SDR native); decode it with --format u8
```

### Project Structure

```
trunker/
├── Cargo.toml
├── Cargo.lock
├── CLAUDE.md
├── README.md
├── LICENSE
├── rustfmt.toml
├── .gitignore
│
├── src/
│   ├── main.rs                  # CLI entry point (p25 cc, trunk, debug, devices, monitor)
│   ├── lib.rs                   # Library root, re-exports all modules
│   ├── pipeline.rs              # Per-channel DSP + protocol decode pipeline
│   ├── channel_manager.rs       # Wideband trunked decoder (CC + voice channels)
│   │
│   ├── sdr/
│   │   ├── mod.rs
│   │   ├── soapy_source.rs      # Live SDR via SoapySDR
│   │   ├── cf32_reader.rs       # IQ file replay (CF32 format)
│   │   ├── u8_reader.rs         # IQ file replay (U8 / RTL-SDR native format)
│   │   ├── wav_reader.rs        # IQ file replay (16-bit stereo WAV / RF64, e.g. SDRconnect)
│   │   └── error.rs
│   │
│   ├── dsp/
│   │   ├── mod.rs
│   │   ├── fm_demod.rs          # C4FM detector + integrate-and-dump (BAAA-B §8.6)
│   │   ├── c4fm_mod.rs          # C4FM modulator (test signal generation)
│   │   ├── cqpsk_demod.rs       # CQPSK coherent demodulator (simulcast)
│   │   ├── cqpsk_mod.rs         # CQPSK modulator (test signal generation)
│   │   ├── afc.rs               # CQPSK automatic frequency control, LO error (ppm)
│   │   ├── costas.rs            # Costas PLL for carrier recovery
│   │   ├── gardner.rs           # Gardner timing error detector and clock recovery loop
│   │   ├── timing.rs            # Symbol timing recovery (C4FM path)
│   │   ├── slicer.rs            # Dibit decision slicer
│   │   ├── filter.rs            # FIR decimating low-pass filter
│   │   ├── fir_filter.rs        # Real and complex FIR filters (CQPSK receive filter)
│   │   ├── cqpsk_rx_filter.rs   # CQPSK receive filter (BAAA-B §8.3)
│   │   ├── agc.rs               # Automatic gain control
│   │   ├── nco.rs               # Numerically controlled oscillator
│   │   ├── quality.rs           # Symbol quality: EVM, phase error, SNR estimate
│   │   ├── interpolator.rs      # Polynomial interpolator
│   │   ├── diff_decoder.rs      # Differential decoder (CQPSK)
│   │   └── sync.rs              # 48-bit frame sync word detection
│   │
│   ├── p25/
│   │   ├── mod.rs
│   │   ├── types.rs             # Newtypes: Nac, TalkgroupId, Frequency, etc.
│   │   ├── consts.rs            # Protocol constants
│   │   ├── error.rs             # P25 error types (thiserror)
│   │   ├── bch.rs               # BCH(63,16,23) decoder for NID error correction
│   │   ├── nid.rs               # Network ID decode (BCH + integrity gating)
│   │   ├── receiver.rs          # Data unit receiver state machine
│   │   ├── tsbk.rs              # TSBK opcode parser (all message types)
│   │   ├── trellis.rs           # 1/2 rate trellis codec
│   │   ├── interleave.rs        # TSBK dibit deinterleaving
│   │   ├── crc.rs               # CRC-16 (CCITT) for TSBK verification
│   │   ├── status.rs            # Status symbol deinterleaving
│   │   ├── ident.rs             # Identifier table (channel → frequency)
│   │   │
│   │   ├── coding/              # Forward error correction
│   │   │   ├── mod.rs
│   │   │   ├── golay.rs         # (24,12) extended Golay
│   │   │   ├── hamming.rs       # (15,11) Hamming
│   │   │   ├── reed_solomon.rs  # (24,12,13) and (24,16,9) Reed-Solomon
│   │   │   ├── galois.rs        # GF(2^6) field arithmetic
│   │   │   ├── cyclic.rs        # Cyclic code for low-speed data
│   │   │   └── bmcf.rs          # Bush-Caldwell-Murthy-Fang decoder
│   │   │
│   │   └── voice/               # Voice data unit decoding
│   │       ├── mod.rs
│   │       ├── frame.rs         # IMBE voice frame (88-bit chunks)
│   │       ├── frame_group.rs   # LDU1/LDU2 frame group receiver
│   │       ├── header.rs        # Voice header (HDU) decoder
│   │       ├── terminator.rs    # Voice LC terminator (TDULC) decoder
│   │       ├── control.rs       # Link Control word (LDU1)
│   │       ├── crypto.rs        # Crypto Control word (LDU2)
│   │       ├── descramble.rs    # Voice frame descrambling
│   │       └── pn.rs            # PN sequence generation
│   │
│   ├── vocoder/                 # IMBE vocoder (voice frame → PCM audio)
│   │   ├── mod.rs
│   │   ├── decode.rs            # Frame decoder (88-bit IMBE → 160 PCM samples)
│   │   ├── frame.rs             # Bit unpacking and parameter extraction
│   │   ├── params.rs            # Vocoder parameter structures
│   │   ├── spectral.rs          # Spectral amplitude reconstruction
│   │   ├── enhance.rs           # Spectral enhancement
│   │   ├── voiced.rs            # Voiced synthesis (harmonic oscillators)
│   │   ├── unvoiced.rs          # Unvoiced synthesis (shaped noise)
│   │   ├── gain.rs              # Adaptive gain control
│   │   ├── prev.rs              # Previous frame state
│   │   ├── window.rs            # Synthesis window functions
│   │   ├── consts.rs            # Vocoder constants
│   │   ├── coefs.rs             # Coefficient tables
│   │   ├── allocs.rs            # Band allocation tables
│   │   ├── scan.rs              # Bit scanning utilities
│   │   ├── descramble.rs        # Frame descrambling
│   │   ├── quality.rs           # Frame classes by the repeat/mute rules
│   │   └── error.rs             # Vocoder error types
│   │
│   ├── debug/                   # p25 debug subcommand (diagnostic tools)
│   │   ├── mod.rs               # CLI types, dispatch, decode-cc/decode-voice
│   │   ├── info.rs              # File inspection (format, duration, stats)
│   │   └── filter.rs            # Channel extraction (NCO + LPF + decimate)
│   │
│   ├── output/
│   │   ├── mod.rs
│   │   └── json.rs              # JSON serialization (TSBKs + voice events)
│   │
│   └── monitor/                 # TUI for p25 monitor subcommand
│       ├── mod.rs
│       ├── event.rs             # Monitor event types
│       ├── parse.rs             # JSON line parser (stdin)
│       ├── state.rs             # Talkgroup/grant state tracking
│       ├── ui.rs                # Terminal UI rendering
│       └── error.rs
│
├── tests/                       # Integration tests
│   ├── channelizer.rs           # Wideband channelizer tests
│   ├── cqpsk_signal.rs          # CQPSK signal generation tests
│   ├── decode_pipeline.rs       # End-to-end decode pipeline tests
│   ├── monitor_state.rs         # Monitor state machine tests
│   ├── sample_rate_config.rs    # Sample rate / decimation tests
│   └── soapy_source.rs          # SDR source integration tests
│
├── samples/                     # Radio captures and test tools
│   ├── decode_test.py           # OP25 comparison test harness
│   ├── op25_gold_reference.py   # Gold standard reference generator
│   ├── op25_gold_comparison.json
│   ├── op25_gold_cqpsk.json
│   ├── op25_gold_fsk4.json
│   ├── op25_reference/          # OP25 reference data
│   └── iq/                      # Raw IQ recordings (git-ignored)
│
└── docs/                        # Documentation
    ├── DECODER.md               # Detailed decoder pipeline reference
    └── external-refs/           # Private submodule: licensed TIA-102 PDFs (maintainers only)
```

### Directory Conventions

- **`src/`** — All application source code. Standard Rust layout with `main.rs` as entry point and `lib.rs` as library root. Unit tests live in `#[cfg(test)] mod tests` blocks within each source file.
- **`tests/`** — Integration tests that exercise the pipeline end-to-end. Rust runs these with `cargo test` automatically.
- **`samples/`** — Radio captures and OP25 gold-standard comparison data for development and regression testing. IQ recordings in `samples/iq/` are git-ignored due to size.
- **`docs/`** — Detailed decoder pipeline documentation (`DECODER.md`). The TIA-102 standards are licensed and are **not** distributed with trunker. Maintainers get them through the private submodule `docs/external-refs`; anyone else can buy them from TIA.

---

## Rust Style Guidelines

This project prioritizes readable, well-structured Rust. Follow these conventions:

### General Principles

- **Clarity over brevity.** Spell things out. `talkgroup_id` not `tgid`. `control_channel_frequency` not `cc_freq`. The P25 spec is dense enough — the code shouldn't add another layer of cryptic abbreviations.
- **Match the spec vocabulary.** Use P25 terminology from TIA-102 where it exists. If the spec says "Network Access Code," the struct field is `network_access_code`, not `nac_value` or `access_code`.
- **No magic numbers.** Constants get names. `const FRAME_SYNC_PATTERN: u64 = 0x5575F5FF77FF;` not a bare hex literal in the middle of a function.
- **Small functions.** If a function doesn't fit on a screen (~40 lines), it's doing too much. Break it into named steps.

### Types and Data Modeling

- **Use newtypes for domain concepts.** `struct Frequency(u64)`, `struct TalkgroupId(u16)`, `struct UnitId(u32)`. This prevents mixing up bare integers and makes function signatures self-documenting.
- **Use enums for TSBK opcodes and message types.** Rust's enum + match is perfect for protocol decoding. Every opcode should be a variant, and the compiler will warn you if you miss one.

```rust
// Good: exhaustive, self-documenting
enum TsbkOpcode {
    GroupVoiceChannelGrant,
    GroupVoiceChannelGrantUpdate,
    UnitRegistrationResponse,
    AdjacentStatusBroadcast,
    // ...
    Unknown(u8),
}

// Good: newtype prevents mixing up talkgroup and unit IDs
struct TalkgroupId(u16);
struct UnitId(u32);
struct Frequency(u64);

fn handle_grant(tg: TalkgroupId, freq: Frequency, src: UnitId) { ... }
```

- **Prefer structs with named fields over tuples** for anything that crosses a module boundary.
- **Derive liberally.** `#[derive(Debug, Clone, PartialEq)]` on almost everything. `Serialize` on anything that reaches the output layer.

### Error Handling

- **Use `thiserror` for library error types.** Define a clear error enum per module.
- **Use `anyhow` in `main.rs` and CLI glue** where you just need to propagate errors with context.
- **No `.unwrap()` in library code.** Ever. Return `Result` or `Option` and let the caller decide.
- **`.unwrap()` is acceptable in tests** and in `main()` after argument validation where failure means a bug.

```rust
// Good: clear error types
#[derive(Debug, thiserror::Error)]
enum TsbkError {
    #[error("CRC mismatch: expected {expected:#06x}, got {actual:#06x}")]
    CrcMismatch { expected: u16, actual: u16 },

    #[error("unknown opcode: {0:#04x}")]
    UnknownOpcode(u8),

    #[error("insufficient data: need {need} bits, have {have}")]
    InsufficientData { need: usize, have: usize },
}
```

### Module Organization

- **One concept per file.** `fm_demod.rs` contains FM demodulation and nothing else.
- **`mod.rs` files are thin.** They re-export public items and maybe contain a sentence of module-level docs. No business logic.
- **Public API surface should be minimal.** Default to `pub(crate)`. Only mark things `pub` if they're part of the tool's external interface or needed for integration tests.

### Documentation

- **Doc comments on every public item.** At minimum, one sentence explaining what it does.
- **Include units in doc comments for numeric parameters.** "Frequency in Hz", "Sample rate in samples per second", "Deviation in Hz".
- **Link to TIA-102 section numbers** where relevant, so reviewers can cross-reference the spec.

```rust
/// Decode a Trunking Signaling Block (TSBK) from raw corrected bits.
///
/// Expects exactly 96 bits of trellis-decoded, error-corrected data.
/// Returns the parsed message or an error if the CRC check fails
/// or the opcode is malformed.
///
/// Reference: TIA-102.AABB-B (TSBK format), TIA-102.AABC-E (messages)
pub fn decode_tsbk(bits: &BitSlice) -> Result<TsbkMessage, TsbkError> {
    // ...
}
```

### Testing

- **Unit tests live in the same file** as the code they test, in a `#[cfg(test)] mod tests` block.
- **Integration tests live in `tests/`.** These test the full pipeline from IQ/dibits through JSON output.
- **Use fixtures for protocol data.** Commit known-good TSBK hex strings with expected parse results. These are your regression suite.
- **Test the boundaries.** Malformed input, truncated frames, unknown opcodes, CRC failures. The RF world is noisy — the decoder must handle garbage gracefully.
- **Property-based testing with `proptest`** for DSP functions where applicable (e.g., verify that encode → decode round-trips correctly).

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_group_voice_channel_grant() {
        let bits = bits_from_hex("...");
        let msg = decode_tsbk(&bits).unwrap();

        assert_eq!(msg.opcode, TsbkOpcode::GroupVoiceChannelGrant);
        assert_eq!(msg.talkgroup, TalkgroupId(3769));
        assert_eq!(msg.frequency, Frequency(851_325_000));
    }

    #[test]
    fn reject_bad_crc() {
        let mut bits = bits_from_hex("...");
        bits.set(50, !bits[50]); // flip a bit

        assert!(matches!(
            decode_tsbk(&bits),
            Err(TsbkError::CrcMismatch { .. })
        ));
    }
}
```

### Formatting and Linting

- **Always `cargo fmt`** before committing. No exceptions.
- **`cargo clippy` must pass clean.** Treat warnings as errors in CI: `cargo clippy -- -D warnings`.
- **Line length: 100 characters.** Configured in `rustfmt.toml`.

```toml
# rustfmt.toml
max_width = 100
use_field_init_shorthand = true
use_try_shorthand = true
```

---

## Roadmap

### Implemented

- [x] Project structure and build system
- [x] SoapySDR source + IQ file replay — CF32 and U8 formats (`src/sdr/`)
- [x] C4FM FM demodulator (`src/dsp/fm_demod.rs`)
- [x] CQPSK demodulator for simulcast systems (`src/dsp/cqpsk_demod.rs`)
- [x] Multi-stage decimation pipeline, ≤10x per stage (`src/pipeline.rs`)
- [x] Gardner clock recovery and dibit slicer (`src/dsp/timing.rs`)
- [x] Frame synchronization (48-bit sync word detection) (`src/dsp/sync.rs`)
- [x] Trellis 1/2 rate decoder (`src/p25/trellis.rs`)
- [x] Error correction: Golay, Hamming, Reed-Solomon (`src/p25/coding/`)
- [x] BCH(63,16,23) NID error correction — corrects up to 11 bit errors (`src/p25/bch.rs`)
- [x] TSBK CRC validation (`src/p25/crc.rs`)
- [x] TSBK opcode parser (channel grants, affiliations, system info) (`src/p25/tsbk.rs`)
- [x] JSON output to stdout (`src/output/json.rs`)
- [x] Identifier table tracking (logical channel → frequency mapping) (`src/p25/ident.rs`)
- [x] Adjacent site tracking (`src/p25/tsbk.rs`)
- [x] NID integrity gating with strict/permissive policy (`src/p25/nid.rs`)
- [x] Voice frame decoding — IMBE frames, LDU1/LDU2, HDU, terminators (`src/p25/voice/`)
- [x] IMBE vocoder — 88-bit voice frames to 8 kHz PCM audio (`src/vocoder/`)
- [x] Wideband trunked decoder — `p25 trunk` (`src/channel_manager.rs`)
- [x] Monitor TUI — `p25 monitor` (`src/monitor/`)
- [x] Debug subcommand — file info, channel filter, decode tools (`src/debug/`)

### Future

- [ ] ZeroMQ publisher output (optional feature flag)
- [ ] IQ file recording mode
- [ ] Adaptive equalizer for simulcast compensation
- [ ] Phase II TDMA support

---

## Troubleshooting

- **No decodes on a simulcast system?** Use `--modulation cqpsk`. The default C4FM demodulator will not lock onto CQPSK signals. Simulcast systems use CQPSK (also called LSM) for control and voice channels.

- **Use manual gain, not AGC.** `--gain 40` is recommended over `--auto-gain`. Automatic gain control can destabilize the CQPSK Costas PLL, causing intermittent decode failures.

- **Sample rate must be a multiple of 24000 Hz.** The decoder validates this at startup and suggests the nearest valid rates. Common choices: 48000, 240000, 480000, 960000, 2400000.

- **SDRplay: set `rfgain_sel` explicitly.** The default RF gain table index (4) is often too low. Use `--setting rfgain_sel=24` for better sensitivity.

- **SDRplay: disable HDR mode for 800 MHz.** HDR mode only works below 2 MHz. Use `--setting hdr_ctrl=false` for 800 MHz P25 systems.

- **SDRplay: disable bias-T unless needed.** Use `--setting biasT_ctrl=false` unless you are powering an external LNA through the antenna port.

- **Viewing logs while piping.** When stdout is piped (e.g., `p25 cc ... | p25 monitor`) and stderr is the terminal, stderr is suppressed to avoid corrupting the TUI. Fatal errors still reach the terminal, and `p25 trunk` without `--json-output` or with `--serve`/`--web`, `p25 listen` and `p25 debug` keep stderr. To see decode logs: `p25 cc ... 2>decode.log | p25 monitor`. Set `RUST_LOG=debug` for verbose output.

---

## References

- [TIA-102.AABC-E](https://www.tiaonline.org/) — P25 Trunking Control Channel Messages
- [TIA-102.AABB-B](https://www.tiaonline.org/) — P25 Trunking Control Channel Formats
- [TIA-102.AABF-D](https://www.tiaonline.org/) — P25 Link Control Word Formats and Messages
- [TIA-102.BAAA](https://www.tiaonline.org/) — P25 Common Air Interface (C4FM)
- [RadioReference SRRCS Wiki](https://wiki.radioreference.com/index.php/Sacramento_Regional_Radio_Communications_System_(SRRCS)_P25)
- [OP25](https://github.com/boatbod/op25) — Open source P25 decoder (reference implementation)
- [trunk-recorder](https://github.com/robotastic/trunk-recorder) — GNU Radio based P25 recorder
- [SoapySDR](https://github.com/pothosware/SoapySDR) — Vendor-neutral SDR abstraction

---

## License

MIT OR Apache-2.0 (dual-licensed, standard Rust convention)
