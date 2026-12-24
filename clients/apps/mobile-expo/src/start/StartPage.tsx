// The page every screen before the scanner is on.

import type { ReactNode } from "react";
import { KeyboardAvoidingView, ScrollView, StyleSheet } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { Panel, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";

export function StartPage({ children }: { children: ReactNode }) {
  return (
    <SafeAreaView style={styles.page}>
      <KeyboardAvoidingView behavior="padding" style={styles.fill}>
        <ScrollView contentContainerStyle={styles.centre} keyboardShouldPersistTaps="handled">
          <Panel style={styles.panel}>
            <Say kind="title" accessibilityRole="header">
              trunker
            </Say>
            {children}
          </Panel>
        </ScrollView>
      </KeyboardAvoidingView>
    </SafeAreaView>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  fill: { flex: 1 },
  centre: { flexGrow: 1, justifyContent: "center", padding: 20 },
  panel: { width: "100%", maxWidth: 440, alignSelf: "center", padding: 24, gap: 16 },
});
