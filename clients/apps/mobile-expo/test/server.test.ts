// The server's address, and which servers the app may use.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";

import { checkConfig, pageToTell, parseServer, saveServer, savedServer } from "../src/server.ts";

describe("parseServer", () => {
  it("reduces an address to its origin, and adds https", () => {
    for (const typed of ["https://scanner.example", " scanner.example ", "https://scanner.example/app/?x=1#/library", "HTTPS://Scanner.Example"]) {
      assert.equal(parseServer(typed).href, "https://scanner.example/");
    }
    assert.equal(parseServer("scanner.example:8443").origin, "https://scanner.example:8443");
  });

  it("takes https only", () => {
    for (const typed of ["http://scanner.example", "http://localhost:8089", "http://192.0.2.2:8080", "ftp://scanner.example", "javascript://x"]) {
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
  const NONE = { server: "", issuer: "" };
  const config = { issuer: "https://id.example", client_id: "app", resource: "https://scanner.example/" };

  it("takes a sign-in for this server", () => {
    checkConfig(server, config, NONE);
    checkConfig(server, { ...config, resource: "https://scanner.example/wire" }, NONE);
  });

  it("refuses a sign-in for another server, which would get that one's tokens", () => {
    for (const resource of ["https://other.example", "https://scanner.example:8443", "http://scanner.example", "https://scanner.example.other.example", "scanner"]) {
      assert.throws(() => checkConfig(server, { ...config, resource }, NONE), /another server/, resource);
    }
  });

  it("refuses a server without sign-in", () => {
    assert.throws(() => checkConfig(server, null, NONE), /no sign-in/);
  });

  it("keeps the build's provider to the build's server", () => {
    const own = { server: "https://own.example", issuer: config.issuer };
    for (const issuer of [config.issuer, `${config.issuer}/`, "https://ID.example"]) {
      for (const extra of [{}, { token_template: "trunker" }]) {
        assert.throws(() => checkConfig(server, { ...config, ...extra, issuer }, own), /belongs to another server/, issuer);
      }
    }
    checkConfig(server, { ...config, issuer: "https://other-id.example" }, own);
    checkConfig(server, config, { ...own, server: server.origin });
    checkConfig(server, config, { ...own, server: "" }); // the build has no server to keep it to
  });
});

describe("pageToTell", () => {
  it("names the provider's host, but for the build's own server", () => {
    const server = new URL("https://scanner.example");
    const config = { issuer: "https://id.example:8443/realm", client_id: "app", resource: server.origin };
    assert.equal(pageToTell(server, config, { server: "https://own.example", issuer: "" }), "id.example:8443");
    assert.equal(pageToTell(server, config, { server: "", issuer: "" }), "id.example:8443");
    assert.equal(pageToTell(server, config, { server: server.origin, issuer: "" }), null);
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

  it("is asked for again when the storage does not answer", () => {
    const broken = new MemoryStorage();
    broken.get = () => {
      throw new Error("damaged");
    };
    assert.equal(savedServer(broken), null);
  });
});
