// The scan list editor: its departments, its types when the talkgroup
// table gives any, and the talkgroups that makes, each with a tick to
// leave it out, or to pick it for a new list.

import { useMemo, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { OTHER_DEPARTMENT, copyList, departmentName, enableList, removeList, splitList, updateList } from "@trunker/client-core";
import type { ScanList } from "@trunker/client-core";
import { count, filterRows, listRows, listSentence, tableTypes, toggled } from "@trunker/scanner-web/library/view.ts";
import type { TalkgroupRow } from "@trunker/scanner-web/library/view.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { Button, Chip, Field, Panel, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";
import { NameField } from "./NameField.tsx";
import { TalkgroupTable, TickRow } from "./TalkgroupTable.tsx";
import { useRows } from "./use-library.ts";

/** `onSave`: save the edits and go back. */
export function ListEditor({ store, list, onSave }: { store: ScannerStore; list: ScanList; onSave: () => void }) {
  const { library, editLibrary: change } = store;
  const { id } = list;
  const rows = useRows(store);
  const [filter, setFilter] = useState("");
  /** The talkgroups picked for a new list; null while none is being made. */
  const [splitting, setSplitting] = useState<readonly number[] | null>(null);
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
  const moving = splitting === null ? [] : matched.filter((row) => splitting.includes(row.talkgroup)).map((row) => row.talkgroup);
  const shownNumbers = shown.map((row) => row.talkgroup);
  const allShown = shown.length > 0 && shownNumbers.every((talkgroup) => moving.includes(talkgroup));
  const pickShown = () => setSplitting(allShown ? moving.filter((talkgroup) => !shownNumbers.includes(talkgroup)) : [...new Set([...moving, ...shownNumbers])]);
  const split = () => {
    const made = splitList(library, id, moving, matched, `${list.name} (split)`);
    change(() => made.library);
    store.pick({ kind: "list", id: made.id });
  };
  // Cancel undoes a list that was never saved; deleting it would keep what its split took from another.
  const isNew = store.draft !== null && !store.draft.base.lists.some((other) => other.id === id);
  const remove = () =>
    Alert.alert("Delete this scan list?", `${list.name} goes; its talkgroups and departments stay.${store.draft === null ? "" : " Your other changes are saved too."}`, [
      { text: "Keep it", style: "cancel" },
      { text: "Delete", style: "destructive", onPress: () => (change((current) => removeList(current, id)), onSave()) },
    ]);

  const header = (
    <Panel style={styles.header}>
      <NameField label="Scan list name" name={list.name} onChange={(name) => update({ name })} />
      <View style={styles.wrap}>
        <Button label={list.enabled ? "Turn off" : "Turn on"} look={list.enabled ? "plain" : "strong"} onPress={() => change((current) => enableList(current, id, !list.enabled))} />
        <Button label="Copy" icon="copy" hint="Starts a wider or narrower list from this one" onPress={copy} />
        {!isNew && <Button label="Delete" icon="delete" look="danger" onPress={remove} />}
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
      {matched.length > 0 && splitting === null && <Button label="Split into a new list…" hint="Pick talkgroups to move to a new scan list" onPress={() => setSplitting([])} />}
      {splitting !== null && (
        <>
          <Say kind="small" colour={COLOUR.text} accessibilityLiveRegion="polite">
            {moving.length === 0 ? "Tick the talkgroups below to move them to a new list." : `${moving.length} of ${matched.length} picked`}
          </Say>
          <View style={styles.wrap}>
            <Button label={`${allShown ? "Clear" : "Pick"} all ${shown.length} shown`} disabled={shown.length === 0} onPress={pickShown} />
            <Button label="Don't split" onPress={() => setSplitting(null)} />
          </View>
        </>
      )}
    </Panel>
  );

  const detail = (row: TalkgroupRow) => [String(row.talkgroup), departmentName(library, row.department), row.type].filter((part) => part !== "").join(" · ");
  const pickRow = (row: TalkgroupRow) => (
    <TickRow row={row} ticked={moving.includes(row.talkgroup)} about={`Move ${row.name} to the new list`} detail={detail(row)} onTick={() => setSplitting((before) => toggled(before ?? [], row.talkgroup))} />
  );
  const renderRow = (row: TalkgroupRow) => (
    <TickRow
      row={row}
      ticked={!list.out.includes(row.talkgroup) && !row.never}
      disabled={row.never}
      about={`Include ${row.name} in this list`}
      detail={detail(row)}
      onTick={() => change((current) => updateList(current, id, { out: toggled(current.lists.find((other) => other.id === id)?.out ?? [], row.talkgroup) }))}
      aside={
        <Button
          label="Never"
          look={row.never ? "danger" : "plain"}
          about={row.never ? `Listen to ${row.name} again` : `Never listen to ${row.name}`}
          onPress={() => store.editNever(row.talkgroup, !row.never)}
          style={[styles.never, row.never && { backgroundColor: "#450A0A" }]}
        />
      }
    />
  );
  if (splitting === null) return <TalkgroupTable header={header} rows={shown} renderRow={renderRow} extra={library} />;
  return (
    <>
      <TalkgroupTable header={header} rows={shown} renderRow={pickRow} extra={splitting} />
      {/* In sight however far down the list the user ticks. */}
      <View style={styles.move}>
        <Button label={`Move ${count(moving.length, "talkgroup")} to a new list`} disabled={moving.length === 0} onPress={split} />
      </View>
    </>
  );
}

const styles = StyleSheet.create({
  header: { marginBottom: 8 },
  wrap: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  sentence: { backgroundColor: COLOUR.inset, borderRadius: 10, padding: 12, overflow: "hidden" },
  never: { paddingHorizontal: 10 },
  move: { paddingHorizontal: 12, paddingVertical: 8, backgroundColor: COLOUR.page },
});
