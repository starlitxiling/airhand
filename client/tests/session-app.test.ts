import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import { ApplicationFit } from "../src/lib/fit.ts";
import {
  buildAppDisplayInfo,
  buildAppDisplayInfos,
  computeInitialAppLogicalSize,
  isStandaloneMacApp,
  isValidApplicationHello,
  resolveAdaptiveAppLogicalSize,
  resolveApplicationEvent,
  resolveApplicationHandoff,
  resolveRemoteAppLogicalSize,
  shouldRecheckApplicationLock,
} from "../src/lib/session-app.ts";
import { loadAppWindowArea, recordAppWindowSize } from "../src/lib/workspaces.ts";

test("isStandaloneMacApp and isValidApplicationHello enforce platform and 1..4 multi-stream bounds", () => {
  assert.equal(isStandaloneMacApp(true, "mac", "desktop"), true);
  assert.equal(isStandaloneMacApp(false, "mac", "desktop"), false);
  assert.equal(isStandaloneMacApp(true, "win", "desktop"), false);
  assert.equal(isStandaloneMacApp(true, "mac", "web"), false);

  assert.equal(
    isValidApplicationHello({ platform: "mac", displays: [], shown: [], maxStreams: 1 }),
    true,
  );
  assert.equal(
    isValidApplicationHello({ platform: "mac", displays: [], shown: [], maxStreams: 4 }),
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
    isValidApplicationHello({ platform: "mac", displays: [], shown: [], maxStreams: 0 }),
    false,
  );
  assert.equal(
    isValidApplicationHello({ platform: "mac", displays: [], shown: [], maxStreams: 5 }),
    false,
  );
});

test("buildAppDisplayInfo and buildAppDisplayInfos key display identity to window id with non-overlapping coords", () => {
  assert.deepEqual(buildAppDisplayInfo({ id: 99, title: "WeChat", width: 800, height: 600 }), {
    index: 0,
    name: "app:99",
    x: 0,
    y: 0,
    width: 800,
    height: 600,
    primary: true,
  });

  const multi = buildAppDisplayInfos([
    { id: 1, title: "微信", width: 900, height: 620 },
    { id: 2, title: "微信 — 预览", width: 620, height: 823 },
    { id: 3, title: "微信 — 设置", width: 560, height: 440 },
  ]);
  assert.equal(multi.length, 3);
  assert.deepEqual(
    multi.map((d) => ({ index: d.index, name: d.name, x: d.x, primary: d.primary })),
    [
      { index: 0, name: "app:1", x: 0, primary: true },
      { index: 1, name: "app:2", x: 932, primary: false },
      { index: 2, name: "app:3", x: 1584, primary: false },
    ],
  );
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
    windows: [win],
    appState: "inactive",
    replaceCanvas: true,
    firstSeq: 2,
    streamFirstSeqs: [2],
    replaceStreams: [true],
  });

  // Multi-window update: opening childA & childB replaces ONLY child streams [false, true, true]
  // while keeping root stream 0 untouched; closing childA shifts childB to stream 1 with first_seq=145
  // while STILL keeping root stream 0 untouched ([false, true])!
  const rootWin = { id: 7, title: "WeChat", width: 1800, height: 1240, scale_percent: 200, first_seq: 10 };
  const childA = { id: 8, title: "WeChat — 预览", width: 1240, height: 1646, scale_percent: 200, first_seq: 0 };
  const childB = { id: 9, title: "WeChat — 设置", width: 1120, height: 880, scale_percent: 200, first_seq: 0 };
  const openedChildren = resolveApplicationEvent(
    {
      appWindow: rootWin,
      appFirstSeq: 10,
      activeWindows: [rootWin],
      appFirstSeqs: [10],
      appState: "active",
      supportsDedicated: true,
      dedicated: false,
      unlockLatched: false,
      unlockBusy: false,
    },
    {
      type: "applications",
      state: "active",
      windows: [rootWin, childA, childB],
      firstSeq: 10,
      supportsDedicated: true,
    },
    ctx,
  );
  assert.equal(openedChildren.kind, "update");
  if (openedChildren.kind === "update") {
    assert.equal(openedChildren.replaceCanvas, false);
    assert.deepEqual(openedChildren.streamFirstSeqs, [10, 0, 0]);
    assert.deepEqual(openedChildren.replaceStreams, [false, true, true]);
  }

  const shiftedChildB = { ...childB, first_seq: 145 };
  const afterChildAClosed = resolveApplicationEvent(
    {
      appWindow: rootWin,
      appFirstSeq: 10,
      activeWindows: [rootWin, childA, childB],
      appFirstSeqs: [10, 0, 0],
      appState: "active",
      supportsDedicated: true,
      dedicated: false,
      unlockLatched: false,
      unlockBusy: false,
    },
    {
      type: "applications",
      state: "active",
      windows: [rootWin, shiftedChildB],
      firstSeq: 10,
      supportsDedicated: true,
    },
    ctx,
  );
  assert.equal(afterChildAClosed.kind, "update");
  if (afterChildAClosed.kind === "update") {
    assert.equal(afterChildAClosed.replaceCanvas, false, "root stream 0 must never reset when a child closes");
    assert.deepEqual(afterChildAClosed.streamFirstSeqs, [10, 145]);
    assert.deepEqual(afterChildAClosed.replaceStreams, [false, true]);
  }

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

test("resolveRemoteAppLogicalSize uses exact scale_percent and falls back safely for legacy hosts", () => {
  // 1x remote Mac window opened on any local display -> 900x620 pt (never halved to 450x310!)
  assert.deepEqual(
    resolveRemoteAppLogicalSize({ width: 900, height: 620, scale_percent: 100 }, "mac"),
    { width: 900, height: 620, scale: 1 },
  );
  // 2x Retina remote Mac window -> 1400x900 pt (never doubled to 2800x1800 on local 1x monitor!)
  assert.deepEqual(
    resolveRemoteAppLogicalSize({ width: 2800, height: 1800, scale_percent: 200 }, "mac"),
    { width: 1400, height: 900, scale: 2 },
  );
  // 150% HiDPI Windows window -> 1400x900 pt
  assert.deepEqual(
    resolveRemoteAppLogicalSize({ width: 2100, height: 1350, scale_percent: 150 }, "windows"),
    { width: 1400, height: 900, scale: 1.5 },
  );
  // Legacy <=0.5.20 host without scale_percent
  assert.deepEqual(resolveRemoteAppLogicalSize({ width: 1800, height: 1200 }, "mac"), {
    width: 900,
    height: 600,
    scale: 2,
  });
  assert.deepEqual(resolveRemoteAppLogicalSize({ width: 900, height: 620 }, "mac"), {
    width: 900,
    height: 620,
    scale: 1,
  });
  assert.deepEqual(resolveRemoteAppLogicalSize({ width: 2400, height: 1500 }, "windows"), {
    width: 1600,
    height: 1000,
    scale: 1.5,
  });
  assert.deepEqual(resolveRemoteAppLogicalSize({ width: 1280, height: 720 }, "windows"), {
    width: 1280,
    height: 720,
    scale: 1,
  });
});

test("computeInitialAppLogicalSize enforces 85% cap, 340x480 comfortable floor, and aspect-locked savedArea restore", () => {
  // Large 1600x1000 pt app on 1440x860 workArea caps inside 85% (1224x731) while keeping exact 1.6 aspect ratio
  const capped = computeInitialAppLogicalSize({
    remoteLogicalW: 1600,
    remoteLogicalH: 1000,
    workArea: { width: 1440, height: 860 },
  });
  assert.equal(capped.remembered, false);
  assert.ok(capped.width <= 1440 * 0.85 + 1e-6 && capped.height <= 860 * 0.85 + 1e-6);
  assert.ok(Math.abs(capped.width / capped.height - 1.6) < 1e-6);

  // Tiny 240x320 QR dialog boosts proportionally to 360x480 pt
  const qr = computeInitialAppLogicalSize({
    remoteLogicalW: 240,
    remoteLogicalH: 320,
    workArea: { width: 1440, height: 860 },
  });
  assert.ok(Math.abs(qr.width - 360) < 1e-6 && Math.abs(qr.height - 480) < 1e-6);

  // Ultra-wide (10:1) boosted by floor never exceeds 85% workArea
  const wide = computeInitialAppLogicalSize({
    remoteLogicalW: 1600,
    remoteLogicalH: 160,
    workArea: { width: 1440, height: 860 },
  });
  assert.ok(wide.width <= 1440 * 0.85 + 1e-6 && wide.height <= 860 * 0.85 + 1e-6);
  assert.ok(Math.abs(wide.width / wide.height - 10) < 1e-6);

  // Saved user area restores exact preferred area at the current remote aspect ratio (up to 92% workArea)
  const savedArea = 1200 * 800; // 960,000 pt^2
  const restored = computeInitialAppLogicalSize({
    remoteLogicalW: 900,
    remoteLogicalH: 600, // ratio = 1.5
    savedArea,
    workArea: { width: 1600, height: 1000 },
  });
  assert.equal(restored.remembered, true);
  assert.ok(Math.abs(restored.width - 1200) < 1e-6);
  assert.ok(Math.abs(restored.height - 800) < 1e-6);

  // Compact 300x190 pt child dialog (`child: true`) opens at crisp 1:1 native 300x190 pt (NEVER upscaled to 537x340!)
  const childDialog = computeInitialAppLogicalSize({
    remoteLogicalW: 300,
    remoteLogicalH: 190,
    child: true,
    savedArea,
    workArea: { width: 1440, height: 860 },
  });
  assert.equal(childDialog.remembered, false);
  assert.equal(childDialog.width, 300);
  assert.equal(childDialog.height, 190);
});

test("resolveAdaptiveAppLogicalSize resists 720p stream downscale shrinkage and preserves manual user resize", () => {
  // 1800x1240 @200% (900x620 pt) streamed at downscaled even-rounded 720p (1046x720) must stay 900x620 pt!
  const wechat = { width: 1800, height: 1240, scale_percent: 200 };
  const downscaled = resolveAdaptiveAppLogicalSize({
    appWindow: wechat,
    hostPlatform: "mac",
    frameW: 1046,
    frameH: 720,
  });
  assert.deepEqual(downscaled, { width: 900, height: 620 });

  // 1x physical monitor (900x620 @100%) -> 2x AppDisplay mount (1800x1240 @200%) keeps exact 900x620 pt
  const beforeMount = resolveAdaptiveAppLogicalSize({
    appWindow: { width: 900, height: 620, scale_percent: 100 },
    hostPlatform: "mac",
    frameW: 900,
    frameH: 620,
  });
  assert.deepEqual(beforeMount, downscaled);

  // User manually resized WeChat to 1160x800 pt (area = 928,000):
  // opening a tall portrait viewer (1240x1646 px) adapts aspect while keeping preferredArea,
  // and closing back to chat restores exact 1160x800 pt!
  const preferredArea = 1160 * 800;
  const viewer = resolveAdaptiveAppLogicalSize({
    appWindow: wechat,
    hostPlatform: "mac",
    frameW: 1240,
    frameH: 1646,
    preferredArea,
  });
  assert.ok(viewer);
  assert.ok(Math.abs(viewer.width / viewer.height - 1240 / 1646) < 1e-6);
  assert.ok(Math.abs(viewer.width * viewer.height - preferredArea) < 1);

  const backToChat = resolveAdaptiveAppLogicalSize({
    appWindow: { width: 1800, height: 1241.3793, scale_percent: 200 },
    hostPlatform: "mac",
    frameW: 1044,
    frameH: 720,
    preferredArea,
  });
  assert.ok(backToChat);
  assert.ok(Math.abs(backToChat.width - 1160) < 0.5 && Math.abs(backToChat.height - 800) < 0.5);

  // Compact 300x190 pt child dialog (`child: true`) stays at crisp 1:1 300x190 pt during active stream frames!
  const compactChild = resolveAdaptiveAppLogicalSize({
    appWindow: { width: 600, height: 380, scale_percent: 200 },
    hostPlatform: "mac",
    frameW: 600,
    frameH: 380,
    child: true,
  });
  assert.deepEqual(compactChild, { width: 300, height: 190 });
});

test("Popout.open and fitApplication honor cross-DPI logical size, guard programmatic/fullscreen resizes, and persist user drags", async () => {
  const storage = new Map<string, string>();
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      removeItem: (k: string) => storage.delete(k),
      clear: () => storage.clear(),
    },
  });

  const popoutSrc = fs
    .readFileSync(new URL("../src/lib/popout.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(popoutSrc).replace(/\bexport\s+/g, "") + "\nglobalThis.Popout = Popout;";

  let now = 1000;
  let timerId = 1;
  const timers = new Map<number, { due: number; fn: () => void }>();
  const openedCalls: Array<{ target: string; label: string; features: string }> = [];
  const fitCalls: Array<{ label: string; w: number; h: number; userZoomed: boolean }> = [];
  let nativeFullscreen = false;
  let hostRect = { left: 0, top: 0, width: 900, height: 620 };
  let resizeObserverCb: (() => void) | null = null;

  class FakeResizeObserver {
    cb: () => void;
    constructor(cb: () => void) {
      this.cb = cb;
      resizeObserverCb = cb;
    }
    observe() {}
    disconnect() {}
  }

  function makeEl() {
    const classes = new Set<string>();
    return {
      className: "",
      tabIndex: 0,
      dataset: {} as Record<string, string>,
      style: {} as Record<string, string>,
      classList: {
        add: (...cs: string[]) => cs.forEach((c) => classes.add(c)),
        toggle: (c: string, on?: boolean) => {
          if (on ?? !classes.has(c)) classes.add(c);
          else classes.delete(c);
        },
        contains: (c: string) => classes.has(c),
        [Symbol.iterator]: () => classes.values(),
      },
      appendChild() {},
      append() {},
      addEventListener() {},
      focus() {},
      hasAttribute: (attr: string) => attr === "data-airhand-app-window",
      getBoundingClientRect: () => ({ ...hostRect }),
      querySelectorAll: () => [],
      contains: () => true,
    };
  }

  let currentLabel = "";
  const childDoc: any = {
    title: "",
    readyState: "complete",
    documentElement: (() => {
      const el = makeEl();
      el.classList.add("os-mac");
      return el;
    })(),
    head: makeEl(),
    body: makeEl(),
    activeElement: null,
    createElement: () => makeEl(),
    importNode: (n: unknown) => n,
    addEventListener() {},
  };
  const childWin: any = {
    closed: false,
    devicePixelRatio: 2,
    navigator: {},
    document: childDoc,
    get location() {
      return { pathname: "/app-window.html", search: `?${currentLabel}`, href: `tauri://localhost/app-window.html?${currentLabel}` };
    },
    ResizeObserver: FakeResizeObserver,
    matchMedia: () => ({ addEventListener() {} }),
    addEventListener() {},
    focus() {},
    close() {
      this.closed = true;
    },
  };

  const sandbox: Record<string, unknown> = {
    console,
    URL,
    AbortController,
    HTMLLinkElement: class {},
    performance: { now: () => now },
    setTimeout: (fn: () => void, ms = 0) => {
      const id = timerId++;
      timers.set(id, { due: now + ms, fn });
      return id;
    },
    clearTimeout: (id?: number) => {
      if (id !== undefined) timers.delete(id);
    },
    setInterval: () => 9999,
    clearInterval: () => {},
    screen: { availWidth: 1440, availHeight: 860 },
    document: {
      documentElement: (() => {
        const el = makeEl();
        el.classList.add("os-mac");
        return el;
      })(),
      head: { querySelectorAll: () => [] },
    },
    window: {
      devicePixelRatio: 2,
      outerWidth: 1280,
      outerHeight: 800,
      location: { href: "tauri://localhost/index.html" },
      addEventListener() {},
      open: (target: string, label: string, features: string) => {
        currentLabel = label;
        openedCalls.push({ target, label, features });
        return childWin;
      },
    },
    OS: "mac",
    ApplicationFit,
    computeInitialAppLogicalSize,
    isStandaloneMacApp,
    resolveAdaptiveAppLogicalSize,
    resolveRemoteAppLogicalSize,
    watchVisibility: () => () => {},
    loadAppWindowArea,
    recordAppWindowSize,
    api: {
      kind: "desktop",
      popouts: {
        fitApplication: async (label: string, w: number, h: number, userZoomed?: boolean) => {
          fitCalls.push({ label, w, h, userZoomed: Boolean(userZoomed) });
        },
        isFullscreen: async () => nativeFullscreen,
        setFullscreen: async () => {},
        close: async () => {},
        focus: async () => {},
      },
    },
  };
  vm.runInNewContext(js, sandbox);
  const PopoutClass = sandbox.Popout as any;

  const flushTimersUpTo = async (targetMs: number) => {
    now = targetMs;
    for (;;) {
      const ready = [...timers.entries()]
        .filter(([, t]) => t.due <= now)
        .sort((a, b) => a[1].due - b[1].due);
      if (!ready.length) break;
      for (const [id, item] of ready) {
        timers.delete(id);
        item.fn();
      }
      await Promise.resolve();
      await Promise.resolve();
    }
  };

  // 1. Cross-DPI open: 1x remote 900x620 window opened on local 2x Retina Mac must request 900x620 logical pt (not 450x310!)
  const p = PopoutClass.open("微信 — 工作群", {
    application: true,
    width: 900,
    height: 620,
    scalePercent: 100,
    hostPlatform: "mac",
    deviceCode: "123 456",
    appTitle: "微信 — 工作群",
  });
  assert.ok(p);
  assert.equal(openedCalls[0].features, "popup,width=900,height=620");
  assert.ok(openedCalls[0].label.startsWith("popout-app-"));
  assert.equal(openedCalls[0].label.startsWith("popout-app-saved-"), false);

  await flushTimersUpTo(1010);
  assert.equal(p.ready, true);

  // 2. Programmatic resize within 450ms guard after open is ignored (does NOT pollute localStorage).
  hostRect = { left: 0, top: 0, width: 920, height: 634 };
  resizeObserverCb?.();
  await flushTimersUpTo(1350);
  assert.equal(loadAppWindowArea("123456", "微信"), null);

  // 3. Downscaled 720p stream (1046x720) for the same 900x620 logical window triggers 0 fitApplication calls!
  await p.fitApplication(1046, 720, { id: 1, title: "微信 — 工作群", width: 1800, height: 1240, scale_percent: 200 }, "mac");
  assert.equal(fitCalls.length, 0);

  // 4. Native fullscreen resize is ignored and never saved as windowed preference.
  now = 2000;
  nativeFullscreen = true;
  hostRect = { left: 0, top: 0, width: 1440, height: 900 };
  resizeObserverCb?.();
  await flushTimersUpTo(2300);
  assert.equal(loadAppWindowArea("123456", "微信"), null);
  nativeFullscreen = false;

  // 5. Genuine user drag after guard window settles for 250ms -> persists area & sets userZoomed=true!
  now = 3000;
  hostRect = { left: 0, top: 0, width: 1160, height: 800 };
  resizeObserverCb?.();
  await flushTimersUpTo(3260);
  assert.equal(loadAppWindowArea("123456", "微信"), 928_000);

  // 6. Opening a tall portrait image viewer (1240x1646 px) adapts aspect while preserving preferredArea & userZoomed=true
  await p.fitApplication(1240, 1646, { id: 1, title: "微信 — 图片查看器", width: 1240, height: 1646, scale_percent: 200 }, "mac");
  assert.equal(fitCalls.length, 1);
  assert.equal(fitCalls[0].userZoomed, true);
  assert.ok(Math.abs(fitCalls[0].w * fitCalls[0].h - 928_000) < 2);
  p.close();

  // 7. Reopening another WeChat window restores remembered area using popout-app-saved-* prefix!
  const p2 = PopoutClass.open("微信 — 文件传输助手", {
    application: true,
    width: 960,
    height: 640, // ratio = 1.5
    scalePercent: 100,
    hostPlatform: "mac",
    deviceCode: "123456",
    appTitle: "微信 — 文件传输助手",
  });
  assert.ok(p2);
  assert.ok(openedCalls[1].label.startsWith("popout-app-saved-"));
  const expectedW = Math.round(Math.sqrt(928_000 * 1.5));
  const expectedH = Math.round(expectedW / 1.5);
  assert.equal(openedCalls[1].features, `popup,width=${expectedW},height=${expectedH}`);
  p2.close();

  // 8. Child app popout (`child: true`) uses `popout-app-child-*` label, ignores root savedArea
  //    (opens at child's own 620x823 logical size), and user resizing child NEVER overwrites root savedArea!
  childWin.closed = false;
  const pChild = PopoutClass.open("微信 — 预览", {
    application: true,
    child: true,
    width: 1240,
    height: 1646,
    scalePercent: 200,
    hostPlatform: "mac",
    deviceCode: "123456",
    appTitle: "微信 — 预览",
  });
  assert.ok(pChild);
  assert.equal(pChild.isChild, true);
  assert.ok(openedCalls[2].label.startsWith("popout-app-child-"));
  assert.equal(openedCalls[2].features, "popup,width=620,height=823");
  await flushTimersUpTo(3300);
  now = 4500;
  hostRect = { left: 0, top: 0, width: 700, height: 930 };
  resizeObserverCb?.();
  await flushTimersUpTo(4800);
  assert.equal(
    loadAppWindowArea("123456", "微信"),
    928_000,
    "resizing a child image viewer must never overwrite the main app's saved area",
  );
  pChild.close();

  // 9. Compact 300x190 pt child dialog (`600x380 @200%`, `child: true`) opens at exact `300x190` pt
  //    (never inflated to 537x340!) and triggers 0 upscaling fitApplication calls on 600x380 frames!
  childWin.closed = false;
  const fitCountBeforeCompact = fitCalls.length;
  const pCompactChild = PopoutClass.open("QQ — 提示", {
    application: true,
    child: true,
    width: 600,
    height: 380,
    scalePercent: 200,
    hostPlatform: "mac",
    deviceCode: "123456",
    appTitle: "QQ — 提示",
  });
  assert.ok(pCompactChild);
  assert.ok(openedCalls[3].label.startsWith("popout-app-child-"));
  assert.equal(openedCalls[3].features, "popup,width=300,height=190");
  await flushTimersUpTo(4820);
  await pCompactChild.fitApplication(
    600,
    380,
    { id: 3, title: "QQ — 提示", width: 600, height: 380, scale_percent: 200 },
    "mac",
  );
  assert.equal(fitCalls.length, fitCountBeforeCompact);
  pCompactChild.close();
});
