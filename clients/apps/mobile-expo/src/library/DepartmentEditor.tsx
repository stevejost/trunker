// The department editor: rename it, set its service, move or split off
// talkgroups, merge it into another.

import { useMemo, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { DEPARTMENT_SERVICES, canRemoveDepartment, mergeDepartment, moveTalkgroups, removeDepartment, splitDepartment, updateDepartment } from "@trunker/client-core";
import type { Department } from "@trunker/client-core";
import { count, filterRows, toggled } from "@trunker/scanner-web/library/view.ts";
import type { TalkgroupRow } from "@trunker/scanner-web/library/view.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { SERVICE_LABEL } from "@trunker/scanner-web/scanner/view.ts";

import { Button, Chip, Field, Panel, Say, Sheet, SheetRow } from "../ui/kit.tsx";
import { NameField } from "./NameField.tsx";
import { TalkgroupTable, TickRow } from "./TalkgroupTable.tsx";
import { useRows } from "./use-library.ts";

/** `onSave`: save the edits and go back. */
export function DepartmentEditor({ store, department, onSave }: { store: ScannerStore; department: Department; onSave: () => void }) {
  const { library, editLibrary: change } = store;
  const { id, name } = department;
  const rows = useRows(store);
  const [filter, setFilter] = useState("");
  const [ticked, setTicked] = useState<readonly number[]>([]);
  const [said, say] = useState("");
  /** What the sheet of the other departments was opened for. */
  const [choosing, setChoosing] = useState<"move" | "merge" | null>(null);
  const mine = useMemo(() => rows.filter((row) => row.department === id), [rows, id]);
  const shown = useMemo(() => filterRows(mine, filter), [mine, filter]);
  const selected = mine.filter((row) => ticked.includes(row.talkgroup)).map((row) => row.talkgroup);
  const others = library.departments.filter((other) => other.id !== id);
  const users = library.lists.filter((list) => list.departments.includes(id)).map((list) => list.name);
  const shownNumbers = shown.map((row) => row.talkgroup);
  const allShown = shown.length > 0 && shownNumbers.every((talkgroup) => ticked.includes(talkgroup));
  const tickShown = () => setTicked(allShown ? selected.filter((talkgroup) => !shownNumbers.includes(talkgroup)) : [...new Set([...selected, ...shownNumbers])]);

  const choose = (other: Department) => {
    setChoosing(null);
    if (choosing === "merge") {
      change((current) => mergeDepartment(current, id, other.id));
      store.pick({ kind: "department", id: other.id });
      return;
    }
    change((current) => moveTalkgroups(current, selected, other.id));
    setTicked([]);
    say(`Moved ${count(selected.length, "talkgroup")} to ${other.name}.`);
  };
  const split = () => {
    const made = splitDepartment(library, id, selected, `${name} (split)`);
    change(() => made.library);
    store.pick({ kind: "department", id: made.id });
  };
  const remove = () =>
    Alert.alert("Delete this department?", `${name} is empty.${store.draft === null ? "" : " Your other changes are saved too."}`, [
      { text: "Keep it", style: "cancel" },
      { text: "Delete", style: "destructive", onPress: () => (change((current) => removeDepartment(current, id)), onSave()) },
    ]);

  const header = (
    <Panel style={styles.space}>
      <NameField label="Department name" name={name} onChange={(next) => change((current) => updateDepartment(current, id, { name: next }))} />
      <Say kind="small">
        {department.categories.length > 0 ? `From the talkgroup table: ${department.categories.join(", ")}. ` : "Made by you. "}
        {users.length > 0 ? `In scan lists: ${users.join(", ")}.` : "In no scan list yet."}
      </Say>
      <Say kind="heading">Service</Say>
      <View style={styles.wrap}>
        <Chip label="From its types" on={department.service === null} onPress={() => change((current) => updateDepartment(current, id, { service: null }))} />
        {DEPARTMENT_SERVICES.map((service) => (
          <Chip key={service} label={SERVICE_LABEL[service]} on={department.service === service} onPress={() => change((current) => updateDepartment(current, id, { service }))} />
        ))}
      </View>
      <Say kind="heading">Talkgroups</Say>
      {mine.length === 0 ? (
        <Say kind="small">None here. Move some in from another department.</Say>
      ) : (
        <>
          <Field kind="search" label="Filter talkgroups" placeholder="Filter, such as: tac b" value={filter} onChange={setFilter} />
          <Say kind="small" accessibilityLiveRegion="polite">
            {said !== "" && selected.length === 0 ? said : `${selected.length} of ${mine.length} selected`}
          </Say>
          <View style={styles.wrap}>
            <Button label={`${allShown ? "Clear" : "Select"} all ${shown.length} shown`} disabled={shown.length === 0} onPress={tickShown} />
            <Button label="Move selected to…" disabled={selected.length === 0 || others.length === 0} onPress={() => setChoosing("move")} />
            <Button label="Split into new department" hint="They stay in every scan list that has this department" disabled={selected.length === 0} onPress={split} />
          </View>
        </>
      )}
    </Panel>
  );
  const footer = (
    <Panel style={styles.space}>
      <Say kind="small">Merging moves every talkgroup, and your scan lists follow.</Say>
      <Button label={`Merge ${name} into…`} disabled={others.length === 0} onPress={() => setChoosing("merge")} />
      {canRemoveDepartment(library, id) && <Button label="Delete department" icon="delete" look="danger" onPress={remove} />}
    </Panel>
  );
  const renderRow = (row: TalkgroupRow) => (
    <TickRow
      row={row}
      ticked={ticked.includes(row.talkgroup)}
      about={`Select ${row.name}`}
      detail={[String(row.talkgroup), row.type].filter((part) => part !== "").join(" · ")}
      onTick={() => setTicked((before) => toggled(before, row.talkgroup))}
    />
  );
  return (
    <>
      <TalkgroupTable header={header} footer={footer} rows={shown} renderRow={renderRow} extra={ticked} />
      {choosing !== null && (
        <Sheet title={choosing === "merge" ? `Merge ${name} into` : `Move ${count(selected.length, "talkgroup")} to`} onClose={() => setChoosing(null)}>
          {others.map((other) => (
            <SheetRow key={other.id} label={other.name} onPress={() => choose(other)} />
          ))}
        </Sheet>
      )}
    </>
  );
}

const styles = StyleSheet.create({
  space: { marginVertical: 8 },
  wrap: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
});
