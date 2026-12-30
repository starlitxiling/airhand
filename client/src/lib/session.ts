// 远程会话：输入采集 + 光标同步 + 自动重连；画面和声音在控制台的 Worker 里解码、绘制（见 console.ts）。
//
// 性能要点：
// * 画面是被控端打好的媒体包，经 WebSocket 原样进到 Worker（桌面版和网页版一样，零 JSON），
//   读一下头就把码流切片交给 VideoDecoder，画到 OffscreenCanvas 上：主线程忙的时候也不耽误；
// * 鼠标三种模式（自动 / 桌面 / 游戏，见 input.ts），按设备记住：自动模式在被控端隐藏光标时（游戏里转视角等）
//   改发相对移动并锁定本机指针；游戏模式一直这样，并让被控端把光标画进画面里（QualitySettings.drawCursor）；
// * 解码器 optimizeForLatency，帧解码后立即绘制到 desynchronized Canvas，不排队等 vsync；
// * 鼠标移动按 8ms 合并，按键/点击立即发送；
// * 不可见的会话自动降到 5fps，节省带宽与对端 CPU；
// * 画面只缩放一次：按画面在窗口里显示的大小请求分辨率，收到后按 1:1 显示（见 fit.ts）；
// * 多屏（可选，默认只看一个显示器）：同时看对方的好几个显示器，每个显示器一路画面、一个 canvas，
//   按它们在对方桌面上的位置拼在一起（见 screens.ts），鼠标在哪一块上就操作哪个显示器；
// * 弹出窗口（可选）：多屏时可以把其中一个显示器放到单独的窗口里（本机也有好几个显示器时一个窗口放一个，各自全屏，
//   见 popout.ts）。那一路画面的 canvas 换到那个窗口里，还是同一个 Worker 画；主窗口里拼的是剩下的几路，至少留一路；
// * 画面增强（可选）：要放大时在 Worker 里用显卡放大、锐化，canvas 就是显示的大小（见 enhance.ts）；
// * 只有当前正在查看的会话播放声音，其余会话通知被控端停止采集声音；
// * 本机麦克风（可选，默认关）：也只发给当前正在查看的会话，被控端放进它的虚拟麦克风（见 mic.ts）；
// * 本机的手柄（对方说了能接时，默认开）：只交给正在操作的会话，对方插成虚拟的 Xbox 360 手柄，游戏让它震动时这里跟着震（见 gamepad.ts）；
// * 音画同步（可选）：按采集时间把画面推迟到与声音对齐后再解码显示，见 avsync.ts（也在 Worker 里）。
import {
  api,
  toProblem,
  type AppWindow,
  type ApplicationState,
  type Codec,
  type Command,
  type DisplayInfo,
  type InputEvent,
  type MouseMode,
  type NativeKeyEvent,
  type Problem,
  type QualitySettings,
  type ResumeToken,
  type SavedDevice,
  type SessionEvent,
  type HostMuteState,
  type MicDriverState,
  type MicState,
  type Platform,
  type PowerAction,
  type PrivacyState,
  type GamepadSupport,
  type StreamView,
  type SystemAction,
  type SystemStatusReply,
  type UnlockResult,
  type FileEntry,
  type FileError,
  type KvmEdge,
  type VirtualDisplayReply,
} from "./api";
import { download as downloadFiles, LocalFiles, type TransferProgress } from "./files";
import * as media from "./media";
import { AudioOutput } from "./audio";
import { MicCapture, type MicError } from "./mic";
import { applyMicCaptureCompleted } from "./mic-logic";
import { ConnectionAttempt } from "./connection-attempt";
import { isUnicastMac, normalizeMac } from "./devices";
import { RemoteInput, type DisplayShortcutAction } from "./input";
import { isIpadMode, isIpadWebClient } from "./ipad-launch";
import { gamepads, MAX_PADS, type GamepadTarget } from "./gamepad";
import type { AvSyncStats } from "./avsync";
import { bestCodec, codecUsable } from "./codec";
import type { MediaView } from "./console";
import { RECOVERS, type SessionNotice } from "./messages";
import { OS, type Os } from "./platform";
import { CODEC_LABEL } from "./presets";
import { store } from "./store";
import {
  buildAppDisplayInfo, isStandaloneMacApp, isValidApplicationHello,
  resolveApplicationEvent, resolveApplicationHandoff, resolvePreferredAppAction,
} from "./session-app";
import { recordQuickApp } from "./workspaces";
import {
  applyRecheckResult, applyUnlockResult, applyUnlockSecretCheck, canRunManualUnlock,
  classifyUnlockError, extractUnlockError, reconcileSystemStatus, supportsUnlockPlatform,
} from "./session-unlock";
import { fitSize, viewMaxShort } from "./fit";
import { renderPlan, type Area, type EnhanceLevel } from "./enhance";
import {
  decideStreamCanvasReplacement,
  hitTest,
  layoutTiles,
  placeDisplays,
  type LayoutTileMode,
  type Rect,
} from "./screens";
import { Popout } from "./popout";
import { t } from "./i18n";
import { ViewScroll } from "./scroll-style";

/** waiting = 对方掉线了，等它重新上线（服务器会通知，见 hostOnline） */
export type SessionState = "connecting" | "live" | "reconnecting" | "waiting" | "closed";
type VideoMode = "active" | "background" | "paused";
export type ScaleMode = "fit" | "native";
export const SCALE_MODES: ScaleMode[] = ["fit", "native"];
/** 本地放大的倍率（原始大小的几倍，显示方式菜单里列的几档）：只放大控制端已收到的画面，不改变被控端的分辨率 */
export const ZOOM_LEVELS = [1.5, 2, 2.5, 3, 3.5, 4] as const;
const MAX_ZOOM = ZOOM_LEVELS[ZOOM_LEVELS.length - 1];
export type AllDisplaysFit = "fit" | "panHeight";
export interface TileRect {
  /** 对方显示器的序号（DisplayInfo.index） */
  index: number;
  left: number;
  top: number;
  width: number;
  height: number;
}
export type DisplayToastEvent = { kind: "display"; index: number } | { kind: "all"; on: boolean };
export type TermSessionEvent = Extract<SessionEvent, { type: "termOpened" | "termOutput" | "termExited" }>;

export interface Stats {
  fps: number;
  kbps: number;
  rttMs: number | null;
  width: number;
  height: number;
  decodeMs: number;
  /** Worker 实际呈现到画布的帧率（可用时优先于网络接收 fps 显示） */
  presentFps?: number;
  /** 画面是从直连来的（不经过服务器） */
  direct: boolean;
}

export interface EncoderState {
  codec: Codec;
  name: string;
  hardware: boolean;
  width: number;
  height: number;
  chroma444?: boolean;
}

const BACKGROUND_FPS = 5;
const MIN_BITRATE_KBPS = 100;
/** 一个会话最多同时看几个显示器（airhand_proto::MAX_STREAMS） */
const MAX_STREAMS = 4;
/** 一个光标形状按几种比例生成的 CSS 留着（主窗口和弹出窗口里的比例可能不一样） */
const MADE_CURSORS = 4;
/** 宿主尚未发送光标形状时的默认箭头 SVG 兜底（20×24，热点 (2, 2)，高对比白边黑底） */
const DEFAULT_CURSOR_SVG =
  `url("data:image/svg+xml;utf8,${encodeURIComponent(
    '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="24" viewBox="0 0 20 24"><path d="M2 2L2 20L6.8 15.6L10.3 22.4L13.1 21L9.6 14.2L16.4 14.2Z" fill="#000" stroke="#fff" stroke-width="1.6" stroke-linejoin="round"/></svg>',
  )}")`;
const DEFAULT_CURSOR_W = 20;
const DEFAULT_CURSOR_H = 24;
const DEFAULT_CURSOR_HX = 2;
const DEFAULT_CURSOR_HY = 2;
/** 本机触控 / Apple Pencil / 鼠标主动操作期间抑制宿主回显坐标的时长（毫秒） */
const LOCAL_POINTER_SUPPRESS_MS = 220;
/** 显示区域的大小停下来这么久才按新大小请求分辨率（拖动窗口边框时不要每一下都让对方重建编码器） */
const VIEW_LIMIT_DELAY_MS = 400;
const MAX_RETRIES = 30;
/** 等对方上线时，保险起见每隔这么久也试一次（正常情况下服务器会在对方上线时马上通知） */
const WAIT_CHECK_MS = 60_000;
/** 没连上服务器（网页版还有控制端服务）时多久试一次；连上时马上会试（serverConnected） */
const NO_SERVER_RETRY_MS = 5_000;
/** 非侵入式瞬态提示（如 macOS 系统隐私弹窗提示）自动消失时长（毫秒） */
const TRANSIENT_NOTICE_MS = 6_000;
/** 不可被瞬态提示覆盖的高优先级持久故障提示 */
const PERSISTENT_FAILURE_NOTICES = new Set<SessionNotice["kind"]>([
  "missingPermissions",
  "captureFailed",
  "h264Undecodable",
  "noDisplays",
]);
/**
 * 服务器的明确回答：自动重试只会被当成在猜控制码。
 * kicked：重连凭证作废了（对方断开过所有控制端，或者换了控制码），连上过的会话不再自动重连（见 connect）。
 * 端到端握手的问题要用户决定：对方的身份变了（信任新的身份？）、要配对码、版本不兼容
 */
const GIVE_UP = new Set<Problem["kind"]>([
  "codeNotFound", "rateLimited", "invalidCode", "kicked",
  "hostKeyChanged", "pairingRequired", "pairingFailed", "pairingUnavailable", "peerIncompatible",
  "applicationUnavailable",
]);
/** 与服务器（网页版还有控制端服务）的连接断了：等重新连上再试，不计入重试次数 */
const NO_SERVER = new Set<Problem["kind"]>(["notConnected", "serverLost", "serverUnreachable", "consoleLost"]);

let nextId = 1;

const ALL_DISPLAYS_FIT_KEY = "airhand:allDisplaysFit";
const EDGE_SWITCH_KEY = "airhand:edgeSwitch";
const PHONE_SHORTCUTS_KEY = "airhand:phoneMouseShortcuts";

const MIC_DEVICE_KEY = "airhand.mic.deviceId";

function readSessionPref(key: string): string | null {
  try {
    return typeof sessionStorage !== "undefined" ? sessionStorage.getItem(key) : null;
  } catch {
    return null;
  }
}

function writeSessionPref(key: string, val: string) {
  try {
    if (typeof sessionStorage === "undefined") return;
    if (val) sessionStorage.setItem(key, val);
    else sessionStorage.removeItem(key);
  } catch {
    // 忽略无痕/受限环境写入错误
  }
}

function readPref(key: string): string | null {
  try {
    return typeof localStorage !== "undefined" ? localStorage.getItem(key) : null;
  } catch {
    return null;
  }
}

function writePref(key: string, value: string) {
  try {
    if (typeof localStorage !== "undefined") localStorage.setItem(key, value);
  } catch {
    /* 隐私模式或无 DOM 测试环境可能不可写 localStorage */
  }
}

/** 本机与被控端跨越 macOS ↔ Windows / Linux 时，可启用 Ctrl ↔ Command 互换 */
export function isCrossPlatformMac(hostPlatform: Platform | null, localOs: Os = OS): boolean {
  if (!hostPlatform || hostPlatform === "android") return false;
  return (localOs === "mac") !== (hostPlatform === "mac");
}

/** 是否运行在 iPad 网页端或无线扩展副屏模式下（`#ipad=1`、`:18443` `<meta>` 或 iPad Safari / Web App） */
function isIpadDisplayMode(): boolean {
  if (typeof isIpadMode === "function" && isIpadMode()) return true;
  if (api.kind === "web" && typeof isIpadWebClient === "function" && isIpadWebClient()) return true;
  if (typeof location !== "undefined" && typeof location.hash === "string") {
    const raw = location.hash.startsWith("#") ? location.hash.slice(1) : location.hash;
    if (new URLSearchParams(raw).get("ipad") === "1") return true;
  }
  if (typeof document !== "undefined" && typeof document.querySelector === "function") {
    return Boolean(document.querySelector('meta[name="airhand-ipad-display"][content="1"]'));
  }
  return false;
}

export class RemoteSession implements GamepadTarget {
  readonly id = `s${nextId++}`;
  readonly kind: "desktop" | "terminal";
  /** 应用和桌面共享画面/输入/重连机制，但在握手时就分开，不能通过选屏切换。 */
  readonly application: boolean;
  appState: ApplicationState | null = null;
  appWindows: AppWindow[] = [];
  appWindow: AppWindow | null = null;
  supportsDedicated = false;
  dedicated = false;

  setDedicated(enabled: boolean) {
    this.dedicated = enabled && this.supportsDedicated;
    this.emit();
  }
  appReady = false;
  appPopupBlocked = false;
  appPopupTimedOut = false;
  appSeparate = true;
  preferredApp: string | null = null;
  preferredAppMiss: string | null = null;
  onApplicationClosed?: () => void;
  private appFirstSeq?: number;
  private activeAppWindows: AppWindow[] = [];
  private appFirstSeqs: (number | undefined)[] = [];
  private closingChildUntil = new Map<number, number>();
  private focusedAppWindowId: number | null = null;
  private popoutFocusHandlers = new Map<string, () => void>();
  readonly code: string;
  /** 画面：包着每一路画面的 canvas（只看一个显示器时只有一个）。键盘焦点、鼠标事件、锁定指针都在它上面 */
  readonly screen: HTMLDivElement;

  state: SessionState = "connecting";
  /** 上次断开的原因（显示时才变成文字，见 messages.ts） */
  closedReason: Problem | null = null;
  sid: number | null = null;
  hostName = "";
  hostOs = "";
  hostVersion = "";
  displays: DisplayInfo[] = [];
  /** 第 0 路画面是哪个显示器 */
  currentDisplay = 0;
  /** 对方现在每一路画面是哪个显示器（第 i 项是第 i 路） */
  shown: number[] = [0];
  /** 对方最多能同时发几路画面（hello 之前不知道，当作 1） */
  maxStreams = 1;
  /** 同时看对方所有的显示器（用户开关，默认只看一个） */
  allDisplays = false;
  hostCodecs: Codec[] = ["h264"];
  /** 被控端硬件编码器是否支持 HEVC 4:4:4 全色度模式 */
  hostChroma444 = false;
  /** 被控端是否支持原生压感笔注入（iPad Apple Pencil） */
  hostStylus = false;
  /** 被控端是否支持独立的 120Hz 物理光标位置数据报（用于前端 GPU 叠加层） */
  hostCursorPos = false;
  /** 对方报告的平台（hello 之前为 null，这时按 hostOs 猜） */
  hostPlatform: Platform | null = null;
  /** 对方支持的系统操作（手机的返回、主页……）；电脑为空 */
  hostActions: SystemAction[] = [];
  encoder: EncoderState | null = null;
  stats: Stats = { fps: 0, kbps: 0, rttMs: null, width: 0, height: 0, decodeMs: 0, direct: false };
  /** 画面上方的提示（显示时才变成文字，见 messages.ts） */
  notice: SessionNotice | null = null;
  private noticeTimer: number | undefined;
  /** 被控端为什么采集不到声音（英文技术信息）；正常、或者没开声音时为 null */
  audioError: string | null = null;
  settings: QualitySettings;
  scaleMode: ScaleMode = "fit";
  /** 本地放大收到的画面；不改变被控端的编码分辨率 */
  zoom = 1;
  /** 双向同步剪贴板文本 */
  clipboardSync = true;
  /** 播放远程声音（用户开关；实际只在当前查看的会话上播放） */
  audioEnabled = true;
  /** 音画同步开关（用户设置；实际只在播放声音时生效） */
  avSync = false;
  /** 对方能不能接本机的麦克风（hello 之后对方会说）；对方的版本旧、还没说时为 null：不显示麦克风 */
  micState: MicState | null = null;
  /** 对方打不开虚拟麦克风的原因（英文技术信息） */
  micDetail: string | null = null;
  /** macOS 被控端系统级虚拟麦克风驱动状态（仅 ready 时可自动切换系统默认输入；其余为兼容模式或非 macOS） */
  micDriverState: MicDriverState | null = null;
  /** 对方是否支持远程一键安装或升级虚拟麦克风驱动 */
  canInstallMicDriver = false;
  /** 最近一次远程驱动安装/升级/重载的失败原因（再次点击或驱动就绪时清除） */
  micDriverError: string | null = null;
  /** 已向对方发出驱动安装/升级/重载命令、等待结果返回 */
  micDriverBusy = false;
  /** 把本机麦克风发给对方（用户开关，默认关；实际只在当前查看的会话上发） */
  micEnabled = false;
  /** 本机采集不了麦克风的原因（用户再打开时清掉） */
  micError: MicError | null = null;
  /** Preferred local input device ID for this console window (empty string = system default). */
  micDeviceId: string = readSessionPref(MIC_DEVICE_KEY) ?? "";
  /** Actual active track deviceId returned by getUserMedia (may differ from micDeviceId on fallback). */
  micActiveDeviceId: string | null = null;
  /** Actual active track label returned by getUserMedia. */
  micActiveLabel: string | null = null;
  /** True when preferred micDeviceId was unavailable and capture fell back to system default. */
  micFallbackNotice = false;
  /** 对方能不能开启防窥隐私屏（hello 之后对方会说）；旧版本还没说时为 null：不显示按钮 */
  privacyState: PrivacyState | null = null;
  /** 对方开启防窥隐私屏失败的原因（英文技术信息） */
  privacyDetail: string | null = null;
  /** 对方被控端外放静音状态（hello 之后对方会说）；旧版本还没说时为 null：不显示开关 */
  hostMuteState: HostMuteState | null = null;
  /** 对方外放静音失败的原因（英文技术信息） */
  hostMuteDetail: string | null = null;
  /** 对方能不能接本机的手柄（hello 之后对方会说）；对方不能接（手机、版本旧）、还没说时为 null：不发手柄 */
  gamepadState: GamepadSupport | null = null;
  /** 对方插不上虚拟手柄的原因（英文技术信息） */
  gamepadDetail: string | null = null;
  /** 把本机的手柄插到对方电脑上（用户开关，默认开；实际只在正在操作的会话上） */
  gamepadEnabled = true;
  /** 观看模式（旁观防误触：拦截键鼠、触摸与剪贴板写入） */
  viewOnly = false;
  /** 主窗口沉浸全屏且无浮层时允许鼠标滑入自动聚焦 */
  hoverFocusMain = false;
  /** 被控端按需虚拟扩展副屏状态（macOS CGVirtualDisplay） */
  virtualDisplay: VirtualDisplayReply | null = null;
  /** 当前通过"在副屏全屏借用"弹出的显示器名称（允许单显示器被控端整屏借出到副屏） */
  borrowedDisplayName: string | null = null;
  borrowCreatedVirtual = false;
  borrowWokeSecondary = false;
  /** 当前通过"竖屏小窗 (PiP)"弹出的手机显示器名称（允许单屏 Android 整屏弹出） */
  phonePopoutName: string | null = null;
  private lastPhonePopoutOrientation: "portrait" | "landscape" | null = null;
  /** 控 Android 手机时的鼠标快捷键开关（右键/侧键=返回，中键=主页，Esc=返回） */
  mousePhoneShortcuts: boolean = readPref(PHONE_SHORTCUTS_KEY) !== "0";
  /** 被控端最新锁屏 / UAC / CapsLock 状态（仅 Windows / macOS 且桌面端启用加密凭据库时轮询） */
  systemStatus: SystemStatusReply | null = null;
  /** 本机加密凭据库中是否已为当前设备保存解锁密码/PIN（绝不含明文） */
  hasUnlockSecret = false;
  /** 正在执行一次加密解锁 */
  unlockBusy = false;
  private checkingLock = false;
  /** 最近一次解锁错误信息（或熔断提示） */
  unlockError: string | null = null;
  /** 当前设备的 1 次失败熔断器是否已被触发（更新/删除凭据后清除） */
  unlockLatched = false;
  private autoUnlockPref: boolean | undefined;
  /** 用户已经打开手动解锁表单；在提交或取消前禁止状态轮询抢先走自动解锁。 */
  private manualUnlockPending = false;
  private statusPollTimer: ReturnType<typeof setInterval> | undefined;
  private statusLegacyTimer: ReturnType<typeof setTimeout> | undefined;
  private statusSupported: boolean | null = null;
  private statusReqSeq = 1;
  /** MF-1 兼容保护：仅在刚连入已锁屏或刚由本控制端主动锁屏后自动解锁，绝不因会话中途状态跳变（如旧端 UAC）误触发 */
  private entryLockChecked = false;
  private justLockedLocally = false;
  /** 键鼠跨屏直控（Edge KVM：对方亮着自己的物理小屏，共用本机键鼠与剪贴板） */
  kvmMode: { edge: KvmEdge; captured: boolean; pauseVideo: boolean; wakeHostInternal: boolean } | null = null;
  private termListeners = new Set<(ev: TermSessionEvent) => void>();
  /** 对方复制的文件（网页版：等用户点下载，见 files.ts）；没有时为 null */
  remoteFiles: { clip: number; items: FileEntry[] } | null = null;
  /** 正在把对方复制的文件取下来：已经取了多少、一共多少（字节） */
  download: { done: number; total: number } | null = null;
  /** 正在进行的文件传输详细进度（用于底部悬浮进度条）；没有时为 null */
  fileTransfer: TransferProgress | null = null;
  private fileTransferAbort: AbortController | null = null;
  /** 音画同步统计（约每秒更新） */
  syncStats: AvSyncStats = { skewMs: null, videoDelayMs: 0, extraMs: 0 };
  retries = 0;
  /** 会话已进入 live 且首帧画面已渲染稳定（用于连接遮罩平滑淡出，掩盖初始建流/切分辨率闪烁） */
  videoReady = false;
  private revealTimer: number | undefined;
  private renegotiating = false;
  private lastSentSettings: QualitySettings | null = null;
  /** 这个标签里连上过：之后重连凭证作废了（对方断开过所有控制端）就不再自动重连，见 connect */
  private connectedOnce = false;

  /** 连上了（第一次和每次重连）：记进我的设备 */
  onConnected: ((s: RemoteSession) => void) | null = null;
  /** 收到被控端在 hello 中上报的主物理网卡 MAC（规范化后的单播地址） */
  hostMac: string | null = null;
  onHostMac: ((s: RemoteSession) => void) | null = null;
  /** 画质设置变了：记进我的设备，下次用同样的画质连 */
  onSettingsChange: ((s: RemoteSession) => void) | null = null;
  /** 按设备记住的显式偏好（undefined = 尚未显式设置，跨平台默认开启） */
  private swapCtrlCommandPref: boolean | undefined;
  /** 按设备记住的滚轮反转显式偏好（undefined = 尚未显式设置，默认关闭） */
  private invertScrollPref: boolean | undefined;
  /** 按设备记住的"连接时自动开启隐私屏"偏好（undefined = 尚未显式设置，默认关闭） */
  private autoPrivacyPref: boolean | undefined;
  /** 本次连接是否已处理过首次隐私屏状态（防止对方本机退出后在同一次会话内再次自动开启） */
  private autoPrivacyApplied = false;
  /** 按设备记住的"断开后自动锁屏"偏好（undefined = 尚未显式设置，默认关闭） */
  private lockOnDisconnectPref: boolean | undefined;
  /** 本次连接是否已向被控端同步过断开后自动锁屏状态 */
  private lockOnDisconnectSynced = false;
  /** 按设备记住的"静音被控端声音"偏好（undefined = 尚未显式设置，默认关闭） */
  private muteHostAudioPref: boolean | undefined;
  /** 本次连接是否已处理过首次外放静音偏好应用 */
  private hostMuteApplied = false;
  /** 当前外放静音是否仅由"开启隐私屏"自动联动触发（退出隐私屏时自动还原） */
  private privacyLinkedHostMute = false;
  /** 隐私屏联动的 hostMute(true) 已发出、尚在等待被控端回传 HostMute::On */
  private privacyMutePending = false;
  /** 在上述 hostMute(true) 回执到达前隐私屏已关闭：若迟到的 HostMute::On 随后到达则立即发 hostMute(false) 对账 */
  private privacyMuteUndoPending = false;
  /** 隐私屏联动的 hostMute(false) 在途：若在 HostMute::Off 到达前又重新开启隐私屏，必须重新下发 hostMute(true) 并在迟到 Off 时对账 */
  private privacyMuteUnmuteInFlight = false;
  onInputSettingsChange: ((s: RemoteSession) => void) | null = null;

  /** 变化计数，供 React useSyncExternalStore 使用 */
  version = 0;
  private listeners = new Set<() => void>();

  /** 画面和声音（在 Worker 里） */
  private readonly view: MediaView;
  /** 每一路画面的 canvas（第 i 项是第 i 路，要看哪一路之前建好、交给 Worker） */
  private readonly canvases: HTMLCanvasElement[] = [];
  /** 每一路画面的 canvas 在哪个窗口里（第 i 项是第 i 路；null = 主窗口，见 placeCanvases） */
  private readonly canvasHome: (Popout | null)[] = [];
  /** Display index currently bound to each canvas stream slot (replaced only when changed). */
  private readonly canvasDisplay: (number | undefined)[] = [];
  /** 放到单独窗口里的显示器（按名字：对方插拔显示器时序号可能变）。正在打开、还没准备好的在 opening 里 */
  private readonly popouts = new Map<string, Detached>();
  private readonly opening = new Map<string, Popout>();
  /** 每一路画面的大小（像素） */
  private frames: { w: number; h: number }[] = [{ w: 16, h: 9 }];
  /**
   * 只看一个显示器时看哪个（同时看所有的时候它是第 0 路）：用户选的，还没选过时是对方开始时给的。按名字记着：
   * 对方插拔显示器时序号可能变
   */
  private wantName: string | null = null;
  /** Worker 最近报告的平均解码耗时、呈现帧率与音画同步状态（随下一次 stats 事件显示） */
  private decodeMs = 0;
  private presentFps: number | undefined = undefined;
  private videoSync: AvSyncStats = { skewMs: null, videoDelayMs: 0, extraMs: 0 };
  private readonly attempt = new ConnectionAttempt();
  private disposed = false;
  private retryTimer: number | undefined;
  /** 控制码（数字），用来认出 hostOnline 通知 */
  private readonly codeNum: number;
  /** 重连凭证：连上过就有，重连时带上（对方换了控制码就作废） */
  private resume: ResumeToken | null = null;
  /** 对方的端到端加密公钥：我的设备里记着的，或者第一次连上时记下的；之后只认它（对不上是 hostKeyChanged） */
  hostKey: string | null = null;
  /** 安全码（连上之后才有）：对方托盘里显示的是同一个 */
  safety: string | null = null;
  /** 下一次连接用的配对码（用户刚输入的），连上之后就不要了 */
  private pairing: string | null = null;
  /** 最近一次开始连接、最近一次收到对方上线通知的时刻 */
  private attemptAt = 0;
  private onlineAt = -1;


  // 声音：解码在 Worker 里，解出来的直接交给音频线程
  readonly audio = new AudioOutput((port) => this.view.setAudio(port));
  // 麦克风：音频线程采集到的直接交给 Worker 编码、发出去
  private readonly mic = new MicCapture((port) => this.view.setMic(port));
  private foreground = false;
  /** 当前是否已让被控端发送声音 */
  private audioOn = false;
  /** 当前是否已让被控端打开麦克风 */
  private micOn = false;
  /** 在采集本机的麦克风（打开中也算） */
  private micCapturing = false;
  /** 本机麦克风已完成打开并真正开始向对端送音 */
  private micCapturingReady = false;
  /** 每次启动或热切换本机麦克风递增，防止过期的 Promise 拒绝误关新采集 */
  private micStartGen = 0;
  /** 麦克风菜单打开时订阅的实时输入电平监听（菜单关闭时 0 订阅、0 React 重绘） */
  private micLevelListeners = new Set<(level: number) => void>();
  /** 本机的手柄现在交给这个会话（GamepadHub 认它） */
  private gamepadClaimed = false;
  /** 这次连接里已经提示过对方接不了手柄 */
  private gamepadTold = false;
  /** 音画同步是否生效 */
  private syncOn = false;

  // 布局
  private hostEl: HTMLElement | null = null;
  private mountEl: HTMLElement | null = null;
  private resizeObs: ResizeObserver | null = null;
  /** 画面的显示区域（设备像素）；还没挂到页面上时为 null */
  private viewport: { w: number; h: number } | null = null;
  /** 多屏平铺时每一路画面相对 `.remote-screen` 左上角的位置与大小（CSS 像素）；单屏时为空 */
  tileRects: TileRect[] = [];
  /** 多屏平铺且开启"铺满高度"并且画面总宽度超出容器宽度（需要水平平移） */
  panHeightActive = false;
  private _allDisplaysFit: AllDisplaysFit | undefined;
  private _edgeSwitch: boolean | undefined;
  /** 通过快捷键切屏或切换全部显示器时的轻提示回调 */
  onDisplayToast: ((ev: DisplayToastEvent) => void) | null = null;
  /**
   * 最近告诉被控端的看哪几个显示器（view 命令的 streams，每一路带着按显示区域要的短边上限，见 updateView）；
   * 还没告诉过时为 null
   */
  private sentView: StreamView[] | null = null;
  private viewTimer: number | undefined;
  /** 最近一次想改显示区域要的大小的时刻（与 performance.now() 同一时基） */
  private viewAt = -Infinity;
  /** 最近告诉 Worker 的每一路画面的显示方式（见 sendLayout） */
  private sentLayouts: string[] = [];

  // 输入
  private interactive = false;
  /** 新会话握手时还没加入标签列表，默认它会被选中。 */
  private mainVideo: VideoMode = store.get().consoleHidden ? "paused" : "active";
  private videoMode: VideoMode = this.mainVideo;
  private readonly input: RemoteInput;
  /** 原始大小显示时画面跟着指针移动（只在主窗口：弹出窗口总是按窗口大小显示） */
  private readonly scroller = new ViewScroll(
    () => (this.nativeScale && this.zoom === 1 && !this.input.relative && !this.input.gamePaused ? store.get().scrollStyle : "bar"),
    (at) => this.input.repoint(at),
    api.warpPointer,
  );

  // 光标
  private cursorRaw: CursorImage | null = null;
  /** 被控端按槽位缓存的光标形状（动画光标反复用到的那几帧，见 media.ts），只在一个会话里有效 */
  private cursorSlots = new Map<number, CursorImage>();
  private cursorVisible = true;
  /** 被控端的光标已经画在画面里了（软件光标）：鼠标照常用绝对坐标，本地光标显不显示看设置（store 的 localCursor） */
  private cursorInFrame = false;
  /** 每个画面（主窗口的、弹出窗口的）现在的 CSS cursor */
  private cursorCss = new WeakMap<object, string>();
  /** 独立的 GPU 合成光标叠加层 DOM（挂在 `this.screen` 内，120Hz 热路径仅更新 `translate3d`） */
  private remoteCursorEl: HTMLDivElement | null = null;
  private remoteCursorPos: media.CursorPos | null = null;
  private remoteCursorStyleKey = "";
  /** 主窗口每路画布的 CSS 像素矩形缓存（由 `layoutMain` 更新，避免 120Hz 热路径同步触发布局回流） */
  private canvasRects: ({ left: number; top: number; width: number; height: number } | null)[] = [];
  /** 本机触控 / 压感笔 / 鼠标主动交互抑制状态 */
  private localPointerSuppressed = false;
  private localPointerUntil = -Infinity;
  private localPointerDisplay: number | null = null;

  /**
   * `saved`：我的设备里记着的这台电脑。带着上次的重连凭证连，对方不在线时等它上线（见 [`open`]），
   * 连上之前标签上就显示它的名字
   */
  constructor(
    code: string,
    settings: QualitySettings,
    saved?: Pick<
      SavedDevice,
      "resume" | "name" | "os" | "hostKey" | "mouse" | "swapCtrlCommand" | "invertScroll" | "autoPrivacy" | "lockOnDisconnect" | "muteHostAudio" | "autoUnlock"
    >,
    pairing?: string | null,
    kind: "desktop" | "terminal" = "desktop",
    application = false,
    preferredApp?: string | null,
  ) {
    this.kind = kind;
    this.application = application;
    this.preferredApp = application && preferredApp?.trim() ? preferredApp.trim() : null;
    this.code = code;
    this.codeNum = Number(code.replace(/\D/g, ""));
    this.settings = settings;
    if (kind === "terminal") {
      this.audioEnabled = false;
    }
    if (application) {
      this.audioEnabled = false;
      this.gamepadEnabled = false;
    }
    if (saved) {
      this.resume = saved.resume;
      this.hostName = saved.name;
      this.hostOs = saved.os;
      this.hostKey = saved.hostKey ?? null;
    }
    this.pairing = pairing ?? null;
    this.screen = document.createElement("div");
    this.screen.className = "remote-screen";
    this.screen.tabIndex = 0;
    const first = this.newCanvas(null);
    this.canvases.push(first);
    this.canvasHome.push(null);
    this.view = api.view(first, {
      size: (stream, w, h, firstSeq) => {
        if (this.application) {
          const displayIdx = this.canvasDisplay?.[stream] ?? stream;
          const expectedSeq =
            this.appFirstSeqs?.[displayIdx] ?? (displayIdx === 0 ? this.appFirstSeq : undefined);
          if (firstSeq === undefined || firstSeq !== expectedSeq) return;
        }
        if (stream >= this.canvases.length) return;
        this.frames[stream] = { w, h };
        this.layout();
        if (this.application && stream === 0 && !this.appReady) {
          this.appReady = true;
          this.handoffApplication();
          this.emit();
        }
        if (stream === 0 && this.isPhonePopped) {
          this.syncPhonePopoutSize(w, h);
        }
      },
      cursor: (pkt) => this.onCursor(pkt),
      undecodable: (codec) => this.onUndecodable(codec),
      recovered: () => {
        const hadNotice = this.notice?.kind === "h264Undecodable";
        if (hadNotice) this.notice = null;
        this.onVideoFrameReady(hadNotice);
      },
      stats: (decodeMs, sync, presentFps) => {
        this.decodeMs = decodeMs;
        this.videoSync = sync;
        this.presentFps =
          typeof presentFps === "number" && Number.isFinite(presentFps) && presentFps >= 0
            ? presentFps
            : undefined;
      },
    });
    this.input = this.newInput(this.screen, (x, y) => this.locate(x, y));
    this.swapCtrlCommandPref = typeof saved?.swapCtrlCommand === "boolean" ? saved.swapCtrlCommand : undefined;
    this.invertScrollPref = typeof saved?.invertScroll === "boolean" ? saved.invertScroll : undefined;
    this.autoPrivacyPref = typeof saved?.autoPrivacy === "boolean" ? saved.autoPrivacy : undefined;
    this.lockOnDisconnectPref = typeof saved?.lockOnDisconnect === "boolean" ? saved.lockOnDisconnect : undefined;
    this.muteHostAudioPref = typeof saved?.muteHostAudio === "boolean" ? saved.muteHostAudio : undefined;
    this.autoUnlockPref = typeof saved?.autoUnlock === "boolean" ? saved.autoUnlock : undefined;
    void this.refreshUnlockSecretState();
    // 这台电脑上次用的鼠标模式（不算换：不用告诉谁）。之后用户换了（菜单、快捷键）：告诉对方画不画光标、记下来
    this.input.setMode(application ? "desktop" : (saved?.mouse ?? "auto"), false);
    this.audio.onClock = (hostUs, localMs, appliedMs) => this.view.audioClock(hostUs, localMs, appliedMs);
    this.audio.onUnsupported = () => {
      this.setNotice({ kind: "noOpus" });
      this.emit();
    };
    // 本机的麦克风没了（拔掉了）：关掉，再打开时重新找
    this.mic.onEnded = () => this.micFailed("noDevice");
    this.mic.onLevel = (level) => {
      for (const l of this.micLevelListeners) l(level);
    };
    shortcutSessions.add(this);
  }

  /**
   * 一个画面（主窗口的，或者弹出窗口的，见 popout.ts）上的鼠标键盘。`locate`：指针在第几路画面上的哪里。
   * 几个画面的鼠标模式是同一个：在哪个画面上换了（快捷键），别的也跟着换
   */
  private newInput(screen: HTMLElement, locate: (x: number, y: number) => { x: number; y: number; stream: number }) {
    const input = new RemoteInput(
      screen,
      () => this.sid !== null && !this.disposed && !this.viewOnly,
      (events) => {
        if (this.unlockBusy) return;
        // 换画布时新首帧可能还没到，但必须让对方松开旧窗口里按着的键。
        if (this.application && !this.appInteractive) {
          if (!events.some((e) => e.type === "releaseAll")) return;
          events = [{ type: "releaseAll" }];
        }
        this.noteLocalPointerActivity(events);
        if (this.sid !== null && !this.viewOnly) {
          if (events.some((e) => e.type !== "releaseAll")) this.view.noteInputActivity?.();
          this.command({ cmd: "input", sid: this.sid, events });
        }
      },
      locate,
    );
    input.allowGame = !this.application;
    input.hoverToFocus = () => screen !== this.screen || this.hoverFocusMain;
    // 鼠标切换了绝对 / 相对、锁定了 / 解除了：本机指针显示与否、工具栏的状态跟着变
    input.onModeChange = () => {
      this.applyCursor();
      this.emit();
    };
    input.shouldSwapCtrlCommand = () => this.canSwapCtrlCommand && this.swapCtrlCommand;
    input.shouldExemptCtrlArrowSwap = () => OS !== "mac" && this.hostPlatform === "mac" && this.swapCtrlCommand;
    input.shouldExemptCtrlSpaceSwap = () =>
      OS === "mac" &&
      (this.hostPlatform === "windows" || this.hostPlatform === "linux") &&
      this.swapCtrlCommand;
    input.shouldInvertScroll = () => this.invertScroll;
    // Phase 3 (#3-Lite): iPad-Only Apple Pencil — only emit InputEvent::Stylus in iPad display mode
    // when the remote host declared HostHello::stylus == true (older v0.4.21 hosts fall back to mouse).
    input.shouldUseStylus = () => isIpadDisplayMode() && this.hostStylus;
    // 让对方"释放所有按键"时它也把手柄放回了原位：之后重新发一遍手柄现在的样子（按着不动的也得告诉它）
    input.onReleaseAll = () => {
      if (this.gamepadClaimed) gamepads.resync(this);
    };
    input.onMouseMode = (mode) => {
      for (const other of this.inputs) if (other !== input && other.mode !== mode) other.setMode(mode, false);
      this.pushSettings();
      this.emit();
      this.onInputSettingsChange?.(this);
    };
    input.onDisplayShortcut = (action) => this.handleDisplayShortcut(action);
    input.androidShortcuts = () =>
      this.hostPlatform === "android" ? (this.mousePhoneShortcuts ? "on" : "off") : null;
    input.onAndroidSystem = (action) => this.sendSystem(action);
    // 网页版：在画面上按粘贴键时，浏览器给的剪贴板里有这里复制的文件就先公告给对方（见 files.ts），粘贴键随后才发。
    // 桌面版的本机剪贴板由 Rust 端自己同步
    if (api.kind === "web") {
      input.onPaste = (e) => {
        const files = LocalFiles.fromDataTransfer(e.clipboardData);
        if (files && this.offerFiles(files)) e.preventDefault();
      };
    }
    return input;
  }

  /** 所有画面上的鼠标键盘：主窗口的和每个弹出窗口的 */
  private get inputs(): RemoteInput[] {
    return [this.input, ...[...this.popouts.values()].map((d) => d.input)];
  }

  // ───────────────────────── 订阅 ─────────────────────────

  subscribe = (fn: () => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };
  getVersion = () => this.version;

  private emit() {
    // 弹出窗口里的画面：连着且未开观看模式、未在自动/一键解锁期间就能操作（主窗口的由 CanvasHost 管，见 setInteractive）
    const live =
      this.state === "live" &&
      !this.disposed &&
      !this.viewOnly &&
      !this.unlockBusy &&
      (!this.application || this.appInteractive);
    for (const d of this.popouts.values()) {
      if (d.input.interactive !== live) {
        d.input.interactive = live;
        // 独立应用窗口首帧就绪（appReady: false -> true）且窗口已聚焦时，立即将键盘焦点交还给画面
        if (live && d.popout.ready && !d.popout.closed && d.popout.doc?.hasFocus?.()) {
          d.popout.focusScreen();
        }
      }
    }
    syncShortcutCapture();
    this.version++;
    for (const l of this.listeners) l();
  }

  // ───────────────────────── 连接 ─────────────────────────

  /** 建立连接。首次连接失败会抛出错误。 */
  async start(): Promise<void> {
    const gen = this.attempt.begin();
    // 重连后旧连接的事件可能还会到达，按 gen 丢掉（画面、声音由 Worker 按连接分开：新的连接从头开始）
    const onEvent = (ev: SessionEvent) => {
      if (this.attempt.accepts(gen)) this.onEvent(ev);
    };
    this.hostPlatform = null;
    if (this.application) this.clearApplication();
    this.hostChroma444 = false;
    this.hostStylus = false;
    this.hostCursorPos = false;
    this.remoteCursorPos = null;
    this.localPointerSuppressed = false;
    this.localPointerUntil = -Infinity;
    this.localPointerDisplay = null;
    this.hideRemoteCursorOverlay();
    this.virtualDisplay = null;
    this.videoReady = false;
    this.renegotiating = false;
    clearTimeout(this.revealTimer);
    this.revealTimer = undefined;
    // 光标的槽位是被控端为一个会话分配的：新的会话从头开始
    this.cursorSlots.clear();
    // 在连接之前清掉旧提示：被控端紧跟在 Hello 后面发的提示可能比 connect 的返回值先到
    this.setNotice(null);
    this.audioError = null;
    // 新的会话：对方在 hello 之后重新说它能不能接麦克风、支不支持隐私屏
    this.micState = null;
    this.micDetail = null;
    this.micDriverState = null;
    this.canInstallMicDriver = false;
    this.micDriverError = null;
    this.micDriverBusy = false;
    this.micOn = false;
    this.micCapturingReady = false;
    this.micActiveDeviceId = null;
    this.micActiveLabel = null;
    this.micFallbackNotice = false;
    this.privacyState = null;
    this.privacyDetail = null;
    this.autoPrivacyApplied = false;
    this.lockOnDisconnectSynced = false;
    this.hostMuteState = null;
    this.hostMuteDetail = null;
    this.hostMuteApplied = false;
    this.privacyLinkedHostMute = false;
    this.privacyMutePending = false;
    this.privacyMuteUndoPending = false;
    this.privacyMuteUnmuteInFlight = false;
    this.presentFps = undefined;
    this.gamepadState = null;
    this.gamepadDetail = null;
    this.gamepadTold = false;
    this.syncGamepads();
    this.attemptAt = performance.now();
    let info;
    // 开始时的画质、要不要声音、看哪几个显示器在端到端握手里就告诉对方：它一开始就按这个建编码器，
    // 不用先建一个默认的再重建（重连时知道对方有哪些显示器；第一次连时不知道，对方先看主显示器）
    const sent = this.effectiveSettings();
    this.lastSentSettings = sent;
    const audio = this.audioEnabled && this.foreground;
    const view = this.wantedView();
    this.placeCanvases(view.map((v) => v.display));
    this.sentView = null;
    try {
      info = await api.connect(
        this.code,
        {
          resume: this.resume,
          hostKey: this.hostKey,
          pairing: this.pairing,
          settings: sent,
          audio,
          view,
          ...(this.application && { application: true }),
        },
        this.view,
        onEvent,
        this.clipboardSync,
      );
    } catch (e) {
      // A Closed event already decided whether to retry. An old failure must
      // not overwrite that decision, or restart a deliberately declined call.
      if (!this.attempt.accepts(gen) || this.disposed) return;
      throw e;
    } finally {
      this.attempt.finish(gen);
    }
    if (!this.attempt.accepts(gen) || this.disposed) {
      this.command({ cmd: "disconnect", sid: info.sid });
      return;
    }
    if (info.resume) this.resume = info.resume;
    // 第一次连上（或者用户信任了新的身份）：记下对方的公钥，之后只认它；配对码用过了
    this.hostKey = info.hostKey;
    this.safety = info.safety;
    this.pairing = null;
    this.connectedOnce = true;
    this.sid = info.sid;
    if (info.hostName) this.hostName = info.hostName;
    if (info.hostOs) this.hostOs = info.hostOs;
    if (this.kind === "terminal") {
      this.command({ cmd: "videoEnabled", sid: info.sid, enabled: false });
      this.videoReady = true;
    }
    // 收到对方的 hello 才算开始；
    // hello 也可能比这里先到，那时已经是 live 了
    this.retries = 0;
    this.closedReason = null;
    // 连接过程中设置变了（例如 Hello 先到，换了编码格式，那时还没有 sid 发不出去）：重发
    const current = this.effectiveSettings();
    if (!sameQuality(current, sent)) {
      this.pushSettings();
      if (sent.videoPaused && !current.videoPaused) this.view.requestKeyframe();
    }
    // 看哪几个显示器：对方按握手里的开始（空的是主显示器）。Hello 先到了的话，现在想看的可能已经不一样了
    if (view.length) this.sentView = view;
    this.updateView(true);
    // 对方已经按握手里说的开始（或者没有开始）发声音；连接期间变了（例如切换了标签）再告诉对方
    this.audioOn = audio;
    if (audio) this.audio.enable();
    this.applySyncState();
    this.syncAudio();
    this.applyAutoPrivacy();
    this.applyAutoHostMute();
    this.syncLockOnDisconnect();
    this.emit();
    this.onConnected?.(this);
  }

  /**
   * 连一次。重连凭证作废了（服务器回答 kicked：对方断开过所有控制端，或者换了控制码）就丢掉它：
   * 还没连上过（从我的设备打开、等对方上线时）就用控制码直接连；连上过就不再自动重连（抛出 kicked，见 GIVE_UP）。
   */
  private async connect(): Promise<void> {
    try {
      await this.start();
    } catch (e) {
      if (toProblem(e).kind !== "kicked" || this.resume === null || this.disposed) throw e;
      this.resume = null;
      if (this.connectedOnce) throw e;
      await this.start();
    }
  }

  /**
   * 第一次连接。带着重连凭证（我的设备里保存的）时，对方不在线不算失败：
   * 进入"等待对方上线"，对方一上线就连上（和断线后等对方一样）。其它失败照样抛出。
   *
   * 凭证作废了服务器回答的是 kicked（connect 已经改用控制码连过了），不是 hostOffline：
   * 所以对方不在线时不用再拿控制码试一次——那样会算一次猜错，占掉这个 IP 的额度
   */
  async open(): Promise<void> {
    try {
      await this.connect();
    } catch (e) {
      const p = toProblem(e);
      if (p.kind !== "hostOffline" || this.disposed) throw e;
      this.scheduleRetry(p);
    }
  }

  /** 重连凭证（连上过才有）：记进我的设备，下次对方不在线时可以等它 */
  get resumeToken(): ResumeToken | null {
    return this.resume;
  }

  /**
   * 会话断了 / 重连失败之后：按原因决定什么时候再试。
   *
   * 重连都带着凭证，服务器不会把它们当成猜控制码，对方不在线时回答 hostOffline 并在对方上线时通知，
   * 所以等对方的时候不用反复尝试，也不限次数。
   */
  private scheduleRetry(reason: Problem | null) {
    if (this.disposed) return;
    this.sid = null;
    this.videoReady = false;
    this.renegotiating = false;
    this.lastSentSettings = null;
    clearTimeout(this.revealTimer);
    this.revealTimer = undefined;
    this.privacyState = null;
    this.privacyDetail = null;
    this.autoPrivacyApplied = false;
    this.lockOnDisconnectSynced = false;
    this.hostMuteState = null;
    this.hostMuteDetail = null;
    this.hostMuteApplied = false;
    this.privacyLinkedHostMute = false;
    this.privacyMutePending = false;
    this.privacyMuteUndoPending = false;
    this.privacyMuteUnmuteInFlight = false;
    this.presentFps = undefined;
    this.cancelFileTransfer();
    this.syncAudio();
    this.syncMic();
    this.syncGamepads();
    this.closedReason = reason;
    clearTimeout(this.retryTimer);
    const kind = reason?.kind;
    let delay: number;
    if (kind === "hostOffline") {
      this.state = "waiting";
      this.retries = 0;
      // 上线通知和 connect 的回答不走同一条通道，可能先到：这次连接开始之后收到过通知就马上再试
      delay = this.onlineAt >= this.attemptAt ? 0 : WAIT_CHECK_MS;
    } else if (kind && GIVE_UP.has(kind)) {
      this.state = "closed";
      this.emit();
      return;
    } else if (kind && NO_SERVER.has(kind)) {
      this.state = "reconnecting";
      delay = NO_SERVER_RETRY_MS;
    } else {
      if (this.retries >= MAX_RETRIES) {
        this.state = "closed";
        this.emit();
        return;
      }
      this.state = "reconnecting";
      delay = Math.min(1000 * 2 ** Math.min(this.retries, 3), 8000);
      this.retries++;
    }
    this.emit();
    this.retryTimer = window.setTimeout(() => this.retryNow(), delay);
  }

  private retryNow() {
    clearTimeout(this.retryTimer);
    this.retryTimer = undefined;
    if (this.disposed || this.attempt.attempting) return;
    this.connect().catch((e) => this.scheduleRetry(toProblem(e)));
  }

  /** 服务器通知：控制码为 `code` 的被控端重新上线了 */
  hostOnline(code: number) {
    if (code !== this.codeNum || this.disposed) return;
    this.onlineAt = performance.now();
    if (this.state === "waiting") this.retryNow();
  }

  /** 与服务器（重新）连上了：服务器不记得断线前谁在等谁，在等的会话马上再试一次 */
  serverConnected() {
    const kind = this.closedReason?.kind;
    if (this.state === "waiting" || (this.state === "reconnecting" && kind && NO_SERVER.has(kind))) this.retryNow();
  }

  /**
   * 带着用户输入的配对码重新连：对方要求配对（pairingRequired / pairingFailed），或者对方的身份变了
   * （hostKeyChanged，用户确认是对方重装了）。配对码认的就是对方，连上之后记下对方现在的公钥；
   * 身份变了不能不验证就换成新的：hostKeyChanged 服务器也伪造得出来（见 airhand_proto::handshake 的"身份"）
   */
  pairWith(pairing: string) {
    this.pairing = pairing.replace(/\D/g, "");
    this.reconnect();
  }

  /** 手动重连（关闭状态下） */
  reconnect() {
    if (this.disposed) return;
    this.retries = 0;
    this.state = "reconnecting";
    this.emit();
    this.retryNow();
  }

  dispose() {
    this.disposed = true;
    shortcutSessions.delete(this);
    syncShortcutCapture();
    this.attempt.invalidate();
    clearTimeout(this.retryTimer);
    this.clearNoticeTimer();
    this.input.dispose();
    this.view.dispose();
    clearTimeout(this.viewTimer);
    clearTimeout(this.revealTimer);
    this.revealTimer = undefined;
    this.videoReady = false;
    this.renegotiating = false;
    this.lastSentSettings = null;
    if (this.kvmMode) {
      if (this.kvmMode.wakeHostInternal && this.sid !== null) {
        this.command({ cmd: "hostInternalDisplay", sid: this.sid, enabled: false });
      }
      if (this.kvmMode.captured) {
        void api.flowSwitchPeer?.(null);
      }
      this.kvmMode = null;
    }
    if (this.borrowWokeSecondary) {
      this.borrowWokeSecondary = false;
      void api.restoreSecondaryDisplay?.();
    }
    this.borrowedDisplayName = null;
    this.borrowCreatedVirtual = false;
    this.phonePopoutName = null;
    this.lastPhonePopoutOrientation = null;
    this.stopStatusPolling();
    this.systemStatus = null;
    this.virtualDisplay = null;
    this.termListeners?.clear();
    if (this.sid !== null) this.command({ cmd: "disconnect", sid: this.sid });
    this.sid = null;
    this.privacyState = null;
    this.privacyDetail = null;
    this.autoPrivacyApplied = false;
    this.lockOnDisconnectSynced = false;
    this.hostMuteState = null;
    this.hostMuteDetail = null;
    this.hostMuteApplied = false;
    this.privacyLinkedHostMute = false;
    this.privacyMutePending = false;
    this.privacyMuteUndoPending = false;
    this.privacyMuteUnmuteInFlight = false;
    this.presentFps = undefined;
    this.cancelFileTransfer();
    this.state = "closed";
    this.audio.disable();
    this.syncMic();
    this.syncGamepads();
    this.detach();
    this.remoteCursorEl?.remove();
    this.remoteCursorEl = null;
    this.remoteCursorPos = null;
    this.remoteCursorStyleKey = "";
    for (const name of [...this.popouts.keys()]) this.dropPopout(name);
    for (const p of this.opening.values()) p.close();
    this.opening.clear();
    this.emit();
  }

  // ───────────────────────── 事件 ─────────────────────────

  private onEvent(ev: SessionEvent) {
    switch (ev.type) {
      case "hello":
        if (this.kind === "terminal" && ev.platform === "android") {
          if (this.sid !== null) this.command({ cmd: "disconnect", sid: this.sid });
          this.sid = null;
          this.state = "closed";
          this.closedReason = { kind: "terminalUnavailable" };
          break;
        }
        // 旧版被控端忽略了应用模式字段并退回桌面会话（或非 Windows / macOS / 多流）时立即断开，绝不泄漏整个桌面
        if (this.application && !isValidApplicationHello(ev)) {
          if (this.sid !== null) this.command({ cmd: "disconnect", sid: this.sid });
          this.sid = null;
          this.state = "closed";
          this.closedReason = { kind: "applicationUnavailable" };
          break;
        }
        this.state = "live";
        if (this.kind === "terminal" || this.application) {
          this.videoReady = true;
        }
        this.hostName = ev.hostname;
        this.hostOs = ev.os;
        this.hostPlatform = ev.platform;
        // 手机点的是触屏，没有鼠标模式（工具栏也不显示）：一律按自动
        if (ev.platform === "android" && this.input.mode !== "auto") {
          for (const input of this.inputs) input.setMode("auto", false);
          this.pushSettings();
        }
        this.hostActions = ev.actions;
        this.hostVersion = ev.version;
        if (ev.mac) {
          const mac = normalizeMac(ev.mac);
          if (mac && isUnicastMac(mac)) {
            this.hostMac = mac;
            this.onHostMac?.(this);
          }
        }
        this.maxStreams = Math.max(1, ev.maxStreams ?? 1);
        if (!this.application) this.setShown(ev.displays, ev.current, ev.shown);
        this.hostCodecs = ev.codecs;
        this.hostChroma444 = Boolean(ev.chroma444);
        this.hostStylus = Boolean(ev.stylus);
        this.hostCursorPos = Boolean((ev as { cursorPos?: boolean }).cursorPos);
        this.renegotiating = false;
        this.fitCodec();
        if (this.settings.chroma444 && this.canChroma444) this.pushSettings();
        if (this.hostCursorPos && isIpadDisplayMode()) this.pushSettings();
        this.layout();
        this.updateView();
        if (!this.application) this.syncLockOnDisconnect();
        if (this.viewOnly && this.sid !== null) {
          this.command({ cmd: "viewOnly", sid: this.sid, enabled: true });
        }
        if ((this.kind === "terminal" || this.kvmMode?.pauseVideo) && this.sid !== null) {
          this.command({ cmd: "videoEnabled", sid: this.sid, enabled: false });
        }
        this.entryLockChecked = false;
        this.justLockedLocally = false;
        this.statusSupported = null;
        this.systemStatus = null;
        this.unlockError = null;
        void this.refreshUnlockSecretState().finally(() => {
          if (!this.disposed && this.state === "live" && !this.application) this.startStatusPolling();
        });
        if (!this.application) {
          this.armRevealFallback();
        }
        break;
      case "displays":
        if (this.application) return;
        this.setShown(ev.displays, ev.current, ev.shown);
        if (ev.displays.length > 0 && this.notice?.kind === "noDisplays") {
          this.notice = null;
        }
        this.layout();
        // 同时看所有显示器时：对方插上了新的显示器也要看
        this.updateView();
        break;
      case "applications":
        if (!this.application) return;
        this.onApplications(ev);
        break;
      case "stats":
        this.stats = {
          fps: ev.fps,
          kbps: ev.kbps,
          rttMs: ev.rttMs,
          width: ev.width,
          height: ev.height,
          decodeMs: this.decodeMs,
          ...(this.presentFps !== undefined ? { presentFps: this.presentFps } : {}),
          direct: ev.direct,
        };
        this.syncStats = this.videoSync;
        break;
      case "encoder":
        // 工具栏、画质面板显示的是第 0 路画面的编码器（各路的画质设置一样）
        if ((ev.stream ?? 0) !== 0) return;
        this.encoder = {
          codec: ev.codec,
          name: ev.name,
          hardware: ev.hardware,
          width: ev.width,
          height: ev.height,
          chroma444: Boolean(ev.chroma444),
        };
        break;
      case "mic":
        this.micState = ev.state;
        this.micDetail = ev.detail;
        this.micDriverState = ev.driverState ?? null;
        this.canInstallMicDriver = Boolean(ev.canInstallDriver);
        if (ev.state !== "preparing") {
          this.micDriverBusy = false;
        }
        if (ev.state === "setupFailed") {
          this.micDriverError = ev.detail ?? "failed";
        } else if (ev.driverState === "ready") {
          this.micDriverError = null;
        }
        this.syncMic();
        break;
      case "privacy": {
        const prev = this.privacyState;
        this.privacyState = ev.state;
        this.privacyDetail = ev.detail;
        if (ev.state === "on" && this.notice?.kind === "privacyLocalExit") {
          this.notice = null;
        }
        this.applyAutoPrivacy();
        if (ev.state === "on" && prev !== "on") {
          this.linkHostMuteForPrivacy(true);
        } else if (ev.state === "off" && prev === "on") {
          this.linkHostMuteForPrivacy(false);
        }
        break;
      }
      case "hostMute":
        this.hostMuteState = ev.state;
        this.hostMuteDetail = ev.detail;
        if (ev.state === "on") {
          this.privacyMutePending = false;
          if (this.privacyMuteUndoPending && !this.muteHostAudio) {
            this.privacyMuteUndoPending = false;
            this.privacyLinkedHostMute = false;
            this.privacyMuteUnmuteInFlight = true;
            if (this.sid !== null && !this.disposed) {
              this.command({ cmd: "hostMute", sid: this.sid, enabled: false });
            }
          } else {
            this.privacyMuteUnmuteInFlight = false;
          }
        } else if (ev.state === "failed" || ev.state === "unsupported") {
          this.privacyMutePending = false;
          this.privacyMuteUndoPending = false;
          this.privacyMuteUnmuteInFlight = false;
          this.privacyLinkedHostMute = false;
        } else if (ev.state === "off") {
          const wasUnmuteInFlight = this.privacyMuteUnmuteInFlight;
          this.privacyMuteUnmuteInFlight = false;
          if (
            this.hostMuteApplied &&
            this.privacyState === "on" &&
            (this.muteHostAudio || this.privacyLinkedHostMute || wasUnmuteInFlight)
          ) {
            if (!this.muteHostAudio) {
              this.privacyLinkedHostMute = true;
              this.privacyMutePending = true;
            }
            if (this.sid !== null && !this.disposed) {
              this.command({ cmd: "hostMute", sid: this.sid, enabled: true });
            }
          } else if (!this.muteHostAudio && !this.privacyMutePending) {
            this.privacyLinkedHostMute = false;
          }
        } else if (!this.muteHostAudio && !this.privacyMutePending) {
          this.privacyLinkedHostMute = false;
        }
        this.applyAutoHostMute();
        break;
      case "clipboardFiles":
        this.remoteFiles = { clip: ev.clip, items: ev.items };
        break;
      case "fileError":
        this.setNotice({ kind: "fileError", name: ev.name, error: ev.error });
        break;
      case "virtualDisplay":
        this.virtualDisplay = {
          state: ev.state,
          displayIndex: ev.displayIndex,
          width: ev.width,
          height: ev.height,
          hiDpi: ev.hiDpi,
          detail: ev.detail,
          ...(typeof ev.refreshHz === "number" && Number.isFinite(ev.refreshHz)
            ? { refreshHz: ev.refreshHz }
            : {}),
        };
        break;
      case "gamepad": {
        const could = this.gamepadSendable;
        this.gamepadState = ev.state;
        this.gamepadDetail = ev.detail;
        // 刚能接（例如对方刚装好驱动）：把手柄现在的样子完整地发一遍，之前没发出去的也在里面
        if (!could && this.gamepadSendable) {
          if (this.notice?.kind === "gamepadUnavailable") this.notice = null;
          if (this.gamepadClaimed) gamepads.resync(this);
        }
        this.syncGamepads();
        break;
      }
      case "rumble":
        gamepads.rumble(this, ev.pad, ev.large, ev.small);
        return;
      case "termOpened":
      case "termOutput":
      case "termExited":
        if (this.termListeners) {
          for (const cb of this.termListeners) cb(ev);
        }
        return;
      case "systemStatus": {
        this.onSystemStatus(ev);
        break;
      }
      case "notice": {
        const n = ev.notice;
        if (n.kind === "captureRecovered" || n.kind === "audioRecovered") {
          // 对方的问题自己恢复了：撤下对应的提示（别的提示不动）
          if (n.kind === "audioRecovered") this.audioError = null;
          if (this.notice?.kind === RECOVERS[n.kind]) this.setNotice(null);
        } else if (n.kind === "missingPermissions" && !n.screen && !n.input) {
          // 对方把权限都打开了：撤下之前的权限提示
          if (this.notice?.kind === "missingPermissions" || this.notice?.kind === "androidNoInput") this.setNotice(null);
        } else if (n.kind === "missingPermissions" && this.hostPlatform === "android") {
          // 对方是手机：缺的是 Airhand 的"远程操作"（无障碍服务），不是 Mac 的系统权限
          this.setNotice({ kind: "androidNoInput" });
        } else if (n.kind === "audioFailed") {
          this.audioError = n.detail;
          // 声音的问题不盖住正在显示的其它提示（例如缺少权限、Wayland），原因在声音菜单里一直能看到
          if (!this.notice || this.notice.kind === "audioFailed") this.setNotice(n);
        } else if (n.kind === "protectedSystemPrompt") {
          // 非侵入式瞬态提示：绝不覆盖更高优先级的持久故障提示，6 秒后自动消失
          if (!this.notice || !PERSISTENT_FAILURE_NOTICES.has(this.notice.kind)) {
            this.setNotice(n, TRANSIENT_NOTICE_MS);
          }
        } else {
          this.setNotice(n);
        }
        break;
      }
      case "closed":
        if (this.disposed) return;
        this.clearNoticeTimer();
        if (this.notice?.kind === "protectedSystemPrompt") this.notice = null;
        this.hostCursorPos = false;
        this.remoteCursorPos = null;
        this.localPointerSuppressed = false;
        this.localPointerUntil = -Infinity;
        this.localPointerDisplay = null;
        this.hideRemoteCursorOverlay();
        this.attempt.invalidate();
        clearTimeout(this.retryTimer);
        for (const input of this.inputs) input.reset();
        if (this.application) this.clearApplication();
        this.privacyState = null;
        this.privacyDetail = null;
        this.virtualDisplay = null;
        this.stopStatusPolling();
        this.systemStatus = null;
        this.entryLockChecked = false;
        this.justLockedLocally = false;
        if (this.kvmMode?.captured) {
          void api.flowSwitchPeer?.(null);
          this.kvmMode = { ...this.kvmMode, captured: false };
        }
        this.autoPrivacyApplied = false;
        this.lockOnDisconnectSynced = false;
        this.cancelFileTransfer();
        if (ev.retry) {
          this.micDriverBusy = false;
          this.scheduleRetry(ev.reason);
        } else {
          // 对方主动断开：不自动重连
          this.sid = null;
          this.micDriverBusy = false;
          this.syncAudio();
          this.syncMic();
          this.syncGamepads();
          this.closedReason = ev.reason;
          // 对方换了控制码 / 断开了所有控制端：凭证作废了（断开所有控制端时对方换了密钥），
          // 之后手动重连就是普通的连接请求
          if (ev.reason.kind === "codeChanged" || ev.reason.kind === "kicked") this.resume = null;
          this.state = "closed";
          this.emit();
        }
        return;
    }
    this.emit();
  }

  // ───────────────────────── 解码 ─────────────────────────

  /** 对会话的操作（失败了也没关系：会话断了会另外收到 closed） */
  private command(c: Command) {
    void api.command(c).catch(() => {});
  }

  /** 音画同步当前是否生效（开关打开且正在播放声音） */
  get syncActive(): boolean {
    return this.syncOn;
  }

  /**
   * 本机实际无法解码这种格式（探测时说支持，但一帧也解不出来）：
   * H.264 改用 AVC 格式重试；其它格式从可用列表里去掉，并让被控端按优先级改用下一个能用的格式。
   * 关键帧 Worker 已经要了。
   */
  private onUndecodable(codec: Codec) {
    if (codec === "h264") {
      this.setNotice({ kind: "h264Undecodable" });
      this.emit();
      return;
    }
    // 开启真彩 4:4:4 时若本机实际解不动 HEVC 4:4:4，先安全回退到标准 HEVC 4:2:0 再考虑降级 H.264
    if (codec === "h265" && this.settings.chroma444) {
      console.warn("can't decode HEVC 4:4:4 here, falling back to 4:2:0");
      store.setChroma444Decoder(false);
      this.updateSettings({ ...this.settings, chroma444: false });
      return;
    }
    const decoders = store.get().decoders.filter((c) => c !== codec);
    store.setDecoders(decoders);
    if (this.settings.codec === codec) {
      const to = bestCodec(decoders, this.hostCodecs);
      console.warn(`can't decode ${codec} here, switching to ${to}`);
      this.setNotice({ kind: "codecFallback", codec: CODEC_LABEL[codec], to: CODEC_LABEL[to] });
      const next: QualitySettings = { ...this.settings, codec: to };
      delete next.codecPinned;
      if (to !== "h265") delete next.chroma444;
      this.updateSettings(next);
    } else {
      console.warn(`can't decode ${codec} here`);
    }
  }

  // ───────────────────────── 光标 ─────────────────────────

  /** 光标包（可能是更大的缓冲区中的一段：前面还有 4 字节的 ch） */
  private onCursor(pkt: Uint8Array) {
    const dv = new DataView(pkt.buffer, pkt.byteOffset, pkt.byteLength);
    const c = media.cursorHeader(dv);
    const hasPos = c.pos !== undefined;
    const hasShapeUpdate = Boolean(c.shape) || c.cached;
    const visChanged = c.visible !== this.cursorVisible || c.inFrame !== this.cursorInFrame;
    this.cursorVisible = c.visible;
    this.cursorInFrame = c.inFrame;

    if (hasPos) {
      const pos = c.pos!;
      if (!this.hostCursorPos) {
        this.hostCursorPos = true;
        if (isIpadDisplayMode()) this.pushSettings();
      }
      this.remoteCursorPos = pos;
      if (this.localPointerSuppressed && pos.inside) {
        const now = performance.now();
        const otherDisplay =
          this.localPointerDisplay !== null && this.localPointerDisplay !== pos.display;
        if (now >= this.localPointerUntil || otherDisplay) {
          this.localPointerSuppressed = false;
        }
      }
    }

    if (hasShapeUpdate) {
      // 负载从头里写的长度处开始（以后的版本可能把头加长）
      const rgba = media.payload(pkt, dv);
      const s = c.shape;
      if (s && s.width > 0 && s.height > 0 && rgba.byteLength >= s.width * s.height * 4) {
        // 新的形状：存进被控端指定的槽位。复制一份，不一直占着整个包的缓冲区
        const img: CursorImage = {
          w: s.width,
          h: s.height,
          hx: s.hotX,
          hy: s.hotY,
          rgba: new Uint8ClampedArray(rgba.subarray(0, s.width * s.height * 4)),
        };
        this.cursorSlots.set(c.slot, img);
        this.cursorRaw = img;
      } else if (c.cached) {
        // 槽位里已有的形状（例如动画光标的下一帧）；万一没有（不应该发生）就保持原样
        this.cursorRaw = this.cursorSlots.get(c.slot) ?? this.cursorRaw;
      }
    }

    // 120Hz 纯位置更新热路径：可见性与形状未变时跳过 CSS cursor 与输入模式刷新，仅更新 GPU translate3d
    if (!hasPos || hasShapeUpdate || visChanged) {
      // 被控端的光标隐藏了：鼠标改发相对移动（会回调 onModeChange 刷新指针）
      for (const input of this.inputs) input.setRemoteCursorHidden(!c.visible);
      this.applyCursor();
    } else {
      this.updateRemoteCursorOverlay();
    }
  }

  /** 本机触控 / Apple Pencil / 鼠标主动交互时隐藏 GPU 叠加层并记录最近交互的显示器，抑制同屏短时宿主回显 */
  private noteLocalPointerActivity(events: InputEvent[]) {
    let sawPointer = false;
    for (const ev of events) {
      if (ev.type === "mouseMove" || ev.type === "stylus") {
        sawPointer = true;
        const stream = ev.stream ?? 0;
        this.localPointerDisplay = this.shown[stream] ?? this.currentDisplay;
      } else if (ev.type === "touch") {
        sawPointer = true;
        this.localPointerDisplay = this.shown[0] ?? this.currentDisplay;
      } else if (ev.type === "mouseButton") {
        sawPointer = true;
      }
    }
    if (sawPointer) {
      this.localPointerSuppressed = true;
      this.localPointerUntil = performance.now() + LOCAL_POINTER_SUPPRESS_MS;
      this.hideRemoteCursorOverlay();
    }
  }

  private hideRemoteCursorOverlay() {
    if (this.remoteCursorEl && this.remoteCursorEl.style.display !== "none") {
      this.remoteCursorEl.style.display = "none";
    }
  }

  private ensureRemoteCursorEl(): HTMLDivElement | null {
    if (this.remoteCursorEl) return this.remoteCursorEl;
    if (typeof document === "undefined" || typeof document.createElement !== "function") return null;
    if (typeof this.screen?.appendChild !== "function") return null;
    const el = document.createElement("div");
    el.className = "airhand-remote-cursor";
    el.style.position = "absolute";
    el.style.left = "0px";
    el.style.top = "0px";
    el.style.pointerEvents = "none";
    el.style.zIndex = "20";
    el.style.willChange = "transform";
    el.style.backgroundRepeat = "no-repeat";
    el.style.backgroundSize = "100% 100%";
    el.style.display = "none";
    this.screen.appendChild(el);
    this.remoteCursorEl = el;
    return el;
  }

  private streamCanvasRect(streamIndex: number): { left: number; top: number; width: number; height: number } | null {
    const cached = this.canvasRects?.[streamIndex];
    if (cached && cached.width > 0 && cached.height > 0) return cached;
    const canvas = this.canvases[streamIndex];
    if (!canvas) return null;
    const cr = canvas.getBoundingClientRect();
    if (!(cr.width > 0 && cr.height > 0)) return null;
    const sr = this.screen.getBoundingClientRect();
    return {
      left: cr.left - sr.left,
      top: cr.top - sr.top,
      width: cr.width,
      height: cr.height,
    };
  }

  private overlayCursorAsset(scale: number): { bg: string; w: number; h: number; hx: number; hy: number; key: string } {
    const c = this.cursorRaw;
    if (!c) {
      return {
        bg: DEFAULT_CURSOR_SVG,
        w: DEFAULT_CURSOR_W,
        h: DEFAULT_CURSOR_H,
        hx: DEFAULT_CURSOR_HX,
        hy: DEFAULT_CURSOR_HY,
        key: "default",
      };
    }
    const clamped = Math.min(Math.max(scale, 0.35), 2, 128 / Math.max(c.w, c.h));
    const cached = c.overlay?.find((m) => Math.abs(clamped - m.scale) < 0.02);
    if (cached) return cached;
    const w = Math.max(1, Math.round(c.w * clamped));
    const h = Math.max(1, Math.round(c.h * clamped));
    const hx = Math.min(w - 1, Math.round(c.hx * clamped));
    const hy = Math.min(h - 1, Math.round(c.hy * clamped));
    let bg = DEFAULT_CURSOR_SVG;
    if (typeof OffscreenCanvas !== "undefined" && typeof ImageData !== "undefined" && typeof document !== "undefined") {
      const src = new OffscreenCanvas(c.w, c.h);
      src.getContext("2d")!.putImageData(new ImageData(new Uint8ClampedArray(c.rgba), c.w, c.h), 0, 0);
      const out = document.createElement("canvas");
      out.width = w;
      out.height = h;
      const octx = out.getContext("2d");
      if (octx) {
        octx.imageSmoothingQuality = "high";
        octx.drawImage(src, 0, 0, w, h);
        bg = `url(${out.toDataURL("image/png")})`;
      }
    }
    const entry = { scale: clamped, bg, w, h, hx, hy, key: `${w}x${h}:${hx},${hy}:${bg}` };
    c.overlay = [entry, ...(c.overlay ?? [])].slice(0, MADE_CURSORS);
    return entry;
  }

  private updateRemoteCursorOverlay() {
    const pos = this.remoteCursorPos;
    if (
      !pos ||
      !pos.inside ||
      !this.cursorVisible ||
      this.cursorInFrame ||
      this.input?.mode === "game" ||
      this.localPointerSuppressed
    ) {
      this.hideRemoteCursorOverlay();
      return;
    }
    const streamIndex = this.shown.indexOf(pos.display);
    if (streamIndex < 0 || this.canvasHome[streamIndex]) {
      this.hideRemoteCursorOverlay();
      return;
    }
    const rect = this.streamCanvasRect(streamIndex);
    if (!rect) {
      this.hideRemoteCursorOverlay();
      return;
    }
    const el = this.ensureRemoteCursorEl();
    if (!el) return;
    const scale = this.streamScale(streamIndex);
    const asset = this.overlayCursorAsset(scale);
    if (this.remoteCursorStyleKey !== asset.key) {
      this.remoteCursorStyleKey = asset.key;
      el.style.width = `${asset.w}px`;
      el.style.height = `${asset.h}px`;
      el.style.backgroundImage = asset.bg;
    }
    const px = rect.left + (pos.x / 65535) * rect.width - asset.hx;
    const py = rect.top + (pos.y / 65535) * rect.height - asset.hy;
    el.style.transform = `translate3d(${px}px, ${py}px, 0)`;
    if (el.style.display !== "block") el.style.display = "block";
  }

  /** 按每个画面（主窗口的、弹出窗口的）的显示比例缩放远端光标，生成它们的 CSS cursor */
  private applyCursor() {
    this.setCursor(this.screen, this.cursorFor(this.input, () => this.streamScale(this.mainStreams[0] ?? 0)));
    for (const d of this.popouts.values()) {
      const i = this.canvasHome.indexOf(d.popout);
      this.setCursor(d.popout.screen, this.cursorFor(d.input, () => this.streamScale(Math.max(0, i))));
    }
    this.updateRemoteCursorOverlay();
  }

  /** 一个画面上的本机指针：`input` 是这个画面上的鼠标，`scaleOf` 量出对方的一个物理像素在这里是几个 CSS 像素 */
  private cursorFor(input: RemoteInput, scaleOf: () => number): string {
    // 游戏模式：光标在画面里（对方画的），本机指针锁定着不显示；没锁定时显示一个普通的指针，好去点画面、点工具栏
    if (input.mode === "game") return input.relative ? "none" : "default";
    // 发相对移动时本机指针的位置没有意义，不显示；用户按 Esc 解除了锁定、桌面模式下对方隐藏了光标，就显示一个普通的指针
    if (!this.cursorVisible || input.relative) return input.relative ? "none" : "default";
    // 画面里已经有光标了（例如对方正在拖动、缩放窗口）：默认照样显示本机的（跟手）；设置里关掉了就只看画面里的，不会有两个
    if (this.cursorInFrame && !store.get().localCursor) return "none";
    const c = this.cursorRaw;
    if (!c) return "default";
    // 远端物理像素 → 本地 CSS 像素；限制在 Chromium 支持的 128px 以内
    const scale = Math.min(Math.max(scaleOf(), 0.35), 2, 128 / Math.max(c.w, c.h));
    // 这个形状按差不多的比例生成过（动画光标循环回来、几个窗口里差不多大）：直接用，不再生成一次 PNG
    const made = c.made?.find((m) => Math.abs(scale - m.scale) < 0.02);
    if (made) return made.css;
    const src = new OffscreenCanvas(c.w, c.h);
    src.getContext("2d")!.putImageData(new ImageData(new Uint8ClampedArray(c.rgba), c.w, c.h), 0, 0);
    const w = Math.max(1, Math.round(c.w * scale));
    const h = Math.max(1, Math.round(c.h * scale));
    const out = document.createElement("canvas");
    out.width = w;
    out.height = h;
    const octx = out.getContext("2d")!;
    octx.imageSmoothingQuality = "high";
    octx.drawImage(src, 0, 0, w, h);
    const hx = Math.min(w - 1, Math.round(c.hx * scale));
    const hy = Math.min(h - 1, Math.round(c.hy * scale));
    const css = `url(${out.toDataURL("image/png")}) ${hx} ${hy}, default`;
    c.made = [{ scale, css }, ...(c.made ?? [])].slice(0, MADE_CURSORS);
    return css;
  }

  /**
   * 第 i 路画面上，对方的一个物理像素显示成几个 CSS 像素。主窗口里的几路是按同一个比例缩放的（见 screens.ts）：
   * 按主窗口里的第一路算就行
   */
  private streamScale(i: number): number {
    const display = this.displays[this.shown[i]] ?? this.displays[this.currentDisplay];
    const frame = this.frames[i] ?? this.frames[0];
    const srcWidth = display?.width || frame.w;
    const cssWidth = this.canvasRects?.[i]?.width || this.canvases[i]?.getBoundingClientRect().width || frame.w;
    return cssWidth / srcWidth;
  }

  private setCursor(screen: HTMLElement, css: string) {
    if (this.cursorCss.get(screen) === css) return;
    this.cursorCss.set(screen, css);
    screen.style.cursor = css;
  }

  // ───────────────────────── 布局 ─────────────────────────

  attach(host: HTMLElement, mount: HTMLElement = host) {
    this.detach();
    this.remoteCursorEl?.remove();
    this.remoteCursorEl = null;
    this.remoteCursorPos = null;
    this.remoteCursorStyleKey = "";
    this.hostEl = host;
    this.mountEl = mount;
    mount.appendChild(this.screen);
    this.scroller.attach(host);
    this.resizeObs = new ResizeObserver(() => this.layout());
    this.resizeObs.observe(host);
    this.layout();
  }

  detach() {
    this.resizeObs?.disconnect();
    this.resizeObs = null;
    this.scroller.detach();
    if (this.mountEl && this.screen.parentElement === this.mountEl) this.mountEl.removeChild(this.screen);
    this.mountEl = null;
    this.hostEl = null;
  }

  setScaleMode(m: ScaleMode, zoom = 1) {
    const nextZoom = m === "native" && Number.isFinite(zoom) ? Math.max(1, Math.min(MAX_ZOOM, zoom)) : 1;
    if (this.scaleMode === m && this.zoom === nextZoom) return;
    const host = this.hostEl;
    const beforeHost = host?.getBoundingClientRect();
    const before = host && this.screen.getBoundingClientRect();
    // 切换倍率时保持窗口中心指向同一处画面，避免每次放大都跳回左上角。
    const clamp = (v: number) => Math.min(1, Math.max(0, v));
    const focus = beforeHost && before && before.width > 0 && before.height > 0
      ? {
          x: clamp((beforeHost.left + beforeHost.width / 2 - before.left) / before.width),
          y: clamp((beforeHost.top + beforeHost.height / 2 - before.top) / before.height),
        }
      : null;
    this.scaleMode = m;
    this.zoom = nextZoom;
    host?.classList.toggle("native", this.nativeScale);
    this.layout();
    if (host && m === "fit") {
      host.scrollLeft = host.scrollTop = 0;
    } else if (host && beforeHost && focus) {
      const after = this.screen.getBoundingClientRect();
      host.scrollLeft += after.left + focus.x * after.width - (beforeHost.left + beforeHost.width / 2);
      host.scrollTop += after.top + focus.y * after.height - (beforeHost.top + beforeHost.height / 2);
    }
    this.emit();
  }

  /** 全部显示器模式的适应方式："fit" 整体缩进窗口，"panHeight" 铺满高度并左右平移 */
  get allDisplaysFit(): AllDisplaysFit {
    if (this._allDisplaysFit === undefined) {
      this._allDisplaysFit = readPref(ALL_DISPLAYS_FIT_KEY) === "panHeight" ? "panHeight" : "fit";
    }
    return this._allDisplaysFit;
  }

  setAllDisplaysFit(mode: AllDisplaysFit) {
    if (this.allDisplaysFit === mode) return;
    this._allDisplaysFit = mode;
    writePref(ALL_DISPLAYS_FIT_KEY, mode);
    this.layout();
    this.updateView(true);
    this.emit();
  }

  /** 单屏模式下鼠标碰到有相邻显示器的边缘时是否自动切换显示器（默认开启） */
  get edgeSwitch(): boolean {
    if (this._edgeSwitch === undefined) {
      this._edgeSwitch = readPref(EDGE_SWITCH_KEY) !== "false";
    }
    return this._edgeSwitch;
  }

  setEdgeSwitch(v: boolean) {
    if (this.edgeSwitch === v) return;
    this._edgeSwitch = v;
    writePref(EDGE_SWITCH_KEY, String(v));
    this.emit();
  }

  /** 画面增强的设置（store 的 enhance）变了 */
  refreshLayout() {
    this.layout();
  }

  /** 本地光标的设置（store 的 localCursor）变了 */
  refreshCursor() {
    this.applyCursor();
  }

  /** 画面增强的强度：全局设置，只用在正在操作的会话上（多屏总览的缩略图不增强） */
  private get enhanceLevel(): EnhanceLevel {
    return this.interactive ? store.get().enhance : "off";
  }

  /**
   * 摆好每一路画面。主窗口：只有一路时和以前一样，画面在显示区域里 1:1 或等比缩放；好几路时按对方的显示器在桌面上的位置
   * 拼在一起、整体缩放到显示区域里（screens.ts），每一路在自己那一块里再 1:1 或等比缩放。
   * 放在弹出窗口里的各自在自己的窗口里摆（layoutPopout）
   */
  private layout() {
    const prevTiles = this.tileRects ?? [];
    const prevPan = Boolean(this.panHeightActive);
    const main = this.layoutMain();
    for (const d of this.popouts.values()) this.layoutPopout(d);
    if (!main && !this.popouts.size) return;
    this.applyCursor();
    this.updateView();
    if (prevPan !== Boolean(this.panHeightActive) || !sameTileRects(prevTiles, this.tileRects ?? [])) {
      this.emit();
    }
  }

  /** 摆好主窗口里的那几路画面。画面不在页面上（例如切到了别的标签）时什么也不做，返回 false */
  private layoutMain(): boolean {
    const host = this.hostEl;
    if (!host) return false;
    const dpr = devicePixelRatio || 1;
    const r = host.getBoundingClientRect();
    if (r.width > 0 && r.height > 0) this.viewport = { w: Math.round(r.width * dpr), h: Math.round(r.height * dpr) };
    // 画面的显示区域（设备像素；原始大小和本地放大时不按窗口缩小）
    const area = this.nativeScale ? null : this.viewport;
    const zoom = this.nativeScale ? this.zoom : 1;
    const enhance = this.enhanceLevel;
    // 在主窗口里的是第几路；每一路占的那一块（设备像素，相对整个画面的左上角）、整个画面的大小，以及要不要对齐到设备像素
    const main = this.mainStreams;
    const showingAll = this.allDisplays && main.length > 1;
    const tileMode: LayoutTileMode =
      this.interactive && showingAll && !this.nativeScale && this.allDisplaysFit === "panHeight" ? "fitHeight" : "fit";
    let tiles: Rect[] = [];
    let box = { w: 0, h: 0 };
    // 好几路时每一块都在整数设备像素上：整个画面对齐了，1:1 显示的那几路就不会发虚
    let snap = true;
    if (main.length === 1) {
      const m = main[0];
      const { w: fw, h: fh } = this.frameSize(m);
      const size = area ? fitSize(fw, fh, area.w, area.h, false, store.get().immersive) : { w: Math.round(fw * zoom), h: Math.round(fh * zoom), exact: zoom === 1 };
      tiles = [{ x: 0, y: 0, w: size.w, h: size.h }];
      box = size;
      // 1:1 显示，或者画面增强时 canvas 就是显示的大小（Worker 按同样的算法放大好了）：不能再让浏览器插值
      snap = size.exact || renderPlan(fw, fh, area, enhance).enhance;
      this.sendLayout(m, area, enhance);
    } else if (main.length > 1) {
      const placed = layoutTiles(placeDisplays(main.map((i) => this.displays[this.shown[i]])), area, tileMode, zoom);
      tiles = placed.tiles;
      box = placed;
    }
    const ss = this.screen.style;
    ss.width = `${box.w / dpr}px`;
    ss.height = `${box.h / dpr}px`;
    const nextTiles: TileRect[] = [];
    if (!this.canvasRects) this.canvasRects = [];
    this.canvases.forEach((c, i) => {
      // 在弹出窗口里：在那边摆
      if (this.canvasHome[i]) {
        this.canvasRects[i] = null;
        return;
      }
      const st = c.style;
      const k = main.indexOf(i);
      const tile = tiles[k];
      if (k < 0 || !tile) {
        st.display = "none";
        this.canvasRects[i] = null;
        return;
      }
      st.display = "";
      let size = { w: tile.w, h: tile.h };
      if (main.length > 1) {
        // 这一路的画面还没到：先按它的显示器的宽高比
        const { w: fw, h: fh } = this.frameSize(i);
        size = fitSize(fw, fh, tile.w, tile.h, false, store.get().immersive);
        this.sendLayout(i, area ? { w: tile.w, h: tile.h } : null, enhance);
      }
      const left = (tile.x + Math.floor((tile.w - size.w) / 2)) / dpr;
      const top = (tile.y + Math.floor((tile.h - size.h) / 2)) / dpr;
      const width = size.w / dpr;
      const height = size.h / dpr;
      st.left = `${left}px`;
      st.top = `${top}px`;
      st.width = `${width}px`;
      st.height = `${height}px`;
      this.canvasRects[i] = { left, top, width, height };
      if (showingAll) {
        const disp = this.displays[this.shown[i]];
        nextTiles.push({ index: disp?.index ?? this.shown[i], left, top, width, height });
      }
    });
    this.tileRects = nextTiles;
    this.panHeightActive = tileMode === "fitHeight" && !!area && box.w > area.w;
    ss.left = ss.top = "";
    if (snap && !this.nativeScale) {
      // 1:1 显示时左上角要落在整数设备像素上：差半个像素浏览器也会插值，文字又糊了
      const c = this.screen.getBoundingClientRect();
      const align = (v: number) => (Math.round(v * dpr) - v * dpr) / dpr;
      ss.left = `${align(c.left)}px`;
      ss.top = `${align(c.top)}px`;
    }
    return true;
  }

  /**
   * 摆好一个弹出窗口里的画面：和主窗口只有一路时一样，在窗口里 1:1 或等比缩放（弹出窗口总是按窗口大小显示）。
   * 窗口可能在另一个显示器上，设备像素比例按它的算
   */
  private layoutPopout(d: Detached) {
    const p = d.popout;
    const i = this.canvasHome.indexOf(p);
    const c = this.canvases[i];
    const area = p.viewport;
    if (!c || !area) return;
    const dpr = p.dpr;
    const enhance = store.get().enhance;
    const displayIdx = this.displays.findIndex((x) => x.name === d.name);
    const display = displayIdx >= 0 ? this.displays[displayIdx] : undefined;
    const targetAppWin = displayIdx >= 0 ? this.appWindowForDisplay(displayIdx) : this.appWindow;
    const { w: fw, h: fh } = this.frames[i] ?? (display ? { w: display.width, h: display.height } : this.frameSize(i));
    const standalone = isStandaloneMacApp(this.application, OS, api.kind);
    if (this.application) void p.fitApplication?.(fw, fh, targetAppWin, this.hostPlatform);
    const size = fitSize(fw, fh, area.w, area.h, standalone, p.fullscreen);
    this.sendLayout(i, area, enhance);
    const ss = p.screen.style;
    ss.width = `${size.w / dpr}px`;
    ss.height = `${size.h / dpr}px`;
    const st = c.style;
    st.display = "";
    st.left = st.top = "0px";
    st.width = ss.width;
    st.height = ss.height;
    ss.left = ss.top = "";
    if (size.exact || renderPlan(fw, fh, area, enhance).enhance) {
      const r = p.screen.getBoundingClientRect();
      const align = (v: number) => (Math.round(v * dpr) - v * dpr) / dpr;
      ss.left = `${align(r.left)}px`;
      ss.top = `${align(r.top)}px`;
    }
  }

  /** 第 i 路画面的大小（像素）：画面还没到时按它的显示器（还不知道是哪个时是 16:9） */
  private frameSize(i: number): { w: number; h: number } {
    const f = this.frames[i];
    if (f) return f;
    const d = this.displays[this.shown[i]];
    return d ? { w: d.width, h: d.height } : { w: 16, h: 9 };
  }

  /** 告诉 Worker 第 stream 路画面怎么显示（变了才发）。不增强时显示区域用不上，不发：拖动窗口边框时不用每一下都重画 */
  private sendLayout(stream: number, area: Area | null, enhance: EnhanceLevel) {
    const shown = enhance === "off" ? null : area;
    const key = `${shown ? `${shown.w}x${shown.h}` : "-"}/${enhance}`;
    if (key === this.sentLayouts[stream]) return;
    this.sentLayouts[stream] = key;
    this.view.setLayout(stream, shown, enhance);
  }

  /** 原始大小（可滚动）显示 */
  private get nativeScale() {
    return this.scaleMode === "native" && this.interactive;
  }

  /** 现在显示几路画面：对方说的（显示器的序号都对得上、都有 canvas 时），至少一路 */
  private get streamCount(): number {
    const n = this.shown.length;
    const ok = n <= this.canvases.length && this.shown.every((i) => i < this.displays.length);
    return n > 1 && ok ? n : 1;
  }

  /** 对方说了现在的显示器列表和每一路画面是哪个显示器（对方没说的时候只有第 0 路） */
  private setShown(displays: DisplayInfo[], current: number, shown: number[] | undefined) {
    this.displays = displays;
    this.currentDisplay = current;
    this.shown = shown?.length ? shown : [current];
    // If the host's reported streams disagree with `sentView` (e.g. host `follow_view` shifted
    // display indices after mounting a left-side virtual display), invalidate `sentView` so
    // `updateView()` / `selectDisplay()` never suppress sending the desired `view` command.
    if (
      this.sentView &&
      (this.sentView.length !== this.shown.length ||
        this.sentView.some((s, i) => s.display !== this.shown[i]))
    ) {
      this.sentView = null;
    }
    // 第一次：只看一个显示器时就看对方开始时给的那个（主显示器）
    if (this.wantName === null) this.wantName = displays[current]?.name ?? null;
    // 弹出去的显示器没了（对方拔掉了）、对方不能同时发好几路了：关掉它的窗口（手机小窗与副屏单屏借用豁免）
    for (const name of [...this.popouts.keys()]) {
      const allowSingleStream = name === this.phonePopoutName || name === this.borrowedDisplayName;
      if ((!allowSingleStream && this.maxStreams < 2) || (displays.length > 0 && !displays.some((d) => d.name === name))) {
        this.dropPopout(name);
      }
    }
    const wantDisplays = this.sid !== null && !this.disposed ? this.wanted() : [];
    // If the user already selected a newer display whose name still exists in `displays`, keep
    // canvases aligned to `wantDisplays` so an in-flight stale `HostMsg::Displays` never thrashes
    // the canvas back and forth (which would strand a static desktop blank when `view == self.view`).
    this.placeCanvases(wantDisplays.length > 0 ? wantDisplays : this.shown);
  }

  /** 一路画面的新 canvas，放进 `home`（null = 主窗口）的画面里，还没交给 Worker */
  private newCanvas(home: Popout | null): HTMLCanvasElement {
    const c = (home?.doc ?? document).createElement("canvas");
    c.className = "remote-canvas";
    c.width = 16;
    c.height = 9;
    (home?.screen ?? this.screen).appendChild(c);
    return c;
  }

  /**
   * 每一路画面的 canvas 放进它的显示器所在的窗口（`displays` 的第 i 项是第 i 路要显示的显示器），要在对方发这一路之前做好：
   * 还没有 canvas 的路新建；显示器换了窗口（弹出去了、放回来了）的路换一个新的 canvas 交给 Worker
   * （交出去的 canvas 不能挪到别的窗口里，Worker 换上新的解码器，自己要关键帧）。
   * 主窗口里至少留一路：都在弹出窗口里了（例如主窗口看的那个显示器拔掉了）就把第 0 路的放回来
   */
  private placeCanvases(displays: number[], replace: boolean | readonly boolean[] = false) {
    if (this.application && this.appFirstSeq === undefined) return;
    const n = Math.min(displays.length, MAX_STREAMS);
    const allowAllPopped =
      this.application ||
      (this.borrowedDisplayName !== null &&
        (this.popouts.has(this.borrowedDisplayName) || this.opening.has(this.borrowedDisplayName))) ||
      this.isPhonePopped;
    if (!allowAllPopped && n > 0 && displays.slice(0, n).every((d) => this.homeOf(d))) {
      this.dropPopout(this.displays[displays[0]].name);
    }
    const targetedKeyframes: number[] = [];
    const now = performance.now();
    for (let i = 0; i < n; i++) {
      const displayIdx = displays[i];
      const home = this.homeOf(displayIdx);
      const prevDisplay = this.canvasDisplay[i];
      const forceReplace = Array.isArray(replace) ? Boolean(replace[i]) : Boolean(replace);
      const decision = decideStreamCanvasReplacement(
        Boolean(this.canvases[i]),
        prevDisplay,
        displayIdx,
        this.canvasHome[i] !== home,
        forceReplace,
        this.shown[i] === displayIdx,
      );
      if (!decision.replace) {
        this.canvasDisplay[i] = displayIdx;
        continue;
      }
      const childWin = this.application && displayIdx > 0 ? this.activeAppWindows?.[displayIdx] : undefined;
      const closingUntil = childWin ? this.closingChildUntil?.get(childWin.id) : undefined;
      const isClosingChild = closingUntil !== undefined && now < closingUntil && home === null;
      if (decision.requestTargetedKeyframe && !isClosingChild) {
        targetedKeyframes.push(i);
      }
      if (this.application && i === 0) this.appReady = false;
      this.canvases[i]?.remove();
      const c = this.newCanvas(home);
      this.canvases[i] = c;
      this.canvasHome[i] = home;
      this.canvasDisplay[i] = displayIdx;
      if (prevDisplay !== undefined && prevDisplay !== displayIdx) {
        const targetDisp = this.displays[displayIdx];
        if (targetDisp && targetDisp.width > 0 && targetDisp.height > 0) {
          this.frames[i] = { w: targetDisp.width, h: targetDisp.height };
        }
      }
      // Worker has a fresh decoder for this stream: re-send layout on next render pass.
      this.sentLayouts[i] = "";
      const streamSeq = this.application
        ? (this.appFirstSeqs?.[displayIdx] ?? (displayIdx === 0 ? this.appFirstSeq : undefined))
        : undefined;
      this.view.addCanvas(i, c, streamSeq);
    }
    const keepCount = Math.max(1, n);
    if (this.canvases.length > keepCount) {
      for (let i = keepCount; i < this.canvases.length; i++) {
        this.canvases[i]?.remove();
        this.view.removeCanvas?.(i);
      }
      this.canvases.splice(keepCount);
    }
    if (this.canvasHome.length > keepCount) this.canvasHome.splice(keepCount);
    if (this.canvasDisplay.length > keepCount) this.canvasDisplay.splice(keepCount);
    if (this.frames.length > keepCount) this.frames.splice(keepCount);
    if (this.sentLayouts.length > keepCount) this.sentLayouts.splice(keepCount);
    if (this.canvasRects && this.canvasRects.length > keepCount) this.canvasRects.splice(keepCount);
    for (const stream of targetedKeyframes) {
      this.view.requestKeyframe(stream);
    }
  }

  /** 第 display 个显示器在哪个窗口里：弹出去了的是它的弹出窗口，否则是主窗口（null） */
  private homeOf(display: number): Popout | null {
    const name = this.displays[display]?.name;
    return (name !== undefined && this.popouts.get(name)?.popout) || null;
  }

  private isSuppressedMainAppChild(stream: number): boolean {
    if (!this.application || stream <= 0) return false;
    const displayIdx = this.canvasDisplay?.[stream] ?? this.shown[stream] ?? stream;
    const dispName = this.displays[displayIdx]?.name;
    if (dispName && this.opening.has(dispName)) return true;
    const w = this.activeAppWindows?.[displayIdx];
    const suppressedUntil = w ? this.closingChildUntil?.get(w.id) : undefined;
    return suppressedUntil !== undefined && performance.now() < suppressedUntil;
  }

  /** 在主窗口里显示的是第几路（别的在弹出窗口里） */
  private get mainStreams(): number[] {
    const out: number[] = [];
    for (let i = 0; i < this.streamCount; i++) {
      if (!this.canvasHome[i] && !this.isSuppressedMainAppChild(i)) out.push(i);
    }
    return out;
  }

  /** 指针（屏幕坐标）在主窗口里的第几路画面上的哪里：落在缝里、外面时是最近的那一路的边上 */
  private locate(x: number, y: number): { x: number; y: number; stream: number; windowId?: number } {
    const main = this.mainStreams;
    const hit = hitTest(main.map((i) => this.canvases[i].getBoundingClientRect()), x, y);
    const stream = hit ? main[hit.index] : (main[0] ?? 0);
    const displayIdx = this.canvasDisplay?.[stream] ?? this.shown[stream] ?? stream;
    const windowId = this.application ? this.appWindowForDisplay(displayIdx)?.id : undefined;
    return hit
      ? { x: hit.x, y: hit.y, stream, ...(windowId !== undefined ? { windowId } : {}) }
      : { x: 0, y: 0, stream, ...(windowId !== undefined ? { windowId } : {}) };
  }

  /** 指针（弹出窗口里的坐标）在那个窗口的画面上的哪里 */
  private locatePopout(popout: Popout, x: number, y: number): { x: number; y: number; stream: number; windowId?: number } {
    const i = this.canvasHome.indexOf(popout);
    const c = this.canvases[i];
    const hit = c ? hitTest([c.getBoundingClientRect()], x, y) : null;
    const stream = Math.max(0, i);
    const displayIdx = this.canvasDisplay?.[stream] ?? this.shown[stream] ?? stream;
    const windowId = this.application ? this.appWindowForDisplay(displayIdx)?.id : undefined;
    return hit
      ? { x: hit.x, y: hit.y, stream, ...(windowId !== undefined ? { windowId } : {}) }
      : { x: 0, y: 0, stream, ...(windowId !== undefined ? { windowId } : {}) };
  }

  /**
   * 想看的显示器（第 i 项是第 i 路）：只看一个时是选的那个，再加上弹出去的；都看时它在第 0 路（切换时这一路不用重建），
   * 接着是别的。对方的路数不够时先保证选的那个和弹出去的
   */
  private wanted(): number[] {
    const n = this.displays.length;
    if (!n) return [];
    if (this.application) {
      const limit = Math.min(Math.max(1, this.maxStreams), MAX_STREAMS, n);
      return Array.from({ length: limit }, (_, i) => i);
    }
    let first = this.displays.findIndex((d) => d.name === this.wantName);
    if (first < 0) first = this.currentDisplay < n ? this.currentDisplay : 0;
    const limit = Math.min(this.maxStreams, MAX_STREAMS);
    if (limit < 2) return [first];
    const popped = (i: number) => this.popouts.has(this.displays[i].name);
    const rest = this.displays.map((_, i) => i).filter((i) => i !== first && (this.allDisplays || popped(i)));
    const order = [first, ...rest];
    if (order.length <= limit) return order;
    const keep = new Set(order.filter((i) => i === first || popped(i)).slice(0, limit));
    for (const i of order) if (keep.size < limit) keep.add(i);
    return order.filter((i) => keep.has(i));
  }

  /**
   * 想看的显示器，带着每一路按它在显示区域里的大小要的短边上限（见 fit.ts；不用缩小、原始大小显示、
   * 还不知道显示区域时是 0：不限）。主窗口里的按主窗口算，弹出去的按它的窗口算。对方和画质设置里的上限取较严的
   */
  private wantedView(): StreamView[] {
    const ds = this.wanted();
    const limits = ds.map(() => 0);
    const vp = this.viewport;
    // 在主窗口里的是第几项
    const main = ds.map((_, k) => k).filter((k) => !this.homeOf(ds[k]));
    const infos = main.map((k) => this.displays[ds[k]]);
    if (vp && !this.nativeScale && infos.length === 1) {
      const d = infos[0];
      const ratio = d.width > 0 && d.height > 0 ? Math.min(vp.w / d.width, vp.h / d.height) : 1;
      // 仅在显示区域已接近被控端原生分辨率时保持源分辨率（如 4K 全屏差 1~2px 造成 3838×2158，
      // 或 4K 屏窗口模式留出标题栏/工具栏占比 >= 88%）；在 2.5K/1440p 屏幕上仍按实际视口匹配，
      // 避免为超出屏幕的 4K 像素付出翻倍的硬件编码耗时与网络带宽
      limits[main[0]] =
        ratio >= 0.985 || (this.settings.maxShort === 0 && ratio >= 0.88)
          ? 0
          : viewMaxShort(d.width, d.height, vp.w, vp.h);
    } else if (vp && !this.nativeScale && infos.length > 1) {
      const tileMode: LayoutTileMode =
        this.interactive && this.allDisplays && this.allDisplaysFit === "panHeight" ? "fitHeight" : "fit";
      const { tiles } = layoutTiles(placeDisplays(infos), vp, tileMode);
      infos.forEach((d, j) => (limits[main[j]] = viewMaxShort(d.width, d.height, tiles[j].w, tiles[j].h)));
    }
    ds.forEach((display, k) => {
      const area = this.homeOf(display)?.viewport;
      const d = this.displays[display];
      if (area) {
        const nativeApp = isStandaloneMacApp(this.application, OS, api.kind) && this.settings.maxShort === 0;
        limits[k] = viewMaxShort(d.width, d.height, area.w, area.h, nativeApp);
      }
    });
    return ds.map((display, k) => ({ display, maxShort: limits[k] }));
  }

  /**
   * 告诉对方看哪几个显示器、每一路要多大的画面（变了才发）。换了显示器马上发；只是显示区域变了时，
   * 一段时间没变过就马上发，连续变化时（拖动窗口边框、窗口动画）等停下来再发，免得对方一直重建编码器。
   * `now`：不等（用户刚切换了、刚连上）
   */
  private updateView(now = false) {
    if (this.sid === null || this.disposed) return;
    if (this.application && this.appFirstSeq === undefined) return;
    const want = this.wantedView();
    if (!want.length) return;
    clearTimeout(this.viewTimer);
    this.viewTimer = undefined;
    const sent = this.sentView;
    if (sent && sameView(sent, want)) return;
    const moved = !sent || sent.length !== want.length || sent.some((s, i) => s.display !== want[i].display);
    const apply = () => {
      this.viewTimer = undefined;
      if (this.sid === null) return;
      // Per-stream canvas replacement inside placeCanvases replaces only streams whose display or
      // target window actually changed, preserving static untouched streams across multi-display
      // add/remove while clearing stale frames on single-stream display switches.
      this.placeCanvases(want.map((v) => v.display));
      this.sentView = want;
      this.command({ cmd: "view", sid: this.sid, streams: want });
      // Immediately position newly created canvases and refresh canvasRects without waiting for
      // the next HostMsg::Displays or decoded frame size callback.
      this.layout();
    };
    const t = performance.now();
    const quiet = t - this.viewAt >= VIEW_LIMIT_DELAY_MS;
    this.viewAt = t;
    if (now || moved || quiet) apply();
    else this.viewTimer = window.setTimeout(apply, VIEW_LIMIT_DELAY_MS);
  }

  // ───────────────────────── 可见性 / 设置 ─────────────────────────

  /** 标签在控制台中可见（包括总览）和控制台本身可见是两件事。 */
  setVisible(inView: boolean, consoleHidden = false) {
    const mode: VideoMode = consoleHidden ? "paused" : inView ? "active" : "background";
    if (mode === this.mainVideo) return;
    this.mainVideo = mode;
    this.syncVideo();
  }

  /** 每个会话单独判断：有任一弹窗可见就保持原画质。单窗口会话弹出后，主窗口里没有画面。 */
  private syncVideo() {
    if (this.disposed || this.kind === "terminal") return;
    let mode: VideoMode = this.application && this.popouts.size ? "paused" : this.mainVideo;
    for (const { popout } of this.popouts.values()) {
      if (!popout.hidden) {
        mode = "active";
        break;
      }
    }
    const previous = this.videoMode;
    if (mode === previous) return;
    this.videoMode = mode;
    if (this.sid === null) return; // 握手完成时统一补发
    this.pushSettings();
    if (mode === "active" || previous === "paused") this.view.requestKeyframe();
  }

  /** 是否为当前正在查看的会话（只有它播放声音、只有它收本机的麦克风） */
  setForeground(v: boolean) {
    if (this.foreground === v) return;
    this.foreground = v;
    this.syncAudio();
    this.syncMic();
    this.syncGamepads();
  }

  /** 把本机的手柄插到对方电脑上（开关）。关掉时对方拔掉它们，打开时重新发一遍手柄现在的样子 */
  setGamepadEnabled(v: boolean) {
    if (this.gamepadEnabled === v) return;
    this.gamepadEnabled = v;
    if (!v && this.gamepadState !== null) {
      this.enqueue(Array.from({ length: MAX_PADS }, (_, pad) => ({ type: "gamepadRemoved", pad }) as const), true);
    }
    if (v && this.gamepadClaimed) gamepads.resync(this);
    this.emit();
  }

  /** 本机的手柄发得过去：开关打开着，对方能接（插不上的也发：对方在用到时再试） */
  get gamepadSendable(): boolean {
    return this.gamepadEnabled && (this.gamepadState === "ready" || this.gamepadState === "failed");
  }

  /**
   * 手柄：正在查看、画面可以操作、非观看模式、连着、对方说了它能不能接时，本机的手柄交给这个会话（接不了的也要：按下按钮时说一声为什么）。
   * 不再交给它时，GamepadHub 先让对方把按着的手柄放回原位
   */
  private syncGamepads() {
    const want =
      this.foreground && this.interactive && !this.viewOnly
      && this.sid !== null && !this.disposed && this.gamepadState !== null;
    if (want === this.gamepadClaimed) return;
    this.gamepadClaimed = want;
    if (want) gamepads.claim(this);
    else gamepads.release(this);
  }

  /** 本机手柄的输入（GamepadHub 只在这个会话是正在操作的那个时交过来） */
  gamepadInput(events: InputEvent[], urgent: boolean) {
    if (this.gamepadSendable) {
      this.enqueue(events, urgent);
      return;
    }
    // 对方接不了：第一次按下按钮时说一声为什么（不盖住别的提示）
    const pressed = events.some((e) => e.type === "gamepad" && (e.buttons ?? 0) !== 0);
    if (pressed && this.gamepadEnabled && this.gamepadState !== null && !this.gamepadTold) {
      this.gamepadTold = true;
      if (!this.notice) {
        this.notice = { kind: "gamepadUnavailable", state: this.gamepadState, platform: this.hostPlatform, detail: this.gamepadDetail };
        this.emit();
      }
    }
  }

  /** 把本机麦克风发给对方（第一次打开时浏览器会问能不能用麦克风） */
  setMicEnabled(v: boolean) {
    this.micEnabled = v;
    if (v) this.micError = null;
    this.syncMic();
    this.emit();
  }

  /** 请求远端 macOS 被控端一键安装、升级或重载虚拟麦克风驱动（将在对方桌面弹出系统授权框） */
  setupRemoteMicDriver() {
    if (this.sid === null || this.viewOnly || this.disposed) return;
    if (this.hostPlatform !== "mac") return;
    if (!this.canInstallMicDriver && this.micDriverState !== "pending_reload") return;
    if (this.micState === "preparing" || this.micDriverBusy) return;
    this.micDriverBusy = true;
    this.micDriverError = null;
    this.command({ cmd: "setupMicDriver", sid: this.sid });
    this.emit();
  }

  /** 开启 / 关闭被控端的防窥隐私屏（对方不支持或尚未报告状态时忽略） */
  setPrivacyScreen(enabled: boolean) {
    if (this.sid === null || this.disposed || this.privacyState === null || this.privacyState === "unsupported") return;
    if (enabled && this.notice?.kind === "privacyLocalExit") {
      this.notice = null;
      this.emit();
    }
    if (!enabled && this.privacyMutePending && !this.muteHostAudio) {
      this.privacyMutePending = false;
      this.privacyMuteUndoPending = true;
    }
    this.command({ cmd: "privacy", sid: this.sid, enabled });
  }

  /** 本次连接首次收到对方隐私屏状态且连接已就绪时，按设备偏好自动开启一次 */
  private applyAutoPrivacy() {
    if (this.autoPrivacyApplied || this.sid === null || this.disposed || this.privacyState === null) return;
    this.autoPrivacyApplied = true;
    if (this.privacyState === "off" && this.autoPrivacy) {
      this.setPrivacyScreen(true);
    }
  }

  /** 连接上时是否自动开启防窥隐私屏（默认关闭，按设备记住） */
  get autoPrivacy(): boolean {
    return this.autoPrivacyPref ?? false;
  }

  /** 已显式保存或修改的自动隐私屏偏好（未设置过时为 undefined，不写入设备配置） */
  get autoPrivacyPreference(): boolean | undefined {
    return this.autoPrivacyPref;
  }

  setAutoPrivacy(enabled: boolean) {
    if (this.autoPrivacy === enabled) return;
    this.autoPrivacyPref = enabled;
    this.onInputSettingsChange?.(this);
    this.emit();
  }

  /** 是否记住开启"静音被控端声音"（默认关闭，按设备记住） */
  get muteHostAudio(): boolean {
    return this.muteHostAudioPref ?? false;
  }

  /** 已显式保存或修改的被控端静音偏好 */
  get muteHostAudioPreference(): boolean | undefined {
    return this.muteHostAudioPref;
  }

  /** 开启 / 关闭被控端外放静音（同时按设备记住偏好，手动操作覆盖隐私屏自动联动） */
  setHostMute(enabled: boolean) {
    this.privacyLinkedHostMute = false;
    this.privacyMutePending = false;
    this.privacyMuteUndoPending = false;
    this.privacyMuteUnmuteInFlight = false;
    if (this.muteHostAudioPref !== enabled) {
      this.muteHostAudioPref = enabled;
      this.onInputSettingsChange?.(this);
    }
    if (this.sid !== null && !this.disposed && this.hostMuteState !== null && this.hostMuteState !== "unsupported") {
      this.command({ cmd: "hostMute", sid: this.sid, enabled });
    }
    this.emit();
  }

  /** 连接首次收到被控端外放静音能力时，若设备偏好开启（或隐私屏已开启）则自动开启一次 */
  private applyAutoHostMute() {
    if (
      this.hostMuteApplied ||
      this.sid === null ||
      this.disposed ||
      this.hostMuteState === null ||
      this.hostMuteState === "unsupported"
    ) {
      return;
    }
    this.hostMuteApplied = true;
    if (this.hostMuteState === "off") {
      if (this.muteHostAudio) {
        this.command({ cmd: "hostMute", sid: this.sid, enabled: true });
      } else if (this.privacyState === "on") {
        this.privacyLinkedHostMute = true;
        this.privacyMutePending = true;
        this.privacyMuteUndoPending = false;
        this.privacyMuteUnmuteInFlight = false;
        this.command({ cmd: "hostMute", sid: this.sid, enabled: true });
      }
    }
  }

  /** 隐私屏开关时的默认联动：开启隐私屏默认静音被控端外放，关闭隐私屏时还原仅由联动开启的静音 */
  private linkHostMuteForPrivacy(privacyOn: boolean) {
    if (this.sid === null || this.disposed || this.hostMuteState === null || this.hostMuteState === "unsupported") {
      return;
    }
    if (privacyOn) {
      this.privacyMuteUndoPending = false;
      if (this.hostMuteState === "off" || this.privacyMuteUnmuteInFlight) {
        if (!this.muteHostAudio) {
          this.privacyLinkedHostMute = true;
          this.privacyMutePending = true;
        }
        this.privacyMuteUnmuteInFlight = false;
        this.command({ cmd: "hostMute", sid: this.sid, enabled: true });
      }
    } else if (!this.muteHostAudio) {
      if (this.privacyMutePending) {
        this.privacyMutePending = false;
        this.privacyLinkedHostMute = false;
        this.privacyMuteUndoPending = true;
      } else if (this.privacyLinkedHostMute) {
        this.privacyLinkedHostMute = false;
        if (this.hostMuteState === "on") {
          this.privacyMuteUndoPending = false;
          this.privacyMuteUnmuteInFlight = true;
          this.command({ cmd: "hostMute", sid: this.sid, enabled: false });
        }
      }
    }
  }

  /** 发送远程电源操作（锁屏 / 睡眠 / 重启 / 关机；仅桌面端且非观看模式有效） */
  sendPower(action: PowerAction) {
    if (this.sid === null || this.disposed || this.viewOnly || this.hostPlatform === "android") return;
    if (action === "lock") {
      this.justLockedLocally = true;
    }
    this.command({ cmd: "power", sid: this.sid, action });
  }

  // ───────────────────────── 锁屏感知与加密解锁 ─────────────────────────

  get autoUnlock(): boolean {
    return this.autoUnlockPref ?? false;
  }

  get autoUnlockPreference(): boolean | undefined {
    return this.autoUnlockPref;
  }

  setAutoUnlock(enabled: boolean) {
    if (this.autoUnlock === enabled) return;
    this.autoUnlockPref = enabled;
    this.onInputSettingsChange?.(this);
    this.emit();
  }

  async refreshUnlockSecretState(clearLatch = false): Promise<boolean> {
    if (!api.unlockSecretHas) {
      this.hasUnlockSecret = false;
      return false;
    }
    try {
      const has = await api.unlockSecretHas(this.code);
      if (!this.disposed) {
        Object.assign(this, applyUnlockSecretCheck(this, has, clearLatch));
        this.emit();
      }
      return has;
    } catch {
      if (!this.disposed) {
        this.hasUnlockSecret = false;
        this.unlockError = t("unlock.unreadable");
        this.emit();
      }
      return false;
    }
  }

  beginManualUnlock() {
    this.manualUnlockPending = true;
    this.emit();
  }

  cancelManualUnlock() {
    if (!this.manualUnlockPending) return;
    this.manualUnlockPending = false;
    this.emit();
  }

  async saveUnlockSecret(secret: string): Promise<void> {
    if (!api.unlockSecretSave) throw new Error("not supported");
    await api.unlockSecretSave(this.code, secret);
    if (this.disposed) return;
    if (api.unlockSecretHas) {
      await this.refreshUnlockSecretState(true);
      return;
    }
    this.hasUnlockSecret = true;
    this.unlockLatched = false;
    this.unlockError = null;
    this.emit();
  }

  async deleteUnlockSecret(): Promise<void> {
    if (!api.unlockSecretDelete) throw new Error("not supported");
    await api.unlockSecretDelete(this.code);
    if (this.disposed) return;
    if (api.unlockSecretHas) {
      await this.refreshUnlockSecretState(true);
      return;
    }
    this.hasUnlockSecret = false;
    this.unlockLatched = false;
    this.unlockError = null;
    this.emit();
  }

  private startStatusPolling() {
    this.stopStatusPolling();
    if (this.disposed || this.sid === null || !api.unlockSecretHas) return;
    if (!supportsUnlockPlatform(this.hostPlatform)) return;
    const pollOnce = () => {
      if (this.disposed || this.sid === null || this.state !== "live" || this.statusSupported === false) return;
      if (this.videoMode !== "active") return;
      this.command({ cmd: "querySystemStatus", sid: this.sid, reqId: this.statusReqSeq++ });
    };
    pollOnce();
    this.statusLegacyTimer = setTimeout(() => {
      if (this.statusSupported === null) {
        this.statusSupported = false;
        this.stopStatusPolling();
      }
    }, 6000);
    this.statusPollTimer = setInterval(pollOnce, 2500);
  }

  private stopStatusPolling() {
    if (this.statusPollTimer !== undefined) {
      clearInterval(this.statusPollTimer);
      this.statusPollTimer = undefined;
    }
    if (this.statusLegacyTimer !== undefined) {
      clearTimeout(this.statusLegacyTimer);
      this.statusLegacyTimer = undefined;
    }
  }

  private onSystemStatus(rep: SystemStatusReply) {
    this.statusSupported = true;
    if (this.statusLegacyTimer !== undefined) {
      clearTimeout(this.statusLegacyTimer);
      this.statusLegacyTimer = undefined;
    }
    this.systemStatus = rep;
    const decision = reconcileSystemStatus(
      { entryLockChecked: this.entryLockChecked, justLockedLocally: this.justLockedLocally, hasUnlockSecret: this.hasUnlockSecret, manualUnlockPending: this.manualUnlockPending, unlockBusy: this.unlockBusy, unlockLatched: this.unlockLatched },
      rep,
      this,
    );
    this.entryLockChecked = decision.entryLockChecked;
    this.justLockedLocally = decision.justLockedLocally;
    if (decision.clearLatch) this.unlockLatched = false;
    if (decision.clearError) this.unlockError = null;
    if (decision.refreshApplications && this.sid !== null) {
      this.command({ cmd: "application", sid: this.sid, window: null });
    }
    if (decision.shouldAutoUnlock) void this.triggerUnlock();
  }

  async recheckApplicationLock() {
    const sid = this.sid;
    if (!this.application || sid === null || this.checkingLock || this.unlockBusy || this.disposed) return;
    if (!api.checkApplicationLock || api.kind !== "desktop" || !supportsUnlockPlatform(this.hostPlatform)) {
      return this.listApplications();
    }
    this.checkingLock = true;
    this.emit();
    try {
      const result = await api.checkApplicationLock(sid, this.code, this.hostPlatform);
      if (this.disposed || sid !== this.sid || this.unlockBusy) return;
      const decision = applyRecheckResult(result, this.appState);
      if (decision.clearLatch) this.unlockLatched = false;
      if (decision.clearError) this.unlockError = null;
      if (decision.errorKey) this.unlockError = t(decision.errorKey);
      if (decision.listApplications) this.listApplications();
    } catch {
      if (!this.disposed && sid === this.sid && !this.unlockBusy) this.unlockError = t("unlock.checkFailed");
    } finally {
      this.checkingLock = false;
      if (!this.disposed) this.emit();
    }
  }

  async triggerUnlock(manual?: string): Promise<UnlockResult | null> {
    if (!canRunManualUnlock(manual, this.application, this.appState, api.kind === "desktop")) {
      return null;
    }
    if (this.disposed || this.sid === null || this.state !== "live" || !this.hostPlatform || !api.unlockSession) {
      return null;
    }
    if (this.viewOnly || this.unlockBusy) return null;
    if (manual !== undefined) this.manualUnlockPending = false;
    this.unlockBusy = true;
    this.unlockError = null;
    this.emit();
    const sid = this.sid;
    try {
      const res = await api.unlockSession(sid, this.code, this.hostPlatform, manual);
      if (this.disposed || this.sid !== sid) return res;
      const decision = applyUnlockResult(res, {
        application: this.application,
        appState: this.appState,
        hostPlatform: this.hostPlatform,
      });
      if (decision.errorKey) {
        this.unlockError = t(decision.errorKey);
        return res;
      }
      if (decision.clearLatch) this.unlockLatched = false;
      if (decision.systemStatus) this.systemStatus = decision.systemStatus;
      if (decision.refreshApplications && this.sid !== null) {
        this.command({ cmd: "application", sid: this.sid, window: null });
      } else if (decision.pollStatus && this.sid !== null) {
        this.command({ cmd: "querySystemStatus", sid: this.sid, reqId: this.statusReqSeq++ });
      }
      return res;
    } catch (e) {
      if (!this.disposed && this.sid === sid) {
        const decision = classifyUnlockError(extractUnlockError(e), manual !== undefined);
        if (decision.latch) this.unlockLatched = true;
        this.unlockError = decision.key ? t(decision.key) : (decision.raw ?? "unlock failed");
      }
      return null;
    } finally {
      if (!this.disposed) {
        this.unlockBusy = false;
        if (this.application && this.sid === sid && this.unlockLatched && this.appState === "choose") {
          void this.recheckApplicationLock();
        }
        this.emit();
      }
    }
  }

  // ───────────────────────── 手机远控辅助（鼠标快捷键 & 竖屏小窗） ─────────────────────────

  setMousePhoneShortcuts(enabled: boolean) {
    if (this.mousePhoneShortcuts === enabled) return;
    this.mousePhoneShortcuts = enabled;
    writePref(PHONE_SHORTCUTS_KEY, enabled ? "1" : "0");
    this.emit();
  }

  get phoneVideoLandscape(): boolean {
    const f = this.frames[0];
    if (this.videoReady && f && f.w > 16 && f.h > 16) return f.w > f.h;
    const d = this.displays[0];
    if (d && d.width > 0 && d.height > 0) return d.width > d.height;
    return false;
  }

  get isPhonePopped(): boolean {
    return (
      this.phonePopoutName !== null &&
      (this.popouts.has(this.phonePopoutName) || this.opening.has(this.phonePopoutName))
    );
  }

  private syncPhonePopoutSize(w: number, h: number) {
    if (!this.phonePopoutName || w <= 0 || h <= 0) return;
    const orient: "portrait" | "landscape" = w > h ? "landscape" : "portrait";
    if (orient === this.lastPhonePopoutOrientation) return;
    this.lastPhonePopoutOrientation = orient;
    const p = this.popouts.get(this.phonePopoutName)?.popout;
    if (p) void p.fitPhoneAspect(w, h);
  }

  popOutPhone(): Popout | null {
    if (this.hostPlatform !== "android" || this.state !== "live" || this.disposed) return null;
    const disp = this.displays[0];
    if (!disp) return null;
    const name = disp.name;
    const existing = this.popouts.get(name)?.popout;
    if (existing) {
      this.phonePopoutName = name;
      existing.focus();
      this.emit();
      return existing;
    }
    const f = this.frames[0];
    const hasRealFrame = this.videoReady && f && f.w > 16 && f.h > 16;
    const vw = hasRealFrame ? f.w : disp.width || 1080;
    const vh = hasRealFrame ? f.h : disp.height || 2400;
    const popout = Popout.open(this.hostName || this.code, {
      phone: true,
      width: vw > vh ? 680 : 380,
      height: vw > vh ? 440 : 780,
    });
    if (!popout) return null;
    this.phonePopoutName = name;
    this.lastPhonePopoutOrientation = vw > vh ? "landscape" : "portrait";
    this.opening.set(name, popout);
    popout.onClosed = () => {
      if (this.opening.get(name) === popout) this.opening.delete(name);
      if (this.phonePopoutName === name) {
        this.phonePopoutName = null;
        this.lastPhonePopoutOrientation = null;
      }
      this.emit();
    };
    const onReady = () => {
      this.opening.delete(name);
      if (this.disposed || this.popouts.has(name) || !this.displays.some((d) => d.name === name)) {
        popout.close();
        if (this.phonePopoutName === name) this.phonePopoutName = null;
        return;
      }
      this.attachPopout(name, popout);
      void popout.fitPhoneAspect(vw, vh, true);
    };
    if (popout.ready) onReady();
    else popout.onReady = onReady;
    this.emit();
    return popout;
  }

  dockPhone() {
    if (!this.phonePopoutName) return;
    const name = this.phonePopoutName;
    this.phonePopoutName = null;
    this.lastPhonePopoutOrientation = null;
    const idx = this.displays.findIndex((d) => d.name === name);
    if (idx >= 0 && (this.popouts.has(name) || this.opening.has(name))) {
      this.dockDisplay(idx);
    } else {
      this.emit();
    }
  }

  /** 会话进入 live 且 sid 就绪时，若本设备开启了"断开后自动锁屏"则告知被控端一次 */
  private syncLockOnDisconnect() {
    if (
      this.lockOnDisconnectSynced ||
      this.sid === null ||
      this.disposed ||
      this.hostPlatform === null ||
      this.hostPlatform === "android"
    ) {
      return;
    }
    this.lockOnDisconnectSynced = true;
    if (this.lockOnDisconnect) {
      this.command({ cmd: "lockOnDisconnect", sid: this.sid, enabled: true });
    }
  }

  /** 断开连接时是否自动锁定远程电脑（默认关闭，按设备记住） */
  get lockOnDisconnect(): boolean {
    return this.lockOnDisconnectPref ?? false;
  }

  /** 已显式保存或修改的断开后自动锁屏偏好（未设置过时为 undefined，不写入设备配置） */
  get lockOnDisconnectPreference(): boolean | undefined {
    return this.lockOnDisconnectPref;
  }

  setLockOnDisconnect(enabled: boolean) {
    if (this.hostPlatform === "android" || this.lockOnDisconnect === enabled) return;
    this.lockOnDisconnectPref = enabled;
    if (this.sid !== null && !this.disposed) {
      this.lockOnDisconnectSynced = true;
      this.command({ cmd: "lockOnDisconnect", sid: this.sid, enabled });
    }
    this.onInputSettingsChange?.(this);
    this.emit();
  }

  /** 正在把本机麦克风发给对方（本机已真正打开采集且对方就绪） */
  get micLive(): boolean {
    return this.micCapturingReady && this.micState === "ready";
  }

  /** 订阅本机麦克风实时输入电平（0..1），仅在麦克风菜单展开时挂接，关闭即注销 */
  subscribeMicLevel(fn: (level: number) => void): () => void {
    this.micLevelListeners.add(fn);
    return () => {
      this.micLevelListeners.delete(fn);
    };
  }

  /** Switches preferred local input device (empty = system default); hot-restarts capture if active. */
  setMicDeviceId(deviceId: string, force = false) {
    const next = deviceId.trim();
    const mismatchAfterFallback =
      this.micCapturing && next !== "" && this.micActiveDeviceId !== null && this.micActiveDeviceId !== next;
    if (!force && !this.micFallbackNotice && !mismatchAfterFallback && this.micDeviceId === next) return;
    this.micDeviceId = next;
    writeSessionPref(MIC_DEVICE_KEY, next);
    this.micFallbackNotice = false;
    this.micError = null;
    if (!this.micCapturing) {
      this.emit();
      return;
    }
    const startGen = ++this.micStartGen;
    this.micCapturingReady = false;
    this.micActiveDeviceId = null;
    this.micActiveLabel = null;
    this.emit();
    this.mic
      .restart(next || null)
      .then((res) => {
        const applied = applyMicCaptureCompleted(
          startGen === this.micStartGen,
          this.micCapturing,
          res,
        );
        if (!applied) return;
        this.micCapturingReady = applied.ready;
        this.micActiveDeviceId = applied.activeDeviceId;
        this.micActiveLabel = applied.activeLabel;
        this.micFallbackNotice = applied.fallbackNotice;
        this.emit();
      })
      .catch((e: unknown) => {
        if (startGen !== this.micStartGen || !this.micCapturing) return;
        this.micFailed(typeof e === "string" ? (e as MicError) : "failed");
      });
  }

  /**
   * 麦克风：开关打开、正在查看这个会话、对方能接（不是 unsupported）时告诉对方打开（对方没有设备、别人占着的时候
   * 它会一直等着，能用了自动接上）；对方说 ready 时才采集本机的麦克风。不满足了就停止采集、告诉对方关掉（放开设备）
   */
  private syncMic() {
    const want =
      this.micEnabled && this.foreground && this.sid !== null && !this.disposed
      && this.micState !== null && this.micState !== "unsupported";
    if (want !== this.micOn && this.sid !== null) this.command({ cmd: "mic", sid: this.sid, enabled: want });
    this.micOn = want;
    const capture = want && this.micState === "ready";
    if (capture === this.micCapturing) return;
    this.micCapturing = capture;
    if (!capture) {
      this.micStartGen++;
      this.micCapturingReady = false;
      this.micActiveDeviceId = null;
      this.micActiveLabel = null;
      this.micFallbackNotice = false;
      this.mic.stop();
      return;
    }
    const startGen = ++this.micStartGen;
    this.micCapturingReady = false;
    this.micActiveDeviceId = null;
    this.micActiveLabel = null;
    this.micFallbackNotice = false;
    this.mic
      .start(this.micDeviceId || null)
      .then((res) => {
        const applied = applyMicCaptureCompleted(
          startGen === this.micStartGen,
          this.micCapturing,
          res,
        );
        if (!applied) return;
        this.micCapturingReady = applied.ready;
        this.micActiveDeviceId = applied.activeDeviceId;
        this.micActiveLabel = applied.activeLabel;
        this.micFallbackNotice = applied.fallbackNotice;
        this.emit();
      })
      .catch((e: unknown) => {
        if (startGen !== this.micStartGen || !this.micCapturing) return;
        this.micFailed(typeof e === "string" ? (e as MicError) : "failed");
      });
  }

  /** 本机采集不了麦克风：关掉开关（原因显示在麦克风的菜单里），用户再打开时重试 */
  private micFailed(e: MicError) {
    this.micStartGen++;
    this.micCapturing = false;
    this.micCapturingReady = false;
    this.micActiveDeviceId = null;
    this.micActiveLabel = null;
    this.micFallbackNotice = false;
    this.mic.stop();
    this.micError = e;
    this.micEnabled = false;
    this.syncMic();
    this.emit();
  }

  setAudioEnabled(v: boolean) {
    this.audioEnabled = v;
    this.syncAudio();
    this.emit();
  }

  /** 音画同步开关：打开后画面会推迟到与声音对齐（操作反馈也会跟着变慢） */
  setAvSync(v: boolean) {
    this.avSync = v;
    this.applySyncState();
    this.emit();
  }

  /** 同步只在开关打开且正在播放声音时生效；不生效时排队的画面立即显示，声音也不再为画面额外等待 */
  private applySyncState() {
    this.syncOn = this.avSync && this.audioOn;
    this.view.setSync(this.syncOn);
  }

  private syncAudio() {
    const want = this.audioEnabled && this.foreground && this.sid !== null && !this.disposed;
    if (want === this.audioOn) return;
    this.audioOn = want;
    if (want) this.audio.enable();
    else this.audio.disable();
    this.applySyncState();
    // 关闭时也通知被控端停止采集，不占带宽
    if (this.sid !== null) this.command({ cmd: "audio", sid: this.sid, enabled: want });
    // 被控端不再采集，之前"无法采集声音"的状态也就作废了（再打开时它会重新报告）
    if (!want) this.clearAudioError();
  }

  private clearAudioError() {
    const shown = this.notice?.kind === "audioFailed";
    if (this.audioError === null && !shown) return;
    this.audioError = null;
    if (shown) this.notice = null;
    this.emit();
  }

  setInteractive(v: boolean) {
    this.interactive = v;
    this.input.interactive = v;
    if (!v) this.releaseAll();
    this.syncGamepads();
    syncShortcutCapture();
    this.layout();
  }

  /** 当前会话是否需要拦截 macOS 原生快捷键（Ctrl+方向键、Cmd+W/Q/H/M；有活跃可交互画面或弹出窗口） */
  capturesShortcuts(): boolean {
    if (OS === "mac" && api.kind === "desktop" && this.application && this.popouts.size > 0) {
      return !this.disposed && this.state === "live" && [...this.popouts.values()].some(
        (d) => d.input.interactive && d.popout.doc?.hasFocus?.(),
      );
    }
    return !this.disposed && this.state === "live" && (this.interactive || this.popouts.size > 0);
  }

  /** 把 macOS 原生事件拦截器转发来的快捷键交给当前聚焦的画面 */
  handleNativeKey(ev: NativeKeyEvent): boolean {
    if (this.disposed || this.state !== "live") return false;
    for (const d of this.popouts.values()) {
      if (d.popout.win?.document?.hasFocus?.()) {
        d.input.injectNativeKey(ev.code, ev.down, ev.modifier);
        return true;
      }
    }
    if (!this.interactive || (OS === "mac" && typeof document !== "undefined" && !document.hasFocus())) return false;
    const ae = typeof document !== "undefined" ? document.activeElement : null;
    if (ae && (ae.tagName === "INPUT" || ae.tagName === "TEXTAREA")) return false;
    this.input.injectNativeKey(ev.code, ev.down, ev.modifier);
    return true;
  }

  updateSettings(s: QualitySettings) {
    const prevMaxShort = this.settings.maxShort;
    this.settings = s;
    this.pushSettings();
    if (prevMaxShort !== s.maxShort) this.updateView(true);
    this.emit();
    this.onSettingsChange?.(this);
  }

  /**
   * 知道对方支持哪些格式之后：
   * - 未手动固定编码格式（`!codecPinned`）时，自动升级/切换到双方均支持的最高优先级格式（AV1 > HEVC > H.264）；
   * - 已手动固定编码格式（`codecPinned: true`）且双方都支持时保留用户的选择，不支持则回退并解除固定。
   */
  private fitCodec() {
    const decoders = store.get().decoders;
    const best = bestCodec(decoders, this.hostCodecs);
    if (this.settings.codecPinned) {
      if (codecUsable(this.settings.codec, decoders, this.hostCodecs)) return;
      const next: QualitySettings = { ...this.settings, codec: best };
      delete next.codecPinned;
      if (best !== "h265") delete next.chroma444;
      this.updateSettings(next);
      return;
    }
    if (this.settings.chroma444 && this.canChroma444) {
      if (this.settings.codec === "h265") return;
      this.updateSettings({ ...this.settings, codec: "h265", chroma444: true });
      return;
    }
    if (this.settings.codec === best) return;
    const next: QualitySettings = { ...this.settings, codec: best };
    if (best !== "h265") delete next.chroma444;
    this.updateSettings(next);
  }

  /** 双方是否都支持 HEVC 4:4:4 全色度真彩模式 */
  get canChroma444(): boolean {
    const st = store.get();
    return this.hostChroma444 && Boolean(st.chroma444Decoder) && codecUsable("h265", st.decoders, this.hostCodecs);
  }

  /**
   * 实际发给被控端的画质：不可见时降帧率（有弹出窗口时不算不可见：那里还看着）。分辨率不超过画面的显示区域另外按每一路说（view 命令，见 updateView），
   * 对方和这里的短边上限取较严的
   */
  private effectiveSettings(): QualitySettings {
    const s = { ...this.settings };
    // 仅控制端本地持久化标志，不发送给被控端
    delete s.codecPinned;
    // 游戏模式，或 iPad 无线副屏模式下尚未确认宿主支持独立光标位置数据报（兼容旧宿主/Windows）时，由被控端画入视频帧；
    // 一旦确认宿主支持 `cursorPos`，关闭 `drawCursor`（SCK showsCursor=false），彻底消除双光标与静止画面重编码。
    delete s.drawCursor;
    if (this.input.mode === "game" || (isIpadDisplayMode() && !this.hostCursorPos)) {
      s.drawCursor = true;
    }
    // 仅在双方均支持 HEVC 4:4:4 且当前为 HEVC 时下发 chroma444，避免老版本或不支持设备误请求
    if (s.chroma444 && (s.codec !== "h265" || !this.canChroma444)) {
      delete s.chroma444;
    }
    delete s.videoPaused;
    if (this.videoMode === "paused") s.videoPaused = true;
    if (this.videoMode !== "active" && s.fps > BACKGROUND_FPS) {
      // 保持每帧的字节预算不变：只降帧率时，恒定码率编码器会把静止画面的补帧也填得很大。
      s.bitrateKbps = Math.max(MIN_BITRATE_KBPS, Math.round((s.bitrateKbps * BACKGROUND_FPS) / s.fps));
      s.fps = BACKGROUND_FPS;
    }
    return s;
  }

  /** 兜底揭示定时器：若远端无显示器或缺少录屏权限一直不出帧，1.6s 后仍撤下准备遮罩以展示提示横幅 */
  private armRevealFallback() {
    if (this.videoReady) return;
    clearTimeout(this.revealTimer);
    this.revealTimer = window.setTimeout(() => {
      this.revealTimer = undefined;
      if (this.disposed || this.state !== "live" || this.videoReady) return;
      this.videoReady = true;
      this.renegotiating = false;
      this.emit();
    }, 1600);
  }

  /** 首帧解码绘制完成：短暂停留吸收首次编码/分辨率切换（若有），随后平滑淡出连接遮罩 */
  private onVideoFrameReady(forceEmit = false) {
    if (this.videoReady) {
      if (forceEmit) this.emit();
      return;
    }
    const delay = this.renegotiating ? 220 : 60;
    this.renegotiating = false;
    clearTimeout(this.revealTimer);
    this.revealTimer = window.setTimeout(() => {
      this.revealTimer = undefined;
      if (this.disposed || this.state !== "live" || this.videoReady) return;
      this.videoReady = true;
      this.emit();
    }, delay);
    if (forceEmit) this.emit();
  }

  private pushSettings() {
    if (this.sid === null) return;
    const eff = this.effectiveSettings();
    if (this.lastSentSettings && sameQuality(eff, this.lastSentSettings)) return;
    this.lastSentSettings = eff;
    if (!this.videoReady) this.renegotiating = true;
    this.command({ cmd: "settings", sid: this.sid, settings: eff });
  }

  /** 只看对方的第 index 个显示器（它在单独的窗口里的话先放回来） */
  selectDisplay(index: number) {
    const d = this.displays[index];
    if (d && this.isPopped(index)) this.dockDisplay(index);
    if (!d || (!this.allDisplays && this.wantName === d.name && this.currentDisplay === index && this.shown[0] === index)) return;
    this.releaseAll();
    this.allDisplays = false;
    this.wantName = d.name;
    if (this.currentDisplay !== index || this.shown[0] !== index) this.sentView = null;
    this.updateView(true);
    this.emit();
  }

  /** 能同时看对方所有的显示器：对方有不止一个显示器，也能同时发好几路画面 */
  get canShowAll(): boolean {
    return this.displays.length > 1 && this.maxStreams > 1;
  }

  /** 同时看对方所有的显示器（每个显示器一路画面，按它们在对方桌面上的位置拼在一起）/ 只看一个 */
  setAllDisplays(on: boolean) {
    if (this.allDisplays === on) return;
    this.releaseAll();
    this.allDisplays = on;
    this.updateView(true);
    this.emit();
  }

  /** 处理多屏快捷键（Ctrl+Alt+1~9 / 0 / `）；单屏或无对应显示器时返回 false 交还给被控端 */
  private handleDisplayShortcut(action: DisplayShortcutAction): boolean {
    if (this.displays.length <= 1) return false;
    const showingAll = this.allDisplays && this.shown.length > 1;
    if (action === "all") {
      if (!this.canShowAll) return false;
      const next = !showingAll;
      this.setAllDisplays(next);
      this.onDisplayToast?.({ kind: "all", on: next });
      return true;
    }
    if (action === "cycle") {
      const n = this.displays.length;
      const curPos = this.displays.findIndex((d) => d.index === this.currentDisplay);
      const start = curPos >= 0 ? curPos : 0;
      for (let step = 1; step <= n; step++) {
        const candidate = this.displays[(start + step) % n];
        if (this.isPopped(candidate.index)) continue;
        if (candidate.index === this.currentDisplay && !showingAll) continue;
        this.selectDisplay(candidate.index);
        this.onDisplayToast?.({ kind: "display", index: candidate.index });
        return true;
      }
      return false;
    }
    const target = this.displays[action];
    if (!target) return false;
    if (this.isPopped(target.index)) {
      this.focusPopout(target.index);
    } else {
      this.selectDisplay(target.index);
    }
    this.onDisplayToast?.({ kind: "display", index: target.index });
    return true;
  }

  /** 把除当前主画面之外、所有可以弹出的副屏一键弹出到独立窗口，返回实际打开的个数 */
  popOutOthers(): number {
    let opened = 0;
    for (const d of this.displays) {
      if (d.index === this.currentDisplay) continue;
      if (!this.canPopOut(d.index)) continue;
      if (this.popOut(d.index)) opened++;
    }
    if (opened > 0 && this.allDisplays) {
      this.setAllDisplays(false);
    }
    return opened;
  }

  // ───────────────────────── 单窗口会话 ─────────────────────────

  get appInteractive(): boolean {
    return this.appReady && (this.appState === "active" || this.appState === "inactive");
  }

  private handoffApplication() {
    if (!this.onApplicationClosed || this.disposed || this.state !== "live") return;
    const { view, sessions } = store.get();
    const next = resolveApplicationHandoff({
      hasClosedHandler: true,
      disposed: this.disposed,
      state: this.state,
      appReady: this.appReady,
      popoutCount: this.popouts.size,
      activeViewId: view,
      sessionId: this.id,
      sessions: sessions.map((s) => ({
        id: s.id,
        application: s.application,
        isPoppedZero: s.isPopped(0),
      })),
    });
    if (!next) return;
    store.setImmersive(false);
    if (next !== "minimize") return store.setView(next);
    store.newTab();
    void api.frame?.minimize().catch(error => console.warn("cannot minimize console", error));
  }

  appWindowForDisplay(index: number): AppWindow | null {
    if (!this.application) return null;
    return this.activeAppWindows?.[index] ?? (index === 0 ? this.appWindow : null);
  }

  private clearApplication() {
    clearTimeout(this.viewTimer);
    this.appFirstSeq = undefined;
    this.appFirstSeqs = [];
    this.activeAppWindows = [];
    this.closingChildUntil?.clear();
    this.focusedAppWindowId = null;
    this.appReady = false;
    this.appPopupBlocked = false;
    this.appPopupTimedOut = false;
    this.appState = null;
    this.appWindow = null;
    this.appWindows = [];
    this.sentView = null;
    this.encoder = null;
    this.input.reset();
    for (const [name, opening] of [...this.opening.entries()]) {
      if (name.startsWith("app:")) {
        this.opening.delete(name);
        opening.onClosed = null;
        opening.close();
      }
    }
    for (const name of [...this.popouts.keys()]) {
      if (name.startsWith("app:")) this.dropPopout(name);
    }
    this.dockDisplay(0);
    this.displays = [];
    this.shown = [0];
    // 下一窗口第一帧确认之前，不能让 layoutMain 再显示旧画布（包括已断开的连接）。
    for (let i = 1; i < this.canvases.length; i++) {
      this.canvases[i]?.remove();
      this.view.removeCanvas?.(i);
    }
    if (this.canvases.length > 1) this.canvases.splice(1);
    if (this.canvasHome.length > 1) this.canvasHome.splice(1);
    if (this.canvasDisplay.length > 1) this.canvasDisplay.splice(1);
    if (this.frames.length > 1) this.frames.splice(1);
    if (this.sentLayouts.length > 1) this.sentLayouts.splice(1);
    if (this.canvasRects && this.canvasRects.length > 1) this.canvasRects.splice(1);
    this.canvases[0]?.remove();
    this.canvasHome[0] = null;
    this.canvasDisplay[0] = undefined;
  }

  /** 将活跃主窗 + 独立子窗口映射为互不重叠的合成显示器列表，名字绑定远端窗口 ID 而非标题。 */
  private setApplicationWindows(windows: readonly AppWindow[]) {
    this.activeAppWindows = windows.slice(0, MAX_STREAMS);
    this.appWindow = this.activeAppWindows[0] ?? null;
    let nextX = 0;
    this.displays = this.activeAppWindows.map((w, index) => {
      const info = buildAppDisplayInfo(w, index, nextX);
      nextX += Math.max(2, w.width) + 32;
      return info;
    });
    this.currentDisplay = 0;
    this.shown = this.displays.length > 0 ? this.displays.map((_, i) => i) : [0];
  }

  private onApplications(ev: Extract<SessionEvent, { type: "applications" }>) {
    const outcome = resolveApplicationEvent(
      {
        appWindow: this.appWindow,
        appFirstSeq: this.appFirstSeq,
        activeWindows: this.activeAppWindows,
        appFirstSeqs: this.appFirstSeqs,
        appState: this.appState,
        supportsDedicated: this.supportsDedicated,
        dedicated: this.dedicated,
        unlockLatched: this.unlockLatched,
        unlockBusy: this.unlockBusy,
      },
      ev,
      { hostPlatform: this.hostPlatform, isDesktopApi: api.kind === "desktop", hasCheckLockApi: Boolean(api.checkApplicationLock) },
    );
    this.supportsDedicated = outcome.supportsDedicated;
    this.dedicated = outcome.dedicated;
    if (outcome.kind === "ignore") return;
    if (outcome.kind === "update") {
      const now = performance.now();
      const closingMap = (this.closingChildUntil ??= new Map());
      for (const [childId, until] of [...closingMap.entries()]) {
        if (now >= until || !outcome.windows.some((w, idx) => idx > 0 && w.id === childId)) {
          closingMap.delete(childId);
        }
      }
      const activeNames = new Set(outcome.windows.map((w) => `app:${w.id}`));
      for (const [name, opening] of [...this.opening.entries()]) {
        if (name.startsWith("app:") && !activeNames.has(name)) {
          this.opening.delete(name);
          opening.onClosed = null;
          opening.close();
        }
      }
      for (const name of [...this.popouts.keys()]) {
        if (name.startsWith("app:") && !activeNames.has(name)) {
          this.dropPopout(name);
        }
      }
      if (this.focusedAppWindowId !== null && !outcome.windows.some((w) => w.id === this.focusedAppWindowId)) {
        this.focusedAppWindowId = outcome.window.id;
      }

      this.setApplicationWindows(outcome.windows);
      this.appState = outcome.appState;
      this.appFirstSeq = outcome.firstSeq;
      this.appFirstSeqs = [...outcome.streamFirstSeqs];
      outcome.windows.forEach((win, idx) => {
        if (outcome.replaceStreams[idx] || !this.frames[idx]) {
          this.frames[idx] = { w: win.width, h: win.height };
        }
      });

      const autoPopChildren =
        this.appSeparate &&
        !this.appPopupBlocked &&
        (this.isPopped(0) || isStandaloneMacApp(this.application, OS, api.kind));
      if (autoPopChildren) {
        for (let idx = 1; idx < outcome.windows.length; idx++) {
          const childWin = outcome.windows[idx];
          const suppressedUntil = closingMap.get(childWin.id);
          if (suppressedUntil !== undefined && now < suppressedUntil) continue;
          if (!this.isPopped(idx) && this.popOut(idx)) {
            this.focusedAppWindowId = childWin.id;
          }
        }
      }

      const want = this.wanted();
      if (outcome.replaceStreams.some(Boolean) || this.canvases.length !== want.length) {
        this.placeCanvases(want, outcome.replaceStreams);
      }
      this.layout();
      this.updateView();
      return;
    }
    this.clearApplication();
    this.appWindows = outcome.windows;
    this.appState = outcome.appState;
    if (outcome.clearUnlockError) this.unlockError = null;
    if (outcome.recheckLock) void this.recheckApplicationLock();
    if (this.preferredApp) {
      const action = resolvePreferredAppAction(this.preferredApp, outcome.appState, outcome.windows);
      this.preferredApp = action.nextPreferred;
      if (action.matched) {
        this.preferredAppMiss = null;
        this.selectApplication(action.matched.id, this.appSeparate);
        return;
      }
      if (action.missedApp) {
        this.preferredAppMiss = action.missedApp;
      }
    }
  }

  setAppSeparate(separate: boolean) {
    if (this.appSeparate === separate) return;
    this.appSeparate = separate;
    this.emit();
  }

  /** 由用户点击触发，先开本地窗口以保留浏览器的用户激活；被拦截时继续在标签页里操作。 */
  selectApplication(id: number, separate: boolean) {
    const w = this.appWindows.find((item) => item.id === id);
    if (!this.application || !w || this.appWindow || this.sid === null || this.state !== "live") return;
    this.preferredApp = null;
    this.preferredAppMiss = null;
    if (this.code) recordQuickApp(this.code, w.title);
    this.appWindows = [];
    this.appState = null;
    this.appSeparate = separate;
    this.focusedAppWindowId = w.id;
    this.setApplicationWindows([w]);
    if (separate) this.appPopupBlocked = !this.popOut(0);
    this.command({ cmd: "application", sid: this.sid, window: id,
      ...(this.supportsDedicated && this.dedicated ? { dedicated: true } : {}) });
    this.emit();
  }

  listApplications() {
    if (!this.application || this.sid === null || this.state !== "live") return;
    this.preferredApp = null;
    this.preferredAppMiss = null;
    this.clearApplication();
    this.command({ cmd: "application", sid: this.sid, window: null });
    this.emit();
  }

  clearPreferredAppMiss() {
    if (!this.preferredAppMiss) return;
    this.preferredAppMiss = null;
    this.emit();
  }

  activateApplication() {
    if (this.appWindow && this.sid !== null) {
      this.command({ cmd: "application", sid: this.sid, window: this.appWindow.id });
      if (this.isPopped(0)) this.focusPopout(0);
      else this.focus();
    }
  }

  // ───────────────────────── 弹出窗口（见 popout.ts） ─────────────────────────

  /** 放在单独窗口里的显示器（第几个）和它们的窗口：界面在这些窗口里画工具栏（PopoutView） */
  get popoutWindows(): { display: number; popout: Popout; gamePaused: boolean }[] {
    const out: { display: number; popout: Popout; gamePaused: boolean }[] = [];
    for (const d of this.popouts.values()) {
      const display = this.displays.findIndex((x) => x.name === d.name);
      if (display >= 0) out.push({ display, popout: d.popout, gamePaused: d.input.gamePaused });
    }
    return out;
  }

  /** 第 index 个显示器放在单独的窗口里了（或者正在打开） */
  isPopped(index: number): boolean {
    const name = this.displays[index]?.name;
    return name !== undefined && (this.popouts.has(name) || this.opening.has(name));
  }

  /**
   * 能把第 index 个显示器放到单独的窗口里：连着、对方能同时发好几路画面；正在看着的（同时看所有的显示器时）
   * 放出去之后主窗口里还要留下至少一个，没在看的要对方还能多发一路
   */
  canPopOut(index: number): boolean {
    if (this.application) {
      const win = this.appWindowForDisplay(index);
      const limit = Math.min(Math.max(1, this.maxStreams), MAX_STREAMS);
      return Boolean(win) && index >= 0 && index < limit && this.state === "live" && !this.isPopped(index);
    }
    if (!this.displays[index] || this.state !== "live" || this.maxStreams < 2 || this.isPopped(index)) return false;
    const want = this.wanted();
    if (want.includes(index)) return want.filter((i) => !this.isPopped(i)).length > 1;
    const pending = [...this.opening.keys()].filter((name) => !want.some((i) => this.displays[i].name === name));
    return want.length + pending.length < Math.min(this.maxStreams, MAX_STREAMS);
  }

  /**
   * 把第 index 个显示器放到单独的窗口里（要在点击里调用：浏览器只在用户操作里让开新窗口）。
   * 窗口准备好了才把画面换过去；打不开（例如浏览器拦住了）时返回 false
   */
  popOut(index: number): boolean {
    if (!this.canPopOut(index)) return false;
    const name = this.displays[index].name;
    const targetAppWin = this.appWindowForDisplay(index);
    const isChildApp = this.application && index > 0;
    const popout = Popout.open(
      targetAppWin?.title || this.hostName || this.code,
      this.application
        ? {
            application: true,
            child: isChildApp,
            width: targetAppWin?.width,
            height: targetAppWin?.height,
            scalePercent: targetAppWin?.scale_percent,
            hostPlatform: this.hostPlatform,
            deviceCode: this.code,
            appTitle: targetAppWin?.title,
          }
        : undefined,
    );
    if (!popout) return false;
    if (this.application && !isChildApp) {
      this.appPopupBlocked = false;
      this.appPopupTimedOut = false;
    }
    this.opening.set(name, popout);
    popout.onClosed = () => {
      if (this.opening.get(name) === popout) {
        this.opening.delete(name);
        if (this.application && !isChildApp) {
          this.appPopupTimedOut = popout.loadTimedOut;
          this.appPopupBlocked = true;
        }
      }
      this.emit();
    };
    popout.onReady = () => {
      this.opening.delete(name);
      if (this.disposed || this.popouts.has(name) || !this.displays.some((d) => d.name === name)) popout.close();
      else this.attachPopout(name, popout);
    };
    this.emit();
    return true;
  }

  /** 弹出窗口准备好了：这个显示器的画面换过去，挂上鼠标键盘 */
  private attachPopout(name: string, popout: Popout) {
    if (!popout.isChild) {
      this.appPopupBlocked = false;
      this.appPopupTimedOut = false;
    }
    if (this.application) popout.root.classList.add("application");
    const input = this.newInput(popout.screen, (x, y) => this.locatePopout(popout, x, y));
    input.onHoverFocus = () => popout.focus();
    input.setMode(this.input.mode, false);
    input.setRemoteCursorHidden(!this.cursorVisible);
    const d: Detached = { name, popout, input };
    this.popouts.set(name, d);
    const appWinId = this.application && name.startsWith("app:") ? Number(name.slice(4)) : NaN;
    if ((this.application || isStandaloneMacApp(this.application, OS, api.kind)) && popout.win?.addEventListener) {
      const onFocus = () => {
        syncShortcutCapture();
        if (
          this.application &&
          Number.isFinite(appWinId) &&
          this.sid !== null &&
          this.state === "live" &&
          !this.disposed &&
          this.focusedAppWindowId !== appWinId
        ) {
          this.focusedAppWindowId = appWinId;
          this.command({ cmd: "application", sid: this.sid, window: appWinId });
        }
      };
      (this.popoutFocusHandlers ??= new Map()).set(name, onFocus);
      popout.win.addEventListener("focus", onFocus);
      popout.win.addEventListener("blur", syncShortcutCapture);
    }
    // 用户关掉了窗口：独立子窗仅关闭远端对应子窗而不中断主会话；主应用窗关闭时结束会话或放回主窗口
    popout.onClosed = () => {
      if (this.popouts.get(name) !== d) return;
      this.dropPopout(name);
      if (this.application) {
        const isRootApp = this.appWindow !== null && name === `app:${this.appWindow.id}`;
        if (!isRootApp && Number.isFinite(appWinId)) {
          (this.closingChildUntil ??= new Map()).set(appWinId, performance.now() + 1500);
          if (this.focusedAppWindowId === appWinId) {
            this.focusedAppWindowId = this.appWindow?.id ?? null;
          }
          if (this.sid !== null && !this.disposed) {
            this.command({ cmd: "closeApplicationWindow", sid: this.sid, window: appWinId });
          }
          this.popoutsChanged();
          return;
        }
        for (const [openName, openPop] of [...this.opening.entries()]) {
          if (openName.startsWith("app:")) {
            this.opening.delete(openName);
            openPop.onClosed = null;
            openPop.close();
          }
        }
        for (const childName of [...this.popouts.keys()]) {
          if (childName.startsWith("app:")) this.dropPopout(childName);
        }
        if (this.onApplicationClosed) {
          this.onApplicationClosed();
          return;
        }
      }
      if (this.borrowedDisplayName === name) {
        this.cleanupBorrowState();
      }
      if (this.phonePopoutName === name) {
        this.phonePopoutName = null;
        this.lastPhonePopoutOrientation = null;
      }
      this.popoutsChanged();
    };
    popout.onResize = () => this.layout();
    popout.onVisibilityChange = () => this.syncVideo();
    popout.onChange = () => this.emit();
    // 主窗口里按着的键、鼠标键先放开
    this.releaseAll();
    this.popoutsChanged();
    this.handoffApplication();
    popout.focus();
  }

  /** 关掉 name 的弹出窗口（不重新摆画面，调用的地方接着摆）。在那边按着的键、鼠标键让对方都放开 */
  private dropPopout(name: string) {
    const d = this.popouts.get(name);
    if (!d) return;
    this.popouts.delete(name);
    const onFocus = this.popoutFocusHandlers?.get(name);
    if (onFocus) {
      this.popoutFocusHandlers?.delete(name);
      d.popout.win?.removeEventListener?.("focus", onFocus);
      d.popout.win?.removeEventListener?.("blur", syncShortcutCapture);
    } else if (isStandaloneMacApp(this.application, OS, api.kind)) {
      d.popout.win?.removeEventListener?.("focus", syncShortcutCapture);
      d.popout.win?.removeEventListener?.("blur", syncShortcutCapture);
    }
    if (this.phonePopoutName === name) {
      this.phonePopoutName = null;
      this.lastPhonePopoutOrientation = null;
    }
    d.input.dispose();
    d.popout.onClosed = null;
    d.popout.onVisibilityChange = null;
    d.popout.close();
    this.releaseAll();
    // 远端拔掉显示器也会走这里，不一定经过 popoutsChanged。
    this.syncVideo();
  }

  /** 弹出 / 放回了显示器：重新摆好画面，马上告诉对方看哪几个、每一路要多大 */
  private popoutsChanged() {
    this.placeCanvases(this.wanted());
    this.layout();
    this.updateView(true);
    this.syncVideo();
    this.emit();
  }

  /** 把第 index 个显示器放回主窗口（关掉它的窗口） */
  dockDisplay(index: number) {
    const name = this.displays[index]?.name;
    if (name === undefined) return;
    const opening = this.opening.get(name);
    if (opening) {
      this.opening.delete(name);
      opening.close();
    }
    if (!this.popouts.has(name)) return this.emit();
    this.dropPopout(name);
    if (this.borrowedDisplayName === name) {
      this.cleanupBorrowState();
    }
    this.popoutsChanged();
  }

  /** 切到第 index 个显示器的弹出窗口 */
  focusPopout(index: number) {
    const name = this.displays[index]?.name;
    if (name !== undefined) this.popouts.get(name)?.popout.focus();
  }

  setClipboardSync(v: boolean) {
    this.clipboardSync = v;
    if (this.sid !== null) this.command({ cmd: "clipboardSync", sid: this.sid, enabled: v });
    this.emit();
  }

  // ───────────────────────── 剪贴板里的文件（见 files.ts） ─────────────────────────

  /**
   * 这里复制的文件（粘贴、拖到画面上的）：公告给对方，它粘贴时才来取。剪贴板同步关着、还没连上时不发。
   * 返回公告了没有
   */
  offerFiles(files: LocalFiles): boolean {
    if (this.sid === null || !this.clipboardSync || this.viewOnly) return false;
    api.offerFiles(this.sid, files).catch((e) => {
      // 对方的版本旧，不支持剪贴板里的文件
      this.setNotice({ kind: "filesUnsupported" });
      console.warn("can't offer the files", e);
      this.emit();
    });
    return true;
  }

  /** 把对方复制的文件（remoteFiles）取下来 */
  async downloadRemoteFiles() {
    const offer = this.remoteFiles;
    if (!offer || this.sid === null || this.fileTransfer || this.download) return;
    const ctrl = new AbortController();
    this.fileTransferAbort = ctrl;
    this.download = { done: 0, total: 0 };
    this.fileTransfer = {
      doneBytes: 0,
      totalBytes: 0,
      doneFiles: 0,
      totalFiles: offer.items.filter((i) => i.kind === "file").length,
      currentName: offer.items[0]?.path[0] ?? "",
      bytesPerSec: 0,
    };
    this.emit();
    try {
      const saved = await downloadFiles(api, this.sid, offer.clip, offer.items, {
        signal: ctrl.signal,
        onProgress: (p) => {
          if (this.fileTransferAbort !== ctrl) return;
          this.download = { done: p.doneBytes, total: p.totalBytes };
          this.fileTransfer = p;
          this.emit();
        },
      });
      if (saved && this.remoteFiles === offer) this.remoteFiles = null;
    } catch (e) {
      if (!ctrl.signal.aborted) {
        const error = typeof e === "string" ? (e as FileError) : "io";
        const name = offer.items.length === 1 ? offer.items[0].path[0] : `${offer.items.length}`;
        this.setNotice({ kind: "fileError", name, error });
      }
    } finally {
      if (this.fileTransferAbort === ctrl) {
        this.fileTransferAbort = null;
        this.download = null;
        this.fileTransfer = null;
        this.emit();
      }
    }
  }

  /** 取消正在进行的文件下载 */
  cancelFileTransfer() {
    const ctrl = this.fileTransferAbort;
    if (!ctrl && !this.fileTransfer && !this.download) return;
    this.fileTransferAbort = null;
    this.download = null;
    this.fileTransfer = null;
    ctrl?.abort();
    this.emit();
  }

  /** 不要对方复制的文件了（关掉下载的提示） */
  dismissRemoteFiles() {
    this.remoteFiles = null;
    this.emit();
  }

  private clearNoticeTimer() {
    clearTimeout(this.noticeTimer);
    this.noticeTimer = undefined;
  }

  private setNotice(next: SessionNotice | null, autoDismissMs?: number) {
    this.clearNoticeTimer();
    this.notice = next;
    if (next && autoDismissMs) {
      const kind = next.kind;
      const timer = window.setTimeout(() => {
        if (this.noticeTimer !== timer) return;
        this.noticeTimer = undefined;
        if (this.disposed || this.notice?.kind !== kind) return;
        this.notice = null;
        this.emit();
      }, autoDismissMs);
      this.noticeTimer = timer;
    }
  }

  dismissNotice() {
    this.setNotice(null);
    this.emit();
  }

  // ───────────────────────── 输入 ─────────────────────────

  /** 发送一组按键（例如 Win、Alt+Tab 等无法在本地直接按下的组合键） */
  sendCombo(codes: string[]) {
    if (this.viewOnly) return;
    const evs: InputEvent[] = [];
    for (const code of codes) evs.push({ type: "key", code, down: true });
    for (const code of [...codes].reverse()) evs.push({ type: "key", code, down: false });
    this.enqueue(evs, true);
  }

  /** 按住单个按键指定时长后抬起（用于 macOS 长按 Caps Lock 切换系统级大写锁定） */
  sendHoldKey(code: string, holdMs = 600) {
    if (this.viewOnly || this.disposed || this.state !== "live") return;
    this.enqueue([{ type: "key", code, down: true }], true);
    const sid = this.sid;
    setTimeout(() => {
      if (this.disposed || this.viewOnly || this.state !== "live" || this.sid !== sid) return;
      this.enqueue([{ type: "key", code, down: false }], true);
    }, holdMs);
  }

  /** 系统操作（对方是手机时的返回、主页……；只发对方在 hello 里列出的） */
  sendSystem(action: SystemAction) {
    if (this.viewOnly) return;
    if (this.hostActions.includes(action)) this.enqueue([{ type: "system", action }], true);
  }

  sendText(text: string) {
    if (!text || this.viewOnly) return;
    // 统一换行，按 Unicode 码点分块，不能把 UTF-16 代理对切成两条无效的 JSON 字符串。
    const t = text.replace(/\r\n/g, "\n").replace(/\n/g, "\r");
    let piece = "", count = 0;
    for (const char of t) {
      piece += char;
      if (++count === 512) {
        this.enqueue([{ type: "text", text: piece }], true);
        piece = "";
        count = 0;
      }
    }
    if (piece) this.enqueue([{ type: "text", text: piece }], true);
  }

  /** 本次连接是否跨越 macOS ↔ Windows / Linux，可互换物理 Ctrl 与 Command */
  get canSwapCtrlCommand(): boolean {
    return isCrossPlatformMac(this.hostPlatform);
  }

  /** 当前是否开启物理 Ctrl ↔ Command 互换（跨平台且未显式设置时默认开启） */
  get swapCtrlCommand(): boolean {
    return this.swapCtrlCommandPref ?? this.canSwapCtrlCommand;
  }

  /** 已显式保存或修改的偏好（未设置过时为 undefined，不写入设备配置） */
  get swapCtrlCommandPreference(): boolean | undefined {
    return this.swapCtrlCommandPref;
  }

  setSwapCtrlCommand(enabled: boolean) {
    if (!this.canSwapCtrlCommand || this.swapCtrlCommand === enabled) return;
    this.swapCtrlCommandPref = enabled;
    this.onInputSettingsChange?.(this);
    this.emit();
  }

  /** 本次连接是否可切换反转滚轮方向（任意桌面端支持，手机端不支持） */
  get canInvertScroll(): boolean {
    return this.hostPlatform !== "android";
  }

  /**
   * 当前是否反转滚轮方向（未显式设置时默认关闭，按设备记住）。
   * 浏览器 `WheelEvent.deltaY` 已按本机系统滚动偏好归一化为“页面滚动方向”（正值 = 向下滚），
   * 且各平台被控端（macOS `CGEvent`、Windows `MOUSEEVENTF_WHEEL`、Linux X11）均统一把 `dy < 0` 注入为向下滚，
   * 因此跨平台 Mac ↔ Windows / Linux 也无需默认反转；仅在用户手动开启时才翻转。
   */
  get invertScroll(): boolean {
    if (!this.canInvertScroll) return false;
    return this.invertScrollPref ?? false;
  }

  /** 已显式保存或修改的滚轮反转偏好（未设置过时为 undefined，不写入设备配置） */
  get invertScrollPreference(): boolean | undefined {
    return this.invertScrollPref;
  }

  setInvertScroll(enabled: boolean) {
    if (!this.canInvertScroll || this.invertScroll === enabled) return;
    this.invertScrollPref = enabled;
    this.onInputSettingsChange?.(this);
    this.emit();
  }

  /** 鼠标模式（见 input.ts） */
  get mouseMode(): MouseMode { return this.input.mode; }
  /** 本机指针锁定在画面上了 */
  get pointerLocked(): boolean { return this.input.locked; }
  /** 游戏模式下指针没锁定：鼠标不发给对方，点一下画面重新锁定（界面上提示一下） */
  get gamePaused(): boolean { return this.input.gamePaused; }

  /** 换鼠标模式（工具栏的鼠标菜单；快捷键 Ctrl+Alt+Shift+M 由 input.ts 处理）。要在点击里调用：游戏模式马上锁定 */
  setMouseMode(mode: MouseMode) {
    this.input.setMode(mode);
    this.focus();
  }

  focus() { this.input.focus(); }
  private releaseAll() {
    // 自动/一键解锁正在向锁屏密码框注入扫描码时，忽略焦点切换触发的 ReleaseAll，避免中途打断 Shift 组合键
    if (this.unlockBusy) return;
    this.input.releaseAll();
  }
  private enqueue(events: InputEvent[], urgent: boolean) {
    if (!this.viewOnly && !this.unlockBusy) this.input.enqueue(events, urgent);
  }

  // ───────────────────────── 0.4.0 观看模式、按需虚拟屏、副屏借用、边缘 KVM 与免亮屏终端 ─────────────────────────

  setHoverFocusMain(on: boolean) {
    this.hoverFocusMain = on;
  }

  /** 切换观看模式（旁观防误触：前端与被控端双重拦截所有键鼠、剪贴板与变更请求） */
  setViewOnly(enabled: boolean) {
    if (this.viewOnly === enabled) return;
    if (enabled) {
      if (this.kvmMode) this.stopEdgeKvm();
      if (this.gamepadClaimed) {
        this.gamepadClaimed = false;
        gamepads.release(this);
      }
      this.releaseAll();
    }
    this.viewOnly = enabled;
    this.syncGamepads();
    if (this.sid !== null) {
      this.command({ cmd: "viewOnly", sid: this.sid, enabled });
    }
    this.emit();
  }

  /** 请求被控端开启、调整或卸载按需虚拟扩展副屏（macOS CGVirtualDisplay / Windows IddCx） */
  configureVirtualDisplay(
    enabled: boolean,
    width = 1920,
    height = 1080,
    hiDpi = true,
    refreshHz = 60,
    keepWarm?: boolean,
    placement?: string,
  ) {
    if (this.sid === null || (enabled && this.viewOnly)) return;
    this.command({
      cmd: "virtualDisplay",
      sid: this.sid,
      enabled,
      width: width > 0 ? Math.max(640, Math.round(width)) : 0,
      height: height > 0 ? Math.max(480, Math.round(height)) : 0,
      hiDpi,
      refreshHz,
      ...(keepWarm !== undefined ? { keepWarm } : {}),
      ...(placement ? { placement } : {}),
    });
  }

  get isBorrowingSecondary(): boolean {
    return (
      this.borrowedDisplayName !== null &&
      (this.popouts.has(this.borrowedDisplayName) || this.opening.has(this.borrowedDisplayName))
    );
  }

  /**
   * 将指定远端显示器弹出并全屏铺到本机副屏（单屏被控端也支持整屏借出）。
   * 若传入预先在用户点击手势内打开的 `existingPopout` 则直接复用，避免异步唤醒副屏后被浏览器弹窗拦截。
   */
  borrowDisplayToSecondary(
    index: number,
    opts?: { createdVirtual?: boolean; wokeSecondary?: boolean; existingPopout?: Popout | null },
  ): Popout | null {
    const disp = this.displays[index];
    if (!disp || this.state !== "live") {
      opts?.existingPopout?.close();
      return null;
    }
    if (this.borrowedDisplayName && this.borrowedDisplayName !== disp.name) {
      const prevIdx = this.displays.findIndex((d) => d.name === this.borrowedDisplayName);
      if (prevIdx >= 0) this.dockDisplay(prevIdx);
      else this.cleanupBorrowState();
    }
    const name = disp.name;
    this.borrowedDisplayName = name;
    this.borrowCreatedVirtual = Boolean(opts?.createdVirtual);
    this.borrowWokeSecondary = Boolean(opts?.wokeSecondary);
    void api.setSecondaryBorrowActive?.(true);

    const existing = this.popouts.get(name)?.popout;
    if (existing) {
      opts?.existingPopout?.close();
      void (api.placePopoutOnSecondary
        ? api.placePopoutOnSecondary(existing.label, true)
        : existing.setFullscreen(true));
      this.emit();
      return existing;
    }

    const popout = opts?.existingPopout ?? Popout.open(this.hostName || this.code);
    if (!popout) {
      this.cleanupBorrowState();
      return null;
    }
    this.opening.set(name, popout);
    popout.onClosed = () => {
      if (this.opening.get(name) === popout) this.opening.delete(name);
      if (this.borrowedDisplayName === name) this.cleanupBorrowState();
      this.emit();
    };
    const onReady = () => {
      this.opening.delete(name);
      if (this.disposed || this.popouts.has(name) || !this.displays.some((d) => d.name === name)) {
        popout.close();
        if (this.borrowedDisplayName === name) this.cleanupBorrowState();
        return;
      }
      this.attachPopout(name, popout);
      if (api.placePopoutOnSecondary) {
        void api.placePopoutOnSecondary(popout.label, true);
      } else {
        void popout.setFullscreen(true);
      }
    };
    if (popout.ready) onReady();
    else popout.onReady = onReady;
    this.emit();
    return popout;
  }

  stopBorrowSecondary() {
    if (!this.borrowedDisplayName) return;
    const idx = this.displays.findIndex((d) => d.name === this.borrowedDisplayName);
    if (idx >= 0 && (this.popouts.has(this.borrowedDisplayName) || this.opening.has(this.borrowedDisplayName))) {
      this.dockDisplay(idx);
    } else {
      this.cleanupBorrowState();
      this.emit();
    }
  }

  private cleanupBorrowState() {
    const wasBorrowing = this.borrowedDisplayName !== null;
    const createdVirtual = this.borrowCreatedVirtual;
    const wokeSecondary = this.borrowWokeSecondary;
    this.borrowedDisplayName = null;
    this.borrowCreatedVirtual = false;
    this.borrowWokeSecondary = false;
    if (createdVirtual && this.sid !== null) {
      this.configureVirtualDisplay(false);
    }
    if (wokeSecondary) {
      void api.restoreSecondaryDisplay?.();
    }
    if (wasBorrowing || wokeSecondary) {
      void api.setSecondaryBorrowActive?.(false);
    }
  }

  /** 开启键鼠跨屏直控（对方使用自身物理屏幕，可选自动点亮对方 Windows 笔记本内置屏并暂停连续视频流） */
  startEdgeKvm(edge: KvmEdge, pauseVideo = true, wakeHostInternal = false) {
    if (this.viewOnly || this.state !== "live") return;
    if (this.isBorrowingSecondary) this.stopBorrowSecondary();
    this.releaseAll();
    this.kvmMode = { edge, captured: false, pauseVideo, wakeHostInternal };
    if (this.sid !== null) {
      if (wakeHostInternal) {
        this.command({ cmd: "hostInternalDisplay", sid: this.sid, enabled: true });
      }
      this.command({ cmd: "videoEnabled", sid: this.sid, enabled: !pauseVideo });
    }
    this.emit();
  }

  setEdgeKvmCaptured(captured: boolean) {
    if (!this.kvmMode || this.kvmMode.captured === captured) return;
    if (!captured) this.releaseAll();
    this.kvmMode = { ...this.kvmMode, captured };
    this.emit();
  }

  stopEdgeKvm() {
    if (!this.kvmMode) return;
    const prev = this.kvmMode;
    this.kvmMode = null;
    this.releaseAll();
    if (prev.captured) {
      void api.flowSwitchPeer?.(null);
    }
    if (this.sid !== null) {
      if (prev.wakeHostInternal) {
        this.command({ cmd: "hostInternalDisplay", sid: this.sid, enabled: false });
      }
      if (prev.pauseVideo) {
        this.command({ cmd: "videoEnabled", sid: this.sid, enabled: true });
        this.view.requestKeyframe();
      }
    }
    this.emit();
  }

  /** 直接发送原始输入事件（供跨屏直控 KVM 画布转发归一化光标与按键滚轮） */
  sendRawInput(events: InputEvent[], urgent = true) {
    if (this.viewOnly || this.sid === null || events.length === 0) return;
    this.enqueue(events, urgent);
  }

  onTermEvent(cb: (ev: TermSessionEvent) => void): () => void {
    this.termListeners.add(cb);
    return () => void this.termListeners.delete(cb);
  }

  termOpen(
    termId: number,
    cols: number,
    rows: number,
    opts?: { cwd?: string | null; shell?: string | null; admin?: boolean },
  ) {
    if (this.sid === null || this.viewOnly) return;
    this.command({
      cmd: "termOpen",
      sid: this.sid,
      termId,
      cols,
      rows,
      cwd: opts?.cwd ?? null,
      shell: opts?.shell ?? null,
      admin: opts?.admin ?? false,
    });
  }

  termInput(termId: number, dataB64: string) {
    if (this.sid === null || this.viewOnly || !dataB64) return;
    this.command({ cmd: "termInput", sid: this.sid, termId, dataB64 });
  }

  termResize(termId: number, cols: number, rows: number) {
    if (this.sid === null || this.viewOnly) return;
    this.command({ cmd: "termResize", sid: this.sid, termId, cols, rows });
  }

  termClose(termId: number) {
    if (this.sid === null) return;
    this.command({ cmd: "termClose", sid: this.sid, termId });
  }
}

/** 放在单独窗口里的一个显示器（见 popout.ts） */
interface Detached {
  /** 显示器的名字 */
  name: string;
  popout: Popout;
  /** 那个窗口里的画面上的鼠标键盘 */
  input: RemoteInput;
}

/** 光标的一个形状（RGBA，非预乘） */
interface CursorImage {
  w: number;
  h: number;
  hx: number;
  hy: number;
  rgba: Uint8ClampedArray;
  /** 按几种比例缩放、生成好的 CSS cursor（最近用的在前面） */
  made?: { scale: number; css: string }[];
  /** 按比例缓存好的 GPU 叠加层光标贴图（最近用的在前面） */
  overlay?: { scale: number; bg: string; w: number; h: number; hx: number; hy: number; key: string }[];
}

function sameView(a: StreamView[], b: StreamView[]): boolean {
  return a.length === b.length && a.every((v, i) => v.display === b[i].display && v.maxShort === b[i].maxShort);
}

function sameTileRects(a: TileRect[], b: TileRect[]): boolean {
  return (
    a.length === b.length &&
    a.every((t, i) => t.index === b[i].index && t.left === b[i].left && t.top === b[i].top && t.width === b[i].width && t.height === b[i].height)
  );
}

function sameQuality(a: QualitySettings, b: QualitySettings): boolean {
  return a.fps === b.fps && a.bitrateKbps === b.bitrateKbps && a.maxShort === b.maxShort
    && a.adaptive === b.adaptive && a.codec === b.codec
    && !!a.drawCursor === !!b.drawCursor
    && !!a.chroma444 === !!b.chroma444
    && !!a.videoPaused === !!b.videoPaused;
}

const shortcutSessions = new Set<RemoteSession>();
let shortcutCaptureOn = false;
let unlistenNativeKey: (() => void) | null = null;

function syncShortcutCapture() {
  let any = false;
  for (const s of shortcutSessions) {
    if (s.capturesShortcuts()) {
      any = true;
      break;
    }
  }
  if (any && !unlistenNativeKey && api.onNativeKey) {
    unlistenNativeKey = api.onNativeKey((ev) => {
      for (const s of shortcutSessions) {
        if (s.handleNativeKey(ev)) return;
      }
    });
  } else if (!any && unlistenNativeKey) {
    unlistenNativeKey();
    unlistenNativeKey = null;
  }
  if (any !== shortcutCaptureOn) {
    shortcutCaptureOn = any;
    void api.setShortcutCapture?.(any)?.catch(() => {});
  }
}
