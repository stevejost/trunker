// One plain screen, to try the sound and signing in: the real ones come later.

import * as AppleAuthentication from "expo-apple-authentication";
import { useEffect, useState, useSyncExternalStore } from "react";
import { Alert, Platform, Pressable, StyleSheet, Text, View } from "react-native";

import { nowPlaying } from "@trunker/scanner-web/scanner/view.ts";
import { UNSAVED_QUESTION } from "@trunker/scanner-web/sign-in.ts";

import { native } from "../modules/trunker-audio";
import { readBuild } from "./build.ts";
import { Clerk, clerkSession, pickerProblem } from "./clerk.tsx";
import type { Provider } from "./clerk-session.ts";
import { connect } from "./connect.ts";
import type { Connected } from "./connect.ts";
import { startScanner, stats } from "./scanner.ts";
import type { RunningScanner } from "./scanner.ts";

const build = readBuild();
/** Made once per run of the app, not per render. */
const session = build.kind === "server" ? clerkSession(build.issuer) : null;
const wireOnly = build.kind === "wire" ? startScanner(build.url) : null;

export function App() {
  if (build.kind === "server" && session !== null) {
    return (
      <Clerk issuer={build.issuer}>
        <WithServer />
      </Clerk>
    );
  }
  return wireOnly === null ? null : <Scanner scanner={wireOnly} />;
}

let connecting: Promise<Connected> | null = null;

function WithServer() {
  const [connected, setConnected] = useState<Connected | null>(null);
  const [message, setMessage] = useState("Connecting...");
  useEffect(() => {
    if (build.kind !== "server" || session === null) return;
    connecting ??= connect(build.server, build.issuer, session, () => setMessage("The server does not answer. Trying again..."));
    connecting.then(setConnected, (error: unknown) => setMessage(error instanceof Error ? error.message : String(error)));
  }, []);
  if (connected === null) {
    return (
      <View style={styles.screen}>
        <Text style={styles.text}>{message}</Text>
      </View>
    );
  }
  return <SignedInOrOut connected={connected} />;
}

function SignedInOrOut({ connected }: { connected: Connected }) {
  const { store } = connected;
  useSyncExternalStore(store.subscribe, store.getSnapshot);
  if (store.status.state === "signed_out") return <SignedOut connected={connected} reason={store.status.reason} />;
  return <Scanner scanner={connected} signOut={() => signOut(connected)} />;
}

function signOut({ store, signIn }: Connected): void {
  const now = () => void signIn.signOutNow().catch(() => Alert.alert("Could not sign out", "The phone's secure storage failed."));
  void store.session.saveNow().then((saved) => {
    if (saved) return now();
    Alert.alert("Sign out", UNSAVED_QUESTION, [{ text: "Stay" }, { text: "Sign out", style: "destructive", onPress: now }]);
  });
}

function SignedOut({ connected, reason }: { connected: Connected; reason: string | null }) {
  // The buttons stay usable while one is open: a sign-in left half way must
  // not block the next, which takes its place.
  const [open, setOpen] = useState(0);
  const start = (provider: Provider) => {
    setOpen((count) => count + 1);
    void connected.signInWith(provider).finally(() => setOpen((count) => count - 1));
  };
  return (
    <View style={styles.screen}>
      <Text style={styles.text}>{open > 0 ? "Signing in..." : connected.signIn.message(reason)}</Text>
      {Platform.OS === "ios" && (
        <AppleAuthentication.AppleAuthenticationButton
          buttonType={AppleAuthentication.AppleAuthenticationButtonType.SIGN_IN}
          buttonStyle={AppleAuthentication.AppleAuthenticationButtonStyle.WHITE}
          cornerRadius={12}
          style={styles.apple}
          onPress={() => start("apple")}
        />
      )}
      <Button label="Sign in with Google" onPress={() => start("google")} />
      {pickerProblem !== null && <Text style={styles.small}>Account picker: {pickerProblem}</Text>}
    </View>
  );
}

function Button({ label, onPress }: { label: string; onPress: () => void }) {
  return (
    <Pressable style={styles.button} onPress={onPress} accessibilityRole="button">
      <Text style={styles.buttonText}>{label}</Text>
    </Pressable>
  );
}

function Scanner({ scanner, signOut }: { scanner: RunningScanner; signOut?: () => void }) {
  const { store, stopAudio } = scanner;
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
      <Button label={playing ? "Stop" : "Start audio"} onPress={playing ? stopAudio : () => void store.startAudio()} />
      <Button label="Share the log" onPress={() => native.shareLog()} />
      {signOut !== undefined && <Button label="Sign out" onPress={signOut} />}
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
  apple: { height: 52 },
});
