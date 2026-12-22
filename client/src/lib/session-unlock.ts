// Pure, zero-DOM unlock state transitions, saved vs manual one-time unlock coordination,
// latch/error truth, and system-status reconciliation helpers shared by session.ts and UI.
import type { ApplicationState, Platform, SystemStatusReply, UnlockResult } from "./api";

type UnlockStatusKey =
  | "unlock.busy"
  | "unlock.stillLocked"
  | "unlock.notSubmitted"
  | "unlock.unconfirmed"
  | "unlock.latched"
  | "apps.manualFailed";

interface UnlockSecretSnapshot {
  hasUnlockSecret: boolean;
  unlockLatched: boolean;
  unlockError: string | null;
}

interface SystemStatusInput {
  entryLockChecked: boolean;
  justLockedLocally: boolean;
  hasUnlockSecret: boolean;
  manualUnlockPending: boolean;
  unlockBusy: boolean;
  unlockLatched: boolean;
}

interface SystemStatusContext {
  application: boolean;
  appState: ApplicationState | null;
  autoUnlock: boolean;
  viewOnly: boolean;
}

interface SystemStatusDecision {
  entryLockChecked: boolean;
  justLockedLocally: boolean;
  clearLatch: boolean;
  clearError: boolean;
  refreshApplications: boolean;
  shouldAutoUnlock: boolean;
}

interface UnlockErrorDecision {
  latch: boolean;
  key?: UnlockStatusKey;
  raw?: string;
}

interface UnlockResultDecision {
  clearLatch: boolean;
  errorKey: "unlock.busy" | null;
  systemStatus: SystemStatusReply | null;
  refreshApplications: boolean;
  pollStatus: boolean;
}

interface RecheckResultDecision {
  clearLatch: boolean;
  clearError: boolean;
  listApplications: boolean;
  errorKey: "unlock.busy" | "unlock.stillLocked" | null;
}

export function supportsUnlockPlatform(platform: Platform | null): platform is "windows" | "mac" {
  return platform === "windows" || platform === "mac";
}

/** Matches backend UnlockCoordinator::confirm_status: clear latch only when unlocked, logged in, and unblocked. */
function isConfirmedUnlocked(rep: SystemStatusReply): boolean {
  return !rep.locked && rep.userLoggedIn !== false && !rep.uacPrompt && !rep.sasRequired;
}

/**
 * Reconciles a polled SystemStatusReply without triggering redundant desktop checkApplicationLock RPCs.
 * Desktop sessions clear their latch directly from confirmed unlocked payloads.
 */
export function reconcileSystemStatus(
  state: SystemStatusInput,
  rep: SystemStatusReply,
  ctx: SystemStatusContext,
): SystemStatusDecision {
  if (!rep.locked) {
    return {
      entryLockChecked: true,
      justLockedLocally: false,
      clearLatch: !ctx.application && isConfirmedUnlocked(rep),
      clearError: true,
      refreshApplications: ctx.application && ctx.appState === "locked",
      shouldAutoUnlock: false,
    };
  }
  const allowAuto = !state.entryLockChecked || state.justLockedLocally;
  const shouldAutoUnlock =
    !ctx.application &&
    allowAuto &&
    ctx.autoUnlock &&
    state.hasUnlockSecret &&
    !ctx.viewOnly &&
    !state.manualUnlockPending &&
    !state.unlockBusy &&
    !state.unlockLatched &&
    !rep.uacPrompt &&
    !rep.sasRequired;
  return {
    entryLockChecked: true,
    justLockedLocally: false,
    clearLatch: false,
    clearError: false,
    refreshApplications: false,
    shouldAutoUnlock,
  };
}

/** Updates local secret presence after backend confirmation; only clears latch on explicit clearLatch or deletion. */
export function applyUnlockSecretCheck(
  current: UnlockSecretSnapshot,
  hasSecret: boolean,
  clearLatch: boolean,
): UnlockSecretSnapshot {
  if (clearLatch || !hasSecret) {
    return { hasUnlockSecret: hasSecret, unlockLatched: false, unlockError: null };
  }
  return {
    hasUnlockSecret: hasSecret,
    unlockLatched: current.unlockLatched,
    unlockError: current.unlockError,
  };
}

/** Validates whether a manual one-time unlock attempt is permitted (decoupled from saved-secret latch). */
export function canRunManualUnlock(
  manual: string | undefined,
  application: boolean,
  appState: ApplicationState | null,
  isDesktopApi: boolean,
): boolean {
  if (manual === undefined) return true;
  return Boolean(manual) && application && appState === "locked" && isDesktopApi;
}

export function extractUnlockError(err: unknown): string {
  if (typeof err === "object" && err !== null && "detail" in err) {
    return String((err as { detail?: unknown }).detail ?? "");
  }
  return err instanceof Error ? err.message : String(err);
}

/** Maps a rejected unlock RPC message without conflating transient or manual errors with saved-secret latch. */
export function classifyUnlockError(msg: string, isManual: boolean): UnlockErrorDecision {
  if (msg.includes("unlock_not_submitted")) {
    return { latch: false, key: "unlock.notSubmitted" };
  }
  if (msg.includes("unlock_latched") || msg.includes("unlock_unconfirmed")) {
    return {
      latch: true,
      key: msg.includes("unlock_unconfirmed") ? "unlock.unconfirmed" : "unlock.latched",
    };
  }
  if (isManual) {
    return { latch: false, key: "apps.manualFailed" };
  }
  return { latch: false, raw: msg || "unlock failed" };
}

export function applyUnlockResult(
  res: UnlockResult,
  ctx: { application: boolean; appState: ApplicationState | null; hostPlatform: Platform | null },
): UnlockResultDecision {
  if (res.status === "in_progress") {
    return {
      clearLatch: false,
      errorKey: "unlock.busy",
      systemStatus: null,
      refreshApplications: false,
      pollStatus: false,
    };
  }
  const clearLatch = res.status === "already_unlocked" || res.status === "unlocked";
  const systemStatus = res.systemStatus ?? null;
  return {
    clearLatch,
    errorKey: null,
    systemStatus,
    refreshApplications: Boolean(ctx.application && systemStatus && !systemStatus.locked && ctx.appState === "locked"),
    pollStatus: !systemStatus && supportsUnlockPlatform(ctx.hostPlatform),
  };
}

export function applyRecheckResult(
  result: UnlockResult,
  appState: ApplicationState | null,
): RecheckResultDecision {
  if (appState !== "locked") {
    return {
      clearLatch: result.status === "already_unlocked",
      clearError: false,
      listApplications: false,
      errorKey: null,
    };
  }
  if (result.status === "already_unlocked") {
    return {
      clearLatch: true,
      clearError: true,
      listApplications: true,
      errorKey: null,
    };
  }
  return {
    clearLatch: false,
    clearError: false,
    listApplications: false,
    errorKey: result.status === "in_progress" ? "unlock.busy" : "unlock.stillLocked",
  };
}

/** Formats unlock warning text so specific errors are never masked by the generic latched label. */
export function resolveUnlockBanner(
  unlockLatched: boolean,
  unlockError: string | null,
  latchedLabel: string,
): string | null {
  if (!unlockLatched && !unlockError) return null;
  if (unlockError && !unlockError.includes("unlock_latched")) return unlockError;
  return latchedLabel;
}
