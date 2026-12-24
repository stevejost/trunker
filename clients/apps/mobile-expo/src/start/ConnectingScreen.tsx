// While the remembered server has not answered yet.

import { ActivityIndicator } from "react-native";

import { siteStore } from "../app-site.ts";
import { Button, Say } from "../ui/kit.tsx";
import { COLOUR } from "../ui/theme.ts";
import { StartPage } from "./StartPage.tsx";

export function ConnectingScreen({ server, silent }: { server: URL; silent: boolean }) {
  return (
    <StartPage>
      <ActivityIndicator color={COLOUR.bright} accessibilityLabel="Connecting" />
      <Say accessibilityLiveRegion="polite">{silent ? `${server.host} does not answer. Trying again...` : `Connecting to ${server.host}...`}</Say>
      {silent && <Button label="Change server" onPress={() => void siteStore.changeServer()} />}
    </StartPage>
  );
}
