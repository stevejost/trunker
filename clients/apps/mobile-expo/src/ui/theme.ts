// The website's colours (scanner-web's styles.css and its boards) and the
// app's sizes.

import { Platform } from "react-native";

import type { Service, StatusTone } from "@trunker/scanner-web/scanner/view.ts";

export const COLOUR = {
  page: "#09090B",
  bar: "#0C0C0F",
  inset: "#0F0F12",
  panel: "#18181B",
  line: "#27272A",
  edge: "#3F3F46",
  text: "#F4F4F5",
  soft: "#D4D4D8",
  dim: "#A1A1AA",
  bright: "#FAFAFA",
  playing: "#4ADE80",
  emergency: "#DC2626",
  encrypted: "#A78BFA",
  priority: "#FDE047",
  warning: "#FBBF24",
  danger: "#FCA5A5",
} as const;

/** Each service badge: its ground and its letters. */
export const SERVICE_COLOUR: Readonly<Record<Service, readonly [string, string]>> = {
  law: ["#172554", "#93C5FD"],
  fire: ["#431407", "#FDBA74"],
  ems: ["#042F2E", "#5EEAD4"],
  other: [COLOUR.line, COLOUR.soft],
  unknown: [COLOUR.line, COLOUR.soft],
};

/** The colour of each active call's status. */
export const STATUS_COLOUR: Readonly<Record<StatusTone, string>> = {
  playing: COLOUR.playing,
  encrypted: COLOUR.encrypted,
  waiting: COLOUR.soft,
  dim: COLOUR.dim,
};

export const MONO = Platform.select({ ios: "Menlo", default: "monospace" });

/** The least height and width of anything pressed, in dp. */
export const TOUCH = 48;

/** From this width, in dp, the scanner has two columns. */
export const WIDE = 840;

/** The widest a column of text and controls gets, in dp. */
export const COLUMN = 720;

/** Text in places of fixed size grows with the phone's text size up to this. */
export const MAX_SCALE = 1.3;
