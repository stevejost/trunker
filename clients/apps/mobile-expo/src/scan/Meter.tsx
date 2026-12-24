// The level meter of Now playing: the output's peaks, newest on the right.
// With reduced motion it holds still: a fixed shape while sound plays.

import { memo, useEffect, useState } from "react";
import { AccessibilityInfo, StyleSheet, View } from "react-native";

import { METER_BARS, METER_MAX_PX, METER_MIN_PX, barHeight } from "@trunker/scanner-web/audio/pull.ts";
import type { PeakHold } from "@trunker/scanner-web/audio/pull.ts";

import { COLOUR } from "../ui/theme.ts";

/** How often the meter takes a level, in ms. */
const METER_STEP_MS = 80;

const SILENT: readonly number[] = new Array<number>(METER_BARS).fill(0);

/** What reduced motion shows for any sound. */
const STILL: readonly number[] = SILENT.map((_, index) => 0.15 + 0.5 * Math.sin((Math.PI * (index + 1)) / (METER_BARS + 1)));

function useReducedMotion(): boolean {
  const [reduced, setReduced] = useState(false);
  useEffect(() => {
    void AccessibilityInfo.isReduceMotionEnabled().then(setReduced);
    const subscription = AccessibilityInfo.addEventListener("reduceMotionChanged", setReduced);
    return () => subscription.remove();
  }, []);
  return reduced;
}

/** `live`: a call or a replay sounds, and the user can see it. */
export const Meter = memo(function Meter({ peaks, live }: { peaks: PeakHold; live: boolean }) {
  const [levels, setLevels] = useState(SILENT);
  const reduced = useReducedMotion();
  useEffect(() => {
    if (!live || reduced) return;
    peaks.take(); // what sounded before this call
    const timer = setInterval(() => {
      const level = peaks.take();
      setLevels((before) => [...before.slice(1), level]);
    }, METER_STEP_MS);
    return () => {
      clearInterval(timer);
      setLevels(SILENT);
    };
  }, [peaks, live, reduced]);
  return (
    <View style={styles.meter} accessibilityElementsHidden importantForAccessibility="no-hide-descendants">
      {(live && reduced ? STILL : levels).map((level, index) => {
        const height = barHeight(level);
        return <View key={index} style={[styles.bar, { height, backgroundColor: height > METER_MIN_PX ? COLOUR.playing : COLOUR.edge }]} />;
      })}
    </View>
  );
});

const styles = StyleSheet.create({
  meter: { height: METER_MAX_PX, flexDirection: "row", alignItems: "flex-end", justifyContent: "center", gap: 4 },
  bar: { width: 6, borderRadius: 3 },
});
