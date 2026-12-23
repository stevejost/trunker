// Safari's Audio Session API. By default Web Audio is "ambient" sound to
// iOS: silenced by the mute switch and by locking the screen. A scanner is
// playback, as a music app is. Elsewhere the API does not exist.

type WithAudioSession = { audioSession?: { type: string } };

/** Tell the system, if it asks, that this page's sound is playback. Call before the sound starts. */
export function declarePlayback(navigator: object): void {
  const { audioSession } = navigator as WithAudioSession;
  if (audioSession) audioSession.type = "playback";
}
