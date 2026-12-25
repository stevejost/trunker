// The Library's unsaved edits (#255): nothing the user edits there plays
// until they save. A draft is a whole library beside the scanner's, so an
// edit is the same pure function either way. Saving merges it into the
// scanner's as two devices' edits are (#260): lists turned on meanwhile,
// and edits from the user's other devices, stay. No React and no DOM.

import { mergeLibraries, sameLibrary } from "@trunker/client-core";
import type { Library, Renumbered } from "@trunker/client-core";

export type LibraryDraft = {
  /** The scanner's library when the draft began. */
  base: Library;
  library: Library;
  /** Never listen, by talkgroup, where the user changed it: it is an avoid, not part of the library. */
  never: ReadonlyMap<number, boolean>;
  /** Ids of `base` that the scanner's library has under new ones by now. */
  renamed: Renumbered;
};

export function newDraft(library: Library): LibraryDraft {
  return { base: library, library, never: new Map(), renamed: new Map() };
}

/** `draft` after an edit. */
export function editDraft(draft: LibraryDraft, edit: (library: Library) => Library): LibraryDraft {
  const library = edit(draft.library);
  // Never hand out an id twice, not even after an import.
  return { ...draft, library: { ...library, nextId: Math.max(library.nextId, draft.library.nextId) } };
}

/** `draft` with a talkgroup on Never listen, or off it; `now` is what the scanner has. */
export function draftNever(draft: LibraryDraft, talkgroup: number, never: boolean, now: boolean): LibraryDraft {
  const changed = new Map(draft.never);
  if (never === now) changed.delete(talkgroup);
  else changed.set(talkgroup, never);
  return { ...draft, never: changed };
}

/** Whether there is nothing to save: every edit was undone by hand. */
export function isUnchanged(draft: LibraryDraft): boolean {
  return draft.never.size === 0 && sameLibrary(draft.base, draft.library);
}

/** The scanner's library got new ids for some of its lists and departments. */
export function renameInDraft(draft: LibraryDraft, ids: Renumbered): LibraryDraft {
  const renamed = new Map([...draft.renamed].map(([from, to]) => [from, ids.get(to) ?? to]));
  const known = new Set([...draft.base.departments, ...draft.base.lists].map(({ id }) => id));
  for (const [from, to] of ids) if (known.has(from) && !renamed.has(from)) renamed.set(from, to);
  return { ...draft, renamed };
}

/** The scanner's library, `current`, with the draft's edits; and the ids that changed on the way. */
export function mergeDraft(draft: LibraryDraft, current: Library): { library: Library; renumbered: Renumbered } {
  return mergeLibraries(draft.base, draft.library, current, draft.renamed);
}
