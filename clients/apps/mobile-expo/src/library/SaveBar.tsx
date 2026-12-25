// Save and Cancel, under an editor and always in sight.

import { Platform, StyleSheet, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { Button, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN } from "../ui/theme.ts";

/** Android's tab bar is below the screen; iOS's lies over it. */
const EDGES = Platform.OS === "ios" ? (["bottom"] as const) : [];

export function SaveBar(props: { unsaved: boolean; onSave: () => void; onCancel: () => void }) {
  const { unsaved } = props;
  return (
    <SafeAreaView edges={EDGES} style={styles.bar}>
      <View style={styles.row}>
        <Say kind="small" colour={unsaved ? COLOUR.warning : COLOUR.dim} accessibilityLiveRegion="polite" style={styles.text}>
          {unsaved ? "Not saved yet" : "No changes"}
        </Say>
        <Button label="Cancel" about="Cancel changes" onPress={props.onCancel} />
        <Button label="Save" look="strong" disabled={!unsaved} hint="Your changes play once they are saved" onPress={props.onSave} style={styles.save} />
      </View>
    </SafeAreaView>
  );
}

const styles = StyleSheet.create({
  bar: { backgroundColor: COLOUR.bar, borderTopWidth: 1, borderTopColor: COLOUR.line },
  row: { width: "100%", maxWidth: COLUMN, alignSelf: "center", flexDirection: "row", alignItems: "center", gap: 10, paddingHorizontal: 12, paddingVertical: 8 },
  text: { flex: 1, minWidth: 0 },
  save: { minWidth: 104 },
});
