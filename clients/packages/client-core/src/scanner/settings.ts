// The scanner's settings, kept per system: their defaults, their parsing
// from stored JSON, and where they are stored. Ported from scanner.js and
// app.js (#252); the stored JSON and keys are the vanilla page's, so a
// browser's settings carry over.

import type { KeyValueStorage } from "../platform/storage.ts";

/** Default length of the Continue skip window, in seconds. */
export const DEFAULT_CONTINUE_SECONDS = 5;

/** Bounds of the Continue skip window setting, in seconds. */
export const MIN_CONTINUE_SECONDS = 1;
export const MAX_CONTINUE_SECONDS = 60;

/** Delay: how long the scanner waits on a talkgroup after its call ends, for a reply, in seconds. 0 = off. */
export const DEFAULT_DELAY_SECONDS = 2;
export const MAX_DELAY_SECONDS = 30;

/** Default output volume, 0 to 1. */
export const DEFAULT_VOLUME = 0.8;

/** Prefix of the storage key; the system name follows it. */
export const STORAGE_PREFIX = "trunker.scanner.v1.";

/** A user priority: 1 (P1) or 2 (P2). */
export type PriorityLevel = 1 | 2;

/** What the user chose, stored per system. Talkgroup numbers are object keys, as JSON keeps them. */
export type ScannerSettings = {
  /** Categories the user had unticked before there was a library (#255); read once, to make the first one. */
  disabledLists: string[];
  /** User priority by talkgroup. */
  priorities: Record<string, PriorityLevel>;
  /** Avoid expiry by talkgroup, in epoch ms; null = always. */
  avoids: Record<string, number | null>;
  continueSeconds: number;
  delaySeconds: number;
  /** Output volume, 0 to 1. */
  volume: number;
  muted: boolean;
};

/** Settings for a system the user has not configured. */
export function defaultSettings(): ScannerSettings {
  return {
    disabledLists: [],
    priorities: {},
    avoids: {},
    continueSeconds: DEFAULT_CONTINUE_SECONDS,
    delaySeconds: DEFAULT_DELAY_SECONDS,
    volume: DEFAULT_VOLUME,
    muted: false,
  };
}

function clampSeconds(seconds: unknown, min: number, max: number, fallback: number): number {
  const value = Math.round(Number(seconds));
  if (!Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, value));
}

/** A Continue window from user input, clamped to its bounds. */
export function clampContinue(seconds: unknown): number {
  return clampSeconds(seconds, MIN_CONTINUE_SECONDS, MAX_CONTINUE_SECONDS, DEFAULT_CONTINUE_SECONDS);
}

/** A Delay from user input, clamped to its bounds. */
export function clampDelay(seconds: unknown): number {
  return clampSeconds(seconds, 0, MAX_DELAY_SECONDS, DEFAULT_DELAY_SECONDS);
}

const isFiniteNumber = (value: unknown): value is number => typeof value === "number" && Number.isFinite(value);

/** Settings from stored JSON text; anything malformed falls back to defaults. */
export function parseSettings(text: string | null): ScannerSettings {
  try {
    return settingsFrom(JSON.parse(text ?? ""));
  } catch {
    return defaultSettings();
  }
}

/** Settings from parsed JSON; anything malformed falls back to defaults. */
export function settingsFrom(value: unknown): ScannerSettings {
  const settings = defaultSettings();
  const stored = objectOrEmpty(value);
  if (Array.isArray(stored["disabledLists"])) {
    settings.disabledLists = stored["disabledLists"].filter((name): name is string => typeof name === "string");
  }
  for (const [talkgroup, level] of Object.entries(objectOrEmpty(stored["priorities"]))) {
    if (level === 1 || level === 2) settings.priorities[talkgroup] = level;
  }
  for (const [talkgroup, expiry] of Object.entries(objectOrEmpty(stored["avoids"]))) {
    if (expiry === null || isFiniteNumber(expiry)) settings.avoids[talkgroup] = expiry;
  }
  if (stored["continueSeconds"] !== undefined) settings.continueSeconds = clampContinue(stored["continueSeconds"]);
  if (stored["delaySeconds"] !== undefined) settings.delaySeconds = clampDelay(stored["delaySeconds"]);
  const volume = stored["volume"];
  if (isFiniteNumber(volume)) settings.volume = Math.min(1, Math.max(0, volume));
  if (typeof stored["muted"] === "boolean") settings.muted = stored["muted"];
  return settings;
}

function objectOrEmpty(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" ? (value as Record<string, unknown>) : {};
}

/** The storage key of a system's settings. */
export function settingsKey(systemName: string | null): string {
  return STORAGE_PREFIX + (systemName ?? "");
}

/** A system's stored settings; defaults when there are none or storage is blocked. */
export function loadSettings(storage: KeyValueStorage, systemName: string | null): ScannerSettings {
  let text: string | null = null;
  try {
    text = storage.get(settingsKey(systemName));
  } catch {
    // Storage blocked: run with defaults.
  }
  return parseSettings(text);
}

/** Store a system's settings; false when storage refused (they last for this visit only). */
export function saveSettings(storage: KeyValueStorage, systemName: string | null, settings: ScannerSettings): boolean {
  try {
    storage.set(settingsKey(systemName), JSON.stringify(settings));
    return true;
  } catch {
    return false;
  }
}
