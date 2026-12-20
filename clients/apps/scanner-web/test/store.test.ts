// The signal screen's state driven by the engine's golden frames: what the
// page sends, which feed messages it keeps, refusals, pause and sessions.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { Command, SignalWindow } from "@trunker/protocol";

import { SignalStore } from "../src/signal/store.ts";
import { asMessage, message, signalEvent } from "./fixtures.ts";

/** The inspected frequency of the info and inspect fixtures. */
const FIXTURE_INSPECT_HZ = 851_012_500;

function harness(options: { window?: SignalWindow; inspectHz?: number | null; open?: boolean } = {}) {
  const sent: Command[] = [];
  const store = new SignalStore(
    (command) => {
      sent.push(command);
      return options.open ?? true;
    },
    { window: options.window ?? "5m", inspectHz: options.inspectHz ?? FIXTURE_INSPECT_HZ },
  );
  store.onStatus({ state: "open" });
  return { store, sent };
}

/** A store past `hello` and `info`: the feed runs. */
function liveHarness() {
  const harnessed = harness();
  harnessed.store.onMessage(message("hello"));
  harnessed.store.onMessage(message("signal_info"));
  harnessed.sent.length = 0;
  return harnessed;
}

describe("SignalStore", () => {
  it("subscribes to the feed after each hello, and to nothing else", () => {
    const { store, sent } = harness();
    store.onMessage(message("hello"));
    assert.deepEqual(sent, [{ type: "signal_subscribe", window: "5m", inspect_hz: FIXTURE_INSPECT_HZ }]);
    assert.equal(store.getSnapshot().feed, "subscribing");
    store.onMessage(message("signal_info"));
    assert.equal(store.getSnapshot().feed, "live");
    assert.equal(store.getSnapshot().info?.device, "file");
  });

  it("ignores feed messages until info", () => {
    const { store } = harness();
    store.onMessage(message("hello"));
    store.onMessage(message("signal_table"));
    store.onMessage(message("signal_inspect"));
    store.onMessage(message("signal_spectrum"));
    const state = store.getSnapshot();
    assert.equal(state.table, null);
    assert.equal(state.inspect, null);
    assert.equal(store.waterfall, null);
  });

  it("keeps only tables of its window and inspect events of its frequency", () => {
    const { store } = liveHarness();
    const table = signalEvent("signal_table", "table");
    store.onMessage(asMessage({ ...table, window: "1h" }));
    assert.equal(store.getSnapshot().table, null);
    store.onMessage(asMessage(table));
    assert.equal(store.getSnapshot().table?.rows.length, 3);

    const inspect = signalEvent("signal_inspect", "inspect");
    store.onMessage(asMessage({ ...inspect, frequency_hz: 852_000_000 }));
    assert.equal(store.getSnapshot().inspect, null);
    store.onMessage(asMessage(inspect));
    assert.equal(store.getSnapshot().inspect?.readouts.agc_gain_db, 41.3);
    assert.equal(store.trails.points.items.length, inspect.constellation.length);
    assert.equal(store.loops.series.get("agc_gain_db")?.oldestMs, inspect.stream_ms);
  });

  it("keeps the frame strip, which comes once a second, between inspect events", () => {
    const { store } = liveHarness();
    store.onMessage(message("signal_inspect_frames"));
    store.onMessage(message("signal_inspect"));
    assert.equal(store.getSnapshot().frames?.counts.clean, 1900);
  });

  it("feeds spectrum rows to the waterfall, not to React", () => {
    const { store } = liveHarness();
    let renders = 0;
    let data = 0;
    store.subscribe(() => (renders += 1));
    store.subscribeData(() => (data += 1));
    store.onMessage(message("signal_spectrum"));
    assert.equal(renders, 0);
    assert.equal(data, 1);
    assert.deepEqual([...(store.waterfall?.latest ?? [])], [0, 40, 180, 255]);
  });

  it("resubscribes on a window change and on inspecting, dropping the old figures", () => {
    const { store, sent } = liveHarness();
    store.onMessage(message("signal_table"));
    store.onMessage(message("signal_inspect"));
    store.setWindow("1h");
    assert.equal(store.getSnapshot().table, null);
    store.inspect(852_737_500);
    store.inspect(null);
    assert.deepEqual(sent, [
      { type: "signal_subscribe", window: "1h", inspect_hz: FIXTURE_INSPECT_HZ },
      { type: "signal_subscribe", window: "1h", inspect_hz: 852_737_500 },
      { type: "signal_subscribe", window: "1h" },
    ]);
    assert.equal(store.getSnapshot().inspect, null);
    assert.equal(store.trails.points.items.length, 0);
    assert.equal(store.loops.series.size, 0);
  });

  it("shows not_enabled and busy as feed states, and retries after busy", () => {
    const disabled = harness();
    disabled.store.onMessage(message("hello"));
    disabled.store.onMessage(message("signal_refused"));
    assert.equal(disabled.store.getSnapshot().feed, "not_enabled");

    const busy = harness();
    busy.store.onMessage(message("hello"));
    busy.store.onMessage(asMessage({ type: "refused", reason: "busy" }));
    assert.equal(busy.store.getSnapshot().feed, "busy");
    busy.sent.length = 0;
    busy.store.retry();
    assert.equal(busy.sent[0]?.type, "signal_subscribe");
    assert.equal(busy.store.getSnapshot().feed, "subscribing");
  });

  it("names the refused tune in the tuning notice, and routes out_of_band to the inspection", () => {
    const { store, sent } = liveHarness();
    store.tune("gardner.gain_mu", 0.5);
    assert.deepEqual(sent, [{ type: "signal_tune", param: "gardner.gain_mu", value: 0.5 }]);
    store.onMessage(message("signal_refused_out_of_range"));
    assert.match(store.getSnapshot().tuneNotice?.text ?? "", /^gardner\.gain_mu = 0\.5 was refused: outside the knob's safe range/);
    assert.equal(store.getSnapshot().feed, "live");

    store.onMessage(asMessage({ type: "refused", reason: "out_of_band" }));
    assert.match(store.getSnapshot().inspectNotice?.text ?? "", /outside the receiver's usable band/);
  });

  it("tracks its own session from shadow replies, and drops it when the inspection moves", () => {
    const { store, sent } = liveHarness();
    store.onMessage(message("signal_shadow"));
    assert.deepEqual(store.getSnapshot().session?.overrides, [{ param: "rx_filter.taps", value: 31 }]);
    store.resetTune();
    assert.deepEqual(sent.at(-1), { type: "signal_tune_reset" });
    store.onMessage(message("signal_shadow_reset"));
    assert.equal(store.getSnapshot().session, null);

    store.onMessage(message("signal_shadow"));
    store.inspect(852_737_500);
    assert.equal(store.getSnapshot().session, null);
    assert.match(store.getSnapshot().tuneNotice?.text ?? "", /session ended/);
  });

  it("freezes the figures while paused, and resumes on a control change", () => {
    const { store } = liveHarness();
    store.onMessage(message("signal_table"));
    store.onMessage(message("signal_inspect"));
    store.setPaused(true);
    const table = signalEvent("signal_table", "table");
    store.onMessage(asMessage({ ...table, coverage_s: 99 }));
    assert.equal(store.getSnapshot().table?.coverage_s, 61);
    store.setPaused(false);
    assert.equal(store.getSnapshot().table?.coverage_s, 99);

    store.setPaused(true);
    store.setWindow("30s");
    let state = store.getSnapshot();
    assert.equal(state.paused, false, "a window change resumes");
    assert.equal(state.window, "30s");
    assert.equal(state.table, null, "never a 5 min table under the 30 s label");

    store.setPaused(true);
    store.inspect(852_737_500);
    state = store.getSnapshot();
    assert.equal(state.paused, false, "inspecting resumes");
    assert.equal(state.inspectHz, 852_737_500);
    assert.equal(state.inspect, null, "never the old channel's readouts under the new frequency");
  });

  it("sends a knob value once while it is in flight, and shows it until the reply", () => {
    const { store, sent } = liveHarness();
    store.tune("agc.alpha", 0.002);
    store.tune("agc.alpha", 0.002);
    assert.equal(sent.length, 1, "a repeat restarts the shadow for nothing");
    assert.deepEqual(store.getSnapshot().pendingTunes, { "agc.alpha": 0.002 });
    store.tune("agc.alpha", 0.003);
    store.tune("costas.alpha", 0.02);
    assert.deepEqual(store.getSnapshot().pendingTunes, { "agc.alpha": 0.003, "costas.alpha": 0.02 });
    store.onMessage(message("signal_shadow"));
    store.onMessage(message("signal_shadow"));
    assert.equal(Object.keys(store.getSnapshot().pendingTunes).length, 2, "one reply per tune: one still to come");
    store.onMessage(message("signal_shadow"));
    assert.deepEqual(store.getSnapshot().pendingTunes, {});
    store.tune("agc.alpha", 0.003);
    assert.equal(sent.length, 4, "answered, a value may be sent again");
  });

  it("drops pending values on a refusal, a reset, or a lost connection", () => {
    const { store } = liveHarness();
    store.tune("gardner.gain_mu", 0.5);
    store.onMessage(message("signal_refused_out_of_range"));
    assert.deepEqual(store.getSnapshot().pendingTunes, {});
    store.tune("agc.alpha", 0.002);
    store.resetTune();
    assert.deepEqual(store.getSnapshot().pendingTunes, {});
    store.tune("agc.alpha", 0.002);
    store.onStatus({ state: "waiting", attempt: 1, retryInMs: 500, reason: "closed with code 1006" });
    assert.deepEqual(store.getSnapshot().pendingTunes, {});
  });

  it("sends nothing and keeps nothing pending while the socket is closed", () => {
    const { store, sent } = harness({ open: false });
    store.tune("agc.alpha", 0.002);
    assert.equal(sent.length, 1, "the attempt");
    assert.deepEqual(store.getSnapshot().pendingTunes, {});
  });

  it("merges the log backlog again after a reconnect without repeats", () => {
    const { store } = liveHarness();
    store.onMessage(message("signal_log"));
    store.onStatus({ state: "waiting", attempt: 1, retryInMs: 500, reason: "closed with code 1006" });
    assert.equal(store.getSnapshot().feed, "offline");
    assert.notEqual(store.getSnapshot().info, null, "the screen keeps its layout while it reconnects");
    store.onStatus({ state: "open" });
    store.onMessage(message("hello"));
    store.onMessage(message("signal_info"));
    store.onMessage(message("signal_log"));
    assert.equal(store.getSnapshot().log.length, 4);
  });

  it("takes the system name from info, and ignores events", () => {
    const { store } = liveHarness();
    assert.equal(store.getSnapshot().info?.system, "srrcs");
    const before = store.getSnapshot();
    store.onMessage(message("event_call_start"));
    assert.equal(store.getSnapshot(), before, "an event changes nothing");
  });
});
