// Whether Android lets the app run on with the screen off.

import { useSyncExternalStore } from "react";
import { Alert, AppState } from "react-native";

import { native } from "../../modules/trunker-audio";

/** Read again when the user comes back from Android's question. */
function onReturn(listener: () => void): () => void {
  const subscription = AppState.addEventListener("change", listener);
  return () => subscription.remove();
}

export function useBatteryExempt(): { exempt: boolean; ask: () => void } {
  const exempt = useSyncExternalStore(onReturn, () => native.batteryExempt());
  const ask = () => {
    if (!native.askBatteryExemption()) Alert.alert("This phone has no such setting", "Look for the app in the phone's own battery settings.");
  };
  return { exempt, ask };
}
