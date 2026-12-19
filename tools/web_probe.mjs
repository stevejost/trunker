#!/usr/bin/env node
// Checks a web protocol v1 server (tools/web_mock.mjs or `p25 trunk --web`)
// against the contract: page files, 404s, hello then talkgroups first, event
// shapes, audio frame layout, and no audio for encrypted calls.
//
//   node tools/web_probe.mjs [--url http://127.0.0.1:8089] [--seconds 20]
// Exit status 0 when no violation was seen.

import { parseArgs } from 'node:util';

const { values } = parseArgs({ options: { url: { type: 'string', default: 'http://127.0.0.1:8089' }, seconds: { type: 'string', default: '20' } } });
const base = values.url.replace(/\/$/, '');
const AUDIO_BYTES = 12 + 160 * 2;
const problems = [];
const fail = (message) => { problems.push(message); console.log(`FAIL ${message}`); };

for (const [path, status] of [['/', 200], ['/app.js', 200], ['/scanner.js', 200], ['/audio.js', 200], ['/style.css', 200], ['/nope', 404]]) {
  const response = await fetch(base + path);
  if (response.status !== status) fail(`GET ${path}: ${response.status}, want ${status}`);
}

const counts = { text: 0, audio: 0, call_start: 0, call_update: 0, call_end: 0, other: 0 };
const calls = new Map();
let order = 0;
const socket = new WebSocket(base.replace(/^http/, 'ws') + '/ws');
socket.binaryType = 'arraybuffer';
socket.onmessage = ({ data }) => {
  if (typeof data !== 'string') {
    counts.audio += 1;
    if (data.byteLength !== AUDIO_BYTES) fail(`audio frame of ${data.byteLength} bytes, want ${AUDIO_BYTES}`);
    const id = Number(new DataView(data).getBigUint64(0, true));
    const call = calls.get(id);
    if (!call) fail(`audio for unknown call ${id}`);
    else if (call.encrypted) fail(`audio for encrypted call ${id}`);
    return;
  }
  counts.text += 1;
  const event = JSON.parse(data);
  order += 1;
  if (order === 1 && (event.type !== 'hello' || event.protocol !== 'trunker-web' || event.version !== 1 || event.audio?.sample_rate !== 8000)) fail(`first frame is not a v1 hello: ${data}`);
  if (order === 2 && (event.type !== 'talkgroups' || !Array.isArray(event.talkgroups))) fail(`second frame is not talkgroups: ${data}`);
  if (order <= 2) return;
  if (event.type === 'call_start') {
    for (const key of ['call_id', 'talkgroup', 'frequency_hz', 'timestamp_ms']) if (!Number.isInteger(event[key])) fail(`call_start without ${key}: ${data}`);
    for (const key of ['emergency', 'encrypted']) if (typeof event[key] !== 'boolean') fail(`call_start without ${key}: ${data}`);
    calls.set(event.call_id, { encrypted: event.encrypted });
  } else if (event.type === 'call_update') {
    const call = calls.get(event.call_id);
    if (!call) fail(`call_update for unknown call: ${data}`);
    else if (typeof event.encrypted === 'boolean') call.encrypted ||= event.encrypted;
  } else if (event.type === 'call_end') {
    if (!calls.has(event.call_id)) fail(`call_end for unknown call: ${data}`);
    calls.delete(event.call_id);
  } else {
    counts.other += 1;
    return;
  }
  counts[event.type] += 1;
};
socket.onerror = () => fail('websocket error');
await new Promise((resolve) => setTimeout(resolve, Number(values.seconds) * 1000));
socket.close();
console.log(JSON.stringify(counts));
if (counts.text < 2) fail('no hello/talkgroups received');
console.log(problems.length === 0 ? 'OK' : `${problems.length} problem(s)`);
process.exit(problems.length === 0 ? 0 : 1);
