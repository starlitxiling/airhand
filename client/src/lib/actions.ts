// 跨组件的操作：连接、我的设备、重新打开关闭的会话、关闭控制台 / 切换为被控端（先确认）、全屏。
import { api, toProblem, type QualitySettings, type ResumeToken, type SavedDevice, type WolRelayPeer } from "./api";
import { bestCodec, CODEC_PRIORITY } from "./codec";
import * as devices from "./devices";
import {
  checkWebBuildUpdate,
  getDetectedIpadRefreshHz,
  isIpadMode,
  isIpadWebClient,
  resolveIpadConnectQuality,
} from "./ipad-launch";
import { OS } from "./platform";
import { DEFAULT_PRESET, presetSettings } from "./presets";
import { RemoteSession } from "./session";
import { emptyDraft, store } from "./store";
import type { Workspace } from "./workspaces";

export { fmtCode } from "./devices";

/** 新建连接标签里正在连的会话（关掉这个标签就放弃） */
let pending: RemoteSession | null = null;

/**
 * 怎么连：配对码（对方要求配对时；对方的身份变了、用户确认是重装之后也是重新配对，
 * 配对码认的就是对方，记着的旧公钥不作数，见 airhand_proto::handshake 的"身份"）
 */
export interface OpenOptions {
  pairing?: string | null;
  hostKey?: string | null;
  resume?: ResumeToken | null;
  name?: string | null;
  application?: boolean;
  preferredApp?: string | null;
}

/**
 * 连接控制码为 `code` 的电脑，在新建连接标签里显示进度和错误，连上后这个标签变成会话标签。
 * 已经有这台电脑的桌面标签：切过去（断开了就重新连接）；远程应用允许同时开多个窗口。
 */
export async function openSession(code: string, settings: QualitySettings, opts: OpenOptions = {}): Promise<void> {
  if (api.kind === "web") {
    void checkWebBuildUpdate();
  }
  const st = store.get();
  const dup = !opts.application ? st.sessions.find((s) => !s.application && s.code === code) : undefined;
  if (dup) {
    if (st.view === "new") store.closeDraft();
    store.setView(dup.id);
    if (dup.state === "closed") {
      if (opts.hostKey) dup.hostKey = opts.hostKey;
      if (opts.pairing) dup.pairWith(opts.pairing);
      else dup.reconnect();
    }
    return;
  }
  if (!st.draft) store.newTab();
  if (store.get().draft?.busy) return;
  store.patchDraft({
    digits: code.split(""),
    mode: opts.application ? "application" : "desktop",
    busy: true,
    error: null,
  });
  const decoders = st.decoders ?? [];
  const existing = st.devices.find((d) => d.code === code);
  let initialSettings = settings;
  if (api.kind === "web" && !opts.application && (isIpadMode() || isIpadWebClient())) {
    const fallbackCodec = decoders.length > 0 ? bestCodec(decoders) : settings.codec;
    const refreshHz = await getDetectedIpadRefreshHz();
    initialSettings = resolveIpadConnectQuality(settings, existing?.quality, decoders, fallbackCodec, refreshHz);
  } else if (!settings.codecPinned && decoders.length > 0) {
    if (settings.chroma444 && decoders.includes("h265")) {
      initialSettings = { ...settings, codec: "h265", chroma444: true };
    } else {
      const preferred = bestCodec(decoders);
      if (CODEC_PRIORITY.indexOf(preferred) < CODEC_PRIORITY.indexOf(settings.codec)) {
        initialSettings = { ...settings, codec: preferred };
        if (preferred !== "h265") delete initialSettings.chroma444;
      }
    }
  }
  // 我的设备里有：带着上次的重连凭证连（对方不在线时等它上线，而不是报错），连上之前就显示它的名字；
  // 只认记着的对方公钥（带着配对码时认配对码，连上之后记下对方现在的公钥）；
  // 若调用方显式传入 opts.hostKey（如本机 iPad `/api/ipad-launch`），覆盖陈旧或为空的 saved.hostKey 以命中 LanHub 局域网直连。
  const saved: SavedDevice | undefined = existing
    ? opts.hostKey || opts.resume || opts.name
      ? {
          ...existing,
          hostKey: opts.hostKey || existing.hostKey || null,
          resume: opts.resume ?? existing.resume ?? null,
          name: existing.name || opts.name || code,
        }
      : existing
    : opts.hostKey || opts.resume || opts.name
      ? devices.remember(
          [],
          {
            code,
            name: opts.name || code,
            os: "",
            resume: opts.resume ?? null,
            quality: initialSettings,
            hostKey: opts.hostKey ?? null,
            mouse: "auto",
          },
          Date.now(),
        )[0]
      : undefined;
  const s = new RemoteSession(
    code,
    initialSettings,
    saved,
    opts.pairing,
    "desktop",
    Boolean(opts.application),
    opts.preferredApp ?? null,
  );
  pending = s;
  try {
    await s.open();
    if (pending !== s) {
      // 等待期间关掉了新建连接标签
      s.dispose();
      return;
    }
    store.add(s);
    if (s.application && api.kind === "desktop" && OS === "mac") {
      s.onApplicationClosed = () => store.remove(s.id);
    }
    // 连上了就记进我的设备（在等对方上线的，等连上时再记）；之后每次重连、改画质也更新
    if (s.sid !== null) {
      rememberSession(s);
      rememberHostMac(s);
    }
    s.onConnected = (sess) => {
      rememberSession(sess);
      rememberHostMac(sess);
    };
    s.onHostMac = rememberHostMac;
    s.onSettingsChange = rememberQuality;
    s.onInputSettingsChange = rememberInputSettings;
  } catch (e) {
    s.dispose();
    if (pending === s) store.patchDraft({ busy: false, error: toProblem(e) });
  } finally {
    if (pending === s) pending = null;
  }
}

/** 关闭新建连接标签（正在连接就放弃） */
export function closeDraft() {
  const st = store.get();
  if (!st.draft || st.sessions.length === 0) return;
  pending = null;
  store.closeDraft();
}

/** 关闭标签：会话标签 = 断开连接，新建连接标签 = 放弃输入 */
export function closeTab(view: string) {
  if (view === "new") closeDraft();
  else if (view !== "grid") store.remove(view);
}

/** 重新打开最近关闭的会话（Ctrl+Shift+T） */
export function reopenLast() {
  const r = store.get().recent[0];
  if (!r) return;
  store.newTab();
  void openSession(r.code, r.settings, { application: r.application });
}

/** Sequentially restores all devices and remote apps recorded in a workspace snapshot. */
export async function restoreWorkspace(ws: Workspace): Promise<void> {
  const st = store.get();
  const codec = bestCodec(st.decoders);
  for (const item of ws.items) {
    const saved = store.get().devices.find((d) => d.code === item.code);
    const quality = item.preset
      ? presetSettings(item.preset, codec)
      : saved?.quality ?? presetSettings(DEFAULT_PRESET, codec);
    await openSession(item.code, quality, {
      hostKey: saved?.hostKey ?? item.hostKey ?? null,
      resume: saved?.resume ?? null,
      name: saved ? devices.deviceTitle(saved) : item.name,
      application: item.mode === "application",
      preferredApp: item.preferredApp ?? null,
    });
  }
}

// ── 我的设备 ──

/** 读出保存的设备（打开控制台时） */
export async function loadDevices() {
  const list = await api.loadDevices().catch((e) => {
    console.warn("can't load the saved devices", e);
    return null;
  });
  // 读的时候控制台里可能已经记下了新连上的（很少见）：合在一起
  const now = store.get().devices;
  const merged = list ? devices.sortDevices([...now, ...list.filter((d) => !now.some((x) => x.code === d.code))]) : now;
  store.setDevices(merged.slice(0, devices.MAX_DEVICES), list !== null);
  if (list && now.length > 0) saveDevices();
}

/** 保存：一次只存一份，存的时候取最新的列表（连续几次变化只存最后一次，也不会旧的盖掉新的） */
let saving: Promise<void> = Promise.resolve();
let dirty = false;
/** 还没存完的次数 */
let unsaved = 0;

function saveDevices() {
  if (!store.get().devicesSaved) return;
  dirty = true;
  unsaved++;
  saving = saving.then(async () => {
    try {
      if (!dirty) return;
      dirty = false;
      await api.saveDevices(store.get().devices).catch((e) => console.warn("can't save the devices", e));
    } finally {
      unsaved--;
    }
  });
}

function setDevices(list: SavedDevice[]) {
  if (list === store.get().devices) return;
  store.setDevices(list);
  saveDevices();
}

/** 连上了：记下这台电脑（名字、系统、重连凭证、画质、鼠标模式、偏好、时间） */
export function rememberSession(s: RemoteSession) {
  const seen = {
    code: s.code,
    name: s.hostName,
    os: s.hostOs,
    resume: s.resumeToken,
    quality: s.settings,
    hostKey: s.hostKey,
    mouse: s.application ? undefined : s.mouseMode,
    ...(s.swapCtrlCommandPreference !== undefined ? { swapCtrlCommand: s.swapCtrlCommandPreference } : {}),
    ...(s.invertScrollPreference !== undefined ? { invertScroll: s.invertScrollPreference } : {}),
    ...(s.autoPrivacyPreference !== undefined ? { autoPrivacy: s.autoPrivacyPreference } : {}),
    ...(s.lockOnDisconnectPreference !== undefined ? { lockOnDisconnect: s.lockOnDisconnectPreference } : {}),
    ...(s.muteHostAudioPreference !== undefined ? { muteHostAudio: s.muteHostAudioPreference } : {}),
    ...(s.autoUnlockPreference !== undefined ? { autoUnlock: s.autoUnlockPreference } : {}),
  };
  setDevices(devices.remember(store.get().devices, seen, Date.now()));
}

/** 画质改了：下次用同样的画质连（只更新已经记下的） */
function rememberQuality(s: RemoteSession) {
  setDevices(devices.patchDevice(store.get().devices, s.code, { quality: s.settings }));
}

/** 收到被控端上报的主物理网卡 MAC：若尚未保存则自动补齐（不覆盖用户手动配置） */
function rememberHostMac(s: RemoteSession) {
  if (!s.hostMac) return;
  setDevices(devices.autoSaveDeviceMac(store.get().devices, s.code, s.hostMac));
}

/** 输入与会话偏好按设备记住（只更新已经记下的） */
function rememberInputSettings(s: RemoteSession) {
  setDevices(
    devices.patchDevice(store.get().devices, s.code, {
      mouse: s.mouseMode,
      ...(s.swapCtrlCommandPreference !== undefined ? { swapCtrlCommand: s.swapCtrlCommandPreference } : {}),
      ...(s.invertScrollPreference !== undefined ? { invertScroll: s.invertScrollPreference } : {}),
      ...(s.autoPrivacyPreference !== undefined ? { autoPrivacy: s.autoPrivacyPreference } : {}),
      ...(s.lockOnDisconnectPreference !== undefined ? { lockOnDisconnect: s.lockOnDisconnectPreference } : {}),
      ...(s.muteHostAudioPreference !== undefined ? { muteHostAudio: s.muteHostAudioPreference } : {}),
      ...(s.autoUnlockPreference !== undefined ? { autoUnlock: s.autoUnlockPreference } : {}),
    }),
  );
}

export const setDeviceAutoUnlock = (code: string, autoUnlock: boolean) =>
  setDevices(devices.patchDevice(store.get().devices, code, { autoUnlock }));

export const renameDevice = (code: string, name: string) =>
  setDevices(devices.renameDevice(store.get().devices, code, name));
export function setDeviceMac(code: string, mac: string | undefined): boolean {
  const res = devices.setDeviceMac(store.get().devices, code, mac);
  if (!res.ok) return false;
  setDevices(res.list);
  return true;
}
export const forgetDevice = (code: string) => setDevices(devices.forgetDevice(store.get().devices, code));
export const restoreDevice = (d: SavedDevice) => setDevices(devices.restoreDevice(store.get().devices, d));

/** 收集其他已保存设备的有效重连凭证作为跨网代发 WOL 候选节点（排除目标自身） */
export function wolRelayPeers(targetCode: string): WolRelayPeer[] {
  const targetDigits = targetCode.replace(/\D/g, "");
  const peers: WolRelayPeer[] = [];
  for (const d of store.get().devices) {
    const digits = d.code.replace(/\D/g, "");
    if (!digits || digits === targetDigits || !d.resume?.length) continue;
    const code = Number(digits);
    if (!Number.isInteger(code) || code < 100_000 || code > 999_999) continue;
    peers.push({ code, resume: d.resume });
    if (peers.length >= 16) break;
  }
  return peers;
}

/**
 * 唤醒目标设备：本机直发局域网 WOL 魔术包（若在同局域网立刻生效），
 * 并同时通过中转服务器请其他在线的已配对设备跨网代发（在家留有在线 Mac/手机时外网也能唤醒）。
 */
export async function wakeDeviceWithRelay(
  mac: string,
  targetCode: string,
): Promise<{ local: boolean; forwarded: number }> {
  const relays = wolRelayPeers(targetCode);
  const localTask = api.sendWol ? api.sendWol(mac) : null;
  const relayTask = api.wakeRelay && relays.length > 0 ? api.wakeRelay(mac, relays) : null;
  if (!localTask && !relayTask) {
    throw new Error("Wake-on-LAN isn't available here");
  }
  const [localRes, relayRes] = await Promise.allSettled([
    localTask ?? Promise.resolve(undefined),
    relayTask ?? Promise.resolve({ forwarded: 0 }),
  ]);
  const localOk = Boolean(localTask) && localRes.status === "fulfilled";
  const forwarded = relayTask && relayRes.status === "fulfilled" ? relayRes.value.forwarded : 0;
  if (!localOk && forwarded === 0) {
    if (localTask && localRes.status === "rejected") throw localRes.reason;
    if (relayTask && relayRes.status === "rejected") throw relayRes.reason;
    throw new Error("no online paired device could relay WOL");
  }
  return { local: localOk, forwarded };
}

/** 等正在保存的存完（关闭控制台之前） */
const devicesSaved = () => Promise.race([saving, new Promise((r) => setTimeout(r, 1500))]);

/** 键盘回到当前会话的远程画面（关掉主菜单之后等） */
export function focusActive() {
  const st = store.get();
  st.sessions.find((s) => s.id === st.view)?.focus();
}

/** 新建连接标签：清空输入 */
export function resetDraft() {
  store.patchDraft(emptyDraft());
}

// ── 关闭控制台 / 切换为被控端 ──

/** 还连着（或者在等、在重连）的会话数：为 0 时关闭控制台不会丢掉什么，不用问 */
const activeSessions = () => store.get().sessions.filter((s) => s.state !== "closed").length;

/**
 * 窗口要关闭了（标题栏的关闭按钮、任务栏、Alt+F4、macOS 的红灯，见 App 里的 onCloseRequested）：
 * 关闭控制台 = 断开所有会话、回到被控端模式，有会话时先问一下。返回 true 表示直接关
 */
export function allowClose(): boolean {
  const n = activeSessions();
  if (n > 0) {
    store.setConfirm({ kind: "close", sessions: n });
    return false;
  }
  // 我的设备还没存完：存完再关
  if (unsaved > 0) {
    void devicesSaved().then(() => api.frame?.destroy());
    return false;
  }
  return true;
}

/** 切换为被控端（关闭控制台）。有会话时先问一下 */
export function requestToHost() {
  const n = activeSessions();
  if (n === 0) return void quit("toHost");
  store.setConfirm({ kind: "toHost", sessions: n });
}

/** 用户确认之后 */
export async function quit(kind: "close" | "toHost") {
  store.setConfirm(null);
  await devicesSaved();
  if (kind === "toHost" || !api.frame) await api.switchToHost();
  else await api.frame.destroy();
}

// ── 全屏 ──

// Keyboard Lock API：全屏时捕获 Win、Alt+Tab 等系统快捷键并发送给远端
type KeyboardLock = { lock?: (codes?: string[]) => Promise<void>; unlock?: () => void };
const keyboardApi = () => (navigator as Navigator & { keyboard?: KeyboardLock }).keyboard;

// macOS 桌面版只用窗口全屏：WKWebView 不支持键盘锁定，网页全屏没有用处，
// 而且 WebKit 会把网页挪进它自己的全屏窗口，再加上窗口全屏就成了两个全屏空间
const WEB_FULLSCREEN = !(api.frame && OS === "mac");

// Safari/iPadOS WebKit Fullscreen compatibility helpers.
type WebkitDocument = Document & {
  webkitFullscreenElement?: Element | null;
  webkitFullscreenEnabled?: boolean;
  webkitExitFullscreen?: () => Promise<void> | void;
};
type WebkitElement = HTMLElement & {
  webkitRequestFullscreen?: () => Promise<void> | void;
};

/** Returns whether the browser currently has an active fullscreen element (standard or WebKit). */
export function isWebFullscreen(): boolean {
  if (typeof document === "undefined") return false;
  const doc = document as WebkitDocument;
  return Boolean(doc.fullscreenElement || doc.webkitFullscreenElement);
}

/**
 * Returns whether this document supports and allows entering HTML fullscreen (standard or WebKit),
 * honoring `document.fullscreenEnabled` / `webkitFullscreenEnabled`.
 */
export function canWebFullscreen(): boolean {
  if (typeof document === "undefined") return false;
  const doc = document as WebkitDocument;
  if (doc.fullscreenEnabled === false || doc.webkitFullscreenEnabled === false) return false;
  const el = document.documentElement as WebkitElement;
  return typeof el.requestFullscreen === "function" || typeof el.webkitRequestFullscreen === "function";
}

/** 进入 / 退出全屏（网页全屏 + 键盘锁定 + 窗口全屏）。可以重复调用 */
export async function applyFullscreen(on: boolean) {
  if (WEB_FULLSCREEN && on) {
    // 先进入网页全屏（Keyboard Lock 的前提），再让窗口全屏；同时兼容 iPadOS Safari webkitRequestFullscreen
    if (!isWebFullscreen()) {
      const el = document.documentElement as WebkitElement;
      const req = el.requestFullscreen
        ? () => el.requestFullscreen()
        : el.webkitRequestFullscreen
          ? () => el.webkitRequestFullscreen!()
          : null;
      if (req) {
        try {
          await req();
        } catch {}
      }
    }
    await keyboardApi()?.lock?.().catch(() => {});
  } else if (WEB_FULLSCREEN) {
    keyboardApi()?.unlock?.();
    if (isWebFullscreen()) {
      const doc = document as WebkitDocument;
      const exit = doc.exitFullscreen
        ? () => doc.exitFullscreen()
        : doc.webkitExitFullscreen
          ? () => doc.webkitExitFullscreen!()
          : null;
      if (exit) {
        try {
          await exit();
        } catch {}
      }
    }
  }
  await api.setWindowFullscreen(on).catch(() => {});
}

export async function toggleFullscreen() {
  const next = !store.get().immersive;
  store.setImmersive(next);
  await applyFullscreen(next);
}

