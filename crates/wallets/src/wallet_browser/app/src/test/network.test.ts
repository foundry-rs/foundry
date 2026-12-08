import assert from "node:assert/strict";
import { test } from "node:test";
import { mainnet } from "viem/chains";

import {
  api,
  formatNetwork,
  takeSessionTokenFromUrl,
  transactionTargetChainId,
} from "../src/utils/helpers.ts";

test("shows known and custom network names with chain IDs", () => {
  assert.equal(formatNetwork(mainnet.id), `${mainnet.name} (chain ID 1)`);
  assert.equal(
    formatNetwork(Number.MAX_SAFE_INTEGER),
    "Chain 9007199254740991 (chain ID 9007199254740991)",
  );
  assert.equal(formatNetwork(undefined), "Unknown network");
});

test("uses the transaction chain ID before the connected wallet chain", () => {
  assert.equal(transactionTargetChainId({ chainId: "0xa" }, mainnet.id), 10);
  assert.equal(transactionTargetChainId({ chainId: "10" }, mainnet.id), 10);
  assert.equal(transactionTargetChainId({}, mainnet.id), mainnet.id);
});

test("does not display a malformed requested chain as the connected network", () => {
  assert.equal(transactionTargetChainId({ chainId: "not-a-chain" }, mainnet.id), undefined);
});

test("authenticates same-origin API calls with the token from the opened URL", async (t) => {
  const calls: unknown[] = [];
  t.mock.method(globalThis, "fetch", async (input: string, init: RequestInit) => {
    calls.push([input, (init.headers as Record<string, string>)["X-Session-Token"]]);
    return Response.json({ status: "ok" });
  });
  const urls: unknown[] = [];
  Object.assign(globalThis, {
    window: {
      location: { pathname: "/", search: "", hash: "#token=token" },
      history: { replaceState: (_state: unknown, _title: string, url: string) => urls.push(url) },
    },
  });
  t.after(() => {
    Reflect.deleteProperty(globalThis, "window");
    sessionStorage.clear();
  });

  takeSessionTokenFromUrl();
  await api("/api/session");

  assert.deepEqual(urls, ["/"]);
  assert.deepEqual(calls, [["/api/session", "token"]]);
});

test("authenticates with the URL token when site storage is blocked", async (t) => {
  const calls: unknown[] = [];
  t.mock.method(globalThis, "fetch", async (input: string, init: RequestInit) => {
    calls.push([input, (init.headers as Record<string, string>)["X-Session-Token"]]);
    return Response.json({ status: "ok" });
  });
  const urls: unknown[] = [];
  Object.assign(globalThis, {
    window: {
      location: { pathname: "/", search: "", hash: "#token=blocked" },
      history: { replaceState: (_state: unknown, _title: string, url: string) => urls.push(url) },
    },
  });
  // Browsers that block site data throw when the page touches `sessionStorage`.
  const storage = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  Object.defineProperty(globalThis, "sessionStorage", {
    configurable: true,
    get() {
      throw new DOMException("Access is denied for this document.", "SecurityError");
    },
  });
  t.after(() => {
    Reflect.deleteProperty(globalThis, "window");
    if (storage) Object.defineProperty(globalThis, "sessionStorage", storage);
  });

  takeSessionTokenFromUrl();
  await api("/api/session");

  assert.deepEqual(urls, ["/"]);
  assert.deepEqual(calls, [["/api/session", "blocked"]]);
});
