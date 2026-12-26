# The mobile app on Expo

The scanner on a phone or tablet in native screens, playing with the
screen locked (#264). The scanner's logic is the web app's; the native part
is `modules/trunker-audio`: Opus, the sound output, the lock screen and the
log, in Kotlin and Java for Android and in Swift for iOS. `index.ts` there
is the interface of both.

`expo prebuild` makes `android/` and `ios/` from `app.config.ts`; neither is
checked in. What a build is for comes from the environment, never from the
repository:

- `EXPO_PUBLIC_SERVER`: the address the first screen starts with.
- `EXPO_PUBLIC_CLERK_ISSUER`: the Clerk instance the app signs in with natively.
  With `EXPO_PUBLIC_SERVER` set too, the app refuses any other server that names
  this instance.
- `TRUNKER_GOOGLE_CLIENT_ID`: Google's account picker, on Android.
- `TRUNKER_ANDROID_PACKAGE`, `TRUNKER_IOS_BUNDLE`: the app's ID.
- `TRUNKER_IOS_BUILD`: the build number; App Store Connect takes each once.
- `EXPO_PUBLIC_SENTRY_DSN`: a [Sentry](https://sentry.io) project to report
  errors, crashes and load times to; without it nothing is sent. What a
  report holds is in `src/monitoring.ts`. Build with
  `SENTRY_DISABLE_AUTO_UPLOAD=true` too, then upload the source maps with
  `sentry sourcemap upload`.
- `EXPO_PUBLIC_WIRE_URL`, instead of the server: a `/wire` address without
  sign-in, for testing the sound with `tools/web_mock.mjs`.

## Build for iOS

A Mac with Xcode 27, Node and CocoaPods:

```bash
pnpm -C clients install --frozen-lockfile
cd clients/apps/mobile-expo
EXPO_PUBLIC_WIRE_URL=ws://localhost:8089/wire pnpm prebuild:ios
(cd ios && pod install)    # also fetches libopus, checked against its hash
xcodebuild -workspace ios/*.xcworkspace -scheme trunkerexpotest -configuration Release \
  -destination 'platform=iOS Simulator,name=iPad (A16)' build
(cd modules/trunker-audio/ios && swift test)    # the module's logic
```

The scheme is the app's name without spaces. The environment must be the
same for `prebuild` and `xcodebuild`, which builds the JavaScript.

With the same bundle ID as the Capacitor app, delete that one from the
device first: iOS remembers how the old app opened its window, and the new
one stays black.

What the simulator cannot tell, and a device must: playing for an hour with
the screen locked and quiet stretches; a call, Siri and a timer; a speaker
that goes out of reach and comes back. Diagnostics, under Profile, says
afterwards what happened.

## Signing in on iOS

Sign in with Apple needs the capability on the App ID, and in Clerk the
native application (team ID and bundle ID) and the Apple connection. Google
is in the browser: the redirect `<bundle ID with "-" as ".">://sso-callback`
must be among Clerk's allowed ones.
