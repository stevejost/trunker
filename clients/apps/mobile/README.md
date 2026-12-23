# The mobile app

The scanner on a phone or tablet, playing with the screen locked. It is the
web app (`apps/scanner-web`) in a Capacitor WebView, plus a native part for
each system: `android/` (#247) and `ios/` (#248). The design, and what is
known and not known about it, is in
`docs/plans/2026-12-20-scanner-clients-design.md`, "Mobile".

**Android** plays in the background on a phone. **iOS** has run in the
simulator only, which cannot tell whether iOS lets it play behind a locked
screen.

It needs a server with sign-in, over https: a gateway behind OIDC. A server
without sign-in (`p25 --web`, a LAN gateway) refuses the app's connections,
as they do not come from its own page.

## Build for Android

Node and pnpm as for the other clients, JDK 21, and the Android SDK with
platform 37. `JAVA_HOME` and `ANDROID_HOME` say where they are.

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients --filter @trunker/mobile android
```

The APK is `clients/apps/mobile/android/app/build/outputs/apk/debug/app-debug.apk`.
To have the server's address filled in on the first screen:

```bash
TRUNKER_SERVER=https://scanner.example TRUNKER_CLERK_ISSUER=https://clerk.scanner.example pnpm -C clients --filter @trunker/mobile android
```

The address is then inside the APK, so do not pass that one on.

`TRUNKER_CLERK_ISSUER` is for a gateway whose sign-in provider is Clerk: it
turns on Google's own account picker, through Clerk's Android SDK, for that
one Clerk instance and no other. Without it signing in is in the browser.
It needs, once:

- in Clerk, under Native applications: the Native API, and this app's
  package name and signing certificate (SHA-256);
- in the Google project of Clerk's Google connection: an OAuth client of
  type Android, with the package name and the certificate's SHA-1;
- in Clerk, a JWT template whose claims are `{"aud": "<the gateway's
  --oidc-audience>"}`, with a lifetime of an hour, say;
- the gateway started with `--clerk-token-template <its name>`.

`pnpm -r typecheck`, `test` and `build` need no Java and no Android SDK.
The Android checks are, in `android/`, after `pnpm android:sync` has run
once:

```bash
./gradlew assembleDebug testDebugUnitTest lintDebug
```

## Install

With USB debugging on: `adb install -r app-debug.apk`. Or copy the file to
the phone and open it. A debug APK is signed with a key of the machine that
built it: one from another machine installs only after uninstalling, which
forgets the server and the sign-in.

## Build for iOS

Needs a Mac with Xcode 27 and an iOS simulator; the simulator needs no
Apple account. The first command needs Node, but no Mac:

```bash
pnpm -C clients --filter @trunker/mobile ios:sync   # also after every change to the page
cd clients/apps/mobile/ios/App
xcodebuild -project App.xcodeproj -scheme App \
  -destination 'platform=iOS Simulator,name=iPad (A16)' test
```

Or open `App.xcodeproj` in Xcode and run it. `TRUNKER_SERVER` works as for
Android. If the two commands run on different machines, copy `ios/App` with
its symbolic links resolved: one leads into `node_modules`.

A device needs a signing team, chosen in Xcode and not checked in.

## At the sign-in provider

Add this redirect URI to the client the gateway's `client_id` names, exactly:

```
com.stevejost.trunker.dev://signed-in
```

Two slashes, because some providers refuse the one-slash form as no valid
URL, and a dot where the application ID has an underscore, which a URI
scheme may not hold. `REDIRECT_URI` in `TrunkerPlugin.java` and the filter in
`AndroidManifest.xml` must match it to the letter. On iOS the bundle ID has a
hyphen there (Apple allows no underscore), and `TrunkerPlugin.swift` makes the
same URI from it. The client
stays a public one with PKCE; the app needs no allowed origins.

## Try it on an Android phone

1. Enter the server and sign in: it plays by itself. Lock the phone,
   unplugged, for 35 minutes with quiet stretches. Then open Diagnostics, at the bottom of the
   page: it says what happened.
2. The same on cellular; then walk out of Wi-Fi's reach while it plays.
3. While it plays: a phone call, a navigation prompt, unplugged headphones,
   and Bluetooth's play and pause.
4. Pause for ten minutes: the notification goes after nine. Swipe the app
   away: it stops. Open it again.
5. `adb shell dumpsys deviceidle force-idle` while it plays (`unforce` after).

If the first one fails, press **Allow unrestricted battery use** in
Diagnostics and repeat it before changing any code. **Share** there sends
the log: states, counts and times, with no server, call or token in it.

## Try it on an iPad or iPhone

What #248 has to find out, and the simulator cannot:

1. Sign in: it plays by itself. Lock the device, unplugged, for 35 minutes
   with quiet stretches. Then open Diagnostics and read what happened.
2. The lock screen names the call and its Pause and Play work, as do a
   headset's.
3. While it plays: a call, a timer, unplugged headphones, another app's
   music. After a call it goes on by itself.
4. Out of Wi-Fi's reach and back.

## Development

`pnpm -C clients --filter @trunker/mobile dev` shows the screens in a
desktop browser, with a stand-in for the native side. The browser's rules
still apply there: a server must allow the page's origin.

On the phone, `tools/web_mock.mjs` gives calls without a radio or a sign-in:
run it with `--port 8089`, then `adb reverse tcp:8089 tcp:8089`, and enter
`http://localhost:8089`.

- `capacitor.config.json` holds the application ID, and all else follows
  from it. A public build would be `com.stevejost.trunker`, with the
  redirect URI `com.stevejost.trunker://signed-in`.
- Its `loggingBehavior` must stay `none`: otherwise a debug build writes
  every call to the native side to the system log, tokens included. A test
  checks it.
- `android/` and `ios/` are Capacitor's templates cut down, so `cap add` and
  `cap migrate` would bring back what was left out.
- The iOS simulator shares the Mac's `localhost`, so `tools/web_mock.mjs`
  on the Mac is at `http://localhost:8089`.
