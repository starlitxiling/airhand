import assert from "node:assert/strict";
import { test } from "node:test";
import fs from "node:fs";
import vm from "node:vm";
import { stripTypeScriptTypes } from "node:module";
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

/** Build a 32-byte `media.CURSOR` packet with `EXT_CURSOR_POS` (type 2, len 6) matching Rust `cursor_pos_packet`. */
function makeCursorPosPacket(
  pos: { display: number; x: number; y: number; inside: boolean },
  opts: { visible?: boolean; inFrame?: boolean } = {},
): Uint8Array {
  const pkt = new Uint8Array(32);
  const dv = new DataView(pkt.buffer);
  dv.setUint8(0, media.CURSOR);
  const visible = opts.visible ?? true;
  const inFrame = opts.inFrame ?? false;
  dv.setUint8(1, (visible ? 1 : 0) | (inFrame ? 8 : 0) | 16);
  dv.setUint8(2, 0);
  dv.setUint8(3, 32);
  // TLV: type=2 (EXT_CURSOR_POS), len=6, display, inside, x u16 LE, y u16 LE
  dv.setUint8(24, 2);
  dv.setUint8(25, 6);
  dv.setUint8(26, pos.display);
  dv.setUint8(27, pos.inside ? 1 : 0);
  dv.setUint16(28, pos.x, true);
  dv.setUint16(30, pos.y, true);
  return pkt;
}

/** Build a 24-byte shape-only `media.CURSOR` packet matching Rust `cursor_packet`. */
function makeCursorShapePacket(
  slot: number,
  w: number,
  h: number,
  hx: number,
  hy: number,
  visible = true,
): Uint8Array {
  const rgbaLen = w * h * 4;
  const pkt = new Uint8Array(media.HEADER_LEN + rgbaLen);
  const dv = new DataView(pkt.buffer);
  dv.setUint8(0, media.CURSOR);
  dv.setUint8(1, (visible ? 1 : 0) | 2);
  dv.setUint8(2, slot);
  dv.setUint8(3, media.HEADER_LEN);
  dv.setUint16(8, w, true);
  dv.setUint16(10, h, true);
  dv.setUint16(12, hx, true);
  dv.setUint16(14, hy, true);
  pkt.fill(255, media.HEADER_LEN);
  return pkt;
}

function fakeElement(tag: string) {
  const el: any = {
    tagName: tag.toUpperCase(),
    className: "",
    style: {} as Record<string, string>,
    children: [] as any[],
    parentElement: null as any,
    removed: false,
    appendChild(child: any) {
      child.parentElement = el;
      el.children.push(child);
      return child;
    },
    remove() {
      el.removed = true;
      if (el.parentElement) {
        el.parentElement.children = el.parentElement.children.filter((c: any) => c !== el);
        el.parentElement = null;
      }
    },
    getBoundingClientRect() {
      const px = (v: string | undefined) => parseFloat(v ?? "0") || 0;
      return {
        left: px(el.style.left),
        top: px(el.style.top),
        width: px(el.style.width),
        height: px(el.style.height),
      };
    },
    getContext() {
      return {
        imageSmoothingQuality: "high",
        putImageData() {},
        drawImage() {},
      };
    },
    toDataURL() {
      return `data:image/png;base64,${el.width}x${el.height}`;
    },
  };
  return el;
}

function overlayHarness(
  opts: {
    hash?: string;
    metaIpad?: boolean;
    apiKind?: "desktop" | "web";
    ipadWeb?: boolean;
    nowMs?: () => number;
  } = {},
) {
  const source = fs
    .readFileSync(new URL("../src/lib/session.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js =
    stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") +
    "\nglobalThis.RemoteSession = RemoteSession;\nglobalThis.isIpadDisplayMode = isIpadDisplayMode;";
  let now = 1000;
  const nowMs = opts.nowMs ?? (() => now);
  const calls: any[] = [];
  const storeState: any = { enhance: "off", decoders: ["h264"], chroma444Decoder: false, localCursor: true };
  const locationObj = { hash: opts.hash ?? "" };
  const docObj: any = {
    createElement: (tag: string) => fakeElement(tag),
    querySelector: (sel: string) =>
      opts.metaIpad && sel.includes("airhand-ipad-display") ? { content: "1" } : null,
  };
  const sandbox: any = {
    console,
    performance: { now: () => nowMs() },
    URLSearchParams,
    OffscreenCanvas: class {
      width: number;
      height: number;
      constructor(w: number, h: number) {
        this.width = w;
        this.height = h;
      }
      getContext() {
        return { putImageData() {} };
      }
    },
    ImageData: class {
      data: Uint8ClampedArray;
      width: number;
      height: number;
      constructor(data: Uint8ClampedArray, w: number, h: number) {
        this.data = data;
        this.width = w;
        this.height = h;
      }
    },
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
    OS: "mac",
    devicePixelRatio: 1,
    document: docObj,
    location: locationObj,
    codecUsable: () => true,
    bestCodec: () => "h264",
    store: {
      get: () => storeState,
      setDecoders: (d: any) => {
        storeState.decoders = d;
      },
      setChroma444Decoder: (ok: boolean) => {
        storeState.chroma444Decoder = ok;
      },
    },
    MAX_PADS: 4,
    gamepads: { claim() {}, release() {}, resync() {}, rumble() {} },
    toProblem: (e: any) => e,
    isIpadWebClient: () => Boolean(opts.ipadWeb),
    api: {
      ...(opts.apiKind ? { kind: opts.apiKind } : {}),
      connect: () => new Promise(() => {}),
      command: async (c: any) => {
        calls.push(c);
      },
    },
    window: { setTimeout: () => 1 },
  };
  vm.runInNewContext(js, sandbox);

  const screen = fakeElement("div");
  const c0 = fakeElement("canvas");
  c0.style.left = "0px";
  c0.style.top = "0px";
  c0.style.width = "1080px";
  c0.style.height = "810px";
  screen.appendChild(c0);

  const session = Object.create(sandbox.RemoteSession.prototype);
  Object.assign(session, {
    attempt: new ConnectionAttempt(),
    disposed: false,
    sid: 7,
    state: "live",
    kind: "desktop",
    application: false,
    settings: { fps: 60, bitrateKbps: 25000, maxShort: 0, adaptive: true, codec: "h265" },
    mainVideo: "active",
    videoMode: "active",
    videoReady: true,
    renegotiating: false,
    lastSentSettings: null,
    sentView: null,
    viewAt: -Infinity,
    viewport: { w: 1080, h: 810 },
    displays: [
      { index: 0, name: "Main", x: 0, y: 0, width: 3840, height: 2160, primary: true },
      { index: 1, name: "Display 2", x: -1080, y: 135, width: 2160, height: 1620, primary: false },
    ],
    currentDisplay: 1,
    shown: [1],
    maxStreams: 4,
    allDisplays: false,
    wantName: "Display 2",
    sentLayouts: [],
    canvases: [c0],
    canvasHome: [null],
    canvasDisplay: [1],
    canvasRects: [{ left: 0, top: 0, width: 1080, height: 810 }],
    screen,
    popouts: new Map(),
    opening: new Map(),
    cursorCss: new WeakMap(),
    cursorSlots: new Map(),
    cursorRaw: null,
    cursorVisible: true,
    cursorInFrame: false,
    hostCursorPos: false,
    remoteCursorEl: null,
    remoteCursorPos: null,
    remoteCursorStyleKey: "",
    localPointerSuppressed: false,
    localPointerUntil: -Infinity,
    localPointerCoord: null,
    view: { setSync() {}, setAudio() {}, setLayout() {}, dispose() {}, addCanvas() {}, requestKeyframe() {} },
    frames: [{ w: 2160, h: 1620 }],
    input: {
      mode: "auto",
      relative: false,
      reset() {},
      setMode(m: string) {
        this.mode = m;
      },
      setRemoteCursorHidden() {},
    },
    emit() {},
    syncAudio() {},
    syncMic() {},
    syncGamepads() {},
    applySyncState() {},
    updateView() {},
    layout() {},
    refreshUnlockSecretState: async () => {},
    startStatusPolling() {},
    stopStatusPolling() {},
    armRevealFallback() {},
    syncLockOnDisconnect() {},
    cancelFileTransfer() {},
  });

  return {
    session,
    screen,
    calls,
    locationObj,
    setNow: (ms: number) => {
      now = ms;
    },
  };
}

test("media.cursorHeader preserves backward compatibility and decodes EXT_CURSOR_POS TLV", () => {
  // Shape-only 24-byte packet omits `pos` property completely
  const shapePkt = makeCursorShapePacket(3, 2, 1, 1, 0, true);
  const shapeDv = new DataView(shapePkt.buffer);
  const shapeHdr = media.cursorHeader(shapeDv);
  assert.equal("pos" in shapeHdr, false);
  assert.deepEqual(shapeHdr, {
    visible: true,
    inFrame: false,
    slot: 3,
    shape: { width: 2, height: 1, hotX: 1, hotY: 0 },
    cached: false,
  });

  // 32-byte position packet decodes display/x/y/inside + empty payload
  const posPkt = makeCursorPosPacket({ display: 1, x: 32768, y: 16384, inside: true });
  const posDv = new DataView(posPkt.buffer);
  assert.equal(media.kind(posDv), media.CURSOR);
  assert.equal(media.headerLen(posDv), 32);
  assert.equal(media.payload(posPkt, posDv).byteLength, 0);
  assert.deepEqual(media.cursorHeader(posDv), {
    visible: true,
    inFrame: false,
    slot: 0,
    shape: null,
    cached: false,
    pos: { display: 1, x: 32768, y: 16384, inside: true },
  });

  // Unknown TLV ahead of EXT_CURSOR_POS is skipped cleanly
  const extPkt = new Uint8Array(36);
  const extDv = new DataView(extPkt.buffer);
  extDv.setUint8(0, media.CURSOR);
  extDv.setUint8(1, 1 | 16);
  extDv.setUint8(3, 36);
  // Unknown TLV: type=99, len=2, [0xaa, 0xbb]
  extDv.setUint8(24, 99);
  extDv.setUint8(25, 2);
  extDv.setUint8(26, 0xaa);
  extDv.setUint8(27, 0xbb);
  // EXT_CURSOR_POS: type=2, len=6
  extDv.setUint8(28, 2);
  extDv.setUint8(29, 6);
  extDv.setUint8(30, 2);
  extDv.setUint8(31, 0);
  extDv.setUint16(32, 100, true);
  extDv.setUint16(34, 200, true);
  assert.deepEqual(media.cursorHeader(extDv).pos, { display: 2, x: 100, y: 200, inside: false });
});

test("GPU cursor overlay renders translate3d with default arrow fallback, hotspot offset, and hides on leave/game/hidden", () => {
  const { session, screen } = overlayHarness({ hash: "#ipad=1" });
  session.hostCursorPos = true;

  // Center of display 1 (1080x810 CSS px) with default arrow (hotspot 2, 2)
  session.onCursor(makeCursorPosPacket({ display: 1, x: 32768, y: 32768, inside: true }));
  const el = screen.children.find((c: any) => c.className === "airhand-remote-cursor");
  assert.ok(el, "overlay element should be appended to screen");
  assert.equal(el.style.position, "absolute");
  assert.equal(el.style.pointerEvents, "none");
  assert.equal(el.style.zIndex, "20");
  assert.equal(el.style.willChange, "transform");
  assert.equal(el.style.display, "block");
  assert.equal(el.style.width, "20px");
  assert.equal(el.style.height, "24px");
  assert.ok(el.style.backgroundImage.startsWith('url("data:image/svg+xml'));
  const expectedPx = (32768 / 65535) * 1080 - 2;
  const expectedPy = (32768 / 65535) * 810 - 2;
  assert.equal(el.style.transform, `translate3d(${expectedPx}px, ${expectedPy}px, 0)`);

  // Host sends a Retina 2x cursor shape (32x32, hotspot 8, 6); streamScale = 1080 / 2160 = 0.5 -> 16x16, hotspot (4, 3)
  session.onCursor(makeCursorShapePacket(1, 32, 32, 8, 6, true));
  assert.equal(el.style.width, "16px");
  assert.equal(el.style.height, "16px");
  assert.equal(el.style.backgroundImage, "url(data:image/png;base64,16x16)");
  const expectedScaledPx = (32768 / 65535) * 1080 - 4;
  const expectedScaledPy = (32768 / 65535) * 810 - 3;
  assert.equal(el.style.transform, `translate3d(${expectedScaledPx}px, ${expectedScaledPy}px, 0)`);

  // Cursor leaves virtual display back onto Mac main display -> inside=false hides overlay cleanly
  session.onCursor(makeCursorPosPacket({ display: 1, x: 32768, y: 32768, inside: false }));
  assert.equal(el.style.display, "none");

  // Re-enter -> shows again
  session.onCursor(makeCursorPosPacket({ display: 1, x: 0, y: 65535, inside: true }));
  assert.equal(el.style.display, "block");
  assert.equal(el.style.transform, "translate3d(-4px, 807px, 0)");

  // Host hides cursor (e.g. typing / fullscreen video) -> hides overlay
  session.onCursor(makeCursorPosPacket({ display: 1, x: 0, y: 65535, inside: true }, { visible: false }));
  assert.equal(el.style.display, "none");

  // Restoring visibility re-shows; entering game mode hides overlay
  session.onCursor(makeCursorPosPacket({ display: 1, x: 0, y: 65535, inside: true }, { visible: true }));
  assert.equal(el.style.display, "block");
  session.input.mode = "game";
  session.applyCursor();
  assert.equal(el.style.display, "none");
});

test("GPU cursor overlay maps multi-display streams and suppresses local iPad pointer echoes", () => {
  const { session, screen, setNow } = overlayHarness({ hash: "#ipad=1" });
  session.hostCursorPos = true;
  // Multi-display layout: stream 0 = display 1 at (0,0,1080,810), stream 1 = display 0 at (1080,0,960,540)
  const c1 = fakeElement("canvas");
  c1.style.left = "1080px";
  c1.style.top = "0px";
  c1.style.width = "960px";
  c1.style.height = "540px";
  screen.appendChild(c1);
  session.canvases.push(c1);
  session.canvasHome.push(null);
  session.shown = [1, 0];
  session.canvasRects = [
    { left: 0, top: 0, width: 1080, height: 810 },
    { left: 1080, top: 0, width: 960, height: 540 },
  ];

  // Cursor on display 0 (mapped to stream 1 with left=1080px); verify zero getBoundingClientRect reflows on 120Hz path
  let reflowReads = 0;
  for (const canvas of session.canvases) {
    const orig = canvas.getBoundingClientRect.bind(canvas);
    canvas.getBoundingClientRect = () => {
      reflowReads += 1;
      return orig();
    };
  }
  session.onCursor(makeCursorPosPacket({ display: 0, x: 0, y: 0, inside: true }));
  const el = screen.children.find((c: any) => c.className === "airhand-remote-cursor");
  assert.equal(el.style.display, "block");
  assert.equal(el.style.transform, "translate3d(1078px, -2px, 0)");
  assert.equal(reflowReads, 0);

  // Local iPad touch/stylus/mouse activity on stream 0 (display 1) hides overlay immediately
  setNow(2000);
  session.noteLocalPointerActivity([{ type: "touch", id: 1, phase: "down", x: 0.5, y: 0.5 }]);
  assert.equal(el.style.display, "none");

  // Same-display fast-sweep echo (even >2% behind current local pointer over 25ms RTT) stays suppressed within 220ms
  setNow(2016);
  session.noteLocalPointerActivity([{ type: "stylus", phase: "move", x: 0.25, y: 0.25, stream: 0 }]);
  setNow(2025);
  session.onCursor(makeCursorPosPacket({ display: 1, x: Math.round(0.20 * 65535), y: Math.round(0.25 * 65535), inside: true }));
  assert.equal(el.style.display, "none");
  setNow(2100);
  session.onCursor(makeCursorPosPacket({ display: 1, x: 10000, y: 10000, inside: true }));
  assert.equal(el.style.display, "none");

  // Cross-display host cursor move (display 0 while local pointer was on display 1) unsuppresses immediately within 220ms
  setNow(2120);
  session.onCursor(makeCursorPosPacket({ display: 0, x: 0, y: 0, inside: true }));
  assert.equal(el.style.display, "block");
  assert.equal(el.style.transform, "translate3d(1078px, -2px, 0)");

  // Local pointer suppresses again; after 220ms window expires, same-display host move unsuppresses cleanly
  setNow(3000);
  session.noteLocalPointerActivity([{ type: "mouseMove", x: 0.2, y: 0.2, stream: 0 }]);
  assert.equal(el.style.display, "none");
  setNow(3250);
  session.onCursor(makeCursorPosPacket({ display: 1, x: 13107, y: 13107, inside: true }));
  assert.equal(el.style.display, "block");
  assert.equal(reflowReads, 0);
});

test("effectiveSettings smart drawCursor fallback in iPad mode (#ipad=1 and meta tag)", () => {
  // 1. Regular desktop mode: drawCursor stays omitted unless game mode
  const desktop = overlayHarness({ hash: "" });
  assert.equal(desktop.session.effectiveSettings().drawCursor, undefined);

  // 2. iPad mode via #ipad=1: before hello confirms cursorPos, drawCursor=true for old hosts
  const ipadHash = overlayHarness({ hash: "#ipad=1&token=abc" });
  assert.equal(ipadHash.session.effectiveSettings().drawCursor, true);

  // Old host hello without cursorPos keeps drawCursor=true
  ipadHash.session.onEvent({
    type: "hello",
    hostname: "OldMac",
    os: "macOS",
    version: "0.5.1",
    displays: ipadHash.session.displays,
    current: 1,
    shown: [1],
    maxStreams: 4,
    codecs: ["h264", "h265"],
    platform: "mac",
    touch: false,
    actions: [],
  });
  assert.equal(ipadHash.session.hostCursorPos, false);
  assert.equal(ipadHash.session.effectiveSettings().drawCursor, true);

  // New v0.5.2 host hello confirms cursorPos=true -> drawCursor turns off and pushes updated settings
  ipadHash.session.onEvent({
    type: "hello",
    hostname: "NewMac",
    os: "macOS",
    version: "0.5.2",
    displays: ipadHash.session.displays,
    current: 1,
    shown: [1],
    maxStreams: 4,
    codecs: ["h264", "h265"],
    platform: "mac",
    touch: false,
    actions: [],
    cursorPos: true,
  });
  assert.equal(ipadHash.session.hostCursorPos, true);
  assert.equal(ipadHash.session.effectiveSettings().drawCursor, undefined);
  const settingsCalls = ipadHash.calls.filter((c) => c.cmd === "settings");
  assert.ok(settingsCalls.length >= 1, "confirming cursorPos should push settings turning off drawCursor");
  assert.equal(settingsCalls.at(-1).settings.drawCursor, undefined);

  // 3. iPad mode via <meta name="airhand-ipad-display" content="1"> (bare :18443/ URL)
  const ipadMeta = overlayHarness({ hash: "", metaIpad: true });
  assert.equal(ipadMeta.session.effectiveSettings().drawCursor, true);
  // Receiving a live CursorPos packet also confirms hostCursorPos and turns off drawCursor
  ipadMeta.session.onCursor(makeCursorPosPacket({ display: 1, x: 1000, y: 1000, inside: true }));
  assert.equal(ipadMeta.session.hostCursorPos, true);
  assert.equal(ipadMeta.session.effectiveSettings().drawCursor, undefined);

  // 4. Standalone airhand-web opened from iPad Safari (no #ipad=1 and no meta tag) also enables smart cursor/stylus mode
  const ipadStandaloneWeb = overlayHarness({ hash: "", metaIpad: false, apiKind: "web", ipadWeb: true });
  assert.equal(ipadStandaloneWeb.session.effectiveSettings().drawCursor, true);
  ipadStandaloneWeb.session.onCursor(makeCursorPosPacket({ display: 1, x: 500, y: 500, inside: true }));
  assert.equal(ipadStandaloneWeb.session.hostCursorPos, true);
  assert.equal(ipadStandaloneWeb.session.effectiveSettings().drawCursor, undefined);

  // MacBook opening standalone airhand-web (ipadWeb: false) keeps drawCursor omitted
  const macStandaloneWeb = overlayHarness({ hash: "", metaIpad: false, apiKind: "web", ipadWeb: false });
  assert.equal(macStandaloneWeb.session.effectiveSettings().drawCursor, undefined);
});
