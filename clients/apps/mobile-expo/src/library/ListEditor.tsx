// The scan list editor: its departments, its types when the talkgroup
// table gives any, and the talkgroups that makes, each with a tick to
// leave it out.

import { useMemo, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { OTHER_DEPARTMENT, copyList, departmentName, removeList, updateList } from "@trunker/client-core";
import type { ScanList } from "@trunker/client-core";
import { filterRows, listRows, listSentence, tableTypes, toggled } from "@trunker/scanner-web/library/view.ts";
import type { TalkgroupRow } from "@trunker/scanner-web/library/view.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { Button, Chip, Field, Panel, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";
import { NameField } from "./NameField.tsx";
import { TalkgroupTable, TickRow } from "./TalkgroupTable.tsx";
import { changeOf, useRows } from "./use-library.ts";

/** `onGone`: the list was deleted. */
export function ListEditor({ store, list, onGone }: { store: ScannerStore; list: ScanList; onGone: () => void }) {
  const { scanner } = store.session;
  const { library } = scanner;
  const { id } = list;
  const change = changeOf(store);
  const rows = useRows(store);
  const [filter, setFilter] = useState("");
  const matched = useMemo(() => listRows(library, list, rows), [library, list, rows]);
  const shown = useMemo(() => filterRows(matched, filter), [matched, filter]);
  const types = useMemo(() => [...new Set([...tableTypes(rows), ...list.types])], [rows, list.types]);
  const chips = [...library.departments.map((department) => ({ department: department.id, name: department.name })), { department: OTHER_DEPARTMENT, name: "Not in a department" }];
  const update = (part: Partial<Omit<ScanList, "id">>) => change((current) => updateList(current, id, part));

  const copy = () => {
    const copied = copyList(library, id);
    change(() => copied.library);
    store.pick({ kind: "list", id: copied.id });
  };
  const remove = () =>
    Alert.alert("Delete this scan list?", `${list.name} goes; its talkgroups and departments stay.`, [
      { text: "Keep it", style: "cancel" },
      { text: "Delete", style: "destructive", onPress: () => (onGone(), change((current) => removeList(current, id))) },
    ]);

  const header = (
    <Panel style={styles.header}>
      <NameField label="Scan list name" name={list.name} onChange={(name) => update({ name })} />
      <View style={styles.wrap}>
        <Button label={list.enabled ? "Turn off" : "Turn on"} look={list.enabled ? "plain" : "strong"} onPress={() => store.act((now) => scanner.setListEnabled(id, !list.enabled, now))} />
        <Button label="Copy" icon="copy" hint="Starts a wider or narrower list from this one" onPress={copy} />
        <Button label="Delete" icon="delete" look="danger" onPress={remove} />
      </View>
      <Say kind="heading">Departments</Say>
      <View style={styles.wrap}>
        {chips.map(({ department, name }) => (
          <Chip key={department} label={name} on={list.departments.includes(department)} onPress={() => update({ departments: toggled(list.departments, department) })} />
        ))}
      </View>
      {types.length > 0 && (
        <>
          <Say kind="heading">Types</Say>
          <View style={styles.wrap}>
            <Chip label="Every type" on={list.types.length === 0} onPress={() => update({ types: [] })} />
            {types.map((type) => (
              <Chip key={type} label={type} on={list.types.includes(type)} onPress={() => update({ types: toggled(list.types, type) })} />
            ))}
          </View>
        </>
      )}
      <Say style={styles.sentence}>{listSentence(list, matched)}</Say>
      {matched.length > 0 && <Field kind="search" label="Find a talkgroup in this list" placeholder="Find a talkgroup in this list" value={filter} onChange={setFilter} />}
    </Panel>
  );

  const renderRow = (row: TalkgroupRow) => (
    <TickRow
      row={row}
      ticked={!list.out.includes(row.talkgroup) && !row.never}
      disabled={row.never}
      about={`Include ${row.name} in this list`}
      detail={[String(row.talkgroup), departmentName(library, row.department), row.type].filter((part) => part !== "").join(" · ")}
      onTick={() => change((current) => updateList(current, id, { out: toggled(current.lists.find((other) => other.id === id)?.out ?? [], row.talkgroup) }))}
      aside={
        <Button
          label="Never"
          look={row.never ? "danger" : "plain"}
          about={row.never ? `Listen to ${row.name} again` : `Never listen to ${row.name}`}
          onPress={() => store.act((now) => (row.never ? scanner.unavoid(row.talkgroup, now) : scanner.avoid(row.talkgroup, "always", now)))}
          style={[styles.never, row.never && { backgroundColor: "#450A0A" }]}
        />
      }
    />
  );
  return <TalkgroupTable header={header} rows={shown} renderRow={renderRow} extra={library} />;
}

const styles = StyleSheet.create({
  header: { marginBottom: 8 },
  wrap: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  sentence: { backgroundColor: COLOUR.inset, borderRadius: 10, padding: 12, overflow: "hidden" },
  never: { paddingHorizontal: 10 },
});
