package expo.modules.trunkeraudio;

import android.annotation.SuppressLint;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.graphics.drawable.Icon;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import androidx.core.app.ServiceCompat;
import androidx.core.content.ContextCompat;
import org.json.JSONObject;

/**
 * Keeps the scanner playing with the screen locked. The sound itself comes from the page: this
 * service is what makes Android let the page's process run, keep its network and stay awake, and it
 * is the page's face on the lock screen.
 *
 * <p>It lives in the app's own process, so the plugin talks to it directly, on the main thread, and
 * hears back through {@link Listener}. It never restarts by itself: without the page there is
 * nothing to play.
 */
public final class PlaybackService extends Service {

    /** What the page hears of the service. */
    interface Listener {
        /** The service runs; {@code error} says why it does not, else null. */
        default void onStarted(String error) {}

        default void onControl(boolean play) {}

        default void onInterrupted(boolean on) {}

        /** It ended by itself. */
        default void onStopped(String why) {}

        default void onNetworkChanged() {}
    }

    /** Listens when no page does. */
    private static final Listener NOBODY = new Listener() {};

    /** What the lock screen shows. */
    record NowPlaying(String title, String text, boolean muted) {}

    /**
     * Longest pause, in ms, before the service ends. Android stops treating it as a media service
     * after ten minutes of pause (MediaSessionService); this way the end is ours, and orderly.
     */
    private static final long PAUSE_LIMIT_MS = 9 * 60_000;

    private static final long MINUTE_MS = 60_000;
    private static final int NOTIFICATION_ID = 1;
    private static final String CHANNEL_ID = "playing";
    private static final String ACTION_PLAY = "play";
    private static final String ACTION_PAUSE = "pause";
    private static final String ACTION_STOP = "stop";

    /** The running service; null when there is none. All of this class runs on the main thread. */
    private static PlaybackService running = null;
    /** Set from asking Android for the service until it runs. */
    private static NowPlaying starting = null;
    /** Why the service is to end as soon as it runs; null when it is not. */
    private static String stopWhenStarted = null;
    private static Listener listener = NOBODY;

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final PlaybackModel model = new PlaybackModel();
    private NowPlaying now;
    private MediaSession session;
    private PowerManager.WakeLock wakeLock;
    private AudioManager audio;
    private AudioFocusRequest focusRequest;
    private boolean interrupted = false;
    private Network network = null;
    private String networkKind = "";
    private MinuteReport report;
    private long minuteDue;

    /** Start the service, or show {@code now} when it runs. The app must be on the screen. */
    static void start(Context context, NowPlaying now, Listener listener) {
        PlaybackService.listener = listener;
        if (running != null) {
            running.update(now);
            listener.onStarted(null);
            return;
        }
        starting = now;
        stopWhenStarted = null;
        try {
            ContextCompat.startForegroundService(context, new Intent(context, PlaybackService.class));
        } catch (IllegalStateException | SecurityException refused) {
            starting = null;
            listener.onStarted("Android did not allow playing in the background");
        }
    }

    static void show(NowPlaying now) {
        if (running != null) running.update(now);
    }

    static void beat(MinuteReport.Beat beat) {
        if (running != null) running.report.beat(beat, SystemClock.elapsedRealtime());
    }

    /** End the service without telling the page. */
    static void stop(String why) {
        // Android ends an app whose service was asked for and never came up: let it start first.
        if (running != null) running.end(why, false);
        else if (starting != null) stopWhenStarted = why;
    }

    /** {@code gone} is destroyed: let go of it, and of the activity it holds. */
    static void forget(Listener gone) {
        if (listener == gone) listener = NOBODY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent == null ? null : intent.getAction();
        if (running == null && starting != null) begin();
        else if (running == null) stopSelf(startId); // a button of a notification left behind
        else if (ACTION_STOP.equals(action)) end("stop button", true);
        else if (ACTION_PLAY.equals(action)) listener.onControl(true);
        else if (ACTION_PAUSE.equals(action)) listener.onControl(false);
        return START_NOT_STICKY;
    }

    private void begin() {
        now = starting;
        starting = null;
        audio = getSystemService(AudioManager.class);
        openSession();
        try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
        } catch (IllegalStateException | SecurityException refused) {
            session.release();
            stopSelf();
            listener.onStarted("Android did not allow playing in the background");
            return;
        }
        running = this;
        Diagnostics.log(this, "start");
        stayAwake();
        watchPhone();
        startMinutes();
        if (now.muted()) handler.postDelayed(pausedForLong, PAUSE_LIMIT_MS);
        update(now);
        listener.onStarted(null);
        if (stopWhenStarted != null) end(stopWhenStarted, false);
    }

    /** Release everything and end; {@code tellPage} when it is not the page's own wish. */
    private void end(String why, boolean tellPage) {
        if (running != this) return;
        running = null;
        Diagnostics.log(this, "stop", "why", why);
        handler.removeCallbacksAndMessages(null);
        audio.abandonAudioFocusRequest(focusRequest);
        unregisterReceiver(phone);
        getSystemService(ConnectivityManager.class).unregisterNetworkCallback(networks);
        session.release();
        wakeLock.release();
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
        if (tellPage) listener.onStopped(why);
    }

    @Override
    public void onDestroy() {
        end("Android ended the service", true);
        super.onDestroy();
    }

    /** Swiped away from the recent apps: the page goes too. */
    @Override
    public void onTaskRemoved(Intent rootIntent) {
        end("swiped away", true);
    }

    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        if (running == this) Diagnostics.log(this, "trim", "level", level);
    }

    // --- The lock screen -------------------------------------------------

    private void openSession() {
        session = new MediaSession(this, "trunker");
        session.setCallback(new MediaSession.Callback() {
            @Override
            public void onPlay() {
                listener.onControl(true);
            }

            @Override
            public void onPause() {
                listener.onControl(false);
            }

            @Override
            public void onStop() {
                end("stop button", true);
            }

            @Override
            public void onCustomAction(String action, Bundle extras) {
                if (ACTION_STOP.equals(action)) end("stop button", true);
            }
        }, handler);
        session.setPlaybackState(playbackState(PlaybackState.STATE_PLAYING));
        session.setActive(true);
        NotificationChannel channel = new NotificationChannel(CHANNEL_ID, getString(R.string.channel_playing), NotificationManager.IMPORTANCE_LOW);
        getSystemService(NotificationManager.class).createNotificationChannel(channel);
    }

    private PlaybackState playbackState(int state) {
        return new PlaybackState.Builder()
            .setActions(PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_STOP)
            .addCustomAction(ACTION_STOP, getString(R.string.stop), R.drawable.ic_stop) // the button from Android 13 on
            .setState(state, PlaybackState.PLAYBACK_POSITION_UNKNOWN, 1)
            .build();
    }

    private Notification notification() {
        boolean muted = now.muted();
        Notification.Action toggle = muted
            ? action(R.drawable.ic_play, R.string.play, ACTION_PLAY)
            : action(R.drawable.ic_pause, R.string.pause, ACTION_PAUSE);
        PendingIntent open = PendingIntent.getActivity(this, 0, getPackageManager().getLaunchIntentForPackage(getPackageName()), PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(now.title())
            .setContentText(now.text())
            .setContentIntent(open)
            .setOngoing(true)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
            .addAction(toggle)
            .addAction(action(R.drawable.ic_stop, R.string.stop, ACTION_STOP))
            .setStyle(new Notification.MediaStyle().setMediaSession(session.getSessionToken()).setShowActionsInCompactView(0, 1))
            .build();
    }

    private Notification.Action action(int icon, int label, String action) {
        Intent intent = new Intent(this, PlaybackService.class).setAction(action);
        PendingIntent pending = PendingIntent.getService(this, 0, intent, PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Action.Builder(Icon.createWithResource(this, icon), getString(label), pending).build();
    }

    private void update(NowPlaying now) {
        this.now = now;
        if (model.setMuted(now.muted())) mutedChanged();
        show();
    }

    /** Needs no permission to post: Android exempts the notification of a media session. */
    @SuppressLint("NotificationPermission")
    private void show() {
        session.setPlaybackState(playbackState(switch (model.shown()) {
            case PLAYING -> PlaybackState.STATE_PLAYING;
            case PAUSED -> PlaybackState.STATE_PAUSED;
            case BUFFERING -> PlaybackState.STATE_BUFFERING;
        }));
        session.setMetadata(new MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_TITLE, now.title())
            .putString(MediaMetadata.METADATA_KEY_ARTIST, now.text())
            .build());
        getSystemService(NotificationManager.class).notify(NOTIFICATION_ID, notification());
    }

    // --- Sound: who has it -----------------------------------------------

    private final Runnable pausedForLong = () -> end("paused for long", true);

    private void mutedChanged() {
        handler.removeCallbacks(pausedForLong);
        if (model.isMuted()) {
            handler.postDelayed(pausedForLong, PAUSE_LIMIT_MS);
            audio.abandonAudioFocusRequest(focusRequest);
            focusChanged(PlaybackModel.Focus.NONE);
        } else {
            focusChanged(PlaybackModel.requested(audio.requestAudioFocus(focusRequest)));
        }
    }

    private void focusChanged(PlaybackModel.Focus focus) {
        model.setFocus(focus);
        Diagnostics.log(this, "focus", "is", focus.name());
        if (model.isInterrupted() != interrupted) {
            interrupted = !interrupted;
            listener.onInterrupted(interrupted);
        }
        if (model.isLost()) listener.onControl(false); // the page mutes, and tells us so
    }

    // --- Staying alive, and saying afterwards how that went --------------

    /** No timeout: it is held for as long as the user listens, and `end` always releases it. */
    @SuppressLint("WakelockTimeout")
    private void stayAwake() {
        wakeLock = getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "trunker:playing");
        wakeLock.setReferenceCounted(false);
        wakeLock.acquire();
    }

    private final BroadcastReceiver phone = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            PowerManager power = getSystemService(PowerManager.class);
            switch (String.valueOf(intent.getAction())) {
                case AudioManager.ACTION_AUDIO_BECOMING_NOISY -> { // headphones gone: not out loud
                    Diagnostics.log(context, "noisy");
                    listener.onControl(false);
                }
                case Intent.ACTION_SCREEN_ON -> Diagnostics.log(context, "screen", "on", true);
                case Intent.ACTION_SCREEN_OFF -> Diagnostics.log(context, "screen", "on", false);
                case PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED -> Diagnostics.log(context, "doze", "on", power.isDeviceIdleMode());
                case PowerManager.ACTION_POWER_SAVE_MODE_CHANGED -> Diagnostics.log(context, "saver", "on", power.isPowerSaveMode());
                default -> { }
            }
        }
    };

    private final ConnectivityManager.NetworkCallback networks = new ConnectivityManager.NetworkCallback() {
        @Override
        public void onAvailable(Network available) {
            boolean moved = network != null && !network.equals(available);
            network = available;
            if (moved) listener.onNetworkChanged();
        }

        @Override
        public void onCapabilitiesChanged(Network of, NetworkCapabilities can) {
            log(can.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ? "wifi" : can.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) ? "cellular" : "other");
        }

        @Override
        public void onLost(Network lost) {
            log("none"); // `network` stays, to know another one when it comes
        }

        @Override
        public void onBlockedStatusChanged(Network of, boolean blocked) {
            if (blocked) log("blocked");
        }

        private void log(String kind) {
            if (kind.equals(networkKind)) return;
            networkKind = kind;
            Diagnostics.log(PlaybackService.this, "network", "is", kind);
        }
    };

    private void watchPhone() {
        focusRequest = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
            .setAcceptsDelayedFocusGain(true)
            .setWillPauseWhenDucked(true)
            .setOnAudioFocusChangeListener(change -> {
                focusChanged(PlaybackModel.changed(change));
                show();
            }, handler)
            .build();
        IntentFilter filter = new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY);
        filter.addAction(Intent.ACTION_SCREEN_ON);
        filter.addAction(Intent.ACTION_SCREEN_OFF);
        filter.addAction(PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED);
        filter.addAction(PowerManager.ACTION_POWER_SAVE_MODE_CHANGED);
        ContextCompat.registerReceiver(this, phone, filter, ContextCompat.RECEIVER_NOT_EXPORTED);
        getSystemService(ConnectivityManager.class).registerDefaultNetworkCallback(networks, handler);
    }

    private void startMinutes() {
        report = new MinuteReport(SystemClock.elapsedRealtime(), SystemClock.uptimeMillis());
        minuteDue = SystemClock.elapsedRealtime() + MINUTE_MS;
        handler.postDelayed(this::minute, MINUTE_MS);
    }

    private void minute() {
        long elapsed = SystemClock.elapsedRealtime();
        MinuteReport.Line line = report.take(elapsed, SystemClock.uptimeMillis());
        JSONObject fields = new JSONObject();
        Diagnostics.field(fields, "lateMs", elapsed - minuteDue);
        Diagnostics.field(fields, "sleptMs", line.sleptMs());
        Diagnostics.field(fields, "beatAgeMs", line.beatAgeMs());
        Diagnostics.field(fields, "beats", line.beats());
        Diagnostics.field(fields, "worstMs", line.worstMs());
        Diagnostics.field(fields, "samples", line.samples());
        Diagnostics.field(fields, "underruns", line.underruns());
        if (line.last() != null) {
            Diagnostics.field(fields, "page", line.last().page());
            Diagnostics.field(fields, "wire", line.last().wire());
            Diagnostics.field(fields, "reconnects", line.last().reconnects());
            Diagnostics.field(fields, "audio", line.last().audio());
        }
        Diagnostics.log(this, "minute", fields);
        minuteDue = elapsed + MINUTE_MS;
        handler.postDelayed(this::minute, MINUTE_MS);
    }
}
