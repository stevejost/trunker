// The Scanner tab. A phone has one column, with Now playing first; a
// tablet has Active now in a column of its own.

import { useEffect, useRef, useState } from "react";
import { KeyboardAvoidingView, Platform, ScrollView, StyleSheet, View, useWindowDimensions } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { COLOUR, COLUMN, WIDE } from "../ui/theme.ts";
import { roleOf, useSeen, useScanner, useSite } from "../ui/use-site.tsx";
import { ActiveCalls, RecentCalls } from "./Calls.tsx";
import { Listening } from "./Listening.tsx";
import { NowPlaying } from "./NowPlaying.tsx";
import { AudioStrip, ConnectionStrip, EmergencyStrip, StatusBar } from "./StatusBar.tsx";

/** How long a toast stays, in ms. */
const TOAST_MS = 6_000;

/** A message under the controls that goes away by itself. */
function useToast(): [string, (text: string) => void] {
  const [toast, setToast] = useState("");
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const stop = () => {
    if (timer.current !== null) clearTimeout(timer.current);
  };
  useEffect(() => stop, []);
  const say = (text: string) => {
    setToast(text);
    stop();
    timer.current = setTimeout(() => setToast(""), TOAST_MS);
  };
  return [toast, say];
}

export function ScannerScreen() {
  const store = useScanner();
  const role = roleOf(useSite());
  const seen = useSeen();
  const [toast, say] = useToast();
  const wide = useWindowDimensions().width >= WIDE;
  return (
    <SafeAreaView edges={["top", "left", "right"]} style={styles.page}>
      <StatusBar store={store} />
      <EmergencyStrip store={store} say={say} />
      <AudioStrip store={store} />
      <ConnectionStrip store={store} />
      <KeyboardAvoidingView behavior={Platform.OS === "ios" ? "padding" : "height"} style={styles.columns}>
        <ScrollView style={styles.main} contentContainerStyle={styles.column} keyboardShouldPersistTaps="handled">
          <NowPlaying store={store} role={role} toast={toast} say={say} seen={seen} />
          {!wide && <ActiveCalls store={store} say={say} fill={false} />}
          <Listening store={store} />
          <RecentCalls store={store} role={role} />
        </ScrollView>
        {wide && (
          <View style={styles.aside}>
            <ActiveCalls store={store} say={say} fill />
          </View>
        )}
      </KeyboardAvoidingView>
    </SafeAreaView>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.bar },
  columns: { flex: 1, flexDirection: "row", backgroundColor: COLOUR.page },
  main: { flex: 1 },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12, gap: 12 },
  aside: { width: 380, paddingVertical: 12, paddingRight: 12 },
});
