// Why playing stopped, and the log behind it (diagnostics.ts).

import { useState } from "react";
import { Platform, ScrollView, StyleSheet, View } from "react-native";

import { native } from "../../modules/trunker-audio";
import { pickerProblem } from "../clerk.tsx";
import { parseLog, verdict } from "../diagnostics.ts";
import { Button, Panel, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN, MONO } from "../ui/theme.ts";

/** Lines shown, newest first; sharing sends the whole log. */
const LINES_SHOWN = 200;

function read(): string {
  try {
    return native.readLog();
  } catch {
    return "";
  }
}

export function DiagnosticsScreen() {
  const [log, setLog] = useState(read);
  const lines = log.trimEnd().split("\n").reverse().slice(0, LINES_SHOWN).join("\n");
  const clear = () => {
    try {
      native.clearLog();
    } finally {
      setLog(read());
    }
  };
  return (
    <ScrollView style={styles.page} contentContainerStyle={styles.column} contentInsetAdjustmentBehavior="automatic">
      <Panel>
        <Say>{verdict(parseLog(log), Platform.OS === "ios")}</Say>
        <View style={styles.buttons}>
          <Button label="Refresh" onPress={() => setLog(read())} />
          <Button label="Share log" onPress={() => native.shareLog()} />
          <Button label="Clear" onPress={clear} />
        </View>
        <Say kind="small">The log holds times, states and counts. It has no server, account, talkgroup or unit in it.</Say>
        {pickerProblem !== null && <Say kind="small">Google's account picker failed, so its page was used: {pickerProblem}</Say>}
      </Panel>
      <Say selectable kind="small" style={styles.log}>
        {lines === "" ? "The log is empty." : lines}
      </Say>
    </ScrollView>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12, gap: 12 },
  buttons: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  log: { fontFamily: MONO, fontSize: 12, backgroundColor: COLOUR.inset, borderRadius: 12, padding: 12, overflow: "hidden" },
});
