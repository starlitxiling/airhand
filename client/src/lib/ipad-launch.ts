// iPad 无线扩展副屏零重扫引导与持久令牌管理（纯浏览器逻辑，无后端依赖）：
// * 同步读取 `#ipad=1` 与 `#token=`（同时镜像写入 localStorage，并原样保留在 location.hash 中兼容 iOS Safari Web Clip）；
// * 动态调用 `GET /api/ipad-launch?token=...` 获取最新控制码与配对凭证，以及 `POST /api/ipad-pair` 校验 6 位临时配对码。
import type { ResumeToken } from "./api";

export interface IpadLaunchParams {
  code: string;
  name: string | null;
  pairing: string | null;
  hostKey: string | null;
  resume: ResumeToken | null;
  extendDisplay: boolean;
  supportsVirtualDisplay?: boolean;
}

export type IpadLaunchFetchResult =
  | { ok: true; launch: IpadLaunchParams }
  | { ok: false; reason: "unauthorized" | "not_ready" | "offline" };

const IPAD_TOKEN_KEY = "airhand.ipad.token";

let cachedIpadToken: string | null = null;

function parseHashParams(): URLSearchParams {
  if (typeof location === "undefined" || !location.hash) return new URLSearchParams();
  const raw = location.hash.startsWith("#") ? location.hash.slice(1) : location.hash;
  return new URLSearchParams(raw);
}

/** 同步判断当前是否处于 iPad 无线扩展副屏模式（`#ipad=1...`） */
export function isIpadMode(): boolean {
  return parseHashParams().get("ipad") === "1";
}

/**
 * 同步获取当前 iPad 持久令牌：
 * 优先读取 `#token=`（同时镜像写入 localStorage，并**原样保留在 location.hash 中**以兼容 iOS Safari 添加到主屏幕 Web Clip 的独立存储隔离）；
 * 其次回退到同源 localStorage。
 */
export function getIpadToken(): string | null {
  const sp = parseHashParams();
  const hashTok = sp.get("token")?.trim();
  if (hashTok) {
    cachedIpadToken = hashTok;
    try {
      localStorage.setItem(IPAD_TOKEN_KEY, hashTok);
    } catch {}
    return hashTok;
  }
  if (cachedIpadToken) return cachedIpadToken;
  try {
    const saved = localStorage.getItem(IPAD_TOKEN_KEY)?.trim();
    if (saved) {
      cachedIpadToken = saved;
      return saved;
    }
  } catch {}
  return null;
}

/** 更新并持久化 iPad 持久令牌，同时写回 `#ipad=1&token=<tok>` 便于用户随时添加到主屏幕 */
export function setIpadToken(token: string | null): void {
  cachedIpadToken = token && token.trim() ? token.trim() : null;
  try {
    if (cachedIpadToken) localStorage.setItem(IPAD_TOKEN_KEY, cachedIpadToken);
    else localStorage.removeItem(IPAD_TOKEN_KEY);
  } catch {}
  if (typeof history !== "undefined" && typeof location !== "undefined" && isIpadMode()) {
    const nextHash = cachedIpadToken
      ? `#ipad=1&token=${encodeURIComponent(cachedIpadToken)}`
      : "#ipad=1";
    if (location.hash !== nextHash) {
      try {
        history.replaceState(null, "", `${location.pathname}${location.search}${nextHash}`);
      } catch {}
    }
  }
}

/** 主动退出 iPad 无线副屏模式并清除 URL Hash（N3：返回首页后刷新不再重新锁回 iPad 模式） */
export function exitIpadMode(): void {
  cachedIpadToken = null;
  if (typeof history !== "undefined" && typeof location !== "undefined") {
    try {
      history.replaceState(null, "", `${location.pathname}${location.search}`);
    } catch {}
  }
}

/** 兼容旧版 `#ipad=1&token=...&code=...` 静态书签参数（新版本已升级为动态 `/api/ipad-launch`） */
export function getLegacyIpadLaunchParams(): IpadLaunchParams | null {
  const sp = parseHashParams();
  if (sp.get("ipad") !== "1") return null;
  const tok = sp.get("token");
  if (tok) setIpadToken(tok);
  const code = (sp.get("code") ?? "").replace(/\D/g, "");
  if (code.length !== 6) return null;
  let resume: ResumeToken | null = null;
  const resumeRaw = sp.get("resume");
  if (resumeRaw) {
    try {
      resume = JSON.parse(resumeRaw) as ResumeToken;
    } catch {
      resume = null;
    }
  }
  return {
    code,
    name: sp.get("name"),
    pairing: sp.get("pair"),
    hostKey: sp.get("hk"),
    resume,
    extendDisplay: sp.get("ext") !== "0",
  };
}

/** 动态向本机 HTTPS 副屏服务拉取最新目标控制码、配对凭证与扩展设置（彻底免重扫） */
export async function fetchIpadLaunch(token: string): Promise<IpadLaunchFetchResult> {
  try {
    const resp = await fetch(`/api/ipad-launch?token=${encodeURIComponent(token)}`, {
      cache: "no-store",
    });
    if (resp.status === 403 || resp.status === 401) {
      return { ok: false, reason: "unauthorized" };
    }
    if (resp.status === 503) {
      return { ok: false, reason: "not_ready" };
    }
    if (!resp.ok) {
      return { ok: false, reason: "offline" };
    }
    const raw = (await resp.json()) as {
      code?: string;
      name?: string | null;
      pairing?: string | null;
      hostKey?: string | null;
      resume?: string | null;
      extendDisplay?: boolean;
      supportsVirtualDisplay?: boolean;
    };
    const code = (raw.code ?? "").replace(/\D/g, "");
    if (code.length !== 6) {
      return { ok: false, reason: "not_ready" };
    }
    let resume: ResumeToken | null = null;
    if (raw.resume) {
      try {
        resume = JSON.parse(raw.resume) as ResumeToken;
      } catch {
        resume = null;
      }
    }
    return {
      ok: true,
      launch: {
        code,
        name: raw.name ?? null,
        pairing: raw.pairing ?? null,
        hostKey: raw.hostKey ?? null,
        resume,
        extendDisplay: raw.extendDisplay ?? true,
        supportsVirtualDisplay: raw.supportsVirtualDisplay,
      },
    };
  } catch {
    return { ok: false, reason: "offline" };
  }
}

/** 凭电脑弹窗中显示的 6 位临时配对码安全换取持久令牌（仅在弹窗打开时有效） */
export async function pairIpadPin(
  pin: string,
): Promise<{ ok: true; token: string } | { ok: false; error: string }> {
  try {
    const resp = await fetch("/api/ipad-pair", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      cache: "no-store",
      body: JSON.stringify({ pin: pin.replace(/\D/g, "") }),
    });
    const data = (await resp.json().catch(() => ({}))) as { token?: string; error?: string };
    if (resp.ok && data.token) {
      setIpadToken(data.token);
      return { ok: true, token: data.token };
    }
    return { ok: false, error: data.error || "invalid_pin" };
  } catch {
    return { ok: false, error: "offline" };
  }
}

/** Returns true when launched as an iPadOS/PWA standalone/fullscreen Home Screen Web App. */
export function isStandaloneDisplayMode(): boolean {
  if (typeof window === "undefined") return false;
  const nav = navigator as Navigator & { standalone?: boolean };
  if (nav.standalone === true) return true;
  return Boolean(
    window.matchMedia?.("(display-mode: fullscreen)").matches ||
      window.matchMedia?.("(display-mode: standalone)").matches,
  );
}

/** Pure visibility decision for the iPad Safari tap-to-fullscreen pill. */
export function shouldShowIpadFullscreenPill(opts: {
  ipadActive: boolean;
  sessionLive: boolean;
  standalone: boolean;
  canFullscreen: boolean;
  inFullscreen: boolean;
  dismissed: boolean;
}): boolean {
  return (
    opts.ipadActive &&
    opts.sessionLive &&
    !opts.standalone &&
    opts.canFullscreen &&
    !opts.inFullscreen &&
    !opts.dismissed
  );
}

/**
 * Pure threshold check deciding whether the iPad viewport size changed enough to re-configure
 * the remote virtual display (`forceExact` is used on fullscreen transitions).
 */
export function shouldSyncIpadDisplaySize(
  prev: { w: number; h: number },
  next: { w: number; h: number },
  forceExact: boolean,
): boolean {
  const threshold = forceExact ? 2 : 20;
  return Math.abs(next.w - prev.w) >= threshold || Math.abs(next.h - prev.h) >= threshold;
}

/**
 * Resolves the desired `.app.immersive` flag on a fullscreenchange transition:
 * - Entering fullscreen always restores immersive mode (recovers after toolbar exit -> pill tap).
 * - Exiting Safari fullscreen keeps immersive mode while in iPad wireless display mode.
 */
export function resolveImmersiveOnFullscreenChange(
  inFullscreen: boolean,
  ipadMode: boolean,
  currentImmersive: boolean,
): boolean {
  if (inFullscreen) return true;
  return ipadMode ? currentImmersive : false;
}

/**
 * Per-session iPad virtual-display viewport synchronizer (single-sender during cold mount):
 * - Binds pending resize/fullscreen intents to a specific `sessionId` (invalidated on reconnect).
 * - While `mountInFlight` is true, `takeDueSync` defers to `finishMount` so cold-mount polling
 *   and debounce timers never race, duplicate sends, or roll `lastSent` backwards with stale
 *   `Active(A)` receipts.
 * - Accumulates `forceExact` across a debounce window so a trailing normal `resize` never
 *   downgrades a `fullscreenchange` exact sync.
 */
export class IpadDisplaySizeSync {
  private sessionId: string | null = null;
  private mountInFlight = false;
  private lastSent: { w: number; h: number } = { w: 0, h: 0 };
  private pendingSize: { w: number; h: number } | null = null;
  private pendingForceExact = false;

  /** Starts tracking a fresh cold mount for `sessionId` at its initial configured dimensions. */
  beginSession(sessionId: string, initial: { w: number; h: number }): void {
    this.sessionId = sessionId;
    this.mountInFlight = true;
    this.lastSent = { w: initial.w, h: initial.h };
    this.pendingSize = null;
    this.pendingForceExact = false;
  }

  /** Invalidates pending sync state when a session disconnects, fails, or exits. */
  clear(sessionId?: string): void {
    if (sessionId !== undefined && this.sessionId !== sessionId) return;
    this.sessionId = null;
    this.mountInFlight = false;
    this.pendingSize = null;
    this.pendingForceExact = false;
  }

  /** Records a viewport resize or fullscreen change for `sessionId`, preserving exact-sync intent. */
  noteViewport(sessionId: string, next: { w: number; h: number }, forceExact: boolean): void {
    if (this.sessionId !== sessionId) return;
    this.pendingSize = { w: next.w, h: next.h };
    this.pendingForceExact = this.pendingForceExact || forceExact;
  }

  /**
   * Completes the cold-mount phase once the host reports `Active`, releasing single-sender
   * ownership and emitting at most one follow-up target if the viewport changed during mount.
   */
  finishMount(
    sessionId: string,
    reportedActiveSize: { w: number; h: number } | null,
    liveViewport: { w: number; h: number },
  ): { w: number; h: number } | null {
    if (this.sessionId !== sessionId || !this.mountInFlight) return null;
    this.mountInFlight = false;
    if (reportedActiveSize && reportedActiveSize.w > 0 && reportedActiveSize.h > 0) {
      this.lastSent = { w: reportedActiveSize.w, h: reportedActiveSize.h };
    }
    const force =
      this.pendingForceExact ||
      liveViewport.w !== this.lastSent.w ||
      liveViewport.h !== this.lastSent.h;
    this.pendingSize = null;
    this.pendingForceExact = false;
    if (!shouldSyncIpadDisplaySize(this.lastSent, liveViewport, force)) {
      return null;
    }
    this.lastSent = { w: liveViewport.w, h: liveViewport.h };
    return this.lastSent;
  }

  /**
   * Called by the debounce timer. Defers while `mountInFlight` is true or host is not yet
   * `Active`; once post-mount, compares pending viewport against `lastSent` (never overwritten by
   * stale host receipts).
   */
  takeDueSync(sessionId: string, isActive: boolean): { w: number; h: number } | null {
    if (this.sessionId !== sessionId || this.mountInFlight || !isActive || !this.pendingSize) {
      return null;
    }
    const candidate = this.pendingSize;
    const forceExact = this.pendingForceExact;
    this.pendingSize = null;
    this.pendingForceExact = false;
    if (!shouldSyncIpadDisplaySize(this.lastSent, candidate, forceExact)) {
      return null;
    }
    this.lastSent = candidate;
    return candidate;
  }
}
