// The verdict on a log, and the page's beats.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { BEAT_MS, Heart, parseLog, verdict } from "../src/diagnostics.ts";

const FINE = { sleptMs: 2, beatAgeMs: 1200, beats: 12, worstMs: 40, page: "visible", wire: "open", reconnects: 0, audio: "running", samples: 480_000 };

/** A log of `lines`, a minute apart. */
function log(...lines: ({ e: string } & Record<string, unknown>)[]): string {
  return lines.map((line, index) => `${JSON.stringify({ t: index * 60_000, ...line })}\n`).join("");
}

function minute(change: Record<string, unknown> = {}) {
  return { e: "minute", ...FINE, ...change };
}

type Lines = ({ e: string } & Record<string, unknown>)[];
const says = (...lines: Lines) => verdict(parseLog(log(...lines)), false);
const iosSays = (...lines: Lines) => verdict(parseLog(log(...lines)), true);

describe("verdict", () => {
  it("finds no fault in a good run, and says how it ended", () => {
    assert.match(says({ e: "app" }), /not played/);
    assert.match(says({ e: "start" }, minute(), minute()), /No fault in the last 2 min.*playing now/);
    assert.match(says({ e: "start" }, minute(), { e: "stop", why: "paused" }, { e: "app", exit: "low memory" }), /No fault.*paused/);
  });

  it("names Android when the app ended without a stop", () => {
    assert.match(says({ e: "app" }, { e: "start" }, minute(), { e: "app", exit: "low memory" }), /Android ended the app.*low memory/);
    assert.match(says({ e: "start" }, { e: "app" }), /no reason given/);
  });

  it("names iOS on iOS, without Android's settings", () => {
    assert.equal(iosSays({ e: "start" }, minute(), { e: "app" }), "iOS ended the app while it played (no reason given).");
    assert.equal(iosSays({ e: "start" }, { e: "renderer" }, { e: "stop", why: "page loaded anew" }), "iOS ended the page while it played, most likely for its memory.");
    assert.equal(iosSays({ e: "start" }, minute({ sleptMs: 240_000 })), "The device slept while the scanner played.");
    assert.equal(iosSays({ e: "start" }, minute({ lateMs: 240_000, beatAgeMs: 240_000 })), "iOS froze the app while it played.");
  });

  it("tells a sleeping phone, a frozen page, lost sound and a bad network apart", () => {
    assert.match(says({ e: "start" }, minute({ sleptMs: 240_000, beatAgeMs: 240_000 })), /device slept.*battery/);
    assert.match(says({ e: "start" }, minute(), minute({ beatAgeMs: 65_000, samples: 0 })), /page was frozen/);
    assert.match(says({ e: "start" }, minute({ audio: "suspended" })), /sound stopped/);
    assert.match(says({ e: "start" }, minute({ samples: 0 })), /sound stopped/);
    assert.match(says({ e: "start" }, minute({ reconnects: 1 }), minute({ reconnects: 9 })), /lost 8 times/);
    assert.match(says({ e: "start" }, minute({ reconnects: 1 }), minute({ reconnects: 2 })), /No fault/);
    assert.match(says({ e: "start" }, { e: "renderer" }, { e: "stop", why: "renderer" }), /ended the page/);
  });

  it("names a sign-out and a sound that did not start, and not a page's other stops", () => {
    assert.match(says({ e: "start" }, minute(), { e: "stop", why: "signed out" }), /signed out while it played/);
    assert.match(says({ e: "start" }, { e: "stop", why: "sound failed" }), /did not let the sound start/);
    assert.match(says({ e: "start" }, minute(), { e: "stop", why: "server changed" }), /No fault.*server changed/);
  });

  it("judges the last run only", () => {
    assert.match(says({ e: "start" }, minute({ sleptMs: 60_000 }), { e: "stop", why: "paused" }, { e: "start" }, minute()), /No fault in the last 1 min/);
  });

  it("skips lines that are cut off", () => {
    assert.equal(parseLog(`e":"minute"}\n{"t":1,"e":"start"}\n{"t":2,\nnull\n7\n`).length, 1);
  });
});

describe("Heart", () => {
  it("measures how late a beat is, and counts lost connections once each", () => {
    let now = 1000;
    const heart = new Heart(() => now, () => ({ page: "visible", wire: "open", audio: "running", samples: 7 }));
    now += BEAT_MS;
    for (const state of ["open", "waiting", "waiting", "connecting", "waiting", "connecting", "open"]) heart.wire(state);
    assert.deepEqual(heart.beat(), { lateMs: 0, reconnects: 2, page: "visible", wire: "open", audio: "running", samples: 7 });
    now += BEAT_MS + 900;
    assert.equal(heart.beat().lateMs, 900);
  });
});
