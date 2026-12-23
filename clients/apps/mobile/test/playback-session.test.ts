import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { declarePlayback } from "../src/playback-session.ts";

describe("declarePlayback", () => {
  it("sets the session's type where there is one, and does nothing elsewhere", () => {
    const navigator = { audioSession: { type: "auto" } };
    declarePlayback(navigator);
    assert.equal(navigator.audioSession.type, "playback");
    assert.doesNotThrow(() => declarePlayback({}));
  });
});
