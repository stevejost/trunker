// The server's address, and which servers the app may use.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";

import { checkConfig, parseServer, saveServer, savedServer } from "../src/server.ts";

describe("parseServer", () => {
  it("reduces an address to its origin, and adds https", () => {
    for (const typed of ["https://scanner.example", " scanner.example ", "https://scanner.example/app/?x=1#/library", "HTTPS://Scanner.Example"]) {
      assert.equal(parseServer(typed).href, "https://scanner.example/");
    }
    assert.equal(parseServer("scanner.example:8443").origin, "https://scanner.example:8443");
  });

  it("takes plain http for this device only", () => {
    assert.equal(parseServer("http://localhost:8089").origin, "http://localhost:8089");
    assert.equal(parseServer("http://127.0.0.1:8089").origin, "http://127.0.0.1:8089");
    for (const typed of ["http://scanner.example", "http://192.168.1.2:8080", "http://localhost.example", "ftp://scanner.example", "javascript://x"]) {
      assert.throws(() => parseServer(typed), /https/, typed);
    }
  });

  it("refuses what is no address, and credentials", () => {
    for (const typed of ["", "   ", "https://", "two words"]) assert.throws(() => parseServer(typed), /not a server address/, typed);
    assert.throws(() => parseServer("https://user:secret@scanner.example"), /password/);
  });
});

describe("checkConfig", () => {
  const server = new URL("https://scanner.example");
  const config = { issuer: "https://id.example", client_id: "app", resource: "https://scanner.example/" };

  it("takes a sign-in for this server", () => {
    checkConfig(server, config);
    checkConfig(server, { ...config, resource: "https://scanner.example/wire" });
  });

  it("refuses a sign-in for another server, which would get that one's tokens", () => {
    for (const resource of ["https://other.example", "https://scanner.example:8443", "http://scanner.example", "https://scanner.example.other.example", "scanner"]) {
      assert.throws(() => checkConfig(server, { ...config, resource }), /another server/, resource);
    }
  });

  it("refuses a server without sign-in, except this device", () => {
    assert.throws(() => checkConfig(server, null), /no sign-in/);
    checkConfig(new URL("http://localhost:8089"), null);
  });
});

describe("the saved server", () => {
  it("is kept, forgotten, and not trusted blindly", () => {
    const storage = new MemoryStorage();
    assert.equal(savedServer(storage), null);
    saveServer(storage, parseServer("scanner.example"));
    assert.equal(savedServer(storage)?.origin, "https://scanner.example");
    saveServer(storage, null);
    assert.equal(savedServer(storage), null);
    storage.set("trunker.mobile.v1.server", "http://scanner.example");
    assert.equal(savedServer(storage), null);
  });
});
