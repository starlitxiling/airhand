import assert from "node:assert/strict";
import test from "node:test";
import {
  exitIpadMode,
  getIpadToken,
  IpadDisplaySizeSync,
  isIpadMode,
  resolveImmersiveOnFullscreenChange,
  setIpadToken,
  shouldShowIpadFullscreenPill,
  shouldSyncIpadDisplaySize,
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

test("shouldShowIpadFullscreenPill only shows in non-standalone Safari tab while live and not fullscreen", () => {
  const base = {
    ipadActive: true,
    sessionLive: true,
    standalone: false,
    canFullscreen: true,
    inFullscreen: false,
    dismissed: false,
  };
  assert.equal(shouldShowIpadFullscreenPill(base), true);
  assert.equal(shouldShowIpadFullscreenPill({ ...base, standalone: true }), false);
  assert.equal(shouldShowIpadFullscreenPill({ ...base, inFullscreen: true }), false);
  assert.equal(shouldShowIpadFullscreenPill({ ...base, canFullscreen: false }), false);
  assert.equal(shouldShowIpadFullscreenPill({ ...base, sessionLive: false }), false);
  assert.equal(shouldShowIpadFullscreenPill({ ...base, ipadActive: false }), false);
  assert.equal(shouldShowIpadFullscreenPill({ ...base, dismissed: true }), false);
});

test("shouldSyncIpadDisplaySize uses exact 2px threshold on fullscreen transitions and 20px debounce on normal resize", () => {
  assert.equal(shouldSyncIpadDisplaySize({ w: 1194, h: 834 }, { w: 1194, h: 834 }, true), false);
  assert.equal(shouldSyncIpadDisplaySize({ w: 1194, h: 834 }, { w: 1194, h: 826 }, false), false);
  assert.equal(shouldSyncIpadDisplaySize({ w: 1194, h: 834 }, { w: 1194, h: 826 }, true), true);
  assert.equal(shouldSyncIpadDisplaySize({ w: 1194, h: 764 }, { w: 1194, h: 834 }, false), true);
});

test("IpadDisplaySizeSync flushes fullscreen viewport change observed during cold mount once Active arrives", () => {
  const sync = new IpadDisplaySizeSync();
  // 1. Cold mount starts at normal Safari tab size (1194x764).
  sync.beginSession("sess-1", { w: 1194, h: 764 });
  // 2. User taps fullscreen while mount is still Off -> viewport grows to 1194x834.
  sync.noteViewport("sess-1", { w: 1194, h: 834 }, true);
  // 3. Debounce fires BEFORE host reports Active: must return null and KEEP pending size.
  assert.equal(sync.takeDueSync("sess-1", false), null);
  // 4. Even if debounce fires right after Active(A) arrives before finishMount runs, single-sender
  //    deferral returns null so B is NEVER sent twice or raced against mount completion.
  assert.equal(sync.takeDueSync("sess-1", true), null);
  // 5. Mount completes with Active(1194x764) and live viewport 1194x834 -> emits B exactly once!
  assert.deepEqual(
    sync.finishMount("sess-1", { w: 1194, h: 764 }, { w: 1194, h: 834 }),
    { w: 1194, h: 834 },
  );
  // 6. Trailing debounce timer is now a no-op (B is NOT sent a second time).
  assert.equal(sync.takeDueSync("sess-1", true), null);
  // 7. User immediately exits fullscreen back to A (1194x764) BEFORE B's host receipt arrives:
  //    post-mount sync compares against lastSent=B and MUST emit A cleanly!
  sync.noteViewport("sess-1", { w: 1194, h: 764 }, true);
  assert.deepEqual(sync.takeDueSync("sess-1", true), { w: 1194, h: 764 });
  // 8. Session disconnect invalidates stale session state.
  sync.noteViewport("sess-1", { w: 1024, h: 768 }, true);
  sync.clear("sess-1");
  assert.equal(sync.takeDueSync("sess-1", true), null);
});

test("IpadDisplaySizeSync accumulates forceExact so trailing normal resize cannot downgrade an 8px fullscreen delta", () => {
  const sync = new IpadDisplaySizeSync();
  sync.beginSession("sess-2", { w: 1194, h: 834 });
  assert.equal(sync.finishMount("sess-2", { w: 1194, h: 834 }, { w: 1194, h: 834 }), null);
  // fullscreenchange schedules forceExact=true, then trailing normal resize fires with 8px diff.
  sync.noteViewport("sess-2", { w: 1194, h: 826 }, true);
  sync.noteViewport("sess-2", { w: 1194, h: 826 }, false);
  assert.deepEqual(sync.takeDueSync("sess-2", true), { w: 1194, h: 826 });
});

test("resolveImmersiveOnFullscreenChange restores immersive on re-entry after toolbar exit and preserves it on Safari exit in iPad mode", () => {
  // Toolbar exited fullscreen -> immersive became false; re-entering fullscreen restores immersive=true.
  assert.equal(resolveImmersiveOnFullscreenChange(true, true, false), true);
  // Safari native swipe/Esc exits fullscreen in iPad mode -> keeps immersive=true.
  assert.equal(resolveImmersiveOnFullscreenChange(false, true, true), true);
  // Non-iPad desktop/web exiting fullscreen -> exits immersive.
  assert.equal(resolveImmersiveOnFullscreenChange(false, false, true), false);
});
