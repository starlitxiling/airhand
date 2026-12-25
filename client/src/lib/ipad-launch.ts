// iPad 无线扩展副屏零重扫引导与持久令牌管理（纯浏览器逻辑，无后端依赖）：
// * 同步读取 `#ipad=1` 与 `#token=`（同时镜像写入 localStorage，并原样保留在 location.hash 中兼容 iOS Safari Web Clip）；
// * 动态调用 `GET /api/ipad-launch?token=...` 获取最新控制码与配对凭证，以及 `POST /api/ipad-pair` 校验 6 位临时配对码。
import type { Codec, QualitySettings, ResumeToken, VirtualDisplayReply } from "./api";
import { DEFAULT_PRESET, matchPreset, resolveIpadQuality } from "./presets.ts";

export { resolveIpadQuality };

export interface IpadLaunchParams {
  code: string;
  name: string | null;
  pairing: string | null;
  hostKey: string | null;
  resume: ResumeToken | null;
  extendDisplay: boolean;
  supportsVirtualDisplay?: boolean;
  buildId?: string;
}

export type IpadLaunchFetchResult =
  | { ok: true; launch: IpadLaunchParams }
  | { ok: false; reason: "unauthorized" | "not_ready" | "offline" };

export interface IpadHostEntry {
  code: string;
  name: string;
  hostKey?: string | null;
  resume?: ResumeToken | null;
  token: string;
  placement?: string | null;
  lastUsed: number;
}

const IPAD_TOKEN_KEY = "airhand.ipad.token";
const IPAD_HOSTS_KEY = "airhand.ipad.hosts";
const IPAD_EXITED_KEY = "airhand.ipad.exited";
const WEB_BUILD_RELOAD_KEY = "airhand.web.reload_build_id";
const WEB_BUILD_CHECK_COOLDOWN_MS = 1500;
const MAX_IPAD_HOSTS = 8;

let cachedIpadToken: string | null = null;
let cachedIpadExited = false;
let cachedRefreshHzPromise: Promise<number> | null = null;
let bootWebBuildCache: { doc: unknown; id: string | null } | null = null;
let webBuildReloading = false;
let inFlightWebBuildCheck: Promise<boolean> | null = null;
let lastWebBuildCheckAt = 0;

function readMetaBuildId(
  doc:
    | {
        querySelector?: (
          sel: string,
        ) => { content?: string; getAttribute?: (name: string) => string | null } | null;
      }
    | null
    | undefined,
): string | null {
  if (!doc || typeof doc.querySelector !== "function") return null;
  const el = doc.querySelector('meta[name="airhand-build-id"]');
  if (!el) return null;
  const raw = typeof el.content === "string" ? el.content : (el.getAttribute?.("content") ?? "");
  const trimmed = raw.trim();
  return trimmed.length > 0 ? trimmed : null;
}

/** Reads (and pins per `Document` instance) the boot-time `<meta name="airhand-build-id">` marker. */
export function getBootWebBuildId(): string | null {
  const doc = typeof document !== "undefined" ? document : null;
  if (bootWebBuildCache && bootWebBuildCache.doc === doc) {
    return bootWebBuildCache.id;
  }
  const id = readMetaBuildId(doc as Parameters<typeof readMetaBuildId>[0]);
  bootWebBuildCache = { doc, id };
  webBuildReloading = false;
  inFlightWebBuildCheck = null;
  lastWebBuildCheckAt = 0;
  return id;
}

/** Returns true while a programmatic build-upgrade `location.reload()` is in progress. */
export function isWebBuildReloading(): boolean {
  getBootWebBuildId();
  return webBuildReloading;
}

/**
 * Compares a live server `buildId` against the boot-time `<meta name="airhand-build-id">`.
 * When both are non-empty and differ, guards against reverse-proxy cache loops with a per-buildId
 * `sessionStorage` key and triggers `location.reload()` immediately.
 */
export function reconcileWebBuildId(
  serverBuildId: string | null | undefined,
  reload?: () => void,
): boolean {
  const boot = getBootWebBuildId();
  const live = typeof serverBuildId === "string" ? serverBuildId.trim() : "";
  if (!boot || !live) return false;
  if (boot === live) {
    webBuildReloading = false;
    try {
      if (typeof sessionStorage !== "undefined" && sessionStorage.getItem(WEB_BUILD_RELOAD_KEY)) {
        sessionStorage.removeItem(WEB_BUILD_RELOAD_KEY);
      }
    } catch {
      // Ignore restricted sessionStorage access.
    }
    return false;
  }
  try {
    if (typeof sessionStorage === "undefined") return false;
    if (sessionStorage.getItem(WEB_BUILD_RELOAD_KEY) === live) {
      return false;
    }
    sessionStorage.setItem(WEB_BUILD_RELOAD_KEY, live);
  } catch {
    return false;
  }
  webBuildReloading = true;
  if (reload) {
    reload();
  } else if (typeof location !== "undefined" && typeof location.reload === "function") {
    location.reload();
  }
  return true;
}

/**
 * Fetches `GET /api/web-build` (`Cache-Control: no-store`) and reloads the SPA if the live server
 * bundle `buildId` changed across an `Airhand.app` or `airhand-web` upgrade.
 */
export function checkWebBuildUpdate(opts?: {
  force?: boolean;
  reload?: () => void;
}): Promise<boolean> {
  const boot = getBootWebBuildId();
  if (!boot || webBuildReloading) return Promise.resolve(false);
  if (inFlightWebBuildCheck) return inFlightWebBuildCheck;
  const now = Date.now();
  if (
    !opts?.force &&
    lastWebBuildCheckAt > 0 &&
    now - lastWebBuildCheckAt < WEB_BUILD_CHECK_COOLDOWN_MS
  ) {
    return Promise.resolve(false);
  }
  const task = (async () => {
    try {
      const resp = await fetch("/api/web-build", { cache: "no-store" });
      if (!resp.ok) return false;
      const data = (await resp.json()) as { buildId?: string };
      lastWebBuildCheckAt = Date.now();
      return reconcileWebBuildId(data?.buildId, opts?.reload);
    } catch {
      return false;
    } finally {
      inFlightWebBuildCheck = null;
    }
  })();
  inFlightWebBuildCheck = task;
  return task;
}

function normalizeHostCode(raw: string): string {
  return raw.replace(/\D/g, "");
}

function readRawIpadHosts(): IpadHostEntry[] {
  try {
    const raw = globalThis.localStorage?.getItem(IPAD_HOSTS_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const out: IpadHostEntry[] = [];
    for (const item of parsed) {
      if (!item || typeof item !== "object") continue;
      const obj = item as Record<string, unknown>;
      const token = typeof obj.token === "string" ? obj.token.trim() : "";
      if (!token) continue;
      const code = typeof obj.code === "string" ? normalizeHostCode(obj.code) : "";
      const name = typeof obj.name === "string" ? obj.name.trim() : "";
      const hostKey = typeof obj.hostKey === "string" && obj.hostKey.trim() ? obj.hostKey.trim() : null;
      const placement = typeof obj.placement === "string" && obj.placement.trim() ? obj.placement.trim() : null;
      const resume = Array.isArray(obj.resume) ? (obj.resume as ResumeToken) : null;
      const lastUsed = typeof obj.lastUsed === "number" && Number.isFinite(obj.lastUsed) ? obj.lastUsed : 0;
      out.push({
        code,
        name: name || code,
        ...(hostKey ? { hostKey } : {}),
        ...(resume ? { resume } : {}),
        token,
        ...(placement ? { placement } : {}),
        lastUsed,
      });
    }
    return out.sort((a, b) => b.lastUsed - a.lastUsed).slice(0, MAX_IPAD_HOSTS);
  } catch (err) {
    console.warn("ipad-launch: failed to load paired hosts", err);
    return [];
  }
}

function writeIpadHosts(list: readonly IpadHostEntry[]): IpadHostEntry[] {
  const sorted = [...list].sort((a, b) => b.lastUsed - a.lastUsed).slice(0, MAX_IPAD_HOSTS);
  try {
    globalThis.localStorage?.setItem(IPAD_HOSTS_KEY, JSON.stringify(sorted));
  } catch (err) {
    console.warn("ipad-launch: failed to save paired hosts", err);
  }
  return sorted;
}

/**
 * Loads paired iPad hosts from `airhand.ipad.hosts`, automatically migrating a legacy single
 * `airhand.ipad.token` entry if it is not yet tracked in the registry.
 */
export function loadIpadHosts(): IpadHostEntry[] {
  const list = readRawIpadHosts();
  if (list.length === 0) {
    const activeTok = getIpadToken();
    if (activeTok) {
      return writeIpadHosts([
        {
          code: "",
          name: "",
          token: activeTok,
          lastUsed: Date.now(),
        },
      ]);
    }
  }
  return list;
}

/** Upserts a paired host into `airhand.ipad.hosts`, merging by device code or token. */
export function upsertIpadHost(
  entry: Omit<IpadHostEntry, "lastUsed"> & { lastUsed?: number },
): IpadHostEntry[] {
  const token = entry.token.trim();
  if (!token) return loadIpadHosts();
  const code = normalizeHostCode(entry.code);
  const current = readRawIpadHosts();
  const existing = current.find(
    (h) => (code.length === 6 && h.code === code) || h.token === token,
  );
  const nextCode = code || existing?.code || "";
  const nextName = entry.name.trim() || existing?.name || nextCode;
  const hostKey = entry.hostKey !== undefined ? (entry.hostKey?.trim() || null) : (existing?.hostKey ?? null);
  const resume = entry.resume !== undefined ? entry.resume : (existing?.resume ?? null);
  const placement = entry.placement !== undefined ? (entry.placement?.trim() || null) : (existing?.placement ?? null);
  const merged: IpadHostEntry = {
    code: nextCode,
    name: nextName,
    ...(hostKey ? { hostKey } : {}),
    ...(resume ? { resume } : {}),
    token,
    ...(placement ? { placement } : {}),
    lastUsed: entry.lastUsed ?? Date.now(),
  };
  const rest = current.filter(
    (h) => h !== existing && h.token !== token && !(code.length === 6 && h.code === code),
  );
  return writeIpadHosts([merged, ...rest]);
}

/**
 * Removes a paired host by token or 6-digit code. If the removed host was active, updates
 * `airhand.ipad.token` to the most recently used remaining host (or clears it when empty).
 */
export function removeIpadHost(tokenOrCode: string): IpadHostEntry[] {
  const key = tokenOrCode.trim();
  const code = normalizeHostCode(key);
  const current = readRawIpadHosts();
  const removed = current.find(
    (h) => h.token === key || (code.length === 6 && key === code && h.code === code),
  );
  const next = current.filter((h) => h !== removed);
  const saved = writeIpadHosts(next);
  if (removed && removed.token === getIpadToken()) {
    setIpadToken(saved[0]?.token ?? null);
  }
  return saved;
}

/** Returns the currently active host entry matching `airhand.ipad.token` (or the newest host). */
export function getActiveIpadHost(hosts: readonly IpadHostEntry[] = loadIpadHosts()): IpadHostEntry | null {
  const tok = getIpadToken();
  if (tok) {
    const matched = hosts.find((h) => h.token === tok);
    if (matched) return matched;
  }
  return hosts[0] ?? null;
}

function setIpadExitedFlag(exited: boolean): void {
  cachedIpadExited = exited;
  try {
    if (typeof sessionStorage === "undefined") return;
    if (exited) sessionStorage.setItem(IPAD_EXITED_KEY, "1");
    else sessionStorage.removeItem(IPAD_EXITED_KEY);
  } catch (err) {
    console.debug("ipad-launch: sessionStorage write unavailable", err);
  }
}

function isIpadServerDocument(): boolean {
  if (typeof document === "undefined" || typeof document.querySelector !== "function") return false;
  return Boolean(document.querySelector('meta[name="airhand-ipad-display"][content="1"]'));
}

/** Returns true when the user explicitly exited iPad wireless display mode in this tab (N3). */
export function isIpadModeExited(): boolean {
  try {
    if (typeof sessionStorage !== "undefined") {
      const exited = sessionStorage.getItem(IPAD_EXITED_KEY) === "1";
      cachedIpadExited = exited;
      return exited;
    }
  } catch (err) {
    console.debug("ipad-launch: sessionStorage read unavailable", err);
  }
  return cachedIpadExited;
}

/**
 * Enters iPad wireless display mode and normalizes `location.hash` to `#ipad=1` (preserving any
 * saved token in the fragment) so downstream checks (`isIpadMode()`, Apple Pencil stylus,
 * fullscreen recovery) work identically even when opened via bare `https://<host>:18443/`.
 */
export function enterIpadMode(): void {
  setIpadExitedFlag(false);
  if (typeof history === "undefined" || typeof location === "undefined" || isIpadMode()) return;
  const tok = getIpadToken();
  const nextHash = tok ? `#ipad=1&token=${encodeURIComponent(tok)}` : "#ipad=1";
  try {
    history.replaceState(null, "", `${location.pathname}${location.search}${nextHash}`);
  } catch (err) {
    console.debug("ipad-launch: history.replaceState failed", err);
  }
}

/**
 * Startup iPad-mode bootstrap:
 * - Explicit `#ipad=1` URLs always enter iPad mode and clear any prior tab exit flag.
 * - Bare `https://<host>:18443/` visits served by the embedded iPad display server (marked via
 *   `<meta name="airhand-ipad-display" content="1">`) also enter iPad mode unless the user
 *   explicitly exited to the home console in this tab (preserving N3).
 */
export function bootstrapIpadMode(): boolean {
  if (isIpadMode()) {
    setIpadExitedFlag(false);
    return true;
  }
  if (isIpadModeExited()) return false;
  if (isIpadServerDocument()) {
    enterIpadMode();
    return true;
  }
  return false;
}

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
  setIpadExitedFlag(true);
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
    const raw = (await resp.json().catch(() => null)) as {
      code?: string;
      name?: string | null;
      pairing?: string | null;
      hostKey?: string | null;
      resume?: string | null;
      extendDisplay?: boolean;
      supportsVirtualDisplay?: boolean;
      buildId?: string | null;
    } | null;
    if (raw && typeof raw.buildId === "string") {
      reconcileWebBuildId(raw.buildId);
    }
    if (resp.status === 403 || resp.status === 401) {
      return { ok: false, reason: "unauthorized" };
    }
    if (resp.status === 503) {
      return { ok: false, reason: "not_ready" };
    }
    if (!resp.ok || !raw) {
      return { ok: false, reason: "offline" };
    }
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
    const buildId = typeof raw.buildId === "string" && raw.buildId.trim() ? raw.buildId.trim() : undefined;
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
        ...(buildId ? { buildId } : {}),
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

/**
 * Samples ~8 `requestAnimationFrame` intervals (capped at ~160 ms) to distinguish a 60 Hz display
 * (~16.67 ms/frame) from a 120 Hz ProMotion display (~8.33 ms/frame).
 * Returns `120` only when the median frame delta is `< 11 ms`; otherwise returns `60`.
 */
export function detectIpadRefreshHz(): Promise<number> {
  if (typeof globalThis.requestAnimationFrame !== "function") {
    return Promise.resolve(60);
  }
  const TARGET_DELTAS = 8;
  const CAP_MS = 160;
  return new Promise<number>((resolve) => {
    const deltas: number[] = [];
    let prevTs: number | null = null;
    let rafId: number | null = null;
    let done = false;

    const finish = () => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (rafId !== null && typeof globalThis.cancelAnimationFrame === "function") {
        globalThis.cancelAnimationFrame(rafId);
        rafId = null;
      }
      if (deltas.length < 3) {
        resolve(60);
        return;
      }
      const sorted = [...deltas].sort((a, b) => a - b);
      const mid = Math.floor(sorted.length / 2);
      const median = sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
      resolve(median < 9.8 ? 120 : median < 13.5 ? 90 : 60);
    };

    const timer = setTimeout(finish, CAP_MS);

    const step = (ts: number) => {
      rafId = null;
      if (done) return;
      const now = typeof ts === "number" && Number.isFinite(ts) ? ts : performance.now();
      if (prevTs !== null) {
        const dt = now - prevTs;
        if (dt > 0 && dt < 100) {
          deltas.push(dt);
        }
      }
      prevTs = now;
      if (deltas.length >= TARGET_DELTAS) {
        finish();
        return;
      }
      rafId = globalThis.requestAnimationFrame(step);
    };

    rafId = globalThis.requestAnimationFrame(step);
  });
}

/** Shared cached wrapper over `detectIpadRefreshHz()` (bounded <=160ms once, 0ms cached thereafter). */
export function getDetectedIpadRefreshHz(): Promise<number> {
  if (!cachedRefreshHzPromise) {
    cachedRefreshHzPromise = detectIpadRefreshHz();
  }
  return cachedRefreshHzPromise;
}

/** Resets cached iPad refresh-rate detection (unit tests only). */
export function resetDetectedIpadRefreshHzForTest(): void {
  cachedRefreshHzPromise = null;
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

interface IpadWebClientEnv {
  readonly anyCoarsePointer?: boolean;
  readonly hasTouchEnd?: boolean;
}

/**
 * Detects whether the web client is running on an iPad:
 * - Classic iPad / mobile-website UA (`/\biPad\b/i`, including third-party iPadOS browsers).
 * - Modern iPadOS 13–26 desktop-class Safari / Home Screen Web App (`Macintosh` in `userAgent` or
 *   `platform === "MacIntel" | "MacARM"`), including iPadOS 17–26 Private Browsing / Advanced
 *   Fingerprinting Protection (which spoofs `maxTouchPoints = 0` while still exposing
 *   `matchMedia("(any-pointer: coarse)").matches === true` and `"ontouchend" in document === true`,
 *   even with Magic Keyboard attached; both remain `false` on real macOS computers).
 */
export function isIpadWebClient(
  nav:
    | {
        readonly userAgent?: string;
        readonly platform?: string;
        readonly maxTouchPoints?: number;
      }
    | null
    | undefined = typeof navigator !== "undefined" ? navigator : null,
  env?: IpadWebClientEnv | null,
): boolean {
  if (!nav) return false;
  const ua = nav.userAgent ?? "";
  if (/\biPad\b/i.test(ua)) return true;
  if (/\b(iPhone|iPod|Android|Windows)\b/i.test(ua)) return false;
  const platform = nav.platform ?? "";
  if (/\b(iPhone|iPod|Android|Win)/i.test(platform)) return false;
  const isMacLike =
    /\bMacintosh\b/i.test(ua) || platform === "MacIntel" || platform === "MacARM";
  if (!isMacLike) return false;
  if ((nav.maxTouchPoints ?? 0) > 1) return true;
  const anyCoarsePointer =
    env?.anyCoarsePointer ??
    Boolean(
      typeof window !== "undefined" &&
        typeof window.matchMedia === "function" &&
        window.matchMedia("(any-pointer: coarse)")?.matches,
    );
  if (anyCoarsePointer) return true;
  const hasTouchEnd =
    env?.hasTouchEnd ??
    Boolean(typeof document !== "undefined" && document !== null && "ontouchend" in document);
  return hasTouchEnd;
}

function isUncustomizedDefaultPreset(q: QualitySettings | null | undefined): boolean {
  return Boolean(q && !q.codecPinned && !q.chroma444 && matchPreset(q) === DEFAULT_PRESET);
}

/**
 * Resolves initial quality settings for an iPad desktop web session (`ConnectView`, `MyDevices`,
 * or `:18443` launch):
 * - Upgrades `ConnectView`'s untouched default `"balanced"` preset (`1080p` / `30fps` / `4Mbps`)
 *   to crisp native Retina (`maxShort: 0`, `60fps`, `25Mbps`, best hardware decoder) unless an
 *   explicitly customized non-default saved quality exists for that device.
 * - Preserves any non-default preset explicitly chosen in `ConnectView` (`"saver"`, `"smooth"`,
 *   `"hd"`, `"native"`), pinned codecs, and 4:4:4 chroma preferences.
 */
export function resolveIpadConnectQuality(
  requested: QualitySettings | null | undefined,
  savedQuality: QualitySettings | null | undefined,
  decoders: Codec[],
  fallbackCodec: Codec,
  refreshHz?: number,
): QualitySettings {
  if (!requested || isUncustomizedDefaultPreset(requested)) {
    const effectiveSaved =
      savedQuality && !isUncustomizedDefaultPreset(savedQuality) ? savedQuality : null;
    return resolveIpadQuality(effectiveSaved, decoders, fallbackCodec, refreshHz);
  }
  return resolveIpadQuality(requested, decoders, fallbackCodec, refreshHz);
}

/**
 * Reconciles live iPad stream FPS/bitrate against the host's actual virtual display refresh rate:
 * - If host virtual display fell back to `< 90Hz` (e.g. 60Hz) while running the auto-upgraded
 *   120fps ProMotion profile, caps stream FPS back to the display's refresh rate (60fps / 25Mbps).
 * - If host virtual display activated at `>= 90Hz` and the user has not pinned a lower FPS
 *   (still on default 60fps native/iPad preset), upgrades stream to 120fps / 35Mbps.
 */
export function reconcileIpadVirtualDisplayQuality(
  current: QualitySettings,
  vd: Pick<VirtualDisplayReply, "state" | "refreshHz"> | null | undefined,
  autoUpgradedFps = false,
): { next: QualitySettings; autoUpgraded: boolean } | null {
  if (!vd || vd.state !== "active") return null;
  const hz = vd.refreshHz;
  if (typeof hz !== "number" || !Number.isFinite(hz) || hz <= 0) return null;
  if (hz >= 90) {
    const canAutoUpgrade =
      current.fps === 60 &&
      current.maxShort === 0 &&
      current.adaptive === true &&
      (current.bitrateKbps === 25000 || current.bitrateKbps === 20000);
    if (!canAutoUpgrade) return null;
    return {
      next: { ...current, fps: 120, bitrateKbps: 35000 },
      autoUpgraded: true,
    };
  }
  const cappedFps = Math.max(24, Math.min(60, Math.round(hz)));
  const isAuto120Profile =
    current.fps > cappedFps &&
    current.maxShort === 0 &&
    current.adaptive === true &&
    (autoUpgradedFps || (current.fps === 120 && current.bitrateKbps === 35000));
  if (!isAuto120Profile) return null;
  return {
    next: {
      ...current,
      fps: cappedFps,
      bitrateKbps: current.bitrateKbps === 35000 ? 25000 : current.bitrateKbps,
    },
    autoUpgraded: false,
  };
}

/**
 * Returns true when a `RemoteSession` is a full desktop remote-control session eligible for
 * automatic iPad virtual extended display mounting (excludes single-app and headless terminal modes).
 */
export function isIpadExtendableSession(
  sess: { readonly kind?: string; readonly application?: boolean } | null | undefined,
): boolean {
  return Boolean(sess && sess.kind !== "terminal" && !sess.application);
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
 * Pure visibility decision for the `.files-bar` remote clipboard-files download banner.
 * Suppressed on iPad extended display sessions (`ipadSession`) so copying files or screenshots
 * on the host never pops a floating download banner over the extended screen.
 */
export function shouldShowRemoteFilesBar<T>(
  ipadSession: boolean,
  remoteFiles: T | null | undefined,
): remoteFiles is T {
  return !ipadSession && remoteFiles !== null && remoteFiles !== undefined;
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
 * Returns true when `connectIpadSession()` should kick off `mountIpadVirtualDisplay()`.
 *
 * Over fast LAN Direct-First (`v0.5.0`), `openSession()` resolves as soon as the Noise handshake
 * completes — typically ~100ms BEFORE `HostMsg::Hello` transitions `sess.state` from `"connecting"`
 * to `"live"`, and after `sess.onConnected` has already fired inside `RemoteSession.start()`.
 * Starting the mount loop for any non-closed session lets its wait loop catch `Hello` + `VirtualDisplay`.
 */
export function shouldStartIpadVirtualDisplayMount(
  state: "connecting" | "live" | "reconnecting" | "waiting" | "closed",
  extendDisplay: boolean,
): boolean {
  return extendDisplay && state !== "closed";
}

/**
 * Resolves the `hiDpi` flag for `configureVirtualDisplay` in iPad mode.
 *
 * Since v0.5.0, the host pre-populates `vd_init.width`/`height`/`hiDpi` from `[vdisplay_profiles]`
 * even while `state === "off"`. Only an `active` host reply represents the negotiated active mode
 * (e.g. Windows forcing `hiDpi: false`); cold mounts (`state !== "active"`) must honor the live
 * iPad viewport's `devicePixelRatio >= 1.5` so a stale 1x profile cannot downgrade a Retina iPad.
 */
export function resolveIpadVirtualDisplayHiDpi(
  vd: { state: string; width: number; hiDpi: boolean } | null | undefined,
  devicePixelRatio: number,
): boolean {
  if (vd?.state === "active" && vd.width > 0) {
    return vd.hiDpi;
  }
  return devicePixelRatio >= 1.5;
}

/**
 * Per-session mount generation tracker for `mountIpadVirtualDisplay()`:
 * - Deduplicates concurrent non-forced triggers (e.g. `dup` connect) for the same active `sid`.
 * - Lets `force = true` (`RemoteSession.onConnected` on a newly established connection) ALWAYS
 *   supersede any prior loop with a fresh generation & deadline — even when a fresh `:18443/ws`
 *   reconnection resets `next_sid` and reuses `sid = 1`.
 */
export class IpadMountGuard<K extends object = object> {
  private readonly states = new WeakMap<K, { gen: number; activeSid: number | null }>();

  /** Cancels any active mount loop for `key`. */
  cancel(key: K): void {
    const prev = this.states.get(key);
    if (prev) {
      prev.gen += 1;
      prev.activeSid = null;
    }
  }

  /**
   * Attempts to start a mount run for `key`. Returns a positive generation token, or `null` when
   * an identical non-forced `sid` mount is already active.
   */
  begin(key: K, sid: number | null, force: boolean): number | null {
    const prev = this.states.get(key);
    if (!force && prev && sid !== null && prev.activeSid === sid) {
      return null;
    }
    const gen = (prev?.gen ?? 0) + 1;
    this.states.set(key, { gen, activeSid: sid });
    return gen;
  }

  /** Updates the active `sid` tracked by generation `gen` (e.g. cleared when `sess.sid === null`). */
  setSid(key: K, gen: number, sid: number | null): void {
    const cur = this.states.get(key);
    if (cur && cur.gen === gen) {
      cur.activeSid = sid;
    }
  }

  /** Returns true if generation `gen` is still the latest active run for `key`. */
  isCurrent(key: K, gen: number): boolean {
    return this.states.get(key)?.gen === gen;
  }

  /** Releases `activeSid` when generation `gen` finishes (no-op if already superseded). */
  finish(key: K, gen: number): void {
    const cur = this.states.get(key);
    if (cur && cur.gen === gen) {
      cur.activeSid = null;
    }
  }
}

function isWindowsDpiScaledReport(
  reported: { w: number; h: number; hiDpi?: boolean },
  logicalSent: { w: number; h: number },
  hostPlatform?: string | null,
): boolean {
  if (hostPlatform === "windows") return true;
  return (
    reported.hiDpi === false &&
    logicalSent.w > 0 &&
    logicalSent.h > 0 &&
    (reported.w > logicalSent.w + 2 || reported.h > logicalSent.h + 2)
  );
}

/**
 * Returns true when an already-active host virtual display matches the current logical iPad
 * viewport without requiring a redundant `configureVirtualDisplay` call.
 *
 * On Windows with primary DPI > 100%, `VirtualDisplayReply.width/height` reports the DPI-scaled
 * physical resolution (e.g. 1194x834 -> 2388x1668, `hiDpi: false`), so raw pixel comparison
 * against CSS viewport fails and would cause a redundant reconfigure loop.
 */
export function doesActiveVirtualDisplayMatchViewport(
  vd: { state: string; width: number; height: number; hiDpi: boolean },
  viewport: { w: number; h: number },
  hostPlatform: string | null | undefined,
  lastSentLogical?: { w: number; h: number } | null,
): boolean {
  if (vd.state !== "active" || vd.width <= 0 || vd.height <= 0) return false;
  if (!shouldSyncIpadDisplaySize({ w: vd.width, h: vd.height }, viewport, true)) {
    return true;
  }
  const isWinPhysical =
    hostPlatform === "windows" ||
    (!vd.hiDpi && (vd.width > viewport.w + 2 || vd.height > viewport.h + 2));
  if (!isWinPhysical) return false;
  const sameOrientation = (vd.width >= vd.height) === (viewport.w >= viewport.h);
  if (!sameOrientation) return false;
  if (
    lastSentLogical &&
    lastSentLogical.w > 0 &&
    lastSentLogical.h > 0 &&
    !shouldSyncIpadDisplaySize(lastSentLogical, viewport, true)
  ) {
    return true;
  }
  const scaleW = vd.width / viewport.w;
  const scaleH = vd.height / viewport.h;
  if (scaleW < 0.99 || scaleH < 0.99 || scaleW > 3.05 || scaleH > 3.05) return false;
  return Math.abs(scaleW - scaleH) / Math.max(scaleW, scaleH) <= 0.025;
}

/**
 * Tracks host `VirtualDisplayReply` transitions so post-mount resize, rotation, or Safari
 * fullscreen virtual-display recreates always re-select `vd.displayIndex` once `displays`
 * includes it — without fighting manual user display switches when `vd` has not changed.
 */
export class IpadVirtualDisplayAutoSelect<
  K extends object = object,
  V extends { state: string; displayIndex: number | null } = { state: string; displayIndex: number | null },
> {
  private readonly lastSeen = new WeakMap<K, V | null>();
  private readonly pending = new WeakMap<K, V | null>();

  clear(key: K): void {
    this.pending.delete(key);
  }

  observe(
    key: K,
    extendDisplay: boolean,
    vd: V | null | undefined,
    hasDisplayAt: (index: number) => boolean,
    currentDisplay: number,
    shownZero: number | undefined,
  ): number | null {
    const cur = vd ?? null;
    if (!extendDisplay) {
      this.lastSeen.set(key, cur);
      this.pending.delete(key);
      return null;
    }
    if (cur !== (this.lastSeen.get(key) ?? null)) {
      this.lastSeen.set(key, cur);
      if (cur && cur.state === "active" && cur.displayIndex !== null) {
        this.pending.set(key, cur);
      } else {
        this.pending.delete(key);
      }
    }
    const queued = this.pending.get(key);
    if (!queued || queued.state !== "active" || queued.displayIndex === null) {
      return null;
    }
    const idx = queued.displayIndex;
    if (!hasDisplayAt(idx)) return null;
    this.pending.delete(key);
    if (currentDisplay !== idx || shownZero !== idx) {
      return idx;
    }
    return null;
  }
}

interface IpadSessionSizeEntry {
  mountInFlight: boolean;
  lastSent: { w: number; h: number };
  pendingSize: { w: number; h: number } | null;
  pendingForceExact: boolean;
}

/**
 * Per-session iPad virtual-display viewport synchronizer (single-sender during cold mount):
 * - Isolates state per `sessionId` so multi-tab sessions on standalone `airhand-web` never clobber
 *   each other's `lastSent` or `mountInFlight` state.
 * - While `mountInFlight` is true, `takeDueSync` defers to `finishMount` so cold-mount polling
 *   and debounce timers never race, duplicate sends, or roll `lastSent` backwards with stale
 *   `Active(A)` receipts.
 * - Accumulates `forceExact` across a debounce window so a trailing normal `resize` never
 *   downgrades a `fullscreenchange` exact sync.
 */
export class IpadDisplaySizeSync {
  mountDeadline(now: number, platform: string | null): number {
    // Windows can spend 1.5s resizing, 2s detaching, 6s in PnP and 5.5s settling.
    return now + (platform === "windows" ? 18000 : 7000);
  }

  private readonly entries = new Map<string, IpadSessionSizeEntry>();

  /** Starts tracking a fresh cold mount for `sessionId` at its initial configured dimensions. */
  beginSession(sessionId: string, initial: { w: number; h: number }): void {
    this.entries.set(sessionId, {
      mountInFlight: true,
      lastSent: { w: initial.w, h: initial.h },
      pendingSize: null,
      pendingForceExact: false,
    });
  }

  /** Records an already-settled manual virtual display configuration so later rotations can sync. */
  recordConfigured(sessionId: string, size: { w: number; h: number }): void {
    if (size.w <= 0 || size.h <= 0) return;
    this.entries.set(sessionId, {
      mountInFlight: false,
      lastSent: { w: size.w, h: size.h },
      pendingSize: null,
      pendingForceExact: false,
    });
  }

  /** Invalidates pending sync state when a session disconnects, fails, or exits. */
  clear(sessionId?: string): void {
    if (sessionId !== undefined) {
      this.entries.delete(sessionId);
      return;
    }
    this.entries.clear();
  }

  /** Drops sync state for closed tabs no longer present in `activeSessionIds`. */
  retainSessions(activeSessionIds: ReadonlySet<string>): void {
    for (const id of [...this.entries.keys()]) {
      if (!activeSessionIds.has(id)) {
        this.entries.delete(id);
      }
    }
  }

  /** Records a viewport resize or fullscreen change for `sessionId`, preserving exact-sync intent. */
  noteViewport(sessionId: string, next: { w: number; h: number }, forceExact: boolean): void {
    const entry = this.entries.get(sessionId);
    if (!entry) return;
    entry.pendingSize = { w: next.w, h: next.h };
    entry.pendingForceExact = entry.pendingForceExact || forceExact;
  }

  /** Returns the last logical viewport sent for `sessionId`, or `null` if none is tracked. */
  getLastSent(sessionId: string): { w: number; h: number } | null {
    const entry = this.entries.get(sessionId);
    if (!entry || entry.lastSent.w <= 0 || entry.lastSent.h <= 0) return null;
    return { w: entry.lastSent.w, h: entry.lastSent.h };
  }

  /**
   * Completes the cold-mount phase once the host reports `Active`, releasing single-sender
   * ownership and emitting at most one follow-up target if the viewport changed during mount.
   *
   * On Windows DPI > 100%, the host reports physical DPI-scaled pixels in `reportedActiveSize`
   * (with `hiDpi: false`); keep `lastSent` as the logical viewport originally requested so we
   * do not fire a redundant second `configureVirtualDisplay` loop.
   */
  finishMount(
    sessionId: string,
    reportedActiveSize: { w: number; h: number; hiDpi?: boolean } | null,
    liveViewport: { w: number; h: number },
    hostPlatform?: string | null,
  ): { w: number; h: number } | null {
    const entry = this.entries.get(sessionId);
    if (!entry || !entry.mountInFlight) return null;
    entry.mountInFlight = false;
    if (
      reportedActiveSize &&
      reportedActiveSize.w > 0 &&
      reportedActiveSize.h > 0 &&
      !isWindowsDpiScaledReport(reportedActiveSize, entry.lastSent, hostPlatform)
    ) {
      entry.lastSent = { w: reportedActiveSize.w, h: reportedActiveSize.h };
    }
    const force =
      entry.pendingForceExact ||
      liveViewport.w !== entry.lastSent.w ||
      liveViewport.h !== entry.lastSent.h;
    entry.pendingSize = null;
    entry.pendingForceExact = false;
    if (!shouldSyncIpadDisplaySize(entry.lastSent, liveViewport, force)) {
      return null;
    }
    entry.lastSent = { w: liveViewport.w, h: liveViewport.h };
    return { w: entry.lastSent.w, h: entry.lastSent.h };
  }

  /**
   * Called by the debounce timer. Defers while `mountInFlight` is true or host is not yet
   * `Active`; once post-mount, compares pending viewport against `lastSent` (never overwritten by
   * stale host receipts).
   */
  takeDueSync(sessionId: string, isActive: boolean): { w: number; h: number } | null {
    const entry = this.entries.get(sessionId);
    if (!entry || entry.mountInFlight || !isActive || !entry.pendingSize) {
      return null;
    }
    const candidate = entry.pendingSize;
    const forceExact = entry.pendingForceExact;
    entry.pendingSize = null;
    entry.pendingForceExact = false;
    if (!shouldSyncIpadDisplaySize(entry.lastSent, candidate, forceExact)) {
      return null;
    }
    entry.lastSent = candidate;
    return candidate;
  }
}

interface TrackableSession {
  readonly id: string;
  readonly kind?: "desktop" | "terminal";
  readonly application?: boolean;
  state: "connecting" | "live" | "reconnecting" | "waiting" | "closed";
  currentDisplay: number;
  allDisplays?: boolean;
  viewOnly?: boolean;
  virtualDisplay: {
    state: string;
    displayIndex: number | null;
  } | null;
  onConnected: ((s: any) => void) | null;
  configureVirtualDisplay(
    enabled: boolean,
    width?: number,
    height?: number,
    hiDpi?: boolean,
    refreshHz?: number,
    keepWarm?: boolean,
    placement?: string,
  ): void;
  selectDisplay(index: number): void;
  setAllDisplays?(on: boolean): void;
  reconnect?(): void;
}

interface SessionExtendRecord<S> {
  defaultExtend: boolean;
  extendEnabled: boolean;
  followVirtualDisplay: boolean;
  programmaticDepth: number;
  baseOnConnected: ((s: S) => void) | null;
}

/**
 * Per-session iPad virtual-display lifecycle & user-intent tracker:
 * - Idempotently hooks desktop `RemoteSession` instances on initial connect (both `:18443` kiosk
 *   sessions and normal `airhand-web` `ConnectView` reverse-connect sessions) and re-mounts on
 *   `onConnected` reconnects.
 * - Respects in-session user overrides:
 *   - Manual `configureVirtualDisplay(false)` disables auto-extend & resize sync for that session
 *     (until manually re-enabled or reconnected from `"closed"` / opened in a brand-new session).
 *   - Manual `selectDisplay(other)` (e.g. physical Display 0) or `setAllDisplays(true)` pauses
 *     viewport resize sync and `IpadVirtualDisplayAutoSelect` so resizes or `VirtualDisplayReply`
 *     events never fight the user and snap them away from Display 0.
 */
export class IpadSessionExtendTracker<S extends TrackableSession = TrackableSession> {
  private readonly records = new WeakMap<S, SessionExtendRecord<S>>();
  private readonly callbacks: {
    onSessionConnected?: (sess: S) => void;
    onMountRequested?: (sess: S, force: boolean) => void;
    onUserDisabled?: (sess: S) => void;
    onUserEnabled?: (sess: S, width: number, height: number) => void;
    onStopFollowing?: (sess: S) => void;
    onResumeFollowing?: (sess: S) => void;
  };

  constructor(
    callbacks: {
      onSessionConnected?: (sess: S) => void;
      onMountRequested?: (sess: S, force: boolean) => void;
      onUserDisabled?: (sess: S) => void;
      onUserEnabled?: (sess: S, width: number, height: number) => void;
      onStopFollowing?: (sess: S) => void;
      onResumeFollowing?: (sess: S) => void;
    } = {},
  ) {
    this.callbacks = callbacks;
  }

  /** Executes internal auto-mount / auto-select / auto-resize calls without recording a user override. */
  runProgrammatic<T>(sess: S, fn: () => T): T {
    const rec = this.records.get(sess);
    if (!rec) return fn();
    rec.programmaticDepth += 1;
    try {
      return fn();
    } finally {
      rec.programmaticDepth -= 1;
    }
  }

  /** Updates the host-driven extend setting (used by `:18443` live `/api/ipad-launch` polling). */
  setHostExtend(sess: S, extendDisplay: boolean): void {
    const rec = this.records.get(sess);
    if (!rec) return;
    rec.defaultExtend = extendDisplay;
    rec.extendEnabled = extendDisplay;
    rec.followVirtualDisplay = extendDisplay;
  }

  isExtendEnabled(sess: S | null | undefined): boolean {
    if (!sess) return false;
    return this.records.get(sess)?.extendEnabled ?? false;
  }

  shouldFollow(sess: S | null | undefined): boolean {
    if (!sess) return false;
    const rec = this.records.get(sess);
    return Boolean(rec && rec.extendEnabled && rec.followVirtualDisplay);
  }

  shouldSyncViewport(sess: S | null | undefined): boolean {
    if (!sess || sess.allDisplays) return false;
    return this.shouldFollow(sess);
  }

  /**
   * Attaches lifecycle & user-intent hooks to an extendable desktop session once.
   * Returns `true` when newly attached, or `false` if already tracked or ineligible (e.g. single-app).
   */
  attach(sess: S, initialExtend = true): boolean {
    if (!isIpadExtendableSession(sess) || this.records.has(sess)) {
      return false;
    }
    const record: SessionExtendRecord<S> = {
      defaultExtend: initialExtend,
      extendEnabled: initialExtend,
      followVirtualDisplay: initialExtend,
      programmaticDepth: 0,
      baseOnConnected: sess.onConnected,
    };
    this.records.set(sess, record);

    const wrappedOnConnected = (connected: S) => {
      record.baseOnConnected?.(connected);
      this.callbacks.onSessionConnected?.(connected);
      if (record.extendEnabled) {
        this.callbacks.onMountRequested?.(connected, true);
      }
    };
    const desc = Object.getOwnPropertyDescriptor(sess, "onConnected");
    if (!desc || desc.configurable) {
      Object.defineProperty(sess, "onConnected", {
        configurable: true,
        enumerable: desc?.enumerable ?? true,
        get: () => wrappedOnConnected,
        set: (next: ((s: S) => void) | null) => {
          record.baseOnConnected = next === wrappedOnConnected ? record.baseOnConnected : next;
        },
      });
    } else {
      sess.onConnected = wrappedOnConnected;
    }

    const baseConfigure = sess.configureVirtualDisplay.bind(sess);
    sess.configureVirtualDisplay = (
      enabled: boolean,
      width?: number,
      height?: number,
      hiDpi?: boolean,
      refreshHz?: number,
      keepWarm?: boolean,
      placement?: string,
    ) => {
      if (record.programmaticDepth === 0) {
        if (!enabled) {
          record.extendEnabled = false;
          record.followVirtualDisplay = false;
          this.callbacks.onUserDisabled?.(sess);
        } else if (!sess.viewOnly) {
          record.extendEnabled = true;
          record.followVirtualDisplay = true;
          this.callbacks.onUserEnabled?.(sess, width ?? 0, height ?? 0);
        }
      }
      baseConfigure(enabled, width, height, hiDpi, refreshHz, keepWarm, placement);
    };

    const baseSelectDisplay = sess.selectDisplay.bind(sess);
    sess.selectDisplay = (index: number) => {
      if (record.programmaticDepth === 0) {
        const vd = sess.virtualDisplay;
        if (vd?.state === "active" && vd.displayIndex !== null) {
          const nextFollow = index === vd.displayIndex;
          const wasFollowing = record.followVirtualDisplay;
          record.followVirtualDisplay = nextFollow;
          if (!nextFollow) {
            this.callbacks.onStopFollowing?.(sess);
          } else if (!wasFollowing && record.extendEnabled) {
            this.callbacks.onResumeFollowing?.(sess);
          }
        } else {
          record.followVirtualDisplay = false;
          this.callbacks.onStopFollowing?.(sess);
        }
      }
      baseSelectDisplay(index);
    };

    if (typeof sess.setAllDisplays === "function") {
      const baseSetAllDisplays = sess.setAllDisplays.bind(sess);
      sess.setAllDisplays = (on: boolean) => {
        baseSetAllDisplays(on);
        if (record.programmaticDepth === 0) {
          if (on) {
            record.followVirtualDisplay = false;
            this.callbacks.onStopFollowing?.(sess);
          } else {
            const vd = sess.virtualDisplay;
            if (
              record.extendEnabled &&
              vd?.state === "active" &&
              vd.displayIndex !== null &&
              sess.currentDisplay === vd.displayIndex
            ) {
              const wasFollowing = record.followVirtualDisplay;
              record.followVirtualDisplay = true;
              if (!wasFollowing) {
                this.callbacks.onResumeFollowing?.(sess);
              }
            }
          }
        }
      };
    }

    if (typeof sess.reconnect === "function") {
      const baseReconnect = sess.reconnect.bind(sess);
      sess.reconnect = () => {
        if (record.programmaticDepth === 0 && sess.state === "closed") {
          record.extendEnabled = record.defaultExtend;
          record.followVirtualDisplay = record.defaultExtend;
        }
        baseReconnect();
      };
    }

    if (shouldStartIpadVirtualDisplayMount(sess.state, record.extendEnabled)) {
      this.callbacks.onMountRequested?.(sess, false);
    }
    return true;
  }
}
