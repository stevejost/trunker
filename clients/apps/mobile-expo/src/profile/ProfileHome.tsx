// The Profile tab: who is signed in and as what, the server and how to
// change it, battery use, and diagnostics.

import { useRouter } from "expo-router";
import type { ReactNode } from "react";
import { Platform, ScrollView, StyleSheet, View } from "react-native";

import { ROLE_LABEL } from "@trunker/scanner-web/role.ts";

import { siteStore } from "../app-site.ts";
import { accountName } from "../clerk.tsx";
import { useBatteryExempt } from "./battery.ts";
import { Button, Heading, LinkRow, Panel, Say } from "../ui/kit.tsx";
import { COLOUR, COLUMN } from "../ui/theme.ts";
import { roleOf, useScanner, useSite } from "../ui/use-site.tsx";

function Fact(props: { name: string; children: ReactNode }) {
  return (
    <View accessible style={styles.fact}>
      <Say kind="small">{props.name}</Say>
      <Say selectable>{props.children}</Say>
    </View>
  );
}

export function ProfileHome() {
  const store = useScanner();
  const site = useSite();
  const router = useRouter();
  const { signIn, server } = site;
  const role = store.session.connection.role;
  return (
    <ScrollView style={styles.page} contentContainerStyle={styles.column} contentInsetAdjustmentBehavior="automatic">
      <Panel>
        <Heading title={signIn === null ? "This receiver" : "Signed in"} />
        {site.native && <Fact name="Account">{accountName() ?? "Not known while the sign-in service does not answer"}</Fact>}
        <Fact name="Role">{signIn !== null && role === null ? "Not known until the server answers" : ROLE_LABEL[roleOf(site)]}</Fact>
        {signIn !== null && <Button label="Sign out" onPress={() => void siteStore.signOut()} />}
      </Panel>
      {server !== null && (
        <Panel>
          <Heading title="Server" />
          <Fact name="Address">{server.origin}</Fact>
          <Say kind="small">Changing the server signs you out here. Edits not saved yet are saved first.</Say>
          <Button label="Change server" onPress={() => void siteStore.changeServer()} />
        </Panel>
      )}
      {Platform.OS === "android" && <Battery />}
      <Panel>
        <LinkRow title="Diagnostics" detail="Why the sound stopped, when it did" onPress={() => router.navigate("/profile/diagnostics")} />
      </Panel>
    </ScrollView>
  );
}

function Battery() {
  const { exempt, ask } = useBatteryExempt();
  return (
    <Panel>
      <Heading title="Battery" />
      <Say kind="small">
        {exempt ? "Android lets the scanner play for as long as you like with the screen off." : "Android may stop the scanner after a while with the screen off, unless you allow it unrestricted battery use."}
      </Say>
      {exempt ? <Say colour={COLOUR.playing}>Unrestricted battery use is on.</Say> : <Button label="Allow unrestricted battery use" onPress={ask} />}
    </Panel>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, backgroundColor: COLOUR.page },
  column: { width: "100%", maxWidth: COLUMN, alignSelf: "center", padding: 12, gap: 12 },
  fact: { gap: 2 },
});
