// Pure, zero-DOM remote-application window lifecycle, popout handoff, console auto-collapse,
// and application lock-check gating helpers shared by session.ts, popout.ts, and unit tests.
import type { AppWindow, ApplicationState, DisplayInfo, Platform, SessionEvent } from "./api";
import { applicationHandoff } from "./visibility.ts";
import { matchPreferredAppWindow } from "./workspaces.ts";

interface ApplicationEventState {
  appWindow: AppWindow | null;
  appFirstSeq?: number;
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
      appState: "active" | "inactive" | "minimized";
      replaceCanvas: boolean;
      firstSeq?: number;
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

/** Ensures an application-mode hello cannot accidentally fall back to a full multi-display desktop stream. */
export function isValidApplicationHello(ev: {
  platform: Platform;
  displays: DisplayInfo[];
  shown: number[];
  maxStreams?: number;
}): boolean {
  if (ev.platform !== "windows" && ev.platform !== "mac") return false;
  return ev.displays.length === 0 && ev.shown.length === 0 && (ev.maxStreams ?? 1) === 1;
}

/** Builds a synthetic single-display descriptor whose identity tracks the remote window ID, not its title. */
export function buildAppDisplayInfo(w: AppWindow): DisplayInfo {
  return { index: 0, name: `app:${w.id}`, x: 0, y: 0, width: w.width, height: w.height, primary: true };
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
    const w = ev.windows[0];
    if (!w || w.id !== current.appWindow?.id) {
      return { kind: "ignore", supportsDedicated, dedicated };
    }
    return {
      kind: "update",
      supportsDedicated,
      dedicated,
      window: w,
      appState: ev.state,
      replaceCanvas: current.appFirstSeq !== ev.firstSeq,
      firstSeq: ev.firstSeq,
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
