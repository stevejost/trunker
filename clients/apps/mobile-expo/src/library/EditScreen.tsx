// The list, the department or Everything the user opened in the Library.

import { Stack, useFocusEffect, useRouter } from "expo-router";
import { useCallback, useRef } from "react";
import { ScrollView, StyleSheet } from "react-native";

import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { Button, Panel, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN } from "../ui/theme.ts";
import { useScanner } from "../ui/use-site.tsx";
import { DepartmentEditor } from "./DepartmentEditor.tsx";
import { ListEditor } from "./ListEditor.tsx";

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

export function EditScreen() {
  const store = useScanner();
  const router = useRouter();
  const { library } = store.session.scanner;
  const { picked } = store;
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

  const title = list !== undefined ? "Scan list" : department !== undefined ? "Department" : "Everything";
  return (
    <>
      <Stack.Screen options={{ title: found ? title : "" }} />
      {picked?.kind === "everything" && <Everything store={store} />}
      {list !== undefined && <ListEditor key={list.id} store={store} list={list} onGone={back} />}
      {department !== undefined && <DepartmentEditor key={department.id} store={store} department={department} onGone={back} />}
    </>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12 },
});
