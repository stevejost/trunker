import type { ConfigContext, ExpoConfig } from "expo/config";
import { withAndroidManifest, withAppBuildGradle } from "expo/config-plugins";

/** The app's IDs, unless the build says otherwise. */
const DEFAULT_ANDROID_PACKAGE = "com.stevejost.trunker_expo";
const DEFAULT_IOS_BUNDLE = "com.stevejost.trunker-expo";

/** Asked for by libraries, for uses the app does not have: drawing over other apps, and all of the phone's files. */
const UNUSED_PERMISSIONS = ["android.permission.SYSTEM_ALERT_WINDOW", "android.permission.READ_EXTERNAL_STORAGE", "android.permission.WRITE_EXTERNAL_STORAGE", "android.permission.VIBRATE"];

/** The audio test connects to a server on the LAN over plain ws. */
function withPlainHttp(config: ExpoConfig): ExpoConfig {
  return withAndroidManifest(config, (step) => {
    const application = step.modResults.manifest.application?.[0];
    if (application) application.$["android:usesCleartextTraffic"] = "true";
    return step;
  });
}

/**
 * Sign with this computer's own debug key, not the one every Expo project
 * shares: Google knows an app by its package and its key.
 */
function withOwnDebugKey(config: ExpoConfig): ExpoConfig {
  const shared = "storeFile file('debug.keystore')";
  return withAppBuildGradle(config, (step) => {
    if (!step.modResults.contents.includes(shared)) throw new Error("app/build.gradle signs in a way this build does not know");
    step.modResults.contents = step.modResults.contents.replace(shared, "storeFile file(\"${System.getProperty('user.home')}/.android/debug.keystore\")");
    return step;
  });
}

export default (_: ConfigContext): ExpoConfig => {
  const env = (name: string) => process.env[name] ?? "";
  const androidPackage = env("TRUNKER_ANDROID_PACKAGE") || DEFAULT_ANDROID_PACKAGE;
  const config: ExpoConfig = {
    name: androidPackage === DEFAULT_ANDROID_PACKAGE ? "trunker expo test" : "trunker dev",
    slug: "trunker-expo-test",
    version: "0.1.0",
    platforms: ["android", "ios"],
    userInterfaceStyle: "dark",
    backgroundColor: "#09090B",
    // Drawn from assets/icon.svg.
    icon: "./assets/icon.png",
    // Where the browser gives a sign-in back. A URI scheme cannot hold "_".
    scheme: androidPackage.replaceAll("_", "."),
    // The version code is above the Capacitor app's, which a build with its package replaces.
    android: {
      package: androidPackage,
      versionCode: 103,
      allowBackup: false,
      blockedPermissions: UNUSED_PERMISSIONS,
      adaptiveIcon: { foregroundImage: "./assets/icon-foreground.png", monochromeImage: "./assets/icon-monochrome.png", backgroundColor: "#18181B" },
    },
    ios: { bundleIdentifier: env("TRUNKER_IOS_BUNDLE") || DEFAULT_IOS_BUNDLE, supportsTablet: true, usesAppleSignIn: true },
    plugins: ["expo-router", "expo-sqlite", "expo-status-bar", "expo-sharing", "expo-secure-store", "expo-web-browser", "expo-apple-authentication", "@clerk/expo", "@clerk/expo-google-signin"],
    // Read by Clerk's SDK: the Google client its ID tokens are for.
    extra: { EXPO_PUBLIC_CLERK_GOOGLE_WEB_CLIENT_ID: env("TRUNKER_GOOGLE_CLIENT_ID") },
  };
  const signed = androidPackage === DEFAULT_ANDROID_PACKAGE ? config : withOwnDebugKey(config);
  return env("EXPO_PUBLIC_WIRE_URL") === "" ? signed : withPlainHttp(signed);
};
