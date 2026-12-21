// Integer-factor decimation to the wire's 8 kHz, for decoders that will
// not output 8 kHz themselves: Chromium's WebCodecs Opus decoder always
// outputs 48 kHz, whatever sample rate it is configured with (measured,
// #249). One stateful filter runs across packets, so packet edges stay
// continuous.

/** Filter taps per output sample: the filter is this many times the factor long. */
const TAPS_PER_PHASE = 30;

/** Lowpass corner in hertz, between voice's 3.4 kHz and the 4.4 kHz that aliases onto it. */
const CUTOFF_HZ = 3_900;

/** Kaiser window β for about 60 dB of stopband attenuation. */
const KAISER_BETA = 5.65;

/** Zeroth-order modified Bessel function of the first kind, by its power series. */
function besselI0(x: number): number {
  let sum = 1;
  let term = 1;
  for (let k = 1; k < 50 && term > 1e-12 * sum; k += 1) {
    term *= (x / (2 * k)) ** 2;
    sum += term;
  }
  return sum;
}

/**
 * A Kaiser-windowed sinc lowpass with `length` taps and corner `cutoff`
 * (a fraction of the input sample rate), scaled to unity gain at DC.
 */
export function lowpassTaps(length: number, cutoff: number): Float32Array {
  const taps = new Float64Array(length);
  const middle = (length - 1) / 2;
  let sum = 0;
  for (let n = 0; n < length; n += 1) {
    const offset = n - middle;
    const sinc = offset === 0 ? 2 * cutoff : Math.sin(2 * Math.PI * cutoff * offset) / (Math.PI * offset);
    const ratio = offset / middle;
    const window = besselI0(KAISER_BETA * Math.sqrt(1 - ratio * ratio)) / besselI0(KAISER_BETA);
    taps[n] = sinc * window;
    sum += sinc * window;
  }
  return Float32Array.from(taps, (tap) => tap / sum);
}

/** Lowpass and keep every `factor`-th sample, carrying state between blocks. */
export class Decimator {
  /** Input samples per output sample. */
  readonly factor: number;
  readonly #taps: Float32Array;
  /** The last `taps − 1` input samples, oldest first. */
  #history: Float32Array;
  /** Index in the next block of the input sample the next output is aligned with. */
  #phase = 0;

  /** Decimate from `inputRateHz` to `outputRateHz`; the ratio must be a whole number. */
  constructor(inputRateHz: number, outputRateHz: number) {
    const factor = inputRateHz / outputRateHz;
    if (!Number.isInteger(factor) || factor < 1) {
      throw new RangeError(`cannot decimate ${inputRateHz} Hz to ${outputRateHz} Hz: not a whole factor`);
    }
    this.factor = factor;
    this.#taps = factor === 1 ? Float32Array.of(1) : lowpassTaps(TAPS_PER_PHASE * factor, CUTOFF_HZ / inputRateHz);
    this.#history = new Float32Array(this.#taps.length - 1);
  }

  /** Filter one block and return its share of output samples (block length ÷ factor when blocks are whole multiples). */
  process(input: Float32Array): Float32Array {
    if (this.factor === 1) return input.slice();
    const held = this.#history.length;
    const work = new Float32Array(held + input.length);
    work.set(this.#history);
    work.set(input, held);
    const count = Math.max(0, Math.ceil((input.length - this.#phase) / this.factor));
    const output = new Float32Array(count);
    const taps = this.#taps;
    for (let k = 0; k < count; k += 1) {
      const newest = held + this.#phase + k * this.factor;
      let sum = 0;
      for (let t = 0; t < taps.length; t += 1) sum += (taps[t] ?? 0) * (work[newest - t] ?? 0);
      output[k] = sum;
    }
    this.#phase += count * this.factor - input.length;
    this.#history = work.slice(work.length - held);
    return output;
  }
}
