// The Status screen's feed: asks while it runs, and makes rates of the
// server's counts. Synthetic users only.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { Timers } from "@trunker/client-core";
import type { GatewayStatus } from "@trunker/protocol";

import { ASK_MS, StatusFeed } from "../src/status/feed.ts";
import { bitRate } from "../src/status/format.ts";

/** The server's answer after `seconds`, with `kilobytes` sent to the one connection, open all along. */
function answer(seconds: number, kilobytes: number): GatewayStatus {
  const sent_bytes = kilobytes * 1_000;
  const uptime_ms = seconds * 1_000;
  return {
    uptime_ms, sent_bytes, most_connections: 1, too_slow: 0,
    engine: { linked_ms: uptime_ms, received_bytes: 2 * sent_bytes },
    connections: [{ id: 1, user: "user-2", connected_ms: uptime_ms, audio: true, sent_bytes }],
    usage: [],
  };
}

function made() {
  const due: (() => void)[] = [];
  const timers: Timers = {
    set: (callback, ms) => {
      assert.equal(ms, ASK_MS);
      due.push(callback);
      return callback;
    },
    clear: (handle) => void due.splice(due.indexOf(handle as () => void), 1),
  };
  const counts = { asked: 0, changed: 0 };
  const feed = new StatusFeed({ send: () => (counts.asked += 1) > 0, onChange: () => (counts.changed += 1), timers });
  return { feed, due, counts };
}

function rateOf(feed: StatusFeed): number | null {
  const [connection] = feed.latest?.connections ?? [];
  assert.ok(connection);
  return feed.connectionRate(connection);
}

describe("the gateway's status", () => {
  it("is asked for at once and again until stopped", () => {
    const { feed, due, counts } = made();
    feed.start();
    assert.equal(counts.asked, 1);
    due.shift()?.();
    assert.equal(counts.asked, 2);
    feed.take(answer(100, 1));
    assert.equal(counts.changed, 1);
    feed.stop();
    assert.equal(due.length, 0);
    feed.take(answer(105, 2));
    assert.equal(feed.latest, null, "an answer after the screen closed");
  });

  it("gives rates over the last half minute", () => {
    const { feed } = made();
    feed.start();
    feed.take(answer(100, 1_000));
    assert.deepEqual([feed.sentRate, feed.receivedRate, rateOf(feed)], [null, null, null]);
    feed.take(answer(110, 1_100));
    assert.deepEqual([feed.sentRate, feed.receivedRate, rateOf(feed)], [80_000, 160_000, 80_000]);
    feed.take(answer(140, 1_100));
    assert.deepEqual([feed.sentRate, rateOf(feed)], [0, 0], "the first answer is too old to count");
  });

  it("counts a new connection from its start", () => {
    const { feed } = made();
    feed.start();
    feed.take({ ...answer(100, 1_000), connections: [] });
    feed.take({ ...answer(105, 1_010), connections: [{ id: 2, connected_ms: 2_000, audio: false, sent_bytes: 10_000 }] });
    assert.equal(rateOf(feed), 40_000);
  });

  it("starts over when the server was restarted, and says when there is nothing to show", () => {
    const { feed } = made();
    feed.start();
    feed.take(answer(100, 1_000));
    feed.take(answer(3, 1));
    assert.equal(feed.sentRate, null);
    assert.equal(feed.latest?.uptime_ms, 3_000);
    feed.take(null);
    assert.deepEqual([feed.unsupported, feed.latest], [true, null]);
  });

  it("writes rates in words", () => {
    assert.deepEqual([null, 0, 190_400, 1_130_000].map(bitRate), ["–", "0 kbps", "190 kbps", "1.1 Mbps"]);
  });
});
