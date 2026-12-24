// The two call lists: Active now, where each call keeps its place and the
// panel its height, and Recent calls with replay.

import { memo, useEffect, useRef } from "react";
import { ScrollView, StyleSheet, View, useWindowDimensions } from "react-native";
import type { ScrollViewInstance } from "react-native";

import { mayInvestigate } from "@trunker/scanner-web/role.ts";
import type { Role } from "@trunker/scanner-web/role.ts";
import { emergencies, isFree } from "@trunker/scanner-web/scanner/slots.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { activeRow, activeSummary, investigateText, recentRows } from "@trunker/scanner-web/scanner/view.ts";
import type { ActiveRow, Service } from "@trunker/scanner-web/scanner/view.ts";

import { CollapsiblePanel } from "../ui/collapsible.tsx";
import { Button, EmergencyBadge, Icon, PriorityMark, Say, ServiceBadge } from "../ui/kit.tsx";
import { COLOUR, MAX_SCALE, STATUS_COLOUR } from "../ui/theme.ts";

/** Every place in Active now has this height whatever it holds, in dp at the phone's normal text size; and the space between two. */
const PLACE = 68;
const GAP = 6;

/** Places in sight when the panel does not fill a column of its own. */
const PLACES_SHOWN = 5;

const ACTIVE_HELP =
  "A call keeps its place until it ends; the next new call takes the gap. Red is an emergency, green is playing, violet is encrypted and never plays, a yellow star is a priority.";

function cardStyle(row: ActiveRow) {
  if (row.call.emergency) return styles.emergency;
  if (row.status.tone === "playing") return styles.playing;
  if (row.status.tone === "dim") return styles.passed;
  return null;
}

/** One call; `past` when it is not known to be active, and why. */
function ActiveCard({ row, past, height, onListen }: { row: ActiveRow; past: "Ended" | "Connection lost" | null; height: number; onListen: () => void }) {
  const colour = past === null ? STATUS_COLOUR[row.status.tone] : COLOUR.dim;
  return (
    <View style={[styles.place, { height }, past === null ? cardStyle(row) : styles.past]}>
      <View style={styles.cardText}>
        <View style={styles.line}>
          {row.service !== "other" && row.service !== "unknown" && <ServiceBadge service={row.service} />}
          <Say numberOfLines={1} maxFontSizeMultiplier={MAX_SCALE} style={styles.name}>
            {row.title}
          </Say>
          <PriorityMark level={row.priority} />
          {row.patch !== null && (
            <View accessible accessibilityLabel={row.patch}>
              <Icon name="patch" size={15} colour={COLOUR.soft} />
            </View>
          )}
          {past === null && (
            <Say kind="mono" maxFontSizeMultiplier={MAX_SCALE} style={styles.time}>
              {row.duration}
            </Say>
          )}
        </View>
        <View style={styles.line}>
          {row.call.emergency && past === null ? <EmergencyBadge /> : <View style={[styles.dot, { backgroundColor: colour }]} />}
          <Say kind="small" numberOfLines={1} maxFontSizeMultiplier={MAX_SCALE} style={{ flex: 1 }}>
            <Say kind="small" colour={colour} style={{ fontWeight: "600" }}>
              {past ?? row.status.text}
            </Say>
            {row.sub !== "" && ` · ${row.sub}`}
          </Say>
        </View>
      </View>
      {past === null && row.canListen && <Button label="Listen" about={`Listen to ${row.title}`} onPress={onListen} style={styles.listen} />}
    </View>
  );
}

/** `fill`: the panel has a column of its own. */
export function ActiveCalls({ store, say, fill }: { store: ScannerStore; say: (text: string) => void; fill: boolean }) {
  const { scanner } = store.session;
  const { slots } = store.slots;
  const now = store.now();
  const height = PLACE * Math.min(useWindowDimensions().fontScale, MAX_SCALE);
  const list = useRef<ScrollViewInstance>(null);
  const shown = useRef<ReadonlySet<string>>(new Set());
  const open = store.layout.isOpen("active");
  // Scroll the list, never the screen, to each emergency that starts, or is there when the panel opens.
  useEffect(() => {
    if (!open) return void (shown.current = new Set());
    const { active, unshown } = emergencies(slots, shown.current);
    shown.current = active;
    const index = slots.findIndex((slot) => slot.call.key === unshown);
    if (index >= 0) list.current?.scrollTo({ y: Math.max(0, index - 1) * (height + GAP) });
  }); // every render: the slots change in place
  const listen = (row: ActiveRow) => {
    store.act((at) => scanner.listen(row.call.id, at));
    say(`Listening to ${row.title}. ${scanner.isVisiting() ? "Your hold resumes after it." : "Skip returns you to scanning."}`);
  };
  const summary = store.connected ? activeSummary([...scanner.calls.values()]) : "Not connected";
  return (
    <CollapsiblePanel store={store} section="active" title="Active now" summary={summary} note={summary} help={ACTIVE_HELP} fill={fill}>
      <ScrollView ref={list} nestedScrollEnabled style={fill ? { flex: 1 } : { height: PLACES_SHOWN * (height + GAP) }} contentContainerStyle={{ gap: GAP, paddingBottom: GAP }}>
        {slots.length === 0 && store.connected && <Say kind="small">No active calls.</Say>}
        {slots.map((slot, index) => {
          if (isFree(slot, now)) return <View key={`free-${index}`} style={[styles.place, styles.free, { height }]} />;
          const row = activeRow(scanner, slot.call, now, scanner.settings.muted);
          return <ActiveCard key={slot.call.key} row={row} height={height} past={slot.endedAt !== null ? "Ended" : store.connected ? null : "Connection lost"} onListen={() => listen(row)} />;
        })}
      </ScrollView>
    </CollapsiblePanel>
  );
}

type RecentProps = {
  store: ScannerStore;
  callKey: string;
  at: string;
  title: string;
  service: Service;
  detail: string;
  emergency: boolean;
  encrypted: boolean;
  canPlay: boolean;
  /** The Investigate button's label; null when the user has none. */
  investigate: string | null;
  canInvestigate: boolean;
};

/** Memoised: there are fifty, and the screen redraws at every call's event. */
const RecentCall = memo(function RecentCall(row: RecentProps) {
  const { store } = row;
  const investigate = () => store.investigate(store.session.scanner.recent.find((call) => call.key === row.callKey) ?? null);
  return (
    <View style={styles.recent}>
      <View style={styles.recentText}>
        <View style={styles.line}>
          <ServiceBadge service={row.service} />
          <Say numberOfLines={1} style={styles.name}>
            {row.title}
          </Say>
          {row.emergency && <EmergencyBadge />}
        </View>
        <Say kind="small" numberOfLines={2}>
          {row.detail}
        </Say>
        {row.encrypted && (
          <Say kind="small" colour={COLOUR.encrypted} style={{ fontWeight: "600" }}>
            Encrypted · no audio
          </Say>
        )}
      </View>
      {!row.encrypted && (
        <View style={styles.recentButtons}>
          <Button label="Play" icon="play" about={`Play ${row.title} call from ${row.at}`} disabled={!row.canPlay} onPress={() => store.replayCall(row.callKey, `${row.title} from ${row.at}`)} />
          {row.investigate !== null && <Button label={row.investigate} about={`${row.investigate}: ${row.title} call from ${row.at}`} disabled={!row.canInvestigate} onPress={investigate} />}
        </View>
      )}
    </View>
  );
});

export function RecentCalls({ store, role }: { store: ScannerStore; role: Role }) {
  const { scanner } = store.session;
  const rows = recentRows(scanner);
  const investigate = mayInvestigate(role) && scanner.investigateAvailable();
  return (
    <CollapsiblePanel store={store} section="recent" title="Recent calls" summary={`${rows.length} ${rows.length === 1 ? "call" : "calls"}`} help="The last 50 calls of this visit. Play replays a call from its start.">
      {rows.length === 0 && <Say kind="small">No calls yet.</Say>}
      {rows.map((row) => (
        <RecentCall
          key={row.call.key}
          store={store}
          callKey={row.call.key}
          at={row.at}
          title={row.title}
          service={row.service}
          detail={[row.at, row.duration, row.dept, row.unit].filter((part) => part !== "").join(" · ")}
          emergency={row.call.emergency}
          encrypted={row.call.encrypted}
          canPlay={store.canReplay(row.call.key)}
          investigate={investigate ? investigateText(scanner, row.call) : null}
          canInvestigate={investigate && scanner.canInvestigate(row.call)}
        />
      ))}
    </CollapsiblePanel>
  );
}

const styles = StyleSheet.create({
  place: { flexDirection: "row", alignItems: "center", gap: 8, paddingHorizontal: 12, borderRadius: 12, borderWidth: 1, borderColor: COLOUR.line, backgroundColor: "#1F1F23", overflow: "hidden" },
  free: { borderStyle: "dashed", backgroundColor: "transparent" },
  past: { backgroundColor: "#141417", opacity: 0.4 },
  emergency: { borderColor: "#B91C1C", backgroundColor: "#3B0F12", borderLeftWidth: 4 },
  playing: { borderColor: "#166534", backgroundColor: "#1F2A22" },
  passed: { borderColor: "#1F1F23", backgroundColor: "#141417", opacity: 0.75 },
  cardText: { flex: 1, minWidth: 0, gap: 4 },
  line: { flexDirection: "row", alignItems: "center", gap: 6 },
  name: { flexShrink: 1, fontWeight: "600" },
  time: { marginLeft: "auto", color: COLOUR.soft },
  dot: { width: 8, height: 8, borderRadius: 4 },
  listen: { paddingHorizontal: 12 },
  recent: { flexDirection: "row", alignItems: "center", gap: 10, paddingVertical: 10, borderTopWidth: 1, borderTopColor: COLOUR.line },
  recentText: { flex: 1, minWidth: 0, gap: 3 },
  recentButtons: { gap: 6 },
});
