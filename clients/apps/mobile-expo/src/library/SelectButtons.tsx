// Select all and Select none, for the talkgroups the filter shows.

import { StyleSheet, View } from "react-native";

import { selectLabels } from "@trunker/scanner-web/library/view.ts";

import { Button } from "../ui/kit.tsx";

export function SelectButtons(props: { shown: number; filter: string; onSelect: (on: boolean) => void }) {
  const { all, none } = selectLabels(props.shown, props.filter);
  return (
    <View style={styles.wrap}>
      <Button label={all} disabled={props.shown === 0} onPress={() => props.onSelect(true)} />
      <Button label={none} disabled={props.shown === 0} onPress={() => props.onSelect(false)} />
    </View>
  );
}

const styles = StyleSheet.create({
  wrap: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
});
