// What stands in for the tabs while the user is signed out: why, and the
// ways to sign in.

import * as AppleAuthentication from "expo-apple-authentication";
import { useState } from "react";
import { Platform } from "react-native";

import { siteStore } from "../app-site.ts";
import type { Provider } from "../clerk-session.ts";
import type { RunningSite } from "../site.ts";
import { Button, Say } from "../ui/kit.tsx";
import { StartPage } from "./StartPage.tsx";

export function SignInScreen({ site, reason }: { site: RunningSite; reason: string | null }) {
  // The buttons stay usable while a sign-in is open: one left half way must
  // not block the next, which takes its place.
  const [open, setOpen] = useState(0);
  const start = (provider: Provider) => {
    setOpen((count) => count + 1);
    void site.start(provider).finally(() => setOpen((count) => count - 1));
  };
  return (
    <StartPage>
      <Say accessibilityLiveRegion="polite">{open > 0 ? "Signing in..." : site.signIn?.message(reason)}</Say>
      {site.native && Platform.OS === "ios" && (
        <AppleAuthentication.AppleAuthenticationButton
          buttonType={AppleAuthentication.AppleAuthenticationButtonType.SIGN_IN}
          buttonStyle={AppleAuthentication.AppleAuthenticationButtonStyle.WHITE}
          cornerRadius={12}
          style={{ height: 52 }}
          onPress={() => start("apple")}
        />
      )}
      {site.page !== null && <Say kind="small">This server signs you in at {site.page}. Go on only if you trust it.</Say>}
      <Button label={site.native ? "Sign in with Google" : "Sign in"} look="strong" onPress={() => start("google")} />
      <Say kind="small">Server: {site.server?.host}</Say>
      <Button label="Change server" onPress={() => void siteStore.changeServer()} />
    </StartPage>
  );
}
