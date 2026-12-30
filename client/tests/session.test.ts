import assert from "node:assert/strict";
import { test } from "node:test";
import fs from "node:fs";
import vm from "node:vm";
import { stripTypeScriptTypes } from "node:module";
import { bestCodec, codecUsable } from "../src/lib/codec.ts";
import { ConnectionAttempt } from "../src/lib/connection-attempt.ts";
import { isUnicastMac, normalizeMac } from "../src/lib/devices.ts";
import { renderPlan } from "../src/lib/enhance.ts";
import { download as downloadFiles } from "../src/lib/files.ts";
import { fitSize, stricter, viewMaxShort } from "../src/lib/fit.ts";
import * as media from "../src/lib/media.ts";
import { applyMicCaptureCompleted } from "../src/lib/mic-logic.ts";
import {
  decideStreamCanvasReplacement,
  hitTest,
  layoutTiles,
  placeDisplays,
} from "../src/lib/screens.ts";
import { RemoteInput } from "../src/lib/input.ts";
import {
  buildAppDisplayInfo,
  isStandaloneMacApp,
  isValidApplicationHello,
  resolveApplicationEvent,
  resolveApplicationHandoff,
  resolvePreferredAppAction,
} from "../src/lib/session-app.ts";
import { recordQuickApp } from "../src/lib/workspaces.ts";
import {
  applyRecheckResult,
  applyUnlockResult,
  applyUnlockSecretCheck,
  canRunManualUnlock,
  classifyUnlockError,
  extractUnlockError,
  reconcileSystemStatus,
  supportsUnlockPlatform,
} from "../src/lib/session-unlock.ts";

/** 沙箱里建的对象原型不同，按 JSON 比较 */
const plain = (v: unknown) => JSON.parse(JSON.stringify(v));

/** 假的 canvas：记下样式，位置从样式里读（设备像素比例是 1） */
function fakeCanvas() {
  const style: any = {};
  const px = (v: string | undefined) => parseFloat(v ?? "0") || 0;
  return {
    style,
    removed: false,
    remove() { this.removed = true; },
    getBoundingClientRect: () => ({ left: px(style.left), top: px(style.top), width: px(style.width), height: px(style.height) }),
  };
}

/** 假的弹出窗口（见 popout.ts）：显示区域固定，关掉时和真的一样调用 onClosed */
function fakePopout(w: number, h: number) {
  let screenFocused = 0;
  const p: any = {
    root: { classList: { add() {} } },
    screen: { style: {}, addEventListener() {}, focus() { screenFocused++; }, getBoundingClientRect: () => ({ left: 0, top: 0 }) },
    doc: { hasFocus: () => true },
    ready: true,
    viewport: { w, h }, dpr: 1, closed: false, hidden: false, onClosed: null, onResize: null, onVisibilityChange: null, onChange: null,
    get screenFocused() { return screenFocused; },
    hide(hidden: boolean) { this.hidden = hidden; this.onVisibilityChange?.(); },
    focus() {},
    focusScreen() { screenFocused++; },
    close() {
      if (p.closed) return;
      p.closed = true;
      p.onClosed?.();
    },
  };
  return p;
}

// Load the actual session class with browser/backend dependencies replaced by
// small fakes. This tests delivery ordering without a WebView or network.
function sessionHarness(connect?: (code: string, resume: any, opts: any) => Promise<any>, localOs: "mac" | "win" | "linux" = "mac") {
  const source = fs.readFileSync(new URL("../src/lib/session.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nglobalThis.RemoteSession = RemoteSession;\nglobalThis.isCrossPlatformMac = isCrossPlatformMac;";
  let sink: any;
  let resolve: (value: any) => void = () => {};
  const calls: any[] = [];
  const timers: (() => void)[] = [];
  const timerDelays: number[] = [];
  const clearedTimers: any[] = [];
  const storeState: any = { enhance: "off", decoders: ["h264"], chroma444Decoder: false };
  const sandbox: any = { console, performance, clearTimeout: (id: any) => { if (id !== undefined) clearedTimers.push(id); clearTimeout(id); }, setTimeout, queueMicrotask, AbortController, ConnectionAttempt,
    isUnicastMac, normalizeMac,
    downloadFiles, fitSize, stricter, viewMaxShort, renderPlan, media, applyMicCaptureCompleted, decideStreamCanvasReplacement, hitTest, layoutTiles, placeDisplays, RemoteInput, OS: localOs, devicePixelRatio: 1,
    buildAppDisplayInfo, isStandaloneMacApp, isValidApplicationHello, resolveApplicationEvent, resolveApplicationHandoff, resolvePreferredAppAction, recordQuickApp,
    applyRecheckResult, applyUnlockResult, applyUnlockSecretCheck, canRunManualUnlock, classifyUnlockError, extractUnlockError, reconcileSystemStatus, supportsUnlockPlatform,
    t: (key: string) => key,
    codecUsable, bestCodec,
    store: {
      get: () => storeState,
      setDecoders: (d: any) => { storeState.decoders = d; },
      setChroma444Decoder: (ok: boolean) => { storeState.chroma444Decoder = ok; },
    },
    MAX_PADS: 4,
    gamepads: {
      claim: () => calls.push(["claim"]),
      release: () => calls.push(["release"]),
      resync: () => calls.push(["resync"]),
      rumble: (_s: any, pad: number, large: number, small: number) => calls.push(["rumble", pad, large, small]),
    },
    toProblem: (e: any) => e,
    api: {
      connect: (c: any, o: any, _view: any, onEvent: any) => {
        sink = onEvent;
        return connect ? connect(c, o.resume, o) : new Promise(res => { resolve = res; });
      },
      command: async (c: any) => {
        calls.push(
          c.cmd === "settings" ? [c.cmd, c.sid, c.settings]
          : c.cmd === "mic" || c.cmd === "privacy" || c.cmd === "lockOnDisconnect" || c.cmd === "hostMute" ? [c.cmd, c.sid, c.enabled]
          : c.cmd === "power" ? [c.cmd, c.sid, c.action]
          : c.cmd === "view" ? [c.cmd, c.sid, plain(c.streams)]
          : c.cmd === "virtualDisplay" ? [c.cmd, c.sid, c.enabled, c.width, c.height, c.hiDpi, c.placement ?? null, c.keepWarm ?? null]
          : c.cmd === "application" || c.cmd === "closeApplicationWindow" ? [c.cmd, c.sid, c.window]
          : [c.cmd, c.sid],
        );
      },
    },
    // 延时发送用的定时器：由测试手动触发
    window: { setTimeout: (fn: () => void, ms?: number) => { timers.push(fn); timerDelays.push(ms ?? 0); return timers.length; } },
  };
  vm.runInNewContext(js, sandbox);
  const session = Object.create(sandbox.RemoteSession.prototype);
  Object.assign(session, {
    attempt: new ConnectionAttempt(), disposed: false, sid: null, state: "connecting", kind: "desktop", settings: {},
    mainVideo: "active", videoMode: "active",
    videoReady: false, renegotiating: false, lastSentSettings: null,
    sentView: null, viewAt: -Infinity, viewport: null, displays: [], currentDisplay: 0,
    shown: [0], maxStreams: 1, allDisplays: false, wantName: null, sentLayouts: [],
    // 第 0 路的 canvas（构造函数里建的）；之后要的假的 canvas 由 newCanvas 建（记着它在哪个窗口里）
    canvases: [fakeCanvas()], canvasHome: [null], canvasDisplay: [], screen: { style: {}, getBoundingClientRect: () => ({ left: 0, top: 0 }) },
    newCanvas(home: any) { const c: any = fakeCanvas(); c.home = home; return c; },
    popouts: new Map(), opening: new Map(), cursorCss: new WeakMap(),
    view: { setSync() {}, setAudio() {}, setLayout() {}, dispose() {}, addCanvas() {}, removeCanvas(stream: number) { calls.push(["removeCanvas", stream]); }, requestKeyframe(stream?: number) { calls.push(stream === undefined ? ["keyframe"] : ["keyframe", stream]); } }, frames: [{ w: 16, h: 9 }],
    input: { reset() {} },
    cursorSlots: new Map(), resume: null, hostKey: null, safety: null, pairing: null,
    onlineAt: -1, attemptAt: 0, retries: 0,
    emit() {}, syncAudio() {}, syncMic() {}, applySyncState() {}, onConnected() { calls.push("connected"); },
  });
  return { session, api: sandbox.api, calls, timers, timerDelays, clearedTimers, store: storeState, isCrossPlatformMac: sandbox.isCrossPlatformMac, event: (ev: any) => sink(ev), resolve: () => resolve({ sid: 7, resume: [], hostName: "host", hostOs: "Android" }) };
}

test("文字分块保留 emoji 的代理对，每块都能独立编码成 UTF-8", () => {
  const { session } = sessionHarness();
  const pieces: string[] = [];
  session.input = { enqueue(events: any[]) { pieces.push(...events.map(e => e.text)); } };
  const text = "x".repeat(511) + "😀" + "𠮷".repeat(600) + "\r\n末尾";
  session.sendText(text);
  assert.equal(pieces.join(""), text.replace(/\r\n/g, "\r"));
  for (const piece of pieces) {
    assert.ok(Array.from(piece).length <= 512);
    assert.equal(Buffer.from(piece, "utf8").toString("utf8"), piece);
  }
});

test("Closed before connect reply cannot resurrect SID, erase reason or remember a device", async () => {
  const h = sessionHarness();
  const connecting = h.session.start();
  h.event({ type: "closed", reason: { kind: "codeChanged" }, retry: false });
  h.resolve();
  await connecting;
  assert.equal(h.session.state, "closed");
  assert.equal(h.session.sid, null);
  assert.equal(h.session.closedReason.kind, "codeChanged");
  assert.deepEqual(h.calls, [["disconnect", 7]]);
});

test("按显示区域请求分辨率：空闲时马上发，连续变化时停下来再发，原始大小时不限", () => {
  const h = sessionHarness();
  const s = h.session;
  Object.assign(s, {
    sid: 7, scaleMode: "fit", interactive: true,
    settings: { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true, codec: "h264" },
    displays: [{ index: 0, name: "A", width: 2880, height: 1800 }], viewport: { w: 1600, h: 1000 },
  });
  const views = () => h.calls.filter((c) => c[0] === "view").map((c) => c[2]);

  s.updateView();
  assert.deepEqual(views(), [[{ display: 0, maxShort: 1000 }]], "空闲时马上发");
  s.updateView();
  assert.equal(views().length, 1, "没变不重发");

  // 拖动窗口：连续变化只在停下来之后发最后一次
  s.viewport = { w: 1500, h: 900 };
  s.updateView();
  s.viewport = { w: 1400, h: 850 };
  s.updateView();
  assert.equal(views().length, 1);
  h.timers.at(-1)!();
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 850 }]);

  // 用户选的上限不和它混在一起：画质设置照原样发，被控端取较严的
  s.settings = { ...s.settings, maxShort: 720 };
  s.pushSettings();
  assert.equal(h.calls.filter((c) => c[0] === "settings").at(-1)[2].maxShort, 720);

  // 原始大小：不按窗口限制
  s.scaleMode = "native";
  s.viewAt = -Infinity;
  s.updateView();
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }]);
});

test("多屏：同时看所有显示器时每一路按它在拼好的画面里的大小要分辨率，选了的那个在第 0 路；切换马上发", () => {
  const h = sessionHarness();
  const s = h.session;
  // 左边 4K、右边 1080p，底边对齐；窗口 2880×1080
  const displays = [
    { index: 0, name: "A", x: 0, y: 0, width: 3840, height: 2160, primary: true },
    { index: 1, name: "B", x: 3840, y: 1080, width: 1920, height: 1080, primary: false },
  ];
  Object.assign(s, { sid: 7, scaleMode: "fit", interactive: true, viewport: { w: 2880, h: 1080 }, emit() {}, releaseAll() {} });
  s.onEvent({ type: "hello", hostname: "pc", os: "Windows", version: "1", displays, current: 1, shown: [1], maxStreams: 4,
    codecs: ["h264"], platform: "windows", touch: false, actions: [] });
  const views = () => h.calls.filter((c) => c[0] === "view").map((c) => c[2]);
  assert.equal(s.canShowAll, true);
  // 只看一个：对方开始时给的那个
  assert.deepEqual(views(), [[{ display: 1, maxShort: 0 }]]);
  s.setAllDisplays(true);
  // 拼起来 5760×2160，缩到 2880×1080（一半）：选了的 B 在第 0 路，短边各自减半（不低于 360）
  assert.deepEqual(views().at(-1), [{ display: 1, maxShort: 540 }, { display: 0, maxShort: 1080 }]);
  // 对方按这个开始发两路：画面按位置摆好，鼠标在哪一块上就是哪一路
  s.onEvent({ type: "displays", displays, current: 1, shown: [1, 0] });
  assert.equal(s.canvases.length, 2);
  s.hostEl = { getBoundingClientRect: () => ({ width: 2880, height: 1080 }) };
  s.frames = [{ w: 960, h: 540 }, { w: 1920, h: 1080 }];
  s.applyCursor = () => {};
  s.layout();
  assert.equal(s.screen.style.width, "2880px");
  const [b, a] = s.canvases.map((c: any) => c.getBoundingClientRect());
  assert.deepEqual(plain(a), { left: 0, top: 0, width: 1920, height: 1080 });
  assert.deepEqual(plain(b), { left: 1920, top: 540, width: 960, height: 540 });
  assert.deepEqual(plain(s.locate(2000, 600)), { x: 80 / 960, y: 60 / 540, stream: 0 });
  assert.deepEqual(plain(s.locate(100, 100)), { x: 100 / 1920, y: 100 / 1080, stream: 1 });
  // 落在 B 上面的空白里：最近的是 B 的上边
  assert.deepEqual(plain(s.locate(2400, 100)), { x: 0.5, y: 0, stream: 0 });
  // 只看 A：马上发，一路
  s.selectDisplay(0);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 1080 }]);
  assert.equal(s.allDisplays, false);
  // 对方换了显示器的顺序（插拔）：按名字还是看 A（它现在是第 1 个）
  s.onEvent({ type: "displays", displays: [displays[1], displays[0]], current: 1, shown: [1] });
  assert.deepEqual(views().at(-1), [{ display: 1, maxShort: 1080 }]);
  const sent = views().length;
  s.onEvent({ type: "displays", displays: [displays[1], displays[0]], current: 1, shown: [1] });
  assert.equal(views().length, sent, "没变不重发");
});

test("弹出窗口：一个显示器放到单独的窗口里，主窗口拼剩下的；每一路按各自的窗口要分辨率；关掉窗口就放回来", () => {
  const h = sessionHarness();
  const s = h.session;
  const displays = [
    { index: 0, name: "A", x: 0, y: 0, width: 3840, height: 2160, primary: true },
    { index: 1, name: "B", x: 3840, y: 1080, width: 1920, height: 1080, primary: false },
  ];
  const added: any[] = [];
  Object.assign(s, {
    sid: 7, scaleMode: "fit", interactive: true, viewport: { w: 2880, h: 1080 }, emit() {},
    hostEl: { getBoundingClientRect: () => ({ width: 2880, height: 1080 }) },
    input: { mode: "auto", releaseAll() {}, reset() {}, setRemoteCursorHidden() {} },
    applyCursor() {}, cursorVisible: true,
  });
  s.view = { ...s.view, addCanvas: (i: number, c: any) => added.push([i, c.home ?? null]) };
  s.onEvent({ type: "hello", hostname: "pc", os: "Windows", version: "1", displays, current: 0, shown: [0], maxStreams: 4,
    codecs: ["h264"], platform: "windows", touch: false, actions: [] });
  s.state = "live";
  const views = () => h.calls.filter((c) => c[0] === "view").map((c) => c[2]);

  // 只看 A 的时候：A 是主窗口里仅有的一个，不能弹出去；B 可以（多要一路）
  assert.equal(s.canPopOut(0), false);
  assert.equal(s.canPopOut(1), true);
  // 同时看两个：哪个都能弹出去，但主窗口里要留一个
  s.setAllDisplays(true);
  s.onEvent({ type: "displays", displays, current: 0, shown: [0, 1] });
  s.frames = [{ w: 1920, h: 1080 }, { w: 960, h: 540 }];
  assert.equal(s.canPopOut(0), true);
  assert.equal(s.canPopOut(1), true);

  const p = fakePopout(1920, 1080);
  s.attachPopout("B", p);
  assert.equal(s.isPopped(1), true);
  assert.equal(s.canPopOut(0), false, "主窗口里只剩 A 了");
  // B 的那一路换了一个在弹出窗口里的 canvas 交给 Worker
  assert.deepEqual(added.at(-1), [1, p]);
  assert.equal(s.canvases[1].home, p);
  // A 在主窗口里独占整个显示区域，B 按弹出窗口的大小（1:1，不限）
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 1080 }, { display: 1, maxShort: 0 }]);
  assert.equal(s.screen.style.width, "1920px");
  assert.equal(p.screen.style.width, "1920px", "画面还是旧的大小：小于窗口，等比放大到放得下");
  // 主窗口里的鼠标只会落在 A 上；弹出窗口里的是 B 那一路
  assert.deepEqual(plain(s.locate(1900, 1000)), { x: 1900 / 1920, y: 1000 / 1080, stream: 0 });
  assert.equal(s.locatePopout(p, 10, 10).stream, 1);

  // 用户关掉了弹出窗口：B 放回主窗口（又换一个 canvas），和之前一样拼在一起
  p.close();
  assert.equal(s.isPopped(1), false);
  assert.deepEqual(added.at(-1), [1, null]);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 1080 }, { display: 1, maxShort: 540 }]);
  assert.equal(s.screen.style.width, "2880px");

  // 只看 A 的时候弹出 B：多要一路给它，弹出窗口里的 canvas 在对方发之前就建好
  s.setAllDisplays(false);
  s.onEvent({ type: "displays", displays, current: 0, shown: [0] });
  const q = fakePopout(1280, 720);
  s.attachPopout("B", q);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 1080 }, { display: 1, maxShort: 720 }]);
  assert.equal(s.canvases[1].home, q);
  // 对方把 B 拔掉了：关掉它的窗口
  s.onEvent({ type: "displays", displays: [displays[0]], current: 0, shown: [0] });
  assert.equal(q.closed, true);
  assert.equal(s.popoutWindows.length, 0);
});

test("画面增强：只给正在操作的会话，关着时不发显示区域；增强时和 1:1 一样对齐到设备像素", () => {
  const h = sessionHarness();
  const s = h.session;
  const layouts: any[] = [];
  const style: any = {};
  const area = (width: number, height: number) => ({ getBoundingClientRect: () => ({ width, height }) });
  Object.assign(s, {
    view: { setLayout: (_stream: number, a: any, l: string) => layouts.push([a, l]) },
    hostEl: area(1920, 1080),
    screen: { style, getBoundingClientRect: () => ({ left: 10.3, top: 5.6 }) },
    frames: [{ w: 1280, h: 720 }], scaleMode: "fit", interactive: true,
    applyCursor() {}, updateView() {},
  });
  s.layout();
  assert.deepEqual(plain(layouts), [[null, "off"]]);
  assert.equal(style.width, "1920px");
  assert.equal(s.canvases[0].style.width, "1920px");
  assert.equal(style.left, "", "浏览器要放大，对齐也没用");
  // 关着时窗口变了不用告诉 Worker
  s.hostEl = area(1600, 900);
  s.layout();
  assert.equal(layouts.length, 1);

  h.store.enhance = "medium";
  s.refreshLayout();
  assert.deepEqual(plain(layouts.at(-1)), [{ w: 1600, h: 900 }, "medium"]);
  assert.equal(style.width, "1600px");
  assert.notEqual(style.left, "", "canvas 就是显示的大小：对齐到设备像素");
  s.layout();
  assert.equal(layouts.length, 2, "没变不重发");

  // 多屏总览的缩略图：不增强
  s.interactive = false;
  s.layout();
  assert.deepEqual(plain(layouts.at(-1)), [null, "off"]);
  // 原始大小（1:1）显示：没有显示区域
  Object.assign(s, { interactive: true, scaleMode: "native" });
  s.layout();
  assert.deepEqual(plain(layouts.at(-1)), [null, "medium"]);
});

const granted = { sid: 7, resume: [9], hostName: "host", hostOs: "Windows", hostKey: "ab".repeat(32), safety: "123-456" };

test("开始时的画质和要不要声音在连接选项里（对方在握手里就知道），连上之后不再另外发", async () => {
  let opts: any;
  const h = sessionHarness(async (_code, _resume, o) => {
    opts = o;
    return granted;
  });
  const s = h.session;
  let enabled = 0;
  const settings = { fps: 60, bitrateKbps: 8000, maxShort: 1080, adaptive: true, codec: "h265" };
  Object.assign(s, {
    settings, audioEnabled: true, foreground: true, audioOn: false,
    audio: { enable() { enabled++; }, disable() {} },
  });
  // 用真正的 syncAudio：连上之后声音已经开着，不用再发 audio 命令
  delete s.syncAudio;
  await s.start();
  // 沙箱里建的对象原型不同，按 JSON 比较
  assert.deepEqual(JSON.parse(JSON.stringify(opts.settings)), settings);
  assert.equal(opts.audio, true);
  assert.equal(s.audioOn, true);
  assert.equal(enabled, 1);
  assert.deepEqual(h.calls.filter((c) => Array.isArray(c) && (c[0] === "audio" || c[0] === "settings")), []);

  // 不在前台（例如切到了别的标签）：开始时不要声音
  let opts2: any;
  const h2 = sessionHarness(async (_code, _resume, o) => {
    opts2 = o;
    return granted;
  });
  Object.assign(h2.session, { settings, audioEnabled: true, foreground: false });
  await h2.session.start();
  assert.equal(opts2.audio, false);
});

test("游戏模式：连接选项里就让对方把光标画进画面；换了模式马上发新的画质；保存的画质里不带它", async () => {
  let opts: any;
  const h = sessionHarness(async (_code, _resume, o) => {
    opts = o;
    return granted;
  });
  const s = h.session;
  // 保存的画质里就算带着（之前存的、Rust 那边读回来的）也不算数：只看鼠标模式
  const settings = { fps: 60, bitrateKbps: 8000, maxShort: 1080, adaptive: true, codec: "h265", drawCursor: false };
  const input: any = { mode: "game", relative: true, reset() {} };
  Object.assign(s, { settings, input });
  await s.start();
  assert.equal(opts.settings.drawCursor, true);
  assert.equal(s.settings.drawCursor, false, "the saved quality isn't touched");
  assert.deepEqual(h.calls.filter((c) => Array.isArray(c) && c[0] === "settings"), []);

  // 换成自动模式：发不带 drawCursor 的画质
  input.mode = "auto";
  s.pushSettings();
  const sent = h.calls.filter((c) => Array.isArray(c) && c[0] === "settings");
  assert.equal(sent.length, 1);
  assert.equal("drawCursor" in sent[0][2], false);

  // 本机指针：游戏模式锁定着不显示，放开了（没锁定）显示普通的指针，好去点画面
  const style: any = {};
  Object.assign(s, { screen: { style } });
  input.mode = "game";
  s.refreshCursor();
  assert.equal(style.cursor, "none");
  input.relative = false;
  s.refreshCursor();
  assert.equal(style.cursor, "default");
});

test("对方是手机：没有鼠标模式，记着的游戏模式也改回自动（不让对方画光标）", () => {
  const h = sessionHarness();
  const s = h.session;
  const modes: any[] = [];
  const input: any = { mode: "game", reset() {}, setMode(m: string, notify: boolean) { modes.push([m, notify]); this.mode = m; } };
  Object.assign(s, { sid: 7, settings: { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true, codec: "h264" }, input });
  h.session.onEvent({
    type: "hello", hostname: "phone", os: "Android 15", platform: "android", actions: [], version: "0.3.0",
    displays: [], current: 0, shown: [], codecs: ["h264"],
  });
  assert.deepEqual(modes, [["auto", false]]);
  const sent = h.calls.filter((c) => Array.isArray(c) && c[0] === "settings");
  assert.equal(sent.length, 1);
  assert.equal("drawCursor" in sent[0][2], false);
});

test("端到端：记下对方的公钥、之后只认它；要配对码时不自动重连，输入之后带着它连一次", async () => {
  const tried: any[] = [];
  let answer: () => Promise<any> = async () => { throw { kind: "pairingRequired" }; };
  const h = sessionHarness(async (_code, _resume, opts) => {
    tried.push({ hostKey: opts.hostKey, pairing: opts.pairing });
    return answer();
  });
  await h.session.connect().catch((e: any) => h.session.scheduleRetry(e));
  assert.equal(h.session.state, "closed", "要用户输入配对码，不自动重连");
  assert.equal(h.timers.length, 0);

  answer = async () => granted;
  h.session.pairWith("482 913");
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(tried.at(-1), { hostKey: null, pairing: "482913" });
  assert.equal(h.session.hostKey, granted.hostKey);
  assert.equal(h.session.safety, "123-456");

  // 之后重连：带着记下的公钥，不再带配对码
  h.session.sid = null;
  await h.session.connect();
  assert.deepEqual(tried.at(-1), { hostKey: granted.hostKey, pairing: null });

  // 对方的身份变了：不自动重连，也不能不验证就换成新的；用户输入配对码重新配对，配对码认的是对方，记下新的
  answer = async () => { throw { kind: "hostKeyChanged" }; };
  h.session.sid = null;
  await h.session.connect().catch((e: any) => h.session.scheduleRetry(e));
  assert.equal(h.session.state, "closed");
  assert.equal("trustNewIdentity" in h.session, false);
  const changed = { ...granted, hostKey: "cd".repeat(32) };
  answer = async () => changed;
  h.session.pairWith("135 790");
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(tried.at(-1), { hostKey: granted.hostKey, pairing: "135790" });
  assert.equal(h.session.hostKey, changed.hostKey);
});

test("从我的设备打开不在线的设备：带着凭证等它上线，不再拿控制码试一次（那样会算一次猜错）", async () => {
  const tried: any[] = [];
  const h = sessionHarness(async (_code, resume) => {
    tried.push(resume);
    throw { kind: "hostOffline" };
  });
  h.session.resume = [1, 2, 3];
  await h.session.open();
  assert.deepEqual(tried, [[1, 2, 3]]);
  assert.equal(h.session.state, "waiting");
});

test("凭证作废了（kicked）：还没连上过就用控制码直接连，连上过就不再自动重连", async () => {
  const tried: any[] = [];
  const h = sessionHarness(async (_code, resume) => {
    tried.push(resume);
    if (resume !== null) throw { kind: "kicked" };
    return granted;
  });
  h.session.resume = [1];
  await h.session.open();
  assert.deepEqual(tried, [[1], null]);
  assert.equal(h.session.sid, 7);
  assert.deepEqual(h.session.resume, [9]);

  // 连上过之后断了，重连时凭证已经作废（断线期间对方断开了所有控制端）：不自动用控制码连回去
  tried.length = 0;
  h.session.sid = null;
  await h.session.connect().catch((e: any) => h.session.scheduleRetry(e));
  assert.deepEqual(tried, [[9]]);
  assert.equal(h.session.state, "closed");
  assert.equal(h.session.closedReason.kind, "kicked");
  assert.equal(h.session.resume, null, "之后手动重连是普通的连接请求");
});

test("光标形状按槽位缓存：只带槽位的包换成缓存里的形状，新的会话清空", () => {
  const h = sessionHarness();
  const s = h.session;
  Object.assign(s, { input: { reset() {}, setRemoteCursorHidden() {} }, applyCursor() {} });
  const header = (flags: number, slot: number, w = 0) => {
    const b = new Uint8Array(media.HEADER_LEN + w * w * 4);
    b[0] = media.CURSOR;
    b[1] = flags;
    b[2] = slot;
    b[3] = media.HEADER_LEN;
    const dv = new DataView(b.buffer);
    dv.setUint16(8, w, true);
    dv.setUint16(10, w, true);
    b.fill(slot, media.HEADER_LEN);
    return b;
  };
  const push = (b: Uint8Array) => s.onCursor(b);
  push(header(1 | 2, 3, 2));
  const three = s.cursorRaw;
  assert.equal(three.w, 2);
  push(header(1 | 2, 5, 1));
  assert.equal(s.cursorRaw.w, 1);
  push(header(1 | 4, 3));
  assert.equal(s.cursorRaw, three, "槽位 3 里的形状");
  assert.equal(three.rgba[0], 3);
  // 缓存里没有的槽位（不应该发生）：保持原样
  push(header(1 | 4, 9));
  assert.equal(s.cursorRaw, three);
  // 只改可见性
  push(header(0, 0));
  assert.equal(s.cursorRaw, three);
  assert.equal(s.cursorVisible, false);
  // 新的会话：槽位从头开始
  void s.start();
  assert.equal(s.cursorSlots.size, 0);
});

test("光标画在画面里（对方拖动、缩放窗口）：默认照样显示本地光标，设置里关了就不显示；鼠标照常用绝对坐标", () => {
  const h = sessionHarness();
  const s = h.session;
  h.store.localCursor = true;
  const style: any = {};
  const hidden: boolean[] = [];
  Object.assign(s, { screen: { style }, input: { relative: false, setRemoteCursorHidden(h: boolean) { hidden.push(h); } } });
  const push = (flags: number) => {
    const b = new Uint8Array(media.HEADER_LEN);
    b[0] = media.CURSOR;
    b[1] = flags;
    b[3] = media.HEADER_LEN;
    s.onCursor(b);
  };
  push(1);
  assert.equal(style.cursor, "default", "还没有形状：普通的指针");
  push(1 | 8);
  assert.equal(style.cursor, "default", "默认照样显示本机的光标");
  h.store.localCursor = false;
  s.refreshCursor();
  assert.equal(style.cursor, "none", "关掉之后马上不显示");
  push(1);
  assert.equal(style.cursor, "default", "画面里没有光标了：照常显示");
  push(1 | 8);
  assert.equal(style.cursor, "none");
  assert.deepEqual(hidden, [false, false, false, false], "一直没有改发相对移动");
});

test("手柄：对方说了能不能接、正在查看并可以操作时才交给这个会话；能接时发，接不了时按下按钮说一声为什么；震动交给手柄", () => {
  const h = sessionHarness();
  const s = h.session;
  const sent: any[] = [];
  Object.assign(s, {
    sid: 7, foreground: false, interactive: false, viewOnly: false, gamepadState: null, gamepadDetail: null, gamepadEnabled: true,
    gamepadClaimed: false, gamepadTold: false, notice: null, hostPlatform: "windows",
    input: { enqueue: (events: any[], urgent: boolean) => sent.push([plain(events), urgent]), releaseAll() {}, interactive: false },
    scroller: { sync() {} },
    layout() {},
  });
  const hub = () => h.calls.filter((c) => Array.isArray(c) && ["claim", "release", "resync"].includes(c[0])).map((c) => c[0]);
  const press = [{ type: "gamepad", pad: 0, buttons: 0x1000 }];

  // 对方还没说（手机、版本旧的不会说）：就算在前台也不要手柄
  s.setForeground(true);
  s.setInteractive(true);
  assert.deepEqual(hub(), []);
  // 对方缺驱动：交给这个会话（按下按钮时要说一声），但不发
  s.onEvent({ type: "gamepad", state: "noDriver", detail: null });
  assert.deepEqual(hub(), ["claim"]);
  s.gamepadInput([{ type: "gamepad", pad: 0, leftX: 900 }], false);
  assert.equal(s.notice, null, "只动了摇杆：不说");
  s.gamepadInput(press, true);
  assert.deepEqual(plain(s.notice), { kind: "gamepadUnavailable", state: "noDriver", platform: "windows", detail: null });
  s.notice = null;
  s.gamepadInput(press, true);
  assert.equal(s.notice, null, "一次连接只说一次");
  assert.deepEqual(sent, []);
  // 对方装好了驱动：重发手柄现在的样子，之后照常发（按钮马上发）
  s.onEvent({ type: "gamepad", state: "ready", detail: null });
  assert.deepEqual(hub(), ["claim", "resync"]);
  s.gamepadInput(press, true);
  assert.deepEqual(sent, [[press, true]]);
  // 插不上：照样发（对方在用到时重试）
  s.onEvent({ type: "gamepad", state: "failed", detail: "timeout" });
  s.gamepadInput(press, true);
  assert.equal(sent.length, 2);
  // 震动交给手柄
  s.onEvent({ type: "rumble", pad: 1, large: 200, small: 10 });
  assert.deepEqual(h.calls.at(-1), ["rumble", 1, 200, 10]);
  // 关掉开关：对方拔掉所有手柄，之后不发；打开时重发现在的样子
  s.setGamepadEnabled(false);
  assert.deepEqual(sent.at(-1), [[0, 1, 2, 3].map((pad) => ({ type: "gamepadRemoved", pad })), true]);
  s.gamepadInput(press, true);
  assert.equal(sent.length, 3);
  s.setGamepadEnabled(true);
  assert.deepEqual(hub(), ["claim", "resync", "resync"]);
  // 切走、断开：不再交给它
  s.setInteractive(false);
  assert.deepEqual(hub(), ["claim", "resync", "resync", "release"]);
  s.setInteractive(true);
  s.sid = null;
  s.syncGamepads();
  assert.deepEqual(hub(), ["claim", "resync", "resync", "release", "claim", "release"]);
});

test("麦克风：对方说了能接、开关打开、正在查看时才告诉对方打开；对方 ready 才采集；切走、断开、本机不允许时关掉", async () => {
  const h = sessionHarness();
  const s = h.session;
  const capture: string[] = [];
  let refuse: string | null = null;
  Object.assign(s, {
    sid: 7, foreground: true, micEnabled: false, micState: null, micDetail: null, micError: null,
    micDeviceId: "", micActiveDeviceId: null, micActiveLabel: null, micFallbackNotice: false,
    micOn: false, micCapturing: false, micCapturingReady: false, micStartGen: 0,
    micLevelListeners: new Set(),
    mic: {
      start: async () => {
        capture.push("start");
        if (refuse) throw refuse;
      },
      stop: () => capture.push("stop"),
    },
  });
  delete s.syncMic;
  const mics = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "mic").map((c) => c[2]);
  const settle = () => new Promise((r) => setTimeout(r, 0));

  // 对方还没说（版本旧的对方不会说）：开关打开也不发
  s.setMicEnabled(true);
  assert.deepEqual(mics(), []);
  // 对方最初没有 Steam，后来装上了：准备驱动期间不采集，也不重复发送打开请求
  s.onEvent({ type: "mic", state: "steamMissing", detail: null });
  s.onEvent({ type: "mic", state: "noDevice", detail: null });
  s.onEvent({ type: "mic", state: "preparing", detail: null });
  s.onEvent({ type: "mic", state: "setupFailed", detail: "restart required" });
  assert.equal(s.micDetail, "restart required");
  assert.deepEqual(mics(), [true]);
  assert.deepEqual(capture, []);
  // 设备有了：开始采集，不用再告诉对方
  s.onEvent({ type: "mic", state: "ready", detail: null });
  assert.deepEqual(capture, ["start"]);
  assert.equal(s.micCapturing, true);
  assert.deepEqual(mics(), [true]);
  // 对方打不开了：停止采集，对方还开着（它在重试）
  s.onEvent({ type: "mic", state: "failed", detail: "0x8889000A" });
  assert.deepEqual(capture, ["start", "stop"]);
  assert.equal(s.micDetail, "0x8889000A");
  s.onEvent({ type: "mic", state: "ready", detail: null });
  // 切到别的标签：对方放开设备，切回来再打开
  s.setForeground(false);
  assert.deepEqual(mics(), [true, false]);
  assert.deepEqual(capture, ["start", "stop", "start", "stop"]);
  s.setForeground(true);
  assert.deepEqual(mics(), [true, false, true]);
  // 本机不允许用麦克风：开关关掉、告诉对方，原因留着；再打开时清掉
  s.setMicEnabled(false);
  refuse = "denied";
  s.setMicEnabled(true);
  await settle();
  assert.equal(s.micError, "denied");
  assert.equal(s.micEnabled, false);
  assert.equal(s.micLive, false);
  assert.deepEqual(mics(), [true, false, true, false, true, false]);
  refuse = null;
  s.setMicEnabled(true);
  assert.equal(s.micError, null);
  assert.equal(s.micCapturing, true);
  // 会话断了：停止采集，不用告诉（对方已经不在了）；对方不支持时什么也不发
  const sent = mics().length;
  s.sid = null;
  s.syncMic();
  assert.equal(capture.at(-1), "stop");
  assert.equal(mics().length, sent);
  s.sid = 8;
  s.micState = "unsupported";
  s.syncMic();
  assert.equal(mics().length, sent);
});

test("stale completion cannot finish a newer attempt", () => {
  const attempt = new ConnectionAttempt();
  const old = attempt.begin();
  attempt.invalidate();
  const current = attempt.begin();
  attempt.finish(old);
  assert.equal(attempt.accepts(old), false);
  assert.equal(attempt.accepts(current), true);
  assert.equal(attempt.attempting, true);
  attempt.finish(current);
  assert.equal(attempt.attempting, false);
});

test("显示器唤醒后收到非空显示器列表时撤下 noDisplays 提示", () => {
  const h = sessionHarness();
  const s = h.session;
  s.onEvent({ type: "notice", notice: { kind: "noDisplays" } });
  assert.deepEqual(s.notice, { kind: "noDisplays" });
  s.onEvent({
    type: "displays",
    displays: [{ index: 0, name: "Main", x: 0, y: 0, width: 2560, height: 1664, primary: true }],
    current: 0,
    shown: [0],
  });
  assert.equal(s.notice, null);
});

test("跨平台（Mac ↔ Windows/Linux）双向支持 Ctrl/Command 互换：未保存偏好时默认开启，保留已保存偏好，同平台不生效", () => {
  // 1) macOS 控制端
  const macH = sessionHarness(undefined, "mac");
  assert.equal(macH.isCrossPlatformMac("windows", "mac"), true);
  assert.equal(macH.isCrossPlatformMac("linux", "mac"), true);
  assert.equal(macH.isCrossPlatformMac("mac", "mac"), false);
  assert.equal(macH.isCrossPlatformMac("android", "mac"), false);
  assert.equal(macH.isCrossPlatformMac(null, "mac"), false);

  const macS = macH.session;
  let savedChanges = 0;
  macS.onInputSettingsChange = () => { savedChanges++; };
  // 尚未收到 hello：不可互换，也不提前写入显式偏好
  assert.equal(macS.canSwapCtrlCommand, false);
  assert.equal(macS.swapCtrlCommand, false);
  assert.equal(macS.swapCtrlCommandPreference, undefined);

  // 连上 Windows：跨平台且无显式偏好 → 默认开启
  macS.hostPlatform = "windows";
  assert.equal(macS.canSwapCtrlCommand, true);
  assert.equal(macS.swapCtrlCommand, true);
  assert.equal(macS.swapCtrlCommandPreference, undefined);

  // 用户手动关闭：记录显式偏好 false 并通知持久化
  macS.setSwapCtrlCommand(false);
  assert.equal(macS.swapCtrlCommand, false);
  assert.equal(macS.swapCtrlCommandPreference, false);
  assert.equal(savedChanges, 1);

  // 同平台（macOS 控制 macOS）：不显示开关，修改被忽略
  macS.hostPlatform = "mac";
  macS.swapCtrlCommandPref = undefined;
  assert.equal(macS.canSwapCtrlCommand, false);
  assert.equal(macS.swapCtrlCommand, false);
  macS.setSwapCtrlCommand(true);
  assert.equal(macS.swapCtrlCommand, false);
  assert.equal(savedChanges, 1);

  // 2) Windows 控制端控制 macOS：同样默认开启，且保留显式 false 覆盖
  const winH = sessionHarness(undefined, "win");
  assert.equal(winH.isCrossPlatformMac("mac", "win"), true);
  assert.equal(winH.isCrossPlatformMac("mac", "linux"), true);
  assert.equal(winH.isCrossPlatformMac("windows", "win"), false);
  assert.equal(winH.isCrossPlatformMac("linux", "win"), false);

  const winS = winH.session;
  winS.hostPlatform = "mac";
  assert.equal(winS.canSwapCtrlCommand, true);
  assert.equal(winS.swapCtrlCommand, true);
  winS.swapCtrlCommandPref = false;
  assert.equal(winS.swapCtrlCommand, false);

  // 3) handleNativeKey 将 modifier（含 MetaLeft）透传给 input.injectNativeKey
  const injected: any[] = [];
  winS.state = "live";
  winS.interactive = true;
  winS.input = { injectNativeKey: (...args: any[]) => injected.push(args) };
  assert.equal(winS.handleNativeKey({ code: "KeyW", down: true, modifier: "MetaLeft" }), true);
  assert.equal(winS.handleNativeKey({ code: "KeyW", down: false, modifier: null }), true);
  assert.deepEqual(injected, [
    ["KeyW", true, "MetaLeft"],
    ["KeyW", false, null],
  ]);
});

test("防窥隐私屏：状态流转（off → on → 本机退出 → 重新开启清除提示）、不支持时忽略、断开后重置", () => {
  const h = sessionHarness();
  const s = h.session;
  s.sid = 7;
  s.privacyState = null;
  s.privacyDetail = null;
  const cmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "privacy").map((c) => c[2]);

  // 尚未收到对方隐私屏状态（旧版本）或对方不支持：调用忽略
  s.setPrivacyScreen(true);
  assert.deepEqual(cmds(), []);
  s.onEvent({ type: "privacy", state: "unsupported", detail: null });
  assert.equal(s.privacyState, "unsupported");
  s.setPrivacyScreen(true);
  assert.deepEqual(cmds(), []);

  // 对方支持且当前关闭 → 开启 → 收到 on → 关闭
  s.onEvent({ type: "privacy", state: "off", detail: null });
  s.setPrivacyScreen(true);
  assert.deepEqual(cmds(), [true]);
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.equal(s.privacyState, "on");
  s.setPrivacyScreen(false);
  assert.deepEqual(cmds(), [true, false]);

  // 对方本机通过逃生快捷键关闭：收到 privacyLocalExit 提示与 off 状态
  s.onEvent({ type: "notice", notice: { kind: "privacyLocalExit" } });
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(s.notice, { kind: "privacyLocalExit" });
  assert.equal(s.privacyState, "off");

  // 重新开启时自动撤下 privacyLocalExit 提示
  s.setPrivacyScreen(true);
  assert.equal(s.notice, null);
  assert.deepEqual(cmds(), [true, false, true]);

  // 即使由对端直接同步 state=on，也会撤下遗留的 privacyLocalExit 提示
  s.onEvent({ type: "notice", notice: { kind: "privacyLocalExit" } });
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.equal(s.notice, null);

  // 开启失败保留 detail，仍允许点击重试
  s.onEvent({ type: "privacy", state: "failed", detail: "WDA_EXCLUDEFROMCAPTURE failed" });
  assert.equal(s.privacyState, "failed");
  assert.equal(s.privacyDetail, "WDA_EXCLUDEFROMCAPTURE failed");
  s.setPrivacyScreen(true);
  assert.deepEqual(cmds(), [true, false, true, true]);

  // 会话断开后重置隐私屏状态与错误详情
  s.onEvent({ type: "closed", reason: { kind: "hostEnded" }, retry: false });
  assert.equal(s.privacyState, null);
  assert.equal(s.privacyDetail, null);
});

test("反转滚轮方向：全桌面端（含跨平台 Mac ↔ Windows/Linux）默认关闭，可按设备手动切换并持久化，Android 不生效", () => {
  // 1) Mac 控制端
  const macH = sessionHarness(undefined, "mac");
  const macS = macH.session;
  let savedChanges = 0;
  macS.onInputSettingsChange = () => { savedChanges++; };

  // Mac → Windows：浏览器 deltaY 已归一化为内容滚动方向，默认关闭，未显式修改前 preference 为 undefined
  macS.hostPlatform = "windows";
  assert.equal(macS.canInvertScroll, true);
  assert.equal(macS.invertScroll, false);
  assert.equal(macS.invertScrollPreference, undefined);

  // 手动开启再关闭：记录显式偏好并通知持久化
  macS.setInvertScroll(true);
  assert.equal(macS.invertScroll, true);
  assert.equal(macS.invertScrollPreference, true);
  assert.equal(savedChanges, 1);
  macS.setInvertScroll(false);
  assert.equal(macS.invertScroll, false);
  assert.equal(macS.invertScrollPreference, false);
  assert.equal(savedChanges, 2);

  // Mac → Mac：默认关闭，允许用户手动开启并保存
  macS.hostPlatform = "mac";
  macS.invertScrollPref = undefined;
  assert.equal(macS.canInvertScroll, true);
  assert.equal(macS.invertScroll, false);
  macS.setInvertScroll(true);
  assert.equal(macS.invertScroll, true);
  assert.equal(macS.invertScrollPreference, true);
  assert.equal(savedChanges, 3);

  // Android 端：不启用滚轮反转，切换被忽略
  macS.hostPlatform = "android";
  assert.equal(macS.canInvertScroll, false);
  assert.equal(macS.invertScroll, false);
  macS.setInvertScroll(true);
  assert.equal(macS.invertScroll, false);
  assert.equal(savedChanges, 3);

  // 2) Windows 控制端：控制 Mac 与控制 Windows 均默认关闭（与本机滚轮方向一致）
  const winH = sessionHarness(undefined, "win");
  const winS = winH.session;
  winS.hostPlatform = "mac";
  assert.equal(winS.invertScroll, false);
  assert.equal(winS.invertScrollPreference, undefined);
  winS.hostPlatform = "windows";
  assert.equal(winS.invertScroll, false);
  winS.setInvertScroll(true);
  assert.equal(winS.invertScroll, true);
  assert.equal(winS.invertScrollPreference, true);
});

test("连接时自动开启隐私屏：默认关闭；开启后首次收到 off 自动开启一次，本机退出不重复触发，重连后重置，支持早到事件", async () => {
  // 1) 默认关闭，手动切换偏好触发持久化且不会在已收到初始状态后误触发
  const h = sessionHarness(async () => granted);
  const s = h.session;
  let savedChanges = 0;
  s.onInputSettingsChange = () => { savedChanges++; };
  const cmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "privacy").map((c) => c[2]);

  assert.equal(s.autoPrivacy, false);
  assert.equal(s.autoPrivacyPreference, undefined);
  await s.start();
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), []);

  // 开启自动隐私屏偏好：记下显式 true，但本次已连接会话不再自动开启
  s.setAutoPrivacy(true);
  assert.equal(s.autoPrivacy, true);
  assert.equal(s.autoPrivacyPreference, true);
  assert.equal(savedChanges, 1);
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), []);

  // 2) 断开后重新连接：autoPrivacyApplied 重置，首次收到 off 自动开启一次
  s.onEvent({ type: "closed", reason: { kind: "hostEnded" }, retry: false });
  assert.equal(s.autoPrivacyApplied, false);
  await s.start();
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true]);

  // 对方本机通过逃生快捷键退出隐私屏：同一次会话内绝不再自动重新开启
  s.onEvent({ type: "privacy", state: "on", detail: null });
  s.onEvent({ type: "notice", notice: { kind: "privacyLocalExit" } });
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true]);

  // 3) scheduleRetry 也会重置 autoPrivacyApplied，重连后再次自动开启
  s.scheduleRetry({ kind: "hostUnresponsive" });
  assert.equal(s.autoPrivacyApplied, false);
  await s.start();
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, true]);

  // 4) 若首次收到的状态已经是 on，之后对方本机退出（off）也不再自动重新开启
  await s.start();
  s.onEvent({ type: "privacy", state: "on", detail: null });
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, true]);

  // 5) 边界时序：privacy(off) 在 connect() 返回（获得 sid）之前到达，连上拿到 sid 后立即自动开启一次
  const h2 = sessionHarness();
  const s2 = h2.session;
  s2.autoPrivacyPref = true;
  const cmds2 = () => h2.calls.filter((c) => Array.isArray(c) && c[0] === "privacy").map((c) => c[2]);
  const connecting = s2.start();
  h2.event({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds2(), [], "拿到 sid 之前不能发命令");
  h2.resolve();
  await connecting;
  assert.deepEqual(cmds2(), [true], "拿到 sid 后自动补发一次开启隐私屏");
  // 后续本机退出同样不再重开
  h2.event({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds2(), [true]);
});

test("远程电源操作与断开后自动锁屏：按桌面端发送、重连自动同步一次、Android 忽略、支持早到 hello", async () => {
  const h = sessionHarness(async () => granted);
  const s = h.session;
  let savedChanges = 0;
  s.onInputSettingsChange = () => { savedChanges++; };
  const powerCmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "power").map((c) => c[2]);
  const lockCmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "lockOnDisconnect").map((c) => c[2]);

  // 默认关闭；未连接时 sendPower 忽略
  assert.equal(s.lockOnDisconnect, false);
  assert.equal(s.lockOnDisconnectPreference, undefined);
  s.sendPower("lock");
  assert.deepEqual(powerCmds(), []);

  // 连上桌面端（Windows）后：未开启 lockOnDisconnect 不发送同步命令
  await s.start();
  s.onEvent({
    type: "hello", hostname: "pc", os: "Windows 11", version: "1",
    displays: [], current: 0, shown: [], maxStreams: 1, codecs: ["h264"],
    platform: "windows", touch: false, actions: [],
  });
  assert.deepEqual(lockCmds(), []);

  // 立即发送电源操作
  s.sendPower("lock");
  s.sendPower("sleep");
  s.sendPower("reboot");
  s.sendPower("shutdown");
  assert.deepEqual(powerCmds(), ["lock", "sleep", "reboot", "shutdown"]);

  // 会话中切换断开后自动锁屏：立即通知对端并触发持久化
  s.setLockOnDisconnect(true);
  assert.equal(s.lockOnDisconnect, true);
  assert.equal(s.lockOnDisconnectPreference, true);
  assert.equal(savedChanges, 1);
  assert.deepEqual(lockCmds(), [true]);

  s.setLockOnDisconnect(false);
  assert.equal(s.lockOnDisconnect, false);
  assert.equal(s.lockOnDisconnectPreference, false);
  assert.equal(savedChanges, 2);
  assert.deepEqual(lockCmds(), [true, false]);

  // 再开启后断开重连：重连进入 live 后自动补发一次 enabled=true
  s.setLockOnDisconnect(true);
  assert.deepEqual(lockCmds(), [true, false, true]);
  s.onEvent({ type: "closed", reason: { kind: "hostEnded" }, retry: false });
  await s.start();
  s.onEvent({
    type: "hello", hostname: "pc", os: "Windows 11", version: "1",
    displays: [], current: 0, shown: [], maxStreams: 1, codecs: ["h264"],
    platform: "windows", touch: false, actions: [],
  });
  assert.deepEqual(lockCmds(), [true, false, true, true]);

  // 早到 hello（在 connect 返回 sid 之前到达）：拿到 sid 后自动同步一次
  const h2 = sessionHarness();
  const s2 = h2.session;
  s2.lockOnDisconnectPref = true;
  const lockCmds2 = () => h2.calls.filter((c) => Array.isArray(c) && c[0] === "lockOnDisconnect").map((c) => c[2]);
  const connecting = s2.start();
  h2.event({
    type: "hello", hostname: "mac", os: "macOS 15", version: "1",
    displays: [], current: 0, shown: [], maxStreams: 1, codecs: ["h264"],
    platform: "mac", touch: false, actions: [],
  });
  assert.deepEqual(lockCmds2(), [], "拿到 sid 前不能发送");
  h2.resolve();
  await connecting;
  assert.deepEqual(lockCmds2(), [true], "拿到 sid 后自动同步一次");

  // Android 被控端：电源操作与断开自动锁屏全部忽略
  const h3 = sessionHarness(async () => granted);
  const s3 = h3.session;
  s3.input = { mode: "auto", reset() {}, setMode() {} };
  s3.lockOnDisconnectPref = true;
  await s3.start();
  s3.onEvent({
    type: "hello", hostname: "phone", os: "Android 15", version: "1",
    displays: [], current: 0, shown: [], maxStreams: 1, codecs: ["h264"],
    platform: "android", touch: true, actions: [],
  });
  s3.sendPower("lock");
  s3.setLockOnDisconnect(false);
  assert.deepEqual(h3.calls.filter((c) => Array.isArray(c) && (c[0] === "power" || c[0] === "lockOnDisconnect")), []);
});

test("文件传输进度与取消：downloadRemoteFiles 更新 fileTransfer，取消立即中止且不报错误提示，完成后清空", async () => {
  const h = sessionHarness();
  const s = h.session;
  s.sid = 9;
  s.notice = null;
  const closed: number[] = [];
  let readCount = 0;
  let releaseSecondChunk: ((b: Uint8Array) => void) | null = null;
  Object.assign(h.api, {
    async remoteList() { return []; },
    remoteRead(_sid: number, _clip: number, _file: number, _path: string[], _size: number, _mtime: number | null, offset: number) {
      readCount++;
      if (offset === 0) return Promise.resolve(new Uint8Array(1024));
      return new Promise<Uint8Array>((resolve) => { releaseSecondChunk = resolve; });
    },
    remoteClose(_sid: number, file: number) { closed.push(file); },
  });

  const snaps: any[] = [];
  s.emit = () => snaps.push(s.fileTransfer ? { ...s.fileTransfer } : null);
  s.remoteFiles = { clip: 5, items: [{ path: ["report.pdf"], kind: "file", size: 2048, mtime: null }] };

  // 1) 启动下载并在第二个 chunk 等待时取消
  const dl1 = s.downloadRemoteFiles();
  await new Promise((r) => setTimeout(r, 15));
  assert.ok(s.fileTransfer !== null, "下载中应有 fileTransfer 状态");
  assert.equal(s.fileTransfer.currentName, "report.pdf");
  s.cancelFileTransfer();
  assert.equal(s.fileTransfer, null, "取消后立即清空 fileTransfer");
  await dl1;
  assert.equal(s.notice, null, "主动取消不应弹出 fileError 提示");
  assert.ok(s.remoteFiles !== null, "取消后保留 remoteFiles 以便用户重试");
  assert.equal(closed.length, 1, "取消时关闭远端文件句柄");
  releaseSecondChunk?.(new Uint8Array(1024));
  await Promise.resolve();

  // 2) 重新下载并正常完成：fileTransfer 回到 null 且 remoteFiles 清除
  h.api.remoteRead = async () => new Uint8Array(2048);
  await s.downloadRemoteFiles();
  assert.equal(s.fileTransfer, null);
  assert.equal(s.remoteFiles, null);
  assert.equal(s.notice, null);
  assert.ok(snaps.some((p) => p && p.doneBytes === 2048 && p.doneFiles === 1 && p.totalFiles === 1));
  assert.ok(readCount >= 2);
});

test("Ctrl+方向键豁免仅在非 Mac 控制端连接 macOS 且开启 Ctrl/Command 互换时生效（含弹出窗口）", () => {
  const dummyScreen = { addEventListener() {}, focus() {}, getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }) };
  const locate = () => ({ x: 0, y: 0, stream: 0 });

  // 1) Windows 控制端
  const winH = sessionHarness(undefined, "win");
  const winS = winH.session;
  const winInput = winS.newInput(dummyScreen, locate);
  assert.equal(winInput.shouldExemptCtrlArrowSwap?.(), false, "hello 之前未识别为 macOS");

  winS.hostPlatform = "mac";
  assert.equal(winInput.shouldExemptCtrlArrowSwap?.(), true, "Windows 控制 macOS 且互换默认开启");

  winS.setSwapCtrlCommand(false);
  assert.equal(winInput.shouldExemptCtrlArrowSwap?.(), false, "手动关闭互换后不再豁免");

  winS.setSwapCtrlCommand(true);
  assert.equal(winInput.shouldExemptCtrlArrowSwap?.(), true, "重新开启互换后恢复豁免");

  for (const platform of ["windows", "linux", "android", null] as const) {
    winS.hostPlatform = platform;
    assert.equal(winInput.shouldExemptCtrlArrowSwap?.(), false, `被控端为 ${platform} 时不豁免`);
  }
  winInput.dispose();

  // 2) Linux 控制端连接 macOS：同样支持豁免
  const linuxH = sessionHarness(undefined, "linux");
  const linuxS = linuxH.session;
  const linuxInput = linuxS.newInput(dummyScreen, locate);
  linuxS.hostPlatform = "mac";
  assert.equal(linuxInput.shouldExemptCtrlArrowSwap?.(), true);
  linuxS.setSwapCtrlCommand(false);
  assert.equal(linuxInput.shouldExemptCtrlArrowSwap?.(), false);
  linuxInput.dispose();

  // 3) Mac 控制端：无论被控端是什么平台、互换是否开启，均不豁免
  const macH = sessionHarness(undefined, "mac");
  const macS = macH.session;
  const macInput = macS.newInput(dummyScreen, locate);
  for (const platform of ["windows", "linux", "mac", "android", null] as const) {
    macS.hostPlatform = platform;
    assert.equal(macInput.shouldExemptCtrlArrowSwap?.(), false, `Mac 控制 ${platform} 时不豁免`);
  }
  macInput.dispose();
});

test("多屏增强：allDisplaysFit 铺满高度布局与 tileRects、edgeSwitch 偏好持久化、快捷键切屏与一键弹出副屏", () => {
  const h = sessionHarness();
  const s = h.session;
  const displays = [
    { index: 0, name: "A", x: 0, y: 0, width: 1920, height: 1080, primary: true },
    { index: 1, name: "B", x: 1920, y: 0, width: 1920, height: 1080, primary: false },
  ];
  const views = () => h.calls.filter((c) => c[0] === "view").map((c) => c[2]);
  Object.assign(s, {
    sid: 7, scaleMode: "fit", interactive: true, viewport: { w: 1920, h: 1080 },
    hostEl: { getBoundingClientRect: () => ({ width: 1920, height: 1080 }) },
    applyCursor() {}, releaseAll() {},
  });
  s.onEvent({
    type: "hello", hostname: "mac", os: "macOS", version: "1", displays, current: 0, shown: [0], maxStreams: 4,
    codecs: ["h264"], platform: "mac", touch: false, actions: [],
  });

  // 默认偏好：allDisplaysFit = "fit"，edgeSwitch = true，单屏无 tileRects
  assert.equal(s.allDisplaysFit, "fit");
  assert.equal(s.edgeSwitch, true);
  assert.deepEqual(plain(s.tileRects), []);
  assert.equal(s.panHeightActive, false);

  s.setEdgeSwitch(false);
  assert.equal(s.edgeSwitch, false);
  s.setEdgeSwitch(true);
  assert.equal(s.edgeSwitch, true);

  // 开启全部显示器：fit 模式下两个 1080p 并排缩成 1920×540，tileRects 记录两块区域
  s.setAllDisplays(true);
  s.onEvent({ type: "displays", displays, current: 0, shown: [0, 1] });
  s.frames = [{ w: 1920, h: 1080 }, { w: 1920, h: 1080 }];
  s.layout();
  assert.equal(s.panHeightActive, false);
  assert.equal(s.screen.style.width, "1920px");
  assert.equal(s.screen.style.height, "540px");
  assert.deepEqual(plain(s.tileRects), [
    { index: 0, left: 0, top: 0, width: 960, height: 540 },
    { index: 1, left: 960, top: 0, width: 960, height: 540 },
  ]);

  // 切换为 panHeight：铺满 1080px 高度，总宽 3840px，panHeightActive=true，且向被控端请求 0（原分辨率）
  s.setAllDisplaysFit("panHeight");
  assert.equal(s.allDisplaysFit, "panHeight");
  assert.equal(s.panHeightActive, true);
  assert.equal(s.screen.style.width, "3840px");
  assert.equal(s.screen.style.height, "1080px");
  assert.deepEqual(plain(s.tileRects), [
    { index: 0, left: 0, top: 0, width: 1920, height: 1080 },
    { index: 1, left: 1920, top: 0, width: 1920, height: 1080 },
  ]);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }, { display: 1, maxShort: 0 }]);

  // 快捷键切屏（Ctrl+Alt+1 / 2 / 0 / `）与轻提示
  const toasts: any[] = [];
  s.onDisplayToast = (ev: any) => toasts.push(plain(ev));
  const dummyScreen = { addEventListener() {}, focus() {}, getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }) };
  const inp = s.newInput(dummyScreen, () => ({ x: 0, y: 0, stream: 0 }));

  assert.equal(inp.onDisplayShortcut?.("all"), true);
  assert.equal(s.allDisplays, false);
  assert.deepEqual(toasts.at(-1), { kind: "all", on: false });

  s.onEvent({ type: "displays", displays, current: 0, shown: [0] });
  assert.deepEqual(plain(s.tileRects), []);
  assert.equal(s.panHeightActive, false);

  assert.equal(inp.onDisplayShortcut?.(1), true);
  assert.equal(s.wantName, "B");
  assert.deepEqual(toasts.at(-1), { kind: "display", index: 1 });

  // 更新 currentDisplay=1 后按 cycle 轮切回显示器 0
  s.onEvent({ type: "displays", displays, current: 1, shown: [1] });
  assert.equal(inp.onDisplayShortcut?.("cycle"), true);
  assert.equal(s.wantName, "A");
  assert.deepEqual(toasts.at(-1), { kind: "display", index: 0 });

  // 越界数字键（如第 5 块屏）返回 false，不吞键
  assert.equal(inp.onDisplayShortcut?.(4), false);

  // 单屏主机：所有快捷键均返回 false
  s.onEvent({ type: "displays", displays: [displays[0]], current: 0, shown: [0] });
  assert.equal(inp.onDisplayShortcut?.(0), false);
  assert.equal(inp.onDisplayShortcut?.("all"), false);
  assert.equal(inp.onDisplayShortcut?.("cycle"), false);

  // popOutOthers：一键弹出非当前显示器并退出 allDisplays
  s.onEvent({ type: "displays", displays, current: 0, shown: [0] });
  s.allDisplays = true;
  const poppedCalls: number[] = [];
  s.popOut = (idx: number) => {
    poppedCalls.push(idx);
    return true;
  };
  assert.equal(s.popOutOthers(), 1);
  assert.deepEqual(poppedCalls, [1]);
  assert.equal(s.allDisplays, false);

  inp.dispose();
});

test("hello 携带合法单播 MAC 时写入 hostMac 并触发 onHostMac；非法/空/多播忽略", () => {
  const { session: s } = sessionHarness();
  s.hostMac = null;
  const saved: (string | null)[] = [];
  s.onHostMac = (sess: any) => saved.push(sess.hostMac);
  s.input = { mode: "auto", reset() {}, setMode() {} };
  s.fitCodec = () => {};
  s.layout = () => {};
  s.updateView = () => {};
  s.syncLockOnDisconnect = () => {};
  const baseHello = {
    type: "hello",
    hostname: "Workstation",
    os: "Windows 11",
    version: "0.3.1",
    displays: [],
    current: 0,
    shown: [0],
    maxStreams: 1,
    codecs: ["h264"],
    platform: "windows",
    touch: false,
    actions: [],
  };

  // 空/非法/广播/多播均忽略
  for (const mac of [undefined, "", "invalid", "00:00:00:00:00:00", "FF:FF:FF:FF:FF:FF", "01:00:5E:00:00:01"]) {
    s.onEvent({ ...baseHello, ...(mac !== undefined ? { mac } : {}) });
  }
  assert.equal(s.hostMac, null);
  assert.deepEqual(saved, []);

  // 合法单播 MAC 规范化并触发回调
  s.onEvent({ ...baseHello, mac: "ec-1a-c3-5f-cf-6c" });
  assert.equal(s.hostMac, "EC:1A:C3:5F:CF:6C");
  assert.deepEqual(saved, ["EC:1A:C3:5F:CF:6C"]);
});

test("被控端外放静音：独立开关按设备记住，开启隐私屏默认联动静音，手动关闭优先，关闭隐私屏仅还原联动静音", async () => {
  const h = sessionHarness(async () => granted);
  const s = h.session;
  let savedChanges = 0;
  s.onInputSettingsChange = () => { savedChanges++; };
  const cmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "hostMute").map((c) => c[2]);

  await s.start();
  s.onEvent({ type: "privacy", state: "off", detail: null });
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  assert.deepEqual(cmds(), []);

  // 1) 开启隐私屏 → 自动联动静音被控端外放
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.deepEqual(cmds(), [true]);
  s.onEvent({ type: "hostMute", state: "on", detail: null });

  // 2) 关闭隐私屏 → 因为静音仅由联动触发且设备偏好未开，自动还原外放
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false]);
  s.onEvent({ type: "hostMute", state: "off", detail: null });

  // 3) 再次开隐私屏联动静音后，用户手动关闭静音 → 持久化 false 且关闭隐私屏不再误发
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.deepEqual(cmds(), [true, false, true]);
  s.onEvent({ type: "hostMute", state: "on", detail: null });
  s.setHostMute(false);
  assert.equal(s.muteHostAudio, false);
  assert.equal(s.muteHostAudioPreference, false);
  assert.equal(savedChanges, 1);
  assert.deepEqual(cmds(), [true, false, true, false]);
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, false]);

  // 4) 用户主动开启设备静音偏好 → 开关隐私屏不会关掉用户显式开启的静音
  s.setHostMute(true);
  assert.equal(s.muteHostAudio, true);
  assert.equal(s.muteHostAudioPreference, true);
  assert.equal(savedChanges, 2);
  assert.deepEqual(cmds(), [true, false, true, false, true]);
  s.onEvent({ type: "hostMute", state: "on", detail: null });
  s.onEvent({ type: "privacy", state: "on", detail: null });
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, false, true]);

  // 5) 断线重连后设备偏好为 true → 收到 hostMute=off 自动开启一次
  s.onEvent({ type: "closed", reason: { kind: "hostEnded" }, retry: false });
  await s.start();
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, false, true, true]);
});

test("4K 原画与近似 1:1 全屏：禁止 3838×2158 非整数降采样，2.5K 屏幕仍按视口匹配保流畅", () => {
  const h = sessionHarness();
  const s = h.session;
  const views = () => h.calls.filter((c) => c[0] === "view").map((c) => c[2]);
  Object.assign(s, {
    sid: 9,
    scaleMode: "fit",
    interactive: true,
    settings: { fps: 60, bitrateKbps: 60000, maxShort: 0, adaptive: true, codec: "h265" },
    displays: [{ index: 0, name: "4K", width: 3840, height: 2160 }],
    // 全屏因边框或小数 DPR 少 1px（旧版会请求 maxShort=2159 → 3838×2158）
    viewport: { w: 3840, h: 2159 },
  });
  s.updateView(true);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }]);

  // 4K 屏窗口模式（留出标题栏/工具栏，占比 ~93% >= 88%）在原画模式下仍保持 0（完整 3840×2160）
  s.viewport = { w: 3600, h: 2010 };
  s.updateView(true);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }]);

  // 2.5K MacBook 屏幕（2560×1440，占比 67% < 88%）按视口匹配 1440p，避免强推 4K 拖垮编码帧率与带宽
  s.viewport = { w: 2560, h: 1440 };
  s.updateView(true);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 1440 }]);
});

test("真彩 4:4:4 协商与解码失败自动回退：解不动 4:4:4 时先退回 HEVC 4:2:0，不直接丢弃 HEVC", () => {
  const h = sessionHarness();
  const s = h.session;
  const storeState = h.store;
  storeState.decoders = ["h264", "h265"];
  storeState.chroma444Decoder = true;
  Object.assign(s, {
    sid: 5,
    hostCodecs: ["h264", "h265"],
    hostChroma444: true,
    settings: { fps: 60, bitrateKbps: 60000, maxShort: 0, adaptive: true, codec: "h265", chroma444: true },
  });
  assert.equal(s.canChroma444, true);
  s.pushSettings();
  assert.equal(h.calls.filter((c) => c[0] === "settings").at(-1)[2].chroma444, true);

  // 模拟本机实际解不动 HEVC 4:4:4：先关闭 chroma444 并保留 h265
  s.onUndecodable("h265");
  assert.equal(s.settings.codec, "h265");
  assert.equal(s.settings.chroma444, false);
  assert.equal(storeState.chroma444Decoder, false);
  assert.equal(s.canChroma444, false);
});

test("首帧平滑揭示与重复 settings 去重：hello 后先准备画面，首帧稳定后淡出，相同画质不重复下发", () => {
  const h = sessionHarness();
  const s = h.session;
  h.store.decoders = ["h264", "h265"];
  h.store.chroma444Decoder = true;
  Object.assign(s, {
    sid: 11,
    settings: { fps: 60, bitrateKbps: 60000, maxShort: 0, adaptive: true, codec: "h265", chroma444: true },
  });
  // hello 后进入 live，但尚未收到首帧前 videoReady 为 false（保持准备遮罩）
  s.onEvent({
    type: "hello",
    hostname: "mac",
    os: "macOS",
    platform: "mac",
    actions: [],
    version: "0.3.4",
    displays: [{ index: 0, name: "Main", width: 3840, height: 2160, x: 0, y: 0, primary: true }],
    current: 0,
    shown: [0],
    codecs: ["h264", "h265"],
    chroma444: true,
  });
  assert.equal(s.state, "live");
  assert.equal(s.videoReady, false);
  // 再次 pushSettings 相同画质应被去重，不重复打断编码器
  const before = h.calls.filter((c) => c[0] === "settings").length;
  s.pushSettings();
  assert.equal(h.calls.filter((c) => c[0] === "settings").length, before);

  // 首帧到达后触发短暂稳定定时器，定时器到期后平滑揭示画面
  s.onVideoFrameReady();
  assert.equal(s.videoReady, false);
  h.timers.at(-1)!();
  assert.equal(s.videoReady, true);
});

test("控制台最小化时暂停视频，不切换前台会话；恢复到总览时恢复各自画质并要关键帧", () => {
  const source = fs.readFileSync(new URL("../src/lib/store.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const store = vm.runInNewContext(stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nstore", {
    DEFAULT_PRESET: "balanced", ENHANCE_LEVELS: [], SCROLL_STYLES: [],
  });
  const a = sessionHarness(), b = sessionHarness();
  const settings = Object.freeze({ fps: 120, bitrateKbps: 10000, maxShort: 0, adaptive: true, codec: "h265" });
  const background = { ...settings, fps: 5, bitrateKbps: 417 };
  const paused = { ...background, videoPaused: true };
  for (const [id, h] of [a, b].entries()) {
    Object.assign(h.session, { id: `s${id}`, sid: 7, kind: "desktop", settings, interactive: false, gamepadClaimed: false });
  }
  store.add(a.session);
  store.setConsoleHidden(true);
  store.setConsoleHidden(true);
  assert.equal(a.session.foreground, true);
  assert.deepEqual(plain(a.calls), [["settings", 7, paused]]);
  store.setConsoleHidden(false);
  assert.deepEqual(plain(a.calls.slice(1)), [["settings", 7, settings], ["keyframe"]]);
  store.add(b.session);
  assert.deepEqual(plain(a.session.effectiveSettings()), background);
  store.setConsoleHidden(true);
  store.setView("grid");
  for (const h of [a, b]) assert.deepEqual(plain(h.session.effectiveSettings()), paused);
  b.session.updateSettings({ ...settings, fps: 60 });
  assert.equal(b.session.effectiveSettings().videoPaused, true);
  store.setConsoleHidden(false);
  for (const h of [a, b]) {
    assert.deepEqual(plain(h.calls.slice(-2)), [["settings", 7, h.session.settings], ["keyframe"]]);
    assert.equal(h.session.foreground, false);
  }
  assert.equal(a.session.settings, settings);
});

test("控制台隐藏后只保留可见弹窗；最后一个弹窗最小化、还原、关闭时重新判断", () => {
  const { session: s, calls } = sessionHarness();
  const settings = { fps: 60, bitrateKbps: 8000, maxShort: 720, adaptive: false, codec: "h264" };
  Object.assign(s, { sid: 7, settings });
  s.input.releaseAll = () => {};
  const a = fakePopout(1280, 720), b = fakePopout(1280, 720);
  s.attachPopout("A", a);
  s.attachPopout("B", b);
  s.setVisible(true, true);
  a.hide(true);
  assert.deepEqual(plain(s.effectiveSettings()), settings);
  b.hide(true);
  a.hide(false);
  a.close();
  b.close();
  const paused = { ...settings, fps: 5, bitrateKbps: 667, videoPaused: true };
  assert.deepEqual(plain(calls.filter((c) => c[0] === "settings" || c[0] === "keyframe")), [
    ["settings", 7, paused], ["settings", 7, settings], ["keyframe"], ["settings", 7, paused],
  ]);
});

test("暂停状态随重连握手发送，连接期间还原到后台，即使限速参数相同也要撤回暂停", async () => {
  let initial: any;
  const h = sessionHarness(async (_code, _resume, opts) => {
    initial = opts.settings;
    return granted;
  });
  const s = h.session;
  s.settings = { fps: 60, bitrateKbps: 12000, maxShort: 1080, adaptive: true, codec: "h264" };
  s.setVisible(false, true);
  const connecting = s.start();
  s.setVisible(false, false);
  await connecting;
  const background = { ...s.settings, fps: 5, bitrateKbps: 1000 };
  assert.deepEqual(plain(initial), { ...background, videoPaused: true });
  assert.deepEqual(plain(h.calls.filter((c) => c[0] === "settings" || c[0] === "keyframe")), [
    ["settings", granted.sid, background], ["keyframe"],
  ]);
});

test("应用会话：不选屏，弹窗被拦截时在标签内接收，弹窗最小化即暂停，关闭目标和重连不会恢复旧窗口", async () => {
  const attempts: any[] = [];
  const h = sessionHarness(async (_code, _resume, opts) => {
    attempts.push(opts);
    return { sid: 7, resume: [], hostName: "PC", hostOs: "Windows" };
  });
  const s = h.session;
  const canvases: any[] = [];
  Object.assign(s, {
    application: true, audioEnabled: false, clipboardSync: false, foreground: true,
    scaleMode: "fit", input: { mode: "desktop", reset() {}, releaseAll() {} },
    applyCursor() {}, popOut: () => false, viewport: { w: 800, h: 600 },
    hostEl: { getBoundingClientRect: () => ({ width: 800, height: 600 }) },
  });
  s.view.addCanvas = (_i: number, c: any, seq: number) => canvases.push([c.home, seq]);
  await s.start();
  // 真实 Windows 应用会话 Hello（空 displays / 空 shown / maxStreams=1）必须放行并进入 live + videoReady
  h.event({
    type: "hello",
    hostname: "PC",
    os: "Windows 11",
    version: "0.4.16",
    platform: "windows",
    displays: [],
    current: 0,
    shown: [],
    maxStreams: 1,
    codecs: ["h264"],
    actions: [],
  });
  assert.equal(s.state, "live");
  assert.equal(s.videoReady, true);
  const w = { id: 12, title: "Editor", width: 1600, height: 1200 };
  const report = (state: string, windows = [w], firstSeq = 4) =>
    h.event({ type: "applications", windows, firstSeq, state });
  report("choose");
  s.selectApplication(99, true);
  assert.equal(s.appWindow, null);
  assert.equal(h.calls.some((c) => c[0] === "view" || c[0] === "application"), false);
  s.selectApplication(12, true);
  assert.equal(s.appPopupBlocked, true);
  assert.deepEqual(h.calls.at(-1), ["application", 7, 12]);
  assert.equal(s.appInteractive, false);
  report("active");
  assert.deepEqual(canvases, [[null, 4]]);
  assert.deepEqual(h.calls.at(-1), ["view", 7, [{ display: 0, maxShort: 600 }]]);
  s.appReady = true;
  assert.equal(s.appInteractive, true);
  report("minimized");
  assert.equal(s.appInteractive, false);
  report("active", [{ ...w, title: "Saved" }]);
  assert.equal(s.appWindow.title, "Saved");
  assert.equal(canvases.length, 1, "更改标题不重建解码器");
  const p = fakePopout(1600, 1200);
  s.listeners = new Set();
  s.version = 0;
  s.appReady = false;
  s.attachPopout(s.displays[0].name, p);
  Object.getPrototypeOf(s).emit.call(s);
  assert.equal(p.screenFocused, 0, "首帧未就绪前不提前抢占弹出画布交互态");
  s.appReady = true;
  Object.getPrototypeOf(s).emit.call(s);
  assert.equal(p.screenFocused, 1, "独立应用窗口首帧就绪且已聚焦时立即聚焦画面以捕获键盘");
  assert.deepEqual(canvases.at(-1), [p, 4], "唯一的一路可以放在独立窗口");
  p.hide(true);
  assert.equal(s.effectiveSettings().videoPaused, true, "应用弹出后主窗口不再显示画面");
  p.close();
  assert.equal(s.effectiveSettings().videoPaused, undefined);
  assert.deepEqual(canvases.at(-1), [null, 4]);
  report("closed", [], 0);
  assert.equal(s.appWindow, null);
  assert.equal(s.appInteractive, false);
  report("active");
  assert.equal(s.appWindow, null, "过期状态不能恢复已经关闭的窗口");
  report("choose");
  s.selectApplication(12, false);
  report("active", [w], 30);
  s.listApplications();
  assert.deepEqual(h.calls.at(-1), ["application", 7, null]);
  assert.equal(s.appInteractive, false);
  await s.start();
  assert.equal(attempts.length, 2);
  for (const opts of attempts) {
    assert.equal(opts.application, true);
    assert.equal(opts.audio, false);
    assert.deepEqual(plain(opts.view), []);
  }
  assert.equal(s.appWindow, null);
});

test("应用会话：支持 Windows / macOS（1..4 路独立窗口流），旧版被控端返回非空 shown/displays、越界流数或非支持平台时立即以 applicationUnavailable 断开", async () => {
  for (const badHello of [
    { platform: "windows", displays: [], current: 0, shown: [0], maxStreams: 1 },
    { platform: "windows", displays: [], current: 0, shown: [], maxStreams: 0 },
    { platform: "windows", displays: [], current: 0, shown: [], maxStreams: 5 },
    { platform: "mac", displays: [], current: 0, shown: [0], maxStreams: 1 },
    { platform: "mac", displays: [], current: 0, shown: [], maxStreams: 5 },
    { platform: "linux", displays: [], current: 0, shown: [], maxStreams: 1 },
    { platform: "android", displays: [], current: 0, shown: [], maxStreams: 1 },
  ]) {
    const h = sessionHarness(async () => ({ sid: 9, resume: [], hostName: "OldPC", hostOs: "Windows" }));
    const s = h.session;
    Object.assign(s, {
      application: true, audioEnabled: false, clipboardSync: false, foreground: true,
      input: { mode: "desktop", reset() {}, releaseAll() {} },
      applyCursor() {},
    });
    await s.start();
    h.event({
      type: "hello",
      hostname: "OldPC",
      os: "Windows",
      version: "0.4.15",
      codecs: ["h264"],
      actions: [],
      ...badHello,
    });
    assert.equal(s.state, "closed");
    assert.deepEqual(plain(s.closedReason), { kind: "applicationUnavailable" });
    assert.deepEqual(h.calls.at(-1), ["disconnect", 9]);
  }

  // macOS 12.3+ 被控端返回空 displays/shown 与 maxStreams=4 时正常进入多窗口应用会话
  const okMac = sessionHarness(async () => ({ sid: 10, resume: [], hostName: "MacStudio", hostOs: "macOS 15.3" }));
  const macSession = okMac.session;
  Object.assign(macSession, {
    application: true, audioEnabled: false, clipboardSync: false, foreground: true,
    input: { mode: "desktop", reset() {}, releaseAll() {} },
    applyCursor() {},
  });
  await macSession.start();
  okMac.event({
    type: "hello",
    hostname: "MacStudio",
    os: "macOS 15.3",
    version: "0.5.21",
    platform: "mac",
    displays: [],
    current: 0,
    shown: [],
    maxStreams: 4,
    codecs: ["h264", "h265"],
    actions: [],
  });
  assert.equal(macSession.state, "live");
  assert.equal(macSession.hostPlatform, "mac");
  assert.equal(macSession.maxStreams, 4);
  assert.equal(macSession.closedReason, null);
});

test("应用多窗口独立弹窗生命周期：自动弹出子窗、主窗零重置、关闭子窗仅发 closeApplicationWindow 不结束主会话", async () => {
  const h = sessionHarness(async () => ({ sid: 77, resume: [], hostName: "MacMini", hostOs: "macOS 15.3" }));
  const s = h.session;
  const openedPopouts = new Map<string, any>();
  const addedCanvases: Array<{ stream: number; homeLabel: string | null; seq: number | undefined }> = [];
  let appClosedCount = 0;

  Object.assign(s, {
    application: true,
    appSeparate: true,
    audioEnabled: false,
    clipboardSync: false,
    foreground: true,
    scaleMode: "fit",
    input: { mode: "desktop", reset() {}, releaseAll() {} },
    applyCursor() {},
    handoffApplication() {},
    onApplicationClosed: () => {
      appClosedCount++;
    },
    popOut(index: number) {
      if (!this.canPopOut(index)) return false;
      const win = this.appWindowForDisplay(index);
      const name = this.displays[index].name;
      const p = fakePopout(win.width, win.height);
      p.label = index === 0 ? `popout-app-${win.id}` : `popout-app-child-${win.id}`;
      p.isChild = index > 0;
      openedPopouts.set(name, p);
      this.attachPopout(name, p);
      return true;
    },
  });
  s.view.addCanvas = (stream: number, c: any, seq?: number) => {
    addedCanvases.push({ stream, homeLabel: c.home?.label ?? null, seq });
  };

  await s.start();
  h.event({
    type: "hello",
    hostname: "MacMini",
    os: "macOS 15.3",
    version: "0.5.21",
    platform: "mac",
    displays: [],
    current: 0,
    shown: [],
    maxStreams: 4,
    codecs: ["h264"],
    actions: [],
  });

  const root = { id: 1, title: "微信", width: 1800, height: 1240, scale_percent: 200, first_seq: 10 };
  const viewer = { id: 2, title: "微信 — 预览", width: 1240, height: 1646, scale_percent: 200, first_seq: 0 };
  const settings = { id: 3, title: "微信 — 设置", width: 1120, height: 880, scale_percent: 200, first_seq: 5 };

  h.event({ type: "applications", state: "choose", windows: [root], firstSeq: 0, supportsDedicated: true });
  s.selectApplication(1, true);
  assert.equal(openedPopouts.has("app:1"), true);

  h.event({ type: "applications", state: "active", windows: [root], firstSeq: 10, supportsDedicated: true });
  s.appReady = true;
  const rootCanvasAddsBeforeChildren = addedCanvases.filter((x) => x.stream === 0).length;

  // 1. Opening two layer==0 child windows auto-opens two independent child popouts WITHOUT touching stream 0 or appReady!
  h.event({
    type: "applications",
    state: "active",
    windows: [root, viewer, settings],
    firstSeq: 10,
    supportsDedicated: true,
  });
  assert.equal(s.appReady, true, "opening child windows must never reset root appReady");
  assert.equal(
    addedCanvases.filter((x) => x.stream === 0).length,
    rootCanvasAddsBeforeChildren,
    "root stream 0 canvas must never be replaced when child windows open",
  );
  assert.equal(openedPopouts.get("app:2")?.isChild, true);
  assert.equal(openedPopouts.get("app:3")?.isChild, true);
  assert.equal(s.appWindowForDisplay(1)?.title, "微信 — 预览");
  assert.equal(s.appWindowForDisplay(2)?.title, "微信 — 设置");
  assert.ok(
    addedCanvases.some((x) => x.stream === 1 && x.homeLabel === "popout-app-child-2" && x.seq === 0),
  );
  assert.ok(
    addedCanvases.some((x) => x.stream === 2 && x.homeLabel === "popout-app-child-3" && x.seq === 5),
  );

  // 2. Locally closing child `预览` (Cmd+W / window close) sends closeApplicationWindow(2),
  //    NEVER calls onApplicationClosed, hides closing stream 1 from mainStreams so it never flashes
  //    in the Console tab, AND keeps surviving `app:3` undisturbed on `stream 2` during close RTT!
  const settingsAddsBeforeViewerClose = addedCanvases.filter(
    (x) => x.homeLabel === "popout-app-child-3",
  ).length;
  const viewerPopout = openedPopouts.get("app:2");
  const settingsPopout = openedPopouts.get("app:3");
  viewerPopout.close();
  assert.equal(appClosedCount, 0, "closing a child popout must NEVER end the parent app session");
  assert.ok(
    h.calls.some((c) => c[0] === "closeApplicationWindow" && c[1] === 77 && c[2] === 2),
    "closing a child popout must send closeApplicationWindow for that child id",
  );
  assert.equal(s.popouts.has("app:2"), false);
  assert.equal(s.popouts.has("app:1"), true);
  assert.equal(s.popouts.has("app:3"), true);
  assert.equal(
    s.canvasHome.indexOf(settingsPopout),
    2,
    "surviving child `app:3` MUST remain bound to stream 2 during local close RTT until host compacts slots",
  );
  assert.equal(
    addedCanvases.filter((x) => x.homeLabel === "popout-app-child-3").length,
    settingsAddsBeforeViewerClose,
    "closing `app:2` must NOT prematurely rebind `app:3` onto stream 1 before host confirms",
  );
  assert.deepEqual(
    plain(s.mainStreams),
    [],
    "closing child `app:2` must be suppressed from mainStreams so it never flashes in Console tab during RTT",
  );

  // 3. Stale in-flight Applications tick still listing child 2 during RTT must NOT re-open child 2,
  //    and must keep `app:3` on stream 2!
  h.event({
    type: "applications",
    state: "active",
    windows: [root, viewer, settings],
    firstSeq: 10,
    supportsDedicated: true,
  });
  assert.equal(s.popouts.has("app:2"), false);
  assert.equal(s.canvasHome.indexOf(settingsPopout), 2);

  // 4. Remote host confirms child 2 closed and shifts child 3 onto stream 1 with first_seq = 99;
  //    then remote host closes child 3 -> local child 3 popout closes automatically while root stays untouched!
  h.event({
    type: "applications",
    state: "active",
    windows: [root, { ...settings, first_seq: 99 }],
    firstSeq: 10,
    supportsDedicated: true,
  });
  assert.equal(s.popouts.has("app:3"), true);
  assert.ok(
    addedCanvases.some((x) => x.stream === 1 && x.homeLabel === "popout-app-child-3" && x.seq === 99),
  );

  h.event({
    type: "applications",
    state: "active",
    windows: [root],
    firstSeq: 10,
    supportsDedicated: true,
  });
  assert.equal(openedPopouts.get("app:3")?.closed, true, "remote child close must auto-close only that child popout");
  assert.equal(openedPopouts.get("app:1")?.closed, false, "root popout must stay open");
  assert.equal(appClosedCount, 0);

  // 5. Closing the root popout locally ends the application session via onApplicationClosed!
  openedPopouts.get("app:1").close();
  assert.equal(appClosedCount, 1);
});

test("虚拟副屏重连与左侧排布切屏：start 清空旧 virtualDisplay，且主屏顺移至 index 1 时 selectDisplay(0) 必发 view 且锁定虚拟屏", async () => {
  let nextSid = 20;
  const h = sessionHarness(async () => ({
    sid: nextSid++,
    resume: [1, 2, 3],
    hostName: "Mac",
    hostOs: "macOS",
  }));
  const s = h.session;
  Object.assign(s, {
    scaleMode: "fit",
    interactive: true,
    viewport: { w: 2388, h: 1668 },
    input: { mode: "auto", reset() {}, releaseAll() {}, setRemoteCursorHidden() {} },
    applyCursor() {},
  });
  const views = () => h.calls.filter((c) => c[0] === "view").map((c) => c[2]);

  // 1. 首次连接：仅 Main(0)，Hello 先到后收到 vd_init(off, 带 v0.5.0 记忆尺寸)
  await s.start();
  const mainOnly = [
    { index: 0, name: "Main", x: 0, y: 0, width: 2880, height: 1800, primary: true },
  ];
  h.event({
    type: "hello",
    hostname: "Mac",
    os: "macOS",
    version: "0.5.1",
    platform: "mac",
    displays: mainOnly,
    current: 0,
    shown: [0],
    maxStreams: 4,
    codecs: ["h264"],
    touch: false,
    actions: [],
  });
  h.event({
    type: "virtualDisplay",
    state: "off",
    displayIndex: null,
    width: 1194,
    height: 834,
    hiDpi: true,
    detail: null,
  });
  assert.equal(s.state, "live");
  assert.equal(s.virtualDisplay?.state, "off");

  // 2. 模拟左侧排布导致 Virtual 成为 index 0、Main 顺移到 index 1，被控端 follow_view 仍推 Main (shown=[1])
  const virtualAtZero = [
    { index: 0, name: "Display 42", x: -1194, y: 0, width: 2388, height: 1668, primary: false },
    { index: 1, name: "Main", x: 0, y: 0, width: 2880, height: 1800, primary: true },
  ];
  h.event({ type: "displays", displays: virtualAtZero, current: 1, shown: [1] });
  h.event({
    type: "virtualDisplay",
    state: "active",
    displayIndex: 0,
    width: 1194,
    height: 834,
    hiDpi: true,
    detail: null,
  });
  s.selectDisplay(0);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }], "切到 index 0 虚拟屏必须发出 view");
  // 被控端确认切换至 Display 42 (0)
  h.event({ type: "displays", displays: virtualAtZero, current: 0, shown: [0] });
  assert.equal(s.currentDisplay, 0);

  // 3. 模拟重连：start() 必须清空旧 virtualDisplay，避免 mountIpadVirtualDisplay 误读上次连接的 Active
  await s.start();
  assert.equal(s.virtualDisplay, null);

  // 4. 即使重连后 Hello 仅含 Main(0)（sentView=[0]），随后左侧新挂同名 Display 42 到 index 0 且
  //    被控端 follow_view 推 shown=[1] (Main)，客户端绝不能因 sentView=[0] 吞掉切回 0 的 view 命令
  h.event({
    type: "hello",
    hostname: "Mac",
    os: "macOS",
    version: "0.5.1",
    platform: "mac",
    displays: mainOnly,
    current: 0,
    shown: [0],
    maxStreams: 4,
    codecs: ["h264"],
    touch: false,
    actions: [],
  });
  const beforeMountViews = views().length;
  h.event({ type: "displays", displays: virtualAtZero, current: 1, shown: [1] });
  assert.ok(
    views().length > beforeMountViews,
    "shown=[1] 与旧 sentView=[0] 冲突时必须重发 view 追回 Display 42 (0)",
  );
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }]);

  // 即使后续再触发一次 selectDisplay(0)（例如收到 VirtualDisplay(Active, 0)），在 shown 仍是 [1] 时也必须发 view
  const beforeSelectViews = views().length;
  s.selectDisplay(0);
  assert.ok(views().length > beforeSelectViews);
  assert.deepEqual(views().at(-1), [{ display: 0, maxShort: 0 }]);
});

test("updateView 切屏后立即 layout 更新新 canvas 与 canvasRects，且在途旧 Displays 不抖动重建画布", () => {
  const h = sessionHarness();
  const s = h.session;
  const displays = [
    { index: 0, name: "Main", x: 0, y: 0, width: 1920, height: 1080, primary: true },
    { index: 1, name: "Virtual", x: 1920, y: 0, width: 1194, height: 834, primary: false },
  ];
  const added: number[] = [];
  Object.assign(s, {
    sid: 7,
    scaleMode: "fit",
    interactive: true,
    viewport: { w: 1194, h: 834 },
    hostEl: { getBoundingClientRect: () => ({ width: 1194, height: 834 }) },
    input: { mode: "auto", releaseAll() {}, reset() {}, setRemoteCursorHidden() {} },
    applyCursor() {},
    emit() {},
    releaseAll() {},
    canvasRects: [],
  });
  s.view = {
    ...s.view,
    addCanvas: (i: number) => added.push(i),
  };

  s.onEvent({
    type: "hello",
    hostname: "WinPC",
    os: "Windows 11",
    version: "0.5.3",
    displays,
    current: 0,
    shown: [0],
    maxStreams: 4,
    codecs: ["h264"],
    platform: "windows",
    touch: false,
    actions: [],
  });
  assert.equal(added.length, 0, "初始第 0 路复用默认 canvas");

  // 切换到显示器 1：updateView 立即创建新 canvas 并调用 layout() 填充尺寸与 canvasRects
  s.selectDisplay(1);
  assert.equal(added.length, 1);
  const canvasAfterSelect = s.canvases[0];
  assert.ok(canvasAfterSelect.style.width && canvasAfterSelect.style.height, "新 canvas 必须立即完成 layout");
  assert.ok(s.canvasRects[0] && s.canvasRects[0].width > 0 && s.canvasRects[0].height > 0);

  // 在途过时的 Tick::Displays { shown: [0] } 到达时，wantName 仍为 Virtual(1)，绝不把 canvases[0] 抖回 0 再抖回 1
  s.onEvent({ type: "displays", displays, current: 0, shown: [0] });
  assert.equal(s.canvases[0], canvasAfterSelect, "过时 Displays 不得重建/抖动刚切换的 display 1 canvas");
  assert.equal(added.length, 1);

  // 若宿主已处于 shown=[1]（例如左侧插入导致索引偏移但宿主未重启编码器），替换画布必须主动请求该路关键帧
  s.onEvent({ type: "displays", displays, current: 1, shown: [1] });
  const keysBefore = h.calls.filter((c) => c[0] === "keyframe").length;
  s.placeCanvases([1], true);
  const keysAfter = h.calls.filter((c) => c[0] === "keyframe");
  assert.equal(keysAfter.length, keysBefore + 1);
  assert.deepEqual(plain(keysAfter.at(-1)), ["keyframe", 0]);
});

test("多屏或弹出窗口关闭收缩流数时：清理尾随 canvas/home/frames/sentLayouts/canvasRects 并通知 Worker removeCanvas", () => {
  const h = sessionHarness();
  const s = h.session;
  const displays = [
    { index: 0, name: "A", x: 0, y: 0, width: 1920, height: 1080, primary: true },
    { index: 1, name: "B", x: 1920, y: 0, width: 1920, height: 1080, primary: false },
  ];
  const removedNodes: any[] = [];
  Object.assign(s, {
    sid: 7,
    scaleMode: "fit",
    interactive: true,
    viewport: { w: 1920, h: 1080 },
    hostEl: { getBoundingClientRect: () => ({ width: 1920, height: 1080 }) },
    input: { mode: "auto", releaseAll() {}, reset() {}, setRemoteCursorHidden() {} },
    applyCursor() {},
    emit() {},
    releaseAll() {},
    canvasRects: [],
    newCanvas(home: any) {
      const c: any = fakeCanvas();
      c.home = home;
      c.remove = () => removedNodes.push(c);
      return c;
    },
  });
  s.onEvent({
    type: "hello",
    hostname: "pc",
    os: "Windows",
    version: "0.5.3",
    displays,
    current: 0,
    shown: [0],
    maxStreams: 4,
    codecs: ["h264"],
    platform: "windows",
    touch: false,
    actions: [],
  });
  s.setAllDisplays(true);
  s.onEvent({ type: "displays", displays, current: 0, shown: [0, 1] });
  assert.equal(s.canvases.length, 2);
  const secondCanvas = s.canvases[1];

  // 关闭全部显示器回到单屏：收缩第 1 路
  s.setAllDisplays(false);
  assert.equal(s.canvases.length, 1);
  assert.equal(s.canvasHome.length, 1);
  assert.equal(s.canvasDisplay.length, 1);
  assert.equal(s.frames.length, 1);
  assert.equal(s.sentLayouts.length, 1);
  assert.equal(s.canvasRects.length, 1);
  assert.ok(removedNodes.includes(secondCanvas), "被裁剪的 DOM canvas 必须 remove()");
  assert.deepEqual(
    plain(h.calls.filter((c) => c[0] === "removeCanvas")),
    [["removeCanvas", 1]],
    "必须发送 removeCanvas 释放 Worker VideoPlayer",
  );
});

test("configureVirtualDisplay 允许透传 width=0/height=0 以复用宿主记忆逻辑尺寸，防止 Windows 双倍 DPI 放大", () => {
  const h = sessionHarness();
  const s = h.session;
  s.sid = 7;
  s.configureVirtualDisplay(true, 0, 0, false, 60, undefined, "left:0");
  s.configureVirtualDisplay(false, 0, 0, false, 60, true, "right:0");
  assert.deepEqual(plain(h.calls.filter((c) => c[0] === "virtualDisplay")), [
    ["virtualDisplay", 7, true, 0, 0, false, "left:0", null],
    ["virtualDisplay", 7, false, 0, 0, false, "right:0", true],
  ]);
});

test("fitCodec 自动升级未固定的旧版 h264 为 h265，保留显式固定的 codecPinned 并从线协议剥离", () => {
  // 1. Legacy unpinned h264 upgrades to h265 when both sides support h265
  const h1 = sessionHarness();
  h1.store.decoders = ["h264", "h265"];
  const s1 = h1.session;
  s1.sid = 7;
  s1.settings = { fps: 60, bitrateKbps: 25000, maxShort: 0, adaptive: true, codec: "h264" };
  let settingsChanged = 0;
  s1.onSettingsChange = () => { settingsChanged++; };
  s1.onEvent({
    type: "hello",
    hostname: "mac",
    os: "macOS",
    version: "0.5.5",
    displays: [{ index: 0, name: "Main", x: 0, y: 0, width: 2160, height: 1620, primary: true }],
    current: 0,
    shown: [0],
    maxStreams: 2,
    codecs: ["h264", "h265"],
    platform: "mac",
    touch: false,
    actions: [],
  });
  assert.equal(s1.settings.codec, "h265");
  assert.equal(s1.settings.codecPinned, undefined);
  assert.equal(settingsChanged, 1, "upgraded codec must trigger onSettingsChange to persist");
  const wireSettings1 = h1.calls.filter((c) => c[0] === "settings").at(-1)?.[2];
  assert.equal(wireSettings1?.codec, "h265");
  assert.equal("codecPinned" in (wireSettings1 ?? {}), false, "codecPinned must never be sent on wire");

  // 2. Explicitly pinned h264 stays h264 when both sides support h264
  const h2 = sessionHarness();
  h2.store.decoders = ["h264", "h265"];
  const s2 = h2.session;
  s2.sid = 8;
  s2.settings = { fps: 60, bitrateKbps: 25000, maxShort: 0, adaptive: true, codec: "h264", codecPinned: true };
  s2.onEvent({
    type: "hello",
    hostname: "mac",
    os: "macOS",
    version: "0.5.5",
    displays: [{ index: 0, name: "Main", x: 0, y: 0, width: 2160, height: 1620, primary: true }],
    current: 0,
    shown: [0],
    maxStreams: 2,
    codecs: ["h264", "h265"],
    platform: "mac",
    touch: false,
    actions: [],
  });
  assert.equal(s2.settings.codec, "h264");
  assert.equal(s2.settings.codecPinned, true);
  assert.equal("codecPinned" in s2.effectiveSettings(), false, "effectiveSettings strips codecPinned");
});

test("远程应用模式：setAppSeparate 切换打开方式，锁屏态支持检测已存凭据并一键解锁后立即刷新窗口列表", async () => {
  const h = sessionHarness(async () => ({ sid: 15, resume: [], hostName: "MacBook", hostOs: "macOS 15.4" }));
  let unlockSecretChecks = 0;
  let unlockCalls: any[] = [];
  h.api.unlockSecretHas = async (code: string) => {
    unlockSecretChecks++;
    return code === "123456";
  };
  h.api.unlockSession = async (sid: number, code: string, platform: string) => {
    unlockCalls.push([sid, code, platform]);
    return {
      ok: true,
      systemStatus: { reqId: 1, locked: false, uacPrompt: false, sasRequired: false, capsLock: false },
    };
  };

  const s = h.session;
  let emits = 0;
  Object.assign(s, {
    code: "123456",
    application: true,
    appSeparate: true,
    audioEnabled: false,
    clipboardSync: false,
    foreground: true,
    input: { mode: "desktop", reset() {}, releaseAll() {} },
    applyCursor() {},
    emit() {
      emits++;
    },
  });

  s.setAppSeparate(true);
  assert.equal(emits, 0, "值未变化时不重复 emit");
  s.setAppSeparate(false);
  assert.equal(s.appSeparate, false);
  assert.equal(emits, 1);

  await s.start();
  h.event({
    type: "hello",
    hostname: "MacBook",
    os: "macOS 15.4",
    version: "0.5.8",
    platform: "mac",
    displays: [],
    current: 0,
    shown: [],
    maxStreams: 1,
    codecs: ["h264", "h265"],
    actions: [],
  });
  // 等待跨 VM realm 的 refreshUnlockSecretState 异步微任务链完成
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(unlockSecretChecks, 1);
  assert.equal(s.hasUnlockSecret, true);
  assert.equal(
    h.calls.some((c) => c[0] === "querySystemStatus"),
    false,
    "应用模式不应启动桌面端 2.5s 状态轮询",
  );

  h.event({ type: "applications", windows: [], firstSeq: 0, state: "locked" });
  assert.equal(s.appState, "locked");

  const res = await s.triggerUnlock();
  assert.equal(res?.ok, true);
  assert.deepEqual(unlockCalls, [[15, "123456", "mac"]]);
  assert.deepEqual(
    h.calls.at(-1),
    ["application", 15, null],
    "解锁成功后立即请求刷新远程应用窗口列表",
  );

  s.unlockError = "stale error";
  h.event({
    type: "applications",
    windows: [{ id: 1, title: "微信", width: 1200, height: 800 }],
    firstSeq: 0,
    state: "choose",
  });
  assert.equal(s.appState, "choose");
  assert.equal(s.unlockError, null, "离开锁屏态后自动清除旧解锁错误");
});

test("preferredApp defers across locked -> unlocked, auto-selects matching window, and reports miss", async () => {
  const h = sessionHarness(async () => ({ sid: 9, resume: [], hostName: "StudioMac", hostOs: "macOS 15" }));
  const s = h.session;
  Object.assign(s, {
    code: "123456",
    application: true,
    appSeparate: false,
    preferredApp: "微信",
    audioEnabled: false,
    clipboardSync: false,
    foreground: true,
    input: { mode: "desktop", reset() {}, releaseAll() {} },
    applyCursor() {},
    emit() {},
    popOut: () => false,
  });

  await s.start();
  h.event({
    type: "hello",
    hostname: "StudioMac",
    os: "macOS 15",
    version: "0.5.14",
    platform: "mac",
    displays: [],
    current: 0,
    shown: [],
    maxStreams: 1,
    codecs: ["h264"],
    actions: [],
  });

  const wechat = { id: 42, title: "微信 — 工作群", width: 1000, height: 700 };
  const notes = { id: 43, title: "Notes — Todo", width: 900, height: 600 };

  // Locked keeps preferredApp pending.
  h.event({ type: "applications", state: "locked", windows: [], firstSeq: 0 });
  assert.equal(s.preferredApp, "微信");
  assert.equal(s.appWindow, null);

  // Unlocked with matching window auto-selects it and clears preferredApp.
  h.event({ type: "applications", state: "choose", windows: [notes, wechat], firstSeq: 1 });
  assert.equal(s.preferredApp, null);
  assert.equal(s.preferredAppMiss, null);
  assert.equal(s.appWindow?.id, 42);
  assert.deepEqual(h.calls.at(-1), ["application", 9, 42]);

  // Missing preferred app clears pending and surfaces non-intrusive miss hint.
  s.appWindow = null;
  s.preferredApp = "Figma";
  h.event({ type: "applications", state: "choose", windows: [notes], firstSeq: 2 });
  assert.equal(s.preferredApp, null);
  assert.equal(s.preferredAppMiss, "Figma");
  assert.equal(s.appWindow, null);
});

test("远程应用模式构造函数默认开启剪贴板同步，且保持跨平台 Ctrl/Command 互换规则一致", async () => {
  const source = fs.readFileSync(new URL("../src/lib/session.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nglobalThis.RemoteSession = RemoteSession;";

  const makeRemoteApp = (localOs: "mac" | "win") => {
    const connectArgs: any[] = [];
    const commands: any[] = [];
    const noop = () => {};
    const fakeEl = () => ({
      className: "",
      tabIndex: 0,
      style: {},
      addEventListener: noop,
      removeEventListener: noop,
      setAttribute: noop,
      getBoundingClientRect: () => ({ left: 0, top: 0, width: 800, height: 600 }),
      appendChild: noop,
      remove: noop,
    });
    const sandbox: any = {
      console,
      performance,
      clearTimeout,
      setTimeout,
      queueMicrotask,
      AbortController,
      ConnectionAttempt,
      isUnicastMac,
      normalizeMac,
      downloadFiles,
      fitSize,
      stricter,
      viewMaxShort,
      renderPlan,
      media,
      applyMicCaptureCompleted,
      decideStreamCanvasReplacement,
      hitTest,
      layoutTiles,
      placeDisplays,
      RemoteInput,
      AudioOutput: class {
        onClock = null;
        onUnsupported = null;
        enable() {}
        disable() {}
      },
      MicCapture: class {
        onEnded = null;
        onLevel = null;
        stop() {}
      },
      isIpadMode: () => false,
      OS: localOs,
      devicePixelRatio: 1,
      document: { createElement: () => fakeEl(), querySelector: () => null },
      window: { setTimeout: () => 1, addEventListener: noop, removeEventListener: noop },
      buildAppDisplayInfo,
      isStandaloneMacApp,
      isValidApplicationHello,
      resolveApplicationEvent,
      resolveApplicationHandoff,
      resolvePreferredAppAction,
      recordQuickApp,
      applyRecheckResult,
      applyUnlockResult,
      applyUnlockSecretCheck,
      canRunManualUnlock,
      classifyUnlockError,
      extractUnlockError,
      reconcileSystemStatus,
      supportsUnlockPlatform,
      t: (key: string) => key,
      codecUsable,
      bestCodec,
      store: { get: () => ({ enhance: "off", decoders: ["h264"], chroma444Decoder: false, consoleHidden: false }) },
      MAX_PADS: 4,
      gamepads: { claim: noop, release: noop, resync: noop, rumble: noop },
      toProblem: (e: any) => e,
      ViewScroll: class {
        sync() {}
      },
      api: {
        kind: "desktop",
        warpPointer: null,
        view: () => ({ setSync: noop, setAudio: noop, setMic: noop, setLayout: noop, dispose: noop, audioClock: noop }),
        connect: async (...args: any[]) => {
          connectArgs.push(args);
          return { sid: 21, resume: [], hostName: "Remote", hostOs: "Windows" };
        },
        command: async (c: any) => {
          commands.push(c);
        },
      },
    };
    vm.runInNewContext(js, sandbox);
    const s = new sandbox.RemoteSession(
      "123456",
      { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true, codec: "h264" },
      undefined,
      null,
      "desktop",
      true,
    );
    return { s, connectArgs, commands };
  };

  // Mac 控制端
  const macApp = makeRemoteApp("mac");
  assert.equal(macApp.s.application, true);
  assert.equal(macApp.s.clipboardSync, true, "远程应用模式默认开启剪贴板同步");
  assert.equal(macApp.s.audioEnabled, false, "远程应用模式仍默认关闭音频");
  assert.equal(macApp.s.gamepadEnabled, false, "远程应用模式仍默认关闭手柄");

  await macApp.s.start();
  assert.equal(macApp.connectArgs[0]?.[4], true, "connect 握手必须携带 clipboardSync = true");

  // Mac -> Windows 自动互换 Ctrl <-> Command；Mac -> Mac 保留 Cmd+V
  macApp.s.hostPlatform = "windows";
  assert.equal(macApp.s.canSwapCtrlCommand, true);
  assert.equal(macApp.s.swapCtrlCommand, true);
  macApp.s.hostPlatform = "mac";
  assert.equal(macApp.s.canSwapCtrlCommand, false);
  assert.equal(macApp.s.swapCtrlCommand, false);

  // 手动切换剪贴板同步会同步指令到被控端
  macApp.s.setClipboardSync(false);
  assert.equal(macApp.s.clipboardSync, false);
  assert.deepEqual(
    plain(macApp.commands.filter((c) => c.cmd === "clipboardSync")),
    [{ cmd: "clipboardSync", sid: 21, enabled: false }],
  );

  // Windows 控制端：Win -> Mac 自动互换；Win -> Win 保留 Ctrl+V
  const winApp = makeRemoteApp("win");
  assert.equal(winApp.s.clipboardSync, true);
  winApp.s.hostPlatform = "mac";
  assert.equal(winApp.s.canSwapCtrlCommand, true);
  assert.equal(winApp.s.swapCtrlCommand, true);
  winApp.s.hostPlatform = "windows";
  assert.equal(winApp.s.canSwapCtrlCommand, false);
  assert.equal(winApp.s.swapCtrlCommand, false);
});

test("隐私屏联动静音竞态对账：快速 On → Off 早于迟到 HostMute::On 回执到达时立即补发解除静音", async () => {
  const h = sessionHarness(async () => granted);
  const s = h.session;
  const cmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "hostMute").map((c) => c[2]);

  await s.start();
  s.onEvent({ type: "privacy", state: "off", detail: null });
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  assert.deepEqual(cmds(), []);

  // 场景 A：Privacy On → hostMute(true) 在途 → Privacy Off 先到达 → 迟到 HostMute::On 到达 → 立即发 hostMute(false)
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.deepEqual(cmds(), [true]);
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true]);
  s.onEvent({ type: "hostMute", state: "on", detail: null });
  assert.deepEqual(cmds(), [true, false]);
  s.onEvent({ type: "hostMute", state: "off", detail: null });

  // 场景 B：Privacy On → 控制端主动 setPrivacyScreen(false) → 迟到 HostMute::On 先于 Privacy Off 到达 → 立即解除且 Privacy Off 不重发
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.deepEqual(cmds(), [true, false, true]);
  s.setPrivacyScreen(false);
  s.onEvent({ type: "hostMute", state: "on", detail: null });
  assert.deepEqual(cmds(), [true, false, true, false]);
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, false]);
  s.onEvent({ type: "hostMute", state: "off", detail: null });

  // 场景 C：若用户显式开启了独立静音偏好 muteHostAudio=true，绝不因迟到回执误解静音
  s.setHostMute(true);
  s.onEvent({ type: "hostMute", state: "on", detail: null });
  s.onEvent({ type: "privacy", state: "on", detail: null });
  s.onEvent({ type: "privacy", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, false, true]);
});

test("隐私屏快速 On → Off → 迟到 HostMute On → 再 On → 迟到 HostMute Off 竞态对账并尊重手动覆盖", async () => {
  const h = sessionHarness(async () => granted);
  const s = h.session;
  const cmds = () => h.calls.filter((c) => Array.isArray(c) && c[0] === "hostMute").map((c) => c[2]);

  await s.start();
  s.onEvent({ type: "privacy", state: "off", detail: null });
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  assert.deepEqual(cmds(), []);

  // 1) Privacy On -> Off -> 迟到 HostMute::On 触发 hostMute(false) -> 紧接着 Privacy On（在 HostMute::Off 到达前！）
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.deepEqual(cmds(), [true]);
  s.onEvent({ type: "privacy", state: "off", detail: null });
  s.onEvent({ type: "hostMute", state: "on", detail: null });
  assert.deepEqual(cmds(), [true, false]);

  // hostMuteState 此时仍为 "on"，但 privacyMuteUnmuteInFlight 为 true：重新开启隐私屏必须补发 hostMute(true)
  s.onEvent({ type: "privacy", state: "on", detail: null });
  assert.deepEqual(cmds(), [true, false, true]);

  // 迟到的 HostMute::Off 到达时隐私屏仍为 "on" 且无手动取消：再次对账确保被控端保持静音
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, true]);
  s.onEvent({ type: "hostMute", state: "on", detail: null });

  // 2) 若在隐私屏开启期间用户显式调用 setHostMute(false)，随后 HostMute::Off 到达绝不可覆盖用户手动选择
  s.setHostMute(false);
  assert.deepEqual(cmds(), [true, false, true, true, false]);
  s.onEvent({ type: "hostMute", state: "off", detail: null });
  assert.deepEqual(cmds(), [true, false, true, true, false]);
});

test("fitCodec 在未固定编码且开启 chroma444 时保留 h265 + 4:4:4，不被 AV1 覆盖", () => {
  const h = sessionHarness();
  const s = h.session;
  h.store.decoders = ["h264", "h265", "av1"];
  h.store.chroma444Decoder = true;
  Object.assign(s, {
    sid: 12,
    settings: { fps: 60, bitrateKbps: 20000, maxShort: 0, adaptive: true, codec: "h265", chroma444: true },
  });

  // 双方均支持 AV1 且均支持 HEVC 4:4:4：保留 h265 + chroma444
  s.onEvent({
    type: "hello",
    hostname: "mac",
    os: "macOS",
    platform: "mac",
    actions: [],
    version: "0.5.24",
    displays: [{ index: 0, name: "Main", width: 2560, height: 1440, x: 0, y: 0, primary: true }],
    current: 0,
    shown: [0],
    codecs: ["h264", "h265", "av1"],
    chroma444: true,
  });
  assert.equal(s.settings.codec, "h265");
  assert.equal(s.settings.chroma444, true);

  // 被控端不支持 chroma444 时正常升级到 AV1 并清除 chroma444
  s.onEvent({
    type: "hello",
    hostname: "win",
    os: "Windows",
    platform: "windows",
    actions: [],
    version: "0.5.24",
    displays: [{ index: 0, name: "Main", width: 2560, height: 1440, x: 0, y: 0, primary: true }],
    current: 0,
    shown: [0],
    codecs: ["h264", "h265", "av1"],
    chroma444: false,
  });
  assert.equal(s.settings.codec, "av1");
  assert.equal(s.settings.chroma444, undefined);
});

test("presentFps 与 virtualDisplay.refreshHz 透传到 RemoteSession.stats / virtualDisplay", () => {
  const source = fs.readFileSync(new URL("../src/lib/session.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const sessionJs =
    stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nglobalThis.RemoteSession = RemoteSession;";

  let viewOut: any = null;
  const noop = () => {};
  const fakeEl = () => ({
    className: "",
    tabIndex: 0,
    style: {},
    addEventListener: noop,
    removeEventListener: noop,
    setAttribute: noop,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 800, height: 600 }),
    appendChild: noop,
    remove: noop,
  });
  const sandbox: any = {
    console,
    performance,
    clearTimeout,
    setTimeout,
    queueMicrotask,
    AbortController,
    ConnectionAttempt,
    isUnicastMac,
    normalizeMac,
    downloadFiles,
    fitSize,
    stricter,
    viewMaxShort,
    renderPlan,
    media,
    applyMicCaptureCompleted,
    decideStreamCanvasReplacement,
    hitTest,
    layoutTiles,
    placeDisplays,
    RemoteInput,
    AudioOutput: class { onClock = null; onUnsupported = null; enable() {} disable() {} },
    MicCapture: class { onEnded = null; onLevel = null; stop() {} },
    isIpadMode: () => false,
    OS: "mac",
    devicePixelRatio: 1,
    document: { createElement: () => fakeEl(), querySelector: () => null },
    window: { setTimeout: () => 1, addEventListener: noop, removeEventListener: noop },
    buildAppDisplayInfo,
    isStandaloneMacApp,
    isValidApplicationHello,
    resolveApplicationEvent,
    resolveApplicationHandoff,
    resolvePreferredAppAction,
    recordQuickApp,
    applyRecheckResult,
    applyUnlockResult,
    applyUnlockSecretCheck,
    canRunManualUnlock,
    classifyUnlockError,
    extractUnlockError,
    reconcileSystemStatus,
    supportsUnlockPlatform,
    t: (key: string) => key,
    codecUsable,
    bestCodec,
    store: { get: () => ({ enhance: "off", decoders: ["h264", "h265"], chroma444Decoder: false, consoleHidden: false }) },
    MAX_PADS: 4,
    gamepads: { claim: noop, release: noop, resync: noop, rumble: noop },
    toProblem: (e: any) => e,
    ViewScroll: class { sync() {} detach() {} },
    api: {
      kind: "web",
      warpPointer: null,
      view: (_canvas: any, out: any) => {
        viewOut = out;
        return { setSync: noop, setAudio: noop, setMic: noop, setLayout: noop, dispose: noop, audioClock: noop };
      },
      connect: async () => ({ sid: 33, resume: null, hostName: "mac", hostOs: "macOS" }),
      command: async () => {},
      hasUnlockSecret: async () => false,
    },
  };
  vm.runInNewContext(sessionJs, sandbox);
  const s = new sandbox.RemoteSession("123456", { fps: 60, bitrateKbps: 20000, maxShort: 0, adaptive: true, codec: "h265" });
  assert.ok(viewOut, "RemoteSession must register ViewOutput callbacks");

  // Worker 尚未回报 presentFps 时 stats.presentFps 为 undefined
  s.onEvent({ type: "stats", fps: 59, kbps: 12000, rttMs: 8, width: 2560, height: 1440, frames: 60, direct: true });
  assert.equal(s.stats.fps, 59);
  assert.equal(s.stats.presentFps, undefined);

  // Worker 回报 presentFps 后随下次 stats 透传到 RemoteSession.stats
  viewOut.stats(2.4, { skewMs: null, videoDelayMs: 0, extraMs: 0 }, 119);
  s.onEvent({ type: "stats", fps: 120, kbps: 32000, rttMs: 6, width: 2560, height: 1440, frames: 120, direct: true });
  assert.equal(s.stats.presentFps, 119);
  assert.equal(s.stats.decodeMs, 2.4);

  // virtualDisplay 透传可选 refreshHz
  s.onEvent({
    type: "virtualDisplay",
    state: "active",
    displayIndex: 1,
    width: 2388,
    height: 1668,
    hiDpi: true,
    detail: null,
    refreshHz: 120,
  });
  assert.equal(s.virtualDisplay?.refreshHz, 120);
  s.dispose();
});

test("macOS protectedSystemPrompt 瞬态提示：6 秒自动消失、手动关闭清定时器、不覆盖持久故障提示", () => {
  const h = sessionHarness();
  const s = h.session;
  let emits = 0;
  s.emit = () => { emits++; };

  // 1) 收到 protectedSystemPrompt 后展示顶部提示并注册 6000ms 自动消失定时器
  s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
  assert.deepEqual(plain(s.notice), { kind: "protectedSystemPrompt" });
  assert.equal(h.timers.length, 1);
  assert.equal(h.timerDelays[0], 6000);
  const emitsAfterShow = emits;

  // 6 秒到期自动撤下提示并触发 UI 重绘
  h.timers[0]!();
  assert.equal(s.notice, null);
  assert.equal(emits, emitsAfterShow + 1);

  // 2) 连续收到 protectedSystemPrompt 时重置 6 秒倒计时，旧定时器不得提前撤下
  s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
  const firstTimerIdx = h.timers.length - 1;
  s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
  const secondTimerIdx = h.timers.length - 1;
  assert.ok(h.clearedTimers.includes(firstTimerIdx + 1), "重复到达应清理旧定时器");
  h.timers[firstTimerIdx]!();
  assert.deepEqual(plain(s.notice), { kind: "protectedSystemPrompt" }, "过期定时器不能误清新的提示");
  h.timers[secondTimerIdx]!();
  assert.equal(s.notice, null);

  // 3) 手动 dismissNotice() 立即撤下并清理定时器，即使旧回调再触发也不误清后续提示
  s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
  const dismissTimerIdx = h.timers.length - 1;
  s.dismissNotice();
  assert.equal(s.notice, null);
  assert.ok(h.clearedTimers.includes(dismissTimerIdx + 1));
  const emitsAfterDismiss = emits;
  h.timers[dismissTimerIdx]!();
  assert.equal(emits, emitsAfterDismiss, "手动关闭后旧定时器不应再次触发 emit");

  // 4) 持久故障提示（missingPermissions / captureFailed / h264Undecodable / noDisplays）绝不被覆盖
  const persistent: any[] = [
    { kind: "missingPermissions", screen: false, input: true },
    { kind: "captureFailed", detail: "err" },
    { kind: "h264Undecodable" },
    { kind: "noDisplays" },
  ];
  for (const notice of persistent) {
    s.notice = notice;
    const beforeTimers = h.timers.length;
    s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
    assert.deepEqual(plain(s.notice), notice, `protectedSystemPrompt 不得覆盖 ${notice.kind}`);
    assert.equal(h.timers.length, beforeTimers, `被持久故障提示压制时不应启动定时器 (${notice.kind})`);
  }

  // 5) 瞬态提示显示期间若到来更高优先级的持久故障提示，立即替换并取消 6 秒定时器
  s.notice = null;
  s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
  const replacedTimerIdx = h.timers.length - 1;
  s.onEvent({ type: "notice", notice: { kind: "missingPermissions", screen: true, input: false } });
  assert.deepEqual(plain(s.notice), { kind: "missingPermissions", screen: true, input: false });
  assert.ok(h.clearedTimers.includes(replacedTimerIdx + 1));
  h.timers[replacedTimerIdx]!();
  assert.deepEqual(
    plain(s.notice),
    { kind: "missingPermissions", screen: true, input: false },
    "旧瞬态定时器不能误撤持久故障提示",
  );

  // 6) 会话关闭时自动清理瞬态提示与定时器
  s.notice = null;
  s.onEvent({ type: "notice", notice: { kind: "protectedSystemPrompt" } });
  const closeTimerIdx = h.timers.length - 1;
  s.onEvent({ type: "closed", reason: { kind: "hostEnded" }, retry: false });
  assert.equal(s.notice, null);
  assert.ok(h.clearedTimers.includes(closeTimerIdx + 1));
});
