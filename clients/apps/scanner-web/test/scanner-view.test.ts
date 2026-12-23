// The scanner screen's view logic against client-core's Scanner fed
// synthetic events: services, Now playing, call statuses and their order,
// the emergency banner, avoids, scan lists, Investigate, Recent calls, the
// routes, the role and the storage adapter. Synthetic talkgroups and unit
// IDs only.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { Scanner, addList, updateDepartment, updateList } from "@trunker/client-core";
import type { Event, TalkgroupInfo } from "@trunker/protocol";

import { PeakHold, barHeight, peakOf, pullSizes, METER_MAX_PX, METER_MIN_PX } from "../src/audio/pull.ts";
import { LocalStorage } from "../src/platform/local-storage.ts";
import { LAN_ROLE, mayInvestigate, seesSignal } from "../src/role.ts";
import { routeOf } from "../src/routes.ts";
import {
  NOT_IN_TABLE,
  activeRow,
  activeSummary,
  avoidRows,
  callStatus,
  deptLine,
  emergencyView,
  investigateText,
  investigateTitle,
  modeChip,
  nowInvestigateCall,
  nowPlaying,
  patchText,
  recentRows,
  scanListRows,
  serviceOf,
  talkgroupService,
  timeLeft,
  whyText,
} from "../src/scanner/view.ts";

const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);
const SYSTEM = "Synthetic";

const info = (talkgroup: number, alpha_tag: string, tag: string, category: string): TalkgroupInfo => ({
  talkgroup,
  alpha_tag,
  description: "",
  tag,
  category,
  mode: "D",
});

const TABLE: TalkgroupInfo[] = [
  info(4101, "Sheriff Dispatch", "Law Dispatch", "Sheriff"),
  info(4102, "Sheriff Tac 2", "Law Tac", "Sheriff"),
  info(5201, "Fire Dispatch", "Fire Dispatch", "Fire"),
  info(5205, "Fire Tac 5", "Fire-Tac", "Fire"),
  info(6101, "Medic 1", "EMS-Tac", "County EMS"),
  info(6301, "Public Works 1", "Public Works", "County Services"),
];

function start(callId: number, talkgroup: number, at: number, extra: Partial<Extract<Event, { type: "call_start" }>> = {}): Event {
  return {
    type: "call_start", call_id: callId, system: SYSTEM, talkgroup, source: 1000 + callId,
    frequency_hz: 851_012_500, slot: null, timestamp_ms: at, ...extra,
  };
}

function end(callId: number, at: number): Event {
  return { type: "call_end", call_id: callId, reason: "terminator", frame_count: 10, timestamp_ms: at };
}

function scannerWith(...events: Event[]): Scanner {
  const scanner = new Scanner();
  scanner.setTalkgroups(TABLE);
  for (const event of events) scanner.handleEvent(event, T0);
  return scanner;
}

/** Replace Everything with one scan list, on. */
function onlyList(scanner: Scanner, name: string, departments: string[]): string {
  const { library, id } = addList(scanner.library, name);
  scanner.changeLibrary(() => ({ ...updateList(library, id, { departments, enabled: true }), everything: false }), T0);
  return id;
}

describe("services and labels", () => {
  it("takes the service from the tag, and unknown for a talkgroup not in the table", () => {
    assert.equal(serviceOf(TABLE[0]), "law");
    assert.equal(serviceOf(TABLE[3]), "fire");
    assert.equal(serviceOf(TABLE[4]), "ems");
    assert.equal(serviceOf(TABLE[5]), "other");
    assert.equal(serviceOf(info(1, "Jail", "Corrections", "Sheriff")), "law");
    assert.equal(serviceOf(info(1, "ER", "Hospital", "Health")), "ems");
    assert.equal(serviceOf(undefined), "unknown");
  });

  it("names the department and tag, or says the table has no entry", () => {
    const scanner = scannerWith();
    assert.equal(deptLine(scanner, 4101), "Sheriff · Law Dispatch");
    assert.equal(deptLine(scanner, 7001), NOT_IN_TABLE);
  });

  it("names the other talkgroups of a patched call", () => {
    const scanner = scannerWith();
    assert.equal(patchText(scanner, { talkgroup: 4102, talkgroups: [4102, 5205] }), "Patched with Fire Tac 5 (TG 5205)");
    assert.equal(patchText(scanner, { talkgroup: 4101, talkgroups: [4101] }), null);
  });

  it("counts minutes and hours left on an avoid", () => {
    assert.equal(timeLeft(null, T0), "Always");
    assert.equal(timeLeft(T0 + 47 * 60_000, T0), "47 min left");
    assert.equal(timeLeft(T0 + 125 * 60_000, T0), "2 h 05 min left");
  });
});

describe("Now playing", () => {
  it("waits for calls when idle, scanning every list", () => {
    const scanner = scannerWith();
    const view = nowPlaying(scanner, T0, null);
    assert.equal(view.state, "idle");
    assert.equal(view.title, "Waiting for calls");
    assert.equal(view.why, "Scanning · waiting for a call");
    assert.deepEqual(modeChip(scanner), { text: "SCANNING · EVERYTHING", held: false });
  });

  it("shows the playing call with its unit, frequency and duration", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    const view = nowPlaying(scanner, T0 + 7_000, null);
    assert.equal(view.state, "call");
    assert.equal(view.title, "Sheriff Dispatch");
    assert.equal(view.service, "law");
    assert.equal(view.dept, "Sheriff · Law Dispatch");
    assert.equal(view.meta, "TG 4101 · unit 1001 · 851.0125 MHz · 0:07");
    assert.equal(view.why, "Scanning · Everything");
  });

  it("leaves the unit out when the server sent none", () => {
    const scanner = scannerWith(start(1, 4101, T0, { source: null }));
    assert.equal(nowPlaying(scanner, T0, null).meta, "TG 4101 · 851.0125 MHz · 0:00");
  });

  it("says why a call plays: priority, a pick, an emergency, a replay", () => {
    const scanner = scannerWith(start(1, 4101, T0), start(2, 5201, T0));
    scanner.setPriority(5201, 1, T0);
    assert.equal(scanner.currentId, 2);
    assert.equal(whyText(scanner, T0, null), "Playing first: P1 talkgroup · Everything");
    scanner.listen(1, T0);
    assert.equal(whyText(scanner, T0, null), "You picked this call · Everything");
    scanner.setMode("hold", T0);
    scanner.listen(2, T0);
    assert.equal(whyText(scanner, T0, null), "You picked this call · your hold resumes after it");
    scanner.setMode("scan", T0);
    scanner.handleEvent(start(3, 6101, T0, { emergency: true }), T0);
    assert.equal(whyText(scanner, T0, null), "Emergency · cuts in over everything · Everything");
    assert.equal(whyText(scanner, T0, "the last 10 s of Medic 1"), "Replaying the last 10 s of Medic 1");
  });

  it("shows the Delay's talkgroup and its countdown after a call ends", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    scanner.handleEvent(end(1, T0 + 5_000), T0 + 5_000);
    const view = nowPlaying(scanner, T0 + 5_500, null);
    assert.equal(view.state, "wait");
    assert.equal(view.title, "Sheriff Dispatch");
    assert.equal(view.why, "Delay: waiting for a reply, 2 s");
  });

  it("shows the held talkgroup while a hold waits for it", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    scanner.setMode("hold", T0);
    scanner.handleEvent(end(1, T0 + 5_000), T0 + 5_000);
    const view = nowPlaying(scanner, T0 + 9_000, null);
    assert.equal(view.state, "held");
    assert.equal(view.title, "Sheriff Dispatch");
    assert.equal(view.why, "Holding on Sheriff Dispatch · waiting for its next call");
    assert.deepEqual(modeChip(scanner), { text: "HOLD · TALKGROUP", held: true });
  });

  it("names the department a department hold is on", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    scanner.setMode("dept", T0);
    assert.deepEqual(modeChip(scanner), { text: "HOLD · DEPARTMENT · SHERIFF", held: true });
    assert.equal(whyText(scanner, T0, null), "Holding on department Sheriff");
  });

  it("joins a patched call's names and keeps their numbers for the tooltip", () => {
    const scanner = scannerWith(start(1, 4102, T0, { patched_talkgroups: [4102, 5205] }));
    const view = nowPlaying(scanner, T0, null);
    assert.equal(view.title, "Sheriff Tac 2 + Fire Tac 5");
    assert.equal(view.titleDetail, "Patched: Sheriff Tac 2 (TG 4102) + Fire Tac 5 (TG 5205)");
    assert.match(view.meta, /^TG 4102 \+ 5205 · /);
  });
});

describe("Active now", () => {
  it("labels an encrypted call silent and never offers Listen on it", () => {
    const scanner = scannerWith(start(1, 4101, T0), start(2, 4102, T0, { encrypted: true }));
    const encrypted = activeRow(scanner, scanner.calls.get(2)!, T0, false);
    assert.deepEqual(encrypted.status, { text: "Encrypted · no audio", tone: "encrypted" });
    assert.equal(encrypted.canListen, false);
    assert.equal(activeSummary([...scanner.calls.values()]), "2 · 1 encrypted");
    assert.equal(activeSummary([scanner.calls.get(1)!]), "1 call");
  });

  it("says why each other call is not playing", () => {
    const scanner = scannerWith(start(1, 4101, T0), start(2, 5201, T0), start(3, 6301, T0), start(4, 6101, T0), start(5, 4102, T0));
    assert.equal(scanner.currentId, 1);
    scanner.avoid(5201, "1h", T0);
    scanner.avoid(6301, "always", T0);
    onlyList(scanner, "Most", ["Sheriff", "Fire", "County Services"]);
    const status = (id: number) => callStatus(scanner, scanner.calls.get(id)!, T0, false).text;
    assert.equal(status(1), "Playing");
    assert.equal(callStatus(scanner, scanner.calls.get(1)!, T0, true).text, "Playing · muted");
    assert.equal(status(2), "Avoided");
    assert.equal(status(3), "Never listen");
    assert.equal(status(4), "Not in your scan lists");
    assert.equal(status(5), "Waiting");
    scanner.setMode("hold", T0);
    assert.equal(status(5), "Outside your hold");
    scanner.setMode("scan", T0);
    scanner.continueScan(T0);
    assert.equal(status(1), "Skipped");
  });

  it("shows units only as the server sent them", () => {
    const scanner = scannerWith(start(1, 4101, T0), start(2, 5201, T0, { source: null }));
    const subs = [...scanner.calls.values()].map((call) => activeRow(scanner, call, T0, false).sub);
    assert.deepEqual(subs, ["Sheriff · Law Dispatch · unit 1001", "Fire · Fire Dispatch"]);
  });
});

describe("the emergency banner", () => {
  it("names the call and offers Listen while it is active, clear and not playing", () => {
    const scanner = scannerWith(start(1, 5201, T0));
    scanner.setPriority(5201, 1, T0);
    scanner.listen(1, T0);
    scanner.handleEvent(start(2, 4101, T0, { emergency: true }), T0);
    // A manual pick of 5201 is preempted by the emergency.
    assert.equal(scanner.currentId, 2);
    assert.deepEqual(emergencyView(scanner, T0 + 3_000), { callId: 2, title: "Sheriff Dispatch (TG 4101)", detail: "unit 1002 · playing now", canListen: false });
    scanner.continueScan(T0);
    assert.deepEqual(emergencyView(scanner, T0 + 3_000), { callId: 2, title: "Sheriff Dispatch (TG 4101)", detail: "unit 1002 · started 3 s ago", canListen: true });
    scanner.handleEvent(end(2, T0 + 4_000), T0 + 4_000);
    assert.equal(emergencyView(scanner, T0 + 5_000)?.detail, "unit 1002 · call ended");
    scanner.acknowledge();
    assert.equal(emergencyView(scanner, T0), null);
  });

  it("never offers Listen on an encrypted emergency, and counts the others", () => {
    const scanner = scannerWith(start(1, 4102, T0, { emergency: true, encrypted: true, source: null }), start(2, 5201, T0, { emergency: true }));
    const view = emergencyView(scanner, T0);
    assert.equal(view?.detail, "encrypted · no audio · +1 more");
    assert.equal(view?.canListen, false);
  });
});

describe("the side panels", () => {
  it("splits avoids into for now and never", () => {
    const scanner = scannerWith();
    scanner.avoid(5201, "15m", T0);
    scanner.avoid(6301, "always", T0);
    const rows = avoidRows(scanner, T0);
    assert.deepEqual(rows.timed, [{ talkgroup: 5201, name: "Fire Dispatch", left: "15 min left" }]);
    assert.deepEqual(rows.never, [{ talkgroup: 6301, name: "Public Works 1", left: "Always" }]);
  });

  it("shows each scan list's rule and what it plays, and names the list a call plays from", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    const id = onlyList(scanner, "Local", ["Sheriff", "Fire"]);
    assert.deepEqual(scanListRows(scanner), [{ id, name: "Local", enabled: true, rule: "Sheriff, Fire", count: "4", silent: false }]);
    assert.deepEqual(modeChip(scanner), { text: "SCANNING · 1 LIST", held: false });
    assert.equal(whyText(scanner, T0, null), "Scanning · scan list Local");
    scanner.changeLibrary((library) => updateList(library, id, { departments: ["Sheriff", "Fire", "County EMS"], types: ["Law Tac", "Fire-Tac"] }), T0);
    scanner.avoid(5205, "always", T0);
    assert.deepEqual(scanListRows(scanner)[0], { id, name: "Local", enabled: true, rule: "3 departments · Law Tac, Fire-Tac", count: "1", silent: false });
    scanner.changeLibrary((library) => updateList(library, id, { departments: [] }), T0);
    assert.equal(scanListRows(scanner)[0]?.silent, true, "on, with nothing to play");
    scanner.setListEnabled(id, false, T0);
    assert.equal(scanListRows(scanner)[0]?.silent, false);
    assert.equal(modeChip(scanner).text, "NO SCAN LIST ON");
    assert.match(whyText(scanner, T0, null), /turn one on/);
  });

  it("takes a department's name and service from the library", () => {
    const scanner = scannerWith();
    scanner.changeLibrary((library) => updateDepartment(library, "County Services", { name: "Works", service: "ems" }), T0);
    assert.equal(deptLine(scanner, 6301), "Works · Public Works");
    assert.equal(talkgroupService(scanner, 6301), "ems");
    assert.equal(talkgroupService(scanner, 4101), "law", "others keep the tag's");
  });
});

describe("Investigate", () => {
  it("explains a server without the buffer, and the states of a save", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    const call = scanner.current();
    assert.equal(investigateTitle(scanner, call), "The server's investigate buffer is off");
    scanner.setInvestigate({ name: SYSTEM, investigate: { window_s: 60 } });
    assert.equal(investigateTitle(scanner, call), "Save this conversation on the server, from up to 60 s back");
    assert.equal(investigateText(scanner, call), "Investigate");
    scanner.askInvestigate(call);
    assert.equal(investigateText(scanner, call), "Saving…");
    scanner.handleInvestigateReply({ call_id: 1, accepted: false, reason: "busy" });
    assert.equal(investigateText(scanner, call), "Not saved");
    assert.equal(investigateTitle(scanner, call), "Not saved: busy. Press to try again.");
  });

  it("saves the playing call, else the last call of the talkgroup Hold would take", () => {
    const scanner = scannerWith(start(1, 4101, T0));
    assert.equal(nowInvestigateCall(scanner)?.id, 1);
    scanner.handleEvent(end(1, T0 + 1_000), T0 + 1_000);
    assert.equal(nowInvestigateCall(scanner)?.id, 1);
    assert.equal(nowInvestigateCall(scannerWith()), null);
  });
});

describe("Recent calls", () => {
  it("lists ended calls newest first, with department, unit and length", () => {
    const scanner = scannerWith(start(1, 4101, T0), start(2, 7001, T0, { source: null }));
    scanner.handleEvent(end(1, T0 + 9_000), T0 + 9_000);
    scanner.handleEvent(end(2, T0 + 12_000), T0 + 12_000);
    const rows = recentRows(scanner);
    assert.deepEqual(
      rows.map(({ title, service, dept, unit, duration }) => ({ title, service, dept, unit, duration })),
      [
        { title: "TG 7001", service: "unknown", dept: NOT_IN_TABLE, unit: "", duration: "0:12" },
        { title: "Sheriff Dispatch", service: "law", dept: "Sheriff", unit: "unit 1001", duration: "0:09" },
      ],
    );
  });
});

describe("the app around the screen", () => {
  it("routes the hash: the scanner lands, the signal screen has its own", () => {
    assert.equal(routeOf(""), "scanner");
    assert.equal(routeOf("#/"), "scanner");
    assert.equal(routeOf("#/signal"), "signal");
    assert.equal(routeOf("#signal"), "signal");
    assert.equal(routeOf("#/signal?x=1"), "signal");
    assert.equal(routeOf("#/nope"), "scanner");
  });

  it("runs as admin on the LAN, which sees the signal screen and may investigate", () => {
    assert.equal(LAN_ROLE, "admin");
    assert.equal(seesSignal("admin") && mayInvestigate("admin"), true);
    assert.equal(seesSignal("listener") || mayInvestigate("listener") || seesSignal("operator"), false);
  });

  it("keeps settings in the given web storage, and lets its errors through", () => {
    const values = new Map<string, string>();
    const storage = new LocalStorage(() => ({ getItem: (key) => values.get(key) ?? null, setItem: (key, value) => void values.set(key, value), removeItem: (key) => void values.delete(key) }));
    storage.set("trunker.scanner.v1.Synthetic", "{}");
    assert.equal(storage.get("trunker.scanner.v1.Synthetic"), "{}");
    assert.equal(storage.get("other"), null);
    const blocked = new LocalStorage(() => {
      throw new Error("blocked");
    });
    assert.throws(() => blocked.get("x"), /blocked/);
  });
});

describe("the audio pull", () => {
  it("asks in whole render quanta at any rate", () => {
    assert.deepEqual(pullSizes(8_000), { chunk: 256, target: 896 });
    assert.deepEqual(pullSizes(48_000), { chunk: 1_280, target: 4_864 });
  });

  it("keeps the peak since the meter last looked", () => {
    const peaks = new PeakHold();
    peaks.add(new Float32Array([0.1, -0.5, 0.2]));
    peaks.add(new Float32Array([0.3]));
    assert.equal(peaks.take(), 0.5);
    assert.equal(peaks.take(), 0);
    assert.equal(peakOf(new Float32Array([-2])), 1);
  });

  it("draws silence at rest and full scale at the top", () => {
    assert.equal(barHeight(0), METER_MIN_PX);
    assert.equal(barHeight(1), METER_MAX_PX);
    assert.ok(barHeight(0.25) > METER_MIN_PX + (METER_MAX_PX - METER_MIN_PX) / 4);
  });
});
