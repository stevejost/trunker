// View logic of the panels: formatting, the table's filters and roles,
// frame classes, the log, loop history, the knobs and the shadow comparison.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { Knob, LogEntry } from "@trunker/protocol";

import { compareLines, sessionView } from "../src/signal/compare.ts";
import { EM_DASH, bytes, count, fixed, mhz, seconds, signed } from "../src/signal/format.ts";
import { classShares, expectedFrames, frameClass, impairedPercent, stripCounts, stripSummary } from "../src/signal/frames.ts";
import { SeriesRing, Trail, sparklineSpan } from "../src/signal/history.ts";
import {
  SLIDER_STEPS,
  formatKnobValue,
  groupKnobs,
  knobToPosition,
  knobValue,
  knobsFor,
  positionToKnob,
  refusalText,
  roundKnobValue,
} from "../src/signal/knobs.ts";
import { LOG_LIMIT, logChannel, logText, logTone, mergeLog } from "../src/signal/log.ts";
import { READOUTS, readoutText } from "../src/signal/readouts.ts";
import { controlRow, controlSummary, filterRows, nacText, roleView } from "../src/signal/table.ts";
import { signalEvent } from "./fixtures.ts";

const knob = (overrides: Partial<Knob>): Knob => ({
  param: "gardner.gain_mu",
  doc: "Timing loop proportional gain",
  kind: "real",
  live: 0.012,
  min: 0.0015,
  max: 0.05,
  scale: "log",
  acquisition: false,
  ...overrides,
});

describe("format", () => {
  it("renders null and non-finite values as an em dash", () => {
    for (const render of [() => fixed(null, 1), () => signed(undefined, 1), () => count(Number.NaN), () => mhz(null)]) assert.equal(render(), EM_DASH);
  });

  it("formats figures with units and signs", () => {
    assert.equal(fixed(-61.24, 1, "dBFS"), "−61.2 dBFS");
    assert.equal(fixed(-0.04, 1), "0.0");
    assert.equal(signed(0.3, 1, "Hz"), "+0.3 Hz");
    assert.equal(signed(-1.5, 1), "−1.5");
    assert.equal(signed(-0.04, 1), "0.0");
    assert.equal(count(12150), "12,150");
    assert.equal(mhz(852_737_500), "852.7375");
    assert.equal(mhz(854_756_250), "854.75625", "a 6.25 kHz raster keeps its fifth decimal");
    assert.equal(mhz(852_806_436.2), "852.8064", "a computed frequency keeps 4");
    assert.equal(bytes(1_048_576), "1.0 MB");
    assert.deepEqual([seconds(45), seconds(300), seconds(3600), seconds(3720)], ["45 s", "5 min", "1 h", "1 h 2 min"]);
  });
});

describe("table", () => {
  const table = signalEvent("signal_table", "table");

  it("filters all, busy and impaired rows, by frequency", () => {
    const frequencies = (filter: "all" | "busy" | "impaired") => filterRows(table.rows, filter).map((row) => row.frequency_hz);
    assert.deepEqual(frequencies("all"), [850_987_500, 851_012_500, 851_037_500]);
    assert.deepEqual(frequencies("busy"), [850_987_500, 851_012_500]);
    assert.deepEqual(frequencies("impaired"), [851_012_500]);
  });

  it("describes roles with talkgroup numbers and the encryption label, never a unit", () => {
    const [control, voice, idle] = table.rows;
    assert.deepEqual(roleView(control!), { tag: "CC", tone: "control", text: "Control channel · 40.5 TSBK/s" });
    const { tsbk_per_s: _rate, ...withoutRate } = control!;
    assert.equal(roleView(withoutRate).text, "Control channel");
    assert.deepEqual(roleView(voice!), { tag: "VOICE", tone: "voice", text: "Talkgroup 200" });
    assert.equal(roleView({ ...voice!, talkgroup: null }).text, "Voice");
    assert.equal(roleView(idle!).text, "Last talkgroup 300 · encrypted");
    assert.equal(roleView({ ...idle!, talkgroup: null, encrypted: false }).text, "Idle");
    assert.deepEqual(roleView({ ...idle!, role: "voice" }), { tag: "ENC", tone: "encrypted", text: "Talkgroup 300 · encrypted (algorithm 0x84), silent" });
    assert.equal(controlRow(table)?.tsbk_per_s, 40.5);
    assert.equal(controlRow(null), null);
  });

  it("sums up the control channel for the header, the NAC once locked (#280)", () => {
    const control = controlRow(signalEvent("signal_table", "table"))!;
    assert.equal(controlSummary(control), "CC 850.9875 · NAC 5FC · 40.5 msg/s");
    const { nac: _nac, tsbk_per_s: _rate, ...unlocked } = control;
    assert.equal(controlSummary(unlocked), `CC 850.9875 · ${EM_DASH} msg/s`);
    assert.equal(nacText(0x29), "029");
  });
});

describe("frames", () => {
  const counts = signalEvent("signal_inspect_frames", "inspect").frames!.counts;

  it("shares classes of the frames expected, encrypted overlapping the rest", () => {
    assert.equal(expectedFrames(counts), 2056);
    const shares = classShares({ ...counts, encrypted: 100 });
    assert.equal(shares.find((share) => share.cell === "clean")?.share, 1900 / 2056);
    assert.equal(shares.find((share) => share.cell === "encrypted")?.share, 100 / 2056);
    assert.ok(Math.abs((impairedPercent(counts) ?? 0) - (28 / 2056) * 100) < 1e-9);
    assert.equal(impairedPercent({ ...counts, clean: 0, corrected: 0, repeated: 0, muted: 0, silence: 0, fill: 0, source_erasure: 0, lost: 0 }), null);
  });

  it("counts the strip's own cells for the legend, not the window's", () => {
    const tallies = stripCounts(["clean", "clean", "lost", "future_class"]);
    assert.equal(tallies.find((tally) => tally.cell === "clean")?.count, 2);
    assert.equal(tallies.find((tally) => tally.cell === "lost")?.count, 1);
    assert.equal(tallies.reduce((sum, tally) => sum + tally.count, 0), 3, "an unknown cell is in no class");
  });

  it("summarises the strip and tolerates a cell newer than the page", () => {
    assert.equal(stripSummary(["clean", "clean", "lost"]), "Last 3 voice frames: 2 clean, 1 lost");
    assert.equal(stripSummary([]), "No voice frames yet");
    assert.equal(frameClass("future_class"), null);
    assert.equal(stripSummary(["future_class"]), "Last 1 voice frames: 1 future_class");
  });
});

describe("log", () => {
  const entries = signalEvent("signal_log", "log").entries;

  it("reads entries in words, with talkgroup and algorithm only for encrypted calls", () => {
    assert.deepEqual(entries.map(logText), [
      "Receiver started",
      "LO correction updated from the control channel: +0.523 ppm",
      "Encrypted call on talkgroup 300 (algorithm 0x84): labelled, no audio",
      "Voice sync lost (2 times in 10 s)",
    ]);
    assert.deepEqual(entries.map(logChannel), ["receiver", "receiver", "851.0375", "851.0125"]);
    assert.deepEqual(entries.map(logTone), ["quiet", "normal", "encrypted", "warning"]);
  });

  it("merges a backlog newest first without repeats, bounded", () => {
    const merged = mergeLog(mergeLog([], entries), entries);
    assert.equal(merged.length, entries.length);
    const many: LogEntry[] = Array.from({ length: 300 }, (_, index) => ({ timestamp_ms: index, stream_ms: index, kind: "cc_lost" }));
    const bounded = mergeLog([], many);
    assert.equal(bounded.length, LOG_LIMIT);
    assert.equal(bounded[0]?.timestamp_ms, 299);
  });
});

describe("history", () => {
  it("bins a series into min and max per column, skipping gaps, within the window", () => {
    const ring = new SeriesRing(4);
    for (const [time, value] of [[0, 9], [100, 1], [150, 3], [250, null], [300, 5]] as const) ring.push(time, value);
    assert.equal(ring.oldestMs, 100, "the oldest fell out");
    const { min, max } = ring.columns(0, 400, 4);
    assert.deepEqual([...min], [Number.NaN, 1, Number.NaN, 5]);
    assert.deepEqual([...max], [Number.NaN, 3, Number.NaN, 5]);
  });

  it("spans a sparkline from its oldest readout, at least 10 s, at most the window", () => {
    assert.equal(new SeriesRing(4).oldestMs, null);
    assert.deepEqual(sparklineSpan(100_000, 300_000, 70_000), { fromMs: 70_000, toMs: 100_001 }, "30 s of history fills the width");
    assert.deepEqual(sparklineSpan(100_000, 300_000, 97_000), { fromMs: 90_000, toMs: 100_001 }, "3 s of history: a 10 s span");
    assert.deepEqual(sparklineSpan(400_000, 30_000, 0), { fromMs: 370_000, toMs: 400_001 }, "never past the window");
    assert.deepEqual(sparklineSpan(100_000, 300_000, null), { fromMs: -200_000, toMs: 100_001 });
  });

  it("keeps the last items of a trail", () => {
    const trail = new Trail<number>(3);
    trail.push([1, 2]);
    trail.push([3, 4]);
    assert.deepEqual(trail.items, [2, 3, 4]);
  });

  it("lists each modulation's readouts, null as a dash", () => {
    const readouts = signalEvent("signal_inspect", "inspect").readouts;
    assert.deepEqual(READOUTS.cqpsk.map((spec) => readoutText(spec, readouts)).slice(0, 3), ["−2.1 Hz", "+0.8 Hz", "−1.3 Hz"]);
    assert.deepEqual(READOUTS.c4fm.map((spec) => readoutText(spec, readouts)), [EM_DASH, EM_DASH]);
  });
});

describe("knobs", () => {
  const info = signalEvent("signal_info", "info");

  it("offers the inspected profile's knobs, grouped by loop in the engine's order", () => {
    assert.deepEqual(knobsFor(info.knobs, "control").map((each) => each.param), ["gardner.gain_mu"]);
    assert.deepEqual(knobsFor(undefined, "voice"), []);
    const groups = groupKnobs([
      knob({ param: "costas.alpha" }),
      knob({ param: "gardner.gain_mu" }),
      knob({ param: "costas.error_clip" }),
      knob({ param: "newloop.gain" }),
    ]);
    assert.deepEqual(
      groups.map((group) => [group.label, group.knobs.map((each) => each.param)]),
      [
        ["Carrier loop (Costas)", ["costas.alpha", "costas.error_clip"]],
        ["Timing loop (Gardner)", ["gardner.gain_mu"]],
        ["newloop", ["newloop.gain"]],
      ],
    );
  });

  it("maps a log slider onto the range and back, three significant digits", () => {
    const gain = knob({});
    assert.equal(knobToPosition(gain, gain.min), 0);
    assert.equal(knobToPosition(gain, gain.max), SLIDER_STEPS);
    assert.equal(positionToKnob(gain, SLIDER_STEPS / 2), 0.00866);
    assert.equal(positionToKnob(gain, knobToPosition(gain, 0.012)), 0.0121);
    assert.notEqual(positionToKnob(gain, knobToPosition(gain, 0.012) + 1), positionToKnob(gain, knobToPosition(gain, 0.012)), "one arrow key step moves it");
    assert.equal(knobToPosition(gain, 1), SLIDER_STEPS, "clamped");
  });

  it("maps linear sliders, a log scale from 0 as linear, and rounds integers and flags", () => {
    const omega = knob({ param: "gardner.gain_omega", min: 0, max: 1e-5, scale: "log" });
    assert.equal(positionToKnob(omega, SLIDER_STEPS / 2), 5e-6);
    const taps = knob({ param: "rx_filter.taps", kind: "integer", min: 21, max: 101, scale: "linear", live: 51 });
    assert.equal(roundKnobValue(taps, 30.6), 31);
    assert.equal(roundKnobValue(taps, 500), 101);
    const flag = knob({ param: "rx_filter.rrc", kind: "flag", min: 0, max: 1, scale: "linear", live: 0 });
    assert.equal(roundKnobValue(flag, 0.7), 1);
    assert.equal(formatKnobValue(flag, 1), "on (1)");
  });

  it("formats values readably", () => {
    assert.equal(formatKnobValue(knob({}), 0.012), "0.012");
    assert.equal(formatKnobValue(knob({}), 2e-6), "2e-6");
    assert.equal(formatKnobValue(knob({}), 1 / 2400), "4.17e-4");
    assert.equal(formatKnobValue(knob({ kind: "integer" }), 4800), "4,800");
  });

  it("reads a knob's value from the session's overrides, else live", () => {
    assert.deepEqual(knobValue(knob({}), [{ param: "gardner.gain_mu", value: 0.02 }]), { value: 0.02, overridden: true });
    assert.deepEqual(knobValue(knob({}), [{ param: "costas.alpha", value: 0.02 }]), { value: 0.012, overridden: false });
  });

  it("explains every refusal, naming the tune it answers", () => {
    const tune = { param: "rx_filter.taps", value: 30 };
    assert.match(refusalText("out_of_range", tune), /^rx_filter\.taps = 30 was refused: outside the knob's safe range/);
    assert.match(refusalText("unknown_param", tune), /no such knob/);
    assert.match(refusalText("out_of_range", null), /^That change was refused/);
    for (const reason of ["not_enabled", "busy", "out_of_band", "no_inspection", "shadow_busy"] as const) assert.ok(refusalText(reason, null).length > 20, reason);
    assert.equal(refusalText("too_fast", null), "The engine refused the request (too_fast).");
    assert.doesNotMatch(refusalText("not_enabled", null), /signal-debug/, "the hidden flag is never named");
  });
});

describe("shadow comparison", () => {
  const inspect = signalEvent("signal_inspect_shadow", "inspect");
  const compare = inspect.shadow!.compare!;

  it("lists the control channel's figures, marking those that differ", () => {
    const lines = compareLines(compare);
    assert.deepEqual(
      lines.map((line) => line.label),
      ["Acquired after", "Symbols", "MER", "Phase error", "Sync losses", "TSBKs", "TSBKs per second", "CRC failures"],
    );
    const mer = lines.find((line) => line.label === "MER");
    assert.deepEqual(mer, { label: "MER", reference: "27.1 dB", shadow: EM_DASH, differs: true });
    assert.equal(lines.find((line) => line.label === "TSBKs per second")?.reference, (212 / 5.25).toFixed(2));
    assert.equal(lines.find((line) => line.label === "Symbols")?.differs, false);
  });

  it("lists frame classes and the impaired share on a voice channel", () => {
    const frames = signalEvent("signal_inspect_frames", "inspect").frames!.counts;
    const side = { ...compare.reference, frames, tsbks: null, crc_failures: null };
    const lines = compareLines({ span_s: 10, reference: side, shadow: { ...side, frames: { ...frames, lost: 50 } } });
    assert.equal(lines.find((line) => line.label === "Frames lost")?.differs, true);
    assert.ok(lines.some((line) => line.label === "Impaired"));
    assert.ok(!lines.some((line) => line.label === "TSBKs"));
  });

  it("tells its own session from another client's", () => {
    const own = signalEvent("signal_shadow", "shadow");
    assert.equal(sessionView(own, inspect, 850_987_500).owner, "self");
    assert.equal(sessionView(null, inspect, 850_987_500).owner, "other");
    assert.deepEqual(sessionView(null, null, 850_987_500), { owner: "none", overrides: [] });
    assert.equal(sessionView(null, inspect, 851_012_500).owner, "none", "another channel's shadow is not this one's");
  });
});
