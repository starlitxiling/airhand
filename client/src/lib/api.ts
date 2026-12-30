// 与 Rust 端的命令 / 数据结构一一对应。
//
// 控制台有两种运行方式，界面完全相同（见 Backend）。会话都走同一种 WebSocket（console.ts，协议见
// crates/airhand-link/src/console.rs），只是连的地方不同：
// * 桌面版：Tauri 窗口，连本程序只监听 127.0.0.1 的服务；窗口、我的设备这些走 invoke（backend/tauri.ts）；
// * 网页版：浏览器打开 airhand-web（web/）的端口，连它的 `/ws`（backend/web.ts）。
//
// 对会话的操作是 Command（与 Rust 的 airhand_link::controller::Command 相同，Android 也一样），
// 画面 / 光标 / 声音是媒体包（见 media.ts）。样例见 crates/airhand-link/tests/protocol.json。
//
// 和 Rust 之间的 JSON 全都是 camelCase：字段名、枚举值（"h264"、"android"、"quickSettings"），
// 带字段的联合类型用一个字段标明是哪一种（命令 cmd、事件和输入 type、问题和提示 kind）。
import { isTauri } from "@tauri-apps/api/core";
import type { PlacementEdge, RelativePlacement } from "./arrangement";
import { tauriBackend } from "./backend/tauri";
import { webBackend } from "./backend/web";
import type { MediaView, ViewOutput } from "./console";
import type { LocalFiles } from "./files";
import type { NativeFileDropOptions } from "./file-drop";
import type { Lang } from "./i18n";
import type { VisibilityWindow } from "./visibility";

export type { PlacementEdge, RelativePlacement };

export type Codec = "h264" | "h265" | "av1";

/** 与 airhand_proto::session::QualitySettings 对应 */
export interface QualitySettings {
  fps: number;
  bitrateKbps: number;
  /** 输出画面短边上限，0 = 原始分辨率 */
  maxShort: number;
  adaptive: boolean;
  codec: Codec;
  /**
   * 让对方把光标画进画面里（游戏模式，见 input.ts）。不是画质的一部分：由会话按鼠标模式在发出去的时候加上
   * （session.ts 的 effectiveSettings），保存的画质里没有它
   */
  drawCursor?: boolean;
  /** 请求 4:4:4 全色度（真彩）编码；仅 HEVC 硬件编解码双方均支持时生效，不支持自动回退 4:2:0 */
  chroma444?: boolean;
  /** 仅本次视频订阅；旧被控端忽略，按同一条设置里的低帧率和低码率发送。 */
  videoPaused?: boolean;
  /** 仅控制端本地持久化：用户是否在画质面板里显式固定了编码格式；未固定时自动升级到双方均支持的最高优先级格式 */
  codecPinned?: boolean;
}

/**
 * 鼠标模式（见 input.ts 和 airhand_proto::session 的"鼠标"）：
 * auto：平时跟着本机指针，对方隐藏光标时（游戏里转视角）自动锁定、发相对移动（默认）；
 * desktop：一直跟着本机指针，从不锁定；
 * game：锁定本机指针、一直发相对移动，对方把光标画进画面里
 */
export type MouseMode = "auto" | "desktop" | "game";
export const MOUSE_MODES: MouseMode[] = ["auto", "desktop", "game"];

export interface DisplayInfo {
  index: number;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  primary: boolean;
}

export interface AppWindow {
  id: number;
  title: string;
  width: number;
  height: number;
  scale_percent?: number | null;
  first_seq?: number | null;
}

export type ApplicationState = "choose" | "closed" | "locked" | "active" | "inactive" | "minimized" | "failed";

/**
 * 一路画面看哪个显示器（airhand_proto::session::StreamView，见那里的"多屏"）：`display` 是 DisplayInfo.index，
 * `maxShort` 是按这一路显示的大小要的短边上限（0 = 不限，和画质设置里的取较严的）
 */
export interface StreamView {
  display: number;
  maxShort: number;
}

export type ServerState =
  | { state: "connecting" }
  | { state: "connected" }
  | { state: "disconnected"; reason: Problem };

/**
 * 显示给用户的问题，与 Rust 端 airhand_link::Problem 一一对应（JSON 以 kind 区分）。
 *
 * Rust 端只传类型，界面显示时才按当前语言变成文字（见 messages.ts 的 problemText），
 * 所以不会出现别的电脑或服务器的语言，切换语言时已显示的问题也会跟着变。
 * `detail` 是技术信息（英文），原样显示。
 */
export type Problem =
  // 与中转服务器的连接
  | { kind: "serverUnreachable"; detail: string }
  | { kind: "certMismatch" }
  | { kind: "incompatible"; server: number; client: number }
  | { kind: "serverLost"; detail: string }
  // 连接被控端
  | { kind: "notConnected" }
  | { kind: "invalidCode" }
  | { kind: "codeNotFound" }
  | { kind: "rateLimited" }
  | { kind: "hostBusy" }
  | { kind: "serverTimeout" }
  /** 重连时对方不在线（服务器确认过是之前连上的那台）：对方重新上线时会收到 onHostOnline */
  | { kind: "hostOffline" }
  // 端到端加密（见 Rust 的 airhand_proto::handshake）
  /** 对方的身份（公钥）和记下的不一样：不自动重连，用户确认是对方重装之后输入配对码重新配对 */
  | { kind: "hostKeyChanged" }
  /** 对方要求配对码（第一次连这台电脑） */
  | { kind: "pairingRequired" }
  | { kind: "pairingFailed" }
  /** 对方暂停了配对（有人多次输错配对码） */
  | { kind: "pairingUnavailable" }
  /** 与对方的会话版本不兼容：peer 比 ours 大要更新本机，否则对方更新 */
  | { kind: "peerIncompatible"; peer: number; ours: number }
  /** 对方不支持远程应用单窗口采集 */
  | { kind: "applicationUnavailable" }
  // 会话
  | { kind: "hostEnded" }
  | { kind: "hostUnresponsive" }
  | { kind: "kicked" }
  | { kind: "codeChanged" }
  | { kind: "sessionEnded" }
  // 其它
  | { kind: "noSession" }
  | { kind: "noClipboardText" }
  | { kind: "failed"; detail: string }
  // 只在控制台里产生（Rust 端没有）
  /** 与控制端服务（桌面版：本程序；网页版：airhand-web）的连接断了 */
  | { kind: "consoleLost" }
  /** 浏览器不允许读取剪贴板 */
  | { kind: "clipboardBlocked" }
  /** 对方设备（手机）不支持远程终端 */
  | { kind: "terminalUnavailable" };

/** 被控端发来的提示，与 Rust 端 airhand_link::controller::NoticeView 对应 */
export type RemoteNotice =
  | { kind: "noDisplays" }
  | { kind: "wayland" }
  | { kind: "captureFailed"; detail: string }
  /** 屏幕采集恢复：撤下 captureFailed（本身不显示） */
  | { kind: "captureRecovered" }
  /** 被控端无法采集声音（只发给开着声音的控制端） */
  | { kind: "audioFailed"; detail: string }
  /** 声音采集恢复：撤下 audioFailed（本身不显示） */
  | { kind: "audioRecovered" }
  /** 被控端（macOS）缺少的系统权限；两项都为 false 表示已经全部授予 */
  | { kind: "missingPermissions"; screen: boolean; input: boolean }
  /** 被控端本机用户通过快捷键或托盘菜单关闭了防窥隐私屏 */
  | { kind: "privacyLocalExit" }
  /** 被控端 macOS 系统隐私授权弹窗（UserNotificationCenter）拦截了远控点击 */
  | { kind: "protectedSystemPrompt" };

export interface AppInfo {
  version: string;
  /** 中转服务器地址 */
  server: string;
  pinned: boolean;
  /** 被控端看到的本控制端名称（桌面版是计算机名） */
  hostname: string;
  lang: Lang;
  /** 配置文件（也保存着"我的设备"）的路径；网页版没有 */
  configPath?: string | null;
}

/** "我的设备"里的一台：连接过的电脑（与 Rust 端 devices::Device 对应，保存在 config.toml 的 [[device]] 里） */
export interface SavedDevice {
  /** 6 位控制码 */
  code: string;
  /** 可选的所属中转服务器地址；未设置时归属当前主服务器 */
  server?: string;
  /** 用户起的名字，null 表示用对方的设备名 */
  alias: string | null;
  /** 对方的设备名 */
  name: string;
  os: string;
  /** 重连凭证：对方不在线时等它上线，不算猜码 */
  resume: ResumeToken | null;
  /** 最后一次连上的时间（Unix 毫秒） */
  lastUsed: number;
  /** 上次用的画质 */
  quality: QualitySettings | null;
  /** 上次用的鼠标模式；没有（自动、之前的版本、网页版刚记下的）就是自动 */
  mouse?: MouseMode | null;
  /** 跨平台（Mac ↔ Windows / Linux）操作时互换物理 Ctrl 和 Command 键；未设置时跨平台默认开启 */
  swapCtrlCommand?: boolean;
  /** 是否反转滚轮方向；未设置时默认关闭（与本机滚动方向一致） */
  invertScroll?: boolean;
  /** 连接上时是否自动开启防窥隐私屏；未设置时默认关闭 */
  autoPrivacy?: boolean;
  /** 断开连接时是否自动锁定远程电脑；未设置时默认关闭 */
  lockOnDisconnect?: boolean;
  /** 连接上时是否自动静音被控端外放；未设置时默认关闭 */
  muteHostAudio?: boolean;
  /** 连接上锁屏电脑时是否自动使用本机加密凭据解锁；未设置时默认关闭 */
  autoUnlock?: boolean;
  /** 网络唤醒（WOL）MAC 地址（规范为 AA:BB:CC:DD:EE:FF）；未设置时不写 */
  mac?: string;
  /** 对方的端到端加密公钥（64 位十六进制，第一次连上时记下）：之后只认它 */
  hostKey: string | null;
}

/**
 * 重连凭证（与 airhand_proto::signal::ResumeToken 对应，16 个字节）：连上时得到，会话断了之后重连时原样带上。
 * 带凭证的重连不会被服务器当成猜控制码而限速；对方不在线时回答 hostOffline，对方回来时通知 onHostOnline
 */
export type ResumeToken = number[];

/** 一条服务器连接上已确认的设备状态。没有条目表示未知，不是离线。 */
export type DevicePresence = ReadonlyMap<string, boolean>;

export interface SessionInfo {
  sid: number;
  code: string;
  hostName: string;
  hostOs: string;
  resume: ResumeToken | null;
  /** 对方的端到端加密公钥：记进我的设备，下次连时带上（ConnectOptions.hostKey） */
  hostKey: string;
  /** 安全码：对方托盘里显示的是同一个 */
  safety: string;
}

/**
 * 怎样连这台电脑（除了控制码），开始时的画质和声音。与 Rust 的 airhand_link::controller::ConnectOptions 对应，
 * 三种界面的 connect 都是这些字段加上控制码
 */
export interface ConnectOptions {
  /** 重连凭证：之前连上时得到的，第一次连接时为 null */
  resume: ResumeToken | null;
  /** 之前记下的对方公钥：只认它（对不上是 hostKeyChanged） */
  hostKey: string | null;
  /** 配对码（对方要求配对时） */
  pairing: string | null;
  /** 开始时的画质：在端到端握手里交给对方，它一开始就按这个建编码器 */
  settings: QualitySettings;
  /** 开始时要不要声音（同上） */
  audio: boolean;
  /** 开始时看哪几个显示器（第 i 项是第 i 路画面）；不带、空的是只看主显示器（第一次连时还不知道对方有哪些显示器） */
  view?: StreamView[];
  /** 单窗口应用会话（支持 Windows / macOS 被控端） */
  application?: boolean;
}

/**
 * 剪贴板里的文件的一项（airhand_proto::files::FileEntry）：公告里 path 只有一段（名称），列表里是相对被列的目录的几段。
 * 链接带着它指向的路径（分隔符是 /）
 */
export interface FileEntry {
  path: string[];
  kind: "file" | "dir" | "link";
  size: number;
  /** 修改时间（Unix 毫秒） */
  mtime: number | null;
  target?: string;
}

/** 剪贴板里的文件为什么传不了（airhand_proto::files::FileError） */
export type FileError =
  | "notFound"
  | "denied"
  | "changed"
  | "io"
  | "tooLarge"
  | "expired"
  | "invalid"
  | "busy"
  | "tooMany"
  | "closed";

/** 被控端的平台，与 airhand_proto::session::Platform 对应（对方的版本更新、报了这边不认识的平台时是 linux） */
export type Platform = "windows" | "mac" | "linux" | "android";

/**
 * 被控端能不能接本机的麦克风（airhand_proto::session::MicState）：unsupported = 那个平台还不支持；
 * noDevice = 打开转发时可安装驱动，steamMissing = 需要先安装 Steam，preparing = 正在准备设备，setupFailed = 驱动未就绪。
 */
export type MicState = "unsupported" | "noDevice" | "ready" | "busy" | "failed" | "steamMissing" | "preparing" | "setupFailed";

/** macOS 被控端系统级虚拟麦克风 HAL 驱动状态（airhand_proto::session::MicDriverState） */
export type MicDriverState = "ready" | "not_installed" | "outdated" | "pending_reload";

/** 被控端防窥隐私屏状态（airhand_proto::session::PrivacyState） */
export type PrivacyState = "unsupported" | "off" | "on" | "failed";

/** 被控端外放静音状态（airhand_proto::session::HostMuteState） */
export type HostMuteState = "unsupported" | "off" | "on" | "failed" | "needsVirtualAudio";

/** 远程电源操作（airhand_proto::session::PowerAction） */
export type PowerAction = "lock" | "sleep" | "reboot" | "shutdown";

/** 按需虚拟扩展副屏状态（airhand_proto::tools::VirtualDisplayState） */
export type VirtualDisplayState = "unsupported" | "off" | "active" | "failed";

export interface VirtualDisplayReply {
  state: VirtualDisplayState;
  displayIndex: number | null;
  width: number;
  height: number;
  hiDpi: boolean;
  detail: string | null;
  refreshHz?: number;
}

/** 被控端锁屏 / UAC / CapsLock 状态（airhand_proto::session::SystemStatusReply） */
export interface SystemStatusReply {
  reqId: number;
  locked: boolean;
  uacPrompt: boolean;
  userLoggedIn: boolean;
  desktopName: string;
  capsLock: boolean;
  sasRequired: boolean;
  trayReady: boolean;
  localIdleMs?: number;
  humanControllers?: number;
  remoteHumanIdleMs?: number;
  displaySettling?: boolean;
}

/** 桌面端加密锁屏解锁结果 */
export interface UnlockResult {
  status: "unlocked" | "already_unlocked" | "sent" | "in_progress" | "unconfirmed";
  method?: string;
  systemStatus?: SystemStatusReply;
}

/** 端到端加密本地 TCP 端口映射规则（airhand_link::tunnel::PortForwardInfo） */
export interface PortForwardInfo {
  id: number;
  localPort: number;
  remoteHost: string;
  remotePort: number;
  activeConns: number;
  bytesUp: number;
  bytesDown: number;
}

/** 独立远程文件管理器：快捷目录与磁盘根 */
export interface FsRoot {
  name: string;
  path: string;
  kind: string;
}

/** 独立远程文件管理器：目录条目 */
export interface FsItem {
  name: string;
  path: string;
  isDir: boolean;
  isSymlink: boolean;
  size: number;
  mtimeMs: number | null;
}

export interface FsRootsReply {
  roots: FsRoot[];
  home: string;
  sep: string;
  error: string | null;
}

export interface FsDirReply {
  path: string;
  parent: string | null;
  items: FsItem[];
  error: string | null;
}

export interface FsOpReply {
  ok: boolean;
  error: string | null;
}

export interface FsChunkReply {
  dataB64: string;
  eof: boolean;
  totalSize: number;
  error: string | null;
}

export interface PrivacyWallpaperItem {
  path: string;
  name: string;
  thumbnailDataUrl: string;
  width: number;
  height: number;
}

export interface PrivacyWallpaperGallery {
  supported: boolean;
  privacyActive: boolean;
  activePath: string | null;
  items: PrivacyWallpaperItem[];
}

/** 桌面版副屏拓扑准备结果（src-tauri/src/display_topo.rs） */
export interface SecondaryDisplayPrep {
  wokeSecondary: boolean;
  hasSecondary: boolean;
  logicalWidth: number;
  logicalHeight: number;
  physicalWidth: number;
  physicalHeight: number;
  scaleFactor: number;
  hiDpi: boolean;
  monitorName: string | null;
}

export type KvmEdge = "left" | "right" | "top" | "bottom";

export interface FlowNeighbor {
  peerId: string;
  sid: number;
  label: string;
  edge: KvmEdge;
  align?: number;
  span?: number;
  remoteW?: number;
  remoteH?: number;
  online: boolean;
  clamshell: boolean;
  swapCtrlCmd: boolean;
  invertScroll: boolean;
}

export interface FlowStatus {
  enabled: boolean;
  captured: boolean;
  activePeerId: string | null;
  activeLabel: string | null;
  neighborsCount: number;
}

export interface FlowStateEvent extends FlowStatus {
  clamshellPeerId?: string | null;
  clamshellLabel?: string | null;
}

export interface IpadEndpoint {
  label: string;
  ip: string;
  httpsUrl: string;
  shortHttp: string;
}

export interface IpadDisplayStatus {
  active: boolean;
  port: number;
  targetCode: string;
  targetName: string;
  isLocalHost: boolean;
  supportsVirtualDisplay: boolean;
  extendDisplay: boolean;
  autostart: boolean;
  mdnsHost: string | null;
  pairPin: string | null;
  endpoints: IpadEndpoint[];
}

export interface StandbyStatus {
  secondaryStandby: boolean;
  borrowActive: boolean;
  secondaryCurtained: boolean;
  ipadWarmStandby: boolean;
  ipadWarmMounted: boolean;
  guardrailActive: boolean;
}

export interface DisplayBox {
  id: string;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  primary: boolean;
  isVirtual: boolean;
  isInternal: boolean;
  active: boolean;
}

export interface DisplayArrangementInfo {
  primary: DisplayBox | null;
  physicalSecondary: DisplayBox | null;
  virtualDisplay: DisplayBox | null;
  others: DisplayBox[];
  secondaryPlacement: RelativePlacement;
  ipadPlacement: RelativePlacement;
  canRepositionSecondary: boolean;
  canRepositionIpad: boolean;
  matchPrimaryDpi: boolean;
}

/** 系统操作（手机的导航键等），与 airhand_proto::session::SystemAction 对应 */
export type GamepadSupport = "unsupported" | "noDriver" | "noPermission" | "ready" | "failed";

export type SystemAction =
  | "back"
  | "home"
  | "recents"
  | "notifications"
  | "quickSettings"
  | "screenshot"
  | "lockScreen"
  | "powerMenu"
  | "volumeUp"
  | "volumeDown";

export type SessionEvent =
  | {
      type: "hello";
      hostname: string;
      os: string;
      version: string;
      displays: DisplayInfo[];
      /** 第 0 路画面是哪个显示器 */
      current: number;
      /** 每一路画面是哪个显示器（第 i 项是第 i 路） */
      shown: number[];
      /** 对方最多能同时发几路画面（同时看几个显示器） */
      maxStreams: number;
      codecs: Codec[];
      platform: Platform;
      /** 能接收多点触摸（控制台用鼠标，不发触摸） */
      touch: boolean;
      /** 支持的系统操作 */
      actions: SystemAction[];
      /** 被控端主物理网卡 MAC 地址（如 AA:BB:CC:DD:EE:FF），供控制端自动保存用于 WOL 唤醒 */
      mac?: string;
      /** 被控端硬件编码器是否支持 HEVC 4:4:4 全色度编码 */
      chroma444?: boolean;
      /** 被控端是否支持原生压感笔注入（iPad Apple Pencil） */
      stylus?: boolean;
    }
  | { type: "displays"; displays: DisplayInfo[]; current: number; shown: number[] }
  | {
      type: "stats";
      fps: number;
      kbps: number;
      rttMs: number | null;
      width: number;
      height: number;
      frames: number;
      /** 画面是从直连来的（两台设备之间打通的路，不经过服务器） */
      direct: boolean;
    }
  /** 第 stream 路画面的编码器 */
  | { type: "encoder"; stream: number; codec: Codec; name: string; hardware: boolean; width: number; height: number; chroma444?: boolean }
  | { type: "notice"; notice: RemoteNotice }
  /** 被控端复制的文本（只有网页版会收到，由 backend/web.ts 处理） */
  | { type: "clipboard"; text: string }
  /** 被控端能不能接本机的麦克风：会话开始时一次，之后有变化再来；对方的版本旧时没有。detail：出错时的技术信息 */
  | {
      type: "mic";
      state: MicState;
      detail: string | null;
      driverState?: MicDriverState | null;
      canInstallDriver?: boolean;
    }
  /** 被控端防窥隐私屏状态：会话开始时一次，之后有变化再来；对方的版本旧时没有。detail：失败时的技术信息 */
  | { type: "privacy"; state: PrivacyState; detail: string | null }
  /** 被控端外放静音状态：会话开始时一次，之后有变化再来；对方的版本旧时没有。detail：失败时的技术信息 */
  | { type: "hostMute"; state: HostMuteState; detail: string | null }
  /** 被控端能不能接本机的手柄：会话开始时一次，之后有变化再来；对方不能接（手机、版本旧）时没有。detail：出错时的技术信息 */
  | { type: "gamepad"; state: GamepadSupport; detail: string | null }
  /** 游戏让第 pad 个手柄震动：大马达、小马达 0-255，照着震到下一次；都是 0 是停下 */
  | { type: "rumble"; pad: number; large: number; small: number }
  /** 被控端复制了文件（只有网页版会收到；桌面版直接放进本机剪贴板）：要内容时用 remoteList / remoteRead 取 */
  | { type: "clipboardFiles"; clip: number; items: FileEntry[] }
  /** 剪贴板里的文件传不了（被控端那边的、这边的）：哪个文件、为什么 */
  | { type: "fileError"; name: string; error: FileError }
  /** 被控端按需虚拟扩展副屏状态 */
  | ({ type: "virtualDisplay" } & VirtualDisplayReply)
  /** 免亮屏加密终端已打开（或失败） */
  | { type: "termOpened"; termId: number; ok: boolean; shell: string; detail: string | null; admin?: boolean }
  /** 免亮屏加密终端输出块（Base64） */
  | { type: "termOutput"; termId: number; dataB64: string }
  /** 免亮屏加密终端进程退出 */
  | { type: "termExited"; termId: number; exitCode: number | null }
  /** 被控端锁屏 / UAC / CapsLock 状态回报 */
  | ({ type: "systemStatus" } & SystemStatusReply)
  /** 单窗口应用会话：窗口列表或当前窗口状态 */
  | { type: "applications"; state: ApplicationState; windows: AppWindow[]; firstSeq: number; supportsDedicated?: boolean }
  | { type: "closed"; reason: Problem; retry: boolean };

export type MouseButton = "left" | "right" | "middle" | "back" | "forward";

export type TouchPhase = "down" | "move" | "up" | "cancel";

export type StylusPhase = "hover" | "down" | "move" | "up" | "cancel";

/** 与 airhand_proto::session::InputEvent 对应（以 type 区分） */
export type InputEvent =
  /** 移到这个位置（0..1，相对第 stream 路画面；第 0 路不写；应用会话可选携带稳定窗口 ID） */
  | { type: "mouseMove"; x: number; y: number; stream?: number; windowId?: number }
  /** 相对移动（被控端光标隐藏时，例如游戏里转视角）：鼠标的原始计数，约等于被控端的像素 */
  | { type: "mouseDelta"; dx: number; dy: number }
  | { type: "mouseButton"; button: MouseButton; down: boolean }
  | { type: "wheel"; dx: number; dy: number }
  | { type: "key"; code: string; down: boolean }
  | { type: "text"; text: string }
  /** 触摸点（只发给能接收触摸的被控端；控制台用鼠标，不发） */
  | { type: "touch"; id: number; phase: TouchPhase; x: number; y: number }
  /** 压感笔输入（仅 iPad 无线扩展副屏且被控端声明 stylus 支持时发送） */
  | {
      type: "stylus";
      x: number;
      y: number;
      pressure: number;
      tiltX: number;
      tiltY: number;
      twist: number;
      phase: StylusPhase;
      eraser: boolean;
      pointerId: number;
      stream?: number;
    }
  | { type: "system"; action: SystemAction }
  | { type: "releaseAll" }
  /**
   * 第 pad 个手柄现在的样子（同 XInput 的 XINPUT_GAMEPAD）：buttons 是 XInput 的位，扳机 0-255，摇杆 -32768..32767、
   * Y 向上为正。是 0 的可以不写。只发给说了能接手柄的被控端（见 gamepad.ts）
   */
  | {
      type: "gamepad";
      pad: number;
      buttons?: number;
      leftTrigger?: number;
      rightTrigger?: number;
      leftX?: number;
      leftY?: number;
      rightX?: number;
      rightY?: number;
    }
  /** 第 pad 个手柄拔掉了：被控端拔掉对应的虚拟手柄 */
  | { type: "gamepadRemoved"; pad: number };

/** 对会话的操作，与 airhand_link::controller::Command 对应（JSON 以 cmd 区分） */
export type Command =
  | { cmd: "input"; sid: number; events: InputEvent[] }
  | { cmd: "settings"; sid: number; settings: QualitySettings }
  /** 请被控端马上给第 stream 路画面编一个关键帧（不写是第 0 路） */
  | { cmd: "keyframe"; sid: number; stream?: number }
  /** 只看被控端的第 index 个显示器 */
  | { cmd: "display"; sid: number; index: number }
  /** 应用会话：选择一个窗口，或返回窗口列表 */
  | { cmd: "application"; sid: number; window: number | null; dedicated?: boolean }
  /** 应用会话：关闭一个独立的远程子窗口（不结束主应用会话） */
  | { cmd: "closeApplicationWindow"; sid: number; window: number }
  /** 看被控端的哪几个显示器：第 i 项是第 i 路画面（多屏同时显示） */
  | { cmd: "view"; sid: number; streams: StreamView[] }
  /** 开启 / 关闭被控端的声音 */
  | { cmd: "audio"; sid: number; enabled: boolean }
  /** 打开 / 关闭本机的麦克风（打开之后 Worker 把编好的声音包发给控制端服务，见 media.ts 的 micMessage） */
  | { cmd: "mic"; sid: number; enabled: boolean }
  /** 请求远端 macOS 被控端一键安装、升级或重载虚拟麦克风驱动 */
  | { cmd: "setupMicDriver"; sid: number }
  /** 开启 / 关闭被控端的防窥隐私屏 */
  | { cmd: "privacy"; sid: number; enabled: boolean }
  /** 远程电源操作（锁屏 / 睡眠 / 重启 / 关机） */
  | { cmd: "power"; sid: number; action: PowerAction }
  /** 断开连接时自动锁定远程电脑 */
  | { cmd: "lockOnDisconnect"; sid: number; enabled: boolean }
  /** 开启 / 关闭被控端外放静音（声音仅传给控制端，被控端扬声器不出声） */
  | { cmd: "hostMute"; sid: number; enabled: boolean }
  /** 把这里复制的文本发给被控端（网页版：浏览器自己读剪贴板） */
  | { cmd: "clipboard"; sid: number; text: string }
  /** 打开 / 关闭剪贴板同步 */
  | { cmd: "clipboardSync"; sid: number; enabled: boolean }
  /** 这里的剪贴板换成了文件以外的东西：之前公告的文件不再是最新的（网页版） */
  | { cmd: "clipboardCleared"; sid: number }
  /** 收到了第 seq 帧画面（累积确认；控制台的 Worker 收到画面时自己发，走二进制，见 ack.ts） */
  | { cmd: "ack"; sid: number; seq: number; stream?: number }
  /** 开启 / 关闭观看模式（旁观防误触只读锁） */
  | { cmd: "viewOnly"; sid: number; enabled: boolean }
  /** 请求被控端开启、调整或关闭按需虚拟扩展副屏 */
  | {
      cmd: "virtualDisplay";
      sid: number;
      enabled: boolean;
      width?: number;
      height?: number;
      hiDpi?: boolean;
      refreshHz?: number;
      keepWarm?: boolean;
      placement?: string;
    }
  /** 免亮屏加密终端操作 */
  | {
      cmd: "termOpen";
      sid: number;
      termId: number;
      cols: number;
      rows: number;
      cwd?: string | null;
      shell?: string | null;
      admin?: boolean;
    }
  | { cmd: "termInput"; sid: number; termId: number; dataB64: string }
  | { cmd: "termResize"; sid: number; termId: number; cols: number; rows: number }
  | { cmd: "termClose"; sid: number; termId: number }
  /** 启停连续视频流编码（跨屏键鼠直控 KVM 模式下暂停视频编码） */
  | { cmd: "videoEnabled"; sid: number; enabled: boolean }
  /** 跨屏键鼠直控：请求 Windows 笔记本被控端临时点亮并切到自带内置屏（关闭或断开时恢复原外接屏设置） */
  | { cmd: "hostInternalDisplay"; sid: number; enabled: boolean }
  /** 查询被控端当前锁屏 / UAC / CapsLock 状态 */
  | { cmd: "querySystemStatus"; sid: number; reqId?: number }
  | { cmd: "disconnect"; sid: number };

/** 桌面版多设备剪贴板历史条目来源与摘要（不含完整正文，仅截断预览与元数据） */
export type ClipboardHistorySource = "local" | "remote";

export interface ClipboardHistoryEntry {
  id: number;
  preview: string;
  charLen: number;
  source: ClipboardHistorySource;
  pinned: boolean;
  updatedAtMs: number;
}

/** 桌面版的弹出窗口（Tauri 窗口，按 label 找到它，见 src-tauri/src/popout.rs） */
export interface PopoutFrames {
  setFullscreen(label: string, on: boolean): Promise<void>;
  isFullscreen(label: string): Promise<boolean>;
  /** 把窗口拿到前面（最小化了的先还原） */
  focus(label: string): Promise<void>;
  close(label: string): Promise<void>;
  /** 调整手机悬浮小窗（PiP）的紧凑尺寸与置顶状态 */
  dragApplication?(label: string): Promise<void>;
  fitApplication?(label: string, width: number, height: number, userZoomed?: boolean): Promise<void>;
  configurePhone?(label: string, width: number, height: number, alwaysOnTop?: boolean): Promise<void>;
  /** 切换弹出窗口的置顶显示 */
  setAlwaysOnTop?(label: string, on: boolean): Promise<void>;
}

export type NativeKeyModifier = "ControlLeft" | "ControlRight" | "MetaLeft" | "MetaRight";

/** macOS 控制端经由 CGEventTap 拦下的系统快捷键（如 Ctrl+方向键、Cmd+W/Q/H/M），转发给当前远程画面 */
export interface NativeKeyEvent {
  code: string;
  down: boolean;
  modifier: NativeKeyModifier | null;
}

/** 跨网代发 WOL 时用于向服务器证明控制权的可信在线节点（控制码 + 该节点颁发的重连凭证） */
export interface WolRelayPeer {
  code: number;
  resume: ResumeToken;
}

/** 控制台与控制端服务之间的通道。会话的部分两种运行方式共用（console.ts 的 ConsoleLink） */
export interface Backend {
  /** desktop = 桌面版（Tauri 窗口）；web = 网页版（浏览器） */
  readonly kind: "desktop" | "web";
  appInfo(): Promise<AppInfo>;
  serverStatus(): Promise<ServerState>;
  /** 返回取消订阅的函数 */
  onServerStatus(cb: (s: ServerState) => void): () => void;
  /** 会话的画面：canvas 交给 Worker 绘制（之后主线程不能再画它），`out` 收它的消息 */
  view(canvas: HTMLCanvasElement, out: ViewOutput): MediaView;
  /**
   * 连接。`opts`：重连凭证、记下的对方公钥、配对码、开始时的画质和声音（见 ConnectOptions）；
   * `view`：画面和声音交给它；`onEvent`：会话事件；`clipboard`：开始时是否同步剪贴板
   */
  connect(
    code: string,
    opts: ConnectOptions,
    view: MediaView,
    onEvent: (ev: SessionEvent) => void,
    clipboard: boolean,
  ): Promise<SessionInfo>;
  /** 在等的被控端（connect 返回过 hostOffline）重新上线了，参数是控制码（数字）。返回取消订阅的函数 */
  onHostOnline(cb: (code: number) => void): () => void;
  /** 订阅当前服务器的设备列表，返回取消函数；与等待重连的会话无关。 */
  watchDevices(server: string, saved: readonly SavedDevice[], update: (presence: DevicePresence) => void): () => void;
  /** 对会话的操作（画面的确认由 Worker 在收到画面时自己发） */
  command(c: Command): Promise<void>;
  /** 读取本机剪贴板文本（用于"作为按键输入"） */
  localClipboardText(): Promise<string>;
  /** 桌面版多设备剪贴板历史（内存有界环形列表，不含完整正文） */
  clipboardHistoryList?(): Promise<ClipboardHistoryEntry[]>;
  clipboardHistoryApply?(id: number, sid?: number): Promise<void>;
  clipboardHistoryPin?(id: number, pinned: boolean): Promise<boolean>;
  clipboardHistoryRemove?(id: number): Promise<boolean>;
  clipboardHistoryClear?(): Promise<number>;
  /** 桌面版原生拖拽本地文件路径到会话画面，公告给远端按需拉取 */
  sessionOfferPaths?(sid: number, paths: string[]): Promise<number>;
  /** 桌面版：为指定 Tauri 窗口（省略 label 时为主控制台窗口）订阅原生 OS 文件拖放事件 */
  onNativeFileDrop?(opts: NativeFileDropOptions): () => void;
  /** 切换到被控端（只有桌面版） */
  switchToHost(): Promise<void>;
  /** 切换界面语言（桌面版同时作用于托盘菜单） */
  setLanguage(lang: Lang): Promise<void>;
  /** 语言被切换（包括在托盘菜单里切换） */
  onLangChanged(cb: (lang: Lang) => void): () => void;
  /** 让窗口全屏（桌面版；网页版只有网页全屏，什么也不做） */
  setWindowFullscreen(on: boolean): Promise<void>;
  /** Native fullscreen changes, including system shortcuts. */
  onWindowFullscreenChange(cb: (on: boolean) => void): () => void;
  /**
   * 把系统指针移到主窗口网页里的 (x, y)（CSS 像素），见 scroll-style.ts 的边缘模式。只有桌面版（网页不能移动系统指针）；
   * 系统不让移（Linux 的 Wayland）时 reject
   */
  readonly warpPointer?: (x: number, y: number) => Promise<void>;
  /** macOS 桌面版：告知原生事件拦截器当前是否有活跃可交互的远程画面 */
  setShortcutCapture?(active: boolean): Promise<void>;
  /** macOS 桌面版：接收原生事件拦截器转发的系统快捷键 */
  onNativeKey?(cb: (ev: NativeKeyEvent) => void): () => void;
  /**
   * 弹出窗口（把对方的一个显示器放到单独的窗口里，见 popout.ts）的全屏、关闭：桌面版按窗口的 label 由 Rust 处理
   * （网页全屏不会让 WebView2 的窗口变大，window.close 在 macOS、Linux 上关不掉窗口）；网页版没有，用浏览器自己的
   */
  readonly popouts?: PopoutFrames;
  /** 我的设备（桌面版：config.toml 里的）。返回 null 表示不能保存（网页版：只在本页面的内存里） */
  loadDevices(): Promise<SavedDevice[] | null>;
  /** 保存整个列表 */
  saveDevices(devices: SavedDevice[]): Promise<void>;
  /** 发送局域网 Wake-on-LAN 魔术包（仅桌面版支持） */
  sendWol?(mac: string): Promise<void>;
  /** 跨网代发 Wake-on-LAN：经中转服务器转发给在线且已认证的其他设备（桌面版与网页版均支持） */
  wakeRelay?(mac: string, relays: WolRelayPeer[]): Promise<{ forwarded: number }>;
  /**
   * 剪贴板里的文件（见 files.ts）。这里复制的文件（粘贴到画面上、拖到画面上的）公告给被控端，它粘贴时才来取
   * （由 `files` 读）；桌面版的本机剪贴板由 Rust 端自己同步，只有拖放走这里
   */
  offerFiles(sid: number, files: LocalFiles): Promise<void>;
  /** 被控端复制的文件（clipboardFiles 事件）：列出目录 */
  remoteList(sid: number, clip: number, path: string[], recursive: boolean): Promise<FileEntry[]>;
  /** 被控端复制的文件：从 offset 开始最多读 len 字节（`file` 是这边选的编号，一个文件一个；读完了 remoteClose） */
  remoteRead(
    sid: number,
    clip: number,
    file: number,
    path: string[],
    size: number,
    mtime: number | null,
    offset: number,
    len: number,
  ): Promise<Uint8Array>;
  remoteClose(sid: number, file: number): void;
  /** 端到端加密本地端口映射（127.0.0.1:localPort -> remoteHost:remotePort） */
  tunnelAdd(sid: number, localPort: number, remotePort: number, remoteHost?: string): Promise<PortForwardInfo>;
  tunnelList(sid: number): Promise<PortForwardInfo[]>;
  tunnelRemove(sid: number, id: number): Promise<void>;
  /** 独立远程文件管理器（免剪贴板、免亮屏） */
  fsListRoots(sid: number): Promise<FsRootsReply>;
  fsListDir(sid: number, path: string): Promise<FsDirReply>;
  fsMkdir(sid: number, path: string): Promise<FsOpReply>;
  fsRename(sid: number, from: string, to: string): Promise<FsOpReply>;
  fsDelete(sid: number, path: string): Promise<FsOpReply>;
  fsReadChunk(sid: number, path: string, offset: number, len: number): Promise<FsChunkReply>;
  fsWriteChunk(sid: number, path: string, offset: number, truncate: boolean, dataB64: string): Promise<FsOpReply>;
  /** 桌面版副屏拓扑准备、恢复与 Airhand Flow 2.0 后台原生跨屏键鼠直控 */
  prepareSecondaryDisplay?(): Promise<SecondaryDisplayPrep>;
  restoreSecondaryDisplay?(): Promise<boolean>;
  placePopoutOnSecondary?(label: string, fullscreen: boolean): Promise<boolean>;
  flowConfigure?(enabled: boolean, neighbors: FlowNeighbor[]): Promise<FlowStatus>;
  flowStatus?(): Promise<FlowStatus>;
  flowSwitchPeer?(peerId: string | null): Promise<FlowStatus>;
  flowPeerHeartbeat?(
    peerId: string,
    online: boolean,
    clamshell: boolean,
    lockedOrUac?: boolean,
  ): Promise<FlowStatus>;
  onFlowState?(cb: (ev: FlowStateEvent) => void): () => void;
  /** 桌面版内嵌局域网 iPad / 平板 Safari 无线扩展副屏服务 */
  ipadDisplayStatus?(): Promise<IpadDisplayStatus>;
  ipadDisplayStart?(opts: {
    targetCode?: string | null;
    remotePlatform?: Platform | null;
    extendDisplay: boolean;
  }): Promise<IpadDisplayStatus>;
  ipadDisplayStop?(): Promise<IpadDisplayStatus>;
  ipadDisplaySetAutostart?(enabled: boolean): Promise<IpadDisplayStatus>;
  ipadDisplayResetToken?(): Promise<IpadDisplayStatus>;
  ipadDisplaySetModalOpen?(open: boolean): Promise<IpadDisplayStatus>;
  /** 桌面版多屏零黑屏待命（物理副屏息屏待命 + 虚拟副屏热待命 + 鼠标边缘护栏） */
  standbyStatus?(): Promise<StandbyStatus>;
  setSecondaryStandby?(enabled: boolean): Promise<StandbyStatus>;
  setSecondaryBorrowActive?(active: boolean): Promise<StandbyStatus>;
  setIpadWarmStandby?(enabled: boolean, width?: number, height?: number): Promise<StandbyStatus>;
  /** 桌面版可拖拽多屏排布查询与实时移位 */
  getDisplayArrangement?(): Promise<DisplayArrangementInfo>;
  setSecondaryPlacement?(placement: RelativePlacement): Promise<DisplayArrangementInfo>;
  setIpadPlacement?(placement: RelativePlacement): Promise<DisplayArrangementInfo>;
  setMatchPrimaryDpi?(enabled: boolean): Promise<DisplayArrangementInfo>;
  /** 桌面版加密锁屏凭据管理（绝不向前端返回明文）与一键解锁 */
  unlockSecretHas?(code: string): Promise<boolean>;
  unlockSecretSave?(code: string, secret: string): Promise<void>;
  unlockSecretDelete?(code: string): Promise<boolean>;
  checkApplicationLock?(sid: number, code: string, platform: Platform): Promise<UnlockResult>;
  unlockSession?(sid: number, code: string, platform: Platform, manual?: string): Promise<UnlockResult>;
  /** 防窥隐私屏背景画廊（桌面版支持；网页版返回 supported: false） */
  getPrivacyWallpapers(): Promise<PrivacyWallpaperGallery>;
  selectPrivacyWallpaper(path: string | null): Promise<PrivacyWallpaperGallery>;
  pickPrivacyWallpaper(): Promise<PrivacyWallpaperGallery | null>;
  uploadPrivacyWallpaper(name: string, bytes: number[] | Uint8Array): Promise<PrivacyWallpaperGallery>;
  removePrivacyWallpaper(path: string): Promise<PrivacyWallpaperGallery>;
  clearPrivacyWallpaperHistory(): Promise<PrivacyWallpaperGallery>;
  onOpenPrivacyWallpaperModal(cb: () => void): () => void;
  /** 立即取消断线退避并重建底层 WebSocket 控制通道（用于 iPad 6 位 PIN 配对成功或手动点“立即重连”） */
  reconnectConsole?(forceReopen?: boolean): void;
  /** 桌面版的无边框窗口（标题栏和窗口按钮由界面自己画）；网页版在浏览器里，为 null */
  readonly frame: WindowFrame | null;
}

/** 无边框窗口的操作。拖动和双击最大化由 Tauri 按 data-tauri-drag-region 处理 */
export interface WindowFrame {
  /** 不传 label 是控制台，传了是对应的弹出窗口。 */
  visibilityWindow(label?: string): Promise<VisibilityWindow | null>;
  minimize(): Promise<void>;
  toggleMaximize(): Promise<void>;
  isMaximized(): Promise<boolean>;
  /** 窗口大小变化（包括最大化 / 还原）。返回取消订阅的函数 */
  onResized(cb: () => void): () => void;
  /** 请求关闭：和点系统的关闭按钮、Alt+F4 一样，先经过 onCloseRequested */
  close(): Promise<void>;
  /** 直接关闭，不再询问（关闭控制台 = 回到被控端模式） */
  destroy(): Promise<void>;
  /** 用户要关闭窗口：回调返回 false 时先不关（界面询问之后再调用 destroy）。返回取消订阅的函数 */
  onCloseRequested(cb: () => boolean): () => void;
}

export const api: Backend = isTauri() ? tauriBackend() : webBackend();

/** Rust 命令失败时返回的是 Problem；其它异常（例如前端自己抛出的）包装成 failed */
export function toProblem(e: unknown): Problem {
  if (typeof e === "object" && e !== null && typeof (e as { kind?: unknown }).kind === "string") return e as Problem;
  return { kind: "failed", detail: e instanceof Error ? e.message : String(e) };
}
