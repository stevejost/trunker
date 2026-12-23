import type { ConfigContext, ExpoConfig } from "expo/config";
import { withAndroidManifest } from "expo/config-plugins";

/** The test connects to a server on the LAN over plain ws. */
function withPlainHttp(config: ExpoConfig): ExpoConfig {
  return withAndroidManifest(config, (step) => {
    const application = step.modResults.manifest.application?.[0];
    if (application) application.$["android:usesCleartextTraffic"] = "true";
    return step;
  });
}

export default (_: ConfigContext): ExpoConfig =>
  withPlainHttp({
    name: "trunker expo test",
    slug: "trunker-expo-test",
    version: "0.1.0",
    platforms: ["android"],
    userInterfaceStyle: "dark",
    android: { package: "com.stevejost.trunker_expo", allowBackup: false },
  });
