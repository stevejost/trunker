// Now playing, the centre of the board: the mode, the call, the level
// meter, why it plays, and the controls: Replay 10 s, Skip (the vanilla
// page's Continue), Hold, Hold wider (department), then priority, Avoid
// and, for admins, Investigate.

import { useEffect, useRef, useState } from "react";
import type { KeyboardEvent } from "react";

import { AVOID_OPTIONS, departmentName } from "@trunker/client-core";

import { METER_BARS, METER_MIN_PX, barHeight } from "../../audio/pull.ts";
import type { PeakHold } from "../../audio/pull.ts";
import { mayInvestigate } from "../../role.ts";
import type { Role } from "../../role.ts";
import type { ScannerStore } from "../../scanner/store.ts";
import { investigateText, investigateTitle, modeChip, nowInvestigateCall, nowPlaying } from "../../scanner/view.ts";
import { EmergencyBadge, Lock, NoEntry, PriorityMark, SECONDARY, ServiceBadge, Star } from "./bits.tsx";

/** How often the meter takes a level, in ms. */
const METER_STEP_MS = 60;

/** The board's wording of the timed avoid choices, by client-core's keys. "always" is the menu's last item. */
const AVOID_LABEL: Readonly<Record<string, string>> = {
  "15m": "For 15 minutes",
  "1h": "For 1 hour",
  "4h": "For 4 hours",
  tomorrow: "Until tomorrow morning",
};

/** Whether the user asked for less motion. */
function useReducedMotion(): boolean {
  const query = "(prefers-reduced-motion: reduce)";
  const [reduced, setReduced] = useState(() => window.matchMedia(query).matches);
  useEffect(() => {
    const list = window.matchMedia(query);
    const update = () => setReduced(list.matches);
    list.addEventListener("change", update);
    return () => list.removeEventListener("change", update);
  }, []);
  return reduced;
}

/**
 * The level meter: the output's peaks, newest on the right, redrawn in an
 * animation frame (never through a React render). With reduced motion it
 * holds still: a fixed shape while sound plays, flat in silence.
 */
function Meter(props: { peaks: PeakHold; live: boolean }) {
  const bars = useRef<(HTMLSpanElement | null)[]>([]);
  const reduced = useReducedMotion();
  const { peaks, live } = props;
  useEffect(() => {
    const levels = new Array<number>(METER_BARS).fill(0);
    let frame = 0;
    let last = 0;
    const draw = (time: number) => {
      frame = requestAnimationFrame(draw);
      if (time - last < METER_STEP_MS) return;
      last = time;
      levels.shift();
      levels.push(live ? peaks.take() : 0);
      if (reduced) {
        const sounding = levels.some((level) => level > 0.01);
        levels.forEach((_, index) => paint(index, sounding ? 0.15 + 0.5 * Math.sin((Math.PI * (index + 1)) / (METER_BARS + 1)) : 0));
        return;
      }
      levels.forEach((level, index) => paint(index, level));
    };
    const paint = (index: number, level: number) => {
      const bar = bars.current[index];
      if (!bar) return;
      const height = barHeight(level);
      bar.style.height = `${height}px`;
      bar.style.background = height > METER_MIN_PX ? "#4ADE80" : "#3F3F46";
    };
    frame = requestAnimationFrame(draw);
    return () => cancelAnimationFrame(frame);
  }, [peaks, live, reduced]);
  return (
    <div className="my-1 flex h-10 items-end gap-1" aria-hidden="true">
      {Array.from({ length: METER_BARS }, (_, index) => (
        <span
          key={index}
          ref={(node) => {
            bars.current[index] = node;
          }}
          className="w-1.5 rounded-[3px] bg-edge"
          style={{ height: `${METER_MIN_PX}px` }}
        />
      ))}
    </div>
  );
}

/** Avoid talkgroup ▾ and its menu: the timed choices, then Never listen. */
function AvoidMenu(props: { name: string | null; onPick: (key: string) => void }) {
  const [open, setOpen] = useState(false);
  const wrap = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    menu.current?.querySelector<HTMLButtonElement>("[role=menuitem]")?.focus();
    const outside = (event: MouseEvent) => {
      if (!wrap.current?.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener("click", outside);
    return () => document.removeEventListener("click", outside);
  }, [open]);
  useEffect(() => {
    if (props.name === null) setOpen(false);
  }, [props.name]);
  const close = (refocus: boolean) => {
    setOpen(false);
    if (refocus) button.current?.focus();
  };
  const keys = (event: KeyboardEvent<HTMLDivElement>) => {
    const items = [...(menu.current?.querySelectorAll<HTMLButtonElement>("[role=menuitem]") ?? [])];
    const index = items.indexOf(document.activeElement as HTMLButtonElement);
    let target: HTMLButtonElement | undefined;
    if (event.key === "Escape") close(true);
    else if (event.key === "ArrowDown") target = items[(index + 1) % items.length];
    else if (event.key === "ArrowUp") target = items[(index - 1 + items.length) % items.length];
    else if (event.key === "Home") target = items[0];
    else if (event.key === "End") target = items[items.length - 1];
    else if (event.key === "Tab") close(false);
    else return;
    if (event.key !== "Tab") event.preventDefault();
    target?.focus();
  };
  const pick = (key: string) => {
    close(true);
    props.onPick(key);
  };
  const timed = AVOID_OPTIONS.filter((option) => option.key !== "always");
  return (
    <div ref={wrap} className="relative">
      <button
        ref={button}
        type="button"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-controls="avoid-menu"
        disabled={props.name === null}
        onClick={() => setOpen(!open)}
        className={SECONDARY}
      >
        <NoEntry />
        Avoid talkgroup
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
          <polyline points="6 9 12 15 18 9" />
        </svg>
      </button>
      {open && props.name !== null && (
        <div
          ref={menu}
          id="avoid-menu"
          role="menu"
          aria-label={`Avoid ${props.name}`}
          onKeyDown={keys}
          className="absolute top-[46px] left-1/2 z-10 w-[250px] -translate-x-1/2 rounded-[14px] border border-edge bg-line p-1.5 text-left shadow-[0_16px_40px_rgba(0,0,0,0.5)]"
        >
          <div className="px-2.5 pt-2 pb-1.5 text-xs text-zinc-400">Avoid {props.name}</div>
          {timed.map((option) => (
            <button key={option.key} type="button" role="menuitem" tabIndex={-1} onClick={() => pick(option.key)} className="block w-full rounded-lg border-0 bg-transparent p-2.5 text-left text-zinc-100 hover:bg-edge focus-visible:bg-edge">
              {AVOID_LABEL[option.key] ?? option.label}
            </button>
          ))}
          <div className="mx-1.5 my-1 h-px bg-edge" />
          <button type="button" role="menuitem" tabIndex={-1} onClick={() => pick("always")} className="block w-full rounded-lg border-0 bg-transparent p-2.5 text-left font-semibold text-[#FCA5A5] hover:bg-edge focus-visible:bg-edge">
            Never listen to this talkgroup
          </button>
        </div>
      )}
    </div>
  );
}

/** Titles longer than this, in characters, do not fit the panel at full size. */
const LONG_TITLE = 20;

const SELECTED = "border border-zinc-50 bg-zinc-50 text-zinc-950";
const UNSELECTED = "border border-edge bg-line text-zinc-100 hover:border-zinc-500";

export function NowPlaying(props: { store: ScannerStore; role: Role; toast: string; say: (text: string) => void }) {
  const { store, say } = props;
  const scanner = store.session.scanner;
  const now = store.now();
  const view = nowPlaying(scanner, now, store.clipLabel);
  const chip = modeChip(scanner);
  const call = scanner.current();
  const wait = scanner.waiting(now);
  const holdTalkgroup = scanner.holdCandidate();
  const deptId = scanner.mode === "dept" ? scanner.holdDept : scanner.deptCandidate();
  const dept = deptId === null ? null : departmentName(scanner.library, deptId);
  const running = store.output.running;
  const muted = scanner.settings.muted;
  const level = call === null ? 0 : scanner.priority(call.talkgroup);
  const investigateCall = nowInvestigateCall(scanner);

  const skip = () => {
    const name = call !== null ? scanner.callLabel(call.talkgroups) : wait !== null ? scanner.callLabel(wait.talkgroups) : null;
    store.act((t) => scanner.continueScan(t));
    if (name !== null) say(`Skipped ${name} for ${scanner.settings.continueSeconds} s · back to ${scanner.mode === "scan" ? "scanning" : "your hold"}.`);
  };
  const hold = () => {
    if (scanner.mode === "hold") {
      store.act((t) => scanner.setMode("scan", t));
      say("Hold released · scanning.");
    } else if (holdTalkgroup !== null) {
      store.act((t) => scanner.setMode("hold", t));
      say(`Holding on ${scanner.label(holdTalkgroup)}. Emergencies still cut in.`);
    }
  };
  const holdDept = () => {
    if (scanner.mode === "dept") {
      store.act((t) => scanner.setMode("scan", t));
      say("Hold released · scanning.");
    } else if (dept !== null) {
      store.act((t) => scanner.setMode("dept", t));
      say(`Holding on department ${dept}. Emergencies still cut in.`);
    }
  };
  const replay = () => {
    if (!store.replayLast()) say("Nothing heard on that talkgroup to replay.");
  };
  const togglePriority = () => {
    if (call === null) return;
    store.act((t) => scanner.setPriority(call.talkgroup, level === 0 ? 2 : 0, t));
  };
  const avoid = (key: string) => {
    if (call === null) return;
    const name = scanner.label(call.talkgroup);
    store.act((t) => scanner.avoid(call.talkgroup, key, t));
    if (key === "always") say(`${name} will never play. Undo under Never listen.`);
    else say(`${name} avoided ${(AVOID_LABEL[key] ?? key).toLowerCase()}.`);
  };

  return (
    <section aria-label="Now playing" className="flex flex-col items-center gap-3.5 rounded-[20px] border border-line bg-panel px-7 pt-6 pb-[22px] text-center">
      <div className="flex flex-wrap items-center justify-center gap-2">
        <span className={`inline-flex items-center gap-2 rounded-full px-3 py-1.5 text-xs font-bold tracking-[0.06em] ${chip.held ? "bg-zinc-50 text-zinc-950" : "bg-[#052E16] text-[#86EFAC]"}`}>
          {chip.held ? <Lock size={13} /> : <span className="live-dot h-2 w-2 rounded-full bg-[#4ADE80]" aria-hidden="true" />}
          {chip.text}
        </span>
      </div>

      <div className="mt-1 flex min-h-[22px] flex-wrap items-center justify-center gap-2">
        {view.service !== null && <ServiceBadge service={view.service} size="large" />}
        {view.dept !== "" && <span className="font-medium text-zinc-300">{view.dept}</span>}
        <PriorityMark level={view.priority} boxed />
        {view.emergency && <EmergencyBadge size="large" />}
      </div>
      {/* One line of fixed height: a long name is set smaller, not wrapped, so nothing below moves. A phone has no room for that and wraps. */}
      <h1
        className={`m-0 h-12 w-full truncate leading-[48px] font-bold max-sm:h-auto max-sm:text-[32px] max-sm:leading-tight max-sm:whitespace-normal tracking-[-0.025em] ${view.title.length > LONG_TITLE ? "text-[28px]" : "text-[44px]"} ${view.state === "call" ? "" : "text-zinc-400"}`}
        title={view.titleDetail || view.title}
      >
        {view.title}
      </h1>
      <div className="min-h-[1.45em] font-mono text-zinc-400">{view.meta}</div>

      <Meter peaks={store.output.peaks} live={(call !== null || store.clipLabel !== null) && running && !muted} />
      <div className="flex min-h-7 flex-wrap items-center justify-center gap-2.5 text-[13px] text-zinc-400">
        <span>{view.why}</span>
        {store.clipLabel !== null && (
          <button type="button" onClick={() => store.stopReplay()} className="rounded-lg border border-edge bg-line px-2.5 py-1 text-xs font-semibold text-zinc-100">
            Stop replay
          </button>
        )}
      </div>

      <div className="mt-1.5 flex flex-wrap items-center justify-center gap-3.5">
        <button
          type="button"
          onClick={replay}
          disabled={!running || holdTalkgroup === null}
          title={running ? undefined : "Start audio first"}
          className="flex h-[52px] items-center gap-2 rounded-full border border-edge bg-line px-5 text-[15px] font-semibold text-zinc-100 hover:border-zinc-500 disabled:opacity-45"
        >
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <path d="M3 12a9 9 0 1 0 3-6.7" />
            <polyline points="3 3 3 9 9 9" />
          </svg>
          Replay 10 s
        </button>
        <button
          type="button"
          onClick={skip}
          disabled={call === null && wait === null}
          title={`Skip this talkgroup for ${scanner.settings.continueSeconds} s and scan on`}
          className="flex h-16 items-center gap-2.5 rounded-full border-0 bg-zinc-50 px-[34px] text-[17px] font-bold text-zinc-950 hover:bg-white disabled:opacity-45"
        >
          Skip
          <svg width="20" height="20" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <polygon points="5 4 15 12 5 20 5 4" />
            <line x1="19" y1="5" x2="19" y2="19" />
          </svg>
        </button>
        <button
          type="button"
          onClick={hold}
          aria-pressed={scanner.mode === "hold"}
          disabled={scanner.mode !== "hold" && holdTalkgroup === null}
          className={`flex h-[52px] items-center gap-2 rounded-full px-5 text-[15px] font-semibold disabled:opacity-45 ${scanner.mode === "hold" ? SELECTED : UNSELECTED}`}
        >
          <Lock />
          {scanner.mode === "hold" ? "Held · release" : "Hold"}
        </button>
      </div>

      <div className="flex flex-wrap items-center justify-center gap-2">
        <span className="mr-0.5 text-xs text-zinc-400">Hold wider:</span>
        <button
          type="button"
          onClick={holdDept}
          aria-pressed={scanner.mode === "dept"}
          disabled={scanner.mode !== "dept" && dept === null}
          title={dept === null ? "Needs a talkgroup with a department in the talkgroup table" : `Hold on every talkgroup in ${dept}`}
          className={`rounded-full px-3.5 py-2 text-[13px] font-semibold disabled:opacity-45 ${scanner.mode === "dept" ? SELECTED : UNSELECTED}`}
        >
          Department · {dept ?? "none"}
        </button>
      </div>

      <div className="mt-1 flex w-full flex-wrap justify-center gap-2 border-t border-line pt-3.5">
        <button type="button" onClick={togglePriority} aria-pressed={level > 0} disabled={call === null} className={SECONDARY}>
          <Star filled={level > 0} />
          {level > 0 ? `Priority P${level}` : "Make priority"}
        </button>
        <AvoidMenu name={call === null ? null : scanner.label(call.talkgroup)} onPick={avoid} />
        {mayInvestigate(props.role) && scanner.investigateAvailable() && (
          <button
            type="button"
            onClick={() => store.investigate(investigateCall)}
            disabled={!scanner.canInvestigate(investigateCall)}
            title={investigateTitle(scanner, investigateCall)}
            className={SECONDARY}
          >
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
              <circle cx="11" cy="11" r="7" />
              <line x1="21" y1="21" x2="16.65" y2="16.65" />
            </svg>
            {investigateText(scanner, investigateCall)}
          </button>
        )}
      </div>

      {/* Room for a message is kept, two lines on a phone and one elsewhere, so it moves nothing below. */}
      <div role="status" aria-live="polite" className="min-h-[39px] w-full max-sm:min-h-[58px]">
        {props.toast !== "" && <div className="box-border w-full rounded-[10px] bg-line px-3.5 py-2.5 text-[13px] text-zinc-100"><span className="line-clamp-1 max-sm:line-clamp-2" title={props.toast}>{props.toast}</span></div>}
      </div>
    </section>
  );
}
