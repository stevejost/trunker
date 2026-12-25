// The scanner screen's view: what each panel shows, derived from
// client-core's Scanner. No React and no DOM, so the tests drive it with a
// Scanner fed synthetic events. The wording follows the desktop v2 board
// (docs/mockups/scanner-clients/ScannerDesktop.dc.html) where the board
// has the feature.

import { formatDuration, formatMHz, listPlays } from "@trunker/client-core";
import type { RecentCall, Scanner, ScannerCall } from "@trunker/client-core";
import type { TalkgroupInfo } from "@trunker/protocol";

/** A talkgroup's service, from its tag in the talkgroup table: the board's colour classes. */
export type Service = "law" | "fire" | "ems" | "other" | "unknown";

/** The badge text of each service. */
export const SERVICE_LABEL: Readonly<Record<Service, string>> = {
  law: "LAW",
  fire: "FIRE",
  ems: "EMS",
  other: "OTHER",
  unknown: "UNKNOWN",
};

/** Shown for a talkgroup the table does not name. */
export const NOT_IN_TABLE = "Not in the talkgroup table";

/** Milliseconds in one second and one minute. */
const SECOND_MS = 1_000;
const MINUTE_MS = 60 * SECOND_MS;

/**
 * The service of a talkgroup's table entry: RadioReference's service tags
 * ("Law Dispatch", "Fire-Tac", "EMS-Talk", "Hospital") start with it.
 * A talkgroup the table names with another tag is "other"; one it does
 * not name is "unknown".
 */
export function serviceOf(info: TalkgroupInfo | undefined): Service {
  if (info === undefined) return "unknown";
  const tag = info.tag.trim().toLowerCase();
  if (tag.startsWith("law") || tag.startsWith("corrections")) return "law";
  if (tag.startsWith("fire")) return "fire";
  if (tag.startsWith("ems") || tag.startsWith("hospital")) return "ems";
  return "other";
}

/** The service of a talkgroup: what the user set for its department, else its tag's. */
export function talkgroupService(scanner: Scanner, talkgroup: number): Service {
  const dept = scanner.deptOf(talkgroup);
  const set = scanner.library.departments.find((department) => department.id === dept)?.service ?? null;
  return set ?? serviceOf(scanner.talkgroups.get(talkgroup));
}

/** The service of a call: its first talkgroup's that has one, else unknown. */
export function callService(scanner: Scanner, talkgroups: readonly number[]): Service {
  for (const talkgroup of talkgroups) {
    const service = talkgroupService(scanner, talkgroup);
    if (service !== "unknown") return service;
  }
  return "unknown";
}

/** "Sheriff · Law Dispatch": a talkgroup's department and tag, as far as the table gives them. */
export function deptLine(scanner: Scanner, talkgroup: number): string {
  const info = scanner.talkgroups.get(talkgroup);
  if (info === undefined && scanner.deptOf(talkgroup) === null) return NOT_IN_TABLE;
  return [scanner.deptName(talkgroup), info?.tag.trim() ?? ""].filter((part) => part !== "").join(" · ");
}

/** "unit 1042" when the server sent the unit, else empty. The client never hides one it got. */
export function unitText(source: number | null): string {
  return source === null ? "" : `unit ${source}`;
}

/** "Patched with Fire Tac 5" for a patched call (#174), else null. */
export function patchText(scanner: Scanner, call: Pick<ScannerCall, "talkgroup" | "talkgroups">): string | null {
  const others = call.talkgroups.filter((talkgroup) => talkgroup !== call.talkgroup);
  if (others.length === 0) return null;
  return `Patched with ${scanner.callDetail(others)}`;
}

/** Local wall-clock time of day on a 24-hour clock, as the board shows it ("17:42:10"). */
export function clockTime(ms: number): string {
  return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
}

/** "47 min left", "2 h 05 min left": how long an avoid lasts; "Always" for never. */
export function timeLeft(expiresAt: number | null, now: number): string {
  if (expiresAt === null) return "Always";
  const minutes = Math.ceil((expiresAt - now) / MINUTE_MS);
  if (minutes < 60) return `${minutes} min left`;
  const hours = Math.floor(minutes / 60);
  return `${hours} h ${String(minutes % 60).padStart(2, "0")} min left`;
}

/** The mode chip above Now playing. */
export type ModeChip = { text: string; held: boolean };

/** "SCANNING · 3 LISTS", "SCANNING · EVERYTHING", "HOLD · TALKGROUP", "HOLD · DEPARTMENT · SHERIFF". */
export function modeChip(scanner: Scanner): ModeChip {
  if (scanner.mode === "hold") return { text: "HOLD · TALKGROUP", held: true };
  if (scanner.mode === "dept") return { text: `HOLD · DEPARTMENT · ${scanner.holdDeptName().toUpperCase()}`, held: true };
  if (scanner.library.everything) return { text: "SCANNING · EVERYTHING", held: false };
  const lists = scanner.library.lists.filter((list) => list.enabled).length;
  if (lists === 0) return { text: "NO SCAN LIST ON", held: false };
  return { text: `SCANNING · ${lists} ${lists === 1 ? "LIST" : "LISTS"}`, held: false };
}

/** What Now playing shows. */
export type NowView = {
  /** A call plays; the Delay waits for a reply; a hold waits for its talkgroup; nothing. */
  state: "call" | "wait" | "held" | "idle";
  title: string;
  /** The talkgroups' names and numbers when patched, for a tooltip; else empty. */
  titleDetail: string;
  service: Service | null;
  dept: string;
  priority: number;
  emergency: boolean;
  /** "TG 4101 · unit 1042 · 851.0125 MHz · 0:07". */
  meta: string;
  /** Why this plays, or what the scanner waits for. */
  why: string;
};

/** Now playing: the playing call, else the talkgroup the Delay or a hold waits on. */
export function nowPlaying(scanner: Scanner, now: number, clipLabel: string | null): NowView {
  const why = whyText(scanner, now, clipLabel);
  const call = scanner.current();
  if (call !== null) {
    const meta = [`TG ${call.talkgroups.join(" + ")}`, unitText(call.source), `${formatMHz(call.frequencyHz)} MHz`, formatDuration(scanner.duration(call, now))];
    return {
      ...talkgroupsView(scanner, call.talkgroups),
      state: "call",
      emergency: call.emergency,
      meta: meta.filter((part) => part !== "").join(" · "),
      why,
    };
  }
  const wait = scanner.waiting(now);
  if (wait !== null) {
    return { ...talkgroupsView(scanner, wait.talkgroups), state: "wait", emergency: false, meta: `TG ${wait.talkgroups.join(" + ")} · waiting for a reply`, why };
  }
  if (scanner.mode === "hold" && scanner.holdTalkgroup !== null) {
    const held = [scanner.holdTalkgroup];
    return { ...talkgroupsView(scanner, held), state: "held", emergency: false, meta: `TG ${scanner.holdTalkgroup} · no call now`, why };
  }
  return { state: "idle", title: "Waiting for calls", titleDetail: "", service: null, dept: "", priority: 0, emergency: false, meta: "", why };
}

function talkgroupsView(scanner: Scanner, talkgroups: readonly number[]): Pick<NowView, "title" | "titleDetail" | "service" | "dept" | "priority"> {
  const first = talkgroups[0] ?? 0;
  return {
    title: scanner.callLabel(talkgroups),
    titleDetail: talkgroups.length > 1 ? `Patched: ${scanner.callDetail(talkgroups)}` : "",
    service: callService(scanner, talkgroups),
    dept: deptLine(scanner, first),
    priority: scanner.callPriority(talkgroups),
  };
}

/** " · scan list Local": the list that lets a call play; empty for a call picked from outside them. */
function listText(scanner: Scanner, talkgroups: readonly number[]): string {
  for (const talkgroup of talkgroups) {
    const list = scanner.listPlaying(talkgroup);
    if (list !== null) return ` · scan list ${list.name}`;
  }
  return scanner.library.everything ? " · Everything" : "";
}

/** The line under the meter: why the call plays, or what the scanner waits for. */
export function whyText(scanner: Scanner, now: number, clipLabel: string | null): string {
  if (clipLabel !== null) return `Replaying ${clipLabel}`;
  const call = scanner.current();
  if (call !== null) {
    const list = listText(scanner, call.talkgroups);
    if (call.emergency) return `Emergency · cuts in over everything${list}`;
    if (scanner.isVisiting()) return "You picked this call · your hold resumes after it";
    if (scanner.manual) return `You picked this call${list}`;
    if (scanner.mode === "hold") return `Holding on ${scanner.label(scanner.holdTalkgroup ?? call.talkgroup)}`;
    if (scanner.mode === "dept") return `Holding on department ${scanner.holdDeptName()}`;
    const level = scanner.callPriority(call.talkgroups);
    if (level > 0) return `Playing first: P${level} talkgroup${list}`;
    return `Scanning${list}`;
  }
  const wait = scanner.waiting(now);
  if (wait !== null) return `Delay: waiting for a reply, ${Math.ceil((wait.until - now) / SECOND_MS)} s`;
  if (scanner.mode === "hold" && scanner.holdTalkgroup !== null) return `Holding on ${scanner.label(scanner.holdTalkgroup)} · waiting for its next call`;
  if (scanner.mode === "dept") return `Holding on department ${scanner.holdDeptName()} · waiting for its next call`;
  if (!scanner.library.everything && !scanner.library.lists.some((list) => list.enabled)) return "No scan list is on: turn one on to hear calls";
  return "Scanning · waiting for a call";
}

/** How an active call's status line is coloured: the board's status colours. */
export type StatusTone = "playing" | "encrypted" | "waiting" | "dim";

export type CallStatus = { text: string; tone: StatusTone };

/** An active call's status: why it plays, waits, or is passed over. */
export function callStatus(scanner: Scanner, call: ScannerCall, now: number, muted: boolean): CallStatus {
  if (call.encrypted) return { text: "Encrypted · no audio", tone: "encrypted" };
  if (call.id === scanner.currentId) return { text: muted ? "Playing · muted" : "Playing", tone: "playing" };
  if (scanner.isAnyAvoided(call.talkgroups, now)) {
    const never = call.talkgroups.some((talkgroup) => talkgroup in scanner.settings.avoids && scanner.settings.avoids[talkgroup] === null);
    return { text: never ? "Never listen" : "Avoided", tone: "dim" };
  }
  const skipped = scanner.dismissed.has(call.id) || call.talkgroups.some((talkgroup) => scanner.isSkipped(talkgroup, now));
  if (!scanner.isCallScannable(call.talkgroups, now)) {
    return { text: skipped ? "Skipped" : "Not in your scan lists", tone: "dim" };
  }
  if (scanner.dismissed.has(call.id)) return { text: "Skipped", tone: "dim" };
  if (!scanner.isPlayable(call, now)) return { text: "Outside your hold", tone: "dim" };
  return { text: "Waiting", tone: "waiting" };
}

/** One card of Active now. */
export type ActiveRow = {
  call: ScannerCall;
  title: string;
  service: Service;
  /** "Sheriff · Law Dispatch · unit 1042". */
  sub: string;
  patch: string | null;
  priority: number;
  status: CallStatus;
  duration: string;
  canListen: boolean;
};

/** The Active now card of `call`. */
export function activeRow(scanner: Scanner, call: ScannerCall, now: number, muted: boolean): ActiveRow {
  return {
    call,
    title: scanner.callLabel(call.talkgroups),
    service: callService(scanner, call.talkgroups),
    sub: [deptLine(scanner, call.talkgroup), unitText(call.source)].filter((part) => part !== "").join(" · "),
    patch: patchText(scanner, call),
    priority: scanner.callPriority(call.talkgroups),
    status: callStatus(scanner, call, now, muted),
    duration: formatDuration(scanner.duration(call, now)),
    canListen: !call.encrypted && call.id !== scanner.currentId,
  };
}

/** "7 calls", or "7 · 1 encrypted": it shares a line with the heading. */
export function activeSummary(calls: readonly ScannerCall[]): string {
  const encrypted = calls.filter((call) => call.encrypted).length;
  if (encrypted > 0) return `${calls.length} · ${encrypted} encrypted`;
  return `${calls.length} ${calls.length === 1 ? "call" : "calls"}`;
}

/** The emergency banner, or null when no emergency waits for a dismissal. */
export type EmergencyView = {
  callId: number;
  title: string;
  detail: string;
  /** The call is active, clear and not already playing. */
  canListen: boolean;
};

/** The first unacknowledged emergency, with what the user can do about it. */
export function emergencyView(scanner: Scanner, now: number): EmergencyView | null {
  const alerts = [...scanner.alerts.values()];
  const first = alerts[0];
  if (first === undefined) return null;
  const call = scanner.calls.get(first.callId) ?? null;
  let state: string;
  if (call === null) state = "call ended";
  else if (call.encrypted) state = "encrypted · no audio";
  else if (call.id === scanner.currentId) state = "playing now";
  else state = `started ${Math.floor(scanner.duration(call, now) / SECOND_MS)} s ago`;
  const more = alerts.length > 1 ? `+${alerts.length - 1} more` : "";
  return {
    callId: first.callId,
    title: scanner.callDetail(first.talkgroups),
    detail: [unitText(first.source), state, more].filter((part) => part !== "").join(" · "),
    canListen: call !== null && !call.encrypted && call.id !== scanner.currentId,
  };
}

/** One avoided talkgroup in the side panel. */
export type AvoidRow = { talkgroup: number; name: string; left: string };

/** Avoids split as the board shows them: for a while, and never ("Always"). */
export function avoidRows(scanner: Scanner, now: number): { timed: AvoidRow[]; never: AvoidRow[] } {
  const timed: AvoidRow[] = [];
  const never: AvoidRow[] = [];
  for (const entry of scanner.avoidedList(now)) {
    const row = { talkgroup: entry.talkgroup, name: scanner.label(entry.talkgroup), left: timeLeft(entry.expiresAt, now) };
    (entry.expiresAt === null ? never : timed).push(row);
  }
  return { timed, never };
}

/** One scan list toggle; `silent` is a list that is on but has no department, so it plays nothing. */
export type ScanListRow = { id: string; name: string; enabled: boolean; rule: string; count: string; silent: boolean };

/** The scan lists of `library` in the user's order: what each is made of, and how many talkgroups it plays. */
export function scanListRows(scanner: Scanner, library = scanner.library): ScanListRow[] {
  const names = new Map(library.departments.map((department) => [department.id, department.name]));
  return library.lists.map((list) => {
    const departments = list.departments.map((id) => names.get(id) ?? "Not in a department");
    const who = departments.length === 0 ? "No departments yet" : departments.length > 2 ? `${departments.length} departments` : departments.join(", ");
    const rule = list.types.length === 0 ? who : `${who} · ${list.types.join(", ")}`;
    const count = [...scanner.talkgroups.values()].filter((info) => !isNever(scanner, info.talkgroup) && listPlays(library, list, info.talkgroup, info)).length;
    return { id: list.id, name: list.name, enabled: list.enabled, rule, count: String(count), silent: list.enabled && departments.length === 0 };
  });
}

/** Whether a talkgroup is on Never listen: avoided with no end. */
export function isNever(scanner: Scanner, talkgroup: number): boolean {
  return scanner.settings.avoids[talkgroup] === null;
}

/** The call the Now playing Investigate saves: the playing call, else the last one of the talkgroup Hold would take. */
export function nowInvestigateCall(scanner: Scanner): ScannerCall | null {
  const call = scanner.current();
  if (call !== null) return call;
  const talkgroup = scanner.holdCandidate();
  return talkgroup === null ? null : (scanner.recent.find((recent) => recent.talkgroup === talkgroup) ?? null);
}

/** The label of an Investigate button for `call`. */
export function investigateText(scanner: Scanner, call: ScannerCall | null): string {
  const asked = call === null ? null : scanner.investigation(call.id);
  if (asked?.state === "asking") return "Saving…";
  if (asked?.state === "saved") return "Saved";
  if (asked?.state === "refused") return "Not saved";
  return "Investigate";
}

/** The tooltip of an Investigate button for `call`: why it cannot be pressed, or what it did. */
export function investigateTitle(scanner: Scanner, call: ScannerCall | null): string {
  if (!scanner.investigateAvailable()) return "The server's investigate buffer is off";
  if (call === null) return "No call to investigate";
  if (call.encrypted) return "Encrypted calls are never saved";
  const asked = scanner.investigation(call.id);
  if (asked?.state === "saved") return "Saved on the server; it keeps recording until the conversation ends";
  if (asked?.state === "refused") return `Not saved: ${asked.reason ?? "refused"}. Press to try again.`;
  return `Save this conversation on the server, from up to ${scanner.investigate.windowSeconds} s back`;
}

/** One row of Recent calls. */
export type RecentRow = {
  call: RecentCall;
  at: string;
  title: string;
  service: Service;
  dept: string;
  unit: string;
  duration: string;
};

/** Recent calls, newest first, as the scanner keeps them. */
export function recentRows(scanner: Scanner): RecentRow[] {
  return scanner.recent.map((call) => ({
    call,
    at: clockTime(call.startMs),
    title: scanner.callLabel(call.talkgroups),
    service: callService(scanner, call.talkgroups),
    dept: deptLine(scanner, call.talkgroup).split(" · ")[0] ?? "",
    unit: unitText(call.source),
    duration: formatDuration(call.endMs - call.startMs),
  }));
}
