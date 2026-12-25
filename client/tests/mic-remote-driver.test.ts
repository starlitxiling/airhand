import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import { bestCodec, codecUsable } from "../src/lib/codec.ts";
import { ConnectionAttempt } from "../src/lib/connection-attempt.ts";
import { isUnicastMac, normalizeMac } from "../src/lib/devices.ts";
import { renderPlan } from "../src/lib/enhance.ts";
import { download as downloadFiles } from "../src/lib/files.ts";
import { fitSize, stricter, viewMaxShort } from "../src/lib/fit.ts";
import { getLang, setLang, t } from "../src/lib/i18n.ts";
import { RemoteInput } from "../src/lib/input.ts";
import * as media from "../src/lib/media.ts";
import { applyMicCaptureCompleted } from "../src/lib/mic-logic.ts";
import {
  decideStreamCanvasReplacement,
  hitTest,
  layoutTiles,
  placeDisplays,
} from "../src/lib/screens.ts";
import {
  buildAppDisplayInfo,
  isStandaloneMacApp,
  isValidApplicationHello,
  resolveApplicationEvent,
  resolveApplicationHandoff,
  resolvePreferredAppAction,
} from "../src/lib/session-app.ts";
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
import { recordQuickApp } from "../src/lib/workspaces.ts";

function buildSessionSandbox() {
  const sessionSrc = fs
    .readFileSync(new URL("../src/lib/session.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const viewSrc = fs.readFileSync(new URL("../src/components/SessionView.tsx", import.meta.url), "utf8");
  const fnStart = viewSrc.indexOf("function micProblem(");
  const fnEnd = viewSrc.indexOf("/** Isolated mic popover content:");
  assert.ok(fnStart > 0 && fnEnd > fnStart, "unable to locate micHint helpers in SessionView.tsx");
  const viewFnsJs = stripTypeScriptTypes(viewSrc.slice(fnStart, fnEnd));

  const js =
    stripTypeScriptTypes(sessionSrc).replace(/\bexport\s+/g, "") +
    "\n" +
    viewFnsJs +
    "\nglobalThis.RemoteSession = RemoteSession;" +
    "\nglobalThis.micHint = micHint;" +
    "\nglobalThis.micProblem = micProblem;" +
    "\nglobalThis.macMicDriverNeedsWarning = macMicDriverNeedsWarning;" +
    "\nglobalThis.macMicDriverView = macMicDriverView;";

  const calls: unknown[] = [];
  const capture: string[] = [];
  const sandbox: Record<string, unknown> = {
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
    OS: "mac",
    devicePixelRatio: 2,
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
    t,
    codecUsable,
    bestCodec,
    store: {
      get: () => ({ enhance: "off", decoders: ["h264"], chroma444Decoder: false }),
      setDecoders: () => {},
      setChroma444Decoder: () => {},
    },
    MAX_PADS: 4,
    gamepads: {
      claim: () => {},
      release: () => {},
      resync: () => {},
      rumble: () => {},
    },
    toProblem: (e: unknown) => e,
    api: {
      connect: () => new Promise(() => {}),
      command: async (c: Record<string, unknown>) => {
        calls.push(c);
      },
    },
    window: { setTimeout: () => 1 },
  };
  vm.runInNewContext(js, sandbox);

  const session: any = Object.create((sandbox.RemoteSession as any).prototype);
  Object.assign(session, {
    attempt: new ConnectionAttempt(),
    disposed: false,
    sid: 12,
    state: "live",
    kind: "desktop",
    settings: {},
    hostPlatform: "mac",
    foreground: true,
    viewOnly: false,
    micState: null,
    micDetail: null,
    micDriverState: null,
    canInstallMicDriver: false,
    micDriverError: null,
    micDriverBusy: false,
    micEnabled: false,
    micError: null,
    micDeviceId: "",
    micActiveDeviceId: null,
    micActiveLabel: null,
    micFallbackNotice: false,
    micOn: false,
    micCapturing: false,
    micCapturingReady: false,
    micStartGen: 0,
    micLevelListeners: new Set(),
    popouts: new Map(),
    opening: new Map(),
    listeners: new Set(),
    version: 0,
    mic: {
      start: async () => {
        capture.push("start");
        return { deviceId: "builtin", label: "MacBook Pro Mic", fellBackToDefault: false };
      },
      stop: () => capture.push("stop"),
    },
  });
  return {
    session,
    calls,
    capture,
    micHint: sandbox.micHint as (s: any) => string,
    macMicDriverNeedsWarning: sandbox.macMicDriverNeedsWarning as (s: any) => boolean,
    macMicDriverView: sandbox.macMicDriverView as (s: any) => {
      state: "ready" | "outdated" | "pending_reload" | "not_installed";
      title: string;
      badgeText: string;
      badgeTone: "ready" | "warn" | "muted";
      note: string | null;
      errText: string | null;
      actionLabel: string | null;
      actionTitle: string | null;
      working: boolean;
      disabled: boolean;
    } | null,
  };
}

test("macOS micHint, unified driver section view, and warning dot cover ready/outdated/pending_reload/not_installed/viewOnly", () => {
  const prevLang = getLang();
  setLang("zh");
  try {
    const { session: s, micHint, macMicDriverNeedsWarning, macMicDriverView } = buildSessionSandbox();

    // Before first mic event (driverState === null): no driver section, no warning dot.
    assert.equal(macMicDriverView(s), null);
    assert.equal(macMicDriverNeedsWarning(s), false);

    // Outdated v1.0.0 driver running on CATap fallback: must NOT show liveAuto/readyAuto, MUST show warning dot + "升级并启用".
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "outdated",
      canInstallDriver: true,
    });
    assert.equal(s.micDriverState, "outdated");
    assert.equal(s.canInstallMicDriver, true);
    assert.equal(macMicDriverNeedsWarning(s), true);
    assert.ok(
      micHint(s).includes("选 Airhand Microphone 作为录音设备"),
      `outdated CATap fallback must not claim auto-switch: ${micHint(s)}`,
    );
    assert.ok(!micHint(s).includes("自动将对方默认输入切到"));
    const outdatedZh = macMicDriverView(s);
    assert.ok(outdatedZh);
    assert.equal(outdatedZh.title, "虚拟麦克风驱动");
    assert.equal(outdatedZh.badgeText, "需升级");
    assert.equal(outdatedZh.badgeTone, "warn");
    assert.ok(outdatedZh.note && outdatedZh.note.length > 0);
    assert.equal(outdatedZh.actionLabel, "升级并启用");
    assert.equal(outdatedZh.disabled, false);

    // View-only mode suppresses action button while keeping status badge & explanation.
    s.viewOnly = true;
    assert.equal(macMicDriverView(s)?.actionLabel, null);
    s.viewOnly = false;

    // Live audio on CATap fallback (not_installed): warning dot ON, muted badge "未安装", "安装并启用" when installable.
    s.micCapturingReady = true;
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "not_installed",
      canInstallDriver: true,
    });
    assert.equal(macMicDriverNeedsWarning(s), true);
    assert.ok(
      micHint(s).includes("请在对方的程序里选择 Airhand Microphone 录音"),
      `not_installed live hint must be truthful: ${micHint(s)}`,
    );
    assert.ok(!micHint(s).includes("已尝试自动切到"));
    const missingZh = macMicDriverView(s);
    assert.ok(missingZh);
    assert.equal(missingZh.badgeText, "未安装");
    assert.equal(missingZh.badgeTone, "muted");
    assert.ok(missingZh.note && missingZh.note.length > 0);
    assert.equal(missingZh.actionLabel, "安装并启用");

    // Unsigned dev host (canInstallDriver: false, not_installed): badge & note shown, action button hidden.
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "not_installed",
      canInstallDriver: false,
    });
    assert.equal(macMicDriverNeedsWarning(s), true);
    assert.equal(macMicDriverView(s)?.actionLabel, null);

    // Pending reload (even when canInstallDriver is false): warning dot ON, amber badge "待启用", button "立即启用".
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "pending_reload",
      canInstallDriver: false,
    });
    assert.equal(macMicDriverNeedsWarning(s), true);
    assert.ok(!micHint(s).includes("已尝试自动切到"));
    const pendingZh = macMicDriverView(s);
    assert.ok(pendingZh);
    assert.equal(pendingZh.badgeText, "待启用");
    assert.equal(pendingZh.badgeTone, "warn");
    assert.equal(pendingZh.actionLabel, "立即启用");
    s.viewOnly = true;
    assert.equal(macMicDriverView(s)?.actionLabel, null);
    s.viewOnly = false;

    // English labels check across outdated / not_installed / pending_reload / busy / ready.
    setLang("en");
    assert.equal(macMicDriverView(s)?.title, "Virtual Mic Driver");
    assert.equal(macMicDriverView(s)?.badgeText, "Pending");
    assert.equal(macMicDriverView(s)?.actionLabel, "Enable Now");

    s.onEvent({ type: "mic", state: "ready", detail: null, driverState: "outdated", canInstallDriver: true });
    assert.equal(macMicDriverView(s)?.badgeText, "Update");
    assert.equal(macMicDriverView(s)?.actionLabel, "Upgrade & Enable");

    s.onEvent({ type: "mic", state: "ready", detail: null, driverState: "not_installed", canInstallDriver: true });
    assert.equal(macMicDriverView(s)?.badgeText, "Not Installed");
    assert.equal(macMicDriverView(s)?.actionLabel, "Install & Enable");

    // Upgraded to v1.0.1 ready: warning dot OFF, compact single-line header ONLY (no note, no error, no button).
    setLang("zh");
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "ready",
      canInstallDriver: true,
    });
    assert.equal(macMicDriverNeedsWarning(s), false);
    assert.ok(
      micHint(s).includes("已尝试自动切到 Airhand Microphone"),
      `ready HAL driver should advertise auto-switch: ${micHint(s)}`,
    );
    const readyZh = macMicDriverView(s);
    assert.deepEqual(JSON.parse(JSON.stringify(readyZh)), {
      state: "ready",
      title: "虚拟麦克风驱动",
      badgeText: "已就绪",
      badgeTone: "ready",
      note: null,
      errText: null,
      actionLabel: null,
      actionTitle: null,
      working: false,
      disabled: false,
    });
    setLang("en");
    assert.equal(macMicDriverView(s)?.badgeText, "Ready");
    assert.equal(macMicDriverView(s)?.note, null);
    assert.equal(macMicDriverView(s)?.actionLabel, null);

    // Windows continues to advertise auto-switch without macOS HAL driver section.
    setLang("zh");
    s.hostPlatform = "windows";
    s.onEvent({ type: "mic", state: "ready", detail: null });
    assert.equal(s.micDriverState, null);
    assert.equal(macMicDriverNeedsWarning(s), false);
    assert.equal(macMicDriverView(s), null);
    assert.ok(micHint(s).includes("已尝试自动切到 Steam Streaming Microphone"));
  } finally {
    setLang(prevLang);
  }
});

test("legacy duplicate macOS driver UI is removed from AppMenu, tray, and styles", () => {
  const appMenuSrc = fs.readFileSync(new URL("../src/components/AppMenu.tsx", import.meta.url), "utf8");
  assert.ok(!appMenuSrc.includes("MacMicDriverCard"), "AppMenu must no longer expose MacMicDriverCard");
  assert.ok(!appMenuSrc.includes("am-driver-card"), "AppMenu must not render legacy .am-driver-card");
  assert.ok(!appMenuSrc.includes("macMicDriverStatus"), "AppMenu must not call local macMicDriverStatus");

  const stylesSrc = fs.readFileSync(new URL("../src/styles.css", import.meta.url), "utf8");
  assert.ok(!stylesSrc.includes(".am-driver-card"), "styles.css must drop unused .am-driver-* rules");
  assert.ok(!stylesSrc.includes("#d97706") && !stylesSrc.includes("#b45309"), "styles.css must not use bright orange driver gradient");

  const traySrc = fs.readFileSync(new URL("../src-tauri/src/tray.rs", import.meta.url), "utf8");
  assert.ok(!traySrc.includes("tray_hint"), "tray.rs must not render legacy mac_driver::tray_hint items");
  assert.ok(!traySrc.includes("upgrade_mac_mic_driver"), "tray.rs must not expose upgrade_mac_mic_driver");
});

test("setupRemoteMicDriver seamlessly pauses active capture during upgrade and resumes on v1.0.1 ready or fallback", async () => {
  const prevLang = getLang();
  setLang("zh");
  try {
    const { session: s, calls, capture, micHint, macMicDriverView } = buildSessionSandbox();
    const settle = () => new Promise((r) => setTimeout(r, 0));

    // User opens mic while remote Mac has outdated v1.0.0 driver (CATap active).
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "outdated",
      canInstallDriver: true,
    });
    s.setMicEnabled(true);
    await settle();
    assert.equal(s.micLive, true);
    assert.deepEqual(capture, ["start"]);

    // Guards: viewOnly blocks setupRemoteMicDriver.
    s.viewOnly = true;
    s.setupRemoteMicDriver();
    assert.equal(calls.filter((c: any) => c.cmd === "setupMicDriver").length, 0);
    s.viewOnly = false;

    // 1-click upgrade WITHOUT manually turning off microphone:
    s.setupRemoteMicDriver();
    assert.equal(s.micDriverBusy, true);
    assert.equal(macMicDriverView(s)?.actionLabel, "正在对方电脑处理…");
    assert.equal(macMicDriverView(s)?.working, true);
    assert.equal(macMicDriverView(s)?.disabled, true);
    setLang("en");
    assert.equal(macMicDriverView(s)?.actionLabel, "Applying on remote Mac…");
    setLang("zh");
    // Duplicate click while busy is ignored.
    s.setupRemoteMicDriver();
    assert.deepEqual(
      JSON.parse(JSON.stringify(calls.filter((c: any) => c.cmd === "setupMicDriver"))),
      [{ cmd: "setupMicDriver", sid: 12 }],
    );

    // Host drops CATap lease and emits preparing -> local capture pauses cleanly while micOn stays true.
    s.onEvent({
      type: "mic",
      state: "preparing",
      detail: null,
      driverState: "outdated",
      canInstallDriver: true,
    });
    assert.equal(s.micCapturing, false);
    assert.deepEqual(capture, ["start", "stop"]);

    // Case A: User cancels macOS admin dialog -> host emits setupFailed("cancelled") then immediately reopens CATap.
    s.onEvent({
      type: "mic",
      state: "setupFailed",
      detail: "cancelled",
      driverState: "outdated",
      canInstallDriver: true,
    });
    assert.equal(s.micDriverBusy, false);
    assert.equal(s.micDriverError, "cancelled");
    assert.ok(micHint(s).includes("已取消对方电脑的驱动授权"));
    assert.ok(!micHint(s).includes("Steam"));
    assert.equal(macMicDriverView(s)?.errText, null);

    // Host automatically restores CATap ready -> local capture resumes immediately, error stays recorded until retry/ready.
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "outdated",
      canInstallDriver: true,
    });
    await settle();
    assert.equal(s.micLive, true);
    assert.equal(s.micDriverError, "cancelled");
    assert.ok(macMicDriverView(s)?.errText?.includes("已取消对方电脑的驱动授权"));
    assert.deepEqual(capture, ["start", "stop", "start"]);

    // Case B: User clicks upgrade again and approves -> host reloads v1.0.1 and reopens HAL ready!
    s.setupRemoteMicDriver();
    assert.equal(s.micDriverError, null);
    assert.equal(macMicDriverView(s)?.errText, null);
    s.onEvent({
      type: "mic",
      state: "preparing",
      detail: null,
      driverState: "outdated",
      canInstallDriver: true,
    });
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "ready",
      canInstallDriver: true,
    });
    await settle();
    assert.equal(s.micDriverBusy, false);
    assert.equal(s.micDriverState, "ready");
    assert.equal(s.micDriverError, null);
    assert.equal(macMicDriverView(s)?.badgeText, "已就绪");
    assert.equal(macMicDriverView(s)?.actionLabel, null);
    assert.equal(s.micLive, true);
    assert.deepEqual(capture, ["start", "stop", "start", "stop", "start"]);
  } finally {
    setLang(prevLang);
  }
});
