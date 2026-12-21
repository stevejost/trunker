// Page wiring: WebSocket (web protocol v1), DOM rendering and user actions.
// Selection logic lives in scanner.js and playback in audio.js.

import {
  AVOID_OPTIONS, AudioStore, BLOCK_MS, Scanner, formatDuration, formatMHz, parseAudioFrame, parseSettings,
} from './scanner.js';
import { AudioPlayer } from './audio.js';

const PROTOCOL_VERSION = 1;
const RETRY_MIN_MS = 1000;
const RETRY_MAX_MS = 30000;
const TICK_MS = 1000;
const REPLAY_TAIL_BLOCKS = 10000 / BLOCK_MS;
const STORAGE_PREFIX = 'trunker.scanner.v1.';

const $ = (id) => document.getElementById(id);
const now = () => Date.now();

const scanner = new Scanner();
const store = new AudioStore();
/**
 * `?background` (trial, #247): play through an <audio> element with a Media
 * Session, so Android keeps the page running with the screen off.
 */
const backgroundPlay = new URLSearchParams(location.search).has('background');
const player = new AudioPlayer(backgroundPlay ? new Audio() : null);
/** What the Media Session shows now, so it is only set when it changes. */
let mediaTitle = null;
let systemName = null;
let retryMs = RETRY_MIN_MS;
let retryTimer = null;
/** The open WebSocket, for the frames this page sends (Investigate); null while down. */
let socket = null;

// ---------- settings ----------

function storageKey() {
  return STORAGE_PREFIX + (systemName ?? '');
}

function loadSettings() {
  let text = null;
  try {
    text = localStorage.getItem(storageKey());
  } catch {
    // Storage blocked: run with defaults.
  }
  scanner.settings = parseSettings(text);
  player.setVolume(scanner.settings.volume);
  player.setMuted(scanner.settings.muted);
}

function saveSettings() {
  try {
    localStorage.setItem(storageKey(), JSON.stringify(scanner.settings));
  } catch {
    // Storage full or blocked: settings last for this visit only.
  }
}

/** Run a user action, then persist, re-sync audio and redraw. */
function act(action) {
  action(now());
  saveSettings();
  update();
}

// ---------- connection ----------

function setStatus(state, text) {
  $('conn-status').className = `status ${state}`;
  $('conn-text').textContent = text;
}

function connect() {
  clearTimeout(retryTimer);
  setStatus('', 'Connecting');
  const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const ws = new WebSocket(`${scheme}//${location.host}/ws`);
  socket = ws;
  ws.binaryType = 'arraybuffer';
  ws.onopen = () => {
    scanner.resetCalls();
    update();
  };
  ws.onmessage = (message) => {
    if (typeof message.data === 'string') onText(message.data);
    else onAudio(message.data);
  };
  ws.onclose = () => {
    if (socket === ws) socket = null;
    scanner.resetCalls();
    scanner.setInvestigate(null);
    update();
    const seconds = Math.round(retryMs / 1000);
    setStatus('down', `Reconnecting in ${seconds} s`);
    retryTimer = setTimeout(connect, retryMs);
    retryMs = Math.min(RETRY_MAX_MS, retryMs * 2);
  };
}

function onText(text) {
  let message;
  try {
    message = JSON.parse(text);
  } catch {
    return;
  }
  if (!message || typeof message !== 'object') return;
  if (message.type === 'hello') onHello(message);
  else if (message.type === 'talkgroups') scanner.setTalkgroups(message.talkgroups);
  else if (message.type === 'investigate_reply') scanner.handleInvestigateReply(message);
  else if (!scanner.handleEvent(message, now())) return;
  update();
}

function onHello(message) {
  retryMs = RETRY_MIN_MS;
  scanner.setInvestigate(message);
  const name = typeof message.system === 'string' && message.system ? message.system : 'P25 system';
  if (name !== systemName) {
    systemName = name;
    loadSettings();
  }
  $('system-name').textContent = name;
  document.title = `${name} - trunker scanner`;
  const version = message.version === PROTOCOL_VERSION ? '' : ` (protocol v${message.version}, page v1)`;
  setStatus('connected', `Connected${version}`);
}

function onAudio(data) {
  const frame = parseAudioFrame(data);
  const call = frame && scanner.audioCall(frame.callId);
  if (!call) return;
  store.add(call.key, call.talkgroup, frame.samples);
  if (call.id === scanner.currentId) player.pushLive(call.id, frame.samples);
}

// ---------- audio ----------

/** Match the player's live call to the scanner's current call. */
function syncAudio() {
  if (player.clip) return;
  const want = scanner.currentId;
  const have = player.liveCallId;
  if (want === have) return;
  if (have !== null && !scanner.calls.has(have)) player.finishLive();
  else player.stopLive();
  if (want !== null) player.startLive(want);
}

function replay(blocks, label) {
  if (!player.playClip(blocks)) return;
  $('replay-text').textContent = `Replaying ${label}`;
  update();
}

player.onClipEnd = () => update();
player.onStateChange = () => update();

// ---------- rendering helpers ----------

function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key === 'class') node.className = value;
    else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
    else if (key in node) node[key] = value;
    else node.setAttribute(key, value);
  }
  for (const child of children) if (child !== null) node.append(child);
  return node;
}

function setText(node, text) {
  if (node.textContent !== text) node.textContent = text;
}

/** Keyed list update: rows survive redraws, so focus and open selects stay put. */
const rowMaps = new WeakMap();

function syncRows(parent, items, keyOf, create, refresh) {
  if (!rowMaps.has(parent)) rowMaps.set(parent, new Map());
  const rows = rowMaps.get(parent);
  const keep = new Set();
  items.forEach((item, index) => {
    const key = keyOf(item);
    keep.add(key);
    let row = rows.get(key);
    if (!row) {
      row = create(item);
      rows.set(key, row);
    }
    refresh(row, item);
    if (parent.children[index] !== row) parent.insertBefore(row, parent.children[index] ?? null);
  });
  for (const [key, row] of rows) {
    if (!keep.has(key)) {
      row.remove();
      rows.delete(key);
    }
  }
}

function badges(call) {
  const list = [];
  if (call.emergency) list.push(['EMERGENCY', 'emergency-b']);
  if (call.encrypted) list.push(['ENCRYPTED', 'encrypted']);
  const level = scanner.callPriority(call.talkgroups);
  if (level) list.push([`P${level}`, 'prio']);
  return list;
}

function fillBadges(node, call) {
  const key = badges(call).map(([text]) => text).join(' ');
  if (node.dataset.key === key) return;
  node.dataset.key = key;
  node.replaceChildren(...badges(call).map(([text, cls]) => el('span', { class: `badge ${cls}` }, text)));
}

/** Tooltip of a call's talkgroups: names and numbers of a patch (#174), else none. */
function patchTitle(talkgroups) {
  return talkgroups.length > 1 ? `Patched: ${scanner.callDetail(talkgroups)}` : '';
}

function talkgroupCell(talkgroups) {
  const name = el('span', { class: 'tg-name' });
  const number = el('span', { class: 'tg-num' });
  name.textContent = scanner.callLabel(talkgroups);
  number.textContent = talkgroups.join(' + ');
  return el('span', { title: patchTitle(talkgroups) }, name, number);
}

function prioritySelect(talkgroup) {
  const select = el('select', { 'aria-label': `Priority of ${scanner.label(talkgroup)}` },
    el('option', { value: '0' }, 'None'), el('option', { value: '1' }, 'P1'), el('option', { value: '2' }, 'P2'));
  select.addEventListener('change', () => act((t) => scanner.setPriority(talkgroup, Number(select.value), t)));
  return select;
}

function unit(source) {
  return source === null ? '—' : String(source);
}

function clockTime(ms) {
  return new Date(ms).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' });
}

function timeLeft(expiresAt, t) {
  if (expiresAt === null) return 'Always';
  const minutes = Math.ceil((expiresAt - t) / 60000);
  if (minutes < 60) return `${minutes} min left`;
  const hours = Math.floor(minutes / 60);
  return `${hours} h ${String(minutes % 60).padStart(2, '0')} min left`;
}

// ---------- rendering ----------

function renderHeader() {
  const mode = scanner.mode;
  $('mode-scan').setAttribute('aria-pressed', String(mode === 'scan'));
  $('mode-hold').setAttribute('aria-pressed', String(mode === 'hold'));
  $('mode-dept').setAttribute('aria-pressed', String(mode === 'dept'));
  $('mode-hold').disabled = mode !== 'hold' && scanner.holdCandidate() === null;
  const dept = scanner.deptCandidate();
  $('mode-dept').disabled = mode !== 'dept' && dept === null;
  $('mode-dept').title = dept === null
    ? 'Hold on a department: needs a talkgroup with a category in the talkgroup file'
    : `Hold on every talkgroup in ${dept}`;
  const muted = scanner.settings.muted;
  $('mute').setAttribute('aria-pressed', String(muted));
  $('mute').setAttribute('aria-label', muted ? 'Unmute audio' : 'Mute all audio');
  $('mute-waves').toggleAttribute('hidden', muted);
  $('mute-cross').toggleAttribute('hidden', !muted);
  const volume = String(Math.round(scanner.settings.volume * 100));
  if (document.activeElement !== $('volume')) $('volume').value = volume;
  $('audio-gate').hidden = player.running;
}

function renderEmergency() {
  const alerts = [...scanner.alerts.values()];
  $('emergency').hidden = alerts.length === 0;
  if (alerts.length === 0) return;
  const first = alerts[0];
  const who = first.source === null ? '' : `, unit ${first.source}`;
  const more = alerts.length > 1 ? ` (+${alerts.length - 1} more)` : '';
  setText($('emergency-text'), `EMERGENCY: ${scanner.callDetail(first.talkgroups)}${who}${more}`);
}

function modeNote(wait, t) {
  if (scanner.mode === 'hold') return `Holding on ${scanner.label(scanner.holdTalkgroup)}`;
  if (scanner.mode === 'dept') return `Holding on department: ${scanner.holdDept}`;
  if (wait) return `Delay: waiting for a reply, ${Math.ceil((wait.until - t) / 1000)} s`;
  return scanner.manual ? 'Manual pick' : 'Scanning';
}

/** Ask the server to save `call`'s conversation (#236); the reply arrives as `investigate_reply`. */
function investigate(call) {
  if (!socket || socket.readyState !== WebSocket.OPEN) return;
  const request = scanner.askInvestigate(call);
  if (request) socket.send(request);
  update();
}

/** Text of an Investigate button for `call`. */
function investigateText(call) {
  const asked = call ? scanner.investigation(call.id) : null;
  if (asked?.state === 'asking') return 'Saving…';
  if (asked?.state === 'saved') return 'Saved';
  if (asked?.state === 'refused') return 'Not saved';
  return 'Investigate';
}

/** Tooltip of an Investigate button for `call`: why it cannot be pressed, or what it did. */
function investigateTitle(call) {
  if (!scanner.investigateAvailable()) return 'The server\'s investigate buffer is off';
  if (!call) return 'No call to investigate';
  if (call.encrypted) return 'Encrypted calls are never saved';
  const asked = scanner.investigation(call.id);
  if (asked?.state === 'saved') return 'Saved on the server; it keeps recording until the conversation ends';
  if (asked?.state === 'refused') return `Not saved: ${asked.reason ?? 'refused'}. Press to try again.`;
  return `Save this conversation on the server, from up to ${scanner.investigate.windowSeconds} s back`;
}

/** Set an Investigate button's label, tooltip and state for `call`. */
function renderInvestigate(button, call) {
  setText(button, investigateText(call));
  button.title = investigateTitle(call);
  button.disabled = !scanner.canInvestigate(call);
}

/** The call the now-playing Investigate button saves: the playing call, else the last one of the held talkgroup. */
function nowInvestigateCall() {
  const call = scanner.current();
  if (call) return call;
  const talkgroup = scanner.holdCandidate();
  return talkgroup === null ? null : scanner.recent.find((c) => c.talkgroup === talkgroup) ?? null;
}

function renderNowPlaying(t) {
  const call = scanner.current();
  const wait = scanner.waiting(t);
  const note = $('mode-note');
  setText(note, modeNote(wait, t));
  note.classList.toggle('holding', scanner.mode !== 'scan');
  $('now-live').classList.toggle('on', call !== null);
  const talkgroups = call?.talkgroups ?? wait?.talkgroups ?? null;
  setText($('now-name'), talkgroups ? scanner.callLabel(talkgroups) : 'Waiting for calls');
  $('now-name').title = talkgroups ? patchTitle(talkgroups) : '';
  if (call) fillBadges($('now-badges'), call);
  else $('now-badges').replaceChildren();
  setText($('now-tg'), call ? call.talkgroups.join(' + ') : '—');
  setText($('now-unit'), call ? unit(call.source) : '—');
  setText($('now-freq'), call ? `${formatMHz(call.frequencyHz)} MHz` : '—');
  setText($('now-dur'), call ? formatDuration(scanner.duration(call, t)) : '—');
  for (const id of ['avoid-btn', 'now-priority']) $(id).disabled = call === null;
  $('continue').disabled = call === null && wait === null;
  const select = $('now-priority');
  if (call && document.activeElement !== select) select.value = String(scanner.priority(call.talkgroup));
  const lastTg = scanner.holdCandidate();
  $('replay10').disabled = !player.running || lastTg === null;
  renderInvestigate($('investigate-now'), nowInvestigateCall());
  $('replay-note').hidden = player.clip === null;
}

function renderActive(t) {
  const calls = scanner.activeCalls();
  setText($('active-count'), String(calls.length));
  $('active-empty').hidden = calls.length > 0;
  syncRows($('active-body'), calls, (c) => c.key, (call) => {
    const listen = el('button', { type: 'button', class: 'small', onclick: () => act((x) => scanner.listen(call.id, x)) }, 'Listen');
    listen.setAttribute('aria-label', `Listen to ${scanner.callLabel(call.talkgroups)}`);
    const row = el('tr', {},
      el('td', {}, talkgroupCell(call.talkgroups), el('span', { class: 'badges' })),
      el('td'), el('td'), el('td'), el('td', {}, prioritySelect(call.talkgroup)),
      el('td', { class: 'actions' }, listen, el('span', { class: 'no-audio' }, 'no audio')));
    row.parts = { cells: row.children, listen, noAudio: row.querySelector('.no-audio') };
    return row;
  }, (row, call) => {
    const { cells, listen, noAudio } = row.parts;
    fillBadges(cells[0].querySelector('.badges'), call);
    setText(cells[1], unit(call.source));
    setText(cells[2], formatMHz(call.frequencyHz));
    setText(cells[3], formatDuration(scanner.duration(call, t)));
    const select = cells[4].firstChild;
    if (document.activeElement !== select) select.value = String(scanner.priority(call.talkgroup));
    const playing = call.id === scanner.currentId;
    row.classList.toggle('is-playing', playing);
    row.classList.toggle('is-emergency', call.emergency);
    listen.hidden = call.encrypted;
    listen.disabled = playing;
    setText(listen, playing ? 'Playing' : 'Listen');
    noAudio.hidden = !call.encrypted;
  });
}

function renderRecent() {
  const calls = scanner.recent;
  $('recent-empty').hidden = calls.length > 0;
  syncRows($('recent-body'), calls, (c) => c.key, (call) => {
    const label = scanner.callLabel(call.talkgroups);
    const replayButton = el('button', {
      type: 'button', class: 'small', 'aria-label': `Replay ${label} at ${clockTime(call.startMs)}`,
      onclick: () => replay(store.forCall(call.key), label),
    }, 'Replay');
    const investigateButton = el('button', {
      type: 'button', class: 'small', 'aria-label': `Investigate ${label} at ${clockTime(call.startMs)}`,
      onclick: () => investigate(call),
    }, 'Investigate');
    const row = el('tr', {}, el('td', {}, clockTime(call.startMs)), el('td', {}, talkgroupCell(call.talkgroups)),
      el('td', {}, unit(call.source)), el('td', {}, formatDuration(call.endMs - call.startMs)),
      el('td', { class: 'actions' }, ...(call.encrypted
        ? [el('span', { class: 'no-audio' }, 'encrypted')]
        : [replayButton, investigateButton])));
    row.replayButton = replayButton;
    row.investigateButton = investigateButton;
    return row;
  }, (row, call) => {
    row.replayButton.disabled = !player.running || !store.has(call.key);
    if (!call.encrypted) renderInvestigate(row.investigateButton, call);
  });
}

function renderSidebar(t) {
  syncRows($('scan-lists'), scanner.listNames(), (n) => n, (name) => {
    const box = el('input', { type: 'checkbox' });
    box.addEventListener('change', () => act((x) => scanner.setListEnabled(name, box.checked, x)));
    const row = el('li', {}, el('label', {}, box, el('span', {}, name)));
    row.box = box;
    return row;
  }, (row, name) => {
    row.box.checked = scanner.listEnabled(name);
  });

  const priorities = scanner.priorityList();
  $('priority-empty').hidden = priorities.length > 0;
  syncRows($('priority-list'), priorities, (p) => p.talkgroup, (p) => {
    const remove = el('button', { type: 'button', class: 'small', 'aria-label': `Remove priority from ${scanner.label(p.talkgroup)}`,
      onclick: () => act((x) => scanner.setPriority(p.talkgroup, 0, x)) }, 'Remove');
    const row = el('li', {}, el('span', {}, el('span', { class: 'badge prio' }), ' ', scanner.label(p.talkgroup)), remove);
    return row;
  }, (row, p) => setText(row.querySelector('.badge'), `P${p.level}`));

  const avoided = scanner.avoidedList(t);
  $('avoid-empty').hidden = avoided.length > 0;
  syncRows($('avoid-list'), avoided, (a) => a.talkgroup, (a) => {
    const remove = el('button', { type: 'button', class: 'small', 'aria-label': `Stop avoiding ${scanner.label(a.talkgroup)}`,
      onclick: () => act((x) => scanner.unavoid(a.talkgroup, x)) }, 'Remove');
    return el('li', {}, el('span', {}, scanner.label(a.talkgroup), el('span', { class: 'sub' })), remove);
  }, (row, a) => setText(row.querySelector('.sub'), timeLeft(a.expiresAt, t)));

  const seconds = $('continue-seconds');
  if (document.activeElement !== seconds) seconds.value = String(scanner.settings.continueSeconds);
  const delay = $('delay-seconds');
  if (document.activeElement !== delay) delay.value = String(scanner.settings.delaySeconds);
}

/** Re-sync audio and redraw everything that may have changed. */
function update() {
  syncAudio();
  const t = now();
  renderMediaSession();
  renderHeader();
  renderEmergency();
  renderNowPlaying(t);
  renderActive(t);
  renderRecent();
  renderSidebar(t);
  scheduleWaitEnd(t);
}

/** The lock screen and notification show the playing talkgroup; Play and Pause unmute and mute. */
function renderMediaSession() {
  // Only once audio plays through the element (it is cleared when the browser refuses it).
  if (!player.mediaElement || !player.running || !('mediaSession' in navigator)) return;
  const call = scanner.current();
  const title = call ? scanner.callLabel(call.talkgroups) : 'Scanning';
  if (title !== mediaTitle && typeof MediaMetadata === 'function') {
    mediaTitle = title;
    navigator.mediaSession.metadata = new MediaMetadata({ title, artist: systemName ?? 'trunker scanner' });
  }
  navigator.mediaSession.playbackState = scanner.settings.muted ? 'paused' : 'playing';
}

/** Lock-screen Play and Pause mute rather than stop: a stopped element lets Android freeze the page. */
function bindMediaSession() {
  if (!backgroundPlay || !('mediaSession' in navigator)) return;
  const setMuted = (muted) => act(() => {
    scanner.settings.muted = muted;
    player.setMuted(muted);
  });
  navigator.mediaSession.setActionHandler('play', () => setMuted(false));
  navigator.mediaSession.setActionHandler('pause', () => setMuted(true));
}

let waitTimer = null;

/** Re-select the moment a delay runs out, rather than on the next 1 s tick. */
function scheduleWaitEnd(t) {
  clearTimeout(waitTimer);
  const wait = scanner.wait;
  if (wait && !scanner.current()) {
    waitTimer = setTimeout(() => act((x) => scanner.tick(x)), Math.max(0, wait.until - t));
  }
}

// ---------- avoid menu ----------

function buildAvoidMenu() {
  const menu = $('avoid-menu');
  for (const option of AVOID_OPTIONS) {
    menu.append(el('button', {
      type: 'button', role: 'menuitem', tabIndex: -1,
      onclick: () => {
        closeAvoidMenu(true);
        const call = scanner.current();
        if (call) act((t) => scanner.avoid(call.talkgroup, option.key, t));
      },
    }, option.label));
  }
  menu.addEventListener('keydown', (event) => {
    const items = [...menu.children];
    const index = items.indexOf(document.activeElement);
    if (event.key === 'Escape') closeAvoidMenu(true);
    else if (event.key === 'ArrowDown') items[(index + 1) % items.length].focus();
    else if (event.key === 'ArrowUp') items[(index - 1 + items.length) % items.length].focus();
    else return;
    event.preventDefault();
  });
  $('avoid-btn').addEventListener('click', () => {
    if (menu.hidden) openAvoidMenu();
    else closeAvoidMenu(false);
  });
  document.addEventListener('click', (event) => {
    if (!menu.hidden && !event.target.closest('.menu-wrap')) closeAvoidMenu(false);
  });
}

function openAvoidMenu() {
  $('avoid-menu').hidden = false;
  $('avoid-btn').setAttribute('aria-expanded', 'true');
  $('avoid-menu').firstChild.focus();
}

function closeAvoidMenu(refocus) {
  $('avoid-menu').hidden = true;
  $('avoid-btn').setAttribute('aria-expanded', 'false');
  if (refocus) $('avoid-btn').focus();
}

// ---------- controls ----------

function bindControls() {
  $('audio-start').addEventListener('click', async () => {
    try {
      await player.start();
    } catch (error) {
      setText($('audio-start'), `Audio unavailable: ${error.message}`);
    }
    update();
  });
  $('mode-scan').addEventListener('click', () => act((t) => scanner.setMode('scan', t)));
  $('mode-hold').addEventListener('click', () => act((t) => scanner.setMode('hold', t)));
  $('mode-dept').addEventListener('click', () => act((t) => scanner.setMode('dept', t)));
  $('mute').addEventListener('click', () => act(() => {
    scanner.settings.muted = !scanner.settings.muted;
    player.setMuted(scanner.settings.muted);
  }));
  $('volume').addEventListener('input', () => act(() => {
    scanner.settings.volume = Number($('volume').value) / 100;
    player.setVolume(scanner.settings.volume);
  }));
  $('continue').addEventListener('click', () => act((t) => scanner.continueScan(t)));
  $('now-priority').addEventListener('change', () => {
    const call = scanner.current();
    if (call) act((t) => scanner.setPriority(call.talkgroup, Number($('now-priority').value), t));
  });
  $('replay10').addEventListener('click', () => {
    const talkgroup = scanner.holdCandidate();
    if (talkgroup !== null) replay(store.lastOfTalkgroup(talkgroup, REPLAY_TAIL_BLOCKS), `last 10 s of ${scanner.label(talkgroup)}`);
  });
  $('replay-stop').addEventListener('click', () => player.stopClip());
  $('investigate-now').addEventListener('click', () => investigate(nowInvestigateCall()));
  $('emergency-ack').addEventListener('click', () => act(() => scanner.acknowledge()));
  $('continue-seconds').addEventListener('change', () => act(() => scanner.setContinueSeconds($('continue-seconds').value)));
  $('delay-seconds').addEventListener('change', () => act((x) => scanner.setDelaySeconds($('delay-seconds').value, x)));
  buildAvoidMenu();
  bindMediaSession();
  // A phone that wakes up reconnects at once, not after the backoff it built up while asleep.
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState !== 'visible' || socket !== null) return;
    retryMs = RETRY_MIN_MS;
    connect();
  });
}

bindControls();
loadSettings();
update();
connect();
setInterval(() => {
  if (scanner.tick(now())) saveSettings();
  update();
}, TICK_MS);
