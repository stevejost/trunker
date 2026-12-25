import "./src/polyfill.ts";
// Before the app, to report what fails while it loads.
import { report } from "./src/monitoring.ts";
import "expo-router/entry";

import { AppRegistry } from "react-native";

import { native } from "./modules/trunker-audio";

// Runs for as long as the media service does (TrunkerAudioModule.kt): while
// it runs, React Native keeps the timers going with the screen locked.
AppRegistry.registerHeadlessTask("TrunkerPlaying", () => () => new Promise(() => {}));

// An error nobody caught would end a release build, and with it the sound
// behind a locked screen. The app is loaded by now: one failed event or
// timer is noted and reported, and the rest goes on.
ErrorUtils.setGlobalHandler((error: unknown) => {
  if (__DEV__) console.error(error);
  native.noteError("script");
  report(error);
});
