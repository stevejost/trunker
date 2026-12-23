package com.stevejost.trunker;

import static org.testng.Assert.assertEquals;
import static org.testng.Assert.assertFalse;
import static org.testng.Assert.assertTrue;

import android.media.AudioManager;
import com.stevejost.trunker.PlaybackModel.Focus;
import com.stevejost.trunker.PlaybackModel.Shown;
import org.testng.annotations.Test;

public class PlaybackModelTest {

    private static PlaybackModel playing() {
        PlaybackModel model = new PlaybackModel();
        model.setMuted(false);
        model.setFocus(PlaybackModel.requested(AudioManager.AUDIOFOCUS_REQUEST_GRANTED));
        return model;
    }

    @Test
    public void theFirstUnmuteIsNewAndARepeatedOneIsNot() {
        PlaybackModel model = new PlaybackModel();
        assertTrue(model.setMuted(false));
        assertFalse(model.setMuted(false));
        assertTrue(model.setMuted(true));
    }

    @Test
    public void playsWithTheFocus() {
        assertEquals(playing().shown(), Shown.PLAYING);
        assertFalse(playing().isInterrupted());
        assertFalse(playing().isLost());
    }

    @Test
    public void aCallInterruptsWithoutPausing() {
        for (int change : new int[] { AudioManager.AUDIOFOCUS_LOSS_TRANSIENT, AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK }) {
            PlaybackModel model = playing();
            model.setFocus(PlaybackModel.changed(change));
            assertTrue(model.isInterrupted());
            assertFalse(model.isLost());
            assertEquals(model.shown(), Shown.BUFFERING);
            model.setFocus(PlaybackModel.changed(AudioManager.AUDIOFOCUS_GAIN));
            assertFalse(model.isInterrupted());
            assertEquals(model.shown(), Shown.PLAYING);
        }
    }

    @Test
    public void anotherPlayerTakesTheSoundForGood() {
        PlaybackModel model = playing();
        model.setFocus(PlaybackModel.changed(AudioManager.AUDIOFOCUS_LOSS));
        assertTrue(model.isLost());
        model.setMuted(true); // as the page then does
        assertFalse(model.isLost());
        assertEquals(model.shown(), Shown.PAUSED);
    }

    @Test
    public void startingDuringACallWaitsAndARefusalIsALoss() {
        assertEquals(PlaybackModel.requested(AudioManager.AUDIOFOCUS_REQUEST_DELAYED), Focus.WAITING);
        assertEquals(PlaybackModel.requested(AudioManager.AUDIOFOCUS_REQUEST_FAILED), Focus.NONE);
    }

    @Test
    public void mutedIsPausedWhoeverHasTheSound() {
        PlaybackModel model = playing();
        model.setMuted(true);
        for (Focus focus : Focus.values()) {
            model.setFocus(focus);
            assertEquals(model.shown(), Shown.PAUSED);
            assertFalse(model.isInterrupted());
            assertFalse(model.isLost());
        }
    }
}
