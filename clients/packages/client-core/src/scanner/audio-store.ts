// Recent audio kept for Replay, ported from scanner.js (#252). It holds
// decoded PCM: one 20 ms block of 8 kHz Float32 samples per Opus packet.

import { AUDIO_FRAME_MS } from "@trunker/protocol";

/** Replay memory cap: about 10 minutes of audio across all calls, in blocks. */
export const REPLAY_CAP_BLOCKS = (10 * 60 * 1000) / AUDIO_FRAME_MS;

type Entry = { talkgroup: number; blocks: Float32Array[] };

/** Recent audio by call key, capped in blocks; the oldest go first. */
export class AudioStore {
  readonly capBlocks: number;
  total = 0;
  readonly entries = new Map<string, Entry>();

  constructor(capBlocks: number = REPLAY_CAP_BLOCKS) {
    this.capBlocks = capBlocks;
  }

  /** Keep one block of call `key` on `talkgroup`. */
  add(key: string, talkgroup: number, block: Float32Array): void {
    let entry = this.entries.get(key);
    if (!entry) {
      entry = { talkgroup, blocks: [] };
      this.entries.set(key, entry);
    }
    entry.blocks.push(block);
    this.total += 1;
    while (this.total > this.capBlocks) this.dropOldest();
  }

  dropOldest(): void {
    const oldest = this.entries.entries().next().value;
    if (oldest === undefined) return;
    const [key, entry] = oldest;
    entry.blocks.shift();
    this.total -= 1;
    if (entry.blocks.length === 0) this.entries.delete(key);
  }

  /** Whether any audio of a call (by key) is stored. */
  has(key: string): boolean {
    return this.entries.has(key);
  }

  /** Stored blocks of one call (by key). */
  forCall(key: string): Float32Array[] {
    return [...(this.entries.get(key)?.blocks ?? [])];
  }

  /** The last `count` blocks heard on a talkgroup, oldest first. */
  lastOfTalkgroup(talkgroup: number, count: number): Float32Array[] {
    const picked: Float32Array[] = [];
    for (const entry of [...this.entries.values()].reverse()) {
      if (entry.talkgroup !== talkgroup) continue;
      for (let i = entry.blocks.length - 1; i >= 0 && picked.length < count; i -= 1) {
        const block = entry.blocks[i];
        if (block !== undefined) picked.push(block);
      }
      if (picked.length >= count) break;
    }
    return picked.reverse();
  }

  clear(): void {
    this.entries.clear();
    this.total = 0;
  }
}
