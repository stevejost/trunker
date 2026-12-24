import "./src/polyfill.ts";
import "expo-router/entry";

import { AppRegistry } from "react-native";

// Runs for as long as the media service does (TrunkerAudioModule.kt): while
// it runs, React Native keeps the timers going with the screen locked.
AppRegistry.registerHeadlessTask("TrunkerPlaying", () => () => new Promise(() => {}));
