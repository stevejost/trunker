// The shared header: logo, the system pill, the main navigation and the
// screen's own controls on the right. Scanner is the landing screen;
// History jumps to its Recent calls; Library comes with #255; Signal is
// admin only (#203).

import type { MouseEvent, ReactNode } from "react";

import { seesSignal } from "../role.ts";
import type { Role } from "../role.ts";
import { ROUTE_HREF } from "../routes.ts";
import type { Route } from "../routes.ts";

const LINK = "rounded-lg px-3.5 py-2 no-underline";
const CURRENT = `${LINK} bg-line font-semibold text-zinc-50`;
const OTHER = `${LINK} font-medium text-zinc-400 hover:text-zinc-50`;

/** The logo: radio waves and the name. */
function Logo() {
  return (
    <div className="flex items-center gap-2.5">
      <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="#F4F4F5" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
        <circle cx="12" cy="12" r="2" />
        <path d="M8.5 8.5a5 5 0 0 0 0 7" />
        <path d="M15.5 8.5a5 5 0 0 1 0 7" />
        <path d="M5.6 5.6a9 9 0 0 0 0 12.8" />
        <path d="M18.4 5.6a9 9 0 0 1 0 12.8" />
      </svg>
      <span className="text-lg font-bold tracking-tight">trunker</span>
    </div>
  );
}

/** The rounded pill beside the logo: a status dot, then the screen's content. */
export function SystemPill(props: { dot: string; pulse: boolean; children: ReactNode }) {
  return (
    <div className="flex items-center gap-2 rounded-full border border-line bg-panel px-3 py-[5px]">
      <span className={`h-2 w-2 flex-none rounded-full ${props.dot} ${props.pulse ? "live-dot" : ""}`} aria-hidden="true" />
      {props.children}
    </div>
  );
}

export function Header(props: { route: Route; role: Role; pill: ReactNode; onHistory: () => void; children?: ReactNode }) {
  const { route } = props;
  const history = (event: MouseEvent<HTMLAnchorElement>) => {
    event.preventDefault();
    props.onHistory();
  };
  return (
    <header className="flex flex-wrap items-center gap-5 border-b border-line bg-header px-6 py-3">
      <Logo />
      {props.pill}
      <nav aria-label="Main" className="flex gap-0.5">
        <a href={ROUTE_HREF.scanner} aria-current={route === "scanner" ? "page" : undefined} className={route === "scanner" ? CURRENT : OTHER}>
          Scanner
        </a>
        <span aria-disabled="true" title="Coming soon" className={`${LINK} cursor-not-allowed font-medium text-zinc-600`}>
          Library
          <span className="sr-only"> (coming soon)</span>
        </span>
        <a href={`${ROUTE_HREF.scanner}`} onClick={history} className={OTHER}>
          History
        </a>
        {seesSignal(props.role) && (
          <a href={ROUTE_HREF.signal} aria-current={route === "signal" ? "page" : undefined} className={route === "signal" ? CURRENT : OTHER}>
            Signal
          </a>
        )}
      </nav>
      <div className="flex-1" />
      {props.children}
    </header>
  );
}
