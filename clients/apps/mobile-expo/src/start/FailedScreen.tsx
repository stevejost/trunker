// When a screen could not be drawn: a way on, instead of a blank page.

import { useEffect } from "react";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { native } from "../../modules/trunker-audio";
import { Button, Say } from "../ui/kit.tsx";
import { StartPage } from "./StartPage.tsx";

export function FailedScreen({ onRetry }: { onRetry: () => void }) {
  useEffect(() => native.noteError("screen"), []);
  return (
    <SafeAreaProvider>
      <StartPage>
        <Say accessibilityLiveRegion="assertive">Something went wrong on this screen. Audio goes on playing.</Say>
        <Button label="Show the scanner" look="strong" onPress={onRetry} />
      </StartPage>
    </SafeAreaProvider>
  );
}
