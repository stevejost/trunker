// A panel whose heading opens and collapses it, as the website's: the
// choice is remembered on this phone.

import type { ReactNode } from "react";
import { Alert, Pressable, StyleSheet, View } from "react-native";

import type { Section } from "@trunker/scanner-web/scanner/layout.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { Icon, Panel, Say } from "./kit.tsx";
import { COLOUR, TOUCH } from "./theme.ts";

export function CollapsiblePanel(props: {
  store: ScannerStore;
  section: Section;
  title: string;
  /** Beside the heading while collapsed. */
  summary: string;
  /** Beside the heading while open. */
  note?: string;
  /** Explains the panel, behind its "?". */
  help: string;
  /** Fills the height it is given. */
  fill?: boolean;
  children: ReactNode;
}) {
  const { store, section, title } = props;
  const open = store.layout.isOpen(section);
  const beside = open ? props.note : props.summary;
  return (
    <Panel style={[styles.panel, props.fill === true && open && styles.fill]}>
      <View style={styles.head}>
        <Pressable onPress={() => store.setOpen(section, !open)} accessibilityRole="button" accessibilityLabel={title} accessibilityState={{ expanded: open }} style={styles.title}>
          <Icon name={open ? "down" : "next"} size={18} colour={COLOUR.dim} />
          <Say kind="heading" numberOfLines={1}>
            {title}
          </Say>
          {beside !== undefined && (
            <Say kind="small" numberOfLines={1} style={styles.beside}>
              {beside}
            </Say>
          )}
        </Pressable>
        {open && (
          <Pressable onPress={() => Alert.alert(title, props.help)} accessibilityRole="button" accessibilityLabel={`About ${title}`} hitSlop={10} style={styles.help}>
            <Say kind="small" style={{ fontWeight: "600" }}>
              ?
            </Say>
          </Pressable>
        )}
      </View>
      {open && props.children}
    </Panel>
  );
}

const styles = StyleSheet.create({
  panel: { paddingVertical: 6 },
  fill: { flex: 1 },
  head: { flexDirection: "row", alignItems: "center", gap: 10 },
  title: { flex: 1, minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: 6 },
  beside: { flex: 1, textAlign: "right" },
  help: { width: 28, height: 28, borderRadius: 14, borderWidth: 1, borderColor: COLOUR.edge, alignItems: "center", justifyContent: "center" },
});
