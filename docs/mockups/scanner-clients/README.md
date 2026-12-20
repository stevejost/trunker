# Scanner clients: desktop mockups

Approved desktop mockups for the scanner clients (maintainer, 2026-12-20).
Design: `docs/plans/2026-12-20-scanner-clients-design.md`. Epic: #264.

These are the sources of the boards in the maintainer's design canvas
("trunker scanner UI"). They need the canvas runtime (`support.js`, not in
this repository), so they do not open in a browser on their own. Read them
as a specification: layout, colours, labels, states and the interactions in
their scripts. The live canvas is private to the maintainer; ask them for
screenshots or access when a board is unclear.

| File | Board | Implemented in |
|---|---|---|
| `ScannerDesktop.dc.html` | Scanner · desktop v2: central controls, now playing, active and recent calls, colour key, role tweak (listener / operator / admin) | #253 |
| `Library.dc.html` | Scan lists, departments, department editor (rename, service, move, split, merge, delete) | #255 |
| `Import.dc.html` | RadioReference import and the reviewed re-import diff | #206 |
| `Inbox.dc.html` | Inbox: new and heard-on-air talkgroups to place | #206, #262 |
| `Profiles.dc.html` | People and access: edit rights, "Managing: name", copy my setup | #261 |
| `SignalDebugger.dc.html` | Signal debugger (admin only, desktop only): receiver health, band spectrum and waterfall with the alias mirror, channel table, constellation, eye and loop trends, per-frame voice quality, receiver events, locked developer tuning | #203 |

All names, talkgroups and unit IDs in the boards are synthetic. Layout
changes beyond these boards are UX decisions for the maintainer (CLAUDE.md).
The phone layout is not drawn yet (#256); the signal debugger stays desktop
only (maintainer, 2026-12-20).
