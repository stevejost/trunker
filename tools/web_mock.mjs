#!/usr/bin/env node
// Mock of `p25 trunk --web` for exercising clients without a radio. Serves
// the vanilla page (crates/p25/web/) at / and, once built, the React app
// (clients/apps/scanner-web/dist/) under /app/, and plays a scripted loop
// of synthetic calls with tone audio, over web protocol v1 at /ws (raw PCM)
// and trunker-wire at /wire (Opus; one frame per binary message, as
// crates/p25/src/web/wire.rs). Node stdlib only; synthetic IDs only.
//
//   node tools/web_mock.mjs [--host 127.0.0.1] [--port 8089] [--start-in 0] [--busy]
//
// --port 0 picks a free port; the listening line names it. --start-in
// holds the first loop back that many seconds, so a client sees the
// system idle first. --busy adds rush-hour traffic: many short calls at
// once, some with long names, to see how a layout copes.
//
// /wire speaks as the engine does since #251: a hello naming the system
// and its investigate window, the talkgroup table in `talkgroups` parts,
// then the open patch and calls; `investigate` is answered on the socket
// that asked. Audio is the golden audio fixture's Opus packet
// (clients/packages/protocol/fixtures/) for every 20 ms of every call,
// under the call's id and sequence: no Opus encoder needed. /wire/signal
// gets the hello and refuses `signal_subscribe` as not enabled, as an
// engine run without --signal-debug.
//
// Mark "Sheriff Dispatch" P1 in the page to see it preempt Fire Dispatch.
// Sheriff Tac 4 and Fire Tac 5 are patched into a supergroup (#174) for the
// whole run; one call in the loop is granted on it.

import { createServer } from 'node:http';
import { createHash } from 'node:crypto';
import { existsSync, readFileSync, statSync } from 'node:fs';
import { isAbsolute, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const { values: args } = parseArgs({
  options: { host: { type: 'string', default: '127.0.0.1' }, port: { type: 'string', default: '8089' }, 'start-in': { type: 'string', default: '0' }, busy: { type: 'boolean', default: false } },
});
const HOST = args.host;
const PORT = Number(args.port);
const WEB = fileURLToPath(new URL('../crates/p25/web/', import.meta.url));
const FILES = { '/': 'index.html', '/app.js': 'app.js', '/scanner.js': 'scanner.js', '/audio.js': 'audio.js', '/style.css': 'style.css' };
const APP = fileURLToPath(new URL('../clients/apps/scanner-web/dist/', import.meta.url));
const TYPES = { html: 'text/html; charset=utf-8', js: 'text/javascript; charset=utf-8', css: 'text/css; charset=utf-8', wasm: 'application/wasm', svg: 'image/svg+xml' };
const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';
const FIXTURES = fileURLToPath(new URL('../clients/packages/protocol/fixtures/', import.meta.url));
// trunker-wire (crates/wire/src/frame.rs): length:u32 BE (kind + payload) | kind:u8 | payload.
const WIRE = { hello: 1, event: 2, audio: 3, command: 4, heartbeat: 5, signal_event: 6, signal_data: 7 };
const WIRE_HEADER_BYTES = 5;
const WIRE_AUDIO_HEADER_BYTES = 12; // call id u64 BE, sequence u32 BE
const WIRE_OPUS_PACKET = readFileSync(FIXTURES + 'audio.bin').subarray(WIRE_HEADER_BYTES + WIRE_AUDIO_HEADER_BYTES);
const WIRE_HEARTBEAT_MS = 15_000;
const CLOSE_PROTOCOL_ERROR = 1002;
const MAX_QUEUE_BYTES = 1 << 20;
const SYSTEM = 'Synthetic County';
const LOOP_MS = 40_000;
const INVESTIGATE_WINDOW_S = 120;
/** Talkgroups per `talkgroups` part: small, so the table comes in several parts as a large one would. */
const TALKGROUPS_PER_PART = 4;

const TALKGROUPS = [
  [4101, 'Sheriff Dispatch', 'Law Dispatch', 'Sheriff'], [4102, 'Sheriff Tac 2', 'Law Tac', 'Sheriff'],
  [4103, 'Sheriff Tac 3', 'Law Tac', 'Sheriff'], [4104, 'Sheriff Tac 4', 'Law Tac', 'Sheriff'],
  [5201, 'Fire Dispatch', 'Fire Dispatch', 'Fire'], [5205, 'Fire Tac 5', 'Fire-Tac', 'Fire'],
  [6301, 'Public Works 1', 'Public Works', 'County Services'],
].map(([talkgroup, alpha_tag, tag, category]) => ({ talkgroup, alpha_tag, description: `${alpha_tag} (synthetic)`, tag, category, mode: 'D' }));

// --busy: talkgroups of its own, some with long names.
const BUSY_NAMES = ['Metro PD North Dispatch', 'Metro PD South Dispatch', 'County Emergency Medical Coordination', 'Transit Ops', 'Airport Operations Ground Support', 'Parks', 'Hospital Notification Network East', 'Fire Mutual Aid 2'];
if (args.busy) {
  BUSY_NAMES.forEach((alpha_tag, i) => TALKGROUPS.push({ talkgroup: 8001 + i, alpha_tag, description: `${alpha_tag} (synthetic)`, tag: 'Multi-Dispatch', category: i % 2 === 0 ? 'Metro' : 'Regional', mode: 'D' }));
}

// The golden hello (the protocol and audio format) naming this mock's
// system and its investigate buffer, as the engine's hello does (#251).
const GOLDEN_HELLO = JSON.parse(readFileSync(FIXTURES + 'hello.bin').subarray(WIRE_HEADER_BYTES).toString());
const HELLO = { ...GOLDEN_HELLO, systems: [{ name: SYSTEM, investigate: { window_s: INVESTIGATE_WINDOW_S } }] };

// The table as the engine sends it on /wire: one `talkgroups` event per part, in order.
const PARTS = Math.ceil(TALKGROUPS.length / TALKGROUPS_PER_PART);
const TALKGROUP_PARTS = Array.from({ length: PARTS }, (_, part) => ({
  type: 'talkgroups', system: SYSTEM, part, parts: PARTS,
  talkgroups: TALKGROUPS.slice(part * TALKGROUPS_PER_PART, (part + 1) * TALKGROUPS_PER_PART),
}));

// A supergroup patch as `p25 trunk --web` announces it: the supergroup is
// one of its members, as on SRRCS.
const PATCH = { type: 'patch_started', system: SYSTEM, supergroup: 4104, members: [4104, 5205], timestamp_ms: Date.now() };

// [start ms, duration ms, talkgroup, source, flags]; 7001 is not in the table ("Other").
const SCRIPT = [
  [0, 9000, 5201, 1201, {}], [1000, 6000, 4103, 1302, { encrypted: true }],
  [3000, 8000, 4101, null, { update: 1105 }], [13000, 10000, 5205, 1207, {}],
  [15000, 6000, 4102, 1110, { emergency: true }], [24000, 5000, 7001, 1999, {}],
  [30000, 6000, 4101, 1104, {}], [31000, 5000, 6301, 1401, {}],
  [33000, 6000, PATCH.supergroup, 1303, { patched: PATCH.members }],
];

if (args.busy) {
  // A call every 0.8 s, each 2 to 13 s long.
  for (let i = 0; i < 32; i += 1) SCRIPT.push([500 + 800 * i, 2000 + (i * 3700) % 11000, 8001 + (i * 5) % BUSY_NAMES.length, 2001 + i, { encrypted: i % 7 === 3 }]);
}

const clients = new Set(); // web protocol v1 at /ws
const wireClients = new Set(); // trunker-wire at /wire; socket.targets is null (all audio) or a Set of talkgroups
const active = new Map();
const signalClients = new Set(); // trunker-wire at /wire/signal: hello and heartbeats only
const talkgroupOfCall = new Map(); // call id -> talkgroup of recent calls, for investigate replies
const TALKGROUP_MEMORY = 500;
let nextCallId = 1;

function frame(opcode, payload) {
  const n = payload.length;
  const head = Buffer.alloc(n < 126 ? 2 : n < 65536 ? 4 : 10);
  head[0] = 0x80 | opcode;
  if (n < 126) head[1] = n;
  else if (n < 65536) { head[1] = 126; head.writeUInt16BE(n, 2); } else { head[1] = 127; head.writeBigUInt64BE(BigInt(n), 2); }
  return Buffer.concat([head, payload]);
}

function forget(socket) { clients.delete(socket); wireClients.delete(socket); signalClients.delete(socket); }

function send(socket, opcode, payload) {
  if (socket.writableLength > MAX_QUEUE_BYTES) { socket.destroy(); forget(socket); return; }
  socket.write(frame(opcode, payload));
}
const sendJson = (socket, value) => send(socket, 1, Buffer.from(JSON.stringify(value)));

function wireFrame(kind, payload) {
  const out = Buffer.alloc(WIRE_HEADER_BYTES + payload.length);
  out.writeUInt32BE(1 + payload.length, 0);
  out[4] = kind;
  payload.copy(out, WIRE_HEADER_BYTES);
  return out;
}
const sendWire = (socket, bytes) => send(socket, 2, bytes);
const wireEvent = (value) => wireFrame(WIRE.event, Buffer.from(JSON.stringify(value)));

// Events go to every client; the v1 and wire events have the same JSON.
function broadcast(value) {
  for (const s of clients) sendJson(s, value);
  const event = wireEvent(value);
  for (const s of wireClients) sendWire(s, event);
}

function closeWith(socket, code) {
  const payload = Buffer.alloc(2);
  payload.writeUInt16BE(code);
  send(socket, 8, payload);
  socket.end();
  forget(socket);
}

// Minimal client frame parser: answers ping, close and investigate requests
// (#236), ignores everything else.
function onClientData(socket, chunk) {
  socket.buf = Buffer.concat([socket.buf, chunk]);
  for (;;) {
    const b = socket.buf;
    if (b.length < 2) return;
    let len = b[1] & 0x7f; let at = 2;
    if (len === 126) { if (b.length < 4) return; len = b.readUInt16BE(2); at = 4; }
    else if (len === 127) { if (b.length < 10) return; len = Number(b.readBigUInt64BE(2)); at = 10; }
    const masked = (b[1] & 0x80) !== 0;
    if (b.length < at + (masked ? 4 : 0) + len) return;
    const mask = masked ? b.subarray(at, at + 4) : null;
    const start = at + (masked ? 4 : 0);
    const payload = Buffer.from(b.subarray(start, start + len));
    if (mask) for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i & 3];
    socket.buf = b.subarray(start + len);
    const opcode = b[0] & 0x0f;
    if (opcode === 8) { send(socket, 8, payload.subarray(0, 2)); socket.end(); forget(socket); return; }
    if (opcode === 9) send(socket, 10, payload);
    if (socket.wire && (opcode === 1 || opcode === 2)) { if (!onWireMessage(socket, opcode, payload)) return; }
    else if (opcode === 1) onClientText(socket, payload.toString());
  }
}

// A /wire client's message: exactly one frame. Commands set its audio
// subscription; heartbeats and unknown kinds are skipped; text, a broken
// frame or a server-only kind closes with 1002. Returns false once closed.
function onWireMessage(socket, opcode, payload) {
  const length = payload.length >= 4 ? payload.readUInt32BE(0) : 0;
  if (opcode !== 2 || length === 0 || payload.length !== 4 + length) { closeWith(socket, CLOSE_PROTOCOL_ERROR); return false; }
  const kind = payload[4];
  if (kind === WIRE.heartbeat || !Object.values(WIRE).includes(kind)) return true;
  if (kind !== WIRE.command) { closeWith(socket, CLOSE_PROTOCOL_ERROR); return false; }
  let command;
  try { command = JSON.parse(payload.subarray(WIRE_HEADER_BYTES).toString()); } catch { return true; }
  if (socket.signal) {
    // No signal feed here: refuse the subscribe as an engine without --signal-debug does.
    if (command?.type === 'signal_subscribe') sendWire(socket, wireFrame(WIRE.signal_event, Buffer.from(JSON.stringify({ type: 'refused', reason: 'not_enabled' }))));
    return true;
  }
  if (command?.type === 'investigate' && Number.isInteger(command.call_id)) {
    setTimeout(() => sendWire(socket, wireEvent(investigateReply(command.call_id))), INVESTIGATE_DELAY_MS);
  } else if (command?.type === 'subscribe_all') socket.targets = null;
  else if (command?.type === 'subscribe' && Array.isArray(command.targets)) {
    socket.targets = new Set(command.targets.filter((t) => t?.system === SYSTEM).map((t) => t.talkgroup));
  }
  return true;
}

const wantsAudio = (socket, start) => socket.targets === null
  || [start.talkgroup, ...(start.patched_talkgroups ?? [])].some((talkgroup) => socket.targets.has(talkgroup));

function wireAudio(call, sequence) {
  const payload = Buffer.alloc(WIRE_AUDIO_HEADER_BYTES + WIRE_OPUS_PACKET.length);
  payload.writeBigUInt64BE(BigInt(call.start.call_id), 0);
  payload.writeUInt32BE(sequence, 8);
  WIRE_OPUS_PACKET.copy(payload, WIRE_AUDIO_HEADER_BYTES);
  return wireFrame(WIRE.audio, payload);
}

// Saves are not written anywhere: every second request (over /ws and
// /wire together) is refused, so the page's refusal and retry show too.
const INVESTIGATE_DELAY_MS = 300;
let investigateCount = 0;
function investigateReply(callId) {
  investigateCount += 1;
  const reply = { type: 'investigate_reply', call_id: callId };
  if (investigateCount % 2 === 1) {
    Object.assign(reply, { accepted: true, bundle: `investigation-mock-${investigateCount}` });
    if (talkgroupOfCall.has(callId)) reply.talkgroup = talkgroupOfCall.get(callId);
  } else Object.assign(reply, { accepted: false, reason: 'mock: every second save is refused' });
  return reply;
}

function onClientText(socket, text) {
  let message;
  try { message = JSON.parse(text); } catch { return; }
  if (message?.type !== 'investigate' || !Number.isInteger(message.call_id)) return;
  setTimeout(() => sendJson(socket, investigateReply(message.call_id)), INVESTIGATE_DELAY_MS);
}

// The React app's build under /app/, as `p25 --web` with the web-ui
// feature serves it; /app answers like /app/. Nothing outside dist/.
function appFile(path) {
  if (path === '/app' || path === '/app/') return 'index.html';
  if (!path.startsWith('/app/')) return undefined;
  const name = normalize(path.slice('/app/'.length));
  return name.startsWith('..') || isAbsolute(name) ? undefined : name;
}

const server = createServer((req, res) => {
  const path = req.url.split('?')[0];
  const page = req.method === 'GET' ? FILES[path] : undefined;
  const app = req.method === 'GET' && !page ? appFile(path) : undefined;
  const full = page ? WEB + page : app ? APP + app : null;
  if (full === null || !existsSync(full) || !statSync(full).isFile()) { res.writeHead(404, { 'content-type': 'text/plain' }).end('not found\n'); return; }
  res.writeHead(200, { 'content-type': TYPES[full.split('.').pop()] ?? 'application/octet-stream', 'cache-control': 'no-store' });
  res.end(readFileSync(full));
});

server.on('upgrade', (req, socket) => {
  const key = req.headers['sec-websocket-key'];
  const path = req.url.split('?')[0];
  if (!['/ws', '/wire', '/wire/signal'].includes(path) || !key || (req.headers.upgrade ?? '').toLowerCase() !== 'websocket') { socket.destroy(); return; }
  const accept = createHash('sha1').update(key + WS_GUID).digest('base64');
  socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
  socket.setNoDelay(true);
  socket.buf = Buffer.alloc(0);
  socket.on('data', (chunk) => onClientData(socket, chunk));
  socket.on('close', () => forget(socket));
  socket.on('error', () => forget(socket));
  if (path === '/wire/signal') {
    // The signal-only endpoint (#280): the hello, then no event and no audio.
    socket.wire = true;
    socket.signal = true;
    sendWire(socket, wireFrame(WIRE.hello, Buffer.from(JSON.stringify(HELLO))));
    signalClients.add(socket);
    return;
  }
  if (path === '/wire') {
    // Hello, the talkgroup table, then the replay of open patches and calls, as the engine does.
    socket.wire = true;
    socket.targets = null;
    sendWire(socket, wireFrame(WIRE.hello, Buffer.from(JSON.stringify(HELLO))));
    for (const part of TALKGROUP_PARTS) sendWire(socket, wireEvent(part));
    sendWire(socket, wireEvent(PATCH));
    for (const call of active.values()) sendWire(socket, wireEvent(call.start));
    wireClients.add(socket);
    return;
  }
  sendJson(socket, { type: 'hello', protocol: 'trunker-web', version: 1, system: SYSTEM,
    audio: { codec: 'pcm_s16le', sample_rate: 8000, channels: 1, frame_ms: 20 },
    investigate: { enabled: true, window_s: 120 } });
  sendJson(socket, { type: 'talkgroups', talkgroups: TALKGROUPS });
  sendJson(socket, PATCH);
  for (const call of active.values()) sendJson(socket, call.start);
  clients.add(socket);
});

function audioBlock(call) {
  const out = Buffer.alloc(12 + 320);
  out.writeBigUInt64LE(BigInt(call.start.call_id), 0);
  out.writeUInt32LE(call.seq, 8);
  const hz = 300 + (call.start.talkgroup % 7) * 90;
  for (let i = 0; i < 160; i += 1) {
    const n = call.seq * 160 + i;
    const envelope = Math.floor(n / 2000) % 2 === 0 ? 1 : 0.35; // 250 ms pulses
    out.writeInt16LE(Math.round(6000 * envelope * Math.sin((2 * Math.PI * hz * n) / 8000)), 12 + 2 * i);
  }
  call.seq += 1;
  return out;
}

const steps = SCRIPT.flatMap(([at, duration, talkgroup, source, flags], index) => {
  const list = [{ at, run: () => {
    const start = { type: 'call_start', call_id: nextCallId++, system: SYSTEM, talkgroup, source, frequency_hz: 851_012_500 + 25_000 * index,
      slot: null, timestamp_ms: Date.now(), emergency: !!flags.emergency, encrypted: !!flags.encrypted, priority: null };
    if (flags.patched) start.patched_talkgroups = flags.patched;
    active.set(index, { start, seq: 0, frames: 0 });
    talkgroupOfCall.set(start.call_id, talkgroup);
    if (talkgroupOfCall.size > TALKGROUP_MEMORY) talkgroupOfCall.delete(talkgroupOfCall.keys().next().value);
    broadcast(start);
  } }, { at: at + duration, run: () => {
    const call = active.get(index);
    active.delete(index);
    broadcast({ type: 'call_end', call_id: call.start.call_id, reason: 'timeout', frame_count: Math.round(duration / 180), timestamp_ms: Date.now() });
  } }];
  if (flags.update) list.push({ at: at + 500, run: () => broadcast({ type: 'call_update', call_id: active.get(index).start.call_id, source: flags.update }) });
  return list;
}).sort((a, b) => a.at - b.at);

let loopStart = Date.now() + 1000 * Number(args['start-in']);
let nextStep = 0;
let nextBlockAt = Date.now();
setInterval(() => {
  const now = Date.now();
  while (nextStep < steps.length && steps[nextStep].at <= now - loopStart) steps[nextStep++].run();
  if (now - loopStart >= LOOP_MS) { loopStart += LOOP_MS; nextStep = 0; }
  for (; nextBlockAt <= now; nextBlockAt += 20) {
    for (const call of active.values()) {
      if (call.start.encrypted) continue; // never any audio for an encrypted call
      const sequence = call.seq;
      const block = audioBlock(call);
      for (const s of clients) send(s, 2, block);
      const listeners = [...wireClients].filter((s) => wantsAudio(s, call.start));
      if (listeners.length > 0) {
        const audio = wireAudio(call, sequence);
        for (const s of listeners) sendWire(s, audio);
      }
    }
  }
}, 5);
setInterval(() => { for (const s of [...clients, ...wireClients, ...signalClients]) send(s, 9, Buffer.alloc(0)); }, 10_000);
// The engine sends a heartbeat after 15 s idle; the mock is never idle long, so it just sends one every 15 s.
const WIRE_HEARTBEAT = wireFrame(WIRE.heartbeat, Buffer.alloc(0));
setInterval(() => { for (const s of [...wireClients, ...signalClients]) sendWire(s, WIRE_HEARTBEAT); }, WIRE_HEARTBEAT_MS);

server.listen(PORT, HOST, () => {
  const { port } = server.address();
  const app = existsSync(APP + 'index.html') ? `, React app at /app/` : ', no React app (build it to serve /app/)';
  console.log(`web mock: http://${HOST}:${port}/ (${SYSTEM}, ${LOOP_MS / 1000} s loop; trunker-wire at /wire${app})`);
});
