import { Stack } from "expo-router";

/** Back always leads to the Library's first screen. */
export const unstable_settings = { anchor: "index" };

export default function LibraryLayout() {
  return (
    <Stack>
      <Stack.Screen name="index" options={{ title: "Library" }} />
      <Stack.Screen name="edit" options={{ title: "" }} />
    </Stack>
  );
}
