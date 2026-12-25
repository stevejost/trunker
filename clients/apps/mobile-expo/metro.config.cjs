// Expo's own settings; with a Sentry project, also an ID in the bundle and
// its source map, by which Sentry pairs them.

const { getDefaultConfig } = require("expo/metro-config");
const { getSentryExpoConfig } = require("@sentry/react-native/metro");

module.exports = (process.env.EXPO_PUBLIC_SENTRY_DSN ? getSentryExpoConfig : getDefaultConfig)(__dirname);
