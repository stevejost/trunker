// The Library tab's first screen: scan lists, departments, Never listen
// and the backup. A list or department opens on a screen of its own.

import { useRouter } from "expo-router";
import { Pressable, ScrollView, StyleSheet, View } from "react-native";

import { addDepartment, addList, reorderDepartment, reorderList } from "@trunker/client-core";
import type { Picked } from "@trunker/scanner-web/library/view.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { avoidRows, scanListRows } from "@trunker/scanner-web/scanner/view.ts";

import { Button, Heading, IconButton, Panel, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN, TOUCH } from "../ui/theme.ts";
import { useScanner } from "../ui/use-site.tsx";
import { Backup } from "./Backup.tsx";
import { changeOf, useRows } from "./use-library.ts";

/** Opens a list or department to edit. The store keeps which: another device's edits may renumber them. */
function useOpen(store: ScannerStore): (picked: Picked) => void {
  const router = useRouter();
  return (picked) => {
    store.pick(picked);
    router.navigate("/library/edit");
  };
}

function Row(props: { title: string; on?: boolean; detail?: string; warning?: string; count?: string; onOpen: () => void; order?: { first: boolean; last: boolean; onMove: (by: -1 | 1) => void } }) {
  const { title, order } = props;
  return (
    <View style={styles.row}>
      <Pressable onPress={props.onOpen} accessibilityRole="button" android_ripple={{ color: COLOUR.line }} style={({ pressed }) => [styles.open, pressed && { opacity: 0.7 }]}>
        <View style={styles.grow}>
          <Say style={{ fontWeight: "600" }}>
            {title}
            {props.on === true && (
              <Say kind="small" colour={COLOUR.playing} style={{ fontWeight: "600" }}>
                {"  "}ON
              </Say>
            )}
          </Say>
          {props.warning !== undefined ? (
            <Say kind="small" colour={COLOUR.warning}>
              {props.warning}
            </Say>
          ) : (
            props.detail !== undefined && <Say kind="small">{props.detail}</Say>
          )}
        </View>
        {props.count !== undefined && <Say kind="mono">{props.count}</Say>}
      </Pressable>
      {order !== undefined && (
        <>
          <IconButton icon="up" label={`Move ${title} up`} disabled={order.first} onPress={() => order.onMove(-1)} />
          <IconButton icon="down" label={`Move ${title} down`} disabled={order.last} onPress={() => order.onMove(1)} />
        </>
      )}
    </View>
  );
}

type PartProps = { store: ScannerStore; open: (picked: Picked) => void };

function Lists({ store, open }: PartProps) {
  const { scanner } = store.session;
  const change = changeOf(store);
  const rows = scanListRows(scanner);
  const add = () => {
    const { library, id } = addList(store.library, "New scan list");
    store.editLibrary(() => library);
    open({ kind: "list", id });
  };
  return (
    <Panel>
      <Heading title="Scan lists">
        <Button label="New" about="New scan list" onPress={add} />
      </Heading>
      <Say kind="small">What you want to hear. Turn several on at once on the Scanner tab. When several calls wait, the list nearest the top plays first.</Say>
      {rows.map((row, index) => (
        <Row
          key={row.id}
          title={row.name}
          on={row.enabled}
          detail={row.rule}
          count={row.count}
          {...(row.silent ? { warning: "Plays nothing yet: pick its departments" } : {})}
          onOpen={() => open({ kind: "list", id: row.id })}
          order={{ first: index === 0, last: index === rows.length - 1, onMove: (by) => change((library) => reorderList(library, row.id, by)) }}
        />
      ))}
      <Row title="Everything" on={scanner.library.everything} detail="Every call, unknown talkgroups included" onOpen={() => open({ kind: "everything" })} />
    </Panel>
  );
}

function Departments({ store, open }: PartProps) {
  const { library } = store.session.scanner;
  const change = changeOf(store);
  const counts = new Map<string, number>();
  for (const row of useRows(store)) counts.set(row.department, (counts.get(row.department) ?? 0) + 1);
  const add = () => {
    const added = addDepartment(store.library, "New department");
    store.editLibrary(() => added.library);
    open({ kind: "department", id: added.id });
  };
  const last = library.departments.length - 1;
  return (
    <Panel>
      <Heading title="Departments">
        <Button label="New" about="New department" onPress={add} />
      </Heading>
      <Say kind="small">Who talks. Open one to rename, split or merge it.</Say>
      {library.departments.length === 0 && <Say kind="small">The server has no talkgroup table to start from.</Say>}
      {library.departments.map(({ id, name }, index) => (
        <Row
          key={id}
          title={name}
          count={String(counts.get(id) ?? 0)}
          onOpen={() => open({ kind: "department", id })}
          order={{ first: index === 0, last: index === last, onMove: (by) => change((now) => reorderDepartment(now, id, by)) }}
        />
      ))}
    </Panel>
  );
}

function NeverListen({ store }: { store: ScannerStore }) {
  const { scanner } = store.session;
  const { never } = avoidRows(scanner, store.now());
  return (
    <Panel>
      <Heading title="Never listen" />
      <Say kind="small">Left out of every scan list, Everything included.</Say>
      {never.length === 0 && <Say kind="small">None.</Say>}
      {never.map((row) => (
        <View key={row.talkgroup} style={styles.row}>
          <Say style={styles.grow}>{row.name}</Say>
          <IconButton icon="close" label={`Listen to ${row.name} again`} onPress={() => store.act((now) => scanner.unavoid(row.talkgroup, now))} />
        </View>
      ))}
    </Panel>
  );
}

export function LibraryHome() {
  const store = useScanner();
  const open = useOpen(store);
  return (
    <ScrollView style={styles.page} contentContainerStyle={styles.column} contentInsetAdjustmentBehavior="automatic">
      <Lists store={store} open={open} />
      <Departments store={store} open={open} />
      <NeverListen store={store} />
      <Backup store={store} />
    </ScrollView>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12, gap: 12 },
  grow: { flex: 1, minWidth: 0 },
  row: { minHeight: TOUCH, flexDirection: "row", alignItems: "center" },
  open: { flex: 1, minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: 10, paddingVertical: 6 },
});
