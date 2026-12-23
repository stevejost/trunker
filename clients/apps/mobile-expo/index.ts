import { registerRootComponent } from "expo";
import { AppRegistry } from "react-native";

import { App } from "./src/App.tsx";

// Runs for as long as the media service does (TrunkerAudioModule.kt): while
// it runs, React Native keeps the timers going with the screen locked.
AppRegistry.registerHeadlessTask("TrunkerPlaying", () => () => new Promise(() => {}));
registerRootComponent(App);
