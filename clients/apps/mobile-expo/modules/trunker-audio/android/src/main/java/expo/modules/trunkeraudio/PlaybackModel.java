package expo.modules.trunkeraudio;

import android.media.AudioManager;

/** What the media session should say, from the user's mute and Android's audio focus. No Android calls, for the tests. */
final class PlaybackModel {

    /** What the lock screen shows. */
    enum Shown {
        PLAYING,
        PAUSED,
        /**
         * Another app has the sound for a while. Not PAUSED: Android stops treating a media service
         * as one when its session has been inactive for ten minutes, and a phone call can be longer.
         */
        BUFFERING,
    }

    /** Whether this app has the phone's sound. */
    enum Focus {
        NONE,
        HELD,
        /** Another app has it, and will give it back. */
        WAITING,
    }

    private boolean muted = true;
    private Focus focus = Focus.NONE;

    /** The focus after a request was answered with {@code result} (AudioManager.AUDIOFOCUS_REQUEST_*). */
    static Focus requested(int result) {
        return switch (result) {
            case AudioManager.AUDIOFOCUS_REQUEST_GRANTED -> Focus.HELD;
            case AudioManager.AUDIOFOCUS_REQUEST_DELAYED -> Focus.WAITING;
            default -> Focus.NONE;
        };
    }

    /** The focus after Android reported {@code change} (AudioManager.AUDIOFOCUS_*). */
    static Focus changed(int change) {
        return switch (change) {
            case AudioManager.AUDIOFOCUS_GAIN -> Focus.HELD;
            case AudioManager.AUDIOFOCUS_LOSS -> Focus.NONE;
            default -> Focus.WAITING; // transient, or asking us to play softer: speech under speech helps nobody
        };
    }

    /** The user muted or unmuted; true when that is new. It starts muted, so the first unmute is. */
    boolean setMuted(boolean muted) {
        boolean changed = muted != this.muted;
        this.muted = muted;
        return changed;
    }

    boolean isMuted() {
        return muted;
    }

    void setFocus(Focus focus) {
        this.focus = focus;
    }

    /** Whether to be silent though the user did not mute. */
    boolean isInterrupted() {
        return !muted && focus == Focus.WAITING;
    }

    /** Whether another app took the sound for good, which counts as Pause. */
    boolean isLost() {
        return !muted && focus == Focus.NONE;
    }

    /**
     * Playing through every silence and reconnect: "no call now" must not look like a pause, or
     * Android ends the service.
     */
    Shown shown() {
        if (muted) return Shown.PAUSED;
        return focus == Focus.WAITING ? Shown.BUFFERING : Shown.PLAYING;
    }
}
