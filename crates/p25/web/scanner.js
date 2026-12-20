// Scanner logic for the trunker web page: which call plays, scan lists,
// priority, hold, Continue and avoid. Pure state with no DOM, audio or
// timers, so it runs under `node --test`. Every method that depends on
// time takes `now` (milliseconds since the Unix epoch, local clock).

/** Scan list for talkgroups that are not in the table or have no category. */
export const OTHER_LIST = 'Other';
/** Default length of the Continue skip window, in seconds. */
export const DEFAULT_CONTINUE_SECONDS = 5;
/** Bounds of the Continue skip window setting, in seconds. */
export const MIN_CONTINUE_SECONDS = 1;
export const MAX_CONTINUE_SECONDS = 60;
/** Delay: how long the scanner waits on a talkgroup after its call ends, for a reply. 0 = off. */
export const DEFAULT_DELAY_SECONDS = 2;
export const MAX_DELAY_SECONDS = 30;
/** Number of ended calls kept in Recent calls. */
export const RECENT_LIMIT = 50;
/** Local hour at which an "Until tomorrow" avoid ends. */
export const MORNING_HOUR = 6;
/** Audio block format of web protocol v1: 20 ms of 8 kHz mono. */
export const SAMPLE_RATE = 8000;
export const BLOCK_SAMPLES = 160;
export const BLOCK_MS = 20;
/** Replay memory cap: about 10 minutes of audio across all calls. */
export const REPLAY_CAP_BLOCKS = (10 * 60 * 1000) / BLOCK_MS;
/** Audio frame header: call id (u64 LE), then sequence (u32 LE). */
export const AUDIO_HEADER_BYTES = 12;

const MINUTE_MS = 60 * 1000;

/** Avoid menu choices. `ms` is the duration; null means computed or forever. */
export const AVOID_OPTIONS = [
  { key: '15m', label: '15 minutes', ms: 15 * MINUTE_MS },
  { key: '1h', label: '1 hour', ms: 60 * MINUTE_MS },
  { key: '4h', label: '4 hours', ms: 240 * MINUTE_MS },
  { key: 'tomorrow', label: 'Until tomorrow', ms: null },
  { key: 'always', label: 'Always', ms: null },
];

/** The next local MORNING_HOUR:00 strictly after `now`, in epoch ms. */
export function nextMorning(now) {
  const date = new Date(now);
  date.setHours(MORNING_HOUR, 0, 0, 0);
  if (date.getTime() <= now) {
    date.setDate(date.getDate() + 1);
    date.setHours(MORNING_HOUR, 0, 0, 0);
  }
  return date.getTime();
}

/** Expiry time in epoch ms for an avoid choice, or null for Always. */
export function avoidExpiry(key, now) {
  if (key === 'always') return null;
  if (key === 'tomorrow') return nextMorning(now);
  const option = AVOID_OPTIONS.find((o) => o.key === key);
  if (!option) throw new Error(`unknown avoid choice: ${key}`);
  return now + option.ms;
}

/** Settings stored per system in localStorage. */
export function defaultSettings() {
  return {
    disabledLists: [],
    priorities: {},
    avoids: {},
    continueSeconds: DEFAULT_CONTINUE_SECONDS,
    delaySeconds: DEFAULT_DELAY_SECONDS,
    volume: 0.8,
    muted: false,
  };
}

function clampSeconds(seconds, min, max, fallback) {
  const value = Math.round(Number(seconds));
  if (!Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, value));
}

function clampContinue(seconds) {
  return clampSeconds(seconds, MIN_CONTINUE_SECONDS, MAX_CONTINUE_SECONDS, DEFAULT_CONTINUE_SECONDS);
}

function clampDelay(seconds) {
  return clampSeconds(seconds, 0, MAX_DELAY_SECONDS, DEFAULT_DELAY_SECONDS);
}

/** Settings from stored JSON text; anything malformed falls back to defaults. */
export function parseSettings(text) {
  const settings = defaultSettings();
  let raw;
  try {
    raw = JSON.parse(text);
  } catch {
    return settings;
  }
  if (!raw || typeof raw !== 'object') return settings;
  if (Array.isArray(raw.disabledLists)) {
    settings.disabledLists = raw.disabledLists.filter((n) => typeof n === 'string');
  }
  for (const [tg, level] of Object.entries(raw.priorities ?? {})) {
    if (level === 1 || level === 2) settings.priorities[tg] = level;
  }
  for (const [tg, expiry] of Object.entries(raw.avoids ?? {})) {
    if (expiry === null || Number.isFinite(expiry)) settings.avoids[tg] = expiry;
  }
  if (raw.continueSeconds !== undefined) settings.continueSeconds = clampContinue(raw.continueSeconds);
  if (raw.delaySeconds !== undefined) settings.delaySeconds = clampDelay(raw.delaySeconds);
  if (Number.isFinite(raw.volume)) settings.volume = Math.min(1, Math.max(0, raw.volume));
  if (typeof raw.muted === 'boolean') settings.muted = raw.muted;
  return settings;
}

/** Frequency in hertz as MHz with 4 decimals. */
export function formatMHz(hz) {
  return Number.isFinite(hz) ? (hz / 1e6).toFixed(4) : '—';
}

/** Duration in ms as m:ss, or h:mm:ss from an hour on. */
export function formatDuration(ms) {
  const total = Math.max(0, Math.floor(ms / 1000));
  const s = String(total % 60).padStart(2, '0');
  const m = Math.floor(total / 60) % 60;
  const h = Math.floor(total / 3600);
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${s}` : `${m}:${s}`;
}

const isId = (v) => Number.isSafeInteger(v) && v >= 0;

/**
 * A call's talkgroups (#174): the talkgroup it is granted on, then the
 * members of the supergroup patch it belongs to, without repeats. A call
 * that is not patched has just its own talkgroup.
 */
export function callTalkgroups(talkgroup, patched) {
  const list = [talkgroup];
  for (const member of Array.isArray(patched) ? patched : []) {
    if (isId(member) && !list.includes(member)) list.push(member);
  }
  return list;
}

/**
 * Parse a v1 binary audio frame: { callId, sequence, samples (Int16Array) },
 * or null if it is malformed (short, an odd sample byte count, no samples,
 * or a call id beyond what a JS number holds exactly).
 */
export function parseAudioFrame(data) {
  if (!(data instanceof ArrayBuffer)) return null;
  const sampleBytes = data.byteLength - AUDIO_HEADER_BYTES;
  if (sampleBytes <= 0 || sampleBytes % 2 !== 0) return null;
  const view = new DataView(data);
  const id = view.getBigUint64(0, true);
  if (id > BigInt(Number.MAX_SAFE_INTEGER)) return null;
  const samples = new Int16Array(sampleBytes / 2);
  for (let i = 0; i < samples.length; i += 1) {
    samples[i] = view.getInt16(AUDIO_HEADER_BYTES + 2 * i, true);
  }
  return { callId: Number(id), sequence: view.getUint32(8, true), samples };
}

/**
 * The server's investigate buffer as its `hello` advertises it (#236):
 * { enabled, windowSeconds }. Anything but `investigate.enabled === true`
 * with a positive whole `window_s` is off, so an older server, or one run
 * with `--investigate-buffer 0`, disables the feature.
 */
export function parseInvestigate(hello) {
  const info = hello && typeof hello === 'object' ? hello.investigate : null;
  const window = info && Number.isInteger(info.window_s) ? info.window_s : 0;
  const enabled = Boolean(info) && info.enabled === true && window > 0;
  return { enabled, windowSeconds: enabled ? window : 0 };
}

/**
 * The text frame asking the server to save the conversation of call
 * `callId`, or null when its buffer is off or the id is not a call id.
 * The server answers this client alone with an `investigate_reply`.
 */
export function investigateRequest(investigate, callId) {
  if (!investigate?.enabled || !isId(callId)) return null;
  return JSON.stringify({ type: 'investigate', call_id: callId });
}

/**
 * A call's identity on the page: its server call id and start time. Call ids
 * restart at 1 when the decoder restarts, so the id alone would mix up calls
 * kept across a reconnect (Recent, Replay, alerts); a snapshot replays the
 * same start time for a call still in progress, so its key survives a
 * reconnect to the same server.
 */
function callKey(id, startMs) {
  return `${id}@${startMs}`;
}

/** One scanner: active calls, the playing call, and the user's choices. */
export class Scanner {
  constructor(settings = defaultSettings()) {
    this.settings = settings;
    this.talkgroups = new Map();
    this.calls = new Map();
    this.recent = [];
    this.currentId = null;
    this.manual = false;
    /** 'scan', 'hold' (one talkgroup) or 'dept' (every talkgroup in one department). */
    this.mode = 'scan';
    this.holdTalkgroup = null;
    /** Department (talkgroup category) held in 'dept' mode, else null. */
    this.holdDept = null;
    /** Every talkgroup of the call that last played (see callTalkgroups). */
    this.lastTalkgroups = [];
    /** Delay after a played call ends: { talkgroups, emergency, until } or null. */
    this.wait = null;
    this.skips = new Map();
    this.dismissed = new Set();
    this.alerts = new Map();
    this.acknowledged = new Set();
    this.serverOffset = null;
    /** The server's investigate buffer (see parseInvestigate); off until a hello says otherwise. */
    this.investigate = parseInvestigate(null);
    /**
     * Saves asked for on this connection, by call id: { state, reason }, where
     * state is 'asking' (no reply yet), 'saved' or 'refused'.
     */
    this.investigations = new Map();
  }

  /**
   * Take the investigate buffer from a `hello` frame; null (disconnected)
   * turns it off. Either way the saves asked for so far are forgotten: call
   * ids restart with the decoder, and a reply never comes on a new socket.
   */
  setInvestigate(hello) {
    this.investigate = parseInvestigate(hello);
    this.investigations.clear();
  }

  /** Whether the server can save a conversation now. */
  investigateAvailable() {
    return this.investigate.enabled;
  }

  /** The save asked for call `callId` on this connection, or null. */
  investigation(callId) {
    return this.investigations.get(callId) ?? null;
  }

  /**
   * Whether the Investigate button of `call` can be pressed: the buffer is
   * on, the call is not encrypted (never saved), and no save of it was asked
   * for yet or the last one was refused.
   */
  canInvestigate(call) {
    if (!call || !this.investigateAvailable() || call.encrypted) return false;
    const asked = this.investigation(call.id);
    return asked === null || asked.state === 'refused';
  }

  /**
   * Ask to save the conversation of `call`: the text frame to send, or null
   * when it cannot be asked (see canInvestigate).
   */
  askInvestigate(call) {
    if (!this.canInvestigate(call)) return null;
    const request = investigateRequest(this.investigate, call.id);
    if (request) this.investigations.set(call.id, { state: 'asking', reason: null });
    return request;
  }

  /** Apply an `investigate_reply`; false if it answers nothing asked for. */
  handleInvestigateReply(message) {
    if (!this.investigations.has(message.call_id)) return false;
    const accepted = message.accepted === true;
    const reason = !accepted && typeof message.reason === 'string' ? message.reason : null;
    this.investigations.set(message.call_id, { state: accepted ? 'saved' : 'refused', reason });
    return true;
  }

  /** Replace the talkgroup table from a `talkgroups` frame. */
  setTalkgroups(list) {
    this.talkgroups.clear();
    for (const entry of Array.isArray(list) ? list : []) {
      if (entry && isId(entry.talkgroup)) this.talkgroups.set(entry.talkgroup, entry);
    }
  }

  /** Forget active calls (on reconnect; the snapshot rebuilds them). */
  resetCalls() {
    this.calls.clear();
    this.dismissed.clear();
    this.currentId = null;
    this.manual = false;
    this.wait = null;
  }

  /** Display name: alpha tag from the table, else "TG n". */
  label(talkgroup) {
    const tag = this.talkgroups.get(talkgroup)?.alpha_tag;
    return typeof tag === 'string' && tag.trim() ? tag : `TG ${talkgroup}`;
  }

  /** Display name of a call's talkgroups: "Supergroup + Member" when patched. */
  callLabel(talkgroups) {
    return talkgroups.map((talkgroup) => this.label(talkgroup)).join(' + ');
  }

  /** A call's talkgroups with their numbers: "Name (TG n) + Name (TG m)". */
  callDetail(talkgroups) {
    return talkgroups.map((talkgroup) => `${this.label(talkgroup)} (TG ${talkgroup})`).join(' + ');
  }

  /** Scan list a talkgroup belongs to. */
  listOf(talkgroup) {
    const category = this.talkgroups.get(talkgroup)?.category;
    return typeof category === 'string' && category.trim() ? category : OTHER_LIST;
  }

  /** Scan list names, table categories sorted, then Other. */
  listNames() {
    const names = new Set();
    for (const tg of this.talkgroups.keys()) names.add(this.listOf(tg));
    names.delete(OTHER_LIST);
    return [...[...names].sort((a, b) => a.localeCompare(b)), OTHER_LIST];
  }

  listEnabled(name) {
    return !this.settings.disabledLists.includes(name);
  }

  /** User priority of a talkgroup: 1, 2 or 0 (none). */
  priority(talkgroup) {
    return this.settings.priorities[talkgroup] ?? 0;
  }

  /** Best user priority among a call's talkgroups: 1, 2 or 0 (none). */
  callPriority(talkgroups) {
    const levels = talkgroups.map((talkgroup) => this.priority(talkgroup)).filter((level) => level > 0);
    return levels.length > 0 ? Math.min(...levels) : 0;
  }

  /** Whether any of a call's talkgroups (see callTalkgroups) is avoided. */
  isAnyAvoided(talkgroups, now) {
    return talkgroups.some((talkgroup) => this.isAvoided(talkgroup, now));
  }

  isAvoided(talkgroup, now) {
    if (!(talkgroup in this.settings.avoids)) return false;
    const expiry = this.settings.avoids[talkgroup];
    return expiry === null || expiry > now;
  }

  isSkipped(talkgroup, now) {
    return (this.skips.get(talkgroup) ?? 0) > now;
  }

  /** The delay being waited out while nothing plays, or null. No side effects. */
  waiting(now) {
    const wait = this.wait;
    if (this.current() || !wait || wait.until <= now || !this.isCallScannable(wait.talkgroups, now)) return null;
    return wait;
  }

  /** The playing call, or null. */
  current() {
    return this.currentId === null ? null : (this.calls.get(this.currentId) ?? null);
  }

  /**
   * Apply one server event; unknown types and fields are ignored. Patch
   * events (#174) carry no call id and are ignored too: a call's patched
   * talkgroups come with its call_start. So are clear-the-air events
   * (#176): the beeps themselves are ordinary calls.
   */
  handleEvent(event, now) {
    if (!event || typeof event !== 'object' || !isId(event.call_id)) return false;
    switch (event.type) {
      case 'call_start':
        return this.startCall(event, now);
      case 'call_update':
        return this.updateCall(event, now);
      case 'call_end':
        return this.endCall(event, now);
      default:
        return false;
    }
  }

  startCall(event, now) {
    if (!isId(event.talkgroup)) return false;
    const startMs = Number.isFinite(event.timestamp_ms) ? event.timestamp_ms : this.serverNow(now);
    const call = {
      id: event.call_id,
      key: callKey(event.call_id, startMs),
      talkgroup: event.talkgroup,
      talkgroups: callTalkgroups(event.talkgroup, event.patched_talkgroups),
      source: isId(event.source) ? event.source : null,
      frequencyHz: Number.isFinite(event.frequency_hz) ? event.frequency_hz : null,
      startMs,
      emergency: event.emergency === true,
      encrypted: event.encrypted === true,
    };
    this.observeServerTime(event.timestamp_ms, now);
    this.calls.set(call.id, call);
    if (call.emergency) this.raiseAlert(call, now);
    this.reselect(now);
    return true;
  }

  updateCall(event, now) {
    const call = this.calls.get(event.call_id);
    if (!call) return false;
    if (isId(event.source)) call.source = event.source;
    if (typeof event.encrypted === 'boolean') call.encrypted = event.encrypted;
    if (typeof event.emergency === 'boolean') {
      if (event.emergency && !call.emergency) this.raiseAlert(call, now);
      call.emergency = event.emergency;
    }
    this.reselect(now);
    return true;
  }

  endCall(event, now) {
    const call = this.calls.get(event.call_id);
    if (!call) return false;
    this.calls.delete(call.id);
    this.dismissed.delete(call.id);
    this.acknowledged.delete(call.key);
    if (this.currentId === call.id) {
      this.stop();
      this.startWait(call, now);
    }
    this.observeServerTime(event.timestamp_ms, now);
    const endMs = Number.isFinite(event.timestamp_ms) ? event.timestamp_ms : this.serverNow(now);
    this.recent.unshift({ ...call, endMs, frameCount: event.frame_count ?? null });
    this.recent.length = Math.min(this.recent.length, RECENT_LIMIT);
    this.reselect(now);
    return true;
  }

  raiseAlert(call, now) {
    if (this.isAnyAvoided(call.talkgroups, now) || this.acknowledged.has(call.key)) return;
    this.alerts.set(call.key, { callId: call.id, talkgroups: call.talkgroups, source: call.source });
  }

  /** Dismiss the emergency banner; a reconnect's snapshot does not raise it again. */
  acknowledge() {
    for (const key of this.alerts.keys()) this.acknowledged.add(key);
    this.alerts.clear();
  }

  /** The active call an audio frame belongs to, or null to drop it (unknown or encrypted). */
  audioCall(callId) {
    const call = this.calls.get(callId);
    return call && !call.encrypted ? call : null;
  }

  /** Whether a call may be picked by the scanner (not by a manual Listen). */
  isPlayable(call, now) {
    if (call.encrypted || this.dismissed.has(call.id)) return false;
    if (!this.isCallScannable(call.talkgroups, now)) return false;
    if (call.emergency) return true; // emergencies bust either hold
    if (this.mode === 'hold') return call.talkgroups.includes(this.holdTalkgroup);
    if (this.mode === 'dept') return call.talkgroups.some((talkgroup) => this.listOf(talkgroup) === this.holdDept);
    return true;
  }

  /**
   * Whether the user's choices let the scanner stop on a call with these
   * talkgroups (see callTalkgroups). Avoid is a hard no: a patched call
   * is never played when any of its talkgroups is avoided. Continue and
   * the lists are the other way round: a patched call is passed over only
   * when every one of its talkgroups is skipped or in an unticked list.
   */
  isCallScannable(talkgroups, now) {
    if (this.isAnyAvoided(talkgroups, now)) return false;
    return talkgroups.some((talkgroup) => !this.isSkipped(talkgroup, now) && this.listEnabled(this.listOf(talkgroup)));
  }


  /** Delay: after a played call ends, wait on its talkgroup for a reply. */
  startWait(call, now) {
    const ms = this.settings.delaySeconds * 1000;
    this.wait = ms > 0
      ? { talkgroups: call.talkgroups, emergency: call.emergency, until: now + ms }
      : null;
  }

  /** The delay in progress, or null once it has run out or no longer applies. */
  activeWait(now) {
    const wait = this.wait;
    if (wait && (wait.until <= now || !this.isCallScannable(wait.talkgroups, now))) this.wait = null;
    return this.wait;
  }

  /** Selection rank: emergency, then P1, then P2, then everything else. */
  rank(call) {
    if (call.emergency) return 0;
    const level = this.callPriority(call.talkgroups);
    return level === 0 ? 3 : level;
  }

  compare(a, b) {
    return this.rank(a) - this.rank(b) || a.startMs - b.startMs || a.id - b.id;
  }

  /** Active calls in selection order. */
  activeCalls() {
    return [...this.calls.values()].sort((a, b) => this.compare(a, b));
  }

  /** Whether `best` takes over from the playing call `playing`. */
  preempts(best, playing) {
    if (best.id === playing.id) return false;
    if (best.emergency) return !playing.emergency;
    if (this.manual || playing.emergency) return false;
    return this.callPriority(best.talkgroups) === 1 && this.callPriority(playing.talkgroups) === 0;
  }

  /** Re-decide the playing call after any change. */
  reselect(now) {
    const playing = this.current();
    if (!playing || playing.encrypted || (!this.manual && !this.isPlayable(playing, now))) {
      this.stop();
    }
    const playable = this.activeCalls().filter((call) => this.isPlayable(call, now));
    const still = this.current();
    const wait = still ? null : this.activeWait(now);
    if (wait) {
      // During the delay a reply on the same talkgroup (any of a patched
      // call's) plays; otherwise only a call that would preempt that
      // talkgroup's call (emergency, P1) cuts in.
      const reply = playable.find((call) => call.talkgroups.some((talkgroup) => wait.talkgroups.includes(talkgroup)));
      const urgent = playable.find((call) => call.emergency || this.preempts(call, { id: null, ...wait }));
      if (reply || urgent) this.play(reply ?? urgent, false);
      return;
    }
    const best = playable[0];
    if (best && (!still || this.preempts(best, still))) this.play(best, false);
  }

  play(call, manual) {
    this.wait = null;
    this.currentId = call.id;
    this.manual = manual;
    this.lastTalkgroups = call.talkgroups;
  }

  stop() {
    this.currentId = null;
    this.manual = false;
  }

  /** Listen button: play this call now. Never plays an encrypted call. */
  listen(callId, now) {
    const call = this.calls.get(callId);
    if (!call || call.encrypted) return false;
    this.dismissed.delete(callId);
    this.play(call, true);
    if (this.mode === 'hold') this.holdTalkgroup = call.talkgroup;
    const dept = this.deptOfCall(call.talkgroups);
    if (this.mode === 'dept' && dept !== null) this.holdDept = dept;
    this.reselect(now);
    return true;
  }

  /**
   * Continue: stop this call, skip its talkgroups for a while, scan on.
   * A talkgroup hold ends; a department hold stays, so Continue moves on to
   * the department's other talkgroups.
   */
  continueScan(now) {
    const playing = this.current();
    const waiting = this.activeWait(now);
    if (this.mode === 'hold') this.setScan();
    this.wait = null;
    const until = now + this.settings.continueSeconds * 1000;
    for (const talkgroup of playing?.talkgroups ?? waiting?.talkgroups ?? []) this.skips.set(talkgroup, until);
    if (playing) {
      this.dismissed.add(playing.id);
      this.stop();
    }
    this.reselect(now);
  }

  /**
   * Switch between 'scan', 'hold' and 'dept'. Hold needs a talkgroup to hold
   * on; dept needs one whose department is known.
   */
  setMode(mode, now) {
    const talkgroup = this.holdCandidate();
    if (mode === 'hold') {
      if (talkgroup === null) return false;
      this.setScan();
      this.holdTalkgroup = talkgroup;
      this.mode = 'hold';
    } else if (mode === 'dept') {
      const dept = this.deptCandidate();
      if (dept === null) return false;
      this.setScan();
      this.holdDept = dept;
      this.mode = 'dept';
    } else {
      this.setScan();
    }
    this.reselect(now);
    return true;
  }

  setScan() {
    this.mode = 'scan';
    this.holdTalkgroup = null;
    this.holdDept = null;
  }

  /** Talkgroup Hold would lock to now, or null. */
  holdCandidate() {
    return this.current()?.talkgroup ?? this.lastTalkgroups[0] ?? null;
  }

  /** A talkgroup's department (its table category), or null when it has none. */
  deptOf(talkgroup) {
    const list = this.listOf(talkgroup);
    return list === OTHER_LIST ? null : list;
  }

  /** The first department among a call's talkgroups, or null when none has one. */
  deptOfCall(talkgroups) {
    for (const talkgroup of talkgroups) {
      const dept = this.deptOf(talkgroup);
      if (dept !== null) return dept;
    }
    return null;
  }

  /** Department Hold dept. would lock to now, or null. */
  deptCandidate() {
    return this.deptOfCall(this.current()?.talkgroups ?? this.lastTalkgroups);
  }

  avoid(talkgroup, key, now) {
    this.settings.avoids[talkgroup] = avoidExpiry(key, now);
    if (this.current()?.talkgroup === talkgroup) this.stop();
    this.reselect(now);
  }

  unavoid(talkgroup, now) {
    delete this.settings.avoids[talkgroup];
    this.reselect(now);
  }

  /** Avoided talkgroups with expiry (null = always), soonest first. */
  avoidedList(now) {
    return Object.entries(this.settings.avoids)
      .map(([tg, expiresAt]) => ({ talkgroup: Number(tg), expiresAt }))
      .filter((a) => a.expiresAt === null || a.expiresAt > now)
      .sort((a, b) => (a.expiresAt ?? Infinity) - (b.expiresAt ?? Infinity) || a.talkgroup - b.talkgroup);
  }

  /** Set a talkgroup's priority: 1, 2 or 0 for none. */
  setPriority(talkgroup, level, now) {
    if (level === 1 || level === 2) this.settings.priorities[talkgroup] = level;
    else delete this.settings.priorities[talkgroup];
    this.reselect(now);
  }

  /** Talkgroups with a priority, P1 first. */
  priorityList() {
    return Object.entries(this.settings.priorities)
      .map(([tg, level]) => ({ talkgroup: Number(tg), level }))
      .sort((a, b) => a.level - b.level || a.talkgroup - b.talkgroup);
  }

  setListEnabled(name, enabled, now) {
    const others = this.settings.disabledLists.filter((n) => n !== name);
    this.settings.disabledLists = enabled ? others : [...others, name];
    this.reselect(now);
  }

  setContinueSeconds(seconds) {
    this.settings.continueSeconds = clampContinue(seconds);
  }

  setDelaySeconds(seconds, now) {
    if (String(seconds).trim() === '') return; // an emptied field is not 0
    this.settings.delaySeconds = clampDelay(seconds);
    if (this.settings.delaySeconds === 0) this.wait = null;
    this.reselect(now);
  }

  /** Drop expired avoids and skip windows; true if settings changed. */
  tick(now) {
    let changed = false;
    for (const [tg, expiry] of Object.entries(this.settings.avoids)) {
      if (expiry !== null && expiry <= now) {
        delete this.settings.avoids[tg];
        changed = true;
      }
    }
    for (const [tg, until] of this.skips) if (until <= now) this.skips.delete(tg);
    this.reselect(now);
    return changed;
  }

  /** Track the server clock from event timestamps (they are never ahead of it). */
  observeServerTime(timestampMs, now) {
    if (!Number.isFinite(timestampMs)) return;
    const offset = timestampMs - now;
    if (this.serverOffset === null || offset > this.serverOffset) this.serverOffset = offset;
  }

  serverNow(now) {
    return now + (this.serverOffset ?? 0);
  }

  /** Live duration of an active call, or the length of an ended one, in ms. */
  duration(call, now) {
    const end = call.endMs ?? this.serverNow(now);
    return Math.max(0, end - call.startMs);
  }
}

/** Recent audio kept for Replay by call key, capped in blocks; the oldest go first. */
export class AudioStore {
  constructor(capBlocks = REPLAY_CAP_BLOCKS) {
    this.capBlocks = capBlocks;
    this.total = 0;
    this.entries = new Map();
  }

  add(key, talkgroup, block) {
    let entry = this.entries.get(key);
    if (!entry) {
      entry = { talkgroup, blocks: [] };
      this.entries.set(key, entry);
    }
    entry.blocks.push(block);
    this.total += 1;
    while (this.total > this.capBlocks) this.dropOldest();
  }

  dropOldest() {
    const [key, entry] = this.entries.entries().next().value;
    entry.blocks.shift();
    this.total -= 1;
    if (entry.blocks.length === 0) this.entries.delete(key);
  }

  /** Whether any audio of a call (by key) is stored. */
  has(key) {
    return this.entries.has(key);
  }

  /** Stored blocks of one call (by key). */
  forCall(key) {
    return [...(this.entries.get(key)?.blocks ?? [])];
  }

  /** The last `count` blocks heard on a talkgroup, oldest first. */
  lastOfTalkgroup(talkgroup, count) {
    const picked = [];
    for (const entry of [...this.entries.values()].reverse()) {
      if (entry.talkgroup !== talkgroup) continue;
      for (let i = entry.blocks.length - 1; i >= 0 && picked.length < count; i -= 1) {
        picked.push(entry.blocks[i]);
      }
      if (picked.length >= count) break;
    }
    return picked.reverse();
  }

  clear() {
    this.entries.clear();
    this.total = 0;
  }
}
