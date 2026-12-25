// The shared header: logo, the system pill, the main navigation and the
// screen's own controls on the right. Scanner is the landing screen;
// History jumps to its Recent calls; Library holds the scan lists and
// departments (#255); Signal (#203) and Status are admin only.

import type { MouseEvent, ReactNode } from "react";

import { seesSignal } from "../role.ts";
import type { Role } from "../role.ts";
import { ROUTE_HREF } from "../routes.ts";
import type { Route } from "../routes.ts";

const LINK = "rounded-lg px-3.5 py-2 no-underline";
const CURRENT = `${LINK} bg-line font-semibold text-zinc-50`;
const OTHER = `${LINK} font-medium text-zinc-400 hover:text-zinc-50`;

/** The logo: the app icon's bars (mobile-expo's assets/icon.svg) and the name. */
function Logo() {
  return (
    <div className="flex items-center gap-2.5">
      <svg width="24" height="24" viewBox="0 0 24 24" fill="#F4F4F5" aria-hidden="true">
        <rect x="1.5" y="2" width="3" height="5.5" rx="1.5" />
        <rect x="6" y="2" width="3" height="8.5" rx="1.5" />
        <rect x="10.5" y="2" width="3" height="20" rx="1.5" fill="#4ADE80" />
        <rect x="15" y="2" width="3" height="8.5" rx="1.5" />
        <rect x="19.5" y="2" width="3" height="5.5" rx="1.5" />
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

export function Header(props: { route: Route; role: Role; status: boolean; pill: ReactNode; onHistory: () => void; children?: ReactNode }) {
  const { route } = props;
  const history = (event: MouseEvent<HTMLAnchorElement>) => {
    event.preventDefault();
    props.onHistory();
  };
  return (
    <header className="flex flex-wrap items-center gap-5 border-b border-line bg-header px-6 py-3">
      <Logo />
      {props.pill}
      <nav aria-label="Main" className="flex flex-wrap gap-0.5">
        <a href={ROUTE_HREF.scanner} aria-current={route === "scanner" ? "page" : undefined} className={route === "scanner" ? CURRENT : OTHER}>
          Scanner
        </a>
        <a href={ROUTE_HREF.library} aria-current={route === "library" ? "page" : undefined} className={route === "library" ? CURRENT : OTHER}>
          Library
        </a>
        <a href={`${ROUTE_HREF.scanner}`} onClick={history} className={OTHER}>
          History
        </a>
        {seesSignal(props.role) && (
          <a href={ROUTE_HREF.signal} aria-current={route === "signal" ? "page" : undefined} className={route === "signal" ? CURRENT : OTHER}>
            Signal
          </a>
        )}
        {props.status && (
          <a href={ROUTE_HREF.status} aria-current={route === "status" ? "page" : undefined} className={route === "status" ? CURRENT : OTHER}>
            Status
          </a>
        )}
      </nav>
      <div className="flex-1" />
      {props.children}
    </header>
  );
}
