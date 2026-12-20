// Developer tuning: the engine's shadow receiver knobs for the inspected
// channel's loop profile, grouped by loop, and the shadow against its
// twin. Knobs, units, ranges and live values all come from `info.knobs`.
// Listeners never hear any of it: the knobs drive a second receiver.

import { useEffect, useLayoutEffect, useRef, useState } from "react";

import type { Knob, SignalInspect } from "@trunker/protocol";

import { compareLines, sessionView } from "../signal/compare.ts";
import type { SessionView } from "../signal/compare.ts";
import { fixed, mhz } from "../signal/format.ts";
import { SLIDER_STEPS, formatKnobValue, groupKnobs, knobToPosition, knobValue, knobsFor, positionToKnob, roundKnobValue } from "../signal/knobs.ts";
import { READOUTS, readoutText } from "../signal/readouts.ts";
import type { SignalState, SignalStore } from "../signal/store.ts";
import { useCanvas } from "./canvas.ts";
import { drawConstellation } from "./plots.ts";

const LIVE_COLOUR = "#67E8F9";
const SHADOW_COLOUR = "#FBBF24";

/** A knob's value on the slider: positions for reals, the value itself for integers. */
function sliderOf(knob: Knob): { min: number; max: number; step: number; toSlider: (value: number) => number; fromSlider: (value: number) => number } {
  if (knob.kind === "integer" && knob.scale === "linear") {
    return { min: knob.min, max: knob.max, step: 1, toSlider: (value) => value, fromSlider: (value) => roundKnobValue(knob, value) };
  }
  return { min: 0, max: SLIDER_STEPS, step: 1, toSlider: (value) => knobToPosition(knob, value), fromSlider: (position) => positionToKnob(knob, position) };
}

/**
 * Quiet time after the last key before a keyboard change is sent, in ms:
 * each tune restarts the shadow and its twin, so a run of arrow steps is
 * one tune.
 */
const KEY_COMMIT_MS = 400;

/**
 * A slider's value while it is moved: shown in place of `current` until
 * committed, then sent once if it differs (the store skips a value already
 * in flight). Keys commit after KEY_COMMIT_MS of quiet.
 */
function useDraft(current: number, send: (value: number) => void) {
  const [draft, setDraftState] = useState<number | null>(null);
  const draftRef = useRef<number | null>(null);
  const currentRef = useRef(current);
  const sendRef = useRef(send);
  useLayoutEffect(() => {
    currentRef.current = current;
    sendRef.current = send;
  });
  const keyTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const stopTimer = () => {
    if (keyTimer.current !== null) clearTimeout(keyTimer.current);
    keyTimer.current = null;
  };
  useEffect(() => stopTimer, []);
  const change = (next: number) => {
    draftRef.current = next;
    setDraftState(next);
  };
  const commit = () => {
    stopTimer();
    const next = draftRef.current;
    draftRef.current = null;
    setDraftState(null);
    if (next !== null && next !== currentRef.current) sendRef.current(next);
  };
  const commitAfterKeys = () => {
    stopTimer();
    keyTimer.current = setTimeout(commit, KEY_COMMIT_MS);
  };
  return { shown: draft ?? current, change, commit, commitAfterKeys };
}

function KnobControl(props: { knob: Knob; session: SessionView; pending: number | undefined; disabled: boolean; onTune: (param: string, value: number) => void }) {
  const { knob, session, disabled } = props;
  const { value, overridden } = knobValue(knob, session.overrides);
  // The value the engine has or is about to have: a sent value shows until its reply.
  const current = props.pending ?? value;
  const { shown, change, commit, commitAfterKeys } = useDraft(current, (next) => props.onTune(knob.param, next));
  const slider = sliderOf(knob);
  const id = `knob-${knob.param}`;
  return (
    <div className="flex max-w-[420px] flex-[1_1_260px] flex-col gap-1 text-xs text-zinc-400">
      <div className="flex items-baseline justify-between gap-2">
        <label htmlFor={id} className="font-mono text-zinc-300">
          {knob.param}
        </label>
        <span className={`font-mono ${overridden || shown !== value ? "text-amber-300" : "text-zinc-300"}`}>{formatKnobValue(knob, shown)}</span>
      </div>
      <span id={`${id}-doc`}>{knob.doc}</span>
      {knob.kind === "flag" ? (
        <button
          id={id}
          type="button"
          aria-pressed={current >= 0.5}
          aria-describedby={`${id}-doc`}
          disabled={disabled}
          onClick={() => props.onTune(knob.param, current >= 0.5 ? 0 : 1)}
          className="self-start rounded-lg border border-edge bg-line px-3 py-1.5 font-semibold text-zinc-100 disabled:text-zinc-500"
        >
          {current >= 0.5 ? "On" : "Off"}
        </button>
      ) : (
        <input
          id={id}
          type="range"
          aria-describedby={`${id}-doc`}
          aria-valuetext={formatKnobValue(knob, shown)}
          min={slider.min}
          max={slider.max}
          step={slider.step}
          value={slider.toSlider(shown)}
          disabled={disabled}
          onChange={(event) => change(slider.fromSlider(Number(event.currentTarget.value)))}
          onPointerUp={commit}
          onKeyUp={commitAfterKeys}
          onBlur={commit}
          className={disabled ? "accent-zinc-500" : "accent-amber-400"}
        />
      )}
      <span className="flex flex-wrap items-center gap-2">
        <span>
          live {formatKnobValue(knob, knob.live)} · {formatKnobValue(knob, knob.min)} to {formatKnobValue(knob, knob.max)}
          {knob.scale === "log" ? ", log" : ""}
        </span>
        {knob.acquisition && <span className="rounded border border-edge px-1.5 text-[11px] text-zinc-300">acquisition only: judge by "acquired after"</span>}
        {overridden && !disabled && (
          <button type="button" onClick={() => props.onTune(knob.param, knob.live)} className="rounded border border-edge px-1.5 text-[11px] text-zinc-200 hover:border-zinc-400">
            Set to live
          </button>
        )}
      </span>
    </div>
  );
}

function SmallConstellation(props: { store: SignalStore; inspect: SignalInspect; which: "live" | "shadow" }) {
  const { store, inspect, which } = props;
  const ref = useCanvas(
    store,
    (context, width, height) =>
      drawConstellation(
        context,
        width,
        height,
        which === "live" ? store.trails.points.items : store.trails.shadowPoints.items,
        inspect.modulation,
        which === "live" ? LIVE_COLOUR : SHADOW_COLOUR,
      ),
    [which, inspect.modulation],
  );
  return (
    <figure className="m-0 flex flex-col items-center gap-1">
      <canvas ref={ref} className="block aspect-square w-40 rounded-[10px]" role="img" aria-label={`Constellation of the ${which} receiver`} />
      <figcaption className="text-xs text-zinc-400">{which === "live" ? "Live receiver" : "Shadow"}</figcaption>
    </figure>
  );
}

function Comparison(props: { store: SignalStore; inspect: SignalInspect }) {
  const { store, inspect } = props;
  const shadow = inspect.shadow;
  if (shadow === undefined) return null;
  const lines = shadow.compare === null ? [] : compareLines(shadow.compare);
  return (
    <div className="flex flex-wrap gap-5">
      <div className="flex gap-3">
        <SmallConstellation store={store} inspect={inspect} which="live" />
        <SmallConstellation store={store} inspect={inspect} which="shadow" />
      </div>
      <div className="min-w-0 flex-[1_1_320px]">
        <p className="mt-0 mb-1.5 text-xs text-zinc-400">
          Shadow {shadow.state.replace("_", " ")}
          {shadow.epoch_ms !== null && ` · epoch at stream ${fixed(shadow.epoch_ms / 1000, 1, "s")}`}
          {shadow.compare !== null && ` · totals over ${fixed(shadow.compare.span_s, 2, "s")}`}
          {shadow.sync !== null && ` · ${shadow.sync.state}, ${shadow.sync.losses} losses`}
        </p>
        <table className="w-full border-collapse text-xs">
          <thead>
            <tr className="text-left text-zinc-400">
              <th className="py-1 pr-2 font-medium">Since the epoch</th>
              <th className="py-1 pr-2 text-right font-medium">Twin (live knobs)</th>
              <th className="py-1 text-right font-medium">Shadow (session knobs)</th>
            </tr>
          </thead>
          <tbody>
            {lines.map((line) => (
              <tr key={line.label} className="border-t border-row">
                <td className="py-1 pr-2 text-zinc-300">{line.label}</td>
                <td className="py-1 pr-2 text-right font-mono">{line.reference}</td>
                <td className={`py-1 text-right font-mono ${line.differs ? "text-amber-300" : ""}`}>{line.shadow}</td>
              </tr>
            ))}
            {READOUTS[inspect.modulation].map((spec) => (
              <tr key={spec.key} className="border-t border-row" title={`${spec.title}. Loops of the live receiver (no twin readouts are sent) against the shadow's, over the last 250 ms`}>
                <td className="py-1 pr-2 text-zinc-300">{spec.label} (loops, now)</td>
                <td className="py-1 pr-2 text-right font-mono">{readoutText(spec, inspect.readouts)}</td>
                <td className="py-1 text-right font-mono">{readoutText(spec, shadow.readouts)}</td>
              </tr>
            ))}
          </tbody>
        </table>
        {shadow.compare === null && <p className="text-xs text-zinc-400">No totals yet: the shadow starts with the channel's next receiver.</p>}
      </div>
    </div>
  );
}

function stateLine(state: SignalState, session: SessionView, knobs: readonly Knob[]): { text: string; tone: string } {
  if (state.info?.knobs === undefined) return { text: "not offered by this server", tone: "text-zinc-400" };
  if (state.inspectHz === null) return { text: "inspect a channel to tune its shadow receiver", tone: "text-zinc-400" };
  if (knobs.length === 0) return { text: "no knobs for this receiver", tone: "text-zinc-400" };
  if (session.owner === "other") return { text: "read only · another client's session", tone: "text-zinc-300" };
  if (session.owner === "self") return { text: "session open · this session only · logged", tone: "text-amber-400" };
  return { text: "unlocked · session only · logged", tone: "text-amber-400" };
}

export function TuningPanel(props: { store: SignalStore; state: SignalState }) {
  const { store, state } = props;
  const { inspect, inspectHz } = state;
  const profile = inspect?.profile ?? (state.table?.rows.find((row) => row.frequency_hz === inspectHz)?.role === "control" ? "control" : "voice");
  const knobs = knobsFor(state.info?.knobs, profile);
  const session = sessionView(state.session, inspect, inspectHz);
  const line = stateLine(state, session, knobs);
  const disabled = state.feed !== "live" || inspectHz === null || session.owner === "other";
  return (
    <section aria-label="Developer tuning" className="flex flex-col gap-3 rounded-2xl border border-dashed border-zinc-600 bg-tuning-bg p-4">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <h2 className="m-0 text-[15px] font-semibold">
          Developer tuning{inspectHz !== null && <span className="font-mono"> · {mhz(inspectHz)}</span>}
          {knobs.length > 0 && <span className="font-normal text-zinc-400"> · {profile} receiver</span>}
        </h2>
        <span className={`font-mono text-xs ${line.tone}`}>{line.text}</span>
      </div>
      <p className="m-0 max-w-[880px] text-zinc-400">
        Shown only when the engine runs with the hidden debug flag. Knobs drive a shadow receiver on the inspected channel, beside a twin with the live
        knobs; listeners keep the live receiver. Changes last for this session, are logged, and never become defaults without a measured round on the
        gold recordings. Each change starts the shadow and twin again.
      </p>
      {state.tuneNotice !== null && (
        <div
          role="status"
          className={`rounded-lg border px-2.5 py-2 text-xs ${
            state.tuneNotice.tone === "warning" ? "border-amber-700 bg-amber-950 text-amber-100" : "border-green-800 bg-green-950 text-green-100"
          }`}
        >
          {state.tuneNotice.text}
        </div>
      )}
      {groupKnobs(knobs).map((group) => (
        <fieldset key={group.key} className="m-0 rounded-xl border border-line p-3">
          <legend className="px-1 text-[13px] font-semibold text-zinc-200">{group.label}</legend>
          <div className="flex flex-wrap gap-x-7 gap-y-4">
            {group.knobs.map((knob) => (
              <KnobControl
                key={knob.param}
                knob={knob}
                session={session}
                pending={state.pendingTunes[knob.param]}
                disabled={disabled}
                onTune={(param, value) => store.tune(param, value)}
              />
            ))}
          </div>
        </fieldset>
      ))}
      {knobs.length > 0 && (
        <div className="flex flex-wrap items-center gap-2.5">
          <button
            type="button"
            disabled={session.owner !== "self"}
            onClick={() => store.resetTune()}
            className="rounded-[10px] border border-edge bg-line px-3.5 py-2 font-semibold text-zinc-50 disabled:text-zinc-500"
          >
            Reset all to live
          </button>
          {session.overrides.length > 0 && (
            <span className="font-mono text-xs text-zinc-300">
              {session.overrides.map((override) => `${override.param} = ${override.value}`).join(" · ")}
            </span>
          )}
        </div>
      )}
      {inspect !== null && <Comparison store={store} inspect={inspect} />}
      <div className="flex flex-wrap items-center gap-2.5">
        <span className="text-xs text-zinc-400">Reproduce offline:</span>
        <code className="rounded-lg border border-line bg-inset px-2.5 py-1.5 font-mono text-xs text-zinc-300">
          p25 debug probe --role {profile} --set &lt;key&gt;=&lt;value&gt;
        </code>
      </div>
    </section>
  );
}
