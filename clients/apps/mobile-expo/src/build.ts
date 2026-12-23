// What this build was made for, from the environment at build time: never
// in the repository. Metro puts each value in where it is named in full.

/** A server without sign-in, by its /wire address, for the audio test. */
const wireUrl = process.env["EXPO_PUBLIC_WIRE_URL"] ?? "";
/** The gateway to sign in to. */
const server = process.env["EXPO_PUBLIC_SERVER"] ?? "";
/** The Clerk instance the app may sign in with, by its issuer. */
const issuer = process.env["EXPO_PUBLIC_CLERK_ISSUER"] ?? "";

export type Build = { kind: "wire"; url: string } | { kind: "server"; server: URL; issuer: string };

/** Throws, for whoever built the app, when the values do not make sense together. */
export function readBuild(values = { wireUrl, server, issuer }): Build {
  if (values.server === "") {
    if (values.wireUrl === "") throw new Error("Build with EXPO_PUBLIC_SERVER and EXPO_PUBLIC_CLERK_ISSUER, or with EXPO_PUBLIC_WIRE_URL");
    return { kind: "wire", url: values.wireUrl };
  }
  if (values.wireUrl !== "") throw new Error("Build with EXPO_PUBLIC_SERVER or EXPO_PUBLIC_WIRE_URL, not both");
  for (const [name, value] of [["EXPO_PUBLIC_SERVER", values.server], ["EXPO_PUBLIC_CLERK_ISSUER", values.issuer]] as const) {
    if (!URL.canParse(value) || new URL(value).origin !== value || !value.startsWith("https://")) throw new Error(`${name} must be an https origin, without a path`);
  }
  return { kind: "server", server: new URL(values.server), issuer: values.issuer };
}
