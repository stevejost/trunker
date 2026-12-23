package com.stevejost.trunker;

import android.annotation.SuppressLint;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.net.Uri;
import android.provider.Settings;
import android.webkit.RenderProcessGoneDetail;
import android.webkit.WebView;
import androidx.browser.customtabs.CustomTabsIntent;
import com.getcapacitor.JSObject;
import com.getcapacitor.Plugin;
import com.getcapacitor.PluginCall;
import com.getcapacitor.PluginMethod;
import com.getcapacitor.WebViewListener;
import com.getcapacitor.annotation.CapacitorPlugin;
import java.io.IOException;
import java.security.GeneralSecurityException;
import org.json.JSONObject;

/** What the page asks of the phone, and hears from it: the native side of native.ts, which documents each method. */
@CapacitorPlugin(name = "Trunker")
public final class TrunkerPlugin extends Plugin implements PlaybackService.Listener {

    private static final String REDIRECT_URI = BuildConfig.APP_SCHEME + "://signed-in";

    private SecretStore secrets;
    /** The sign-in answer that opened the app, until the page takes it. */
    private String launchUrl = null;
    private boolean attached = false;
    /** The startPlayback that waits for the service. */
    private PluginCall startCall = null;

    @Override
    public void load() {
        secrets = new SecretStore(getContext());
        bridge.addWebViewListener(new WebViewListener() {
            @Override
            public boolean onRenderProcessGone(WebView webView, RenderProcessGoneDetail detail) {
                Diagnostics.log(getContext(), "renderer", "crashed", detail.didCrash());
                PlaybackService.stop("page gone");
                getActivity().recreate(); // a new WebView: this one is dead
                return true; // else Android ends the app
            }
        });
    }

    // --- The activity ----------------------------------------------------

    @Override
    protected void handleOnStart() {
        visible(true);
    }

    @Override
    protected void handleOnStop() {
        visible(false);
    }

    private void visible(boolean on) {
        Diagnostics.log(getContext(), "visible", "on", on);
        notifyListeners("visible", new JSObject().put("on", on));
    }

    @Override
    protected void handleOnDestroy() {
        PlaybackService.stop("activity gone");
        PlaybackService.forget(this);
    }

    @Override
    protected void handleOnNewIntent(Intent intent) {
        if (Intent.ACTION_MAIN.equals(intent.getAction())) ClerkSignIn.abandonSignIn();
        if (!Intent.ACTION_VIEW.equals(intent.getAction()) || intent.getData() == null) return;
        String url = intent.getData().toString();
        if (attached) notifyListeners("signInAnswer", new JSObject().put("url", url), true);
        else launchUrl = url;
    }

    @PluginMethod
    public void attach(PluginCall call) {
        bridge.executeOnMainThread(() -> {
            PlaybackService.stop("page loaded anew");
            keepVisible(false);
            attached = true;
            call.resolve(new JSObject().put("launchUrl", launchUrl == null ? JSONObject.NULL : launchUrl).put("redirectUri", REDIRECT_URI));
            launchUrl = null;
        });
    }

    // --- Playing ---------------------------------------------------------

    @PluginMethod
    public void startPlayback(PluginCall call) {
        PlaybackService.NowPlaying now = nowPlaying(call);
        bridge.executeOnMainThread(() -> {
            if (startCall != null) startCall.reject("Started again");
            startCall = call;
            PlaybackService.start(getContext(), now, this);
        });
    }

    @PluginMethod
    public void updatePlayback(PluginCall call) {
        PlaybackService.NowPlaying now = nowPlaying(call);
        bridge.executeOnMainThread(() -> {
            PlaybackService.show(now);
            call.resolve();
        });
    }

    @PluginMethod
    public void stopPlayback(PluginCall call) {
        String why = call.getString("why", "page");
        bridge.executeOnMainThread(() -> {
            PlaybackService.stop(why);
            keepVisible(false);
            call.resolve();
        });
    }

    private static PlaybackService.NowPlaying nowPlaying(PluginCall call) {
        return new PlaybackService.NowPlaying(call.getString("title", ""), call.getString("text", ""), Boolean.TRUE.equals(call.getBoolean("muted", false)));
    }

    private void keepVisible(boolean keep) {
        ((ScannerWebView) bridge.getWebView()).keepVisible(keep);
    }

    @Override
    public void onStarted(String error) {
        keepVisible(error == null);
        if (startCall == null) return;
        if (error == null) startCall.resolve();
        else startCall.reject(error);
        startCall = null;
    }

    @Override
    public void onControl(boolean play) {
        notifyListeners("control", new JSObject().put("action", play ? "play" : "pause"));
    }

    @Override
    public void onInterrupted(boolean on) {
        notifyListeners("interrupted", new JSObject().put("on", on));
    }

    @Override
    public void onStopped(String why) {
        notifyListeners("stopped", new JSObject().put("why", why));
        keepVisible(false);
    }

    @Override
    public void onNetworkChanged() {
        notifyListeners("network", new JSObject());
    }

    // --- Signing in ------------------------------------------------------

    @PluginMethod
    public void openSignIn(PluginCall call) {
        Uri url = Uri.parse(call.getString("url", ""));
        if (!"https".equals(url.getScheme())) {
            call.reject("The sign-in page is not an https address");
            return;
        }
        bridge.executeOnMainThread(() -> {
            try {
                new CustomTabsIntent.Builder().setColorScheme(CustomTabsIntent.COLOR_SCHEME_DARK).build().launchUrl(getActivity(), url);
                call.resolve();
            } catch (ActivityNotFoundException none) {
                call.reject("There is no browser to sign in with");
            }
        });
    }

    @PluginMethod
    public void clerkSignIn(PluginCall call) {
        ClerkSignIn.signIn(getActivity(), call.getString("publishableKey", ""), answer(call, null));
    }

    @PluginMethod
    public void clerkToken(PluginCall call) {
        ClerkSignIn.token(getActivity(), call.getString("publishableKey", ""), call.getString("template", ""), call.getString("replace"), answer(call, "token"));
    }

    @PluginMethod
    public void clerkSignOut(PluginCall call) {
        ClerkSignIn.signOut(getActivity(), call.getString("publishableKey", ""), answer(call, null));
    }

    /** Settles `call` with the value under `name`, or with nothing. */
    private static ClerkSignIn.Answer answer(PluginCall call, String name) {
        return new ClerkSignIn.Answer() {
            @Override
            public void done(String value) {
                if (name == null) call.resolve();
                else call.resolve(new JSObject().put(name, value == null ? JSONObject.NULL : value));
            }

            @Override
            public void failed(String why) {
                call.reject(why);
            }
        };
    }

    /** A use of the secret store. */
    private interface SecretUse {
        JSObject run() throws GeneralSecurityException, IOException;
    }

    /** Errors name no key and no value: a key holds the server's address. */
    private static void secret(PluginCall call, SecretUse use) {
        try {
            call.resolve(use.run());
        } catch (GeneralSecurityException | IOException error) {
            call.reject("The phone's secure storage failed (" + error.getClass().getSimpleName() + ")");
        }
    }

    @PluginMethod
    public void secretGet(PluginCall call) {
        secret(call, () -> {
            String value = secrets.get(call.getString("key", ""));
            return new JSObject().put("value", value == null ? JSONObject.NULL : value);
        });
    }

    @PluginMethod
    public void secretSet(PluginCall call) {
        secret(call, () -> {
            secrets.set(call.getString("key", ""), call.getString("value", ""));
            return new JSObject();
        });
    }

    @PluginMethod
    public void secretRemove(PluginCall call) {
        secret(call, () -> {
            secrets.remove(call.getString("key", ""));
            return new JSObject();
        });
    }

    @PluginMethod
    public void secretClear(PluginCall call) {
        secret(call, () -> {
            secrets.clear();
            return new JSObject();
        });
    }

    // --- Diagnostics -----------------------------------------------------

    @PluginMethod
    public void beat(PluginCall call) {
        MinuteReport.Beat beat = new MinuteReport.Beat(call.getInt("lateMs", 0), call.getString("page", ""), call.getString("wire", ""),
            call.getInt("reconnects", 0), call.getString("audio", ""), call.getInt("samples", 0));
        bridge.executeOnMainThread(() -> PlaybackService.beat(beat));
        call.resolve();
    }

    @PluginMethod
    public void readDiagnostics(PluginCall call) {
        try {
            call.resolve(new JSObject().put("log", Diagnostics.read(getContext())));
        } catch (IOException error) {
            call.reject("The log could not be read");
        }
    }

    @PluginMethod
    public void clearDiagnostics(PluginCall call) {
        try {
            Diagnostics.clear(getContext());
            call.resolve();
        } catch (IOException error) {
            call.reject("The log could not be cleared");
        }
    }

    @PluginMethod
    public void shareDiagnostics(PluginCall call) {
        try {
            Intent send = new Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, Diagnostics.read(getContext()));
            getActivity().startActivity(Intent.createChooser(send, getContext().getString(R.string.share_log)));
            call.resolve();
        } catch (IOException error) {
            call.reject("The log could not be read");
        }
    }

    /** Google Play restricts this request; this app is not on it, and plays for hours by design. */
    @SuppressLint("BatteryLife")
    @PluginMethod
    public void askBatteryExemption(PluginCall call) {
        Uri app = Uri.fromParts("package", getContext().getPackageName(), null);
        try {
            getActivity().startActivity(new Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, app));
            call.resolve();
        } catch (ActivityNotFoundException none) {
            call.reject("This phone has no such setting");
        }
    }
}
