// "What you listen to": scan lists, priority, avoided and never-listen
// talkgroups, and the scanner's two timings.

import { useRouter } from "expo-router";
import { useState } from "react";
import { StyleSheet, Switch, View } from "react-native";

import { MAX_CONTINUE_SECONDS, MAX_DELAY_SECONDS, MIN_CONTINUE_SECONDS } from "@trunker/client-core";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { avoidRows, scanListRows } from "@trunker/scanner-web/scanner/view.ts";

import { CollapsiblePanel } from "../ui/collapsible.tsx";
import { Button, Field, Icon, IconButton, Say } from "../ui/kit.tsx";
import { COLOUR, TOUCH } from "../ui/theme.ts";

type Props = { store: ScannerStore };

/** A scan list's switch. `dim`: Everything is on, so this one changes nothing for now. */
function ListToggle(props: { name: string; rule: string; count: string; on: boolean; dim: boolean; silent?: boolean; onToggle: () => void }) {
  return (
    <View style={[styles.row, props.dim && { opacity: 0.55 }]}>
      <View style={styles.grow}>
        <Say style={{ fontWeight: "600" }}>{props.name}</Say>
        {props.silent === true ? (
          <Say kind="small" colour={COLOUR.warning}>
            Plays nothing yet: pick departments in the Library
          </Say>
        ) : (
          <Say kind="small">{props.rule}</Say>
        )}
      </View>
      <Say kind="mono">{props.count}</Say>
      <Switch accessibilityLabel={props.name} value={props.on} onValueChange={props.onToggle} trackColor={{ true: COLOUR.playing, false: COLOUR.edge }} thumbColor={COLOUR.bright} />
    </View>
  );
}

function ScanLists({ store }: Props) {
  const router = useRouter();
  const { scanner } = store.session;
  const rows = scanListRows(scanner);
  const { everything } = scanner.library;
  const on = rows.filter((row) => row.enabled).length;
  return (
    <CollapsiblePanel
      store={store}
      section="lists"
      title="Scan lists"
      summary={everything ? "Everything" : `${on} of ${rows.length} on`}
      help="What you want to hear. Turn several on at once: a call plays when any of them has it. When several calls wait, the list nearest the top plays first. Turning one on turns Everything off. Make and change them in the Library."
    >
      {rows.map((row) => (
        <ListToggle key={row.id} name={row.name} rule={row.rule} count={row.count} on={row.enabled} silent={row.silent} dim={everything} onToggle={() => store.act((now) => scanner.setListEnabled(row.id, !row.enabled, now))} />
      ))}
      <ListToggle name="Everything" rule="Every call, unknown talkgroups included" count="all" on={everything} dim={false} onToggle={() => store.act((now) => scanner.setEverything(!everything, now))} />
      <Button label="Edit in Library" onPress={() => router.navigate("/library")} />
    </CollapsiblePanel>
  );
}

function Priority({ store }: Props) {
  const { scanner } = store.session;
  const entries = scanner.priorityList();
  return (
    <CollapsiblePanel store={store} section="priority" title="Priority" summary={entries.length === 0 ? "None" : String(entries.length)} help="Priority calls play first. P1 cuts into a call with no priority.">
      {entries.length === 0 && <Say kind="small">Make a talkgroup priority from Now playing.</Say>}
      {entries.map(({ talkgroup, level }) => {
        const name = scanner.label(talkgroup);
        const next = level === 1 ? 2 : 1;
        return (
          <View key={talkgroup} style={styles.row}>
            <Icon name="star" size={18} colour={COLOUR.priority} />
            <Say style={styles.grow}>{name}</Say>
            <Button label={`P${level}`} about={`${name} is P${level}. Change to P${next}`} onPress={() => store.act((now) => scanner.setPriority(talkgroup, next, now))} />
            <IconButton icon="close" label={`Remove ${name} from priority`} onPress={() => store.act((now) => scanner.setPriority(talkgroup, 0, now))} />
          </View>
        );
      })}
    </CollapsiblePanel>
  );
}

function Avoided({ store }: Props) {
  const { scanner } = store.session;
  const { timed, never } = avoidRows(scanner, store.now());
  const unavoid = (talkgroup: number) => store.act((now) => scanner.unavoid(talkgroup, now));
  return (
    <CollapsiblePanel
      store={store}
      section="avoided"
      title="Avoided"
      summary={never.length === 0 ? `${timed.length} for now` : `${timed.length} for now · ${never.length} never`}
      help="Avoided talkgroups come back when their time is up. Never listen leaves a talkgroup out of every scan list."
    >
      <Say kind="small" colour={COLOUR.text} style={styles.heading}>
        For now
      </Say>
      {timed.length === 0 && <Say kind="small">Nothing avoided.</Say>}
      {timed.map((row) => (
        <View key={row.talkgroup} style={styles.row}>
          <Say style={styles.grow}>{row.name}</Say>
          <Say kind="mono">{row.left}</Say>
          <IconButton icon="close" label={`Stop avoiding ${row.name}`} onPress={() => unavoid(row.talkgroup)} />
        </View>
      ))}
      <Say kind="small" colour={COLOUR.text} style={styles.heading}>
        Never listen
      </Say>
      {never.length === 0 && <Say kind="small">None.</Say>}
      {never.map((row) => (
        <View key={row.talkgroup} style={styles.row}>
          <Icon name="avoid" size={18} colour={COLOUR.dim} />
          <Say style={styles.grow}>{row.name}</Say>
          <IconButton icon="close" label={`Listen to ${row.name} again`} onPress={() => unavoid(row.talkgroup)} />
        </View>
      ))}
    </CollapsiblePanel>
  );
}

/** A whole number of seconds that is taken when the field is left; the setting shows when it is not being edited. */
function Seconds(props: { label: string; value: number; min: number; max: number; onCommit: (value: string) => void }) {
  const [draft, setDraft] = useState<string | null>(null);
  const commit = () => {
    if (draft !== null && draft !== "") props.onCommit(draft);
    setDraft(null);
  };
  return (
    <View style={styles.row}>
      <View style={styles.grow}>
        <Say>{props.label}</Say>
        <Say kind="small">
          {props.min} to {props.max} seconds
        </Say>
      </View>
      <Field kind="number" label={`${props.label}, in seconds`} value={draft ?? String(props.value)} onChange={setDraft} onBlur={commit} style={styles.seconds} />
    </View>
  );
}

function Timings({ store }: Props) {
  const { scanner } = store.session;
  const { continueSeconds, delaySeconds } = scanner.settings;
  return (
    <CollapsiblePanel
      store={store}
      section="timing"
      title="Timing"
      summary={`Skip ${continueSeconds} s · delay ${delaySeconds} s`}
      help="A delay of 0 turns it off. Emergencies always cut in; a P1 talkgroup cuts in unless the one being waited on has a priority too."
    >
      <Seconds label="Skip passes a talkgroup over for" value={continueSeconds} min={MIN_CONTINUE_SECONDS} max={MAX_CONTINUE_SECONDS} onCommit={(value) => store.act(() => scanner.setContinueSeconds(value))} />
      <Seconds label="Delay: after a call, wait for a reply for" value={delaySeconds} min={0} max={MAX_DELAY_SECONDS} onCommit={(value) => store.act((now) => scanner.setDelaySeconds(value, now))} />
    </CollapsiblePanel>
  );
}

export function Listening({ store }: Props) {
  return (
    <>
      <ScanLists store={store} />
      <Priority store={store} />
      <Avoided store={store} />
      <Timings store={store} />
    </>
  );
}

const styles = StyleSheet.create({
  grow: { flex: 1, minWidth: 0 },
  row: { minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: 10, paddingVertical: 4 },
  heading: { fontWeight: "600" },
  seconds: { width: 76, textAlign: "center" },
});
