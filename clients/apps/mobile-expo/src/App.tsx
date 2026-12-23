// The background audio test's one screen.

import { useEffect, useState, useSyncExternalStore } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";

import { nowPlaying } from "@trunker/scanner-web/scanner/view.ts";

import { native } from "../modules/trunker-audio";
import { stats, stop, store } from "./scanner.ts";

function Button({ label, onPress }: { label: string; onPress: () => void }) {
  return (
    <Pressable style={styles.button} onPress={onPress} accessibilityRole="button">
      <Text style={styles.buttonText}>{label}</Text>
    </Pressable>
  );
}

export function App() {
  useSyncExternalStore(store.subscribe, store.getSnapshot);
  const [, tick] = useState(0);
  useEffect(() => {
    const timer = setInterval(() => tick((count) => count + 1), 1_000);
    return () => clearInterval(timer);
  }, []);
  const now = nowPlaying(store.session.scanner, store.now(), store.clipLabel);
  const playing = store.output.running;
  return (
    <View style={styles.screen}>
      <Text style={styles.small}>Expo audio test · {store.status.state}</Text>
      <Text style={styles.title}>{now.title}</Text>
      <Text style={styles.text}>{now.dept || now.why}</Text>
      <Button label={playing ? "Stop" : "Start audio"} onPress={playing ? stop : () => void store.startAudio()} />
      <Button label="Share the log" onPress={() => native.shareLog()} />
      <Text style={styles.small}>
        Gaps {stats.underruns} · latest timer {stats.worstLateMs} ms late · reconnects {stats.reconnects} · bad packets {stats.packetsFailed}
      </Text>
      {store.audioError !== null && <Text style={styles.text}>{store.audioError}</Text>}
    </View>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1, justifyContent: "center", gap: 16, padding: 24, backgroundColor: "#0b0f14" },
  title: { color: "#fff", fontSize: 30, fontWeight: "700" },
  text: { color: "#c5ced8", fontSize: 17 },
  small: { color: "#8b98a5", fontSize: 14 },
  button: { backgroundColor: "#1f6feb", borderRadius: 12, padding: 16, alignItems: "center" },
  buttonText: { color: "#fff", fontSize: 17, fontWeight: "600" },
});
