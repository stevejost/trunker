// The user's role (design doc, "Content rules"): listener, operator or
// admin. It decides which panels and controls show; what data arrives is
// the server's decision (a listener's socket never carries unit IDs), so
// no role hides data the client received.

/** Who is using the page. */
export type Role = "listener" | "operator" | "admin";

/**
 * On the LAN there is no login: whoever opens `p25 --web` owns the
 * receiver, so the page runs as admin. Behind the gateway the role will
 * come from the signed-in profile (#204) instead of this constant.
 */
export const LAN_ROLE: Role = "admin";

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

/** Whether the role may ask the server to save a conversation (#236): a debugging aid, admin only. */
export function mayInvestigate(role: Role): boolean {
  return role === "admin";
}
