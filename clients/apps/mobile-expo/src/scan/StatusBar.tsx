// The top of the Scanner tab: the system and its connection, stop,
// mute and volume; under them the strips for an emergency, audio that is off and a
// lost connection.

import Slider from "@react-native-community/slider";
import type { ReactNode } from "react";
import { StyleSheet, View } from "react-native";

import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { emergencyView } from "@trunker/scanner-web/scanner/view.ts";

import { Button, EmergencyBadge, IconButton, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";

function secondsToRetry(store: ScannerStore): number {
  return Math.max(0, Math.ceil(((store.retryAt ?? store.now()) - store.now()) / 1000));
}

function connection(store: ScannerStore): { word: string; dot: string } {
  switch (store.status.state) {
    case "open":
      return { word: "Live", dot: COLOUR.playing };
    case "waiting":
      return { word: `Reconnecting in ${secondsToRetry(store)} s`, dot: "#F87171" };
    case "connecting":
      return { word: "Connecting", dot: COLOUR.dim };
    default:
      return { word: "Offline", dot: COLOUR.dim };
  }
}

export function StatusBar({ store }: { store: ScannerStore }) {
  const { word, dot } = connection(store);
  const { muted, volume } = store.session.scanner.settings;
  return (
    <View style={styles.bar}>
      <View style={styles.system}>
        <Say numberOfLines={1} style={{ fontWeight: "600" }}>
          {store.session.systemName ?? "trunker"}
        </Say>
        <View style={styles.state}>
          <View style={[styles.dot, { backgroundColor: dot }]} />
          <Say kind="small" numberOfLines={1}>
            {word}
          </Say>
        </View>
      </View>
      {store.output.running && <IconButton icon="stop" label="Stop listening" colour={COLOUR.text} onPress={() => store.stopAudio()} />}
      <IconButton icon={muted ? "muted" : "sound"} label="Mute all audio" on={muted} colour={muted ? COLOUR.danger : COLOUR.text} onPress={() => store.toggleMuted()} />
      <Slider
        accessibilityLabel="Volume"
        style={styles.volume}
        minimumValue={0}
        maximumValue={1}
        step={0.01}
        value={volume}
        onValueChange={(value) => store.setVolume(value)}
        minimumTrackTintColor={COLOUR.bright}
        maximumTrackTintColor={COLOUR.edge}
        thumbTintColor={COLOUR.bright}
      />
    </View>
  );
}

function Strip(props: { ground: string; edge?: string; text: ReactNode; children: ReactNode }) {
  return (
    <View style={[styles.strip, { backgroundColor: props.ground, borderBottomColor: props.edge ?? COLOUR.line }]}>
      <View style={styles.stripText}>{props.text}</View>
      <View style={styles.stripButtons}>{props.children}</View>
    </View>
  );
}

export function EmergencyStrip({ store, say }: { store: ScannerStore; say: (text: string) => void }) {
  const { scanner } = store.session;
  const view = emergencyView(scanner, store.now());
  if (view === null) return null;
  const listen = () => {
    store.act((now) => {
      scanner.listen(view.callId, now);
      scanner.acknowledge();
    });
    say(`Listening to the emergency on ${view.title}.`);
  };
  const about = (
    <View accessibilityLiveRegion="assertive" style={{ gap: 4 }}>
      <View style={{ flexDirection: "row" }}>
        <EmergencyBadge />
      </View>
      <Say colour="#FEE2E2" style={{ fontWeight: "600" }}>
        {view.title}
      </Say>
      <Say kind="small" colour="#FECACA">
        {view.detail}
      </Say>
    </View>
  );
  return (
    <Strip ground="#450A0A" edge="#991B1B" text={about}>
      {view.canListen && <Button label="Listen" look="strong" onPress={listen} />}
      <Button label="Dismiss" look="danger" onPress={() => store.act(() => scanner.acknowledge())} />
    </Strip>
  );
}

export function AudioStrip({ store }: { store: ScannerStore }) {
  if (store.output.running) return null;
  return (
    <Strip ground="#111113" text={<Say kind="small">{store.audioError === null ? store.output.offText : `Audio unavailable: ${store.audioError}`}</Say>}>
      <Button label="Start audio" look="strong" onPress={() => void store.startAudio()} />
    </Strip>
  );
}

export function ConnectionStrip({ store }: { store: ScannerStore }) {
  const { status } = store;
  if (status.state !== "waiting") return null;
  const text = `Lost the connection to the receiver (${status.reason}). Reconnecting in ${secondsToRetry(store)} s; calls and audio resume when it is back.`;
  return (
    <Strip ground="#1C1917" text={<Say kind="small" colour={COLOUR.soft}>{text}</Say>}>
      <Button label="Retry now" onPress={() => store.retryNow()} />
    </Strip>
  );
}

const styles = StyleSheet.create({
  bar: { flexDirection: "row", alignItems: "center", paddingLeft: 16, paddingRight: 8, minHeight: 60, backgroundColor: COLOUR.bar, borderBottomWidth: 1, borderBottomColor: COLOUR.line },
  system: { flex: 1, minWidth: 140 },
  state: { flexDirection: "row", alignItems: "center", gap: 6 },
  dot: { width: 8, height: 8, borderRadius: 4 },
  volume: { width: 130, flexShrink: 1, height: 48 }, // gives way on a narrow phone
  strip: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 10, paddingHorizontal: 16, paddingVertical: 10, borderBottomWidth: 1 },
  stripText: { flexGrow: 1, flexShrink: 1, flexBasis: 180 },
  stripButtons: { flexDirection: "row", gap: 8 },
});
