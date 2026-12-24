// The app's native module (TrunkerAudioModule.kt and .swift), typed.

import { NativeModule, requireNativeModule } from "expo";

/** A decoder's id. */
export type DecoderHandle = number;

type Events = {
  /** The sound output wants this many more samples, through `push`. */
  pull: (event: { samples: number }) => void;
  /** Play or pause: lock screen, notification, headset, or another app that took the sound for good. */
  control: (event: { play: boolean }) => void;
  /** Another app has the sound for a while, or gave it back. */
  interrupted: (event: { on: boolean }) => void;
  /** The media service ended by itself. */
  stopped: (event: { why: string }) => void;
  /** The phone moved to another network, or iOS had suspended the app: the connection is dead. */
  network: (event: Record<string, never>) => void;
};

declare class TrunkerAudio extends NativeModule<Events> {
  createDecoder(): DecoderHandle;
  /** Decode `packet` into `out`: the samples written, or a negative libopus error. */
  decode(decoder: DecoderHandle, packet: Uint8Array, out: Float32Array): number;
  closeDecoder(decoder: DecoderHandle): void;
  startSound(): void;
  stopSound(): void;
  setVolume(volume: number): void;
  push(samples: Float32Array): void;
  soundRunning(): boolean;
  /** Start the media service, which keeps the app alive with the screen locked. Rejects when the system does not allow it. */
  startPlayback(title: string, text: string, muted: boolean): Promise<void>;
  updatePlayback(title: string, text: string, muted: boolean): void;
  stopPlayback(why: string): void;
  /** Keep JavaScript's timers going for `ms`, also with the app hidden and no media service. */
  holdTimers(ms: number): void;
  /** For the log's line each minute; returns the underruns since the last beat. */
  beat(lateMs: number, page: string, wire: string, reconnects: number, samples: number): number;
  /** Log that JavaScript failed, and where: never the error's own text. */
  noteError(from: string): void;
  readLog(): string;
  shareLog(): void;
  clearLog(): void;
  /** Whether Android lets the app use the battery unrestricted. */
  batteryExempt(): boolean;
  /** Ask the user to allow that; false when the phone has no such question. */
  askBatteryExemption(): boolean;
}

export const native = requireNativeModule<TrunkerAudio>("TrunkerAudio");
