package com.stevejost.trunker;

import android.app.ActivityManager;
import android.app.ApplicationExitInfo;
import android.content.Context;
import android.content.pm.PackageInfo;
import android.os.Build;
import android.os.PowerManager;
import android.webkit.WebView;
import java.io.IOException;
import org.json.JSONException;
import org.json.JSONObject;

/**
 * The log that says afterwards why playing stopped (read by diagnostics.ts): one JSON object a line,
 * with its time {@code t} and event {@code e}. It holds states, counts and times only. Never log a
 * server, an address, a network's name, a token, a talkgroup, a unit, or an error's own text.
 */
final class Diagnostics {

    /** Hours of playing at a line a minute, and little enough to share as text. */
    private static final int HALF_BYTES = 32 * 1024;

    private static BoundedLog log = null;

    private Diagnostics() {}

    private static synchronized BoundedLog log(Context context) {
        if (log == null) {
            log = new BoundedLog(context.getNoBackupFilesDir(), HALF_BYTES);
            log(context, "app", started(context));
        }
        return log;
    }

    /** Log {@code event} with {@code fields}, which it completes; the first event of a process logs its start before it. */
    static void log(Context context, String event, JSONObject fields) {
        try {
            BoundedLog log = log(context);
            JSONObject line = new JSONObject();
            line.put("t", System.currentTimeMillis());
            line.put("e", event);
            for (var keys = fields.keys(); keys.hasNext(); ) {
                String key = keys.next();
                line.put(key, fields.get(key));
            }
            log.append(line.toString());
        } catch (JSONException | IOException error) {
            // A full disk must not stop the sound.
        }
    }

    static void log(Context context, String event) {
        log(context, event, new JSONObject());
    }

    /** Log {@code event} with one field. */
    static void log(Context context, String event, String key, Object value) {
        log(context, event, field(new JSONObject(), key, value));
    }

    /** Add a field; {@code value} is a string, a boolean or a finite number, which cannot fail. */
    static JSONObject field(JSONObject fields, String key, Object value) {
        try {
            return fields.put(key, value);
        } catch (JSONException impossible) {
            return fields;
        }
    }

    static String read(Context context) throws IOException {
        return log(context).read();
    }

    static void clear(Context context) throws IOException {
        log(context).clear();
    }

    /** What the start of a process says: the versions, what Android allows, and how the last process ended. */
    private static JSONObject started(Context context) {
        JSONObject fields = new JSONObject();
        field(fields, "android", Build.VERSION.SDK_INT);
        PackageInfo webView = WebView.getCurrentWebViewPackage();
        field(fields, "webview", webView == null ? "none" : webView.versionName);
        PowerManager power = context.getSystemService(PowerManager.class);
        field(fields, "exempt", power.isIgnoringBatteryOptimizations(context.getPackageName()));
        ActivityManager activities = context.getSystemService(ActivityManager.class);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            field(fields, "restricted", activities.isBackgroundRestricted());
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            for (ApplicationExitInfo exit : activities.getHistoricalProcessExitReasons(null, 0, 5)) {
                if (!context.getPackageName().equals(exit.getProcessName())) continue; // a WebView's process
                field(fields, "exit", reason(exit.getReason()));
                field(fields, "exitAt", exit.getTimestamp());
                break;
            }
        }
        return fields;
    }

    /** ApplicationExitInfo's reasons, in words. */
    private static String reason(int reason) {
        return switch (reason) {
            case ApplicationExitInfo.REASON_EXIT_SELF -> "it ended itself";
            case ApplicationExitInfo.REASON_SIGNALED -> "killed by a signal";
            case ApplicationExitInfo.REASON_LOW_MEMORY -> "low memory";
            case ApplicationExitInfo.REASON_CRASH, ApplicationExitInfo.REASON_CRASH_NATIVE -> "it crashed";
            case ApplicationExitInfo.REASON_ANR -> "it did not respond";
            case ApplicationExitInfo.REASON_INITIALIZATION_FAILURE -> "it could not start";
            case ApplicationExitInfo.REASON_PERMISSION_CHANGE -> "a permission changed";
            case ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE -> "it used too much power or memory";
            case ApplicationExitInfo.REASON_USER_REQUESTED -> "the user ended it";
            case ApplicationExitInfo.REASON_USER_STOPPED -> "the user was stopped";
            case ApplicationExitInfo.REASON_DEPENDENCY_DIED -> "something it needs ended";
            case ApplicationExitInfo.REASON_FREEZER -> "it was frozen";
            case ApplicationExitInfo.REASON_PACKAGE_STATE_CHANGE -> "the app was changed";
            case ApplicationExitInfo.REASON_PACKAGE_UPDATED -> "the app was updated";
            default -> "reason " + reason;
        };
    }
}
