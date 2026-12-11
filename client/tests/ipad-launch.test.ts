import assert from "node:assert/strict";
import test from "node:test";
import {
  exitIpadMode,
  getIpadToken,
  isIpadMode,
  setIpadToken,
} from "../src/lib/ipad-launch.ts";

function mockBrowser(initialHash: string) {
  const storage = new Map<string, string>();
  const loc = {
    pathname: "/",
    search: "",
    hash: initialHash,
    href: `https://mac-wujie.local:18443/${initialHash}`,
  };
  const hist = {
    replaceState(_state: unknown, _title: string, url: string) {
      const idx = url.indexOf("#");
      loc.hash = idx >= 0 ? url.slice(idx) : "";
      loc.href = `https://mac-wujie.local:18443${url}`;
    },
  };
  const ls = {
    getItem: (k: string) => storage.get(k) ?? null,
    setItem: (k: string, v: string) => {
      storage.set(k, v);
    },
    removeItem: (k: string) => {
      storage.delete(k);
    },
  };
  Object.defineProperty(globalThis, "location", { value: loc, configurable: true });
  Object.defineProperty(globalThis, "history", { value: hist, configurable: true });
  Object.defineProperty(globalThis, "localStorage", { value: ls, configurable: true });
  return { loc, storage };
}

test("iPad token stays in location.hash for iOS Web Clip and mirrors to localStorage", () => {
  const { loc, storage } = mockBrowser("#ipad=1&token=0123456789abcdef0123456789abcdef");
  assert.equal(isIpadMode(), true);
  assert.equal(getIpadToken(), "0123456789abcdef0123456789abcdef");
  // Must preserve #ipad=1&token=... in hash for Safari Add to Home Screen
  assert.equal(loc.hash, "#ipad=1&token=0123456789abcdef0123456789abcdef");
  assert.equal(storage.get("airhand.ipad.token"), "0123456789abcdef0123456789abcdef");

  // Updating token writes both storage and hash
  setIpadToken("fedcba9876543210fedcba9876543210");
  assert.equal(loc.hash, "#ipad=1&token=fedcba9876543210fedcba9876543210");
  assert.equal(getIpadToken(), "fedcba9876543210fedcba9876543210");

  // Exiting iPad mode clears location.hash so refresh does not re-lock into iPad mode (N3)
  exitIpadMode();
  assert.equal(loc.hash, "");
  assert.equal(isIpadMode(), false);
});
