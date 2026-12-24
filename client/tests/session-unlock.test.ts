import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import { ConnectionAttempt } from "../src/lib/connection-attempt.ts";
import { RemoteInput } from "../src/lib/input.ts";
import {
  buildAppDisplayInfo,
  isStandaloneMacApp,
  isValidApplicationHello,
  resolveApplicationEvent,
  resolveApplicationHandoff,
} from "../src/lib/session-app.ts";
import {
  applyRecheckResult,
  applyUnlockResult,
  applyUnlockSecretCheck,
  canRunManualUnlock,
  classifyUnlockError,
  extractUnlockError,
  reconcileSystemStatus,
  resolveUnlockBanner,
  supportsUnlockPlatform,
} from "../src/lib/session-unlock.ts";

function status(overrides: Partial<{
  reqId: number;
  locked: boolean;
  uacPrompt: boolean;
  userLoggedIn: boolean;
  desktopName: string;
  capsLock: boolean;
  sasRequired: boolean;
  trayReady: boolean;
}> = {}) {
  return {
    reqId: 1,
    locked: false,
    uacPrompt: false,
    userLoggedIn: true,
    desktopName: "default",
    capsLock: false,
    sasRequired: false,
    trayReady: true,
    ...overrides,
  };
}

function createSessionUnlockHarness() {
  const source = fs
    .readFileSync(new URL("../src/lib/session.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nglobalThis.RemoteSession = RemoteSession;";
  const calls: string[] = [];
  const api: any = {
    kind: "desktop",
    command: async (c: any) => {
      calls.push(`cmd:${c.cmd}`);
    },
  };
  const sandbox: any = {
    console,
    performance,
    clearTimeout,
    setTimeout,
    clearInterval,
    setInterval,
    queueMicrotask,
    AbortController,
    ConnectionAttempt,
    RemoteInput,
    isIpadMode: () => false,
    OS: "mac",
    store: { get: () => ({ enhance: "off", decoders: ["h264"], chroma444Decoder: false }) },
    api,
    t: (key: string) => key,
    buildAppDisplayInfo,
    isStandaloneMacApp,
    isValidApplicationHello,
    resolveApplicationEvent,
    resolveApplicationHandoff,
    applyRecheckResult,
    applyUnlockResult,
    applyUnlockSecretCheck,
    canRunManualUnlock,
    classifyUnlockError,
    extractUnlockError,
    reconcileSystemStatus,
    supportsUnlockPlatform,
  };
  vm.runInNewContext(js, sandbox);
  const session = Object.create(sandbox.RemoteSession.prototype);
  let emits = 0;
  Object.assign(session, {
    code: "123456",
    sid: 42,
    state: "live",
    disposed: false,
    application: false,
    appState: null,
    hostPlatform: "mac",
    viewOnly: false,
    hasUnlockSecret: true,
    unlockBusy: false,
    checkingLock: false,
    unlockError: null,
    unlockLatched: false,
    autoUnlockPref: false,
    manualUnlockPending: false,
    entryLockChecked: false,
    justLockedLocally: false,
    statusSupported: null,
    statusReqSeq: 1,
    systemStatus: null,
    emit() {
      emits++;
    },
    listApplications() {
      calls.push("listApplications");
    },
  });
  return { session, api, calls, getEmits: () => emits };
}

test("reconcileSystemStatus clears desktop latch directly without requesting application recheck", () => {
  const baseInput = {
    entryLockChecked: false,
    justLockedLocally: false,
    hasUnlockSecret: true,
    manualUnlockPending: false,
    unlockBusy: false,
    unlockLatched: true,
  };
  const baseCtx = { application: false, appState: null, autoUnlock: true, viewOnly: false };

  const confirmed = reconcileSystemStatus(baseInput, status({ locked: false }), baseCtx);
  assert.deepEqual(confirmed, {
    entryLockChecked: true,
    justLockedLocally: false,
    clearLatch: true,
    clearError: true,
    refreshApplications: false,
    shouldAutoUnlock: false,
  });

  // Do not clear latch when logged out or blocked by UAC / SAS.
  assert.equal(reconcileSystemStatus(baseInput, status({ locked: false, userLoggedIn: false }), baseCtx).clearLatch, false);
  assert.equal(reconcileSystemStatus(baseInput, status({ locked: false, uacPrompt: true }), baseCtx).clearLatch, false);
  assert.equal(reconcileSystemStatus(baseInput, status({ locked: false, sasRequired: true }), baseCtx).clearLatch, false);
});

test("reconcileSystemStatus gates desktop auto-unlock and separates application sessions", () => {
  const baseInput = {
    entryLockChecked: false,
    justLockedLocally: false,
    hasUnlockSecret: true,
    manualUnlockPending: false,
    unlockBusy: false,
    unlockLatched: false,
  };
  const desktopCtx = { application: false, appState: null, autoUnlock: true, viewOnly: false };

  assert.equal(reconcileSystemStatus(baseInput, status({ locked: true }), desktopCtx).shouldAutoUnlock, true);
  assert.equal(
    reconcileSystemStatus({ ...baseInput, entryLockChecked: true }, status({ locked: true }), desktopCtx).shouldAutoUnlock,
    false,
  );
  assert.equal(
    reconcileSystemStatus(
      { ...baseInput, entryLockChecked: true, justLockedLocally: true },
      status({ locked: true }),
      desktopCtx,
    ).shouldAutoUnlock,
    true,
  );
  assert.equal(
    reconcileSystemStatus({ ...baseInput, manualUnlockPending: true }, status({ locked: true }), desktopCtx).shouldAutoUnlock,
    false,
  );
  assert.equal(
    reconcileSystemStatus({ ...baseInput, unlockLatched: true }, status({ locked: true }), desktopCtx).shouldAutoUnlock,
    false,
  );

  // Application sessions never auto-unlock, and refresh window list once unlocked.
  const appCtx = { application: true, appState: "locked" as const, autoUnlock: true, viewOnly: false };
  assert.equal(reconcileSystemStatus(baseInput, status({ locked: true }), appCtx).shouldAutoUnlock, false);
  const appUnlocked = reconcileSystemStatus(baseInput, status({ locked: false }), appCtx);
  assert.equal(appUnlocked.refreshApplications, true);
  assert.equal(appUnlocked.clearLatch, false);
});

test("manual unlock stays decoupled from saved-secret latch and banner never masks specific errors", () => {
  assert.equal(canRunManualUnlock("pw", true, "locked", true), true);
  assert.equal(canRunManualUnlock("", true, "locked", true), false);
  assert.equal(canRunManualUnlock("pw", false, "locked", true), false);
  assert.equal(canRunManualUnlock("pw", true, "choose", true), false);
  assert.equal(canRunManualUnlock("pw", true, "locked", false), false);
  assert.equal(canRunManualUnlock(undefined, false, null, false), true);

  assert.deepEqual(classifyUnlockError("unlock_not_submitted", false), {
    latch: false,
    key: "unlock.notSubmitted",
  });
  assert.deepEqual(classifyUnlockError("unlock_latched: bad secret", false), {
    latch: true,
    key: "unlock.latched",
  });
  assert.deepEqual(classifyUnlockError("unlock_unconfirmed", true), {
    latch: true,
    key: "unlock.unconfirmed",
  });
  assert.deepEqual(classifyUnlockError("wrong password", true), {
    latch: false,
    key: "apps.manualFailed",
  });
  assert.equal(extractUnlockError({ detail: "unlock_latched" }), "unlock_latched");

  assert.equal(resolveUnlockBanner(false, null, "Latched"), null);
  assert.equal(resolveUnlockBanner(true, null, "Latched"), "Latched");
  assert.equal(resolveUnlockBanner(true, "unlock_latched", "Latched"), "Latched");
  assert.equal(resolveUnlockBanner(true, "Manual failed", "Latched"), "Manual failed");
});

test("applyUnlockSecretCheck preserves latch unless explicitly cleared or deleted", () => {
  const latched = { hasUnlockSecret: true, unlockLatched: true, unlockError: "unlock.latched" };
  assert.deepEqual(applyUnlockSecretCheck(latched, true, false), latched);
  assert.deepEqual(applyUnlockSecretCheck(latched, true, true), {
    hasUnlockSecret: true,
    unlockLatched: false,
    unlockError: null,
  });
  assert.deepEqual(applyUnlockSecretCheck(latched, false, false), {
    hasUnlockSecret: false,
    unlockLatched: false,
    unlockError: null,
  });
});

test("RemoteSession.saveUnlockSecret and deleteUnlockSecret only update state after backend RPC succeeds", async () => {
  const h = createSessionUnlockHarness();
  const s = h.session;
  s.unlockLatched = true;
  s.unlockError = "unlock.latched";
  s.hasUnlockSecret = true;

  // Failed save must NOT optimistically clear latch or error.
  h.api.unlockSecretSave = async () => {
    throw new Error("disk full");
  };
  h.api.unlockSecretHas = async () => true;
  await assert.rejects(() => s.saveUnlockSecret("new-pass"), /disk full/);
  assert.equal(s.hasUnlockSecret, true);
  assert.equal(s.unlockLatched, true);
  assert.equal(s.unlockError, "unlock.latched");

  // Save succeeds, but refresh fails -> still must NOT clear latch.
  h.api.unlockSecretSave = async () => {};
  h.api.unlockSecretHas = async () => {
    throw new Error("unlock_secret_unreadable");
  };
  await s.saveUnlockSecret("new-pass");
  assert.equal(s.hasUnlockSecret, false);
  assert.equal(s.unlockLatched, true);
  assert.equal(s.unlockError, "unlock.unreadable");

  // Save succeeds and refresh confirms secret -> clears latch cleanly.
  h.api.unlockSecretHas = async () => true;
  await s.saveUnlockSecret("fixed-pass");
  assert.equal(s.hasUnlockSecret, true);
  assert.equal(s.unlockLatched, false);
  assert.equal(s.unlockError, null);

  // Failed delete leaves state untouched.
  s.unlockLatched = true;
  s.unlockError = "unlock.latched";
  h.api.unlockSecretDelete = async () => {
    throw new Error("permission denied");
  };
  await assert.rejects(() => s.deleteUnlockSecret(), /permission denied/);
  assert.equal(s.hasUnlockSecret, true);
  assert.equal(s.unlockLatched, true);
  assert.equal(s.unlockError, "unlock.latched");

  // Successful delete refreshes state and clears latch.
  h.api.unlockSecretDelete = async () => true;
  h.api.unlockSecretHas = async () => false;
  await s.deleteUnlockSecret();
  assert.equal(s.hasUnlockSecret, false);
  assert.equal(s.unlockLatched, false);
  assert.equal(s.unlockError, null);
});

test("desktop onSystemStatus fires zero checkApplicationLock RPCs and clears latch from payload", async () => {
  const h = createSessionUnlockHarness();
  let recheckCalls = 0;
  h.api.checkApplicationLock = async () => {
    recheckCalls++;
    return { status: "already_unlocked" };
  };

  const s = h.session;
  s.application = false;
  s.unlockLatched = true;
  s.unlockError = "unlock.latched";

  // Initial unlocked connect poll on desktop clears latch directly without RPC.
  s.onSystemStatus(status({ locked: false, userLoggedIn: true }));
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(recheckCalls, 0);
  assert.equal(s.unlockLatched, false);
  assert.equal(s.unlockError, null);

  // Direct recheckApplicationLock() call on desktop is also a strict no-op.
  await s.recheckApplicationLock();
  assert.equal(recheckCalls, 0);
});

test("canvas blur ReleaseAll and session input helpers are suppressed while unlockBusy is active", async () => {
  const h = createSessionUnlockHarness();
  const s = h.session;
  const listeners = new Map<string, ((ev?: any) => void)[]>();
  const fakeScreen: any = {
    ownerDocument: null,
    addEventListener(type: string, fn: (ev?: any) => void) {
      const list = listeners.get(type) ?? [];
      list.push(fn);
      listeners.set(type, list);
    },
    removeEventListener() {},
    focus() {},
  };
  s.screen = fakeScreen;
  s.hoverFocusMain = false;
  s.view = { noteInputActivity() {} };
  s.command = (c: any) => {
    h.calls.push(`cmd:${c.cmd}`);
  };
  s.noteLocalPointerActivity = () => {};
  s.applyCursor = () => {};
  s.gamepadClaimed = false;
  s.hostStylus = false;
  s.swapCtrlCommandPref = false;
  s.invertScrollPref = false;
  s.mousePhoneShortcuts = false;
  s.popouts = new Map();

  const input = s.newInput(fakeScreen, () => ({ x: 0.5, y: 0.5, stream: 0 }));
  s.input = input;

  // While unlockBusy is true, neither canvas blur -> input.releaseAll() nor sendCombo/sendRawInput
  // may leak Command::Input frames that could release Shift or defocus macOS loginwindow mid-password!
  s.unlockBusy = true;
  for (const fn of listeners.get("blur") ?? []) fn({});
  s.sendCombo(["MetaLeft", "KeyA"]);
  s.sendRawInput([{ type: "key", code: "Enter", down: true }]);
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(
    h.calls.filter((c) => c === "cmd:input"),
    [],
  );

  // Once unlockBusy finishes, normal blur ReleaseAll resumes immediately.
  s.unlockBusy = false;
  for (const fn of listeners.get("blur") ?? []) fn({});
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(
    h.calls.filter((c) => c === "cmd:input"),
    ["cmd:input"],
  );
  input.dispose();
});
