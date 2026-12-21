// @trunker/client-core: what every trunker client shares, with no React
// and no DOM. So far the /wire connection and the Opus decoders (#249);
// #252 adds the scanner logic and audio scheduling.

export * from "./connection.ts";
export * from "./audio/opus.ts";
export { Decimator } from "./audio/decimate.ts";
