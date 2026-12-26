// What the page's Sentry set-up leaves out: an integration is dropped by its
// name, and a name the SDK does not know would drop nothing.

import assert from "node:assert/strict";
import { after, describe, it } from "node:test";

import { getClient, getDefaultIntegrations } from "@sentry/react";

import { startMonitoring } from "../src/platform/monitoring.ts";

describe("startMonitoring", () => {
  after(() => getClient()?.close());

  it("drops the SDK's console integration, by the name it has", () => {
    const names = getDefaultIntegrations({}).map(({ name }) => name);
    for (const name of ["Console", "Breadcrumbs"]) assert.ok(names.includes(name), name);
    startMonitoring("https://key@sentry.example/1", "");
    assert.equal(getClient()?.getIntegrationByName("Console"), undefined);
    assert.notEqual(getClient()?.getIntegrationByName("Breadcrumbs"), undefined, "the page's own, without clicks");
  });
});
