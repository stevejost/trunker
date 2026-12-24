// Now playing: the mode, the call, the level meter, why it plays, and the
// controls, as the website's. Everything that changes with a call has a
// place of fixed height, so the buttons stay under the thumb.

import { useState } from "react";
import { StyleSheet, View, useWindowDimensions } from "react-native";

import { AVOID_OPTIONS, departmentName } from "@trunker/client-core";
import { mayInvestigate } from "@trunker/scanner-web/role.ts";
import type { Role } from "@trunker/scanner-web/role.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { investigateText, investigateTitle, modeChip, nowInvestigateCall, nowPlaying } from "@trunker/scanner-web/scanner/view.ts";
import type { NowView } from "@trunker/scanner-web/scanner/view.ts";

import { Button, EmergencyBadge, Icon, Panel, PriorityMark, Say, ServiceBadge, Sheet, SheetRow } from "../ui/kit.tsx";
import { COLOUR, MAX_SCALE } from "../ui/theme.ts";
import { Meter } from "./Meter.tsx";

/** The website's wording of the timed avoid choices, by client-core's keys. */
const AVOID_LABEL: Readonly<Record<string, string>> = {
  "15m": "For 15 minutes",
  "1h": "For 1 hour",
  "4h": "For 4 hours",
  tomorrow: "Until tomorrow morning",
};

/** A line of the title, in dp at the phone's normal text size. */
const TITLE_LINE = 36;

type Props = { store: ScannerStore; role: Role; toast: string; say: (text: string) => void; seen: boolean };

export function NowPlaying({ store, role, toast, say, seen }: Props) {
  const { scanner } = store.session;
  const view = nowPlaying(scanner, store.now(), store.clipLabel);
  const sounding = (scanner.current() !== null || store.clipLabel !== null) && store.output.running && !scanner.settings.muted;
  const scale = Math.min(useWindowDimensions().fontScale, MAX_SCALE);
  return (
    <Panel style={styles.panel}>
      <Mode store={store} />
      <Call view={view} scale={scale} />
      <Meter peaks={store.output.peaks} live={sounding && seen} />
      <View style={[styles.why, { minHeight: 44 * scale }]}>
        <Say kind="small" numberOfLines={2} maxFontSizeMultiplier={MAX_SCALE} style={[styles.centre, { flexShrink: 1 }]}>
          {view.why}
        </Say>
        {store.clipLabel !== null && <Button label="Stop replay" onPress={() => store.stopReplay()} />}
      </View>
      <MainButtons store={store} say={say} />
      <MoreButtons store={store} role={role} say={say} />
      <View accessibilityLiveRegion="polite" style={[styles.toast, { minHeight: 56 * scale }]}>
        {toast !== "" && (
          <Say kind="small" colour={COLOUR.text} numberOfLines={2} maxFontSizeMultiplier={MAX_SCALE} style={styles.toastText}>
            {toast}
          </Say>
        )}
      </View>
    </Panel>
  );
}

function Mode({ store }: { store: ScannerStore }) {
  const chip = modeChip(store.session.scanner);
  return (
    <View style={[styles.mode, { backgroundColor: chip.held ? COLOUR.bright : "#052E16" }]}>
      {chip.held ? <Icon name="hold" size={14} colour={COLOUR.page} /> : <View style={styles.live} />}
      <Say kind="small" numberOfLines={1} maxFontSizeMultiplier={MAX_SCALE} colour={chip.held ? COLOUR.page : "#86EFAC"} style={styles.modeText}>
        {chip.text}
      </Say>
    </View>
  );
}

function Call({ view, scale }: { view: NowView; scale: number }) {
  return (
    <>
      <View style={[styles.marks, { minHeight: 24 * scale }]}>
        {view.service !== null && <ServiceBadge service={view.service} />}
        {view.dept !== "" && (
          <Say kind="small" colour={COLOUR.soft} numberOfLines={1} maxFontSizeMultiplier={MAX_SCALE} style={{ flexShrink: 1 }}>
            {view.dept}
          </Say>
        )}
        <PriorityMark level={view.priority} />
        {view.emergency && <EmergencyBadge />}
      </View>
      <View style={{ height: 2 * TITLE_LINE * scale, justifyContent: "center" }}>
        <Say
          kind="title"
          accessibilityRole="header"
          accessibilityHint={view.titleDetail === "" ? undefined : view.titleDetail}
          numberOfLines={2}
          adjustsFontSizeToFit
          minimumFontScale={0.7}
          maxFontSizeMultiplier={MAX_SCALE}
          style={[styles.title, view.state !== "call" && { color: COLOUR.dim }]}
        >
          {view.title}
        </Say>
      </View>
      <Say kind="mono" numberOfLines={2} maxFontSizeMultiplier={MAX_SCALE} style={[styles.centre, { minHeight: 38 * scale }]}>
        {view.meta}
      </Say>
    </>
  );
}

/** Replay, Skip and Hold: large, and always in the same places. */
function MainButtons({ store, say }: Pick<Props, "store" | "say">) {
  const { scanner } = store.session;
  const call = scanner.current();
  const wait = scanner.waiting(store.now());
  const candidate = scanner.holdCandidate();
  const held = scanner.mode === "hold";
  const replay = () => {
    if (!store.replayLast()) say("Nothing heard on that talkgroup to replay.");
  };
  const skip = () => {
    const talkgroups = call?.talkgroups ?? wait?.talkgroups;
    store.act((now) => scanner.continueScan(now));
    if (talkgroups !== undefined) say(`Skipped ${scanner.callLabel(talkgroups)} for ${scanner.settings.continueSeconds} s · back to ${scanner.mode === "scan" ? "scanning" : "your hold"}.`);
  };
  const hold = () => {
    if (held) {
      store.act((now) => scanner.setMode("scan", now));
      say("Hold released · scanning.");
    } else if (candidate !== null) {
      store.act((now) => scanner.setMode("hold", now));
      say(`Holding on ${scanner.label(candidate)}. Emergencies still cut in.`);
    }
  };
  return (
    <View style={styles.main}>
      <Button label="Replay 10 s" icon="replay" onPress={replay} disabled={!store.output.running || candidate === null} style={styles.mainButton} />
      <Button label="Skip" icon="skip" look="strong" onPress={skip} disabled={call === null && wait === null} hint={`Skips this talkgroup for ${scanner.settings.continueSeconds} s and scans on`} style={styles.mainButton} />
      <Button label={held ? "Held · release" : "Hold"} icon="hold" on={held} onPress={hold} disabled={!held && candidate === null} style={styles.mainButton} />
    </View>
  );
}

function MoreButtons({ store, role, say }: Pick<Props, "store" | "role" | "say">) {
  const { scanner } = store.session;
  const call = scanner.current();
  const level = call === null ? 0 : scanner.priority(call.talkgroup);
  const inDepartment = scanner.mode === "dept";
  const departmentId = inDepartment ? scanner.holdDept : scanner.deptCandidate();
  const department = departmentId === null ? null : departmentName(scanner.library, departmentId);
  const saved = nowInvestigateCall(scanner);
  /** The talkgroup the Avoid sheet was opened for: it stays that one when the call ends. */
  const [avoiding, setAvoiding] = useState<number | null>(null);
  const holdDepartment = () => {
    if (inDepartment) {
      store.act((now) => scanner.setMode("scan", now));
      say("Hold released · scanning.");
    } else if (department !== null) {
      store.act((now) => scanner.setMode("dept", now));
      say(`Holding on department ${department}. Emergencies still cut in.`);
    }
  };
  return (
    <View style={styles.more}>
      <Button label={`Hold department · ${department ?? "none"}`} on={inDepartment} disabled={!inDepartment && department === null} onPress={holdDepartment} hint={department === null ? "Needs a talkgroup with a department" : `Holds on every talkgroup in ${department}`} style={styles.whole} />
      <Button
        label={level > 0 ? `Priority P${level}` : "Make priority"}
        icon="star"
        iconColour={level > 0 ? COLOUR.priority : COLOUR.dim}
        disabled={call === null}
        onPress={() => call !== null && store.act((now) => scanner.setPriority(call.talkgroup, level === 0 ? 2 : 0, now))}
        style={styles.half}
      />
      <Button label="Avoid" icon="avoid" about="Avoid talkgroup" disabled={call === null} onPress={() => setAvoiding(call?.talkgroup ?? null)} style={styles.half} />
      {mayInvestigate(role) && scanner.investigateAvailable() && (
        <Button label={investigateText(scanner, saved)} icon="save" hint={investigateTitle(scanner, saved)} disabled={!scanner.canInvestigate(saved)} onPress={() => store.investigate(saved)} style={styles.whole} />
      )}
      {avoiding !== null && <AvoidSheet store={store} talkgroup={avoiding} say={say} onClose={() => setAvoiding(null)} />}
    </View>
  );
}

function AvoidSheet({ store, talkgroup, say, onClose }: Pick<Props, "store" | "say"> & { talkgroup: number; onClose: () => void }) {
  const { scanner } = store.session;
  const name = scanner.label(talkgroup);
  const avoid = (key: string) => {
    onClose();
    store.act((now) => scanner.avoid(talkgroup, key, now));
    say(key === "always" ? `${name} will never play. Undo under Never listen.` : `${name} avoided ${(AVOID_LABEL[key] ?? key).toLowerCase()}.`);
  };
  return (
    <Sheet title={`Avoid ${name}`} onClose={onClose}>
      {AVOID_OPTIONS.filter(({ key }) => key !== "always").map(({ key, label }) => (
        <SheetRow key={key} label={AVOID_LABEL[key] ?? label} onPress={() => avoid(key)} />
      ))}
      <SheetRow label="Never listen to this talkgroup" danger onPress={() => avoid("always")} />
    </Sheet>
  );
}

const styles = StyleSheet.create({
  panel: { alignItems: "stretch", gap: 8 },
  centre: { textAlign: "center" },
  mode: { alignSelf: "center", maxWidth: "100%", flexDirection: "row", alignItems: "center", gap: 8, paddingHorizontal: 12, paddingVertical: 5, borderRadius: 16 },
  modeText: { fontSize: 12, fontWeight: "700", letterSpacing: 0.6, flexShrink: 1 },
  live: { width: 8, height: 8, borderRadius: 4, backgroundColor: COLOUR.playing },
  marks: { flexDirection: "row", alignItems: "center", justifyContent: "center", gap: 8 },
  title: { fontSize: 28, lineHeight: TITLE_LINE, textAlign: "center" },
  why: { flexDirection: "row", alignItems: "center", justifyContent: "center", gap: 10 },
  main: { flexDirection: "row", gap: 8 },
  mainButton: { flex: 1, minHeight: 76, flexDirection: "column", gap: 4, paddingHorizontal: 6, borderRadius: 18 },
  more: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  whole: { flexBasis: "100%" },
  half: { flexGrow: 1, flexBasis: "40%" },
  toast: { justifyContent: "center" },
  toastText: { backgroundColor: COLOUR.line, borderRadius: 10, paddingHorizontal: 14, paddingVertical: 8, overflow: "hidden" },
});
