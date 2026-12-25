import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import vm from "node:vm";
import { bestCodec, CODEC_PRIORITY } from "../src/lib/codec.ts";
import * as devices from "../src/lib/devices.ts";
import { DEFAULT_PRESET, presetSettings } from "../src/lib/presets.ts";
import {
  bootstrapIpadMode,
  checkWebBuildUpdate,
  detectIpadRefreshHz,
  doesActiveVirtualDisplayMatchViewport,
  enterIpadMode,
  exitIpadMode,
  fetchIpadLaunch,
  getActiveIpadHost,
  getBootWebBuildId,
  getDetectedIpadRefreshHz,
  getIpadToken,
  IpadDisplaySizeSync,
  IpadMountGuard,
  IpadSessionExtendTracker,
  IpadVirtualDisplayAutoSelect,
  isIpadExtendableSession,
  isIpadMode,
  isIpadModeExited,
  isIpadWebClient,
  isWebBuildReloading,
  loadIpadHosts,
  reconcileIpadVirtualDisplayQuality,
  reconcileWebBuildId,
  removeIpadHost,
  resetDetectedIpadRefreshHzForTest,
  resolveImmersiveOnFullscreenChange,
  resolveIpadConnectQuality,
  resolveIpadQuality,
  resolveIpadVirtualDisplayHiDpi,
  setIpadToken,
  shouldShowIpadFullscreenPill,
  shouldShowRemoteFilesBar,
  shouldStartIpadVirtualDisplayMount,
  shouldSyncIpadDisplaySize,
  upsertIpadHost,
} from "../src/lib/ipad-launch.ts";

test("Windows mount retains a rotation across slow driver creation and topology settling", () => {
  const sync = new IpadDisplaySizeSync();
  const start = 3200;
  const landscape = { w: 1366, h: 1024 };
  const portrait = { w: 1024, h: 1366 };
  sync.beginSession("tablet", landscape);
  const until = sync.mountDeadline(start, "windows");
  assert.ok(until > start + 1500 + 2000 + 6000 + 5500);
  assert.ok(until <= start + 20000);
  assert.equal(sync.mountDeadline(start, "mac"), start + 7000);
  assert.deepEqual(sync.finishMount("tablet", landscape, portrait, "windows"), portrait);
  assert.equal(sync.finishMount("tablet", landscape, portrait, "windows"), null);
});

function mockBrowser(initialHash: string, hasIpadServerMeta = false, buildId?: string) {
  const storage = new Map<string, string>();
  const session = new Map<string, string>();
  let reloads = 0;
  const loc = {
    pathname: "/",
    search: "",
    hash: initialHash,
    href: `https://mac-wujie.local:18443/${initialHash}`,
    reload() {
      reloads += 1;
    },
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
  const ss = {
    getItem: (k: string) => session.get(k) ?? null,
    setItem: (k: string, v: string) => {
      session.set(k, v);
    },
    removeItem: (k: string) => {
      session.delete(k);
    },
  };
  const doc = {
    querySelector: (sel: string) => {
      if (hasIpadServerMeta && sel === 'meta[name="airhand-ipad-display"][content="1"]') {
        return { content: "1" };
      }
      if (buildId !== undefined && sel === 'meta[name="airhand-build-id"]') {
        return { content: buildId };
      }
      return null;
    },
  };
  Object.defineProperty(globalThis, "location", { value: loc, configurable: true });
  Object.defineProperty(globalThis, "history", { value: hist, configurable: true });
  Object.defineProperty(globalThis, "localStorage", { value: ls, configurable: true });
  Object.defineProperty(globalThis, "sessionStorage", { value: ss, configurable: true });
  Object.defineProperty(globalThis, "document", { value: doc, configurable: true });
  return { loc, storage, session, getReloads: () => reloads };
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

test("shouldStartIpadVirtualDisplayMount triggers when openSession returns in connecting state over fast LAN", () => {
  assert.equal(shouldStartIpadVirtualDisplayMount("connecting", true), true);
  assert.equal(shouldStartIpadVirtualDisplayMount("live", true), true);
  assert.equal(shouldStartIpadVirtualDisplayMount("reconnecting", true), true);
  assert.equal(shouldStartIpadVirtualDisplayMount("closed", true), false);
  assert.equal(shouldStartIpadVirtualDisplayMount("connecting", false), false);
  assert.equal(shouldStartIpadVirtualDisplayMount("live", false), false);
});

test("bootstrapIpadMode auto-enters on bare :18443/ served with iPad meta tag while respecting explicit exit (N3)", () => {
  // Bare HTTPS entry on embedded :18443 server (no #ipad=1 hash) auto-enters iPad mode.
  const { loc, storage } = mockBrowser("", true);
  storage.set("airhand.ipad.token", "abcdef0123456789abcdef0123456789");
  assert.equal(bootstrapIpadMode(), true);
  assert.equal(isIpadMode(), true);
  assert.equal(loc.hash, "#ipad=1&token=abcdef0123456789abcdef0123456789");
  assert.equal(isIpadModeExited(), false);

  // Explicit exit clears hash and keeps N3 exit latch even when iPad meta tag is still present.
  exitIpadMode();
  assert.equal(loc.hash, "");
  assert.equal(isIpadMode(), false);
  assert.equal(isIpadModeExited(), true);
  assert.equal(bootstrapIpadMode(), false);

  // Explicit QR/link navigation with #ipad=1 clears the exit latch and re-enters iPad mode.
  loc.hash = "#ipad=1";
  assert.equal(bootstrapIpadMode(), true);
  assert.equal(isIpadModeExited(), false);

  // Standard airhand-web (no iPad server meta tag and no #ipad=1) must NOT enter iPad mode.
  const web = mockBrowser("", false);
  assert.equal(bootstrapIpadMode(), false);
  assert.equal(isIpadMode(), false);
  // Direct fallback activation via enterIpadMode() writes #ipad=1&token=... and clears exit latch.
  web.storage.set("airhand.ipad.token", "11223344556677889900aabbccddeeff");
  exitIpadMode();
  assert.equal(isIpadModeExited(), true);
  enterIpadMode();
  assert.equal(isIpadModeExited(), false);
  assert.equal(isIpadMode(), true);
  assert.equal(web.loc.hash, "#ipad=1&token=11223344556677889900aabbccddeeff");
});

test("IpadMountGuard supersedes prior generation on WS reconnect even when sid=1 is reused", () => {
  const guard = new IpadMountGuard<{ id: string }>();
  const sess = { id: "s1" };

  // Initial mount on WS #1 (sid=1)
  const gen1 = guard.begin(sess, 1, false);
  assert.equal(gen1, 1);
  assert.equal(guard.isCurrent(sess, gen1!), true);

  // Non-forced duplicate trigger for the same in-flight sid=1 is deduplicated.
  assert.equal(guard.begin(sess, 1, false), null);

  // WS #1 drops and WS #2 reconnects within <80ms with a freshly reset controller sid=1:
  // onConnected passes force=true and MUST supersede gen1 with a fresh generation.
  const gen2 = guard.begin(sess, 1, true);
  assert.equal(gen2, 2);
  assert.equal(guard.isCurrent(sess, gen1!), false);
  assert.equal(guard.isCurrent(sess, gen2!), true);

  // Superseded gen1 exiting its finally block must NOT clobber gen2's activeSid.
  guard.finish(sess, gen1!);
  assert.equal(guard.begin(sess, 1, false), null);

  // Outer loop clearing activeSid when sess.sid becomes null unblocks non-forced retries too.
  guard.setSid(sess, gen2!, null);
  const gen3 = guard.begin(sess, 1, false);
  assert.equal(gen3, 3);
  assert.equal(guard.isCurrent(sess, gen2!), false);
  assert.equal(guard.isCurrent(sess, gen3!), true);

  // Explicit cancel invalidates gen3 and clears activeSid.
  guard.cancel(sess);
  assert.equal(guard.isCurrent(sess, gen3!), false);
  assert.equal(guard.begin(sess, 1, false), 5);
});

test("resolveIpadVirtualDisplayHiDpi ignores v0.5.0 off-state remembered profile and honors active host mode", () => {
  // Host v0.5.0 vd_init with state="off" and remembered non-zero width from a 1x client must NOT
  // downgrade a Retina iPad (dpr=2) on cold mount.
  assert.equal(
    resolveIpadVirtualDisplayHiDpi({ state: "off", width: 1920, hiDpi: false }, 2),
    true,
  );
  // Non-Retina client (dpr=1) on cold mount with remembered hiDpi=true still uses its own dpr.
  assert.equal(
    resolveIpadVirtualDisplayHiDpi({ state: "off", width: 1194, hiDpi: true }, 1),
    false,
  );
  // Once host reports Active (e.g. Windows forcing hiDpi=false), post-mount syncs inherit host hiDpi.
  assert.equal(
    resolveIpadVirtualDisplayHiDpi({ state: "active", width: 1194, hiDpi: false }, 2),
    false,
  );
  assert.equal(
    resolveIpadVirtualDisplayHiDpi({ state: "active", width: 1194, hiDpi: true }, 1),
    true,
  );
  assert.equal(resolveIpadVirtualDisplayHiDpi(null, 2), true);
  assert.equal(resolveIpadVirtualDisplayHiDpi(null, 1), false);
});

test("IpadDisplaySizeSync.finishMount keeps logical viewport on Windows DPI > 100% without double-configure", () => {
  const sync = new IpadDisplaySizeSync();
  // Windows 200% DPI: client requested logical 1194x834, host replied physical 2388x1668 (hiDpi: false).
  sync.beginSession("win-1", { w: 1194, h: 834 });
  assert.equal(
    sync.finishMount("win-1", { w: 2388, h: 1668, hiDpi: false }, { w: 1194, h: 834 }, "windows"),
    null,
  );
  assert.deepEqual(sync.getLastSent("win-1"), { w: 1194, h: 834 });
  // Even without hostPlatform, !hiDpi + reported > initial + 2 preserves logical initial.
  sync.beginSession("win-2", { w: 1194, h: 834 });
  assert.equal(
    sync.finishMount("win-2", { w: 1792, h: 1252, hiDpi: false }, { w: 1194, h: 834 }, null),
    null,
  );
  assert.deepEqual(sync.getLastSent("win-2"), { w: 1194, h: 834 });
  // If user actually entered Safari fullscreen during Windows cold mount (1194x712 -> 1194x834),
  // finishMount still flushes the real logical delta once!
  sync.beginSession("win-3", { w: 1194, h: 712 });
  sync.noteViewport("win-3", { w: 1194, h: 834 }, true);
  assert.deepEqual(
    sync.finishMount("win-3", { w: 2388, h: 1424, hiDpi: false }, { w: 1194, h: 834 }, "windows"),
    { w: 1194, h: 834 },
  );
  assert.deepEqual(sync.getLastSent("win-3"), { w: 1194, h: 834 });
});

test("doesActiveVirtualDisplayMatchViewport avoids Windows DPI reconfigure loop while catching rotation and fullscreen changes", () => {
  const win200 = { state: "active", width: 2388, height: 1668, hiDpi: false };
  const win150 = { state: "active", width: 1792, height: 1252, hiDpi: false };
  const winClampedPortrait = { state: "active", width: 1798, height: 2400, hiDpi: false };
  // Same logical viewport at 200%, 150%, or clamped portrait matches without redundant reconfigure.
  assert.equal(doesActiveVirtualDisplayMatchViewport(win200, { w: 1194, h: 834 }, "windows"), true);
  assert.equal(doesActiveVirtualDisplayMatchViewport(win150, { w: 1194, h: 834 }, "windows"), true);
  assert.equal(doesActiveVirtualDisplayMatchViewport(winClampedPortrait, { w: 1024, h: 1366 }, "windows"), true);
  // Cached logical lastSent also matches on Windows.
  assert.equal(
    doesActiveVirtualDisplayMatchViewport(win200, { w: 1194, h: 834 }, "windows", { w: 1194, h: 834 }),
    true,
  );
  // Safari fullscreen height change (1194x712 vs active 2388x1668) must NOT match -> reconfigures.
  assert.equal(doesActiveVirtualDisplayMatchViewport(win200, { w: 1194, h: 712 }, "windows"), false);
  // Rotation (834x1194 vs landscape active 2388x1668) must NOT match -> reconfigures.
  assert.equal(doesActiveVirtualDisplayMatchViewport(win200, { w: 834, h: 1194 }, "windows"), false);
  // macOS Retina reports logical size directly, so mismatched logical size reconfigures.
  const macVd = { state: "active", width: 1194, height: 712, hiDpi: true };
  assert.equal(doesActiveVirtualDisplayMatchViewport(macVd, { w: 1194, h: 834 }, "mac"), false);
  assert.equal(doesActiveVirtualDisplayMatchViewport(macVd, { w: 1194, h: 712 }, "mac"), true);
});

test("IpadVirtualDisplayAutoSelect re-selects recreated virtual display after rotation/fullscreen without fighting manual switches", () => {
  const tracker = new IpadVirtualDisplayAutoSelect<{ id: string }>();
  const sess = { id: "s1" };
  const vd1 = { state: "active", displayIndex: 1 };

  // 1. Initial Active arrives while still on Main [0] -> selects 1.
  assert.equal(tracker.observe(sess, true, vd1, (i) => i <= 1, 0, 0), 1);
  // 2. User manually switches to Main [0] while vd1 hasn't changed -> does NOT fight user.
  assert.equal(tracker.observe(sess, true, vd1, (i) => i <= 1, 0, 0), null);
  // 3. Rotation/fullscreen recreates MttVDD: new Active reply arrives BEFORE Displays includes index 1.
  const vd2 = { state: "active", displayIndex: 1 };
  assert.equal(tracker.observe(sess, true, vd2, (i) => i === 0, 0, 0), null);
  // 4. Displays arrives with index 1 while host snapped currentDisplay/shown[0] to 0 -> selects 1!
  assert.equal(tracker.observe(sess, true, vd2, (i) => i <= 1, 0, 0), 1);
  // 5. Already on 1 after recreate -> no duplicate select.
  const vd3 = { state: "active", displayIndex: 1 };
  assert.equal(tracker.observe(sess, true, vd3, (i) => i <= 1, 1, 1), null);
  // 6. Switching to Mirror mode (extendDisplay=false) cancels pending auto-select.
  const vd4 = { state: "active", displayIndex: 1 };
  assert.equal(tracker.observe(sess, true, vd4, (i) => i === 0, 0, 0), null);
  assert.equal(tracker.observe(sess, false, vd4, (i) => i <= 1, 0, 0), null);
});

test("openSession honors explicit opts.hostKey over stale null saved.hostKey for LAN Direct-First", async () => {
  const source = fs
    .readFileSync(new URL("../src/lib/actions.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/^export\s+\{[^}]+\}\s+from\s+"[^"]+";\r?\n/gm, "");
  const js =
    stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") +
    "\nglobalThis.openSession = openSession;";

  const created: any[] = [];
  const state: any = {
    view: "new",
    draft: { digits: [], mode: "desktop", busy: false, error: null },
    sessions: [],
    devices: [
      {
        code: "123456",
        alias: null,
        name: "WinHost",
        os: "Windows 11",
        resume: null,
        lastUsed: 1,
        quality: null,
        hostKey: null,
      },
    ],
    devicesSaved: true,
    immersive: false,
  };
  const store = {
    get: () => state,
    newTab: () => { state.draft = { digits: [], mode: "desktop", busy: false, error: null }; },
    closeDraft: () => { state.draft = null; },
    setView: (v: string) => { state.view = v; },
    patchDraft: (p: any) => Object.assign(state.draft, p),
    add: (s: any) => { state.sessions.push(s); state.draft = null; },
    setDevices: (d: any[]) => { state.devices = d; },
  };
  class FakeSession {
    id = `s${created.length + 1}`;
    code: string;
    settings: any;
    saved: any;
    pairing: any;
    application: boolean;
    hostKey: string | null;
    hostName: string;
    hostOs = "";
    resumeToken = null;
    mouseMode = "auto";
    sid: number | null = 1;
    state = "live";
    reconnected = 0;
    constructor(code: string, settings: any, saved: any, pairing: any, _kind: any, app: boolean) {
      this.code = code;
      this.settings = settings;
      this.saved = saved;
      this.pairing = pairing ?? null;
      this.application = app;
      this.hostKey = saved?.hostKey ?? null;
      this.hostName = saved?.name ?? "";
      created.push(this);
    }
    async open() {}
    dispose() {}
    reconnect() { this.reconnected++; }
    pairWith() {}
  }
  const sandbox: any = {
    console,
    Date,
    Promise,
    setTimeout,
    api: { kind: "desktop", saveDevices: async () => {}, frame: null },
    toProblem: (e: any) => e,
    checkWebBuildUpdate: async () => false,
    getDetectedIpadRefreshHz: async () => 60,
    isIpadMode: () => false,
    isIpadWebClient: () => false,
    resolveIpadConnectQuality,
    devices,
    OS: "mac",
    RemoteSession: FakeSession,
    emptyDraft: () => ({}),
    store,
  };
  vm.runInNewContext(js, sandbox);

  const freshKey = "ab".repeat(32);
  const q = { fps: 60, bitrateKbps: 12000, maxShort: 0, adaptive: true, codec: "h264" };
  await sandbox.openSession("123456", q, { hostKey: freshKey, pairing: null, name: "WinHost" });
  assert.equal(created.length, 1);
  assert.equal(created[0].hostKey, freshKey, "opts.hostKey must override stale null saved.hostKey");
  assert.equal(created[0].pairing, null);

  // Reopening a closed dup session also refreshes its hostKey from opts.hostKey before reconnect.
  created[0].state = "closed";
  created[0].hostKey = null;
  const rotatedKey = "cd".repeat(32);
  await sandbox.openSession("123456", q, { hostKey: rotatedKey, pairing: null });
  assert.equal(created[0].hostKey, rotatedKey);
  assert.equal(created[0].reconnected, 1);
});

test("openSession upgrades unpinned legacy h264 to h265 when decoder supports it, while respecting codecPinned", async () => {
  const source = fs
    .readFileSync(new URL("../src/lib/actions.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/^export\s+\{[^}]+\}\s+from\s+"[^"]+";\r?\n/gm, "");
  const js =
    stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") +
    "\nglobalThis.openSession = openSession;";

  const created: any[] = [];
  const state: any = {
    view: "new",
    draft: { digits: [], mode: "desktop", busy: false, error: null },
    sessions: [],
    devices: [],
    devicesSaved: true,
    immersive: false,
    decoders: ["h264", "h265"],
  };
  const store = {
    get: () => state,
    newTab: () => { state.draft = { digits: [], mode: "desktop", busy: false, error: null }; },
    closeDraft: () => { state.draft = null; },
    setView: (v: string) => { state.view = v; },
    patchDraft: (p: any) => Object.assign(state.draft, p),
    add: (s: any) => { state.sessions.push(s); state.draft = null; },
    setDevices: (d: any[]) => { state.devices = d; },
  };
  class FakeSession {
    id = `s${created.length + 1}`;
    code: string;
    settings: any;
    application = false;
    hostKey = null;
    hostName = "Mac";
    hostOs = "macOS";
    resumeToken = null;
    mouseMode = "auto";
    sid: number | null = 1;
    state = "live";
    constructor(code: string, settings: any) {
      this.code = code;
      this.settings = settings;
      created.push(this);
    }
    async open() {}
    dispose() {}
  }
  const savedSnapshots: any[] = [];
  const sandbox: any = {
    console,
    Date,
    Promise,
    setTimeout,
    api: { kind: "desktop", saveDevices: async (d: any) => { savedSnapshots.push(d); }, frame: null },
    toProblem: (e: any) => e,
    bestCodec,
    CODEC_PRIORITY,
    checkWebBuildUpdate: async () => false,
    getDetectedIpadRefreshHz: async () => 60,
    isIpadMode: () => false,
    isIpadWebClient: () => false,
    resolveIpadConnectQuality,
    devices,
    OS: "mac",
    RemoteSession: FakeSession,
    emptyDraft: () => ({}),
    store,
  };
  vm.runInNewContext(js, sandbox);

  // Unpinned legacy h264 from localStorage -> upgraded to h265 and persisted
  await sandbox.openSession("111111", { fps: 60, bitrateKbps: 25000, maxShort: 0, adaptive: true, codec: "h264" });
  assert.equal(created[0].settings.codec, "h265");
  assert.equal(state.devices.find((d: any) => d.code === "111111")?.quality?.codec, "h265");

  // Explicitly pinned h264 -> preserved as h264
  await sandbox.openSession("222222", {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h264",
    codecPinned: true,
  });
  assert.equal(created[1].settings.codec, "h264");
  assert.equal(created[1].settings.codecPinned, true);
});

test("detectIpadRefreshHz returns 60 for 16.67ms rAF and 120 for 8.33ms ProMotion rAF", async () => {
  const prevRaf = (globalThis as any).requestAnimationFrame;
  const prevCancelRaf = (globalThis as any).cancelAnimationFrame;
  const runWithDelta = async (deltaMs: number) => {
    let ts = 100;
    let id = 1;
    (globalThis as any).requestAnimationFrame = (cb: (t: number) => void) => {
      const cur = id++;
      setTimeout(() => {
        ts += deltaMs;
        cb(ts);
      }, 0);
      return cur;
    };
    (globalThis as any).cancelAnimationFrame = () => {};
    return detectIpadRefreshHz();
  };
  try {
    assert.equal(await runWithDelta(16.67), 60, "60Hz base iPad must detect 60 Hz");
    assert.equal(await runWithDelta(8.33), 120, "120Hz ProMotion iPad must detect 120 Hz");
    // Missing rAF safely returns 60 Hz
    (globalThis as any).requestAnimationFrame = undefined;
    assert.equal(await detectIpadRefreshHz(), 60);
  } finally {
    (globalThis as any).requestAnimationFrame = prevRaf;
    (globalThis as any).cancelAnimationFrame = prevCancelRaf;
  }
});

test("iPad multi-host registry migrates legacy token, upserts, caps at 8, switches, and forgets cleanly", () => {
  const { storage } = mockBrowser("#ipad=1&token=legacy-tok");
  storage.set("airhand.ipad.token", "legacy-tok");
  setIpadToken("legacy-tok");

  // Auto-migrates existing single airhand.ipad.token entry.
  const migrated = loadIpadHosts();
  assert.equal(migrated.length, 1);
  assert.equal(migrated[0].token, "legacy-tok");

  // Upserting with same token enriches code/name without duplicating.
  const enriched = upsertIpadHost({
    code: "123 456",
    name: "Studio Mac",
    hostKey: "hk-mac",
    token: "legacy-tok",
    lastUsed: 100,
  });
  assert.equal(enriched.length, 1);
  assert.equal(enriched[0].code, "123456");
  assert.equal(enriched[0].name, "Studio Mac");
  assert.equal(enriched[0].hostKey, "hk-mac");

  // Adding a second host keeps both sorted by lastUsed descending.
  const two = upsertIpadHost({
    code: "654321",
    name: "Work PC",
    hostKey: "hk-pc",
    token: "pc-tok",
    lastUsed: 200,
  });
  assert.equal(two.length, 2);
  assert.equal(two[0].code, "654321");
  assert.equal(two[1].code, "123456");

  // Active host follows airhand.ipad.token.
  assert.equal(getActiveIpadHost(two)?.token, "legacy-tok");
  setIpadToken("pc-tok");
  assert.equal(getActiveIpadHost(two)?.code, "654321");

  // Cap at 8 hosts.
  for (let i = 0; i < 10; i++) {
    upsertIpadHost({
      code: `${100000 + i}`,
      name: `Host ${i}`,
      token: `tok-${i}`,
      lastUsed: 300 + i,
    });
  }
  const capped = loadIpadHosts();
  assert.equal(capped.length, 8);
  assert.equal(capped[0].token, "tok-9");

  // Removing a non-existent host does not disturb active token.
  setIpadToken("tok-9");
  removeIpadHost("missing-token");
  assert.equal(getIpadToken(), "tok-9");

  // Removing the active host switches airhand.ipad.token to the next newest host.
  const afterRemove = removeIpadHost("tok-9");
  assert.equal(afterRemove.length, 7);
  assert.equal(getIpadToken(), "tok-8");
  assert.equal(storage.get("airhand.ipad.token"), "tok-8");
});

test("isIpadWebClient detects classic iPad and iPadOS desktop-class Safari while rejecting MacBook, iPhone, Windows touch, and Android", () => {
  // Classic iPad UA (mobile website mode / Chrome & Firefox on iPadOS)
  assert.equal(
    isIpadWebClient({
      userAgent:
        "Mozilla/5.0 (iPad; CPU OS 18_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.2 Mobile/15E148 Safari/604.1",
      platform: "iPad",
      maxTouchPoints: 5,
    }),
    true,
  );

  // Modern iPadOS 13-26 Safari default desktop-class UA + multi-touch
  assert.equal(
    isIpadWebClient({
      userAgent:
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
      platform: "MacIntel",
      maxTouchPoints: 5,
    }),
    true,
  );

  // Apple Silicon platform marker with multi-touch
  assert.equal(
    isIpadWebClient({
      userAgent: "Mozilla/5.0 (AppleWebKit/605.1.15)",
      platform: "MacARM",
      maxTouchPoints: 5,
    }),
    true,
  );

  // Real MacBook / Mac Studio (macOS Safari, Chrome, Tauri WKWebView): maxTouchPoints === 0, no coarse pointer, no document.ontouchend
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
        platform: "MacIntel",
        maxTouchPoints: 0,
      },
      { anyCoarsePointer: false, hasTouchEnd: false },
    ),
    false,
  );

  // iPadOS 17-26 Safari Private Browsing / Advanced Fingerprinting Protection:
  // spoofs Macintosh + MacIntel + maxTouchPoints === 0, while any-pointer: coarse and/or ontouchend remain true
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
        platform: "MacIntel",
        maxTouchPoints: 0,
      },
      { anyCoarsePointer: true, hasTouchEnd: false },
    ),
    true,
  );
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
        platform: "MacIntel",
        maxTouchPoints: 0,
      },
      { anyCoarsePointer: false, hasTouchEnd: true },
    ),
    true,
  );
  // iPadOS with Magic Keyboard attached (primary pointer fine, any-pointer: coarse true & ontouchend true)
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        platform: "MacIntel",
        maxTouchPoints: 0,
      },
      { anyCoarsePointer: true, hasTouchEnd: true },
    ),
    true,
  );

  // Node.js on macOS (maxTouchPoints undefined) or single-point emulated pointer without coarse/touchEnd
  assert.equal(
    isIpadWebClient(
      {
        userAgent: "Node.js/22",
        platform: "MacIntel",
      },
      { anyCoarsePointer: false, hasTouchEnd: false },
    ),
    false,
  );
  assert.equal(
    isIpadWebClient(
      {
        userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
        platform: "MacIntel",
        maxTouchPoints: 1,
      },
      { anyCoarsePointer: false, hasTouchEnd: false },
    ),
    false,
  );

  // iPhone (iOS Safari) — must remain false even though anyCoarsePointer & hasTouchEnd are true
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (iPhone; CPU iPhone OS 18_3 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Mobile/15E148 Safari/604.1",
        platform: "iPhone",
        maxTouchPoints: 5,
      },
      { anyCoarsePointer: true, hasTouchEnd: true },
    ),
    false,
  );

  // Windows touch laptop / Surface — must remain false even with 10 touch points & coarse pointer
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        platform: "Win32",
        maxTouchPoints: 10,
      },
      { anyCoarsePointer: true, hasTouchEnd: true },
    ),
    false,
  );

  // Android tablet — must remain false even with coarse pointer & touchEnd
  assert.equal(
    isIpadWebClient(
      {
        userAgent:
          "Mozilla/5.0 (Linux; Android 14; Pixel Tablet) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        platform: "Linux armv8l",
        maxTouchPoints: 5,
      },
      { anyCoarsePointer: true, hasTouchEnd: true },
    ),
    false,
  );

  // Default DOM/matchMedia fallback when `env` argument is omitted in browser globals
  const prevWin = (globalThis as any).window;
  const prevDoc = (globalThis as any).document;
  try {
    Object.defineProperty(globalThis, "window", {
      value: {
        matchMedia: (q: string) => ({ matches: q === "(any-pointer: coarse)" }),
      },
      configurable: true,
    });
    Object.defineProperty(globalThis, "document", {
      value: { ontouchend: null },
      configurable: true,
    });
    assert.equal(
      isIpadWebClient({
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
        platform: "MacIntel",
        maxTouchPoints: 0,
      }),
      true,
    );
  } finally {
    Object.defineProperty(globalThis, "window", { value: prevWin, configurable: true });
    Object.defineProperty(globalThis, "document", { value: prevDoc, configurable: true });
  }

  assert.equal(isIpadWebClient(null), false);
});

test("normal iPad airhand-web reverse-connect separates :18443 PIN kiosk mode from session-level auto-extended display", () => {
  const { loc } = mockBrowser("", false);
  const ipadSafariNav = {
    userAgent:
      "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15",
    platform: "MacIntel",
    maxTouchPoints: 5,
  };

  // Standalone airhand-web MUST NOT enter :18443 kiosk mode (ipadActive stays false -> ConnectView shown, no /api/ipad-launch 404 or PIN overlay)
  const ipadActive = bootstrapIpadMode();
  const ipadWebClient = isIpadWebClient(ipadSafariNav);
  const ipadDisplayActive = ipadActive || ipadWebClient;
  assert.equal(ipadActive, false);
  assert.equal(isIpadMode(), false);
  assert.equal(loc.hash, "");
  assert.equal(ipadWebClient, true);
  assert.equal(ipadDisplayActive, true);

  // Eligibility: full desktop sessions auto-extend; single-app and terminal sessions do not
  assert.equal(isIpadExtendableSession({ kind: "desktop", application: false }), true);
  assert.equal(isIpadExtendableSession({ kind: "desktop", application: true }), false);
  assert.equal(isIpadExtendableSession({ kind: "terminal", application: false }), false);
  assert.equal(isIpadExtendableSession(null), false);
});

function createMockIpadSession(
  id: string,
  opts: {
    kind?: "desktop" | "terminal";
    application?: boolean;
    state?: "connecting" | "live" | "reconnecting" | "waiting" | "closed";
  } = {},
) {
  const calls: Array<{ type: string; args: unknown[] }> = [];
  const sess = {
    id,
    kind: opts.kind ?? ("desktop" as const),
    application: opts.application ?? false,
    state: opts.state ?? ("connecting" as const),
    currentDisplay: 0,
    shown: [0],
    allDisplays: false,
    viewOnly: false,
    virtualDisplay: null as {
      state: string;
      displayIndex: number | null;
      width?: number;
      height?: number;
      hiDpi?: boolean;
    } | null,
    onConnected: null as ((s: any) => void) | null,
    configureVirtualDisplay(
      enabled: boolean,
      width = 1920,
      height = 1080,
      hiDpi = true,
      refreshHz = 60,
    ) {
      calls.push({ type: "configureVirtualDisplay", args: [enabled, width, height, hiDpi, refreshHz] });
    },
    selectDisplay(index: number) {
      this.currentDisplay = index;
      this.shown = [index];
      this.allDisplays = false;
      calls.push({ type: "selectDisplay", args: [index] });
    },
    setAllDisplays(on: boolean) {
      this.allDisplays = on;
      calls.push({ type: "setAllDisplays", args: [on] });
    },
    reconnect() {
      this.state = "reconnecting";
      calls.push({ type: "reconnect", args: [] });
    },
  };
  return { sess, calls };
}

test("IpadSessionExtendTracker auto-mounts desktop sessions on connect & reconnect, skips app sessions, and preserves rememberSession onConnected", () => {
  const mounts: Array<{ id: string; force: boolean }> = [];
  let connectedCount = 0;
  const tracker = new IpadSessionExtendTracker({
    onSessionConnected: () => {
      connectedCount += 1;
    },
    onMountRequested: (sess, force) => {
      mounts.push({ id: sess.id, force });
    },
  });

  // Single-app session is skipped completely
  const { sess: appSess } = createMockIpadSession("app-1", { application: true });
  assert.equal(tracker.attach(appSess, true), false);
  assert.equal(mounts.length, 0);

  // Normal desktop session opened from ConnectView in "connecting" state immediately kicks off mount
  const { sess } = createMockIpadSession("desk-1", { state: "connecting" });
  let remembered = 0;
  sess.onConnected = () => {
    remembered += 1;
  };
  assert.equal(tracker.attach(sess, true), true);
  // Idempotent re-attach on subsequent React renders
  assert.equal(tracker.attach(sess, true), false);
  assert.deepEqual(mounts, [{ id: "desk-1", force: false }]);
  assert.equal(tracker.isExtendEnabled(sess), true);
  assert.equal(tracker.shouldSyncViewport(sess), true);

  // Assigning onConnected even after attach still composes cleanly without clobbering reconnect mount
  let postAssignedRemembered = 0;
  sess.onConnected = () => {
    postAssignedRemembered += 1;
  };
  sess.state = "live";
  sess.onConnected?.(sess);
  assert.equal(remembered, 0);
  assert.equal(postAssignedRemembered, 1);
  assert.equal(connectedCount, 1);
  assert.deepEqual(mounts, [
    { id: "desk-1", force: false },
    { id: "desk-1", force: true },
  ]);
});

test("IpadSessionExtendTracker respects manual virtual-display disable and manual physical display switch without fighting the user", () => {
  const mounts: Array<{ id: string; force: boolean }> = [];
  const sizeSync = new IpadDisplaySizeSync();
  const autoSelect = new IpadVirtualDisplayAutoSelect<object>();
  const guard = new IpadMountGuard<object>();
  let resumeSyncs = 0;

  const tracker = new IpadSessionExtendTracker({
    onMountRequested: (sess, force) => {
      mounts.push({ id: sess.id, force });
    },
    onUserDisabled: (sess) => {
      guard.cancel(sess);
      sizeSync.clear(sess.id);
      autoSelect.clear(sess);
    },
    onUserEnabled: (sess, w, h) => {
      guard.cancel(sess);
      sizeSync.recordConfigured(sess.id, { w, h });
    },
    onStopFollowing: (sess) => {
      autoSelect.clear(sess);
    },
    onResumeFollowing: () => {
      resumeSyncs += 1;
    },
  });

  const { sess, calls } = createMockIpadSession("desk-ipad", { state: "live" });
  assert.equal(tracker.attach(sess, true), true);
  assert.equal(mounts.length, 1);

  // Simulate programmatic cold mount completing at 1194x834 on virtual display index 1
  const gen = guard.begin(sess, 1, false);
  assert.equal(gen, 1);
  sizeSync.beginSession(sess.id, { w: 1194, h: 834 });
  tracker.runProgrammatic(sess, () => {
    sess.configureVirtualDisplay(true, 1194, 834, true, 120);
  });
  const vd1 = { state: "active", displayIndex: 1, width: 1194, height: 834, hiDpi: true };
  sess.virtualDisplay = vd1;
  assert.equal(
    autoSelect.observe(sess, tracker.shouldSyncViewport(sess), vd1, (i) => i <= 1, sess.currentDisplay, sess.shown[0]),
    1,
  );
  tracker.runProgrammatic(sess, () => {
    sess.selectDisplay(1);
  });
  sizeSync.finishMount(sess.id, { w: 1194, h: 834, hiDpi: true }, { w: 1194, h: 834 }, "mac");
  guard.finish(sess, gen!);
  assert.equal(tracker.isExtendEnabled(sess), true);
  assert.equal(tracker.shouldSyncViewport(sess), true);

  // 1. User manually clicks physical screen 1 (Display 0, 复制/主屏) in toolbar:
  sess.selectDisplay(0);
  assert.equal(sess.currentDisplay, 0);
  assert.equal(tracker.isExtendEnabled(sess), true, "virtual display remains mounted unless disabled");
  assert.equal(tracker.shouldFollow(sess), false, "must stop following virtual display");
  assert.equal(tracker.shouldSyncViewport(sess), false, "window resize must not reconfigure while on Display 0");

  // Subsequent VirtualDisplayReply or rotation while user is viewing Display 0 MUST NOT snap back to index 1
  const vd2 = { state: "active", displayIndex: 1, width: 1194, height: 834, hiDpi: true };
  sess.virtualDisplay = vd2;
  assert.equal(
    autoSelect.observe(sess, tracker.shouldSyncViewport(sess), vd2, (i) => i <= 1, sess.currentDisplay, sess.shown[0]),
    null,
  );

  // User manually switches back to virtual display 2 (index 1) -> resumes following & triggers viewport sync check
  sess.selectDisplay(1);
  assert.equal(tracker.shouldFollow(sess), true);
  assert.equal(tracker.shouldSyncViewport(sess), true);
  assert.equal(resumeSyncs, 1);

  // User turns on Show All Displays -> pauses single-display auto-follow until turned off
  sess.setAllDisplays(true);
  assert.equal(tracker.shouldSyncViewport(sess), false);
  sess.setAllDisplays(false);
  assert.equal(tracker.shouldSyncViewport(sess), true);

  // 2. User manually turns OFF virtual extended display in ScreenModeModal:
  const inFlightGen = guard.begin(sess, 1, false);
  assert.notEqual(inFlightGen, null);
  sess.configureVirtualDisplay(false);
  assert.equal(guard.isCurrent(sess, inFlightGen!), false, "in-flight mount must be cancelled");
  assert.equal(tracker.isExtendEnabled(sess), false);
  assert.equal(tracker.shouldSyncViewport(sess), false);
  assert.equal(sizeSync.getLastSent(sess.id), null);

  // Subsequent window resize, VirtualDisplayReply, or transient mid-session WS reconnect MUST NOT re-enable
  sizeSync.noteViewport(sess.id, { w: 834, h: 1194 }, true);
  assert.equal(sizeSync.takeDueSync(sess.id, true), null);
  const vdOff = { state: "off", displayIndex: null, width: 1194, height: 834, hiDpi: true };
  sess.virtualDisplay = vdOff;
  assert.equal(
    autoSelect.observe(sess, tracker.shouldSyncViewport(sess), vdOff, (i) => i === 0, 0, 0),
    null,
  );
  const mountsBeforeBlip = mounts.length;
  sess.state = "reconnecting";
  sess.state = "live";
  sess.onConnected?.(sess);
  assert.equal(mounts.length, mountsBeforeBlip, "mid-session transient reconnect must not force-reenable after user disabled");

  // Manual re-enable in ScreenModeModal restores auto-extend and records configured dimensions
  sess.configureVirtualDisplay(true, 1194, 834, true, 60);
  assert.equal(tracker.isExtendEnabled(sess), true);
  assert.equal(tracker.shouldSyncViewport(sess), true);
  assert.deepEqual(sizeSync.getLastSent(sess.id), { w: 1194, h: 834 });
  sizeSync.noteViewport(sess.id, { w: 834, h: 1194 }, false);
  assert.deepEqual(sizeSync.takeDueSync(sess.id, true), { w: 834, h: 1194 });

  // Disable again, then fully close session and either reconnect from closed or open a brand-new session:
  // both must re-enable auto-extend by default!
  sess.configureVirtualDisplay(false);
  assert.equal(tracker.isExtendEnabled(sess), false);
  sess.state = "closed";
  sess.reconnect();
  assert.equal(tracker.isExtendEnabled(sess), true, "explicit reconnect after session closed re-enables default extend");
  sess.state = "live";
  sess.onConnected?.(sess);
  assert.equal(mounts.length, mountsBeforeBlip + 1);

  const { sess: freshSess } = createMockIpadSession("desk-ipad-new", { state: "connecting" });
  assert.equal(tracker.attach(freshSess, true), true);
  assert.equal(tracker.isExtendEnabled(freshSess), true);
  assert.equal(mounts.at(-1)?.id, "desk-ipad-new");
  assert.ok(calls.length > 0);
});

test("IpadDisplaySizeSync isolates multiple concurrent airhand-web session tabs and cleans up closed tabs", () => {
  const sync = new IpadDisplaySizeSync();
  sync.beginSession("tab-1", { w: 1194, h: 834 });
  assert.equal(sync.finishMount("tab-1", { w: 1194, h: 834 }, { w: 1194, h: 834 }, "mac"), null);

  // Opening tab-2 must NOT clobber tab-1's tracked viewport
  sync.beginSession("tab-2", { w: 1194, h: 834 });
  assert.equal(sync.finishMount("tab-2", { w: 1194, h: 834 }, { w: 1194, h: 834 }, "mac"), null);

  sync.noteViewport("tab-1", { w: 834, h: 1194 }, false);
  assert.deepEqual(sync.takeDueSync("tab-1", true), { w: 834, h: 1194 });
  assert.deepEqual(sync.getLastSent("tab-2"), { w: 1194, h: 834 });

  // Closing tab-2 retains tab-1 cleanly
  sync.retainSessions(new Set(["tab-1"]));
  assert.equal(sync.getLastSent("tab-2"), null);
  assert.deepEqual(sync.getLastSent("tab-1"), { w: 834, h: 1194 });
});

test("reconcileWebBuildId, checkWebBuildUpdate, and fetchIpadLaunch reload stale SPA once per target buildId with anti-loop guard", async () => {
  const prevFetch = globalThis.fetch;
  try {
    // 1. No boot buildId meta tag (e.g. desktop dev) -> never reloads or fetches /api/web-build
    const noMeta = mockBrowser("", false);
    assert.equal(getBootWebBuildId(), null);
    assert.equal(reconcileWebBuildId("1111222233334444"), false);
    assert.equal(noMeta.getReloads(), 0);

    // 2. Same buildId -> no reload, clears any prior reload guard
    const same = mockBrowser("#ipad=1", true, "aaaa1111bbbb2222");
    same.session.set("airhand.web.reload_build_id", "aaaa1111bbbb2222");
    assert.equal(getBootWebBuildId(), "aaaa1111bbbb2222");
    assert.equal(reconcileWebBuildId("aaaa1111bbbb2222"), false);
    assert.equal(same.getReloads(), 0);
    assert.equal(same.session.get("airhand.web.reload_build_id"), undefined);

    // 3. Upgraded server buildId via /api/ipad-launch -> triggers location.reload() and sets isWebBuildReloading()
    const staleTab = mockBrowser("#ipad=1&token=abcd", true, "aaaa1111bbbb2222");
    globalThis.fetch = (async () =>
      ({
        ok: true,
        status: 200,
        json: async () => ({
          code: "654321",
          name: "mac-xiling",
          extendDisplay: true,
          buildId: "cccc3333dddd4444",
        }),
      }) as Response) as typeof fetch;
    const launchRes = await fetchIpadLaunch("abcd");
    assert.equal(launchRes.ok, true);
    if (launchRes.ok) {
      assert.equal(launchRes.launch.buildId, "cccc3333dddd4444");
    }
    assert.equal(staleTab.getReloads(), 1);
    assert.equal(isWebBuildReloading(), true);
    assert.equal(staleTab.session.get("airhand.web.reload_build_id"), "cccc3333dddd4444");

    // 4. Anti-loop guard: if a misconfigured proxy serves stale "aaaa1111bbbb2222" HTML again after reload,
    //    preserving sessionStorage prevents a second reload for the same "cccc3333dddd4444" buildId!
    const afterProxyStaleReload = mockBrowser("#ipad=1&token=abcd", true, "aaaa1111bbbb2222");
    afterProxyStaleReload.session.set("airhand.web.reload_build_id", "cccc3333dddd4444");
    assert.equal(isWebBuildReloading(), false);
    assert.equal(reconcileWebBuildId("cccc3333dddd4444"), false);
    assert.equal(afterProxyStaleReload.getReloads(), 0);
    // A newer third deployment ("eeee5555ffff6666") still gets one reload attempt
    assert.equal(reconcileWebBuildId("eeee5555ffff6666"), true);
    assert.equal(afterProxyStaleReload.getReloads(), 1);

    // 5. checkWebBuildUpdate queries GET /api/web-build with cache: "no-store" and reloads on mismatch
    const webTab = mockBrowser("", false, "1111222233334444");
    let fetchCalls = 0;
    let seenCache: RequestCache | undefined;
    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      fetchCalls += 1;
      seenCache = init?.cache;
      return {
        ok: true,
        status: 200,
        json: async () => ({ buildId: "9999888877776666" }),
      } as Response;
    }) as typeof fetch;
    const reloaded = await checkWebBuildUpdate({ force: true });
    assert.equal(reloaded, true);
    assert.equal(fetchCalls, 1);
    assert.equal(seenCache, "no-store");
    assert.equal(webTab.getReloads(), 1);
  } finally {
    globalThis.fetch = prevFetch;
  }
});

test("resolveIpadConnectQuality and openSession upgrade ConnectView default balanced preset to native Retina 60fps on iPad web", async () => {
  const decoders: Array<"h264" | "h265"> = ["h264", "h265"];
  const balancedDefault = presetSettings(DEFAULT_PRESET, "h265");
  assert.equal(balancedDefault.maxShort, 0);
  assert.equal(balancedDefault.fps, 60);

  // 1. Untouched ConnectView DEFAULT_PRESET ("balanced") with no saved quality -> Native Retina 60fps 25Mbps maxShort: 0
  assert.deepEqual(resolveIpadConnectQuality(balancedDefault, null, decoders, "h265"), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
  assert.deepEqual(resolveIpadQuality(null, decoders, "h265"), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // 2. Stale pre-fix "balanced" saved in localStorage is also upgraded to Retina maxShort: 0
  assert.deepEqual(resolveIpadConnectQuality(balancedDefault, balancedDefault, decoders, "h265"), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // 3. Explicit user choice of non-default preset ("saver" 720p or "hd" 1440p) or codecPinned is respected
  const saver = presetSettings("saver", "h264");
  assert.deepEqual(resolveIpadConnectQuality(saver, null, decoders, "h265"), {
    fps: 24,
    bitrateKbps: 1200,
    maxShort: 720,
    adaptive: true,
    codec: "h265",
  });
  const pinnedBalanced = { ...balancedDefault, codec: "h264" as const, codecPinned: true };
  assert.deepEqual(resolveIpadConnectQuality(pinnedBalanced, null, decoders, "h265"), pinnedBalanced);

  // 4. End-to-end openSession integration on iPad web vs desktop browser vs single-app mode
  const source = fs
    .readFileSync(new URL("../src/lib/actions.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/^export\s+\{[^}]+\}\s+from\s+"[^"]+";\r?\n/gm, "");
  const js =
    stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") +
    "\nglobalThis.openSession = openSession;";

  const created: any[] = [];
  let buildChecks = 0;
  let simulateIpadWeb = true;
  const state: any = {
    view: "new",
    draft: { digits: [], mode: "desktop", preset: DEFAULT_PRESET, busy: false, error: null },
    sessions: [],
    devices: [],
    devicesSaved: true,
    immersive: false,
    decoders: ["h264", "h265"],
  };
  const store = {
    get: () => state,
    newTab: () => {
      state.draft = { digits: [], mode: "desktop", preset: DEFAULT_PRESET, busy: false, error: null };
    },
    closeDraft: () => {
      state.draft = null;
    },
    setView: (v: string) => {
      state.view = v;
    },
    patchDraft: (p: any) => Object.assign(state.draft, p),
    add: (s: any) => {
      state.sessions.push(s);
      state.draft = null;
    },
    setDevices: (d: any[]) => {
      state.devices = d;
    },
  };
  class FakeSession {
    id = `s${created.length + 1}`;
    code: string;
    settings: any;
    application: boolean;
    hostKey = null;
    hostName = "mac-xiling";
    hostOs = "macOS";
    resumeToken = null;
    mouseMode = "auto";
    sid: number | null = 1;
    state = "live";
    constructor(code: string, settings: any, _saved: any, _pairing: any, _kind: any, app: boolean) {
      this.code = code;
      this.settings = settings;
      this.application = Boolean(app);
      created.push(this);
    }
    async open() {}
    dispose() {}
  }
  const sandbox: any = {
    console,
    Date,
    Promise,
    setTimeout,
    api: { kind: "web", saveDevices: async () => {}, frame: null },
    toProblem: (e: any) => e,
    bestCodec,
    CODEC_PRIORITY,
    checkWebBuildUpdate: async () => {
      buildChecks += 1;
      return false;
    },
    getDetectedIpadRefreshHz: async () => 60,
    isIpadMode: () => false,
    isIpadWebClient: () => simulateIpadWeb,
    resolveIpadConnectQuality,
    devices,
    OS: "mac",
    RemoteSession: FakeSession,
    emptyDraft: () => ({}),
    store,
  };
  vm.runInNewContext(js, sandbox);

  // iPad web desktop session from ConnectView -> upgraded from 1080p balanced to Retina maxShort: 0 @ 60fps
  await sandbox.openSession("333333", presetSettings(DEFAULT_PRESET, "h264"));
  assert.equal(buildChecks, 1);
  assert.deepEqual(created[0].settings, {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // iPad web single-application session -> keeps ConnectView's requested preset (not virtual display)
  await sandbox.openSession("333333", presetSettings(DEFAULT_PRESET, "h265"), { application: true });
  assert.equal(created[1].settings.maxShort, 0);
  assert.equal(created[1].settings.fps, 60);

  // Non-iPad desktop browser -> keeps ConnectView's crisp default HD preset
  simulateIpadWeb = false;
  await sandbox.openSession("444444", presetSettings(DEFAULT_PRESET, "h265"));
  assert.equal(created[2].settings.maxShort, 0);
  assert.equal(created[2].settings.fps, 60);
});

test("shouldShowRemoteFilesBar suppresses .files-bar on iPad extended display sessions while keeping standard sessions visible", () => {
  const remoteFiles = {
    clip: 1,
    items: [{ path: ["screenshot.png"], kind: "file" as const, size: 204800, mtime: null }],
  };

  // 1. :18443 iPad extended display mode (#ipad=1 or airhand-ipad-display meta) -> ipadSession = true -> suppressed
  mockBrowser("#ipad=1&token=0123456789abcdef0123456789abcdef");
  const ipadDedicatedSession = isIpadMode();
  assert.equal(ipadDedicatedSession, true);
  assert.equal(shouldShowRemoteFilesBar(ipadDedicatedSession, remoteFiles), false);

  // 2. iPad Safari / Home Screen Web App on standard airhand-web -> ipadSession = true -> suppressed
  mockBrowser("", false);
  const ipadSafariSession =
    isIpadMode() ||
    isIpadWebClient({
      userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Version/18.0 Safari/605.1.15",
      platform: "MacIntel",
      maxTouchPoints: 5,
    });
  assert.equal(ipadSafariSession, true);
  assert.equal(shouldShowRemoteFilesBar(ipadSafariSession, remoteFiles), false);

  // 3. Standard non-iPad desktop/web remote-control session -> ipadSession = false -> shown when remoteFiles exists
  const desktopWebSession =
    isIpadMode() ||
    isIpadWebClient(
      {
        userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36",
        platform: "MacIntel",
        maxTouchPoints: 0,
      },
      { anyCoarsePointer: false, hasTouchEnd: false },
    );
  assert.equal(desktopWebSession, false);
  assert.equal(shouldShowRemoteFilesBar(desktopWebSession, remoteFiles), true);
  assert.equal(shouldShowRemoteFilesBar(desktopWebSession, null), false);

  // 4. Verify SessionView.tsx gates .files-bar through shouldShowRemoteFilesBar(ipadSession, s.remoteFiles)
  const viewSrc = fs.readFileSync(new URL("../src/components/SessionView.tsx", import.meta.url), "utf8");
  assert.match(
    viewSrc,
    /shouldShowRemoteFilesBar\(ipadSession,\s*s\.remoteFiles\)\s*&&\s*\(\s*<div className="files-bar">/,
  );
});

test("resolveIpadConnectQuality and reconcileIpadVirtualDisplayQuality align ProMotion 120Hz and 60Hz fallback", () => {
  const decoders: Array<"h264" | "h265"> = ["h264", "h265"];
  const defaultHd = presetSettings(DEFAULT_PRESET, "h265");

  // 1. 120Hz ProMotion detection upgrades initial iPad quality to 120fps / 35Mbps
  assert.deepEqual(resolveIpadConnectQuality(defaultHd, null, decoders, "h265", 120), {
    fps: 120,
    bitrateKbps: 35000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // 2. Host virtual display activates at 120Hz while stream started at default 60fps -> auto-upgrades to 120fps / 35Mbps
  const base60 = resolveIpadConnectQuality(defaultHd, null, decoders, "h265", 60);
  assert.deepEqual(
    reconcileIpadVirtualDisplayQuality(base60, { state: "active", refreshHz: 120 }, false),
    {
      next: { ...base60, fps: 120, bitrateKbps: 35000 },
      autoUpgraded: true,
    },
  );

  // 3. Host virtual display falls back to 60Hz when 120fps was auto-upgraded -> caps back to 60fps / 25Mbps
  const auto120 = { ...base60, fps: 120, bitrateKbps: 35000 };
  assert.deepEqual(
    reconcileIpadVirtualDisplayQuality(auto120, { state: "active", refreshHz: 60 }, true),
    {
      next: { ...base60, fps: 60, bitrateKbps: 25000 },
      autoUpgraded: false,
    },
  );

  // 4. User manually chose lower FPS (saver 24fps or balanced 30fps) -> never forcibly upgraded to 120fps
  const saver = presetSettings("saver", "h265");
  assert.equal(
    reconcileIpadVirtualDisplayQuality(saver, { state: "active", refreshHz: 120 }, false),
    null,
  );

  // 5. Legacy host without refreshHz or non-active virtual display -> no-op
  assert.equal(reconcileIpadVirtualDisplayQuality(base60, { state: "active" }, false), null);
  assert.equal(reconcileIpadVirtualDisplayQuality(auto120, { state: "off", refreshHz: 60 }, true), null);
});

test("detectIpadRefreshHz buckets 120Hz (8.33ms), 90Hz (11.11ms), and 60Hz (16.67ms) accurately and getDetectedIpadRefreshHz caches once", async () => {
  const prevRaf = globalThis.requestAnimationFrame;
  const prevCancel = globalThis.cancelAnimationFrame;
  try {
    let rafCalls = 0;
    const installSyntheticRaf = (stepMs: number) => {
      let ts = 1000;
      let nextId = 1;
      globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
        rafCalls++;
        const id = nextId++;
        const cur = ts;
        ts += stepMs;
        queueMicrotask(() => cb(cur));
        return id;
      }) as typeof globalThis.requestAnimationFrame;
      globalThis.cancelAnimationFrame = () => {};
    };

    installSyntheticRaf(8.33);
    assert.equal(await detectIpadRefreshHz(), 120);

    installSyntheticRaf(11.11);
    assert.equal(await detectIpadRefreshHz(), 90);

    installSyntheticRaf(16.67);
    assert.equal(await detectIpadRefreshHz(), 60);

    // Cached wrapper runs detection once and reuses resolved value
    resetDetectedIpadRefreshHzForTest();
    rafCalls = 0;
    installSyntheticRaf(11.11);
    assert.equal(await getDetectedIpadRefreshHz(), 90);
    const callsAfterFirst = rafCalls;
    assert.ok(callsAfterFirst > 0);
    assert.equal(await getDetectedIpadRefreshHz(), 90);
    assert.equal(rafCalls, callsAfterFirst, "cached getDetectedIpadRefreshHz must not re-run rAF detection");
  } finally {
    resetDetectedIpadRefreshHzForTest();
    globalThis.requestAnimationFrame = prevRaf;
    globalThis.cancelAnimationFrame = prevCancel;
  }
});
