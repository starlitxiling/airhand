import { useCallback, useEffect, useRef, useState } from "react";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { ConnectView } from "./components/ConnectView";
import { GridView } from "./components/GridView";
import { IconExpand } from "./components/Icons";
import { IpadReconnectOverlay, type IpadOverlayMode } from "./components/IpadReconnectOverlay";
import { Popouts } from "./components/PopoutView";
import { FlowCoordinator } from "./components/ScreenModeModal";
import { SessionView } from "./components/SessionView";
import { TitleBar } from "./components/TitleBar";
import { WebUnsupported, webUnsupported } from "./components/WebUnsupported";
import {
  allowClose,
  applyFullscreen,
  canWebFullscreen,
  closeTab,
  isWebFullscreen,
  loadDevices,
  openSession,
  reopenLast,
} from "./lib/actions";
import { api } from "./lib/api";
import {
  exitIpadMode,
  fetchIpadLaunch,
  getIpadToken,
  getLegacyIpadLaunchParams,
  IpadDisplaySizeSync,
  isIpadMode,
  isStandaloneDisplayMode,
  pairIpadPin,
  resolveImmersiveOnFullscreenChange,
  setIpadToken,
  shouldShowIpadFullscreenPill,
  type IpadLaunchParams,
} from "./lib/ipad-launch";
import { bestCodec, supportedChroma444, supportedDecoders } from "./lib/codec";
import { presetSettings } from "./lib/presets";
import { setLang, t, useLang } from "./lib/i18n";
import { markPlatform } from "./lib/platform";
import type { RemoteSession } from "./lib/session";
import { store, useSession, useStore } from "./lib/store";
import { watchVisibility } from "./lib/visibility";

markPlatform();

export function App() {
  // 语言切换时整个界面重新渲染
  useLang();
  // 网页版：不是安全页面（HTTPS / localhost）或浏览器太旧，没有视频解码可用
  const unsupported = webUnsupported();
  return unsupported ? <WebUnsupported reason={unsupported} /> : <Console />;
}

/**
 * 标签页的快捷键（桌面版；网页版里浏览器自己要用这些键）。
 * 正在看一台连着的电脑时一律不处理：键盘归对方（远程画面有焦点时按键根本到不了这里）。
 */
function shortcut(e: KeyboardEvent): boolean {
  if (api.kind !== "desktop" || !e.ctrlKey || e.altKey || e.metaKey) return false;
  const st = store.get();
  if (st.confirm || st.sessions.find((s) => s.id === st.view)?.state === "live") return false;
  const key = e.key.toLowerCase();
  if (e.key === "Tab" || e.key === "PageDown" || e.key === "PageUp") {
    store.cycle(e.shiftKey || e.key === "PageUp" ? -1 : 1);
  } else if (key === "t") {
    if (e.shiftKey) reopenLast();
    else store.newTab();
  } else if (key === "w" && !e.shiftKey) {
    closeTab(st.view);
  } else if (/^Digit[1-9]$/.test(e.code) && !e.shiftKey) {
    store.selectTab(Number(e.code.slice(5)));
  } else {
    return false;
  }
  return true;
}

function Console() {
  const view = useStore((s) => s.view);
  const sessions = useStore((s) => s.sessions);
  const immersive = useStore((s) => s.immersive);

  useEffect(() => {
    const unVisibility = watchVisibility(document, store.setConsoleHidden, api.frame?.visibilityWindow());
    const unLang = api.onLangChanged(setLang);
    void api.appInfo().then((info) => {
      store.setApp(info);
      setLang(info.lang);
    });
    void api.serverStatus().then(store.setServer);
    void loadDevices();
    void supportedDecoders().then(store.setDecoders);
    void supportedChroma444().then(store.setChroma444Decoder);
    const unStatus = api.onServerStatus(store.setServer);
    const unOnline = api.onHostOnline(store.hostOnline);
    // 关闭窗口（标题栏的关闭按钮、任务栏、Alt+F4、macOS 的红灯）：有会话时先确认
    const unClose = api.frame?.onCloseRequested(allowClose);
    const onKey = (e: KeyboardEvent) => {
      // 屏蔽 WebView 自带的刷新/查找/打印等快捷键，避免误触
      if (e.key === "F5" || ((e.ctrlKey || e.metaKey) && ["r", "p", "f", "g", "j", "u"].includes(e.key.toLowerCase()))) {
        e.preventDefault();
      } else if (shortcut(e)) {
        e.preventDefault();
      }
    };
    window.addEventListener("keydown", onKey);
    const noMenu = (e: MouseEvent) => {
      if (!(e.target instanceof HTMLInputElement)) e.preventDefault();
    };
    window.addEventListener("contextmenu", noMenu);
    // 网页版：关闭或刷新标签页会断开所有会话，先让浏览器确认一下
    const confirmLeave = (e: BeforeUnloadEvent) => {
      if (api.kind === "web" && store.get().sessions.length > 0) e.preventDefault();
    };
    window.addEventListener("beforeunload", confirmLeave);
    // Sync fullscreen state across standard and Safari WebKit fullscreen events.
    const exitImmersive = () => {
      if (store.get().immersive) store.setImmersive(false);
    };
    const onFullscreenChange = () => {
      const fs = isWebFullscreen();
      setWebFullscreen(fs);
      const curImmersive = store.get().immersive;
      const nextImmersive = resolveImmersiveOnFullscreenChange(fs, isIpadMode(), curImmersive);
      if (nextImmersive !== curImmersive) store.setImmersive(nextImmersive);
    };
    document.addEventListener("fullscreenchange", onFullscreenChange);
    document.addEventListener("webkitfullscreenchange", onFullscreenChange);
    const unWinFs = api.onWindowFullscreenExit(exitImmersive);
    return () => {
      unVisibility();
      unStatus();
      unOnline();
      unLang();
      unClose?.();
      unWinFs();
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("contextmenu", noMenu);
      window.removeEventListener("beforeunload", confirmLeave);
      document.removeEventListener("fullscreenchange", onFullscreenChange);
      document.removeEventListener("webkitfullscreenchange", onFullscreenChange);
    };
  }, []);

  // iPad / 平板 Safari 无线扩展副屏零重扫引导、自动重连与重连后自动重挂虚拟扩展屏（M8 + N1 + N3）
  const [ipadActive, setIpadActive] = useState(() => api.kind === "web" && isIpadMode());
  const [webFullscreen, setWebFullscreen] = useState(() => isWebFullscreen());
  const [ipadFsDismissed, setIpadFsDismissed] = useState(false);
  const [ipadOverlayMode, setIpadOverlayMode] = useState<IpadOverlayMode>("connecting");
  const [ipadBusy, setIpadBusy] = useState(false);
  const [ipadError, setIpadError] = useState<string | null>(null);
  const [ipadHostName, setIpadHostName] = useState<string | null>(null);
  const ipadExtendRef = useRef(true);
  const ipadConnectingRef = useRef(false);
  const ipadSizeSyncRef = useRef(new IpadDisplaySizeSync());
  const ipadMountInFlight = useRef(new WeakSet<RemoteSession>());

  const readIpadViewport = () => ({
    w: Math.max(640, Math.round(window.innerWidth) & ~1),
    h: Math.max(480, Math.round(window.innerHeight) & ~1),
  });

  const mountIpadVirtualDisplay = useCallback(async (sess: RemoteSession, extendDisplay: boolean) => {
    if (!extendDisplay || ipadMountInFlight.current.has(sess)) return;
    ipadMountInFlight.current.add(sess);
    try {
      const deadline = performance.now() + 8000;
      while (performance.now() < deadline) {
        if (sess.state === "closed") {
          ipadSizeSyncRef.current.clear(sess.id);
          return;
        }
        if (sess.state === "live" && sess.virtualDisplay && sess.virtualDisplay.state !== "unsupported") {
          const initial = readIpadViewport();
          const hiDpi =
            sess.virtualDisplay.width > 0 ? sess.virtualDisplay.hiDpi : window.devicePixelRatio >= 1.5;
          ipadSizeSyncRef.current.beginSession(sess.id, initial);
          sess.configureVirtualDisplay(true, initial.w, initial.h, hiDpi, 60);
          const vdDeadline = performance.now() + 7000;
          while (performance.now() < vdDeadline) {
            await new Promise((r) => setTimeout(r, 80));
            if (sess.state !== "live") {
              ipadSizeSyncRef.current.clear(sess.id);
              return;
            }
            if (sess.virtualDisplay?.state === "active" && sess.virtualDisplay.displayIndex !== null) {
              sess.selectDisplay(sess.virtualDisplay.displayIndex);
              // Single-sender handoff: flush any fullscreen/rotation change observed during cold
              // mount against the initial Active receipt, then unlock post-mount debounce syncs.
              const reported =
                sess.virtualDisplay.width > 0 && sess.virtualDisplay.height > 0
                  ? { w: sess.virtualDisplay.width, h: sess.virtualDisplay.height }
                  : null;
              const due = ipadSizeSyncRef.current.finishMount(
                sess.id,
                reported,
                readIpadViewport(),
              );
              if (due) {
                const hiDpi =
                  sess.virtualDisplay && sess.virtualDisplay.width > 0
                    ? sess.virtualDisplay.hiDpi
                    : window.devicePixelRatio >= 1.5;
                sess.configureVirtualDisplay(true, due.w, due.h, hiDpi, 60);
              }
              return;
            }
            if (sess.virtualDisplay?.state === "failed") {
              ipadSizeSyncRef.current.clear(sess.id);
              return;
            }
          }
          ipadSizeSyncRef.current.clear(sess.id);
          return;
        }
        await new Promise((r) => setTimeout(r, 120));
      }
    } finally {
      ipadMountInFlight.current.delete(sess);
    }
  }, []);

  const connectIpadSession = useCallback(async () => {
    if (api.kind !== "web" || !ipadActive || ipadConnectingRef.current) return;
    const token = getIpadToken();
    const legacy = getLegacyIpadLaunchParams();
    if (!token && !legacy) {
      setIpadOverlayMode("needs_pin");
      setIpadBusy(false);
      return;
    }

    ipadConnectingRef.current = true;
    setIpadBusy(true);
    setIpadError(null);
    setIpadOverlayMode("connecting");

    try {
      let launch: IpadLaunchParams | null = null;
      if (token) {
        const res = await fetchIpadLaunch(token);
        if (res.ok) {
          launch = res.launch;
        } else if (res.reason === "unauthorized") {
          setIpadToken(null);
          for (const existing of [...store.get().sessions]) {
            if (existing.state !== "live") {
              closeTab(existing.id);
            }
          }
          setIpadOverlayMode("needs_pin");
          setIpadError(t("ipad.pinTokenExpired"));
          return;
        } else if (res.reason === "not_ready") {
          setIpadOverlayMode("not_ready");
          return;
        } else if (legacy) {
          launch = legacy;
        } else {
          setIpadOverlayMode("disconnected");
          return;
        }
      } else if (legacy) {
        launch = legacy;
      }

      if (!launch) {
        setIpadOverlayMode("disconnected");
        return;
      }

      setIpadHostName(launch.name || launch.code);
      ipadExtendRef.current = launch.extendDisplay;

      // 清理已断开的旧会话标签，避免每次重连堆叠重复标签
      for (const existing of [...store.get().sessions]) {
        if (existing.state !== "live") {
          closeTab(existing.id);
        }
      }

      // M3：唤醒可能处于 403/断网退避中的 WebSocket 通道，避免 openSession 首帧被 consoleLost 拒绝
      api.reconnectConsole?.(false);

      const decs = await supportedDecoders();
      const codec = bestCodec(decs);
      await openSession(launch.code, presetSettings("balanced", codec), {
        pairing: launch.pairing,
        hostKey: launch.hostKey,
        resume: launch.resume,
        name: launch.name,
      });
      store.setImmersive(true);

      const sess = store.get().sessions.find((x) => x.code === launch.code);
      if (!sess) {
        setIpadOverlayMode("disconnected");
        return;
      }
      const ext = launch.extendDisplay;
      // S6：串联保留 openSession 注册的 onConnected（如 rememberSession 刷新 ResumeToken），避免被覆盖
      const prevOnConnected = sess.onConnected;
      sess.onConnected = (connected) => {
        prevOnConnected?.(connected);
        store.setImmersive(true);
        void mountIpadVirtualDisplay(connected, ext);
      };
      if (sess.state === "live") {
        void mountIpadVirtualDisplay(sess, ext);
      }
    } catch {
      setIpadOverlayMode("disconnected");
    } finally {
      ipadConnectingRef.current = false;
      setIpadBusy(false);
    }
  }, [ipadActive, mountIpadVirtualDisplay]);

  const ipadLaunched = useRef(false);
  useEffect(() => {
    if (!ipadActive || ipadLaunched.current) return;
    ipadLaunched.current = true;
    void connectIpadSession();
  }, [ipadActive, connectIpadSession]);

  // Sync virtual display resolution on iPad rotation, resize, or Safari fullscreen entry/exit.
  useEffect(() => {
    if (!ipadActive) return;
    let timer: number | undefined;
    const scheduleSync = (forceExact: boolean) => {
      const st = store.get();
      const cur = st.sessions.find((s) => s.id === st.view);
      if (cur && cur.state === "live" && ipadExtendRef.current) {
        ipadSizeSyncRef.current.noteViewport(cur.id, readIpadViewport(), forceExact);
      }
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        const latest = store.get();
        const sess = latest.sessions.find((s) => s.id === latest.view);
        if (!sess || sess.state !== "live" || !ipadExtendRef.current) return;
        const isActive = sess.virtualDisplay?.state === "active";
        // Re-record latest dimensions right before flushing while preserving accumulated forceExact.
        ipadSizeSyncRef.current.noteViewport(sess.id, readIpadViewport(), false);
        const due = ipadSizeSyncRef.current.takeDueSync(sess.id, isActive);
        if (!due) return;
        const hiDpi =
          sess.virtualDisplay && sess.virtualDisplay.width > 0
            ? sess.virtualDisplay.hiDpi
            : window.devicePixelRatio >= 1.5;
        sess.configureVirtualDisplay(true, due.w, due.h, hiDpi, 60);
      }, forceExact ? 160 : 500);
    };
    const onResize = () => scheduleSync(false);
    const onFsSync = () => scheduleSync(true);
    window.addEventListener("resize", onResize);
    window.addEventListener("orientationchange", onResize);
    document.addEventListener("fullscreenchange", onFsSync);
    document.addEventListener("webkitfullscreenchange", onFsSync);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("resize", onResize);
      window.removeEventListener("orientationchange", onResize);
      document.removeEventListener("fullscreenchange", onFsSync);
      document.removeEventListener("webkitfullscreenchange", onFsSync);
    };
  }, [ipadActive]);

  // 退出沉浸模式（包括关掉了全屏中的会话、切到了别的页面）时，窗口也退出全屏
  const wasImmersive = useRef(immersive);
  useEffect(() => {
    if (wasImmersive.current && !immersive) void applyFullscreen(false);
    wasImmersive.current = immersive;
  }, [immersive]);

  const active = sessions.find((s) => s.id === view);
  useSession(active);

  const showIpadOverlay = ipadActive && (!active || active.state !== "live");
  const showIpadFsPill = shouldShowIpadFullscreenPill({
    ipadActive,
    sessionLive: active?.state === "live",
    standalone: isStandaloneDisplayMode(),
    canFullscreen: canWebFullscreen(),
    inFullscreen: webFullscreen,
    dismissed: ipadFsDismissed,
  });
  const effectiveIpadOverlayMode: IpadOverlayMode =
    ipadOverlayMode === "needs_pin" || ipadOverlayMode === "not_ready"
      ? ipadOverlayMode
      : active?.state === "connecting" || ipadBusy
        ? "connecting"
        : "disconnected";

  return (
    <div className={`app ${immersive ? "immersive" : ""}`}>
      <FlowCoordinator />
      {!immersive && <TitleBar />}
      <main className="main">
        {view === "grid" && sessions.length > 0 ? (
          <GridView />
        ) : active ? (
          <SessionView key={active.id} s={active} />
        ) : (
          <ConnectView />
        )}
      </main>
      {showIpadFsPill && (
        <div className="ipad-fs-pill" role="region" aria-label={t("ipad.fullscreenTap")}>
          <button
            type="button"
            className="ipad-fs-pill-btn"
            onClick={() => {
              store.setImmersive(true);
              void applyFullscreen(true);
            }}
          >
            <IconExpand size={14} />
            <span>{t("ipad.fullscreenTap")}</span>
          </button>
          <button
            type="button"
            className="ipad-fs-pill-close"
            aria-label={t("session.close")}
            onClick={() => setIpadFsDismissed(true)}
          >
            ×
          </button>
        </div>
      )}
      {showIpadOverlay && (
        <IpadReconnectOverlay
          mode={effectiveIpadOverlayMode}
          hostName={active?.hostName || ipadHostName}
          busy={ipadBusy || active?.state === "connecting"}
          errorText={ipadError}
          onReconnect={() => void connectIpadSession()}
          onSubmitPin={async (pin) => {
            setIpadError(null);
            const res = await pairIpadPin(pin);
            if (res.ok) {
              api.reconnectConsole?.(true);
              setIpadOverlayMode("connecting");
              void connectIpadSession();
            } else {
              const key =
                res.error === "pairing_closed"
                  ? "ipad.pinClosed"
                  : res.error === "pin_rotated"
                    ? "ipad.pinRotated"
                    : res.error === "offline"
                      ? "ipad.reconnectDisconnected"
                      : "ipad.pinInvalid";
              setIpadError(t(key));
            }
          }}
          onExitIpadMode={() => {
            exitIpadMode();
            for (const existing of [...store.get().sessions]) {
              if (existing.state !== "live") {
                closeTab(existing.id);
              }
            }
            setIpadActive(false);
            store.setImmersive(false);
          }}
        />
      )}
      <ConfirmDialog />
      {/* 放在单独窗口里的显示器：界面渲染到那些窗口里（portal） */}
      <Popouts />
    </div>
  );
}
