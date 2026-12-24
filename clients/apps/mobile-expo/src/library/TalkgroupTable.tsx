// A long list of talkgroups under an editor's own controls: only the rows
// in sight are drawn.

import type { ReactElement } from "react";
import { FlatList, Platform, KeyboardAvoidingView, Pressable, StyleSheet, View } from "react-native";

import type { TalkgroupRow } from "@trunker/scanner-web/library/view.ts";

import { Icon, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN, TOUCH } from "../ui/theme.ts";

/** A talkgroup with a tick; `aside` is what else the row holds. */
export function TickRow(props: { row: TalkgroupRow; ticked: boolean; disabled?: boolean; about: string; detail: string; onTick: () => void; aside?: ReactElement }) {
  const { row, ticked, disabled = false } = props;
  const colour = ticked ? COLOUR.text : COLOUR.dim;
  return (
    <View style={styles.row}>
      <Pressable
        onPress={props.onTick}
        disabled={disabled}
        accessibilityRole="checkbox"
        accessibilityLabel={props.about}
        accessibilityState={{ checked: ticked, disabled }}
        android_ripple={{ color: COLOUR.line }}
        style={styles.press}
      >
        <View style={[styles.box, ticked && styles.ticked]}>{ticked && <Icon name="check" size={18} colour={COLOUR.page} />}</View>
        <View style={styles.name}>
          <Say colour={colour}>{row.name}</Say>
          {row.description !== "" && row.description !== row.name && <Say kind="small">{row.description}</Say>}
          <Say kind="small">{props.detail}</Say>
        </View>
      </Pressable>
      {props.aside}
    </View>
  );
}

export function TalkgroupTable(props: { header: ReactElement; footer?: ReactElement; rows: readonly TalkgroupRow[]; renderRow: (row: TalkgroupRow) => ReactElement; extra: unknown }) {
  return (
    <KeyboardAvoidingView behavior={Platform.OS === "ios" ? "padding" : "height"} style={styles.page}>
      <FlatList
        data={props.rows}
        extraData={props.extra}
        keyExtractor={(row) => String(row.talkgroup)}
        renderItem={({ item }) => props.renderRow(item)}
        ListHeaderComponent={props.header}
        ListFooterComponent={props.footer}
        keyboardShouldPersistTaps="handled"
        contentInsetAdjustmentBehavior="automatic"
        contentContainerStyle={styles.column}
      />
    </KeyboardAvoidingView>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12 },
  row: { flexDirection: "row", alignItems: "center", gap: 8, borderBottomWidth: 1, borderBottomColor: COLOUR.line },
  press: { flex: 1, minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: 12, paddingVertical: 8 },
  box: { width: 24, height: 24, borderRadius: 6, borderWidth: 2, borderColor: COLOUR.edge, alignItems: "center", justifyContent: "center" },
  ticked: { backgroundColor: COLOUR.bright, borderColor: COLOUR.bright },
  name: { flex: 1, minWidth: 0 },
});
