import { Stack } from "expo-router";

/** Back always leads to the Profile's first screen. */
export const unstable_settings = { anchor: "index" };

export default function ProfileLayout() {
  return (
    <Stack>
      <Stack.Screen name="index" options={{ title: "Profile" }} />
      <Stack.Screen name="diagnostics" options={{ title: "Diagnostics" }} />
    </Stack>
  );
}
