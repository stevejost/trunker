// Playing in the background: sound only with the media service, silence
// while another app has the sound, when the scanner runs, and what the
// lock screen says. Synthetic talkgroups and unit IDs only.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";
import { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { FakeSocket, FakeTimers, eventMessage, helloMessage, sentCommands } from "../../../packages/client-core/test/fakes.ts";
import { AutoPlay, Lifecycle, nowPlayingText } from "../src/lifecycle.ts";
import { PhoneOutput } from "../src/output.ts";
import type { NowPlaying } from "../src/output.ts";

const UNIT = 7_654_321;

/** The native module: a media service and a sound card that start when told. */
class FakeNative {
  readonly calls: string[] = [];
  readonly shown: NowPlaying[] = [];
  readonly pushed: Float32Array[] = [];
  readonly held: number[] = [];
  volume = 1;
  sounding = false;
  refuse = false;
  failSound = false;
  async startPlayback(title: string, text: string, muted: boolean): Promise<void> {
    if (this.refuse) throw new Error("Android did not allow it");
    this.calls.push("start");
    this.shown.push({ title, text, muted });
  }
  stopPlayback(why: string): void {
    this.calls.push(`stop: ${why}`);
  }
  updatePlayback(title: string, text: string, muted: boolean): void {
    this.shown.push({ title, text, muted });
  }
  startSound(): void {
    if (this.failSound) throw new Error("no sound card");
    this.sounding = true;
  }
  stopSound(): void {
    this.sounding = false;
  }
  soundRunning(): boolean {
    return this.sounding;
  }
  setVolume(volume: number): void {
    this.volume = volume;
  }
  holdTimers(ms: number): void {
    this.held.push(ms);
  }
  push(samples: Float32Array): void {
    this.pushed.push(samples);
  }
}

function rig(options: { signedOut?: boolean; user?: string; storage?: MemoryStorage } = {}) {
  const native = new FakeNative();
  const sockets: FakeSocket[] = [];
  const timers = new FakeTimers();
  let token = !options.signedOut;
  const subject = options.user === undefined ? {} : { subject: options.user };
  const store = new ScannerStore({
    url: "wss://scanner.example/wire",
    storage: options.storage ?? new MemoryStorage(),
    output: (made) => new PhoneOutput({ native, source: made.session.audio, nowPlaying: () => nowPlayingText(made), onChange: () => made.outputChanged() }),
    session: {
      createSocket: (url) => {
        const socket = new FakeSocket(url);
        sockets.push(socket);
        return socket;
      },
      timers,
      random: () => 0.5,
    },
    ...(options.signedOut === undefined && options.user === undefined ? {} : { tokens: { token: async () => (token ? { token: "t", expiresInMs: null, ...subject } : null) } }),
  });
  const output = store.output as PhoneOutput;
  store.start();
  const lifecycle = new Lifecycle(store, output, native);
  store.subscribe(() => lifecycle.changed());
  const open = () => {
    const socket = sockets.at(-1);
    socket?.open();
    socket?.receive(helloMessage([{ name: "Synthetic" }]));
    return socket;
  };
  return { store, output, lifecycle, timers, native, calls: native.calls, shown: native.shown, sockets, open, signIn: () => (token = true), signOut: () => (token = false) };
}

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

describe("PhoneOutput", () => {
  it("plays only with the service, and says why it cannot", async () => {
    const { store, output, native, calls } = rig();
    native.refuse = true;
    await store.startAudio();
    assert.equal(store.audioError, "Android did not allow it");
    assert.equal(native.sounding, false);
    native.refuse = false;
    await store.startAudio();
    assert.equal(store.audioError, null);
    assert.equal(output.running, true);
    assert.equal(store.session.audio.running, true);
    assert.deepEqual(calls, ["start"]);
  });

  it("starts the service once however often it is asked", async () => {
    const { store, calls } = rig();
    await Promise.all([store.startAudio(), store.startAudio()]);
    await store.startAudio();
    assert.deepEqual(calls, ["start"]);
  });

  it("stops the service again when the sound does not start", async () => {
    const { store, output, native, calls } = rig();
    native.failSound = true;
    await store.startAudio();
    assert.equal(store.audioError, "no sound card");
    assert.equal(output.playing, false);
    assert.deepEqual(calls, ["start", "stop: sound failed"]);
  });

  it("is silent while another app has the sound, and leaves the user's mute alone", async () => {
    const { store, output, native } = rig();
    await store.startAudio();
    store.setVolume(0.5);
    output.setInterrupted(true);
    assert.equal(native.volume, 0);
    store.setVolume(0.7);
    assert.equal(native.volume, 0);
    assert.equal(store.session.scanner.settings.muted, false);
    output.setInterrupted(false);
    assert.equal(native.volume, 0.7);
  });

  it("starts at the volume kept from the last run, zero included", () => {
    const storage = new MemoryStorage();
    const before = rig({ storage });
    before.open();
    before.store.setVolume(0);
    const after = rig({ storage });
    after.open();
    assert.equal(after.native.volume, 0);
  });

  it("starts the sound again when it stopped by itself, but not after a stop", async () => {
    const { store, output, native } = rig();
    await store.startAudio();
    native.sounding = false;
    output.revive();
    assert.equal(native.sounding, true);
    output.stop("signed out");
    output.revive();
    assert.equal(native.sounding, false);
  });

  it("is off after a stop, though the sound card fails then", async () => {
    const { store, output, native } = rig();
    await store.startAudio();
    native.setVolume = () => {
      throw new Error("released");
    };
    assert.throws(() => output.stopped(), /released/);
    assert.equal(output.playing, false);
  });

  it("gives the sound card what it asks for, and counts it", () => {
    const { output, native } = rig();
    output.pull(200);
    output.pull(200);
    assert.deepEqual(native.pushed.map((samples) => samples.length), [200, 200]);
    assert.equal(output.takePulled(), 400);
    assert.equal(output.takePulled(), 0);
  });
});

describe("Lifecycle", () => {
  it("runs the scanner while it is seen or heard", async () => {
    const { store, lifecycle, sockets, open } = rig();
    const state = () => store.status.state;
    open();
    lifecycle.setVisible(false);
    await settle();
    assert.equal(state(), "stopped");
    lifecycle.setVisible(true);
    assert.equal(sockets.length, 2);
    open();
    await store.startAudio();
    lifecycle.setVisible(false);
    assert.equal(state(), "open");
    lifecycle.serviceStopped(); // Stop on the lock screen
    await settle();
    assert.equal(state(), "stopped");
    assert.equal(sockets.length, 2);
  });

  it("saves an edit before it stops, hidden, and stays when it is seen again meanwhile", async () => {
    const { store, lifecycle, native, timers, sockets, open } = rig({ user: "user-1" });
    await settle();
    const socket = open();
    socket?.receive(eventMessage({ type: "signed_in", role: "listener" }));
    socket?.receive(eventMessage({ type: "profile", version: 0, settings: null }));
    const puts = () => (socket === undefined ? [] : sentCommands(socket)).filter(({ type }) => type === "profile_put").length;
    const avoid = (talkgroup: number) => store.act((now) => store.session.scanner.avoid(talkgroup, "always", now));

    avoid(4101);
    assert.equal(store.session.profileStatus.state, "unsaved");
    lifecycle.setVisible(false);
    lifecycle.setVisible(true);
    timers.advance(0);
    assert.equal(puts(), 1);
    socket?.receive(eventMessage({ type: "profile_saved", version: 1 }));
    await settle();
    assert.equal(store.status.state, "open", "seen again before it was saved");

    avoid(4102);
    lifecycle.setVisible(false);
    await settle();
    assert.equal(store.status.state, "open", "it waits for the save");
    assert.equal(native.held.length, 2, "with its timers kept going each time");
    timers.advance(0);
    assert.equal(puts(), 2);
    socket?.receive(eventMessage({ type: "profile_saved", version: 2 }));
    await settle();
    assert.equal(store.status.state, "stopped");
    assert.equal(sockets.length, 1);
  });

  it("takes Play and Pause as mute, and the next start is heard", async () => {
    const { store, lifecycle, shown } = rig();
    await store.startAudio();
    lifecycle.control(false);
    lifecycle.control(false);
    assert.equal(store.session.scanner.settings.muted, true);
    assert.equal(shown.at(-1)?.muted, true);
    lifecycle.control(true);
    assert.equal(store.session.scanner.settings.muted, false);
    lifecycle.control(false);
    lifecycle.serviceStopped();
    assert.equal(store.session.scanner.settings.muted, false);
    assert.equal(store.output.running, false);
  });

  it("stops at the app's own Stop, stays stopped, and ends the connection once hidden", async () => {
    const { store, lifecycle, native, calls, open } = rig();
    store.subscribe(new AutoPlay(store, () => true).changed);
    open();
    await settle();
    store.toggleMuted();
    store.stopAudio();
    await settle();
    assert.deepEqual(calls, ["start", "stop: stop button"]);
    assert.equal(store.output.running, false);
    assert.equal(native.sounding, false);
    assert.equal(store.session.scanner.settings.muted, false, "the next start is heard");
    assert.equal(store.status.state, "open", "still seen");
    lifecycle.setVisible(false); // swiped home, or away
    await settle();
    assert.equal(store.status.state, "stopped");
    lifecycle.setVisible(true);
    open();
    await settle();
    assert.deepEqual(calls, ["start", "stop: stop button"], "only the user starts it again");
    await store.startAudio();
    assert.equal(store.output.running, true);
  });

  it("opens a new connection at once on another network, and none when stopped", async () => {
    const { lifecycle, sockets, open } = rig();
    open();
    lifecycle.networkChanged();
    assert.equal(sockets.length, 2);
    assert.notEqual(sockets[0]?.closed, null);
    lifecycle.setVisible(false);
    await settle();
    lifecycle.networkChanged();
    assert.equal(sockets.length, 2);
  });

  it("stops the service when signed out, and leaves the panel alone", async () => {
    const { store, lifecycle, calls, sockets, signIn } = rig({ signedOut: true });
    await settle();
    const state = () => store.status.state;
    assert.equal(state(), "signed_out");
    lifecycle.setVisible(false); // the system browser covers the app
    lifecycle.setVisible(true);
    lifecycle.networkChanged();
    assert.equal(state(), "signed_out");
    assert.equal(sockets.length, 0);
    await store.startAudio();
    await settle();
    assert.ok(calls.includes("stop: signed out"));
    assert.equal(store.output.running, false);
    signIn();
    store.stop();
    store.start();
    await settle();
    assert.equal(sockets.length, 1);
  });
});

describe("AutoPlay", () => {
  it("starts once connected and seen, and not again after Stop", async () => {
    const { store, lifecycle, calls, open } = rig();
    let seen = false;
    const autoPlay = new AutoPlay(store, () => seen);
    store.subscribe(autoPlay.changed);
    seen = true;
    autoPlay.changed();
    assert.deepEqual(calls, [], "not connected");
    seen = false;
    const socket = open();
    assert.deepEqual(calls, [], "not seen");
    seen = true;
    autoPlay.changed();
    await settle();
    assert.deepEqual(calls, ["start"]);
    assert.equal(store.output.running, true);
    lifecycle.serviceStopped();
    autoPlay.serviceStopped("stop button");
    socket?.serverClose(1006);
    store.retryNow();
    open();
    await settle();
    assert.equal(store.status.state, "open");
    assert.deepEqual(calls, ["start"]);
  });

  it("starts again when the user opens the app they swiped away", async () => {
    const { store, lifecycle, calls, open } = rig();
    let seen = true;
    const autoPlay = new AutoPlay(store, () => seen);
    store.subscribe(autoPlay.changed);
    open();
    await settle();
    assert.deepEqual(calls, ["start"]);
    seen = false;
    lifecycle.setVisible(false);
    lifecycle.serviceStopped();
    autoPlay.serviceStopped("swiped away");
    await settle();
    assert.equal(store.status.state, "stopped");
    assert.deepEqual(calls, ["start"]);
    seen = true;
    lifecycle.setVisible(true);
    open();
    await settle();
    assert.deepEqual(calls, ["start", "start"]);
  });

  it("starts again after the next sign-in", async () => {
    const { store, calls, open, signIn, signOut } = rig({ signedOut: true });
    store.subscribe(new AutoPlay(store, () => true).changed);
    await settle();
    assert.equal(store.status.state, "signed_out");
    const enter = async () => {
      signIn();
      store.stop();
      store.start();
      await settle();
      open()?.receive(eventMessage({ type: "signed_in", role: "listener" }));
      await settle();
    };
    await enter();
    assert.deepEqual(calls, ["start"]);
    signOut();
    store.signedOut();
    await settle();
    assert.equal(store.output.running, false);
    await enter();
    assert.equal(calls.filter((call) => call === "start").length, 2);
  });
});

describe("nowPlayingText", () => {
  it("names the talkgroup, never the unit, and is sent only when it changes", async () => {
    const { store, shown, open } = rig();
    await store.startAudio();
    assert.deepEqual(shown.at(-1), { title: "Reconnecting", text: "", muted: false });
    const socket = open();
    assert.deepEqual(shown.at(-1), { title: "Waiting for calls", text: "Synthetic", muted: false });
    socket?.receive(eventMessage({
      type: "talkgroups", system: "Synthetic", part: 0, parts: 1,
      talkgroups: [{ talkgroup: 4101, alpha_tag: "Sheriff Dispatch", description: "", tag: "Law Dispatch", category: "Sheriff", mode: "D" }],
    }));
    socket?.receive(eventMessage({ type: "call_start", call_id: 1, system: "Synthetic", talkgroup: 4101, source: UNIT, frequency_hz: 851_012_500, slot: null, timestamp_ms: Date.now() }));
    store.act((now) => store.session.scanner.listen(1, now));
    assert.equal(shown.at(-1)?.title, "Sheriff Dispatch");
    assert.match(shown.at(-1)?.text ?? "", /Law Dispatch/);
    const count = shown.length;
    store.setVolume(0.3);
    assert.equal(shown.length, count);
    assert.equal(JSON.stringify(shown).includes(String(UNIT)), false);
    socket?.serverClose(1006);
    assert.deepEqual(shown.at(-1), { title: "Reconnecting", text: "Synthetic", muted: false });
  });
});
