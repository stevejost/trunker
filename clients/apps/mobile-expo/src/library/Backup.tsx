// Export the library to a file, and import one: a backup, and the way to
// another device where no account holds the library.

import { File, Paths } from "expo-file-system";
import { shareAsync } from "expo-sharing";
import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { addCategories, exportLibrary, importLibrary } from "@trunker/client-core";
import type { Library } from "@trunker/client-core";
import { backupText } from "@trunker/scanner-web/library/view.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { Button, Heading, Panel, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";
import { changeOf } from "./use-library.ts";

/** More than any library, in bytes: a file this large is something else. */
const MAX_FILE_BYTES = 5_000_000;

async function share(systemName: string, library: Library): Promise<void> {
  const file = new File(Paths.cache, `trunker-library-${systemName.replace(/[^\w-]+/g, "-")}.json`);
  file.create({ overwrite: true });
  file.write(exportLibrary(systemName, library));
  await shareAsync(file.uri, { mimeType: "application/json", dialogTitle: "Export your library" });
}

/** The text of a file the user picks; null when they pick none. */
async function pick(): Promise<{ name: string; text: string } | null> {
  const picked = await File.pickFileAsync({ mimeTypes: ["application/json", "text/plain", "application/octet-stream"] });
  if (picked.canceled) return null;
  const file = picked.result;
  return { name: file.name, text: file.size > MAX_FILE_BYTES ? "" : await file.text() };
}

export function Backup({ store }: { store: ScannerStore }) {
  const { scanner, systemName, profileStatus } = store.session;
  const change = changeOf(store);
  const [said, say] = useState("");
  const [replaced, setReplaced] = useState<Library | null>(null);
  if (systemName === null) return null;
  const { about, problem } = backupText(profileStatus, "device");
  const load = async () => {
    const file = await pick();
    if (file === null) return;
    const read = importLibrary(file.text, systemName);
    if ("problem" in read) return say(read.problem);
    setReplaced(scanner.library);
    // The table may have categories the file has never seen.
    change(() => addCategories(read.library, scanner.talkgroups.values()));
    say(`Imported ${file.name}.`);
  };
  const undo = (library: Library) => {
    change(() => library);
    setReplaced(null);
    say("Your library is back as it was.");
  };
  return (
    <Panel>
      <Heading title="Backup" />
      <Say kind="small">{about}</Say>
      {problem !== null && (
        <Say kind="small" colour={COLOUR.warning}>
          {problem}
        </Say>
      )}
      <View style={styles.buttons}>
        <Button label="Export" onPress={() => void share(systemName, scanner.library).catch(() => say("The library could not be exported."))} />
        <Button label="Import…" onPress={() => void load().catch(() => say("That file could not be read."))} />
        {replaced !== null && <Button label="Undo import" onPress={() => undo(replaced)} />}
      </View>
      {said !== "" && (
        <Say kind="small" colour={COLOUR.soft} accessibilityLiveRegion="polite">
          {said}
        </Say>
      )}
    </Panel>
  );
}

const styles = StyleSheet.create({ buttons: { flexDirection: "row", flexWrap: "wrap", gap: 8 } });
