import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildAppDisplayInfo,
  isStandaloneMacApp,
  isValidApplicationHello,
  resolveApplicationEvent,
  resolveApplicationHandoff,
  shouldRecheckApplicationLock,
} from "../src/lib/session-app.ts";

test("isStandaloneMacApp and isValidApplicationHello enforce platform and single-stream bounds", () => {
  assert.equal(isStandaloneMacApp(true, "mac", "desktop"), true);
  assert.equal(isStandaloneMacApp(false, "mac", "desktop"), false);
  assert.equal(isStandaloneMacApp(true, "win", "desktop"), false);
  assert.equal(isStandaloneMacApp(true, "mac", "web"), false);

  assert.equal(
    isValidApplicationHello({ platform: "mac", displays: [], shown: [], maxStreams: 1 }),
    true,
  );
  assert.equal(
    isValidApplicationHello({ platform: "windows", displays: [], shown: [] }),
    true,
  );
  assert.equal(
    isValidApplicationHello({ platform: "linux", displays: [], shown: [], maxStreams: 1 }),
    false,
  );
  assert.equal(
    isValidApplicationHello({
      platform: "mac",
      displays: [{ index: 0, name: "Main", x: 0, y: 0, width: 100, height: 100, primary: true }],
      shown: [],
      maxStreams: 1,
    }),
    false,
  );
  assert.equal(
    isValidApplicationHello({ platform: "mac", displays: [], shown: [0], maxStreams: 1 }),
    false,
  );
  assert.equal(
    isValidApplicationHello({ platform: "mac", displays: [], shown: [], maxStreams: 2 }),
    false,
  );
});

test("buildAppDisplayInfo keys display identity to window id instead of title", () => {
  assert.deepEqual(buildAppDisplayInfo({ id: 99, title: "WeChat", width: 800, height: 600 }), {
    index: 0,
    name: "app:99",
    x: 0,
    y: 0,
    width: 800,
    height: 600,
    primary: true,
  });
});

test("resolveApplicationHandoff collapses console only when live popout is ready and active", () => {
  const base = {
    hasClosedHandler: true,
    disposed: false,
    state: "live",
    appReady: true,
    popoutCount: 1,
    activeViewId: "app1",
    sessionId: "app1",
    sessions: [
      { id: "app1", application: true, isPoppedZero: true },
      { id: "app2", application: true, isPoppedZero: true },
      { id: "desk1", application: false, isPoppedZero: false },
    ],
  };

  assert.equal(resolveApplicationHandoff(base), "desk1");
  assert.equal(
    resolveApplicationHandoff({
      ...base,
      sessions: [{ id: "app1", application: true, isPoppedZero: true }],
    }),
    "minimize",
  );
  assert.equal(resolveApplicationHandoff({ ...base, hasClosedHandler: false }), null);
  assert.equal(resolveApplicationHandoff({ ...base, appReady: false }), null);
  assert.equal(resolveApplicationHandoff({ ...base, popoutCount: 0 }), null);
  assert.equal(resolveApplicationHandoff({ ...base, activeViewId: "desk1" }), null);
  assert.equal(resolveApplicationHandoff({ ...base, disposed: true }), null);
  assert.equal(resolveApplicationHandoff({ ...base, state: "reconnecting" }), null);
});

test("resolveApplicationEvent handles dedicated gating, stale window updates, and lock recheck", () => {
  const win = { id: 7, title: "Notes", width: 1000, height: 700 };
  const ctx = { hostPlatform: "mac" as const, isDesktopApi: true, hasCheckLockApi: true };

  // Ignore mismatched window update while disabling dedicated when unsupported.
  const stale = resolveApplicationEvent(
    {
      appWindow: win,
      appFirstSeq: 1,
      appState: "active",
      supportsDedicated: true,
      dedicated: true,
      unlockLatched: false,
      unlockBusy: false,
    },
    { type: "applications", state: "active", windows: [{ ...win, id: 8 }], firstSeq: 2, supportsDedicated: false },
    ctx,
  );
  assert.deepEqual(stale, { kind: "ignore", supportsDedicated: false, dedicated: false });

  // Matching window update with new firstSeq replaces canvas.
  const update = resolveApplicationEvent(
    {
      appWindow: win,
      appFirstSeq: 1,
      appState: "active",
      supportsDedicated: true,
      dedicated: true,
      unlockLatched: false,
      unlockBusy: false,
    },
    { type: "applications", state: "inactive", windows: [win], firstSeq: 2, supportsDedicated: true },
    ctx,
  );
  assert.deepEqual(update, {
    kind: "update",
    supportsDedicated: true,
    dedicated: true,
    window: win,
    appState: "inactive",
    replaceCanvas: true,
    firstSeq: 2,
  });

  // Transition from locked -> choose clears error and triggers recheckLock.
  const reset = resolveApplicationEvent(
    {
      appWindow: null,
      appFirstSeq: undefined,
      appState: "locked",
      supportsDedicated: false,
      dedicated: false,
      unlockLatched: false,
      unlockBusy: false,
    },
    { type: "applications", state: "choose", windows: [win], firstSeq: 0 },
    ctx,
  );
  assert.deepEqual(reset, {
    kind: "reset",
    supportsDedicated: false,
    dedicated: false,
    windows: [win],
    appState: "choose",
    clearUnlockError: true,
    recheckLock: true,
  });

  // Busy unlock suppresses redundant recheck.
  assert.equal(
    shouldRecheckApplicationLock({
      nextState: "choose",
      previousState: "locked",
      unlockLatched: true,
      unlockBusy: true,
      isDesktopApi: true,
      hasCheckLockApi: true,
      hostPlatform: "mac",
    }),
    false,
  );
});
