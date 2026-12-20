// The voice frame strip and class shares: the decoder's own frame classes
// (signal feed §3.4), one colour each.

import type { FrameCell, FrameCounts } from "@trunker/protocol";

/** One frame class: its label and colour (the board's where it has one). */
export type FrameClass = { cell: FrameCell; label: string; colour: string };

/** Every class, in the order of the legend. */
export const FRAME_CLASSES: readonly FrameClass[] = [
  { cell: "clean", label: "Clean", colour: "#166534" },
  { cell: "corrected", label: "Corrected", colour: "#65A30D" },
  { cell: "repeated", label: "Repeated", colour: "#FBBF24" },
  { cell: "muted", label: "Muted", colour: "#EA580C" },
  { cell: "lost", label: "Lost", colour: "#DC2626" },
  { cell: "fill", label: "Fill", colour: "#52525B" },
  { cell: "silence", label: "Silence", colour: "#3F3F46" },
  { cell: "source_erasure", label: "Source erasure", colour: "#A1A1AA" },
  { cell: "encrypted", label: "Encrypted", colour: "#7C3AED" },
];

/** A cell newer than this package (a later engine) reads as unknown. */
export const UNKNOWN_CELL_COLOUR = "#27272A";

const CLASS_OF = new Map(FRAME_CLASSES.map((frameClass) => [frameClass.cell, frameClass]));

/** The class of a strip cell, or null for one this client does not know. */
export function frameClass(cell: string): FrameClass | null {
  return CLASS_OF.get(cell as FrameCell) ?? null;
}

/** A class's count and share of the window's frames. */
export type ClassShare = FrameClass & { count: number; share: number };

/**
 * Each class's share of the frames expected over the window. `encrypted`
 * counts frames already counted in their class, so it is no part of the
 * total; its share is of the same total.
 */
export function classShares(counts: FrameCounts): ClassShare[] {
  const total = expectedFrames(counts);
  return FRAME_CLASSES.map((frameClass) => {
    const value = counts[frameClass.cell];
    return { ...frameClass, count: value, share: total > 0 ? value / total : 0 };
  });
}

/** Frames expected: every class but `encrypted`, which overlaps them. */
export function expectedFrames(counts: FrameCounts): number {
  return FRAME_CLASSES.reduce((sum, { cell }) => (cell === "encrypted" ? sum : sum + counts[cell]), 0);
}

/** Repeated, muted or lost frames, in percent of those expected (as the table's impaired %); null with none. */
export function impairedPercent(counts: FrameCounts): number | null {
  const total = expectedFrames(counts);
  return total > 0 ? ((counts.repeated + counts.muted + counts.lost) / total) * 100 : null;
}

/** How many cells of the strip each class has, in legend order: the legend counts what the grid shows. */
export function stripCounts(cells: readonly string[]): (FrameClass & { count: number })[] {
  return FRAME_CLASSES.map((frameClass) => ({ ...frameClass, count: cells.filter((cell) => cell === frameClass.cell).length }));
}

/** A sentence for screen readers: "Last 144 voice frames: 120 clean, 20 corrected, 4 lost". */
export function stripSummary(cells: readonly string[]): string {
  if (cells.length === 0) return "No voice frames yet";
  const tally = new Map<string, number>();
  for (const cell of cells) tally.set(cell, (tally.get(cell) ?? 0) + 1);
  const parts = [...tally.entries()].map(([cell, n]) => `${n} ${(frameClass(cell)?.label ?? cell).toLowerCase()}`);
  return `Last ${cells.length} voice frames: ${parts.join(", ")}`;
}
