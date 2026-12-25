// The user's role (design doc, "Content rules"): listener, operator or
// admin. It decides which panels and controls show; what data arrives is
// the server's decision (a listener's socket never carries unit IDs), so
// no role hides data the client received.

/** Who is using the page. */
export type Role = "listener" | "operator" | "admin";

/**
 * On the LAN there is no login: whoever opens `p25 --web` owns the
 * receiver, so the page runs as admin. A gateway that needs signing in
 * gives the role instead (#204).
 */
export const LAN_ROLE: Role = "admin";

/**
 * The page's role: `signedIn` is what the gateway said, null until it has.
 * Until then the page shows what everyone may see.
 */
export function pageRole(needsSignIn: boolean, signedIn: Role | null): Role {
  return needsSignIn ? (signedIn ?? "listener") : LAN_ROLE;
}

/** How the header names each role. */
export const ROLE_LABEL: Readonly<Record<Role, string>> = {
  listener: "Listener",
  operator: "Operator",
  admin: "Admin",
};

/** Whether the role sees the signal debugger (admin only, #203). */
export function seesSignal(role: Role): boolean {
  return role === "admin";
}

/** Whether the role sees who is connected; only a gateway that people sign in to can tell. */
export function seesStatus(needsSignIn: boolean, role: Role): boolean {
  return needsSignIn && role === "admin";
}

/** Whether the role may ask the server to save a conversation (#236): a debugging aid, admin only. */
export function mayInvestigate(role: Role): boolean {
  return role === "admin";
}
