// The app's small pieces: text, icons, badges, buttons, panels, the sheet.

import { SymbolView } from "expo-symbols";
import type { SymbolViewProps } from "expo-symbols";
import { useState } from "react";
import type { ReactNode } from "react";
import { Modal, Pressable, ScrollView, StyleSheet, Text, TextInput, View } from "react-native";
import type { StyleProp, TextProps, TextStyle, ViewStyle } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { SERVICE_LABEL } from "@trunker/scanner-web/scanner/view.ts";
import type { Service } from "@trunker/scanner-web/scanner/view.ts";

import { COLOUR, COLUMN, MAX_SCALE, MONO, SERVICE_COLOUR, TOUCH } from "./theme.ts";

/** Each icon's name in iOS's and Android's own symbols. */
const ICONS = {
  avoid: { ios: "nosign", android: "block" },
  battery: { ios: "battery.100", android: "battery_full" },
  check: { ios: "checkmark", android: "check" },
  close: { ios: "xmark", android: "close" },
  copy: { ios: "doc.on.doc", android: "content_copy" },
  delete: { ios: "trash", android: "delete" },
  down: { ios: "chevron.down", android: "keyboard_arrow_down" },
  hold: { ios: "lock.fill", android: "lock" },
  muted: { ios: "speaker.slash.fill", android: "volume_off" },
  next: { ios: "chevron.right", android: "chevron_right" },
  patch: { ios: "link", android: "link" },
  play: { ios: "play.fill", android: "play_arrow" },
  replay: { ios: "arrow.counterclockwise", android: "replay" },
  save: { ios: "magnifyingglass", android: "search" },
  skip: { ios: "forward.end.fill", android: "skip_next" },
  sound: { ios: "speaker.wave.2.fill", android: "volume_up" },
  stop: { ios: "stop.fill", android: "stop" },
  star: { ios: "star.fill", android: "star" },
  up: { ios: "chevron.up", android: "keyboard_arrow_up" },
} as const satisfies Record<string, SymbolViewProps["name"]>;

export type IconName = keyof typeof ICONS;

/** Decoration only: whatever has an icon says what it is in words too. */
export function Icon(props: { name: IconName; size?: number; colour?: string }) {
  const size = props.size ?? 20;
  return (
    <View accessibilityElementsHidden importantForAccessibility="no-hide-descendants" style={{ width: size, height: size }}>
      <SymbolView name={ICONS[props.name]} size={size} tintColor={props.colour ?? COLOUR.text} />
    </View>
  );
}

type TextKind = "title" | "heading" | "body" | "small" | "mono";

export function Say(props: TextProps & { kind?: TextKind; colour?: string }) {
  const { kind = "body", colour, style, ...rest } = props;
  return <Text {...rest} style={[text[kind], colour === undefined ? null : { color: colour }, style]} />;
}

export function ServiceBadge(props: { service: Service }) {
  const [ground, letters] = SERVICE_COLOUR[props.service];
  return <Badge label={SERVICE_LABEL[props.service]} ground={ground} colour={letters} />;
}

export function EmergencyBadge() {
  return <Badge label="EMERGENCY" ground={COLOUR.emergency} colour="#FFFFFF" />;
}

function Badge(props: { label: string; ground: string; colour: string }) {
  return (
    <Text maxFontSizeMultiplier={MAX_SCALE} style={[styles.badge, { backgroundColor: props.ground, color: props.colour }]}>
      {props.label}
    </Text>
  );
}

/** "★ P1" in priority yellow. */
export function PriorityMark(props: { level: number }) {
  if (props.level === 0) return null;
  return (
    <Text maxFontSizeMultiplier={MAX_SCALE} accessibilityLabel={`Priority ${props.level}`} style={styles.priority}>
      ★ P{props.level}
    </Text>
  );
}

export type ButtonLook = "plain" | "strong" | "danger";

export function Button(props: {
  label: string;
  onPress: () => void;
  icon?: IconName;
  iconColour?: string;
  look?: ButtonLook;
  disabled?: boolean;
  /** For a button that is on or off. */
  on?: boolean;
  /** What a screen reader says, where the label alone is not enough. */
  about?: string;
  /** What it does, or why it cannot be pressed. */
  hint?: string;
  style?: StyleProp<ViewStyle>;
}) {
  const { look = "plain", disabled = false, on } = props;
  const strong = look === "strong" || on === true;
  const colour = strong ? COLOUR.page : look === "danger" ? COLOUR.danger : COLOUR.text;
  return (
    <Pressable
      onPress={props.onPress}
      disabled={disabled}
      accessibilityRole="button"
      accessibilityLabel={props.about ?? props.label}
      accessibilityHint={props.hint}
      accessibilityState={{ disabled, ...(on === undefined ? {} : { selected: on }) }}
      android_ripple={{ color: strong ? "#D4D4D8" : COLOUR.edge }}
      style={({ pressed }) => [styles.button, strong && styles.strong, look === "danger" && styles.danger, disabled && styles.disabled, pressed && styles.pressed, props.style]}
    >
      {props.icon !== undefined && <Icon name={props.icon} colour={props.iconColour ?? colour} />}
      <Text numberOfLines={2} maxFontSizeMultiplier={MAX_SCALE} style={[styles.buttonText, { color: colour }]}>
        {props.label}
      </Text>
    </Pressable>
  );
}

export function IconButton(props: { icon: IconName; label: string; onPress: () => void; disabled?: boolean; on?: boolean; colour?: string }) {
  const { disabled = false, on } = props;
  return (
    <Pressable
      onPress={props.onPress}
      disabled={disabled}
      accessibilityRole="button"
      accessibilityLabel={props.label}
      accessibilityState={{ disabled, ...(on === undefined ? {} : { selected: on }) }}
      android_ripple={{ color: COLOUR.edge, borderless: true }}
      style={({ pressed }) => [styles.iconButton, disabled && styles.faint, pressed && styles.pressed]}
    >
      <Icon name={props.icon} colour={props.colour ?? COLOUR.dim} />
    </Pressable>
  );
}

/** A chip that is on or off: a department, a type, a service. */
export function Chip(props: { label: string; on: boolean; onPress: () => void }) {
  return (
    <Pressable
      onPress={props.onPress}
      accessibilityRole="checkbox"
      accessibilityLabel={props.label}
      accessibilityState={{ checked: props.on }}
      hitSlop={4}
      style={({ pressed }) => [styles.chip, props.on && styles.strong, pressed && styles.pressed]}
    >
      <Text style={{ color: props.on ? COLOUR.page : COLOUR.soft, fontSize: 15, fontWeight: "500" }}>{props.label}</Text>
    </Pressable>
  );
}

export function Panel(props: { children: ReactNode; style?: StyleProp<ViewStyle> }) {
  return <View style={[styles.panel, props.style]}>{props.children}</View>;
}

/** A panel's heading, with something beside it. */
export function Heading(props: { title: string; children?: ReactNode }) {
  return (
    <View style={styles.heading}>
      <Say kind="heading" accessibilityRole="header" style={styles.grow}>
        {props.title}
      </Say>
      {props.children}
    </View>
  );
}

/** A row that leads somewhere. */
export function LinkRow(props: { title: string; detail?: string; onPress: () => void }) {
  return (
    <Pressable onPress={props.onPress} accessibilityRole="button" android_ripple={{ color: COLOUR.line }} style={({ pressed }) => [styles.row, pressed && styles.pressed]}>
      <View style={styles.grow}>
        <Say>{props.title}</Say>
        {props.detail !== undefined && <Say kind="small">{props.detail}</Say>}
      </View>
      <Icon name="next" colour={COLOUR.dim} />
    </Pressable>
  );
}

/** One line of text to type; `onDone` when the keyboard's button is pressed. */
export function Field(props: { label: string; value: string; onChange: (value: string) => void; placeholder?: string; kind?: "url" | "search" | "number"; onDone?: () => void; onFocus?: () => void; onBlur?: () => void; style?: StyleProp<TextStyle> }) {
  const { kind } = props;
  const [focused, setFocused] = useState(false);
  return (
    <TextInput
      accessibilityLabel={props.label}
      value={props.value}
      onChangeText={props.onChange}
      placeholder={props.placeholder}
      placeholderTextColor="#71717A"
      keyboardAppearance="dark"
      keyboardType={kind === "url" ? "url" : kind === "number" ? "number-pad" : "default"}
      inputMode={kind === "url" ? "url" : kind === "number" ? "numeric" : kind === "search" ? "search" : "text"}
      autoCapitalize={kind === undefined ? "words" : "none"}
      autoCorrect={false}
      onFocus={() => {
        setFocused(true);
        props.onFocus?.();
      }}
      onBlur={() => {
        setFocused(false);
        props.onBlur?.();
      }}
      onSubmitEditing={props.onDone}
      selectionColor={COLOUR.playing}
      style={[styles.field, focused && { borderColor: COLOUR.dim }, props.style]}
    />
  );
}

/** A sheet from the bottom of the screen; a press beside it, or Back, closes it. */
export function Sheet(props: { title: string; onClose: () => void; children: ReactNode }) {
  const insets = useSafeAreaInsets();
  return (
    <Modal transparent animationType="fade" statusBarTranslucent navigationBarTranslucent onRequestClose={props.onClose}>
      <View style={styles.sheetPage}>
        <Pressable accessibilityRole="button" accessibilityLabel="Close" onPress={props.onClose} style={StyleSheet.absoluteFill} />
        <View accessibilityViewIsModal style={[styles.sheet, { paddingBottom: insets.bottom + 12 }]}>
          <Say kind="small" style={styles.sheetTitle}>
            {props.title}
          </Say>
          <ScrollView bounces={false}>{props.children}</ScrollView>
        </View>
      </View>
    </Modal>
  );
}

/** One choice in a sheet. */
export function SheetRow(props: { label: string; onPress: () => void; danger?: boolean }) {
  return (
    <Pressable onPress={props.onPress} accessibilityRole="button" android_ripple={{ color: COLOUR.edge }} style={({ pressed }) => [styles.sheetRow, pressed && styles.pressed]}>
      <Say colour={props.danger === true ? COLOUR.danger : COLOUR.text} style={props.danger === true && { fontWeight: "600" }}>
        {props.label}
      </Say>
    </Pressable>
  );
}

const text = StyleSheet.create({
  title: { color: COLOUR.text, fontSize: 24, fontWeight: "700" },
  heading: { color: COLOUR.text, fontSize: 17, fontWeight: "600" },
  body: { color: COLOUR.text, fontSize: 16, lineHeight: 22 },
  small: { color: COLOUR.dim, fontSize: 14, lineHeight: 19 },
  mono: { color: COLOUR.dim, fontSize: 14, fontFamily: MONO, fontVariant: ["tabular-nums"] },
});

const styles = StyleSheet.create({
  grow: { flex: 1, minWidth: 0 },
  badge: { fontSize: 11, fontWeight: "700", letterSpacing: 0.8, paddingHorizontal: 6, paddingVertical: 2, borderRadius: 5, overflow: "hidden" },
  priority: { color: COLOUR.priority, fontSize: 12, fontWeight: "600", fontFamily: MONO },
  button: { minHeight: TOUCH, flexDirection: "row", alignItems: "center", justifyContent: "center", gap: 8, paddingHorizontal: 16, paddingVertical: 8, borderRadius: 12, borderWidth: 1, borderColor: COLOUR.edge, backgroundColor: COLOUR.line, overflow: "hidden" },
  buttonText: { fontSize: 16, fontWeight: "600", flexShrink: 1, textAlign: "center" },
  strong: { backgroundColor: COLOUR.bright, borderColor: COLOUR.bright },
  danger: { borderColor: "#7F1D1D" },
  disabled: { opacity: 0.45 },
  faint: { opacity: 0.25 },
  pressed: { opacity: 0.7 },
  iconButton: { width: TOUCH, height: TOUCH, alignItems: "center", justifyContent: "center" },
  chip: { minHeight: 40, justifyContent: "center", paddingHorizontal: 14, borderRadius: 20, borderWidth: 1, borderColor: COLOUR.edge, backgroundColor: COLOUR.panel },
  panel: { backgroundColor: COLOUR.panel, borderColor: COLOUR.line, borderWidth: 1, borderRadius: 16, padding: 16, gap: 10 },
  heading: { flexDirection: "row", alignItems: "center", gap: 8 },
  row: { minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: 12, paddingVertical: 6 },
  field: { minHeight: TOUCH, color: COLOUR.text, fontSize: 16, paddingHorizontal: 14, paddingVertical: 8, borderRadius: 12, borderWidth: 1, borderColor: COLOUR.edge, backgroundColor: COLOUR.inset },
  sheetPage: { flex: 1, justifyContent: "flex-end", alignItems: "center", backgroundColor: "rgba(0,0,0,0.6)" },
  sheet: { width: "100%", maxWidth: COLUMN, maxHeight: "75%", backgroundColor: COLOUR.line, borderTopLeftRadius: 20, borderTopRightRadius: 20, paddingTop: 16, paddingHorizontal: 8 },
  sheetTitle: { paddingHorizontal: 14, paddingBottom: 6 },
  sheetRow: { minHeight: 52, justifyContent: "center", paddingHorizontal: 14, borderRadius: 12 },
});
