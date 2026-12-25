// Pure, zero-DOM remote-application window lifecycle, popout handoff, console auto-collapse,
// and application lock-check gating helpers shared by session.ts, popout.ts, and unit tests.
import type { AppWindow, ApplicationState, DisplayInfo, Platform, SessionEvent } from "./api";
import { applicationHandoff } from "./visibility.ts";
import { matchPreferredAppWindow } from "./workspaces.ts";

const MAX_APP_STREAMS = 4;

interface ApplicationEventState {
  appWindow: AppWindow | null;
  appFirstSeq?: number;
  activeWindows?: readonly AppWindow[];
  appFirstSeqs?: readonly (number | undefined)[];
  appState: ApplicationState | null;
  supportsDedicated: boolean;
  dedicated: boolean;
  unlockLatched: boolean;
  unlockBusy: boolean;
}

interface ApplicationEventContext {
  hostPlatform: Platform | null;
  isDesktopApi: boolean;
  hasCheckLockApi: boolean;
}

type ApplicationEventOutcome =
  | {
      kind: "ignore";
      supportsDedicated: boolean;
      dedicated: boolean;
    }
  | {
      kind: "update";
      supportsDedicated: boolean;
      dedicated: boolean;
      window: AppWindow;
      windows: AppWindow[];
      appState: "active" | "inactive" | "minimized";
      replaceCanvas: boolean;
      firstSeq?: number;
      streamFirstSeqs: number[];
      replaceStreams: boolean[];
    }
  | {
      kind: "reset";
      supportsDedicated: boolean;
      dedicated: boolean;
      windows: AppWindow[];
      appState: ApplicationState;
      clearUnlockError: boolean;
      recheckLock: boolean;
    };

/** Shared macOS standalone remote-application window predicate. */
export function isStandaloneMacApp(application: boolean, localOs: string, apiKind: string): boolean {
  return application && localOs === "mac" && apiKind === "desktop";
}

const APP_MIN_SHORT_EDGE_PT = 120;
const APP_COMFORT_MIN_SHORT_PT = 340;
const APP_COMFORT_MIN_LONG_PT = 480;
const APP_INITIAL_MAX_SHARE = 0.85;
const APP_REMEMBERED_MAX_SHARE = 0.92;

function inferRemoteAppScale(
  w: Pick<AppWindow, "width" | "height" | "scale_percent">,
  hostPlatform: Platform | null,
): number {
  if (
    typeof w.scale_percent === "number" &&
    Number.isFinite(w.scale_percent) &&
    w.scale_percent >= 50 &&
    w.scale_percent <= 500
  ) {
    return w.scale_percent / 100;
  }
  if (hostPlatform === "mac") {
    return w.width >= 1600 || w.height >= 1100 ? 2.0 : 1.0;
  }
  if (hostPlatform === "windows") {
    return w.width >= 2200 || w.height >= 1400 ? 1.5 : 1.0;
  }
  return 1.0;
}

function applyComfortableAppFloor(w: number, h: number): [number, number] {
  const short = Math.min(w, h);
  const long = Math.max(w, h);
  const boost = Math.max(1, APP_COMFORT_MIN_SHORT_PT / short, APP_COMFORT_MIN_LONG_PT / long);
  return [w * boost, h * boost];
}

function applyMinimumAppShortEdge(w: number, h: number): [number, number] {
  const short = Math.min(w, h);
  const boost = Math.max(1, APP_MIN_SHORT_EDGE_PT / short);
  return [w * boost, h * boost];
}

/** Converts remote physical `AppWindow` pixel dimensions into true remote logical points. */
export function resolveRemoteAppLogicalSize(
  w: Pick<AppWindow, "width" | "height" | "scale_percent">,
  hostPlatform: Platform | null,
): { width: number; height: number; scale: number } {
  const scale = inferRemoteAppScale(w, hostPlatform);
  return {
    width: w.width / scale,
    height: w.height / scale,
    scale,
  };
}

/**
 * Computes comfortable initial logical dimensions for a Remote App popout window while preserving
 * exact remote aspect ratio (0 black bars):
 * - Restores remembered per-app visual area (`sqrt(savedArea * ratio)`) on root windows when available;
 * - Scales tiny root windows proportionally up to the comfortable initial floor (`340 × 480` pt),
 *   while opening independent child popouts (`child: true`) at exact `1:1` remote logical size
 *   (clamping short edge only to `120` pt so compact dialogs never stretch blurry);
 * - When `workArea` is provided, strictly bounds inside `85%` (auto) or `92%` (remembered) of `workArea`.
 */
export function computeInitialAppLogicalSize(params: {
  remoteLogicalW: number;
  remoteLogicalH: number;
  child?: boolean;
  savedArea?: number | null;
  workArea?: { width: number; height: number } | null;
}): { width: number; height: number; area: number; remembered: boolean } {
  const { remoteLogicalW, remoteLogicalH, child, savedArea, workArea } = params;
  if (
    !(
      Number.isFinite(remoteLogicalW) &&
      Number.isFinite(remoteLogicalH) &&
      remoteLogicalW > 0 &&
      remoteLogicalH > 0
    )
  ) {
    return { width: 800, height: 600, area: 480_000, remembered: false };
  }
  const ratio = remoteLogicalW / remoteLogicalH;
  const isChild = child === true;
  const remembered = !isChild && typeof savedArea === "number" && Number.isFinite(savedArea) && savedArea > 0;
  const rawW = remembered ? Math.sqrt(savedArea * ratio) : remoteLogicalW;
  const rawH = remembered ? rawW / ratio : remoteLogicalH;
  let [w, h] = isChild ? applyMinimumAppShortEdge(rawW, rawH) : applyComfortableAppFloor(rawW, rawH);
  if (
    workArea &&
    Number.isFinite(workArea.width) &&
    Number.isFinite(workArea.height) &&
    workArea.width > 0 &&
    workArea.height > 0
  ) {
    const maxShare = remembered ? APP_REMEMBERED_MAX_SHARE : APP_INITIAL_MAX_SHARE;
    const cap = Math.min(1, (workArea.width * maxShare) / w, (workArea.height * maxShare) / h);
    w *= cap;
    h *= cap;
  }
  return { width: w, height: h, area: w * h, remembered };
}

/**
 * Computes the desired logical popout dimensions during an active session without letting
 * downscaled encoded video frames (`720p` / `1080p` / `viewMaxShort`) shrink the window or
 * wipe out user manual resizes (`preferredArea`).
 */
export function resolveAdaptiveAppLogicalSize(params: {
  appWindow: Pick<AppWindow, "width" | "height" | "scale_percent">;
  hostPlatform: Platform | null;
  frameW: number;
  frameH: number;
  child?: boolean;
  preferredArea?: number | null;
}): { width: number; height: number } | null {
  const { appWindow, hostPlatform, frameW, frameH, child, preferredArea } = params;
  if (!(appWindow.width > 0 && appWindow.height > 0)) return null;
  const { width: remoteW, height: remoteH } = resolveRemoteAppLogicalSize(appWindow, hostPlatform);
  if (!(remoteW > 0 && remoteH > 0)) return null;
  const appRatio = appWindow.width / appWindow.height;
  let ratio = appRatio;
  if (Number.isFinite(frameW) && Number.isFinite(frameH) && frameW > 0 && frameH > 0) {
    const frameRatio = frameW / frameH;
    // H.264/HEVC downscaling rounds frame dimensions to even pixels; ignore pure encoder rounding
    // while immediately tracking genuine aspect shifts from child popups or portrait viewers.
    const evenRoundingTol = 2.5 / Math.min(frameW, frameH) + 0.0005;
    if (Math.abs(frameRatio - appRatio) > evenRoundingTol) {
      ratio = frameRatio;
    }
  }
  if (typeof preferredArea === "number" && Number.isFinite(preferredArea) && preferredArea > 0) {
    const width = Math.sqrt(preferredArea * ratio);
    return { width, height: width / ratio };
  }
  const baseArea = remoteW * remoteH;
  const rawW = ratio === appRatio ? remoteW : Math.sqrt(baseArea * ratio);
  const rawH = ratio === appRatio ? remoteH : rawW / ratio;
  const [width, height] =
    child === true ? applyMinimumAppShortEdge(rawW, rawH) : applyComfortableAppFloor(rawW, rawH);
  return { width, height };
}

/** Ensures an application-mode hello cannot accidentally fall back to a full multi-display desktop stream. */
export function isValidApplicationHello(ev: {
  platform: Platform;
  displays: DisplayInfo[];
  shown: number[];
  maxStreams?: number;
}): boolean {
  if (ev.platform !== "windows" && ev.platform !== "mac") return false;
  const streams = ev.maxStreams ?? 1;
  return ev.displays.length === 0 && ev.shown.length === 0 && streams >= 1 && streams <= MAX_APP_STREAMS;
}

/** Builds a synthetic display descriptor whose identity tracks the remote window ID, not its title. */
export function buildAppDisplayInfo(w: AppWindow, index = 0, x = 0): DisplayInfo {
  return { index, name: `app:${w.id}`, x, y: 0, width: w.width, height: w.height, primary: index === 0 };
}

/** Builds non-overlapping synthetic display descriptors for root + active independent child windows (`0..3`). */
export function buildAppDisplayInfos(windows: readonly AppWindow[]): DisplayInfo[] {
  let nextX = 0;
  return windows.slice(0, MAX_APP_STREAMS).map((w, index) => {
    const info = buildAppDisplayInfo(w, index, nextX);
    nextX += Math.max(2, w.width) + 32;
    return info;
  });
}

/** Decides whether the console should switch to another tab or minimize once a popout shows its first frame. */
export function resolveApplicationHandoff(params: {
  hasClosedHandler: boolean;
  disposed: boolean;
  state: string;
  appReady: boolean;
  popoutCount: number;
  activeViewId: string;
  sessionId: string;
  sessions: ReadonlyArray<{ id: string; application: boolean; isPoppedZero: boolean }>;
}): string | null {
  if (!params.hasClosedHandler || params.disposed || params.state !== "live") return null;
  const otherIds = params.sessions
    .filter((s) => s.id !== params.sessionId && !(s.application && s.isPoppedZero))
    .map((s) => s.id);
  return applicationHandoff(
    params.appReady,
    params.popoutCount > 0,
    params.activeViewId === params.sessionId,
    otherIds,
  );
}

/** Gate for triggering checkApplicationLock when returning to the application chooser. */
export function shouldRecheckApplicationLock(params: {
  nextState: ApplicationState;
  previousState: ApplicationState | null;
  unlockLatched: boolean;
  unlockBusy: boolean;
  isDesktopApi: boolean;
  hasCheckLockApi: boolean;
  hostPlatform: Platform | null;
}): boolean {
  return (
    params.nextState === "choose" &&
    (params.previousState === "locked" || params.previousState === null || params.unlockLatched) &&
    !params.unlockBusy &&
    params.isDesktopApi &&
    params.hasCheckLockApi &&
    (params.hostPlatform === "mac" || params.hostPlatform === "windows")
  );
}

/** Transitions remote-application lifecycle state from a SessionEvent("applications") payload. */
export function resolveApplicationEvent(
  current: ApplicationEventState,
  ev: Extract<SessionEvent, { type: "applications" }>,
  ctx: ApplicationEventContext,
): ApplicationEventOutcome {
  const supportsDedicated = ctx.hostPlatform === "mac" && ev.supportsDedicated === true;
  const dedicated = supportsDedicated ? current.dedicated : false;

  if (ev.state === "active" || ev.state === "inactive" || ev.state === "minimized") {
    const windows = ev.windows.slice(0, MAX_APP_STREAMS);
    const w = windows[0];
    if (!w || w.id !== current.appWindow?.id) {
      return { kind: "ignore", supportsDedicated, dedicated };
    }
    const prevWindows = current.activeWindows ?? (current.appWindow ? [current.appWindow] : []);
    const prevSeqs = current.appFirstSeqs ?? [current.appFirstSeq];
    const streamFirstSeqs = windows.map((item, idx) =>
      typeof item.first_seq === "number" ? item.first_seq : idx === 0 ? ev.firstSeq : 0,
    );
    const replaceStreams = windows.map(
      (item, idx) => prevWindows[idx]?.id !== item.id || prevSeqs[idx] !== streamFirstSeqs[idx],
    );
    return {
      kind: "update",
      supportsDedicated,
      dedicated,
      window: w,
      windows,
      appState: ev.state,
      replaceCanvas: replaceStreams[0] ?? false,
      firstSeq: streamFirstSeqs[0],
      streamFirstSeqs,
      replaceStreams,
    };
  }

  return {
    kind: "reset",
    supportsDedicated,
    dedicated,
    windows: ev.windows,
    appState: ev.state,
    clearUnlockError: ev.state !== "locked",
    recheckLock:
      ev.state !== "locked" &&
      shouldRecheckApplicationLock({
        nextState: ev.state,
        previousState: current.appState,
        unlockLatched: current.unlockLatched,
        unlockBusy: current.unlockBusy,
        isDesktopApi: ctx.isDesktopApi,
        hasCheckLockApi: ctx.hasCheckLockApi,
        hostPlatform: ctx.hostPlatform,
      }),
  };
}

/**
 * Resolves a pending `preferredApp` auto-launch request when an application session receives a
 * picker/list state update. Keeps `preferredApp` pending across `locked` / `null` so 1-click
 * unlock seamlessly launches the target app once windows load.
 */
export function resolvePreferredAppAction(
  preferredApp: string | null,
  appState: ApplicationState | null,
  windows: readonly AppWindow[],
): { nextPreferred: string | null; matched: AppWindow | null; missedApp: string | null } {
  const target = preferredApp?.trim() || null;
  if (!target) return { nextPreferred: null, matched: null, missedApp: null };
  if (appState === null || appState === "locked") {
    return { nextPreferred: target, matched: null, missedApp: null };
  }
  if (appState === "choose" || appState === "closed" || appState === "failed") {
    const matched = matchPreferredAppWindow(windows, target);
    if (matched) return { nextPreferred: null, matched, missedApp: null };
    return { nextPreferred: null, matched: null, missedApp: target };
  }
  return { nextPreferred: null, matched: null, missedApp: null };
}
