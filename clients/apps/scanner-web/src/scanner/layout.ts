// Which panels are collapsed, kept in the platform's storage. A matter of
// this screen, not of the system, so one key serves every system.

import type { KeyValueStorage } from "@trunker/client-core";

/** The storage key of the layout. */
export const LAYOUT_KEY = "trunker.layout.v1";

/** What can be collapsed: each panel, and the left column as a whole ("side"). */
export const SECTIONS = ["side", "lists", "priority", "avoided", "timing", "recent", "active"] as const;
export type Section = (typeof SECTIONS)[number];

/** Collapsed until the user opens it: the timings are rarely changed. */
const COLLAPSED_AT_FIRST: readonly Section[] = ["timing"];

/** The collapsed sections `text` holds; the defaults when it is missing or broken. */
export function parseLayout(text: string | null): Set<Section> {
  try {
    const saved: unknown = JSON.parse(text ?? "null");
    if (Array.isArray(saved)) return new Set(SECTIONS.filter((section) => saved.includes(section)));
  } catch {
    // Not JSON: the defaults.
  }
  return new Set(COLLAPSED_AT_FIRST);
}

/** The collapsed sections, loaded once and saved on every change. */
export class Layout {
  readonly #storage: KeyValueStorage;
  readonly #collapsed: Set<Section>;

  constructor(storage: KeyValueStorage) {
    this.#storage = storage;
    let text: string | null = null;
    try {
      text = storage.get(LAYOUT_KEY);
    } catch {
      // Storage blocked: the defaults.
    }
    this.#collapsed = parseLayout(text);
  }

  isOpen(section: Section): boolean {
    return !this.#collapsed.has(section);
  }

  setOpen(section: Section, open: boolean): void {
    if (open) this.#collapsed.delete(section);
    else this.#collapsed.add(section);
    try {
      this.#storage.set(LAYOUT_KEY, JSON.stringify([...this.#collapsed]));
    } catch {
      // Storage full or blocked: the choice lasts for this visit.
    }
  }
}
