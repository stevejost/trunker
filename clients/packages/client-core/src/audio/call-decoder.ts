// One call's Opus decoder over its life (#252). Creating a decoder is
// asynchronous (the WASM module loads on first use), so packets that come
// first wait in order. At call end the decoder flushes, so a WebCodecs
// decoder's last samples still arrive, and then closes.

import type { OpusCallDecoder } from "./opus-types.ts";

/** A call's decoder: packets in, samples out through the `onPcm` it was created with. */
export class CallDecoder {
  #decoder: OpusCallDecoder | null = null;
  /** Packets that came before the decoder was ready. */
  #pending: Uint8Array[] = [];
  #failed = false;
  #ending = false;
  #closed = false;
  readonly #ready: Promise<void>;
  #drained: Promise<void> | null = null;

  /** `decoder` resolves to the call's decoder; a rejection drops the call's audio. */
  constructor(decoder: Promise<OpusCallDecoder>, onFailure: (error: Error) => void) {
    this.#ready = decoder.then(
      (ready) => this.#start(ready),
      (error: unknown) => {
        this.#failed = true;
        this.#pending = [];
        onFailure(error instanceof Error ? error : new Error(String(error)));
      },
    );
  }

  #start(decoder: OpusCallDecoder): void {
    if (this.#closed) {
      decoder.close();
      return;
    }
    this.#decoder = decoder;
    const pending = this.#pending;
    this.#pending = [];
    for (const packet of pending) decoder.decode(packet);
  }

  /** Decode one packet, in call order; ignored once the call is ending. */
  decode(packet: Uint8Array): void {
    if (this.#ending || this.#failed) return;
    if (this.#decoder !== null) this.#decoder.decode(packet);
    else this.#pending.push(packet);
  }

  /** The call ended: resolves once every packet's samples are out and the decoder is closed. */
  end(): Promise<void> {
    this.#ending = true;
    this.#drained ??= this.#ready.then(() => this.#flushAndClose());
    return this.#drained;
  }

  async #flushAndClose(): Promise<void> {
    const decoder = this.#decoder;
    if (decoder === null || this.#closed) return;
    try {
      await decoder.flush();
    } catch {
      // A decoder that failed has reported it through onError; nothing more comes.
    } finally {
      this.close();
    }
  }

  /** Close now, dropping anything not yet decoded. */
  close(): void {
    this.#ending = true;
    this.#closed = true;
    this.#pending = [];
    this.#decoder?.close();
  }
}
