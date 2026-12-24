// What the Library's screens share: the talkgroup rows and the edits.

import { useMemo } from "react";

import type { Library } from "@trunker/client-core";
import { talkgroupRows } from "@trunker/scanner-web/library/view.ts";
import type { TalkgroupRow } from "@trunker/scanner-web/library/view.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { isNever } from "@trunker/scanner-web/scanner/view.ts";

/** A change to the library; it applies at once, to what plays too. */
export type Change = (edit: (library: Library) => Library) => void;

export function changeOf(store: ScannerStore): Change {
  return (edit) => store.act((now) => store.session.scanner.changeLibrary(edit, now));
}

/** The rows, made again only when something in them may have changed: the screen redraws at every call's event. */
export function useRows(store: ScannerStore): TalkgroupRow[] {
  const { scanner } = store.session;
  const never = Object.keys(scanner.settings.avoids).filter((talkgroup) => isNever(scanner, Number(talkgroup))).join();
  return useMemo(() => talkgroupRows(scanner), [scanner, scanner.library, scanner.talkgroups, scanner.talkgroups.size, never]);
}
