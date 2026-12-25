// The list, the department or Everything the user opened in the Library.
// Edits to a list or department are a draft until Save; leaving with some
// asks first, by Back or by another tab.

import { Stack, useFocusEffect, usePreventRemove, useRouter } from "expo-router";
import { useCallback, useRef } from "react";
import { Alert, ScrollView, StyleSheet, View } from "react-native";

import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { Button, Panel, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN } from "../ui/theme.ts";
import { useScanner } from "../ui/use-site.tsx";
import { DepartmentEditor } from "./DepartmentEditor.tsx";
import { ListEditor } from "./ListEditor.tsx";
import { SaveBar } from "./SaveBar.tsx";

function Everything({ store }: { store: ScannerStore }) {
  const { scanner } = store.session;
  const on = scanner.library.everything;
  return (
    <ScrollView style={styles.page} contentContainerStyle={styles.column} contentInsetAdjustmentBehavior="automatic">
      <Panel>
        <Say>Plays every call on the system, including talkgroups that are not in a department. Turning on a scan list turns this off.</Say>
        <Say kind="small">Never-listen talkgroups stay silent here too. Encrypted calls are labelled and never play.</Say>
        <Button label={on ? "Turn off" : "Turn on"} look={on ? "plain" : "strong"} onPress={() => store.act((now) => scanner.setEverything(!on, now))} />
      </Panel>
    </ScrollView>
  );
}

/** Ask what becomes of the unsaved edits; `then` once they are saved or dropped. */
function askToSave(store: ScannerStore, then: () => void, stay: () => void): void {
  Alert.alert(
    "Save your changes?",
    "They play once they are saved.",
    [
      { text: "Keep editing", style: "cancel", onPress: stay },
      { text: "Discard", style: "destructive", onPress: () => (store.discardLibrary(), then()) },
      { text: "Save", onPress: () => (store.saveLibrary(), then()) },
    ],
    { cancelable: false },
  );
}

export function EditScreen() {
  const store = useScanner();
  const router = useRouter();
  const { library, picked } = store;
  const unsaved = store.draft !== null;
  const list = picked?.kind === "list" ? library.lists.find((other) => other.id === picked.id) : undefined;
  const department = picked?.kind === "department" ? library.departments.find((other) => other.id === picked.id) : undefined;
  const found = picked?.kind === "everything" || list !== undefined || department !== undefined;

  // Once only: a delete here goes back itself, and another device may delete it too.
  const left = useRef(false);
  const back = useCallback(() => {
    if (left.current) return;
    left.current = true;
    router.dismissTo("/library");
  }, [router]);
  useFocusEffect(useCallback(() => (found ? undefined : back()), [found, back]));

  const allowLeaving = usePreventRemove(unsaved, ({ repeat }) => {
    const go = () => {
      left.current = true; // a new list that is dropped would go back once more
      repeat();
    };
    askToSave(store, go, () => {});
  });
  const leave = (settle: () => void) => {
    allowLeaving();
    settle();
    back();
  };
  // Another tab: this screen stays as it was behind it, so the question comes there.
  useFocusEffect(
    useCallback(
      () => () => {
        if (store.draft !== null && !left.current) askToSave(store, () => {}, () => router.navigate("/library/edit"));
      },
      [store, router],
    ),
  );

  const title = list !== undefined ? "Scan list" : department !== undefined ? "Department" : "Everything";
  return (
    <>
      <Stack.Screen options={{ title: found ? title : "" }} />
      {picked?.kind === "everything" && <Everything store={store} />}
      {(list !== undefined || department !== undefined) && (
        <View style={styles.page}>
          {list !== undefined && <ListEditor key={list.id} store={store} list={list} onSave={() => leave(store.saveLibrary)} />}
          {department !== undefined && <DepartmentEditor key={department.id} store={store} department={department} onSave={() => leave(store.saveLibrary)} />}
          <SaveBar unsaved={unsaved} onSave={() => leave(store.saveLibrary)} onCancel={() => leave(store.discardLibrary)} />
        </View>
      )}
    </>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12 },
});
