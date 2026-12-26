// The phone's secure storage, as everything the app keeps there uses it:
// the Keychain on iOS, the Keystore on Android.

import * as SecureStore from "expo-secure-store";

import type { SecureItems } from "./secrets.ts";

/**
 * Readable with the phone locked, as the sign-in is renewed then too, and
 * never in a backup or on another device. Android has no such choice, and
 * keeps the items on the device anyway.
 */
const OPTIONS: SecureStore.SecureStoreOptions = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY };

export const secureItems: SecureItems = {
  getItemAsync: (name) => SecureStore.getItemAsync(name, OPTIONS),
  setItemAsync: (name, value) => SecureStore.setItemAsync(name, value, OPTIONS),
  deleteItemAsync: (name) => SecureStore.deleteItemAsync(name, OPTIONS),
};
