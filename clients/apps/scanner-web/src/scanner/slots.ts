// Where each active call sits in Active now. A call keeps its place from
// start to end, and nothing moves when another call starts, plays or ends.

import type { ScannerCall } from "@trunker/client-core";

/** How long an ended call's card stays before its place is free, in ms. */
export const ENDED_CARD_MS = 3_000;

/** One place in the list: its latest call, and when that call was seen to end (epoch ms), or null while it is active. */
export type Slot = { call: ScannerCall; endedAt: number | null };

/** Whether the slot's call ended long enough ago that its place shows empty and can be taken. */
export function isFree(slot: Slot, now: number): boolean {
  return slot.endedAt !== null && now - slot.endedAt >= ENDED_CARD_MS;
}

/** The active emergencies, by call key, and the last of them that `shown` lacks. */
export function emergencies(slots: readonly Slot[], shown: ReadonlySet<string>): { active: Set<string>; unshown: string | null } {
  const keys = slots.filter((slot) => slot.endedAt === null && slot.call.emergency).map((slot) => slot.call.key);
  return { active: new Set(keys), unshown: keys.findLast((key) => !shown.has(key)) ?? null };
}

/** The places of Active now, top to bottom. */
export class CallSlots {
  #slots: Slot[] = [];

  /** The places, for rendering. */
  get slots(): readonly Slot[] {
    return this.#slots;
  }

  /**
   * Follow the active calls: known calls stay put, ended ones are marked,
   * and new ones take the first free place or a new one at the end. A
   * reconnect's replay puts a call back in its place. Free places at the
   * end are dropped, which moves nothing.
   */
  update(calls: readonly ScannerCall[], now: number): void {
    const active = new Map(calls.map((call) => [call.key, call]));
    for (const slot of this.#slots) {
      const call = active.get(slot.call.key);
      if (call !== undefined) {
        slot.call = call;
        slot.endedAt = null;
        active.delete(call.key);
      } else {
        slot.endedAt ??= now;
      }
    }
    for (const call of active.values()) {
      const free = this.#slots.find((slot) => isFree(slot, now));
      if (free === undefined) {
        this.#slots.push({ call, endedAt: null });
      } else {
        free.call = call;
        free.endedAt = null;
      }
    }
    while (this.#slots.length > 0 && isFree(this.#slots[this.#slots.length - 1]!, now)) this.#slots.pop();
  }
}
