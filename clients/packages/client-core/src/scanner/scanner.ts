// Scanner logic: which call plays, scan lists, priority, hold, Continue,
// delay and avoid. Ported from the vanilla page's crates/p25/web/scanner.js
// (#252) with its behaviour unchanged; the inputs are trunker-wire's
// events. Pure state with no DOM, audio or timers: every method that
// depends on time takes `now` (milliseconds since the Unix epoch, local
// clock).

import type { Event, InvestigateReply, SystemInfo, TalkgroupInfo, Talkgroups } from "@trunker/protocol";

import {
  OTHER_DEPARTMENT,
  addCategories,
  departmentName,
  departmentOf,
  emptyLibrary,
  firstLibrary,
  listPlays,
  updateList,
} from "../library/library.ts";
import type { Library, ScanList } from "../library/library.ts";
import { same } from "../profile/settings.ts";
import type { SystemSettings } from "../profile/settings.ts";
import { avoidExpiry } from "./avoid.ts";
import { investigateRequest, parseInvestigate } from "./investigate.ts";
import type { InvestigateState } from "./investigate.ts";
import { clampContinue, clampDelay, defaultSettings } from "./settings.ts";
import type { ScannerSettings } from "./settings.ts";

/** Number of ended calls kept in Recent calls. */
export const RECENT_LIMIT = 50;

/** Milliseconds in one second. */
const MS_PER_SECOND = 1_000;

/** Selection rank of a call with no user priority (below emergency 0, P1 and P2). */
const RANK_NO_PRIORITY = 3;

/** 'scan', 'hold' (one talkgroup) or 'dept' (every talkgroup in one department). */
export type ScanMode = "scan" | "hold" | "dept";

/** An active call as the scanner keeps it. */
export type ScannerCall = {
  /** The server's call id. */
  id: number;
  /** Identity across reconnects; see callKey. */
  key: string;
  /** The talkgroup it is granted on. */
  talkgroup: number;
  /** Its talkgroups (see callTalkgroups). */
  talkgroups: number[];
  /** Transmitting unit, when known. */
  source: number | null;
  frequencyHz: number | null;
  /** Start time on the server's clock, in epoch ms. */
  startMs: number;
  emergency: boolean;
  encrypted: boolean;
};

/** An ended call in Recent calls. */
export type RecentCall = ScannerCall & {
  /** End time on the server's clock, in epoch ms. */
  endMs: number;
  frameCount: number | null;
};

/** The delay after a played call ends; `until` in epoch ms. */
export type Wait = { talkgroups: number[]; emergency: boolean; until: number };

/** An emergency banner entry. */
export type Alert = { callId: number; talkgroups: number[]; source: number | null };

/** A save asked for on this connection: no reply yet, saved or refused (with the server's reason). */
export type Investigation = { state: "asking" | "saved" | "refused"; reason: string | null };

/** An avoided talkgroup and its expiry in epoch ms (null = always). */
export type AvoidedTalkgroup = { talkgroup: number; expiresAt: number | null };

/** A talkgroup with a user priority. */
export type PriorityEntry = { talkgroup: number; level: number };

type CallStart = Extract<Event, { type: "call_start" }>;
type CallUpdate = Extract<Event, { type: "call_update" }>;
type CallEnd = Extract<Event, { type: "call_end" }>;

/** Whether `value` is a call, talkgroup or unit id: a whole number from 0 that a JS number holds exactly. */
export const isId = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

const isFiniteNumber = (value: unknown): value is number => typeof value === "number" && Number.isFinite(value);

/**
 * A call's talkgroups (#174): the talkgroup it is granted on, then the
 * members of the supergroup patch it belongs to, without repeats. A call
 * that is not patched has just its own talkgroup.
 */
export function callTalkgroups(talkgroup: number, patched: unknown): number[] {
  const list = [talkgroup];
  for (const member of Array.isArray(patched) ? (patched as unknown[]) : []) {
    if (isId(member) && !list.includes(member)) list.push(member);
  }
  return list;
}

/**
 * A call's identity in the client: its server call id and start time. Call
 * ids restart at 1 when the decoder restarts, so the id alone would mix up
 * calls kept across a reconnect (Recent, Replay, alerts); a reconnect
 * replays the same start time for a call still in progress, so its key
 * survives a reconnect to the same server.
 */
export function callKey(id: number, startMs: number): string {
  return `${id}@${startMs}`;
}

/** One scanner: active calls, the playing call, and the user's choices. */
export class Scanner {
  settings: ScannerSettings;
  /** The user's departments and scan lists; plays everything until one is loaded or made. */
  library: Library = emptyLibrary();
  /** Whether `library` is the user's, loaded or made from the table, and so worth storing. */
  libraryReady = false;
  talkgroups = new Map<number, TalkgroupInfo>();
  calls = new Map<number, ScannerCall>();
  recent: RecentCall[] = [];
  currentId: number | null = null;
  manual = false;
  mode: ScanMode = "scan";
  holdTalkgroup: number | null = null;
  /** Department (its id) held in 'dept' mode, else null. */
  holdDept: string | null = null;
  /**
   * Every talkgroup of the call that last played (see callTalkgroups); while
   * holding, of the last one inside the hold.
   */
  lastTalkgroups: number[] = [];
  /** Delay after a played call ends, or null. */
  wait: Wait | null = null;
  /** Continue skip windows: talkgroup to epoch ms. */
  skips = new Map<number, number>();
  dismissed = new Set<number>();
  /** Emergency banner entries by call key. */
  alerts = new Map<string, Alert>();
  acknowledged = new Set<string>();
  /** Server clock minus local clock, in ms, once an event shows it. */
  serverOffset: number | null = null;
  /** The server's investigate buffer; off until a hello says otherwise. */
  investigate: InvestigateState = parseInvestigate(null);
  /** Saves asked for on this connection, by call id. */
  investigations = new Map<number, Investigation>();

  constructor(settings: ScannerSettings = defaultSettings()) {
    this.settings = settings;
  }

  /**
   * Take the investigate buffer of the scanner's system from a `hello`;
   * null (disconnected) turns it off. Either way the saves asked for so far
   * are forgotten: call ids restart with the decoder, and a reply never
   * comes on a new socket.
   */
  setInvestigate(system: SystemInfo | null): void {
    this.investigate = parseInvestigate(system);
    this.investigations.clear();
  }

  /** Whether the server can save a conversation now. */
  investigateAvailable(): boolean {
    return this.investigate.enabled;
  }

  /** The save asked for call `callId` on this connection, or null. */
  investigation(callId: number): Investigation | null {
    return this.investigations.get(callId) ?? null;
  }

  /**
   * Whether the Investigate button of `call` can be pressed: the buffer is
   * on, the call is not encrypted (never saved), and no save of it was asked
   * for yet or the last one was refused.
   */
  canInvestigate(call: ScannerCall | null): boolean {
    if (!call || !this.investigateAvailable() || call.encrypted) return false;
    const asked = this.investigation(call.id);
    return asked === null || asked.state === "refused";
  }

  /**
   * Ask to save the conversation of `call`: the command to send, or null
   * when it cannot be asked (see canInvestigate).
   */
  askInvestigate(call: ScannerCall | null): ReturnType<typeof investigateRequest> {
    if (!call || !this.canInvestigate(call)) return null;
    const request = investigateRequest(this.investigate, call.id);
    if (request) this.investigations.set(call.id, { state: "asking", reason: null });
    return request;
  }

  /** Apply an `investigate_reply`; false if it answers nothing asked for. */
  handleInvestigateReply(reply: InvestigateReply): boolean {
    if (!this.investigations.has(reply.call_id)) return false;
    const accepted = reply.accepted === true;
    const reason = !accepted && typeof reply.reason === "string" ? reply.reason : null;
    this.investigations.set(reply.call_id, { state: accepted ? "saved" : "refused", reason });
    return true;
  }

  /**
   * Follow another system: use its stored library, or null when it has none
   * yet and the whole table makes its first. The last system's hold and
   * table go.
   */
  setSystemLibrary(library: Library | null): void {
    this.setScan();
    this.talkgroups = new Map();
    this.library = library ?? emptyLibrary();
    this.libraryReady = library !== null;
  }

  /** Apply a change to the library (see library.ts), which makes it the user's even with no table. */
  changeLibrary(change: (library: Library) => Library, now: number): void {
    const changed = change(this.library);
    // Never hand out an id twice, not even after an import or an undo.
    const nextId = Math.max(changed.nextId, this.library.nextId);
    this.library = nextId === changed.nextId ? changed : { ...changed, nextId };
    this.libraryReady = true;
    if (this.holdDept !== null && !this.library.departments.some((department) => department.id === this.holdDept)) this.setScan();
    this.reselect(now);
  }

  /** Take the user's settings as another device or tab left them (#260); `renumbered` are ids that changed on the way. */
  takeSettings({ library, ...settings }: SystemSettings, renumbered: ReadonlyMap<string, string>, now: number): void {
    Object.assign(this.settings, structuredClone(settings));
    if (this.holdDept !== null) this.holdDept = renumbered.get(this.holdDept) ?? this.holdDept;
    // The table may have categories that library has never seen.
    if (!same(library, this.library)) this.changeLibrary(() => addCategories(library, this.talkgroups.values()), now);
    this.reselect(now);
  }

  /** Replace the talkgroup table; true when that changed the library. */
  setTalkgroups(list: readonly TalkgroupInfo[]): boolean {
    this.talkgroups = new Map();
    this.#addTalkgroups(list);
    return this.#tableComplete();
  }

  /**
   * Apply one part of a `talkgroups` event for the scanner's system: part 0
   * starts a new table, and every part's talkgroups are added as they come.
   * True when the last part changed the library.
   */
  addTalkgroups(part: Talkgroups): boolean {
    if (part.part === 0) this.talkgroups = new Map();
    this.#addTalkgroups(part.talkgroups);
    return part.part === part.parts - 1 && this.#tableComplete();
  }

  /** Give every category of the whole table a department, making the first library if there is none. */
  #tableComplete(): boolean {
    if (this.talkgroups.size === 0) return false;
    const table = this.talkgroups.values();
    const before = this.library;
    this.library = this.libraryReady ? addCategories(before, table) : firstLibrary(table, this.settings.disabledLists);
    this.libraryReady = true;
    return this.library !== before;
  }

  #addTalkgroups(list: readonly TalkgroupInfo[]): void {
    for (const entry of Array.isArray(list) ? list : []) {
      if (entry && isId(entry.talkgroup)) this.talkgroups.set(entry.talkgroup, entry);
    }
  }

  /** Forget active calls (on reconnect; the server replays the open ones). */
  resetCalls(): void {
    this.calls.clear();
    this.dismissed.clear();
    this.currentId = null;
    this.manual = false;
    this.wait = null;
  }

  /** Display name: alpha tag from the table, else "TG n". */
  label(talkgroup: number): string {
    const tag = this.talkgroups.get(talkgroup)?.alpha_tag;
    return typeof tag === "string" && tag.trim() ? tag : `TG ${talkgroup}`;
  }

  /** Display name of a call's talkgroups: "Supergroup + Member" when patched. */
  callLabel(talkgroups: readonly number[]): string {
    return talkgroups.map((talkgroup) => this.label(talkgroup)).join(" + ");
  }

  /** A call's talkgroups with their numbers: "Name (TG n) + Name (TG m)". */
  callDetail(talkgroups: readonly number[]): string {
    return talkgroups.map((talkgroup) => `${this.label(talkgroup)} (TG ${talkgroup})`).join(" + ");
  }

  /** The first scan list, in the user's order, that is on and plays a talkgroup; null when none does. */
  listPlaying(talkgroup: number): ScanList | null {
    const info = this.talkgroups.get(talkgroup);
    return this.library.lists.find((list) => list.enabled && listPlays(this.library, list, talkgroup, info)) ?? null;
  }

  /** Whether the user's scan lists play a talkgroup: Everything, or any list that is on. */
  isListed(talkgroup: number): boolean {
    return this.library.everything || this.listPlaying(talkgroup) !== null;
  }

  /** User priority of a talkgroup: 1, 2 or 0 (none). */
  priority(talkgroup: number): number {
    return this.settings.priorities[talkgroup] ?? 0;
  }

  /** Best user priority among a call's talkgroups: 1, 2 or 0 (none). */
  callPriority(talkgroups: readonly number[]): number {
    const levels = talkgroups.map((talkgroup) => this.priority(talkgroup)).filter((level) => level > 0);
    return levels.length > 0 ? Math.min(...levels) : 0;
  }

  /** Whether any of a call's talkgroups (see callTalkgroups) is avoided. */
  isAnyAvoided(talkgroups: readonly number[], now: number): boolean {
    return talkgroups.some((talkgroup) => this.isAvoided(talkgroup, now));
  }

  isAvoided(talkgroup: number, now: number): boolean {
    if (!(talkgroup in this.settings.avoids)) return false;
    const expiry = this.settings.avoids[talkgroup] ?? null;
    return expiry === null || expiry > now;
  }

  isSkipped(talkgroup: number, now: number): boolean {
    return (this.skips.get(talkgroup) ?? 0) > now;
  }

  /** The delay being waited out while nothing plays, or null. No side effects. */
  waiting(now: number): Wait | null {
    const wait = this.wait;
    if (this.current() || !wait || wait.until <= now || !this.isCallScannable(wait.talkgroups, now)) return null;
    return wait;
  }

  /** The playing call, or null. */
  current(): ScannerCall | null {
    return this.currentId === null ? null : (this.calls.get(this.currentId) ?? null);
  }

  /**
   * Apply one server event; false when it changed nothing. Only call events
   * matter here. Patch events (#174) are ignored: a call's patched
   * talkgroups come with its call_start. So are clear-the-air events
   * (#176): the beeps themselves are ordinary calls. Malformed events are
   * ignored too.
   */
  handleEvent(event: Event, now: number): boolean {
    if (typeof event !== "object" || event === null) return false;
    switch (event.type) {
      case "call_start":
        return this.startCall(event, now);
      case "call_update":
        return this.updateCall(event, now);
      case "call_end":
        return this.endCall(event, now);
      default:
        return false;
    }
  }

  startCall(event: CallStart, now: number): boolean {
    if (!isId(event.call_id) || !isId(event.talkgroup)) return false;
    const startMs = isFiniteNumber(event.timestamp_ms) ? event.timestamp_ms : this.serverNow(now);
    const call: ScannerCall = {
      id: event.call_id,
      key: callKey(event.call_id, startMs),
      talkgroup: event.talkgroup,
      talkgroups: callTalkgroups(event.talkgroup, event.patched_talkgroups),
      source: isId(event.source) ? event.source : null,
      frequencyHz: isFiniteNumber(event.frequency_hz) ? event.frequency_hz : null,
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

  updateCall(event: CallUpdate, now: number): boolean {
    const call = this.calls.get(event.call_id);
    if (!call) return false;
    if (isId(event.source)) call.source = event.source;
    if (typeof event.encrypted === "boolean") call.encrypted = event.encrypted;
    if (typeof event.emergency === "boolean") {
      if (event.emergency && !call.emergency) this.raiseAlert(call, now);
      call.emergency = event.emergency;
    }
    this.reselect(now);
    return true;
  }

  endCall(event: CallEnd, now: number): boolean {
    const call = this.calls.get(event.call_id);
    if (!call) return false;
    const visited = this.isVisiting();
    this.calls.delete(call.id);
    this.dismissed.delete(call.id);
    this.acknowledged.delete(call.key);
    if (this.currentId === call.id) {
      this.stop();
      if (!visited) this.startWait(call, now); // else straight back to the hold
    }
    this.observeServerTime(event.timestamp_ms, now);
    const endMs = isFiniteNumber(event.timestamp_ms) ? event.timestamp_ms : this.serverNow(now);
    this.recent.unshift({ ...call, endMs, frameCount: event.frame_count ?? null });
    this.recent.length = Math.min(this.recent.length, RECENT_LIMIT);
    this.reselect(now);
    return true;
  }

  raiseAlert(call: ScannerCall, now: number): void {
    if (this.isAnyAvoided(call.talkgroups, now) || this.acknowledged.has(call.key)) return;
    this.alerts.set(call.key, { callId: call.id, talkgroups: call.talkgroups, source: call.source });
  }

  /** Dismiss the emergency banner; a reconnect's replay does not raise it again. */
  acknowledge(): void {
    for (const key of this.alerts.keys()) this.acknowledged.add(key);
    this.alerts.clear();
  }

  /** The active call an audio packet belongs to, or null to drop it (unknown or encrypted). */
  audioCall(callId: number): ScannerCall | null {
    const call = this.calls.get(callId);
    return call && !call.encrypted ? call : null;
  }

  /** Whether a call may be picked by the scanner (not by a manual Listen). */
  isPlayable(call: ScannerCall, now: number): boolean {
    if (call.encrypted || this.dismissed.has(call.id)) return false;
    if (!this.isCallScannable(call.talkgroups, now)) return false;
    if (call.emergency) return true; // emergencies bust either hold
    return this.isInHold(call.talkgroups);
  }

  /** Whether the hold lets a call with these talkgroups play; always true while scanning. */
  isInHold(talkgroups: readonly number[]): boolean {
    if (this.mode === "hold") return this.holdTalkgroup !== null && talkgroups.includes(this.holdTalkgroup);
    if (this.mode === "dept") return talkgroups.some((talkgroup) => this.deptOf(talkgroup) === this.holdDept);
    return true;
  }

  /** Whether a call picked with Listen from outside the hold plays; the hold resumes after it. */
  isVisiting(): boolean {
    const call = this.current();
    return call !== null && this.manual && !this.isInHold(call.talkgroups);
  }

  /**
   * Whether the user's choices let the scanner stop on a call with these
   * talkgroups (see callTalkgroups). Avoid is a hard no: a patched call
   * is never played when any of its talkgroups is avoided. Continue and
   * the lists are the other way round: a patched call is passed over only
   * when every one of its talkgroups is skipped or in no list that is on.
   */
  isCallScannable(talkgroups: readonly number[], now: number): boolean {
    if (this.isAnyAvoided(talkgroups, now)) return false;
    return talkgroups.some((talkgroup) => !this.isSkipped(talkgroup, now) && this.isListed(talkgroup));
  }

  /** Delay: after a played call ends, wait on its talkgroup for a reply. */
  startWait(call: ScannerCall, now: number): void {
    const ms = this.settings.delaySeconds * MS_PER_SECOND;
    this.wait = ms > 0 ? { talkgroups: call.talkgroups, emergency: call.emergency, until: now + ms } : null;
  }

  /** The delay in progress, or null once it has run out or no longer applies. */
  activeWait(now: number): Wait | null {
    const wait = this.wait;
    if (wait && (wait.until <= now || !this.isCallScannable(wait.talkgroups, now))) this.wait = null;
    return this.wait;
  }

  /** Selection rank: emergency, then P1, then P2, then everything else. */
  rank(call: ScannerCall): number {
    if (call.emergency) return 0;
    const level = this.callPriority(call.talkgroups);
    return level === 0 ? RANK_NO_PRIORITY : level;
  }

  /**
   * Place of a call's scan list in the user's order, 0 the top: the
   * highest that is on and plays any of its talkgroups. Calls in no list
   * come last; under Everything all are equal.
   */
  listRank(talkgroups: readonly number[]): number {
    const { everything, lists } = this.library;
    if (everything) return 0;
    const places = talkgroups.map((talkgroup) => this.listPlaying(talkgroup)).filter((list) => list !== null).map((list) => lists.indexOf(list));
    return Math.min(lists.length, ...places);
  }

  /** Selection order: emergency and priority, then the scan lists' order, then the oldest. */
  compare(a: ScannerCall, b: ScannerCall): number {
    return this.rank(a) - this.rank(b) || this.listRank(a.talkgroups) - this.listRank(b.talkgroups) || a.startMs - b.startMs || a.id - b.id;
  }

  /** Active calls in selection order. */
  activeCalls(): ScannerCall[] {
    return [...this.calls.values()].sort((a, b) => this.compare(a, b));
  }

  /** Whether `best` takes over from the playing call (or the delay's call) `playing`. */
  preempts(best: ScannerCall, playing: { id: number | null; emergency: boolean; talkgroups: readonly number[] }): boolean {
    if (best.id === playing.id) return false;
    if (best.emergency) return !playing.emergency;
    if (this.manual || playing.emergency) return false;
    return this.callPriority(best.talkgroups) === 1 && this.callPriority(playing.talkgroups) === 0;
  }

  /** Re-decide the playing call after any change. */
  reselect(now: number): void {
    const playing = this.current();
    if (!playing || playing.encrypted || (!this.manual && !this.isPlayable(playing, now))) {
      this.stop();
    }
    const playable = this.activeCalls().filter((call) => this.isPlayable(call, now));
    const still = this.current();
    const wait = still ? null : this.activeWait(now);
    if (wait) {
      this.#reselectDuringWait(playable, wait);
      return;
    }
    const best = playable[0];
    if (best && (!still || this.preempts(best, still))) this.play(best, false);
  }

  /**
   * During the delay a reply on the same talkgroup (any of a patched call's)
   * plays; otherwise only a call that would preempt that talkgroup's call
   * (emergency, P1) cuts in.
   */
  #reselectDuringWait(playable: readonly ScannerCall[], wait: Wait): void {
    const reply = playable.find((call) => call.talkgroups.some((talkgroup) => wait.talkgroups.includes(talkgroup)));
    const urgent = playable.find((call) => call.emergency || this.preempts(call, { id: null, ...wait }));
    const pick = reply ?? urgent;
    if (pick) this.play(pick, false);
  }

  play(call: ScannerCall, manual: boolean): void {
    this.wait = null;
    this.currentId = call.id;
    this.manual = manual;
    if (this.isInHold(call.talkgroups)) this.lastTalkgroups = call.talkgroups;
  }

  stop(): void {
    this.currentId = null;
    this.manual = false;
  }

  /**
   * Listen button: play this call now. Never plays an encrypted call. A hold
   * stays as it is: a call from outside it plays to its end, then the hold
   * resumes.
   */
  listen(callId: number, now: number): boolean {
    const call = this.calls.get(callId);
    if (!call || call.encrypted) return false;
    this.dismissed.delete(callId);
    this.play(call, true);
    this.reselect(now);
    return true;
  }

  /**
   * Continue: stop this call, skip its talkgroups for a while, scan on.
   * A talkgroup hold ends; a department hold stays, so Continue moves on to
   * the department's other talkgroups. Either stays when the call was only
   * visited (see isVisiting).
   */
  continueScan(now: number): void {
    const playing = this.current();
    const waiting = this.activeWait(now);
    if (this.mode === "hold" && !this.isVisiting()) this.setScan();
    this.wait = null;
    const until = now + this.settings.continueSeconds * MS_PER_SECOND;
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
  setMode(mode: ScanMode, now: number): boolean {
    const talkgroup = this.holdCandidate();
    if (mode === "hold") {
      if (talkgroup === null) return false;
      this.setScan();
      this.holdTalkgroup = talkgroup;
      this.mode = "hold";
    } else if (mode === "dept") {
      const dept = this.deptCandidate();
      if (dept === null) return false;
      this.setScan();
      this.holdDept = dept;
      this.mode = "dept";
    } else {
      this.setScan();
    }
    this.reselect(now);
    return true;
  }

  setScan(): void {
    this.lastTalkgroups = this.current()?.talkgroups ?? this.lastTalkgroups; // a visited call is an ordinary one now
    this.mode = "scan";
    this.holdTalkgroup = null;
    this.holdDept = null;
  }

  /** Talkgroup Hold would lock to now, or null. */
  holdCandidate(): number | null {
    return this.current()?.talkgroup ?? this.lastTalkgroups[0] ?? null;
  }

  /** The id of a talkgroup's department, or null when it has none. */
  deptOf(talkgroup: number): string | null {
    const id = departmentOf(this.library, talkgroup, this.talkgroups.get(talkgroup));
    return id === OTHER_DEPARTMENT ? null : id;
  }

  /** The name of a talkgroup's department; Other when it has none. */
  deptName(talkgroup: number): string {
    return departmentName(this.library, this.deptOf(talkgroup) ?? OTHER_DEPARTMENT);
  }

  /** The name of the department held, or empty. */
  holdDeptName(): string {
    return this.holdDept === null ? "" : departmentName(this.library, this.holdDept);
  }

  /** The first department among a call's talkgroups, or null when none has one. */
  deptOfCall(talkgroups: readonly number[]): string | null {
    for (const talkgroup of talkgroups) {
      const dept = this.deptOf(talkgroup);
      if (dept !== null) return dept;
    }
    return null;
  }

  /** Department Hold dept. would lock to now, or null. */
  deptCandidate(): string | null {
    return this.deptOfCall(this.current()?.talkgroups ?? this.lastTalkgroups);
  }

  /** Avoid a talkgroup for one of AVOID_OPTIONS' choices (by key). */
  avoid(talkgroup: number, key: string, now: number): void {
    this.settings.avoids[talkgroup] = avoidExpiry(key, now);
    if (this.current()?.talkgroup === talkgroup) this.stop();
    this.reselect(now);
  }

  unavoid(talkgroup: number, now: number): void {
    delete this.settings.avoids[talkgroup];
    this.reselect(now);
  }

  /** Avoided talkgroups with expiry (null = always), soonest first. */
  avoidedList(now: number): AvoidedTalkgroup[] {
    return Object.entries(this.settings.avoids)
      .map(([talkgroup, expiresAt]) => ({ talkgroup: Number(talkgroup), expiresAt }))
      .filter((entry) => entry.expiresAt === null || entry.expiresAt > now)
      .sort((a, b) => (a.expiresAt ?? Infinity) - (b.expiresAt ?? Infinity) || a.talkgroup - b.talkgroup);
  }

  /** Set a talkgroup's priority: 1, 2 or 0 for none. */
  setPriority(talkgroup: number, level: number, now: number): void {
    if (level === 1 || level === 2) this.settings.priorities[talkgroup] = level;
    else delete this.settings.priorities[talkgroup];
    this.reselect(now);
  }

  /** Talkgroups with a priority, P1 first. */
  priorityList(): PriorityEntry[] {
    return Object.entries(this.settings.priorities)
      .map(([talkgroup, level]) => ({ talkgroup: Number(talkgroup), level }))
      .sort((a, b) => a.level - b.level || a.talkgroup - b.talkgroup);
  }

  /**
   * Turn a scan list on or off; several may be on at once. Turning one on
   * turns Everything off, which would otherwise hide what the list does.
   */
  setListEnabled(id: string, enabled: boolean, now: number): void {
    this.changeLibrary((library) => ({ ...updateList(library, id, { enabled }), everything: library.everything && !enabled }), now);
  }

  /** Turn the Everything list on or off. */
  setEverything(everything: boolean, now: number): void {
    this.changeLibrary((library) => ({ ...library, everything }), now);
  }

  /** Set the Continue window from user input (seconds, clamped). */
  setContinueSeconds(seconds: number | string): void {
    this.settings.continueSeconds = clampContinue(seconds);
  }

  /** Set the Delay from user input (seconds, clamped); an emptied field changes nothing. */
  setDelaySeconds(seconds: number | string, now: number): void {
    if (String(seconds).trim() === "") return; // an emptied field is not 0
    this.settings.delaySeconds = clampDelay(seconds);
    if (this.settings.delaySeconds === 0) this.wait = null;
    this.reselect(now);
  }

  /** Drop expired avoids and skip windows; true if settings changed. */
  tick(now: number): boolean {
    let changed = false;
    for (const [talkgroup, expiry] of Object.entries(this.settings.avoids)) {
      if (expiry !== null && expiry <= now) {
        delete this.settings.avoids[talkgroup];
        changed = true;
      }
    }
    for (const [talkgroup, until] of this.skips) if (until <= now) this.skips.delete(talkgroup);
    this.reselect(now);
    return changed;
  }

  /** Track the server clock from event timestamps (they are never ahead of it). */
  observeServerTime(timestampMs: unknown, now: number): void {
    if (!isFiniteNumber(timestampMs)) return;
    const offset = timestampMs - now;
    if (this.serverOffset === null || offset > this.serverOffset) this.serverOffset = offset;
  }

  /** The server's clock now, in epoch ms, as far as events have shown it. */
  serverNow(now: number): number {
    return now + (this.serverOffset ?? 0);
  }

  /** Live duration of an active call, or the length of an ended one, in ms. */
  duration(call: ScannerCall & { endMs?: number }, now: number): number {
    const end = call.endMs ?? this.serverNow(now);
    return Math.max(0, end - call.startMs);
  }
}
