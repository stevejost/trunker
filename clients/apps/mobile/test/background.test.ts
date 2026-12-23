// Playing in the background: sound only with the media service, silence
// while another app has the sound, when the scanner runs, and what the
// lock screen says. Synthetic talkgroups and unit IDs only.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";
import { PeakHold } from "@trunker/scanner-web/audio/pull.ts";
import { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { FakeSocket, FakeTimers, eventMessage, helloMessage, sentCommands } from "../../../packages/client-core/test/fakes.ts";
import { BackgroundOutput, CountingSource } from "../src/background-output.ts";
import type { SoundOutput } from "../src/background-output.ts";
import { Lifecycle, nowPlayingText, playWhenConnected } from "../src/lifecycle.ts";
import type { NowPlaying, StopReason } from "../src/native.ts";

const UNIT = 7_654_321;

/** A sound card that starts when told. */
class FakeSound implements SoundOutput {
  running = false;
  readonly peaks = new PeakHold();
  gain = -1;
  fail = false;
  get state() {
    return this.running ? "running" : "suspended";
  }
  async start(): Promise<void> {
    if (this.fail) throw new Error("no sound card");
    this.running = true;
  }
  async stop(): Promise<void> {
    this.running = false;
  }
  setGain(volume: number, muted: boolean): void {
    this.gain = muted ? 0 : volume;
  }
}

function rig(options: { signedOut?: boolean; user?: string } = {}) {
  const calls: string[] = [];
  const shown: NowPlaying[] = [];
  const service = {
    refuse: false,
    startPlayback: async (now: NowPlaying) => {
      if (service.refuse) throw new Error("Android did not allow it");
      calls.push("start");
      shown.push(now);
    },
    stopPlayback: async ({ why }: { why: StopReason }) => void calls.push(`stop: ${why}`),
    updatePlayback: async (now: NowPlaying) => void shown.push(now),
  };
  const sockets: FakeSocket[] = [];
  const sound = new FakeSound();
  const timers = new FakeTimers();
  let token = !options.signedOut;
  const subject = options.user === undefined ? {} : { subject: options.user };
  const store = new ScannerStore({
    url: "wss://scanner.example/wire",
    storage: new MemoryStorage(),
    output: (made) => new BackgroundOutput({
      source: new CountingSource(made.session.audio),
      sound,
      service,
      nowPlaying: () => nowPlayingText(made),
      onChange: () => made.outputChanged(),
    }),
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
  const output = store.output as BackgroundOutput;
  store.start();
  const lifecycle = new Lifecycle(store, output, service);
  store.subscribe(() => lifecycle.changed());
  const open = () => {
    const socket = sockets.at(-1);
    socket?.open();
    socket?.receive(helloMessage([{ name: "Synthetic" }]));
    return socket;
  };
  return { store, output, lifecycle, timers, sound, service, calls, shown, sockets, open, signIn: () => (token = true), signOut: () => (token = false) };
}

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

describe("BackgroundOutput", () => {
  it("plays only with the service, and says why it cannot", async () => {
    const { store, output, sound, service, calls } = rig();
    service.refuse = true;
    await store.startAudio();
    assert.equal(store.audioError, "Android did not allow it");
    assert.equal(sound.running, false);
    service.refuse = false;
    await store.startAudio();
    assert.equal(store.audioError, null);
    assert.equal(output.running, true);
    assert.equal(store.session.audio.running, true);
    assert.deepEqual(calls, ["start"]);
  });

  it("stops the service again when the sound does not start", async () => {
    const { store, output, sound, calls } = rig();
    sound.fail = true;
    await store.startAudio();
    assert.equal(store.audioError, "no sound card");
    assert.equal(output.playing, false);
    assert.deepEqual(calls, ["start", "stop: sound failed"]);
  });

  it("is silent while another app has the sound, and leaves the user's mute alone", async () => {
    const { store, output, sound } = rig();
    await store.startAudio();
    store.setVolume(0.5);
    output.setInterrupted(true);
    assert.equal(sound.gain, 0);
    store.setVolume(0.7);
    assert.equal(sound.gain, 0);
    assert.equal(store.session.scanner.settings.muted, false);
    output.setInterrupted(false);
    assert.equal(sound.gain, 0.7);
  });

  it("leaves a sound that an interruption stopped alone until the interruption ends", async () => {
    const { store, output, sound } = rig();
    await store.startAudio();
    output.setInterrupted(true);
    sound.running = false; // as iOS does
    await output.revive();
    assert.equal(sound.running, false);
    output.setInterrupted(false);
    assert.equal(sound.running, true);
  });

  it("starts the sound again when it stopped by itself, but not after a stop", async () => {
    const { store, output, sound } = rig();
    await store.startAudio();
    sound.running = false;
    await output.revive();
    assert.equal(sound.running, true);
    await output.stop("signed out");
    await output.revive();
    assert.equal(sound.running, false);
  });
});

describe("CountingSource", () => {
  it("counts what is pulled since the last look", () => {
    const source = new CountingSource({ render: (out) => out.fill(0.5) });
    const out = new Float32Array(200);
    source.render(out);
    source.render(out);
    assert.equal(out[0], 0.5);
    assert.equal(source.take(), 400);
    assert.equal(source.take(), 0);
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
    await lifecycle.serviceStopped(); // Stop on the lock screen
    await settle();
    assert.equal(state(), "stopped");
    assert.equal(sockets.length, 2);
  });

  it("saves an edit before it stops, hidden, and stays when it is seen again meanwhile", async () => {
    const { store, lifecycle, timers, sockets, open } = rig({ user: "user-1" });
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
    lifecycle.control("pause");
    lifecycle.control("pause");
    assert.equal(store.session.scanner.settings.muted, true);
    assert.equal(shown.at(-1)?.muted, true);
    lifecycle.control("play");
    assert.equal(store.session.scanner.settings.muted, false);
    lifecycle.control("pause");
    await lifecycle.serviceStopped();
    assert.equal(store.session.scanner.settings.muted, false);
    assert.equal(store.output.running, false);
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

describe("playWhenConnected", () => {
  it("starts once connected and seen, and not again after Stop", async () => {
    const { store, lifecycle, calls, open } = rig();
    let seen = false;
    const play = playWhenConnected(store, () => seen);
    store.subscribe(play);
    seen = true;
    play();
    assert.deepEqual(calls, [], "not connected");
    seen = false;
    const socket = open();
    assert.deepEqual(calls, [], "not seen");
    seen = true;
    play();
    await settle();
    assert.deepEqual(calls, ["start"]);
    assert.equal(store.output.running, true);
    await lifecycle.serviceStopped();
    socket?.serverClose(1006);
    store.retryNow();
    open();
    await settle();
    assert.equal(store.status.state, "open");
    assert.deepEqual(calls, ["start"]);
  });

  it("starts again after the next sign-in", async () => {
    const { store, calls, open, signIn, signOut } = rig({ signedOut: true });
    store.subscribe(playWhenConnected(store, () => true));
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
