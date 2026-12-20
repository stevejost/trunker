// @trunker/protocol: trunker-wire for TypeScript clients.
//
// The message types and constants in ./generated/ come from the Rust types
// in crates/wire (ts-rs); regenerate them with
//   TRUNKER_REGENERATE=1 cargo test -p trunker-wire --lib typescript
// The frame codec is ./framing.ts.

export * from "./generated/index.ts";
export * from "./framing.ts";
