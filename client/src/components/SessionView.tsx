import {
  type ReactNode,
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { closeTab, fmtCode, openSession, toggleFullscreen, wakeDeviceWithRelay } from "../lib/actions";
import { api, MOUSE_MODES, toProblem, type MouseMode, type Platform, type PowerAction } from "../lib/api";
import { canAcceptFileDrop } from "../lib/file-drop";
import { type MsgKey, t, useT } from "../lib/i18n";
import { fmtBytes, fmtSpeed, LocalFiles } from "../lib/files";
import { gamepads } from "../lib/gamepad";
import {
  isIpadMode,
  isIpadWebClient,
  shouldShowRemoteFilesBar,
  type IpadHostEntry,
} from "../lib/ipad-launch";
import { IpadHostSwitcherMenu } from "./IpadHostSwitcher";
import { errorText, gamepadHint, noticeText, problemText, sessionStateText } from "../lib/messages";
import { CODEC_LABEL } from "../lib/presets";
import { findAdjacentDisplay, shouldEnableEdgeSwitch, type DisplayEdge } from "../lib/screens";
import { SCROLL_STYLES } from "../lib/scroll-style";
import { SCALE_MODES, ZOOM_LEVELS, type RemoteSession } from "../lib/session";
import { listMicDevices, type MicDevice } from "../lib/mic";
import { MicLevelTracker } from "../lib/mic-logic";
import { store, useSession, useSessionTitle, useStore } from "../lib/store";
import {
  IconAppWindow,
  IconArrowLeft,
  IconBolt,
  IconChevron,
  IconClipboard,
  IconClose,
  IconController,
  IconCpu,
  IconDualScreen,
  IconExpand,
  IconEye,
  IconEyeOff,
  IconFit,
  IconGamepad,
  IconKey,
  IconKeyboard,
  IconLock,
  IconMic,
  IconMicOff,
  IconMonitor,
  IconMoon,
  IconMouse,
  IconPhone,
  IconPointer,
  IconPopIn,
  IconPopOut,
  IconPower,
  IconRefresh,
  IconShrink,
  IconSliders,
  IconToolbox,
  IconVolume,
  IconVolumeOff,
  IconWarn,
} from "./Icons";
import { ApplicationPicker, ApplicationStatus, DetachedApplication } from "./ApplicationPanel";
import { ClipboardHistory } from "./ClipboardHistory";
import { FileManagerModal } from "./FileManagerModal";
import { MoreToolsMenu, type ToolDialogKind } from "./MoreToolsMenu";
import { PhoneControlDeck } from "./PhoneControlDeck";
import { Popover } from "./Popover";
import { PortForwardModal } from "./PortForwardModal";
import { QualityPanel, fmtKbps } from "./QualityPanel";
import { EdgeKvmStage, ScreenModeModal } from "./ScreenModeModal";
import { TerminalModal } from "./TerminalModal";
import { UnlockSecretModal } from "./UnlockSecretModal";
import { resolveUnlockBanner } from "../lib/session-unlock";

/** 把会话的 canvas 挂到当前位置（同一时刻只会挂在一个地方） */
export function CanvasHost({
  s,
  interactive,
  hostRef,
  overlays,
  onScreensPointerMove,
  onScreensPointerLeave,
}: {
  s: RemoteSession;
  interactive: boolean;
  hostRef?: RefObject<HTMLDivElement | null>;
  overlays?: ReactNode;
  onScreensPointerMove?: (e: React.PointerEvent<HTMLDivElement>) => void;
  onScreensPointerLeave?: () => void;
}) {
  const localHostRef = useRef<HTMLDivElement | null>(null);
  const mountRef = useRef<HTMLDivElement>(null);
  const scrollStyle = useStore((st) => st.scrollStyle);
  const setHostEl = useCallback(
    (el: HTMLDivElement | null) => {
      localHostRef.current = el;
      if (hostRef) hostRef.current = el;
    },
    [hostRef],
  );
  useLayoutEffect(() => {
    const host = localHostRef.current!;
    const mount = mountRef.current!;
    s.attach(host, mount);
    s.setInteractive(interactive);
    if (interactive) s.focus();
    return () => {
      s.setInteractive(false);
      s.detach();
    };
  }, [s, interactive]);
  const native = interactive && s.scaleMode === "native";
  return (
    <div
      ref={setHostEl}
      className={`canvas-host ${native ? "native" : ""} ${native && s.zoom === 1 && scrollStyle !== "bar" ? "auto-scroll" : ""} ${interactive && s.panHeightActive ? "pan-height" : ""}`}
    >
      <div
        ref={mountRef}
        className="screens"
        onPointerMove={onScreensPointerMove}
        onPointerLeave={onScreensPointerLeave}
      >
        {overlays}
      </div>
    </div>
  );
}

type Combo = { label: MsgKey; keys: string[]; holdMs?: number };

const WINDOWS_COMBOS: Combo[] = [
  { label: "combo.ctrlSpace", keys: ["ControlLeft", "Space"] },
  { label: "combo.capsLock", keys: ["CapsLock"] },
  { label: "combo.winStart", keys: ["MetaLeft"] },
  { label: "combo.altTab", keys: ["AltLeft", "Tab"] },
  { label: "combo.winD", keys: ["MetaLeft", "KeyD"] },
  { label: "combo.winE", keys: ["MetaLeft", "KeyE"] },
  { label: "combo.winR", keys: ["MetaLeft", "KeyR"] },
  { label: "combo.taskManager", keys: ["ControlLeft", "ShiftLeft", "Escape"] },
  { label: "combo.ctrlAltDel", keys: ["ControlLeft", "AltLeft", "Delete"] },
  { label: "combo.altF4", keys: ["AltLeft", "F4"] },
  { label: "combo.printScreen", keys: ["PrintScreen"] },
];

// Linux 桌面（GNOME / KDE 等）的常用快捷键
const LINUX_COMBOS: Combo[] = [
  { label: "combo.ctrlSpace", keys: ["ControlLeft", "Space"] },
  { label: "combo.capsLock", keys: ["CapsLock"] },
  { label: "combo.super", keys: ["MetaLeft"] },
  { label: "combo.altTab", keys: ["AltLeft", "Tab"] },
  { label: "combo.superD", keys: ["MetaLeft", "KeyD"] },
  { label: "combo.terminal", keys: ["ControlLeft", "AltLeft", "KeyT"] },
  { label: "combo.altF2", keys: ["AltLeft", "F2"] },
  { label: "combo.superL", keys: ["MetaLeft", "KeyL"] },
  { label: "combo.altF4", keys: ["AltLeft", "F4"] },
  { label: "combo.printScreen", keys: ["PrintScreen"] },
];

// macOS 的常用快捷键（Command 键在对方那边就是 MetaLeft；CapsLock 短按切中英、长按切大写锁定）
const MAC_COMBOS: Combo[] = [
  { label: "combo.capsSwitchIme", keys: ["CapsLock"] },
  { label: "combo.capsLongLock", keys: ["CapsLock"], holdMs: 600 },
  { label: "combo.cmdTab", keys: ["MetaLeft", "Tab"] },
  { label: "combo.spotlight", keys: ["MetaLeft", "Space"] },
  { label: "combo.missionControl", keys: ["ControlLeft", "ArrowUp"] },
  { label: "combo.forceQuit", keys: ["MetaLeft", "AltLeft", "Escape"] },
  { label: "combo.cmdQ", keys: ["MetaLeft", "KeyQ"] },
  { label: "combo.lockMac", keys: ["ControlLeft", "MetaLeft", "KeyQ"] },
  { label: "combo.screenshotMac", keys: ["MetaLeft", "ShiftLeft", "Digit5"] },
];

/** 被控端平台对应的快捷键。hello 之前不知道平台，按系统名称猜（Windows 报告 "Windows 11 ..."，macOS 报告 "macOS 15.3"） */
const combosFor = (platform: Platform | null, os: string) => {
  if (platform === "mac") return MAC_COMBOS;
  if (platform === "linux") return LINUX_COMBOS;
  if (platform === "windows") return WINDOWS_COMBOS;
  return os === "" || /windows/i.test(os) ? WINDOWS_COMBOS : /^macos/i.test(os) ? MAC_COMBOS : LINUX_COMBOS;
};

type Menu =
  | null
  | "quality"
  | "mouse"
  | "scale"
  | "keys"
  | "display"
  | "clipboard"
  | "audio"
  | "mic"
  | "privacy"
  | "gamepad"
  | "power"
  | "tools"
  | "sessions"
  | "ipadHosts";

/** 鼠标模式的图标（工具栏的鼠标按钮显示现在的） */
const MOUSE_ICONS: Record<MouseMode, typeof IconMouse> = { auto: IconMouse, desktop: IconPointer, game: IconGamepad };

/** 顶端热区的高度（和 .hot-edge 一致） */
const HOT_EDGE = 6;
/** 鼠标从这个高度以内移出网页，也算移到了顶端（例如 macOS 的菜单栏常驻、带刘海的屏幕，网页顶端上面还有一条） */
const LEAVE_TOP = 48;
/**
 * 工具栏周围这一圈内不收起：跨过热区和工具栏之间的空隙；macOS 上的网页版全屏时鼠标碰到顶端，
 * 系统菜单栏和浏览器的工具栏会滑下来盖住工具栏，鼠标往下移出它们时还在这一圈里
 * （桌面版全屏时菜单栏不出现，见 src-tauri/src/fullscreen.rs）
 */
const KEEP_NEAR = 32;
/** 铺满高度模式：光标进入左右边缘这一比例区域时平滑横向平移 */
const PAN_EDGE_FRACTION = 0.08;
/** 铺满高度模式最大横向平移速度（px/s） */
const PAN_MAX_SPEED_PX_S = 1400;
/** 铺满高度模式底部滚动条高度（拖动滚动条时不触发边缘平移） */
const PAN_SCROLLBAR_GUARD_PX = 14;
/** 单屏边缘自动切屏：判定贴边的像素阈值 */
const EDGE_SWITCH_PX = 4;
/** 单屏边缘自动切屏：贴边停留触发时长（毫秒） */
const EDGE_SWITCH_DWELL_MS = 200;
/** 单屏边缘自动切屏：切换后的冷却时间（毫秒），避免来回抖动 */
const EDGE_SWITCH_COOLDOWN_MS = 700;

/**
 * 全屏时悬浮工具栏的显示 / 收起。不用 CSS :hover：macOS 的系统菜单栏盖住顶端时网页就不算悬停了，
 * 工具栏会马上收起。这里只在鼠标明确离开（在网页里移到了工具栏附近以外）时才收起。
 * `win`：工具栏在哪个窗口里（弹出窗口的工具栏也用它，见 PopoutView）
 */
export function useToolbarReveal(active: boolean, toolbar: RefObject<HTMLElement | null>, win: Window = window) {
  const [revealed, setRevealed] = useState(false);
  const shown = useRef(false);
  useEffect(() => {
    const set = (v: boolean) => {
      shown.current = v;
      setRevealed(v);
    };
    if (!active) {
      set(false);
      return;
    }
    const near = (x: number, y: number) => {
      const r = toolbar.current?.getBoundingClientRect();
      return !!r && x >= r.left - KEEP_NEAR && x <= r.right + KEEP_NEAR && y <= r.bottom + KEEP_NEAR;
    };
    const onPointer = (e: PointerEvent) => {
      // 按着键拖动时（例如把远程的窗口拖到顶端）不弹出；触摸屏点一下顶端也能弹出
      if (e.clientY <= HOT_EDGE && (e.buttons === 0 || e.type === "pointerdown")) set(true);
      else if (shown.current && !near(e.clientX, e.clientY)) set(false);
    };
    const onLeave = (e: MouseEvent) => {
      if (e.relatedTarget) return; // 还在网页里
      set(e.clientY <= LEAVE_TOP && e.buttons === 0);
    };
    const doc = win.document;
    win.addEventListener("pointermove", onPointer);
    win.addEventListener("pointerdown", onPointer);
    doc.addEventListener("mouseout", onLeave);
    return () => {
      win.removeEventListener("pointermove", onPointer);
      win.removeEventListener("pointerdown", onPointer);
      doc.removeEventListener("mouseout", onLeave);
    };
  }, [active, toolbar, win]);
  return revealed;
}

export function SessionView({
  s,
  ipadHosts,
  ipadActiveToken,
  onSwitchIpadHost,
  onForgetIpadHost,
}: {
  s: RemoteSession;
  ipadHosts?: readonly IpadHostEntry[];
  ipadActiveToken?: string | null;
  onSwitchIpadHost?: (host: IpadHostEntry) => void;
  onForgetIpadHost?: (host: IpadHostEntry) => void;
}) {
  // 订阅语言切换（文案直接用导入的 t）
  useT();
  useSession(s);
  const immersive = useStore((st) => st.immersive);
  const hudVisible = useStore((st) => st.hudVisible);
  const fsToolbarMode = useStore((st) => st.fullscreenToolbarMode);
  const multi = useStore((st) => st.sessions.length > 1);
  const deviceMac = useStore((st) => st.devices.find((d) => d.code === s.code)?.mac);
  const title = useSessionTitle(s);
  const [menu, setMenu] = useState<Menu>(null);
  const [toolDialog, setToolDialog] = useState<ToolDialogKind | null>(null);
  const [softKbOpen, setSoftKbOpen] = useState(false);
  const [softKbText, setSoftKbText] = useState("");
  const isTouchDevice =
    typeof window !== "undefined" &&
    (window.matchMedia?.("(pointer: coarse)")?.matches || navigator.maxTouchPoints > 0);
  const [toast, setToast] = useState<string | null>(null);
  // 这里接着的手柄（接上、拔掉时刷新）
  useSyncExternalStore(gamepads.subscribe, gamepads.getVersion);
  const pads = gamepads.pads;
  const [waking, setWaking] = useState(false);
  const [extMounting, setExtMounting] = useState(false);
  useEffect(() => {
    if (!extMounting) return;
    const vd = s.virtualDisplay;
    if (!vd || vd.state === "unsupported") {
      setExtMounting(false);
      return;
    }
    if (vd.state === "active" && vd.displayIndex !== null) {
      setExtMounting(false);
      s.selectDisplay(vd.displayIndex);
      s.focus();
      return;
    }
    if (vd.state === "failed") {
      setExtMounting(false);
      if (vd.detail) setToast(vd.detail);
      return;
    }
    const timer = window.setTimeout(() => setExtMounting(false), 3500);
    return () => window.clearTimeout(timer);
  }, [extMounting, s, s.virtualDisplay]);
  /** 正在往画面上拖文件 */
  const [dropping, setDropping] = useState(false);
  /** 多屏平铺时当前悬停的显示器序号 */
  const [hoveredTile, setHoveredTile] = useState<number | null>(null);
  /** 单屏边缘自动切屏时当前亮起的边缘指示 */
  const [edgeHint, setEdgeHint] = useState<DisplayEdge | null>(null);
  // 对方要求配对码、或者对方的身份变了（要重新配对）时输入的配对码
  const [pairing, setPairing] = useState("");
  const needsPairing =
    s.state === "closed" &&
    (s.closedReason?.kind === "pairingRequired" ||
      s.closedReason?.kind === "pairingFailed" ||
      s.closedReason?.kind === "pairingUnavailable" ||
      s.closedReason?.kind === "hostKeyChanged");
  const toolbarRef = useRef<HTMLElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const canvasHostRef = useRef<HTMLDivElement | null>(null);
  const edgeCooldownUntil = useRef(0);
  const [cornerOpen, setCornerOpen] = useState(false);
  useEffect(() => {
    if (!immersive || fsToolbarMode !== "corner-pill") setCornerOpen(false);
  }, [immersive, fsToolbarMode]);
  // In corner-pill mode, clicking outside the centered toolbar (e.g. on wide screens or touch) collapses it reliably.
  useEffect(() => {
    if (!immersive || fsToolbarMode !== "corner-pill" || !cornerOpen || menu !== null) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (target && toolbarRef.current?.contains(target)) return;
      setCornerOpen(false);
    };
    window.addEventListener("pointerdown", onPointerDown, true);
    return () => window.removeEventListener("pointerdown", onPointerDown, true);
  }, [immersive, fsToolbarMode, cornerOpen, menu]);
  const revealed = useToolbarReveal(immersive && fsToolbarMode === "auto-hide", toolbarRef);
  const toolbarRevealed =
    fsToolbarMode === "pinned-slim" || (fsToolbarMode === "corner-pill" ? cornerOpen : revealed);
  // 菜单关掉后键盘回到远程画面（例如按 Esc 关掉画质面板后接着打字）
  const closeMenu = useCallback(() => {
    setMenu(null);
    if (immersive && fsToolbarMode === "corner-pill") setCornerOpen(false);
    s.focus();
  }, [immersive, fsToolbarMode, s]);
  const toggleMenu = (m: Menu) => setMenu((cur) => (cur === m ? null : m));

  useEffect(() => {
    if (!toast) return;
    const t = window.setTimeout(() => setToast(null), 2400);
    return () => clearTimeout(t);
  }, [toast]);

  // 桌面版：监听 Tauri 原生文件拖放（仅活跃桌面会话且无全局弹窗遮挡时接收，避免拦截壁纸弹窗拖入）
  useEffect(() => {
    if (api.kind !== "desktop" || !api.sessionOfferPaths || !api.onNativeFileDrop) return;
    const offerPaths = api.sessionOfferPaths.bind(api);
    const hasBlockingModal = () =>
      typeof document !== "undefined" && document.querySelector(".modal-backdrop") !== null;
    return api.onNativeFileDrop({
      canDrop: () => canAcceptFileDrop(s) && !hasBlockingModal(),
      onHover: setDropping,
      onDrop: (paths) => {
        if (s.sid === null || hasBlockingModal() || !canAcceptFileDrop(s, paths)) return;
        void offerPaths(s.sid, paths)
          .then((count) => {
            if (count > 0) setToast(t("session.filesOffered"));
          })
          .catch((err) => setToast(problemText(toProblem(err))));
      },
    });
  }, [s]);

  // 沉浸全屏且无浮层时允许鼠标滑入自动聚焦
  useEffect(() => {
    s.setHoverFocusMain(immersive && menu === null && toolDialog === null && !softKbOpen);
  }, [s, immersive, menu, toolDialog, softKbOpen]);

  // 第一次锁定鼠标时（自动模式里被控端隐藏光标、进入游戏模式）提示怎么放开：
  // 全屏时 Esc 发给了对方，指针也碰不到顶端叫出工具栏
  const pointerLocked = s.pointerLocked;
  const lockHinted = useRef(false);
  useEffect(() => {
    if (!pointerLocked || lockHinted.current) return;
    lockHinted.current = true;
    setToast(t("session.mouseLocked"));
  }, [pointerLocked]);

  const fullscreen = async () => {
    setMenu(null);
    await toggleFullscreen();
    s.focus();
  };

  const typeClipboard = async () => {
    try {
      const text = await api.localClipboardText();
      if (!text) return setToast(t("session.noClipboard"));
      s.sendText(text);
      setToast(t("session.typed", { n: text.length }));
    } catch (e) {
      setToast(errorText(e));
    }
    s.focus();
  };

  const wakeRemote = async () => {
    if ((!api.sendWol && !api.wakeRelay) || !deviceMac || waking) return;
    setWaking(true);
    try {
      const { forwarded } = await wakeDeviceWithRelay(deviceMac, s.code);
      setToast(forwarded > 0 ? t("wol.sentRelayed", { mac: deviceMac, n: forwarded }) : t("wol.sent", { mac: deviceMac }));
    } catch (e) {
      setToast(t("wol.failed", { detail: errorText(e) }));
    } finally {
      setWaking(false);
    }
  };

  const st = s.stats;
  const live = s.state === "live";
  const stageReady = live && s.videoReady;
  const detachedApp = s.application && s.isPopped(0);
  useEffect(() => {
    if (s.appPopupBlocked) setToast(t(s.appPopupTimedOut ? "apps.windowTimeout" : "apps.blocked"));
  }, [s.appPopupBlocked, s.appPopupTimedOut]);
  const MouseIcon = MOUSE_ICONS[s.mouseMode];
  // 同时看着好几个显示器（多屏）
  const showingAll = s.allDisplays && s.shown.length > 1;
  const panHeight = live && s.panHeightActive;
  const rtt = st.rttMs != null ? Math.round(st.rttMs) : null;
  const rttClass = rtt == null ? "" : rtt < 60 ? "good" : rtt < 150 ? "ok" : "bad";

  // 画面首帧就绪并淡出连接遮罩后，立即将键盘焦点交还给远程画面（如锁屏输密码无需先点一下）
  useEffect(() => {
    if (stageReady && menu === null) s.focus();
  }, [stageReady, menu, s]);

  // 快捷键切屏 / 开关全部显示器时的轻提示
  useEffect(() => {
    s.onDisplayToast = (ev) => {
      if (ev.kind === "display") setToast(t("session.switchedDisplay", { n: ev.index + 1 }));
      else setToast(ev.on ? t("session.allDisplaysOn") : t("session.allDisplaysOff"));
    };
    return () => {
      s.onDisplayToast = null;
    };
  }, [s]);

  useEffect(() => {
    if (!showingAll) setHoveredTile(null);
  }, [showingAll]);

  // 铺满高度模式：光标靠近左右 8% 边缘时平滑横向平移（中间 84% 纹丝不动）
  useEffect(() => {
    if (!panHeight) return;
    const scroller = canvasHostRef.current;
    if (!scroller) return;
    let speed = 0;
    let rafId: number | null = null;
    let lastTs = 0;

    const stop = () => {
      speed = 0;
      if (rafId !== null) {
        cancelAnimationFrame(rafId);
        rafId = null;
      }
    };
    const tick = (ts: number) => {
      if (speed === 0) {
        rafId = null;
        return;
      }
      const dt = lastTs ? Math.min(0.05, (ts - lastTs) / 1000) : 0;
      lastTs = ts;
      if (dt > 0) scroller.scrollLeft += speed * dt;
      rafId = requestAnimationFrame(tick);
    };
    const onMove = (e: PointerEvent) => {
      if (s.pointerLocked || s.mouseMode === "game") {
        stop();
        return;
      }
      const r = scroller.getBoundingClientRect();
      if (r.width <= 0) return;
      // 正在拖动底部横向滚动条时不干预
      if (e.buttons !== 0 && e.clientY >= r.bottom - PAN_SCROLLBAR_GUARD_PX) {
        stop();
        return;
      }
      const relX = (e.clientX - r.left) / r.width;
      if (relX < PAN_EDGE_FRACTION) {
        const ratio = (PAN_EDGE_FRACTION - Math.max(0, relX)) / PAN_EDGE_FRACTION;
        speed = -ratio * PAN_MAX_SPEED_PX_S;
      } else if (relX > 1 - PAN_EDGE_FRACTION) {
        const ratio = (Math.min(1, relX) - (1 - PAN_EDGE_FRACTION)) / PAN_EDGE_FRACTION;
        speed = ratio * PAN_MAX_SPEED_PX_S;
      } else {
        stop();
        return;
      }
      if (rafId === null) {
        lastTs = performance.now();
        rafId = requestAnimationFrame(tick);
      }
    };
    scroller.addEventListener("pointermove", onMove);
    scroller.addEventListener("pointerleave", stop);
    window.addEventListener("blur", stop);
    return () => {
      stop();
      scroller.removeEventListener("pointermove", onMove);
      scroller.removeEventListener("pointerleave", stop);
      window.removeEventListener("blur", stop);
    };
  }, [s, panHeight]);

  const ipadMode = isIpadMode();
  const ipadSession = ipadMode || (api.kind === "web" && isIpadWebClient());
  // 单屏边缘自动切屏：光标贴近有相邻显示器的边缘停留 200ms 后自动切换（iPad 副屏/网页端默认禁用，避免 Apple Pencil / 触控板靠边误切回主屏）
  const canEdgeSwitch = shouldEnableEdgeSwitch({
    ipadMode: ipadSession,
    showingAll,
    displayCount: s.displays.length,
    edgeSwitchPref: s.edgeSwitch,
    live,
    gameMode: s.mouseMode === "game",
    pointerLocked: s.pointerLocked,
  });
  useEffect(() => {
    if (!canEdgeSwitch) {
      setEdgeHint(null);
      return;
    }
    const stage = stageRef.current;
    if (!stage) return;
    let activeEdge: DisplayEdge | null = null;
    let timer: number | undefined;

    const cancel = () => {
      if (timer !== undefined) {
        clearTimeout(timer);
        timer = undefined;
      }
      if (activeEdge !== null) {
        activeEdge = null;
        setEdgeHint(null);
      }
    };
    const detectEdge = (e: PointerEvent): { edge: DisplayEdge; neighbor: number } | null => {
      const r = s.screen.getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) return null;
      const inY = e.clientY >= r.top - EDGE_SWITCH_PX && e.clientY <= r.bottom + EDGE_SWITCH_PX;
      const inX = e.clientX >= r.left - EDGE_SWITCH_PX && e.clientX <= r.right + EDGE_SWITCH_PX;
      const candidates: DisplayEdge[] = [];
      if (inY && e.clientX <= r.left + EDGE_SWITCH_PX && e.clientX >= r.left - EDGE_SWITCH_PX) candidates.push("left");
      if (inY && e.clientX >= r.right - EDGE_SWITCH_PX && e.clientX <= r.right + EDGE_SWITCH_PX) candidates.push("right");
      if (inX && e.clientY <= r.top + EDGE_SWITCH_PX && e.clientY >= r.top - EDGE_SWITCH_PX) candidates.push("top");
      if (inX && e.clientY >= r.bottom - EDGE_SWITCH_PX && e.clientY <= r.bottom + EDGE_SWITCH_PX) candidates.push("bottom");
      for (const edge of candidates) {
        const neighbor = findAdjacentDisplay(s.displays, s.currentDisplay, edge);
        if (neighbor !== null && !s.isPopped(neighbor)) return { edge, neighbor };
      }
      return null;
    };
    const onMove = (e: PointerEvent) => {
      if (e.buttons !== 0 || performance.now() < edgeCooldownUntil.current) {
        cancel();
        return;
      }
      const hit = detectEdge(e);
      if (!hit) {
        cancel();
        return;
      }
      if (hit.edge === activeEdge) return;
      cancel();
      activeEdge = hit.edge;
      setEdgeHint(hit.edge);
      const target = hit.neighbor;
      timer = window.setTimeout(() => {
        timer = undefined;
        activeEdge = null;
        setEdgeHint(null);
        edgeCooldownUntil.current = performance.now() + EDGE_SWITCH_COOLDOWN_MS;
        s.selectDisplay(target);
        s.focus();
        setToast(t("session.switchedDisplay", { n: target + 1 }));
      }, EDGE_SWITCH_DWELL_MS);
    };
    stage.addEventListener("pointermove", onMove);
    stage.addEventListener("pointerleave", cancel);
    stage.addEventListener("pointerdown", cancel);
    window.addEventListener("blur", cancel);
    return () => {
      cancel();
      stage.removeEventListener("pointermove", onMove);
      stage.removeEventListener("pointerleave", cancel);
      stage.removeEventListener("pointerdown", cancel);
      window.removeEventListener("blur", cancel);
    };
  }, [s, canEdgeSwitch, s.displays, s.currentDisplay]);

  const quickDisplays =
    s.displays.length <= 4
      ? s.displays
      : s.displays.slice(0, 3).some((d) => d.index === s.currentDisplay)
        ? s.displays.slice(0, 4)
        : [...s.displays.slice(0, 3), ...s.displays.filter((d) => d.index === s.currentDisplay)];
  const canPopOutOthers = s.displays.some((d) => d.index !== s.currentDisplay && s.canPopOut(d.index));
  const showWebExtPill =
    api.kind === "web" && s.virtualDisplay !== null && s.virtualDisplay.state !== "unsupported";

  const onScreensPointerMove = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      if (!showingAll || s.tileRects.length <= 1) return;
      const r = e.currentTarget.getBoundingClientRect();
      const x = e.clientX - r.left;
      const y = e.clientY - r.top;
      let hit: number | null = null;
      for (const tile of s.tileRects) {
        if (x >= tile.left && x <= tile.left + tile.width && y >= tile.top && y <= tile.top + tile.height) {
          hit = tile.index;
          break;
        }
      }
      setHoveredTile((cur) => (cur === hit ? cur : hit));
    },
    [showingAll, s.tileRects],
  );
  const onScreensPointerLeave = useCallback(() => setHoveredTile(null), []);

  const tileOverlays =
    live && showingAll && s.tileRects.length > 1 ? (
      <div className="tile-overlays">
        {s.tileRects.map((tile) => {
          const canPop = s.canPopOut(tile.index);
          const hovered = hoveredTile === tile.index;
          return (
            <div
              key={tile.index}
              className={`tile-frame ${hovered ? "hovered" : ""}`}
              style={{ left: tile.left, top: tile.top, width: tile.width, height: tile.height }}
            >
              <div
                className="tile-badge"
                onPointerDown={(e) => e.stopPropagation()}
                onPointerUp={(e) => e.stopPropagation()}
                onMouseDown={(e) => e.stopPropagation()}
                onClick={(e) => e.stopPropagation()}
                onDoubleClick={(e) => e.stopPropagation()}
              >
                <span className="tile-label">{t("session.tileLabel", { n: tile.index + 1 })}</span>
                <button
                  type="button"
                  className="tile-action"
                  title={t("session.tileZoom", { n: tile.index + 1 })}
                  onClick={() => {
                    s.selectDisplay(tile.index);
                    s.focus();
                  }}
                >
                  <IconExpand size={12} />
                </button>
                {canPop && (
                  <button
                    type="button"
                    className="tile-action"
                    title={t("session.popOut")}
                    onClick={() => {
                      if (!s.popOut(tile.index)) setToast(t("session.popOutFailed"));
                    }}
                  >
                    <IconPopOut size={12} />
                  </button>
                )}
              </div>
            </div>
          );
        })}
      </div>
    ) : null;

  return (
    <div
      className={`session-view ${immersive ? "immersive" : ""} ${
        immersive && fsToolbarMode === "pinned-slim" ? "fs-pinned" : ""
      }`}
    >
      {immersive && fsToolbarMode === "auto-hide" && <div className="hot-edge" />}
      {immersive && fsToolbarMode === "corner-pill" && !cornerOpen && menu === null && (
        <button
          type="button"
          className="fs-corner-pill"
          title={t("session.cornerPillTitle")}
          onClick={() => setCornerOpen(true)}
        >
          <span className={`hud-dot ${st.direct ? "direct" : "relay"}`} />
          <span>{title}</span>
          {rtt != null && <span className={`rtt ${rttClass}`}>{rtt}ms</span>}
          <IconChevron size={12} />
        </button>
      )}
      <header
        ref={toolbarRef}
        className={`toolbar ${toolbarRevealed ? "revealed" : ""}`}
        onMouseLeave={() => {
          if (immersive && fsToolbarMode === "corner-pill" && menu === null) setCornerOpen(false);
        }}
      >
        {/* 像浏览器的地址栏：连的是哪台、现在怎么样 */}
        {(() => {
          const activeSingleApp = live && s.application && Boolean(s.appWindow);
          const appTelemetryTip = activeSingleApp
            ? [
                s.encoder
                  ? `${CODEC_LABEL[s.encoder.codec]} · ${s.encoder.hardware ? t("session.hwEncoding") : t("session.swEncoding")}`
                  : null,
                st.width > 0 ? `${st.width}×${st.height}` : null,
                `${Math.round(st.presentFps ?? st.fps)} fps`,
                fmtKbps(st.kbps),
                fmtCode(s.code),
                s.safety ? t("session.safety", { code: s.safety }) : null,
              ]
                .filter(Boolean)
                .join(" · ")
            : undefined;
          return (
            <div className={`addr ${activeSingleApp ? "single-app" : ""}`}>
              {immersive && multi ? (
                // 全屏时看不到标签栏：在这里切换到其它连接
                <div className="menu-anchor addr-switch">
                  <button
                    className={`addr-title switcher ${menu === "sessions" ? "on" : ""}`}
                    title={t("session.switchSession")}
                    onClick={() => toggleMenu("sessions")}
                  >
                    <span className={`dot ${s.state}`} />
                    <span className="host">
                      {activeSingleApp ? (
                        <>
                          {s.appWindow?.title}
                          <span className="host-sub"> · {title}</span>
                        </>
                      ) : (
                        title
                      )}
                    </span>
                    <IconChevron size={14} />
                  </button>
                  {menu === "sessions" && <SessionSwitcher current={s} onClose={closeMenu} />}
                </div>
              ) : (
                <div className="addr-title">
                  <span className={`dot ${s.state}`} />
                  <span className="host">
                    {activeSingleApp ? (
                      <>
                        {s.appWindow?.title}
                        <span className="host-sub"> · {title}</span>
                      </>
                    ) : s.application ? (
                      `${t("connect.application")} · ${title}`
                    ) : (
                      title
                    )}
                  </span>
                </div>
              )}
              {activeSingleApp ? (
                <div className="app-status-pill" title={appTelemetryTip}>
                  <span className={`hud-dot ${st.direct ? "direct" : "relay"}`} />
                  <span className={`rtt ${rttClass}`}>{rtt != null ? `${rtt} ms` : "— ms"}</span>
                  {st.width > 0 && (
                    <>
                      <span className="app-pill-sep" aria-hidden>
                        ·
                      </span>
                      <span>{st.direct ? t("session.direct") : t("session.relayed")}</span>
                    </>
                  )}
                </div>
              ) : (
                <>
                  <span
                    className="addr-code"
                    title={
                      s.safety ? `${t("session.safety", { code: s.safety })} · ${t("session.safetyHint")}` : undefined
                    }
                  >
                    {fmtCode(s.code)}
                  </span>

                  <div className="addr-stats">
                    {live && s.application && !s.appWindow ? null : live ? (
                      <>
                        <span>{Math.round(st.presentFps ?? st.fps)} fps</span>
                        <span>{fmtKbps(st.kbps)}</span>
                        <span className={`rtt ${rttClass}`}>{rtt != null ? `${rtt} ms` : "— ms"}</span>
                        {st.width > 0 && (
                          <span className="muted" title={t("session.pathTitle")}>
                            {st.direct ? t("session.direct") : t("session.relayed")}
                          </span>
                        )}
                        {s.syncActive && s.syncStats.videoDelayMs >= 5 && (
                          <span className="muted" title={t("session.syncTitle")}>
                            {t("session.sync", { ms: Math.round(s.syncStats.videoDelayMs) })}
                          </span>
                        )}
                        {st.width > 0 && (
                          <span className="muted stat-res">
                            {st.width}×{st.height}
                          </span>
                        )}
                      </>
                    ) : (
                      <span className="muted">{sessionStateText(s)}</span>
                    )}
                  </div>
                  {s.encoder && live && (
                    <span className={`tag ${s.encoder.hardware ? "hw" : ""}`} title={s.encoder.name}>
                      <IconCpu size={13} />
                      <span className="tag-text">
                        {CODEC_LABEL[s.encoder.codec]} ·{" "}
                        {s.encoder.hardware ? t("session.hwEncoding") : t("session.swEncoding")}
                      </span>
                    </span>
                  )}
                </>
              )}
            </div>
          );
        })()}

        <div className="tb-right">
          {ipadMode && ipadHosts && ipadHosts.length >= 2 && onSwitchIpadHost && onForgetIpadHost && (
            <div className="menu-anchor">
              <button
                type="button"
                className={`tb-btn ${menu === "ipadHosts" ? "on" : ""}`}
                title={`${t("ipad.switchHost")} · ${t("ipad.switchHostHint")}`}
                aria-label={t("ipad.switchHost")}
                onClick={() => toggleMenu("ipadHosts")}
              >
                <IconDualScreen size={15} />
                <span>{t("ipad.switchHost")}</span>
                <IconChevron size={13} />
              </button>
              {menu === "ipadHosts" && (
                <IpadHostSwitcherMenu
                  hosts={ipadHosts}
                  activeToken={ipadActiveToken ?? null}
                  onSelect={onSwitchIpadHost}
                  onForget={onForgetIpadHost}
                  onClose={closeMenu}
                />
              )}
            </div>
          )}
          {live && !s.application && (s.hostPlatform === "windows" || s.hostPlatform === "mac") && (
            <button
              className="tb-btn icon"
              title={t("apps.alongside")}
              aria-label={t("apps.alongside")}
              onClick={() => void openSession(s.code, s.settings, { application: true })}
            >
              <IconAppWindow size={17} />
            </button>
          )}
          {live && s.appWindow && (
            <>
              <button
                className="tb-btn"
                title={t("apps.switch")}
                aria-label={t("apps.switch")}
                onClick={() => s.listApplications()}
              >
                <IconArrowLeft size={16} />
                <span>{t("apps.switch")}</span>
              </button>
              <button
                className="tb-btn"
                title={t("apps.openDesktop")}
                aria-label={t("apps.openDesktop")}
                onClick={() => void openSession(s.code, s.settings, { application: false })}
              >
                <IconMonitor size={16} />
                <span>{t("connect.desktop")}</span>
              </button>
              {!detachedApp && (
                <button
                  className="tb-btn"
                  title={t("session.popOut")}
                  aria-label={t("apps.standalone")}
                  onClick={() => {
                    if (!s.popOut(0)) setToast(t("apps.blocked"));
                  }}
                >
                  <IconPopOut size={17} />
                  <span>{t("apps.standalone")}</span>
                </button>
              )}
            </>
          )}
          {!s.application && (s.displays.length > 1 || showWebExtPill) && (
            <div className="menu-anchor">
              <div className="display-pills" role="group" aria-label={t("session.switchDisplay")}>
                <span className="dp-icon" aria-hidden>
                  <IconMonitor size={15} />
                </span>
                {s.displays.length > 1 &&
                  quickDisplays.map((d) => {
                    const popped = s.isPopped(d.index);
                    const active = !showingAll && !popped && d.index === s.currentDisplay;
                    return (
                      <button
                        key={d.index}
                        className={`dp-btn ${active ? "active" : ""} ${popped ? "popped" : ""}`}
                        title={
                          popped
                            ? `${t("session.display", { n: d.index + 1 })} · ${t("session.inWindow")}`
                            : `${t("session.display", { n: d.index + 1 })}${d.primary ? t("session.primary") : ""} (${d.width}×${d.height})`
                        }
                        onClick={() => {
                          setMenu(null);
                          if (popped) {
                            s.focusPopout(d.index);
                          } else {
                            s.selectDisplay(d.index);
                            s.focus();
                          }
                        }}
                      >
                        <span>{d.index + 1}</span>
                        {popped && <span className="dp-pop-dot" />}
                      </button>
                    );
                  })}
                {s.displays.length > 1 && s.canShowAll && (
                  <button
                    className={`dp-btn dp-text ${showingAll ? "active" : ""}`}
                    title={`${t("session.allDisplays")} (Ctrl+Alt+0)`}
                    onClick={() => {
                      setMenu(null);
                      s.setAllDisplays(!showingAll);
                      s.focus();
                    }}
                  >
                    {t("session.allShort")}
                  </button>
                )}
                {s.displays.length > 1 && showingAll && s.scaleMode === "fit" && (
                  <button
                    className={`dp-btn dp-text ${s.allDisplaysFit === "panHeight" ? "active" : ""}`}
                    title={t("session.panHeightHint")}
                    onClick={() => {
                      setMenu(null);
                      s.setAllDisplaysFit(s.allDisplaysFit === "panHeight" ? "fit" : "panHeight");
                      s.focus();
                    }}
                  >
                    {s.allDisplaysFit === "panHeight" ? t("session.fitWindow") : t("session.panHeight")}
                  </button>
                )}
                {showWebExtPill && (
                  <button
                    type="button"
                    className={`dp-btn dp-text dp-ext ${s.virtualDisplay?.state === "active" ? "active" : ""}`}
                    disabled={s.viewOnly || extMounting}
                    title={
                      s.virtualDisplay?.state === "active"
                        ? t("session.extDisplayActiveTitle")
                        : t("session.extDisplayMountTitle")
                    }
                    onClick={() => {
                      if (s.viewOnly || extMounting) return;
                      setMenu(null);
                      if (s.virtualDisplay?.state === "active") {
                        s.configureVirtualDisplay(false);
                        s.focus();
                        return;
                      }
                      const vpW =
                        typeof window !== "undefined" ? Math.max(640, Math.round(window.innerWidth) & ~1) : 1366;
                      const vpH =
                        typeof window !== "undefined" ? Math.max(480, Math.round(window.innerHeight) & ~1) : 1024;
                      const hiDpi =
                        s.virtualDisplay && s.virtualDisplay.width > 0
                          ? s.virtualDisplay.hiDpi
                          : typeof window !== "undefined"
                            ? window.devicePixelRatio >= 1.5
                            : true;
                      setExtMounting(true);
                      s.configureVirtualDisplay(true, vpW, vpH, hiDpi, 60);
                    }}
                  >
                    <span className={`dp-ext-dot ${s.virtualDisplay?.state === "active" ? "on" : ""}`} aria-hidden />
                    <span>{t("session.extDisplay")}</span>
                  </button>
                )}
                {s.displays.length > 1 && (
                  <button
                    className={`dp-btn dp-more ${menu === "display" ? "on" : ""}`}
                    title={t("session.switchDisplay")}
                    onClick={() => toggleMenu("display")}
                  >
                    <IconChevron size={13} />
                  </button>
                )}
              </div>
              {s.displays.length > 1 && menu === "display" && (
                <Dropdown onClose={closeMenu} className="display-menu">
                  {s.displays.map((d) => {
                    const popped = s.isPopped(d.index);
                    const canPop = s.canPopOut(d.index);
                    return (
                      <div key={d.index} className="dd-row">
                        <button
                          className={`dd-item ${(showingAll ? s.shown.includes(d.index) : d.index === s.currentDisplay) ? "active" : ""}`}
                          onClick={() => {
                            // 点一个显示器：只看它；它在单独的窗口里时切到那个窗口
                            if (popped) {
                              setMenu(null);
                              s.focusPopout(d.index);
                              return;
                            }
                            s.selectDisplay(d.index);
                            closeMenu();
                          }}
                        >
                          <span>
                            {t("session.display", { n: d.index + 1 })}
                            {d.primary ? t("session.primary") : ""}
                            {popped && <span className="muted small block">{t("session.inWindow")}</span>}
                          </span>
                          <span className="muted small">
                            {d.width}×{d.height}
                          </span>
                        </button>
                        {(popped || canPop) && (
                          // 放到单独的窗口里 / 放回来（要在点击里开窗口：浏览器只在用户操作里让开）
                          <button
                            className="dd-icon"
                            title={popped ? t("session.popIn") : t("session.popOut")}
                            onClick={() => {
                              if (popped) {
                                s.dockDisplay(d.index);
                                closeMenu();
                              } else {
                                setMenu(null);
                                if (!s.popOut(d.index)) setToast(t("session.popOutFailed"));
                              }
                            }}
                          >
                            {popped ? <IconPopIn size={16} /> : <IconPopOut size={16} />}
                          </button>
                        )}
                      </div>
                    );
                  })}
                  {canPopOutOthers && (
                    <button
                      className="dd-item"
                      onClick={() => {
                        setMenu(null);
                        if (s.popOutOthers() === 0) setToast(t("session.popOutFailed"));
                      }}
                    >
                      <span className="dd-main">
                        <IconPopOut size={15} />
                        <span>{t("session.popOutOthers")}</span>
                      </span>
                    </button>
                  )}
                  <div className="dd-sep" />
                  {s.canShowAll && (
                    <>
                      <label className="dd-item toggle">
                        <span>
                          {t("session.showAll")}
                          <span className="muted small block">{t("session.showAllHint")}</span>
                          {s.displays.length > s.maxStreams && (
                            <span className="muted small block">{t("session.showAllLimit", { n: s.maxStreams })}</span>
                          )}
                        </span>
                        <input
                          type="checkbox"
                          className="switch"
                          checked={s.allDisplays}
                          onChange={(e) => {
                            s.setAllDisplays(e.target.checked);
                            s.focus();
                          }}
                        />
                      </label>
                      <label className="dd-item toggle">
                        <span>
                          {t("session.panHeightOption")}
                          <span className="muted small block">{t("session.panHeightHint")}</span>
                        </span>
                        <input
                          type="checkbox"
                          className="switch"
                          checked={s.allDisplaysFit === "panHeight"}
                          onChange={(e) => {
                            s.setAllDisplaysFit(e.target.checked ? "panHeight" : "fit");
                            s.focus();
                          }}
                        />
                      </label>
                    </>
                  )}
                  {!ipadSession && (
                    <label className="dd-item toggle">
                      <span>
                        {t("session.edgeSwitch")}
                        <span className="muted small block">{t("session.edgeSwitchHint")}</span>
                      </span>
                      <input
                        type="checkbox"
                        className="switch"
                        checked={s.edgeSwitch}
                        onChange={(e) => {
                          s.setEdgeSwitch(e.target.checked);
                          s.focus();
                        }}
                      />
                    </label>
                  )}
                  <div className="dd-sep" />
                  <div className="dd-foot muted small">{t("session.displayShortcuts")}</div>
                </Dropdown>
              )}
            </div>
          )}

          <div className="menu-anchor">
            <button className={`tb-btn ${menu === "quality" ? "on" : ""}`} onClick={() => toggleMenu("quality")}>
              <IconSliders size={17} />
              <span>{t("session.quality")}</span>
            </button>
            {menu === "quality" && <QualityPanel s={s} onClose={closeMenu} />}
          </div>

          {!s.application && s.hostPlatform !== "android" && (
            <div className="menu-anchor">
              <button className={`tb-btn icon ${menu === "keys" ? "on" : ""}`} title={t("session.shortcuts")} onClick={() => toggleMenu("keys")}>
                <IconKeyboard size={17} />
              </button>
              {menu === "keys" && (
                <Dropdown onClose={closeMenu} className="keys-menu">
                  {combosFor(s.hostPlatform, s.hostOs).map((c) => (
                    <button
                      key={c.label}
                      className="dd-item"
                      onClick={() => {
                        if (c.holdMs && c.keys.length === 1) s.sendHoldKey(c.keys[0], c.holdMs);
                        else s.sendCombo(c.keys);
                        closeMenu();
                        s.focus();
                      }}
                    >
                      {t(c.label)}
                    </button>
                  ))}
                  {s.canSwapCtrlCommand && (
                    <>
                      <div className="dd-sep" />
                      <label className="dd-item toggle">
                        <span>{t("session.swapCtrlCommand")}</span>
                        <input
                          type="checkbox"
                          className="switch"
                          checked={s.swapCtrlCommand}
                          onChange={(e) => {
                            s.setSwapCtrlCommand(e.target.checked);
                            closeMenu();
                            s.focus();
                          }}
                        />
                      </label>
                    </>
                  )}
                </Dropdown>
              )}
            </div>
          )}
          {s.hostPlatform === "android" && api.kind === "desktop" && (
            <button
              className={`tb-btn ${s.isPhonePopped ? "on" : ""}`}
              title={t("phone.pipTitle")}
              disabled={!live}
              onClick={() => {
                if (s.isPhonePopped) s.dockPhone();
                else s.popOutPhone();
              }}
            >
              <IconPhone size={16} />
              <span>{t("phone.pip")}</span>
            </button>
          )}

          {(!s.application || !!s.appWindow) && (
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "clipboard" ? "on" : ""}`}
                title={t("session.clipboard")}
                onClick={() => toggleMenu("clipboard")}
              >
                <IconClipboard size={17} />
                {s.clipboardSync && <span className="tb-dot" />}
              </button>
              {menu === "clipboard" && (
                <Dropdown onClose={closeMenu} className={api.clipboardHistoryList ? "clipboard-menu" : undefined}>
                  <label className="dd-item toggle">
                    <span>
                      {t("session.clipSync")}
                      <span className="muted small block">
                        {t(api.kind === "web" ? "session.clipSyncHintWeb" : "session.clipSyncHint")}
                      </span>
                      <span className="muted small block">
                        {t(api.kind === "web" ? "session.clipFilesHintWeb" : "session.clipFilesHint")}
                      </span>
                    </span>
                    <input
                      type="checkbox"
                      className="switch"
                      checked={s.clipboardSync}
                      onChange={(e) => s.setClipboardSync(e.target.checked)}
                    />
                  </label>
                  <button
                    className="dd-item"
                    onClick={() => {
                      closeMenu();
                      void typeClipboard();
                    }}
                  >
                    <span>
                      {t("session.clipType")}
                      <span className="muted small block">{t("session.clipTypeHint")}</span>
                    </span>
                  </button>
                  {api.clipboardHistoryList && (
                    <>
                      <div className="dd-sep" />
                      <ClipboardHistory s={s} onFeedback={setToast} />
                    </>
                  )}
                </Dropdown>
              )}
            </div>
          )}
          {!s.application && (
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "audio" ? "on" : ""}`}
                title={s.audioEnabled ? t("session.sound") : t("session.soundMuted")}
                onClick={() => toggleMenu("audio")}
              >
                {s.audioEnabled ? <IconVolume size={17} /> : <IconVolumeOff size={17} />}
                {s.audioEnabled && s.audioError !== null ? (
                  <span className="tb-dot warn" />
                ) : s.hostMuteState === "failed" || s.hostMuteState === "needsVirtualAudio" ? (
                  <span className="tb-dot warn" />
                ) : (
                  ((s.audioEnabled && s.avSync) || s.hostMuteState === "on") && <span className="tb-dot" />
                )}
              </button>
              {menu === "audio" && (
                <Dropdown onClose={closeMenu} className="audio-menu">
                  <label className="dd-item toggle">
                    <span>
                      {t("session.playSound")}
                      <span className="muted small block">{audioHint(s)}</span>
                    </span>
                    <input
                      type="checkbox"
                      className="switch"
                      checked={s.audioEnabled}
                      onChange={(e) => s.setAudioEnabled(e.target.checked)}
                    />
                  </label>
                  {s.hostMuteState !== null && s.hostMuteState !== "unsupported" && (
                    <label className="dd-item toggle">
                      <span>
                        {t("audio.muteHost")}
                        <span className="muted small block">{hostMuteHint(s)}</span>
                      </span>
                      <input
                        type="checkbox"
                        className="switch"
                        checked={s.hostMuteState === "on"}
                        onChange={(e) => s.setHostMute(e.target.checked)}
                      />
                    </label>
                  )}
                  <label className={`dd-item toggle ${s.audioEnabled ? "" : "disabled"}`}>
                    <span>
                      {t("session.avSync")}
                      <span className="muted small block">{t("session.avSyncHint")}</span>
                      <span className="muted small block">{syncHint(s)}</span>
                    </span>
                    <input
                      type="checkbox"
                      className="switch"
                      checked={s.avSync}
                      disabled={!s.audioEnabled}
                      onChange={(e) => s.setAvSync(e.target.checked)}
                    />
                  </label>
                </Dropdown>
              )}
            </div>
          )}
          {s.micState !== null && s.micState !== "unsupported" && (
            // 支持麦克风转发时才显示，Windows 缺驱动时也能打开开关触发安装
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "mic" ? "on" : ""}`}
                title={s.micLive ? t("session.micOn") : t("session.mic")}
                onClick={() => toggleMenu("mic")}
              >
                {s.micEnabled ? <IconMic size={17} /> : <IconMicOff size={17} />}
                {micProblem(s) || macMicDriverNeedsWarning(s) ? (
                  <span className="tb-dot warn" />
                ) : (
                  s.micLive && <span className="tb-dot" />
                )}
              </button>
              {menu === "mic" && (
                <Dropdown onClose={closeMenu} className="audio-menu mic-menu">
                  <MicMenuContent session={s} />
                </Dropdown>
              )}
            </div>
          )}
          {s.privacyState !== null && s.privacyState !== "unsupported" && (
            // 支持防窥隐私屏时才显示（老版本或不支持的平台不显示）
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "privacy" || s.privacyState === "on" ? "on" : ""}`}
                title={privacyTitle(s)}
                onClick={() => toggleMenu("privacy")}
              >
                <IconEyeOff size={17} />
                {s.privacyState === "failed" ? (
                  <span className="tb-dot warn" />
                ) : (
                  s.privacyState === "on" && <span className="tb-dot" />
                )}
              </button>
              {menu === "privacy" && (
                <Dropdown onClose={closeMenu} className="audio-menu">
                  <label className="dd-item toggle">
                    <span>
                      {t("privacy.enable")}
                      <span className="muted small block">{privacyHint(s)}</span>
                    </span>
                    <input
                      type="checkbox"
                      className="switch"
                      checked={s.privacyState === "on"}
                      onChange={(e) => s.setPrivacyScreen(e.target.checked)}
                    />
                  </label>
                  <label className="dd-item toggle">
                    <span>
                      {t("privacy.auto")}
                      <span className="muted small block">{t("privacy.autoHint")}</span>
                    </span>
                    <input
                      type="checkbox"
                      className="switch"
                      checked={s.autoPrivacy}
                      onChange={(e) => s.setAutoPrivacy(e.target.checked)}
                    />
                  </label>
                </Dropdown>
              )}
            </div>
          )}
          {s.gamepadState !== null && pads.length > 0 && (
            // 手柄：对方说了它能不能接、这里也接着手柄（浏览器在手柄上按过键之后才说）时才显示
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "gamepad" ? "on" : ""}`}
                title={s.gamepadSendable ? t("session.gamepadOn") : t("session.gamepad")}
                onClick={() => toggleMenu("gamepad")}
              >
                <IconController size={17} />
                {s.gamepadEnabled && s.gamepadState !== "ready" ? (
                  <span className="tb-dot warn" />
                ) : (
                  s.gamepadSendable && <span className="tb-dot" />
                )}
              </button>
              {menu === "gamepad" && (
                <Dropdown onClose={closeMenu} className="audio-menu">
                  <label className="dd-item toggle">
                    <span>
                      {t("gamepad.send")}
                      <span className="muted small block">
                        {gamepadHint(s.gamepadState, s.hostPlatform, s.gamepadDetail)}
                      </span>
                    </span>
                    <input
                      type="checkbox"
                      className="switch"
                      checked={s.gamepadEnabled}
                      onChange={(e) => s.setGamepadEnabled(e.target.checked)}
                    />
                  </label>
                  <div className="dd-sep" />
                  <div className="dd-foot muted small">{t("gamepad.pads")}</div>
                  {pads.map((p) => (
                    <div key={p.pad} className="dd-foot small">
                      {t("gamepad.pad", { n: p.pad + 1, name: p.name })}
                      {!p.rumble && <span className="muted"> {t("gamepad.noRumble")}</span>}
                    </div>
                  ))}
                  <div className="dd-sep" />
                  <div className="dd-foot muted small">{t("gamepad.note")}</div>
                </Dropdown>
              )}
            </div>
          )}
          {!s.application && s.hostPlatform !== "android" && (
            // 锁屏与远程电源（锁屏 / 解锁 / 睡眠 / 重启 / 关机 / 断开自动锁屏 / 加密自动解锁）；手机端与应用模式不显示
            <div className="menu-anchor">
              {(() => {
                const canUnlock =
                  !s.viewOnly &&
                  live &&
                  Boolean(api.unlockSecretHas) &&
                  (s.hostPlatform === "windows" || s.hostPlatform === "mac");
                const isLocked = canUnlock && Boolean(s.systemStatus?.locked) && !s.systemStatus?.uacPrompt;
                const hasWarn = isLocked && (s.unlockLatched || Boolean(s.unlockError));
                return (
                  <button
                    className={`tb-btn ${isLocked ? "lock-pill" : "icon"} ${menu === "power" ? "on" : ""} ${hasWarn ? "warn" : ""}`}
                    title={t("session.power")}
                    onClick={() => toggleMenu("power")}
                  >
                    {s.unlockBusy ? <span className="spinner tiny" /> : <IconLock size={16} />}
                    {isLocked && (
                      <span className="lock-pill-label">
                        {s.unlockBusy
                          ? t("unlock.filling")
                          : hasWarn
                            ? t("unlock.toolbarFailed")
                            : t("unlock.toolbarLocked")}
                      </span>
                    )}
                    {!isLocked && (s.lockOnDisconnect || s.autoUnlock) && <span className="tb-dot" />}
                  </button>
                );
              })()}
              {menu === "power" && (
                <PowerMenu
                  s={s}
                  live={live}
                  onOpenUnlockModal={() => {
                    closeMenu();
                    setToolDialog("unlockSecret");
                  }}
                  onClose={closeMenu}
                />
              )}
            </div>
          )}
          {!s.application && s.hostPlatform !== "android" && (
            // 鼠标：自动 / 桌面 / 游戏（见 input.ts），还有画面里有光标时显不显示本机光标。手机是点触屏的，没有这些
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "mouse" || s.mouseMode === "game" ? "on" : ""}`}
                title={t("session.mouse", { mode: t(`mouse.${s.mouseMode}`) })}
                onClick={() => toggleMenu("mouse")}
              >
                <MouseIcon size={17} />
              </button>
              {menu === "mouse" && <MouseMenu s={s} onClose={closeMenu} />}
            </div>
          )}
          {isTouchDevice && api.kind === "web" && (
            <button
              className={`tb-btn icon ${softKbOpen ? "on" : ""}`}
              title={t("tools.softKeyboard")}
              disabled={s.viewOnly || !live}
              onClick={() => setSoftKbOpen((v) => !v)}
            >
              <IconKeyboard size={17} />
            </button>
          )}
          {!s.application && (
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "tools" || s.viewOnly || s.isBorrowingSecondary || Boolean(s.kvmMode) ? "on" : ""}`}
                title={t("tools.more")}
                onClick={() => toggleMenu("tools")}
              >
                <IconToolbox size={17} />
                {(s.viewOnly || s.isBorrowingSecondary || Boolean(s.kvmMode) || s.virtualDisplay?.state === "active") && (
                  <span className="tb-dot" />
                )}
              </button>
              {menu === "tools" && (
                <MoreToolsMenu
                  s={s}
                  live={live}
                  onOpenTool={(kind) => {
                    setMenu(null);
                    setToolDialog(kind);
                  }}
                  onClose={closeMenu}
                />
              )}
            </div>
          )}
          {(!s.application || (s.appWindow && !detachedApp)) && (
            <div className="menu-anchor">
              <button
                className={`tb-btn icon ${menu === "scale" || s.scaleMode === "native" ? "on" : ""}`}
                title={t("scale.title")}
                onClick={() => toggleMenu("scale")}
              >
                <IconFit size={17} />
              </button>
              {menu === "scale" && <ScaleMenu s={s} onClose={closeMenu} />}
            </div>
          )}
          <button
            className={`tb-btn icon ${immersive ? "on" : ""}`}
            title={immersive ? t("session.exitFullscreen") : t("session.fullscreen")}
            onClick={fullscreen}
          >
            {immersive ? <IconShrink size={17} /> : <IconExpand size={17} />}
          </button>
          <span className="tb-sep" />
          <button className="tb-btn icon danger" title={t("session.disconnect")} onClick={() => closeTab(s.id)}>
            <IconPower size={17} />
          </button>
        </div>
      </header>

      <div
        ref={stageRef}
        className={`stage ${dropping ? "dropping" : ""} ${panHeight ? "pan-height" : ""}`}
        // 拖到画面上的文件（文件夹也行）：放进对方的剪贴板，在对方那里粘贴（见 files.ts）。桌面版的窗口里拖放由 Tauri 接管
        onDragOver={(e) => {
          if (s.application || api.kind !== "web" || !live || !e.dataTransfer.types.includes("Files")) return;
          e.preventDefault();
          e.dataTransfer.dropEffect = "copy";
          if (!dropping) setDropping(true);
        }}
        onDragLeave={(e) => {
          if (e.currentTarget === e.target) setDropping(false);
        }}
        onDrop={(e) => {
          if (api.kind !== "web" || !live) return;
          e.preventDefault();
          setDropping(false);
          const files = LocalFiles.fromDataTransfer(e.dataTransfer);
          if (files && s.offerFiles(files)) setToast(t("session.filesOffered"));
        }}
      >
        {(() => {
          const stageOverlayNode = (
            <div className={`stage-overlay ${stageReady ? "revealed" : ""}`} aria-hidden={stageReady}>
              {s.state === "closed" ? (
                <div className="overlay-card">
                  <IconWarn size={28} />
                  <div className="overlay-title">{s.retries > 0 ? t("session.reconnectFailed") : t("session.lost")}</div>
                  <div className="muted">{s.closedReason ? problemText(s.closedReason) : t("session.ended")}</div>
                  {needsPairing && (
                    <input
                      className="pairing-input"
                      value={pairing}
                      inputMode="numeric"
                      autoComplete="off"
                      placeholder="000 000"
                      aria-label={t("connect.pairing")}
                      autoFocus
                      onChange={(e) => setPairing(e.target.value.replace(/\D/g, "").slice(0, 6))}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" && pairing.length === 6) s.pairWith(pairing);
                      }}
                    />
                  )}
                  <div className="overlay-actions">
                    {needsPairing ? (
                      <button className="primary-btn small" disabled={pairing.length !== 6} onClick={() => s.pairWith(pairing)}>
                        <IconRefresh size={16} />
                        {t("session.pairAndReconnect")}
                      </button>
                    ) : (
                      <>
                        <button className="primary-btn small" onClick={() => s.reconnect()}>
                          <IconRefresh size={16} />
                          {t("session.reconnect")}
                        </button>
                        {(api.sendWol || api.wakeRelay) && deviceMac && (
                          <button className="ghost-btn" disabled={waking} onClick={() => void wakeRemote()}>
                            <IconBolt size={15} />
                            {t("wol.wake")}
                          </button>
                        )}
                      </>
                    )}
                    <button className="ghost-btn" onClick={() => closeTab(s.id)}>
                      {t("session.close")}
                    </button>
                  </div>
                </div>
              ) : s.state === "waiting" ? (
                <div className="overlay-card">
                  <span className="spinner large" />
                  <div className="overlay-title">{t("session.waiting")}</div>
                  <div className="muted small">{t("session.waitingHint")}</div>
                  <div className="overlay-actions">
                    {(api.sendWol || api.wakeRelay) && deviceMac && (
                      <button className="primary-btn small" disabled={waking} onClick={() => void wakeRemote()}>
                        <IconBolt size={15} />
                        {t("wol.wake")}
                      </button>
                    )}
                    <button className="ghost-btn" onClick={() => closeTab(s.id)}>
                      {t("session.close")}
                    </button>
                  </div>
                </div>
              ) : (
                <div className="overlay-card">
                  <span className="spinner large" />
                  <div className="overlay-title">
                    {s.state === "reconnecting"
                      ? t("session.reconnecting")
                      : live
                        ? t("session.preparing")
                        : t("session.connecting")}
                  </div>
                  {s.closedReason && <div className="muted small">{problemText(s.closedReason)}</div>}
                  {s.retries > 0 && <div className="muted small">{t("session.attempt", { n: s.retries })}</div>}
                </div>
              )}
            </div>
          );
          if (s.application) {
            return (
              <>
                {live &&
                  (!s.appWindow ? (
                    <ApplicationPicker s={s} />
                  ) : detachedApp ? (
                    <DetachedApplication s={s} />
                  ) : (
                    <>
                      <CanvasHost
                        s={s}
                        interactive={s.appInteractive}
                        hostRef={canvasHostRef}
                        overlays={tileOverlays}
                        onScreensPointerMove={onScreensPointerMove}
                        onScreensPointerLeave={onScreensPointerLeave}
                      />
                      <ApplicationStatus s={s} />
                    </>
                  ))}
                {!live && stageOverlayNode}
              </>
            );
          }
          const scopeOverlayToPhone = s.hostPlatform === "android" && !s.isPhonePopped && live;
          return (
            <>
              {s.hostPlatform === "android" && !s.isPhonePopped ? (
                <PhoneControlDeck
                  s={s}
                  live={live}
                  onOpenPinModal={() => setToolDialog("unlockSecret")}
                  onToast={setToast}
                  screenOverlay={scopeOverlayToPhone ? stageOverlayNode : undefined}
                >
                  <CanvasHost
                    s={s}
                    interactive={s.state === "live" && !s.viewOnly && !s.unlockBusy && toolDialog === null && !s.kvmMode}
                    hostRef={canvasHostRef}
                    overlays={tileOverlays}
                    onScreensPointerMove={onScreensPointerMove}
                    onScreensPointerLeave={onScreensPointerLeave}
                  />
                </PhoneControlDeck>
              ) : (
                <CanvasHost
                  s={s}
                  interactive={s.state === "live" && !s.viewOnly && !s.unlockBusy && toolDialog === null && !s.kvmMode}
                  hostRef={canvasHostRef}
                  overlays={tileOverlays}
                  onScreensPointerMove={onScreensPointerMove}
                  onScreensPointerLeave={onScreensPointerLeave}
                />
              )}
              {!scopeOverlayToPhone && stageOverlayNode}
            </>
          );
        })()}
        {live && s.kvmMode && <EdgeKvmStage s={s} />}
        {live && s.isPhonePopped && (
          <div className="borrow-stage-card">
            <IconPhone size={28} />
            <div className="overlay-title">{t("phone.pipActive")}</div>
            <div className="overlay-actions">
              <button
                className="ghost-btn small"
                onClick={() => {
                  const first = s.popoutWindows[0];
                  if (first) s.focusPopout(first.display);
                }}
              >
                {t("phone.pipFocus")}
              </button>
              <button className="primary-btn small" onClick={() => s.dockPhone()}>
                <IconPopIn size={15} />
                {t("phone.pipDock")}
              </button>
            </div>
          </div>
        )}
        {live && s.isBorrowingSecondary && s.popoutWindows.length >= s.displays.length && (
          <div className="borrow-stage-card">
            <IconDualScreen size={28} />
            <div className="overlay-title">{t("sm.borrowActiveBanner", { host: title })}</div>
            <div className="overlay-actions">
              <button
                className="ghost-btn small"
                onClick={() => {
                  const first = s.popoutWindows[0];
                  if (first) s.focusPopout(first.display);
                }}
              >
                {t("sm.borrowFocus")}
              </button>
              <button className="primary-btn small" onClick={() => s.stopBorrowSecondary()}>
                <IconPopIn size={15} />
                {t("sm.borrowStop")}
              </button>
            </div>
          </div>
        )}
        {(s.notice || s.viewOnly) && (
          <div className="stage-top-stack">
            {s.notice && (
              <div className="notice" onClick={() => s.dismissNotice()}>
                <IconWarn size={16} />
                <span>{noticeText(s.notice)}</span>
              </div>
            )}
            {s.viewOnly && (
              <div className="view-only-pill" role="status">
                <IconEye size={15} />
                <span>{t("tools.viewOnlyBanner")}</span>
                <button className="ghost-btn small" onClick={() => s.setViewOnly(false)}>
                  {t("tools.viewOnlyExit")}
                </button>
              </div>
            )}
          </div>
        )}
        {softKbOpen && !s.viewOnly && (
          <form
            className="soft-kb-bar"
            onSubmit={(e) => {
              e.preventDefault();
              if (softKbText) {
                s.sendText(softKbText);
                setSoftKbText("");
              } else {
                s.sendCombo(["Enter"]);
              }
            }}
          >
            <input
              className="tool-input small"
              autoFocus
              value={softKbText}
              placeholder={t("tools.softKeyboardPlaceholder")}
              onChange={(e) => setSoftKbText(e.target.value)}
            />
            {[
              { label: "⌫", code: ["Backspace"] },
              { label: "Tab", code: ["Tab"] },
              { label: "Esc", code: ["Escape"] },
              { label: "⏎", code: ["Enter"] },
            ].map((b) => (
              <button
                key={b.label}
                type="button"
                className="term-key-pill"
                onClick={() => s.sendCombo(b.code)}
              >
                {b.label}
              </button>
            ))}
            <button type="submit" className="primary-btn small">
              {t("tools.send")}
            </button>
            <button type="button" className="icon-btn" onClick={() => setSoftKbOpen(false)}>
              <IconClose size={14} />
            </button>
          </form>
        )}
        {hudVisible && live && (
          <div className="perf-hud" aria-live="off">
            <span className={`hud-dot ${st.direct ? "direct" : "relay"}`} />
            <span className="hud-path">{st.direct ? t("session.direct") : t("session.relayed")}</span>
            <span className="hud-sep">·</span>
            <span className={`rtt ${rttClass}`}>{rtt != null ? `${rtt}ms` : "—"}</span>
            <span className="hud-sep">·</span>
            <span>{Math.round(st.presentFps ?? st.fps)} fps</span>
            <span className="hud-sep">·</span>
            <span>{fmtKbps(st.kbps)}</span>
            {st.width > 0 && (
              <>
                <span className="hud-sep">·</span>
                <span>
                  {st.width}×{st.height}
                </span>
              </>
            )}
            {s.encoder && (
              <>
                <span className="hud-sep">·</span>
                <span>
                  {CODEC_LABEL[s.encoder.codec]}
                  {s.encoder.chroma444 ? " 4:4:4" : ""}
                </span>
              </>
            )}
          </div>
        )}
        {edgeHint && <div className={`edge-switch-hint ${edgeHint}`} />}
        {dropping && <div className="drop-hint">{t("session.dropFiles")}</div>}

        {live && s.gamePaused && <div className="lock-hint">{t("session.clickToLock")}</div>}
        {s.fileTransfer ? (
          (() => {
            const ft = s.fileTransfer;
            const pct = ft.totalBytes > 0 ? Math.min(100, Math.round((ft.doneBytes / ft.totalBytes) * 100)) : 0;
            return (
              <div className="transfer-pill" role="status">
                <div className="transfer-body">
                  <div className="transfer-head">
                    <span className="transfer-name" title={ft.currentName}>
                      {ft.currentName || t("transfer.preparing")}
                    </span>
                    <span className="muted small">{ft.totalBytes > 0 ? `${pct}%` : ""}</span>
                  </div>
                  <div className="transfer-track">
                    <div className="transfer-fill" style={{ width: `${pct}%` }} />
                  </div>
                  <div className="transfer-meta">
                    <span className="muted small">
                      {ft.totalBytes > 0 ? `${fmtBytes(ft.doneBytes)} / ${fmtBytes(ft.totalBytes)}` : t("transfer.preparing")}
                      {ft.totalFiles > 0 ? ` · ${t("transfer.files", { done: ft.doneFiles, total: ft.totalFiles })}` : ""}
                    </span>
                    {ft.bytesPerSec > 0 && <span className="muted small">{fmtSpeed(ft.bytesPerSec)}</span>}
                  </div>
                </div>
                <button className="ghost-btn small" onClick={() => s.cancelFileTransfer()}>
                  {t("transfer.cancel")}
                </button>
              </div>
            );
          })()
        ) : (
          shouldShowRemoteFilesBar(ipadSession, s.remoteFiles) && (
            <div className="files-bar">
              <span className="files-bar-text">
                {t("session.remoteFiles", {
                  n: s.remoteFiles.items.length,
                  names: s.remoteFiles.items
                    .slice(0, 3)
                    .map((i) => i.path[0])
                    .join("、")
                    .concat(s.remoteFiles.items.length > 3 ? "…" : ""),
                })}
              </span>
              <button className="primary-btn small" onClick={() => void s.downloadRemoteFiles()}>
                {t("session.download")}
              </button>
              <button className="ghost-btn small" onClick={() => s.dismissRemoteFiles()}>
                ✕
              </button>
            </div>
          )
        )}
        {toast && <div className="toast">{toast}</div>}
      </div>

      {toolDialog === "files" && <FileManagerModal s={s} onClose={() => { setToolDialog(null); s.focus(); }} />}
      {toolDialog === "terminal" && <TerminalModal s={s} onClose={() => { setToolDialog(null); s.focus(); }} />}
      {toolDialog === "portForward" && <PortForwardModal s={s} onClose={() => { setToolDialog(null); s.focus(); }} />}
      {toolDialog === "screenMode" && <ScreenModeModal s={s} onClose={() => { setToolDialog(null); s.focus(); }} />}
      {toolDialog === "unlockSecret" && api.unlockSecretHas && (
        <UnlockSecretModal
          code={s.code}
          hostTitle={title}
          isAndroid={s.hostPlatform === "android"}
          hasSecret={s.hasUnlockSecret}
          autoUnlock={s.autoUnlock}
          onToggleAutoUnlock={s.hostPlatform === "android" ? undefined : (on) => s.setAutoUnlock(on)}
          onSaved={() => {
            void s.refreshUnlockSecretState(true);
            setToast(t("unlock.savedToast"));
          }}
          onDeleted={() => {
            void s.refreshUnlockSecretState(true);
            setToast(t("unlock.deletedToast"));
          }}
          onClose={() => {
            setToolDialog(null);
            s.focus();
          }}
        />
      )}
    </div>
  );
}

/** 鼠标菜单：三种模式（点了马上生效，游戏模式马上锁定指针），画面里有光标时显不显示本机光标，怎么放开鼠标 */
function MouseMenu({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  const localCursor = useStore((st) => st.localCursor);
  const game = s.mouseMode === "game";
  return (
    <Dropdown onClose={onClose} className="mouse-menu">
      <div className="dd-title pop-title">{t("mouse.title")}</div>
      {MOUSE_MODES.map((m) => {
        const Icon = MOUSE_ICONS[m];
        return (
          <button
            key={m}
            className={`dd-item mode ${s.mouseMode === m ? "active" : ""}`}
            onClick={() => {
              // 在点击里换：游戏模式要马上锁定指针，浏览器只在用户操作里让锁定
              s.setMouseMode(m);
              onClose();
            }}
          >
            <Icon size={18} />
            <span>
              {t(`mouse.${m}`)}
              <span className="muted small block">{t(`mouse.${m}.hint`)}</span>
            </span>
          </button>
        );
      })}
      <div className="dd-sep" />
      <label className={`dd-item toggle ${game ? "disabled" : ""}`}>
        <span>
          {t("mouse.localCursor")}
          <span className="muted small block">{t(game ? "mouse.localCursor.game" : "mouse.localCursor.hint")}</span>
        </span>
        <input
          type="checkbox"
          className="switch"
          checked={localCursor}
          disabled={game}
          onChange={(e) => store.setLocalCursor(e.target.checked)}
        />
      </label>
      <label className="dd-item toggle">
        <span>
          {t("mouse.invertScroll")}
          <span className="muted small block">{t("mouse.invertScroll.hint")}</span>
        </span>
        <input
          type="checkbox"
          className="switch"
          checked={s.invertScroll}
          onChange={(e) => s.setInvertScroll(e.target.checked)}
        />
      </label>
      <div className="dd-sep" />
      <div className="dd-foot muted small">{t("mouse.footer")}</div>
    </Dropdown>
  );
}

/** 锁屏与远程电源菜单：整合锁屏自动/一键解锁、密码管理、断开自动锁屏及电源操作 */
function PowerMenu({
  s,
  live,
  onOpenUnlockModal,
  onClose,
}: {
  s: RemoteSession;
  live: boolean;
  onOpenUnlockModal: () => void;
  onClose: () => void;
}) {
  const [confirm, setConfirm] = useState<"reboot" | "shutdown" | null>(null);
  const run = (action: PowerAction) => {
    s.sendPower(action);
    onClose();
  };
  const supportsUnlock =
    Boolean(api.unlockSecretHas) && (s.hostPlatform === "windows" || s.hostPlatform === "mac");
  const isLocked =
    supportsUnlock && live && !s.viewOnly && Boolean(s.systemStatus?.locked) && !s.systemStatus?.uacPrompt;

  return (
    <Dropdown onClose={onClose} className="mouse-menu power-menu">
      <div className="dd-title pop-title">{t("power.title")}</div>
      {isLocked && (
        <>
          <div className={`power-unlock-card ${s.unlockLatched || s.unlockError ? "warn" : ""}`}>
            <div className="power-unlock-head">
              <IconLock size={14} />
              <span>{s.systemStatus?.sasRequired ? t("unlock.sasRequired") : t("unlock.lockedTitle")}</span>
            </div>
            <div className="power-unlock-actions">
              {s.systemStatus?.sasRequired ? (
                <button
                  className="primary-btn small"
                  onClick={() => {
                    s.sendCombo(["ControlLeft", "AltLeft", "Delete"]);
                    onClose();
                  }}
                >
                  {t("unlock.sendCad")}
                </button>
              ) : s.hasUnlockSecret ? (
                <button
                  className="primary-btn small"
                  disabled={s.unlockBusy || s.unlockLatched}
                  onClick={() => void s.triggerUnlock()}
                >
                  {s.unlockBusy ? <span className="spinner tiny" /> : <IconKey size={13} />}
                  {t(s.unlockBusy ? "unlock.filling" : "unlock.fillNow")}
                </button>
              ) : (
                <button className="primary-btn small" onClick={onOpenUnlockModal}>
                  <IconKey size={13} />
                  {t("unlock.saveHint")}
                </button>
              )}
              {s.hasUnlockSecret && (
                <button className="ghost-btn small" onClick={onOpenUnlockModal}>
                  {t(s.unlockLatched ? "unlock.update" : "unlock.manage")}
                </button>
              )}
            </div>
            {(() => {
              const banner = resolveUnlockBanner(s.unlockLatched, s.unlockError, t("unlock.latched"));
              return banner ? <div className="power-unlock-err">{banner}</div> : null;
            })()}
          </div>
          <div className="dd-sep" />
        </>
      )}
      <button className="dd-item" disabled={!live} onClick={() => run("lock")}>
        <span className="dd-main">
          <IconLock size={16} />
          <span>{t("power.lock")}</span>
        </span>
      </button>
      <button className="dd-item" disabled={!live} onClick={() => run("sleep")}>
        <span className="dd-main">
          <IconMoon size={16} />
          <span>{t("power.sleep")}</span>
        </span>
      </button>
      <div className="dd-sep" />
      {confirm === "reboot" ? (
        <div className="dd-row">
          <button
            className="dd-item"
            style={{ background: "var(--danger)", color: "#fff" }}
            disabled={!live}
            onClick={() => run("reboot")}
          >
            <span className="dd-main">
              <IconRefresh size={16} />
              <span>{t("power.confirmReboot")}</span>
            </span>
          </button>
          <button className="dd-icon" title={t("confirm.cancel")} onClick={() => setConfirm(null)}>
            <IconClose size={15} />
          </button>
        </div>
      ) : (
        <button className="dd-item" disabled={!live} onClick={() => setConfirm("reboot")}>
          <span className="dd-main">
            <IconRefresh size={16} />
            <span>{t("power.reboot")}</span>
          </span>
        </button>
      )}
      {confirm === "shutdown" ? (
        <div className="dd-row">
          <button
            className="dd-item"
            style={{ background: "var(--danger)", color: "#fff" }}
            disabled={!live}
            onClick={() => run("shutdown")}
          >
            <span className="dd-main">
              <IconPower size={16} />
              <span>{t("power.confirmShutdown")}</span>
            </span>
          </button>
          <button className="dd-icon" title={t("confirm.cancel")} onClick={() => setConfirm(null)}>
            <IconClose size={15} />
          </button>
        </div>
      ) : (
        <button className="dd-item" disabled={!live} onClick={() => setConfirm("shutdown")}>
          <span className="dd-main">
            <IconPower size={16} />
            <span>{t("power.shutdown")}</span>
          </span>
        </button>
      )}
      <div className="dd-sep" />
      <label className="dd-item toggle">
        <span>
          {t("power.lockOnDisconnect")}
          <span className="muted small block">{t("power.lockOnDisconnectHint")}</span>
        </span>
        <input
          type="checkbox"
          className="switch"
          checked={s.lockOnDisconnect}
          onChange={(e) => s.setLockOnDisconnect(e.target.checked)}
        />
      </label>
      {supportsUnlock && (
        <>
          <label className="dd-item toggle">
            <span>
              {t("unlock.autoConnectLabel")}
              <span className="muted small block">{t("unlock.autoConnectHint")}</span>
            </span>
            <input
              type="checkbox"
              className="switch"
              checked={s.autoUnlock}
              onChange={(e) => s.setAutoUnlock(e.target.checked)}
            />
          </label>
          <button className="dd-item" onClick={onOpenUnlockModal}>
            <span className="dd-main">
              <IconKey size={16} />
              <span>
                {t("unlock.menuTitle")}
                <span className="muted small block">
                  {t(s.hasUnlockSecret ? "unlock.menuHintSaved" : "unlock.menuHintUnset")}
                </span>
              </span>
            </span>
          </button>
        </>
      )}
    </Dropdown>
  );
}

function audioHint(s: RemoteSession): string {
  if (!s.audioEnabled) return t("audio.muted");
  if (s.audioError !== null) return t("notice.audioFailed", { detail: s.audioError });
  const st = s.audio.stats;
  return st ? t("audio.jitter", { ms: Math.round(st.targetMs) }) : t("audio.remote");
}

function hostMuteHint(s: RemoteSession): string {
  switch (s.hostMuteState) {
    case "on":
      return t("audio.muteHostOn");
    case "needsVirtualAudio":
      return t("audio.muteHostNeedsVirtual");
    case "failed":
      return t("audio.muteHostFailed", { detail: s.hostMuteDetail ?? "—" });
    default:
      return t("audio.muteHostOff");
  }
}

/** 麦克风打开了、但声音没发过去（本机采集不了，或者对方现在接不了） */
function micProblem(s: RemoteSession): boolean {
  return s.micError !== null || (s.micEnabled && s.micState !== "ready");
}

function macMicDriverNeedsWarning(s: RemoteSession): boolean {
  return (
    s.hostPlatform === "mac" &&
    (s.micDriverState === "outdated" ||
      s.micDriverState === "pending_reload" ||
      s.micDriverState === "not_installed" ||
      s.micState === "setupFailed")
  );
}

function macMicDriverView(s: RemoteSession): {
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
} | null {
  if (s.hostPlatform !== "mac" || s.micDriverState === null) return null;
  const title = t("mic.driverTitle");
  if (s.micDriverState === "ready") {
    return {
      state: "ready",
      title,
      badgeText: t("mic.driverBadgeReady"),
      badgeTone: "ready",
      note: null,
      errText: null,
      actionLabel: null,
      actionTitle: null,
      working: false,
      disabled: false,
    };
  }
  const state = s.micDriverState;
  const badgeText =
    state === "outdated"
      ? t("mic.driverBadgeOutdated")
      : state === "pending_reload"
        ? t("mic.driverBadgePending")
        : t("mic.driverBadgeNotInstalled");
  const badgeTone = state === "not_installed" ? "muted" : "warn";
  const note =
    state === "outdated"
      ? t("mic.driverOutdated")
      : state === "pending_reload"
        ? t("mic.driverPendingReload")
        : t("mic.driverNotInstalled");
  const errText =
    s.micDriverError && s.micState !== "setupFailed"
      ? s.micDriverError === "cancelled"
        ? t("mic.setupCancelledMac")
        : t("mic.setupFailedMac", { detail: s.micDriverError })
      : null;
  const canSetup = !s.viewOnly && (s.canInstallMicDriver || state === "pending_reload");
  const working = Boolean(s.micDriverBusy);
  const disabled = working || s.micState === "preparing";
  const idleActionLabel =
    state === "outdated"
      ? t("mic.driverUpgradeBtn")
      : state === "pending_reload"
        ? t("mic.driverReloadBtn")
        : t("mic.driverInstallBtn");
  return {
    state,
    title,
    badgeText,
    badgeTone,
    note,
    errText,
    actionLabel: canSetup ? (working ? t("mic.driverWorkingBtn") : idleActionLabel) : null,
    actionTitle: canSetup ? t("mic.driverPromptHint") : null,
    working,
    disabled,
  };
}

function privacyTitle(s: RemoteSession): string {
  switch (s.privacyState) {
    case "on":
      return t("session.privacyOn");
    case "failed":
      return t("session.privacyFailed", { detail: s.privacyDetail ?? "—" });
    default:
      return t("session.privacy");
  }
}

function privacyHint(s: RemoteSession): string {
  switch (s.privacyState) {
    case "on":
      return t("privacy.hintOn");
    case "failed":
      return t("privacy.hintFailed", { detail: s.privacyDetail ?? "—" });
    default:
      return t("privacy.hintOff");
  }
}

function micHint(s: RemoteSession): string {
  if (s.micError !== null) return t(`mic.local.${s.micError}` as const);
  const device = s.hostPlatform === "windows" ? "Steam Streaming Microphone" : "Airhand Microphone";
  switch (s.micState) {
    case "noDevice":
      return t("mic.noDevice");
    case "steamMissing":
      return t("mic.steamMissing");
    case "preparing":
      if (s.hostPlatform === "windows") return t("mic.preparingSteam");
      if (s.hostPlatform === "mac" && s.micDriverBusy) return t("mic.preparingDriverMac");
      return t("mic.preparing");
    case "setupFailed":
      if (s.hostPlatform === "mac") {
        return s.micDetail === "cancelled"
          ? t("mic.setupCancelledMac")
          : t("mic.setupFailedMac", { detail: s.micDetail ?? "—" });
      }
      return t("mic.setupFailed", { detail: s.micDetail ?? "—" });
    case "busy":
      return t("mic.busy");
    case "failed":
      return t("mic.failed", { device, detail: s.micDetail ?? "—" });
    default: {
      const autoSwitch =
        s.hostPlatform === "windows" || (s.hostPlatform === "mac" && s.micDriverState === "ready");
      const key = autoSwitch
        ? s.micLive
          ? "mic.liveAuto"
          : "mic.readyAuto"
        : s.micLive
          ? "mic.live"
          : "mic.ready";
      const hint = t(key, { device });
      if (s.hostPlatform !== "mac") return hint;
      const sep = /[。.!?！？]$/.test(hint) ? " " : "。";
      return `${hint}${sep}${t("mic.macPermission")}`;
    }
  }
}

/** Isolated mic popover content: subscribes to live audio levels only while mounted. */
function MicMenuContent({ session: s }: { session: RemoteSession }) {
  const [devices, setDevices] = useState<MicDevice[]>([]);
  const [level, setLevel] = useState(0);
  const [voiceActive, setVoiceActive] = useState(false);
  const [silentWarn, setSilentWarn] = useState(false);

  // Refresh local input device list on open, after permission grant, and on hot-plug.
  // Monotonic reqSeq prevents slower concurrent enumerations from overwriting newer results.
  useEffect(() => {
    let alive = true;
    let reqSeq = 0;
    const refresh = () => {
      const seq = ++reqSeq;
      void listMicDevices().then((list) => {
        if (alive && seq === reqSeq) setDevices(list);
      });
    };
    refresh();
    const md = navigator.mediaDevices;
    md?.addEventListener?.("devicechange", refresh);
    return () => {
      alive = false;
      md?.removeEventListener?.("devicechange", refresh);
    };
  }, [s.micLive]);

  // Subscribe to live PCM levels (~60ms cadence), decay stalled meters after 500ms, and flag
  // 3 seconds of consecutive silence or missing frames while live via MicLevelTracker.
  useEffect(() => {
    if (!s.micLive) {
      setLevel(0);
      setVoiceActive(false);
      setSilentWarn(false);
      return;
    }
    const tracker = new MicLevelTracker(performance.now());
    setVoiceActive(false);
    setSilentWarn(false);
    const apply = (st: { level: number; voiceActive: boolean; silentWarn: boolean }) => {
      setLevel(st.level);
      setVoiceActive(st.voiceActive);
      setSilentWarn(st.silentWarn);
    };
    const unsub = s.subscribeMicLevel((v) => apply(tracker.onLevel(v, performance.now())));
    const timer = window.setInterval(() => apply(tracker.onTick(performance.now())), 120);
    return () => {
      window.clearInterval(timer);
      unsub();
    };
  }, [s, s.micLive, s.micDeviceId, s.micActiveDeviceId]);

  const effectiveActiveId = s.micFallbackNotice ? "" : s.micDeviceId;
  const knownSelected = effectiveActiveId && devices.some((d) => d.deviceId === effectiveActiveId);
  const selectValue = knownSelected ? effectiveActiveId : "";
  const defaultOptionLabel =
    (!s.micDeviceId || s.micFallbackNotice) && s.micActiveLabel
      ? t("mic.defaultWithName", { name: s.micActiveLabel })
      : t("mic.defaultDevice");
  const preferredReplugged =
    s.micFallbackNotice && s.micDeviceId && devices.some((d) => d.deviceId === s.micDeviceId);
  const pct = Math.round(level * 100);
  const meterStatus = !s.micLive
    ? t("mic.levelStarting")
    : voiceActive
      ? t("mic.levelActive")
      : t("mic.levelQuiet");

  const driverView = macMicDriverView(s);

  return (
    <>
      <label className="dd-item toggle">
        <span>
          {t("mic.send")}
          <span className="muted small block">{micHint(s)}</span>
        </span>
        <input
          type="checkbox"
          className="switch"
          checked={s.micEnabled}
          onChange={(e) => s.setMicEnabled(e.target.checked)}
        />
      </label>
      {driverView !== null && (
        <>
          <div className="dd-sep" />
          <div className="mic-section mic-driver-section">
            <div className="mic-section-head">
              <span className="mic-label">{driverView.title}</span>
              <span className={`mic-driver-badge ${driverView.badgeTone}`}>{driverView.badgeText}</span>
            </div>
            {driverView.note && <div className="mic-driver-note">{driverView.note}</div>}
            {driverView.errText && <div className="mic-driver-err">{driverView.errText}</div>}
            {driverView.actionLabel && (
              <button
                type="button"
                className="chip-btn primary mic-driver-action-btn"
                title={driverView.actionTitle ?? undefined}
                disabled={driverView.disabled}
                onClick={() => s.setupRemoteMicDriver()}
              >
                {driverView.working && <span className="mic-driver-spinner" aria-hidden />}
                <span>{driverView.actionLabel}</span>
              </button>
            )}
          </div>
        </>
      )}
      <div className="dd-sep" />
      <div className="mic-section">
        <div className="mic-section-head">
          <span className="mic-label">{t("mic.inputDevice")}</span>
        </div>
        <select
          className="mic-select"
          aria-label={t("mic.inputDevice")}
          value={selectValue}
          onChange={(e) => s.setMicDeviceId(e.target.value)}
        >
          <option value="">{defaultOptionLabel}</option>
          {devices.map((d, idx) => (
            <option key={d.deviceId} value={d.deviceId}>
              {d.label || t("mic.unnamedDevice", { n: idx + 1 })}
            </option>
          ))}
        </select>
        {s.micFallbackNotice && (
          <div className="mic-note warn">
            <span>{t("mic.fallbackDefault")}</span>
            <div className="mic-note-actions">
              {preferredReplugged && (
                <button
                  type="button"
                  className="mic-note-btn"
                  onClick={() => s.setMicDeviceId(s.micDeviceId, true)}
                >
                  {t("mic.retryPreferred")}
                </button>
              )}
              <button
                type="button"
                className="mic-note-btn"
                onClick={() => s.setMicDeviceId("", true)}
              >
                {t("mic.keepDefault")}
              </button>
            </div>
          </div>
        )}
      </div>
      {s.micEnabled && (
        <div className="mic-section mic-meter-block">
          <div className="mic-section-head">
            <span className="mic-label">{t("mic.inputLevel")}</span>
            <span className={`mic-level-tag ${s.micLive && voiceActive ? "active" : ""}`}>
              {meterStatus}
            </span>
          </div>
          <div className="mic-meter-track" role="meter" aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct}>
            <div
              className={`mic-meter-fill ${level > 0.85 ? "hot" : ""}`}
              style={{ width: `${pct}%` }}
            />
          </div>
          {silentWarn && s.micLive && (
            <div className="mic-note warn">{t("mic.silentHint")}</div>
          )}
        </div>
      )}
    </>
  );
}

function syncHint(s: RemoteSession): string {
  if (!s.audioEnabled) return t("sync.needSound");
  const { skewMs, videoDelayMs, extraMs } = s.syncStats;
  if (skewMs === null) return t("sync.waiting");
  const skew = Math.round(skewMs);
  if (!s.avSync) return skew >= 0 ? t("sync.audioLate", { ms: skew }) : t("sync.videoLate", { ms: -skew });
  const before = skew >= 0 ? t("sync.wasAudioLate", { ms: skew }) : t("sync.wasVideoLate", { ms: -skew });
  if (extraMs > 0) return t("sync.audioDelayed", { ms: Math.round(extraMs), before });
  return t("sync.videoDelayed", { ms: Math.round(videoDelayMs), before });
}

/** 全屏时切换到其它连接（标签栏藏起来了），仍然保持全屏 */
function SessionSwitcher({ current, onClose }: { current: RemoteSession; onClose: () => void }) {
  const sessions = useStore((st) => st.sessions);
  return (
    <Dropdown onClose={onClose} className="left session-menu">
      {sessions.map((x) => (
        <SwitcherItem
          key={x.id}
          s={x}
          active={x === current}
          onPick={() => {
            onClose();
            store.setView(x.id);
          }}
        />
      ))}
    </Dropdown>
  );
}

function SwitcherItem({ s, active, onPick }: { s: RemoteSession; active: boolean; onPick: () => void }) {
  useSession(s);
  const title = useSessionTitle(s);
  return (
    <button className={`dd-item ${active ? "active" : ""}`} onClick={onPick}>
      <span className="dd-main">
        <span className={`dot ${s.state}`} />
        <span className="ellipsis">{title}</span>
      </span>
      <span className="muted small">{s.state === "live" ? fmtCode(s.code) : sessionStateText(s)}</span>
    </button>
  );
}

function Dropdown({ children, onClose, className = "" }: { children: ReactNode; onClose: () => void; className?: string }) {
  return (
    <Popover className={`dropdown ${className}`} onClose={onClose}>
      {children}
    </Popover>
  );
}

/** 显示方式：适应窗口 / 原始大小 / 本地放大，以及原始大小时的滚屏方式（见 scroll-style.ts） */
function ScaleMenu({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  const scrollStyle = useStore((st) => st.scrollStyle);
  const zoomed = s.scaleMode === "native" && s.zoom !== 1;
  return (
    <Dropdown onClose={onClose} className="scale-menu">
      {SCALE_MODES.map((m) => (
        <button
          key={m}
          className={`dd-item ${s.scaleMode === m && (m === "fit" || s.zoom === 1) ? "active" : ""}`}
          aria-pressed={s.scaleMode === m && (m === "fit" || s.zoom === 1)}
          onClick={() => {
            s.setScaleMode(m);
            onClose();
          }}
        >
          {t(`scale.${m}`)}
        </button>
      ))}
      <div className="dd-sep" />
      {ZOOM_LEVELS.map((zoom) => (
        <button
          key={zoom}
          className={`dd-item ${s.scaleMode === "native" && s.zoom === zoom ? "active" : ""}`}
          aria-pressed={s.scaleMode === "native" && s.zoom === zoom}
          onClick={() => {
            s.setScaleMode("native", zoom);
            onClose();
          }}
        >
          {t("scale.zoomPercent", { percent: zoom * 100 })}
        </button>
      ))}
      <div className="dd-sep" />
      <div className="dd-title pop-title">{t("scale.scrollStyle")}</div>
      {SCROLL_STYLES.map((m) => (
        <button
          key={m}
          className={`dd-item ${scrollStyle === m ? "active" : ""}`}
          disabled={zoomed}
          title={zoomed ? t("scale.zoomScrollbar") : undefined}
          onClick={() => {
            store.setScrollStyle(m);
            onClose();
          }}
        >
          {t(`scroll.${m}`)}
        </button>
      ))}
    </Dropdown>
  );
}
