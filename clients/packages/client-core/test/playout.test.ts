// Playout without Web Audio, ported test for test from
// crates/p25/web/test/audio.test.mjs (#252).

import assert from "node:assert/strict";
import { test } from "node:test";

import { FADE_SAMPLES, MAX_QUEUED_SAMPLES, Mixer8k, PREBUFFER_SAMPLES, Resampler, Stream } from "../src/index.ts";

const BLOCK = 160;

/** A 20 ms block of a continuous 300 Hz sine, block index `n`. */
function sineBlock(n: number, amplitude = 0.5): Float32Array {
  const out = new Float32Array(BLOCK);
  for (let i = 0; i < BLOCK; i += 1) out[i] = amplitude * Math.sin((2 * Math.PI * 300 * (n * BLOCK + i)) / 8000);
  return out;
}

/** Sample `i` of `values`; NaN past the end, so a comparison with it fails. */
function at(values: ArrayLike<number>, i: number): number {
  return values[i] ?? Number.NaN;
}

function renderAll(mixer: Mixer8k, total: number, size: number): number[] {
  const out: number[] = [];
  for (let done = 0; done < total; done += size) {
    const buf = new Float32Array(size);
    mixer.render(buf);
    out.push(...buf);
  }
  return out;
}

test("a call starts only when 120 ms stays queued after the render takes its share", () => {
  const stream = new Stream(1);
  const mixer = new Mixer8k();
  mixer.add(stream);
  assert.equal(PREBUFFER_SAMPLES, 960);
  for (let n = 0; n < 9; n += 1) stream.push(sineBlock(n)); // 1440 < 960 + 512
  assert.ok(renderAll(mixer, 512, 512).every((v) => v === 0));
  stream.push(sineBlock(9)); // 1600 >= 1472
  assert.ok(renderAll(mixer, 512, 512).some((v) => v !== 0));
  assert.ok(stream.queued >= PREBUFFER_SAMPLES, "the jitter buffer is still full");
});

test("blocks come out as one continuous waveform across render boundaries", () => {
  const stream = new Stream(1);
  const mixer = new Mixer8k();
  mixer.add(stream);
  const blocks = 30; // 600 ms: within the latency cap, so nothing is dropped
  for (let n = 0; n < blocks; n += 1) stream.push(sineBlock(n));
  stream.finish();
  const out = renderAll(mixer, blocks * BLOCK + 1024, 512);
  const expected: number[] = [];
  for (let n = 0; n < blocks; n += 1) expected.push(...sineBlock(n));
  // After the fade-in the output is exactly the input, sample for sample.
  for (let i = FADE_SAMPLES; i < expected.length; i += 1) {
    assert.ok(Math.abs(at(out, i) - at(expected, i)) < 1e-6, `sample ${i}`);
  }
  assert.ok(Math.abs(at(out, 0)) < 1e-6, "fades in from zero");
});

test("an underrun fades to zero instead of jumping, then buffers again", () => {
  const stream = new Stream(1);
  const mixer = new Mixer8k();
  mixer.add(stream);
  const constant = () => new Float32Array(BLOCK).fill(0.5);
  for (let n = 0; n < 13; n += 1) stream.push(constant()); // 2080 samples, then nothing
  const out = renderAll(mixer, 3072, 1024);
  const end = 2080;
  assert.ok(Math.abs(at(out, end - 1) - 0.5) < 1e-6);
  const tail = out.slice(end - 1, end + FADE_SAMPLES);
  for (let i = 1; i < tail.length; i += 1) assert.ok(at(tail, i) <= at(tail, i - 1) + 1e-9, "monotone fade");
  assert.ok(Math.abs(at(out, end + FADE_SAMPLES - 1)) < 1e-6, "reaches zero");
  assert.equal(stream.playing, false);
});

test("a cut fades out over 2 ms, and the next stream fades in after it", () => {
  const mixer = new Mixer8k();
  const first = new Stream(1, 0);
  first.push(new Float32Array(1000).fill(0.8));
  mixer.add(first);
  const a = new Float32Array(100);
  mixer.render(a);
  assert.ok(Math.abs(at(a, 99) - 0.8) < 1e-6);
  mixer.cut();
  const second = new Stream(2, 0);
  second.push(new Float32Array(1000).fill(-0.8));
  mixer.add(second);
  const b = new Float32Array(100);
  mixer.render(b);
  for (let i = 0; i < FADE_SAMPLES; i += 1) assert.ok(at(b, i) >= 0 && at(b, i) < 0.8, `fade-out ${i}`);
  for (let i = 1; i < b.length; i += 1) assert.ok(Math.abs(at(b, i) - at(b, i - 1)) <= 0.8 / FADE_SAMPLES + 1e-6, `no jump at ${i}`);
});

test("a finished call plays out, then the next call follows it", () => {
  const mixer = new Mixer8k();
  const first = new Stream(1);
  for (let n = 0; n < 3; n += 1) first.push(new Float32Array(BLOCK).fill(0.25));
  first.finish(); // shorter than the prebuffer: plays anyway because it ended
  mixer.add(first);
  const second = new Stream(2);
  for (let n = 0; n < 20; n += 1) second.push(new Float32Array(BLOCK).fill(0.25));
  mixer.add(second);
  const out = renderAll(mixer, 2048, 2048);
  const nonzero = out.filter((v) => v !== 0).length;
  assert.ok(nonzero >= 3 * BLOCK + 1000, `both calls played (${nonzero})`);
  assert.deepEqual(mixer.streams.map((x) => x.id), [2], "the ended call is gone; the live one waits for more");
});

test("removing a stream that is not sounding leaves the sounding one alone", () => {
  const mixer = new Mixer8k();
  const playing = new Stream(1, 0);
  playing.push(new Float32Array(400).fill(0.3));
  mixer.add(playing);
  mixer.add(new Stream(2));
  mixer.remove(2);
  const out = new Float32Array(200);
  mixer.render(out);
  assert.ok(out.slice(FADE_SAMPLES).every((v) => Math.abs(v - 0.3) < 1e-6));
});

test("the fallback resampler keeps its phase across render calls", () => {
  const mixer = new Mixer8k();
  const stream = new Stream(1, 0);
  for (let n = 0; n < 50; n += 1) stream.push(sineBlock(n, 0.5));
  stream.finish();
  mixer.add(stream);
  const resampler = new Resampler(mixer, 48000);
  const out: number[] = [];
  for (let k = 0; k < 20; k += 1) {
    const buf = new Float32Array(441); // odd size, so render edges fall anywhere
    resampler.render(buf);
    out.push(...buf);
  }
  // A 300 Hz sine at 48 kHz moves at most 2*pi*300/48000*0.5 per sample.
  const maxStep = ((2 * Math.PI * 300) / 8000) * 0.5 / 6 + 1e-3;
  for (let i = 200; i < out.length; i += 1) {
    assert.ok(Math.abs(at(out, i) - at(out, i - 1)) <= maxStep, `step at ${i}`);
  }
});

test("handing over from an ended call to a buffered one fades out first", () => {
  const mixer = new Mixer8k();
  const first = new Stream(1, 0);
  first.push(new Float32Array(300).fill(0.5));
  first.finish();
  mixer.add(first);
  const second = new Stream(2, 0);
  second.push(new Float32Array(2000).fill(0.5));
  mixer.add(second);
  const out = renderAll(mixer, 1024, 512);
  for (let i = 1; i < out.length; i += 1) {
    assert.ok(Math.abs(at(out, i) - at(out, i - 1)) <= 0.5 / FADE_SAMPLES + 1e-6, `no step at ${i}`);
  }
});

test("a cut during a fade continues the fade instead of jumping back up", () => {
  const mixer = new Mixer8k();
  const stream = new Stream(1, 0);
  stream.push(new Float32Array(100).fill(0.8));
  mixer.add(stream);
  const a = new Float32Array(100 + FADE_SAMPLES / 2); // the fade spans the render edge
  mixer.render(a);
  const before = at(a, a.length - 1);
  mixer.cut();
  const b = new Float32Array(FADE_SAMPLES * 2);
  mixer.render(b);
  assert.ok(at(b, 0) <= before + 1e-6, `fade went up: ${before} -> ${at(b, 0)}`);
  assert.ok(Math.abs(at(b, b.length - 1)) < 1e-6);
});

test("a burst faster than real time does not grow latency without bound", () => {
  const stream = new Stream(1);
  for (let n = 0; n < 500; n += 1) stream.push(sineBlock(n)); // 10 s arriving at once
  assert.ok(stream.queued <= MAX_QUEUED_SAMPLES, `queued ${stream.queued}`);
  assert.ok(stream.queued > MAX_QUEUED_SAMPLES - BLOCK);
});
