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
    "\nglobalThis.macMicDriverNeedsWarning = macMicDriverNeedsWarning;";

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
  };
}

test("macOS micHint & warning dot never falsely claim auto-switch unless micDriverState === 'ready'", () => {
  const prevLang = getLang();
  setLang("zh");
  try {
    const { session: s, micHint, macMicDriverNeedsWarning } = buildSessionSandbox();

    // Outdated v1.0.0 driver running on CATap fallback: must NOT show liveAuto/readyAuto, MUST show warning dot.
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

    // Live audio on CATap fallback (not_installed): truthful manual-selection hint, no warning dot.
    s.micCapturingReady = true;
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "not_installed",
      canInstallDriver: true,
    });
    assert.equal(macMicDriverNeedsWarning(s), false);
    assert.ok(
      micHint(s).includes("请在对方的程序里选择 Airhand Microphone 录音"),
      `not_installed live hint must be truthful: ${micHint(s)}`,
    );
    assert.ok(!micHint(s).includes("已尝试自动切到"));

    // Pending reload: warning dot ON, manual-selection hint.
    s.onEvent({
      type: "mic",
      state: "ready",
      detail: null,
      driverState: "pending_reload",
      canInstallDriver: false,
    });
    assert.equal(macMicDriverNeedsWarning(s), true);
    assert.ok(!micHint(s).includes("已尝试自动切到"));

    // Upgraded to v1.0.1 ready: warning dot OFF, auto-switch hint enabled!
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

    // Windows continues to advertise auto-switch without macOS HAL metadata.
    s.hostPlatform = "windows";
    s.onEvent({ type: "mic", state: "ready", detail: null });
    assert.equal(s.micDriverState, null);
    assert.equal(macMicDriverNeedsWarning(s), false);
    assert.ok(micHint(s).includes("已尝试自动切到 Steam Streaming Microphone"));
  } finally {
    setLang(prevLang);
  }
});

test("setupRemoteMicDriver seamlessly pauses active capture during upgrade and resumes on v1.0.1 ready or fallback", async () => {
  const prevLang = getLang();
  setLang("zh");
  try {
    const { session: s, calls, capture, micHint } = buildSessionSandbox();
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
    assert.deepEqual(capture, ["start", "stop", "start"]);

    // Case B: User clicks upgrade again and approves -> host reloads v1.0.1 and reopens HAL ready!
    s.setupRemoteMicDriver();
    assert.equal(s.micDriverError, null);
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
    assert.equal(s.micLive, true);
    assert.deepEqual(capture, ["start", "stop", "start", "stop", "start"]);
  } finally {
    setLang(prevLang);
  }
});
