# The Android app

The scanner on a phone, playing with the screen locked (#247). It is the
web app (`apps/scanner-web`) in a Capacitor WebView, plus a native media
service that keeps it alive. The design, and what is known and not known
about it, is in `docs/plans/2026-12-20-scanner-clients-design.md`, "Mobile".

**No phone has run it yet.**

It needs a server with sign-in, over https: a gateway behind OIDC. A server
without sign-in (`p25 --web`, a LAN gateway) refuses the app's connections,
as they do not come from its own page.

## Build

Node and pnpm as for the other clients, JDK 21, and the Android SDK with
platform 37. `JAVA_HOME` and `ANDROID_HOME` say where they are.

```bash
pnpm -C clients install --frozen-lockfile
pnpm -C clients --filter @trunker/mobile android
```

The APK is `clients/apps/mobile/android/app/build/outputs/apk/debug/app-debug.apk`.
To have the server's address filled in on the first screen:

```bash
TRUNKER_SERVER=https://scanner.example pnpm -C clients --filter @trunker/mobile android
```

The address is then inside the APK, so do not pass that one on.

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

## At the sign-in provider

Add this redirect URI to the client the gateway's `client_id` names, exactly:

```
com.stevejost.trunker.dev://signed-in
```

Two slashes, because some providers refuse the one-slash form as no valid
URL, and a dot where the application ID has an underscore, which a URI
scheme may not hold. `REDIRECT_URI` in `TrunkerPlugin.java` and the filter in
`AndroidManifest.xml` must match it to the letter. The client
stays a public one with PKCE; the app needs no allowed origins.

## Try it on the phone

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
- `android/` is Capacitor's template cut down, so `cap add` and
  `cap migrate` would bring back what was left out.
