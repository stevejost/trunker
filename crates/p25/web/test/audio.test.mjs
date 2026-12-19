// Unit tests for audio.js's stream logic (no Web Audio needed).
// Run: node --test crates/p25/web/test/

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { FADE_SAMPLES, Mixer8k, PREBUFFER_SAMPLES, Resampler, Stream } from '../audio.js';

const BLOCK = 160;

/** A 20 ms block of a continuous 300 Hz sine, block index `n`. */
function sineBlock(n, amplitude = 0.5) {
  const out = new Float32Array(BLOCK);
  for (let i = 0; i < BLOCK; i += 1) out[i] = amplitude * Math.sin((2 * Math.PI * 300 * (n * BLOCK + i)) / 8000);
  return out;
}

function renderAll(mixer, total, size) {
  const out = [];
  for (let done = 0; done < total; done += size) {
    const buf = new Float32Array(size);
    mixer.render(buf);
    out.push(...buf);
  }
  return out;
}

test('nothing plays until the jitter buffer holds 120 ms', () => {
  const stream = new Stream(1);
  const mixer = new Mixer8k();
  mixer.add(stream);
  for (let n = 0; n < 5; n += 1) stream.push(sineBlock(n));
  assert.equal(PREBUFFER_SAMPLES, 960);
  assert.ok(renderAll(mixer, 512, 512).every((v) => v === 0));
  stream.push(sineBlock(5));
  assert.ok(renderAll(mixer, 512, 512).some((v) => v !== 0));
});

test('blocks come out as one continuous waveform across render boundaries', () => {
  const stream = new Stream(1);
  const mixer = new Mixer8k();
  mixer.add(stream);
  const blocks = 40;
  for (let n = 0; n < blocks; n += 1) stream.push(sineBlock(n));
  stream.finish();
  const out = renderAll(mixer, blocks * BLOCK + 1024, 512);
  const expected = [];
  for (let n = 0; n < blocks; n += 1) expected.push(...sineBlock(n));
  // After the fade-in the output is exactly the input, sample for sample.
  for (let i = FADE_SAMPLES; i < expected.length; i += 1) {
    assert.ok(Math.abs(out[i] - expected[i]) < 1e-6, `sample ${i}`);
  }
  assert.ok(Math.abs(out[0]) < 1e-6, 'fades in from zero');
});

test('an underrun fades to zero instead of jumping, then buffers again', () => {
  const stream = new Stream(1);
  const mixer = new Mixer8k();
  mixer.add(stream);
  const constant = () => new Float32Array(BLOCK).fill(0.5);
  for (let n = 0; n < 6; n += 1) stream.push(constant());
  const out = renderAll(mixer, 1024, 1024);
  const tail = out.slice(960, 960 + FADE_SAMPLES + 1);
  for (let i = 1; i < tail.length; i += 1) assert.ok(tail[i] <= tail[i - 1] + 1e-9, 'monotone fade');
  assert.ok(Math.abs(out[960 + FADE_SAMPLES]) < 1e-6, 'reaches zero');
  assert.ok(Math.abs(out[959] - 0.5) < 1e-6);
  assert.equal(stream.playing, false);
});

test('a cut fades out over 2 ms, and the next stream fades in after it', () => {
  const mixer = new Mixer8k();
  const first = new Stream(1, 0);
  first.push(new Float32Array(1000).fill(0.8));
  mixer.add(first);
  const a = new Float32Array(100);
  mixer.render(a);
  assert.ok(Math.abs(a[99] - 0.8) < 1e-6);
  mixer.cut();
  const second = new Stream(2, 0);
  second.push(new Float32Array(1000).fill(-0.8));
  mixer.add(second);
  const b = new Float32Array(100);
  mixer.render(b);
  for (let i = 0; i < FADE_SAMPLES; i += 1) assert.ok(b[i] >= 0 && b[i] < 0.8, `fade-out ${i}`);
  for (let i = 1; i < b.length; i += 1) assert.ok(Math.abs(b[i] - b[i - 1]) <= 0.8 / FADE_SAMPLES + 1e-6, `no jump at ${i}`);
});

test('a finished call plays out, then the next call follows it', () => {
  const mixer = new Mixer8k();
  const first = new Stream(1);
  for (let n = 0; n < 3; n += 1) first.push(new Float32Array(BLOCK).fill(0.25));
  first.finish(); // shorter than the prebuffer: plays anyway because it ended
  mixer.add(first);
  const second = new Stream(2);
  for (let n = 0; n < 6; n += 1) second.push(new Float32Array(BLOCK).fill(0.25));
  mixer.add(second);
  const out = renderAll(mixer, 2048, 2048);
  const nonzero = out.filter((v) => v !== 0).length;
  assert.ok(nonzero >= 9 * BLOCK - 2 * FADE_SAMPLES, `both calls played (${nonzero})`);
  assert.deepEqual(mixer.streams.map((x) => x.id), [2], 'the ended call is gone; the live one waits for more');
});

test('removing a stream that is not sounding leaves the sounding one alone', () => {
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

test('the fallback resampler keeps its phase across render calls', () => {
  const mixer = new Mixer8k();
  const stream = new Stream(1, 0);
  for (let n = 0; n < 50; n += 1) stream.push(sineBlock(n, 0.5));
  stream.finish();
  mixer.add(stream);
  const resampler = new Resampler(mixer, 48000);
  const out = [];
  for (let k = 0; k < 20; k += 1) {
    const buf = new Float32Array(441); // odd size, so render edges fall anywhere
    resampler.render(buf);
    out.push(...buf);
  }
  // A 300 Hz sine at 48 kHz moves at most 2*pi*300/48000*0.5 per sample.
  const maxStep = ((2 * Math.PI * 300) / 8000) * 0.5 / 6 + 1e-3;
  for (let i = 200; i < out.length; i += 1) {
    assert.ok(Math.abs(out[i] - out[i - 1]) <= maxStep, `step at ${i}`);
  }
});
