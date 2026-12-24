// What this build was made for, from the environment at build time: never
// in the repository. Metro puts each value in where it is named in full.

/** A server without sign-in, by its /wire address, for the audio test. */
const wireUrl = process.env["EXPO_PUBLIC_WIRE_URL"] ?? "";
/** The address the first screen starts with. */
const server = process.env["EXPO_PUBLIC_SERVER"] ?? "";
/** The Clerk instance the app may sign in with natively, by its issuer. */
const issuer = process.env["EXPO_PUBLIC_CLERK_ISSUER"] ?? "";

export type Build =
  | { kind: "wire"; url: string }
  /** `server` and `issuer` are empty when the build names none; the user can choose any server either way. */
  | { kind: "app"; server: string; issuer: string };

/** Throws, for whoever built the app, when the values do not make sense together. */
export function readBuild(values = { wireUrl, server, issuer }): Build {
  if (values.wireUrl !== "") {
    if (values.server !== "") throw new Error("Build with EXPO_PUBLIC_SERVER or EXPO_PUBLIC_WIRE_URL, not both");
    return { kind: "wire", url: values.wireUrl };
  }
  for (const [name, value] of [["EXPO_PUBLIC_SERVER", values.server], ["EXPO_PUBLIC_CLERK_ISSUER", values.issuer]] as const) {
    if (value === "") continue;
    if (!URL.canParse(value) || new URL(value).origin !== value || !value.startsWith("https://")) throw new Error(`${name} must be an https origin, without a path`);
  }
  return { kind: "app", server: values.server, issuer: values.issuer };
}
