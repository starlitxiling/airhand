import { useCallback, useEffect, useRef, useState } from "react";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { ConnectView } from "./components/ConnectView";
import { GridView } from "./components/GridView";
import { IconExpand } from "./components/Icons";
import { IpadReconnectOverlay, type IpadOverlayMode } from "./components/IpadReconnectOverlay";
import { Popouts } from "./components/PopoutView";
import { PrivacyWallpaperModal } from "./components/PrivacyWallpaperModal";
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
import { api, type VirtualDisplayReply } from "./lib/api";
import {
  bootstrapIpadMode,
  checkWebBuildUpdate,
  detectIpadRefreshHz,
  doesActiveVirtualDisplayMatchViewport,
  enterIpadMode,
  exitIpadMode,
  fetchIpadLaunch,
  getBootWebBuildId,
  getIpadToken,
  getLegacyIpadLaunchParams,
  IpadDisplaySizeSync,
  IpadMountGuard,
  IpadSessionExtendTracker,
  IpadVirtualDisplayAutoSelect,
  isIpadExtendableSession,
  isIpadMode,
  isIpadModeExited,
  isIpadWebClient,
  isStandaloneDisplayMode,
  isWebBuildReloading,
  loadIpadHosts,
  pairIpadPin,
  reconcileIpadVirtualDisplayQuality,
  removeIpadHost,
  resolveImmersiveOnFullscreenChange,
  resolveIpadConnectQuality,
  resolveIpadVirtualDisplayHiDpi,
  setIpadToken,
  shouldShowIpadFullscreenPill,
  shouldStartIpadVirtualDisplayMount,
  upsertIpadHost,
  type IpadHostEntry,
  type IpadLaunchParams,
} from "./lib/ipad-launch";
import { bestCodec, supportedChroma444, supportedDecoders } from "./lib/codec";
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
  const privacyGallery = useStore((s) => s.privacyGallery);
  const privacyModalOpen = useStore((s) => s.privacyModalOpen);

  useEffect(() => {
    if (api.kind === "web") {
      getBootWebBuildId();
      void checkWebBuildUpdate();
    }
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
    let prevServerState = store.get().server.state;
    const unStatus = api.onServerStatus((next) => {
      const becameConnected = next.state === "connected" && prevServerState !== "connected";
      prevServerState = next.state;
      store.setServer(next);
      if (api.kind === "web" && becameConnected) {
        void checkWebBuildUpdate({ force: true });
      }
    });
    const unOnline = api.onHostOnline(store.hostOnline);
    const unPrivacyModal = api.onOpenPrivacyWallpaperModal(() => store.setPrivacyModalOpen(true));
    if (api.kind === "desktop") {
      void api
        .getPrivacyWallpapers()
        .then(store.setPrivacyGallery)
        .catch((err) => console.warn("[privacy-wallpaper] preload failed:", err));
    }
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
    // 网页版：关闭或刷新标签页会断开所有会话，先让浏览器确认一下（服务端升级触发的自动热刷新除外）
    const confirmLeave = (e: BeforeUnloadEvent) => {
      if (api.kind === "web" && !isWebBuildReloading() && store.get().sessions.length > 0) {
        e.preventDefault();
      }
    };
    window.addEventListener("beforeunload", confirmLeave);
    const onWebWake = () => {
      if (api.kind === "web" && document.visibilityState === "visible") {
        void checkWebBuildUpdate();
      }
    };
    const onPageShow = (e: PageTransitionEvent) => {
      if (api.kind === "web" && e.persisted) {
        void checkWebBuildUpdate({ force: true });
      }
    };
    document.addEventListener("visibilitychange", onWebWake);
    window.addEventListener("pageshow", onPageShow);
    // Sync fullscreen state across standard and Safari WebKit fullscreen events.
    const onFullscreenChange = () => {
      const fs = isWebFullscreen();
      setWebFullscreen(fs);
      const curImmersive = store.get().immersive;
      const nextImmersive = resolveImmersiveOnFullscreenChange(fs, isIpadMode(), curImmersive);
      if (nextImmersive !== curImmersive) store.setImmersive(nextImmersive);
    };
    document.addEventListener("fullscreenchange", onFullscreenChange);
    document.addEventListener("webkitfullscreenchange", onFullscreenChange);
    const unWinFs = api.onWindowFullscreenChange((on) => {
      const { view, immersive, sessions } = store.get();
      if (on === immersive || (on && !sessions.some((s) => s.id === view))) return;
      store.setImmersive(on);
    });
    return () => {
      unVisibility();
      unStatus();
      unOnline();
      unPrivacyModal();
      unLang();
      unClose?.();
      unWinFs();
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("contextmenu", noMenu);
      window.removeEventListener("beforeunload", confirmLeave);
      document.removeEventListener("visibilitychange", onWebWake);
      window.removeEventListener("pageshow", onPageShow);
      document.removeEventListener("fullscreenchange", onFullscreenChange);
      document.removeEventListener("webkitfullscreenchange", onFullscreenChange);
    };
  }, []);

  // iPad / 平板 Safari 无线扩展副屏零重扫引导、自动重连与重连后自动重挂虚拟扩展屏（M8 + N1 + N3）。
  // `ipadActive` 仅用于 `:18443` 专属配对/PIN 副屏模式；普通 `airhand-web` 在 iPad 上保持标准 `ConnectView` 首页，
  // 并通过 `ipadDisplayActive` 在连接桌面会话时默认自动挂载虚拟扩展副屏。
  const [ipadActive, setIpadActive] = useState(() => api.kind === "web" && bootstrapIpadMode());
  const [ipadWebClient] = useState(() => api.kind === "web" && isIpadWebClient());
  const ipadDisplayActive = ipadActive || ipadWebClient;
  const ipadActiveRef = useRef(ipadActive);
  ipadActiveRef.current = ipadActive;
  const [webFullscreen, setWebFullscreen] = useState(() => isWebFullscreen());
  const [ipadFsDismissed, setIpadFsDismissed] = useState(false);
  const [ipadOverlayMode, setIpadOverlayMode] = useState<IpadOverlayMode>("connecting");
  const [ipadBusy, setIpadBusy] = useState(false);
  const [ipadError, setIpadError] = useState<string | null>(null);
  const [ipadHostName, setIpadHostName] = useState<string | null>(null);
  const [ipadHosts, setIpadHosts] = useState<IpadHostEntry[]>(() => (api.kind === "web" ? loadIpadHosts() : []));
  const [ipadActiveToken, setIpadActiveToken] = useState<string | null>(() => (api.kind === "web" ? getIpadToken() : null));
  const ipadExtendRef = useRef(true);
  const ipadConnectingRef = useRef(false);
  const ipadSizeSyncRef = useRef(new IpadDisplaySizeSync());
  const ipadAutoSelectRef = useRef(new IpadVirtualDisplayAutoSelect<RemoteSession>());
  const ipadMountGuardRef = useRef(new IpadMountGuard<RemoteSession>());
  const ipadRefreshHzRef = useRef<number>(60);
  const ipadRefreshDetectRef = useRef<Promise<number> | null>(null);
  const ipadAutoUpgradedFpsRef = useRef(new WeakSet<RemoteSession>());
  const ipadReconciledVdRef = useRef(new WeakMap<RemoteSession, VirtualDisplayReply>());
  const ipadSessionTrackerRef = useRef<IpadSessionExtendTracker<RemoteSession> | null>(null);

  const getIpadRefreshHz = useCallback((): Promise<number> => {
    if (!ipadRefreshDetectRef.current) {
      ipadRefreshDetectRef.current = detectIpadRefreshHz().then((hz) => {
        ipadRefreshHzRef.current = hz;
        return hz;
      });
    }
    return ipadRefreshDetectRef.current;
  }, []);

  const readIpadViewport = () => ({
    w: Math.max(640, Math.round(window.innerWidth) & ~1),
    h: Math.max(480, Math.round(window.innerHeight) & ~1),
  });

  const mountIpadVirtualDisplay = useCallback(
    async (sess: RemoteSession, extendDisplay: boolean, force = false) => {
      const guard = ipadMountGuardRef.current;
      const tracker = ipadSessionTrackerRef.current;
      if (!extendDisplay) {
        guard.cancel(sess);
        ipadSizeSyncRef.current.clear(sess.id);
        return;
      }
      const myGen = guard.begin(sess, sess.sid, force);
      if (myGen === null) return;
      const isSuperseded = () => !guard.isCurrent(sess, myGen);
      try {
        const refreshHz = await getIpadRefreshHz();
        if (isSuperseded()) return;
        const deadline = performance.now() + 15000;
        while (performance.now() < deadline) {
          if (isSuperseded()) return;
          if (sess.state === "closed") {
            ipadSizeSyncRef.current.clear(sess.id);
            return;
          }
          if (sess.sid === null) {
            guard.setSid(sess, myGen, null);
          }
          if (sess.state === "live" && sess.sid !== null && sess.virtualDisplay) {
            if ((tracker && !tracker.isExtendEnabled(sess)) || sess.virtualDisplay.state === "unsupported") {
              ipadSizeSyncRef.current.clear(sess.id);
              return;
            }
            const initial = readIpadViewport();
            const prevVd = sess.virtualDisplay;
            // If the virtual display is already active at the current viewport size (e.g. dup
            // reuse of an already-live session, including Windows DPI-scaled physical replies),
            // just ensure we are viewing it and keep `lastSent` recorded in logical pixels.
            if (
              prevVd.state === "active" &&
              prevVd.displayIndex !== null &&
              Boolean(sess.displays[prevVd.displayIndex]) &&
              doesActiveVirtualDisplayMatchViewport(
                prevVd,
                initial,
                sess.hostPlatform,
                ipadSizeSyncRef.current.getLastSent(sess.id),
              )
            ) {
              if (!tracker || tracker.shouldFollow(sess)) {
                const targetIdx = prevVd.displayIndex;
                if (tracker) tracker.runProgrammatic(sess, () => sess.selectDisplay(targetIdx));
                else sess.selectDisplay(targetIdx);
              }
              ipadSizeSyncRef.current.beginSession(sess.id, initial);
              ipadSizeSyncRef.current.finishMount(
                sess.id,
                { w: prevVd.width, h: prevVd.height, hiDpi: prevVd.hiDpi },
                initial,
                sess.hostPlatform,
              );
              return;
            }
            const hiDpi = resolveIpadVirtualDisplayHiDpi(prevVd, window.devicePixelRatio);
            guard.setSid(sess, myGen, sess.sid);
            ipadSizeSyncRef.current.beginSession(sess.id, initial);
            if (tracker) {
              tracker.runProgrammatic(sess, () => {
                sess.configureVirtualDisplay(true, initial.w, initial.h, hiDpi, refreshHz);
              });
            } else {
              sess.configureVirtualDisplay(true, initial.w, initial.h, hiDpi, refreshHz);
            }
            const vdDeadline = ipadSizeSyncRef.current.mountDeadline(performance.now(), sess.hostPlatform);
            while (performance.now() < vdDeadline) {
              await new Promise((r) => setTimeout(r, 80));
              if (isSuperseded()) return;
              if (sess.state !== "live") {
                ipadSizeSyncRef.current.clear(sess.id);
                return;
              }
              const curVd = sess.virtualDisplay;
              if (
                curVd !== prevVd &&
                curVd?.state === "active" &&
                curVd.displayIndex !== null &&
                Boolean(sess.displays[curVd.displayIndex])
              ) {
                if (!tracker || tracker.shouldFollow(sess)) {
                  const targetIdx = curVd.displayIndex;
                  if (tracker) tracker.runProgrammatic(sess, () => sess.selectDisplay(targetIdx));
                  else sess.selectDisplay(targetIdx);
                }
                // Single-sender handoff: flush any fullscreen/rotation change observed during cold
                // mount against the initial Active receipt, then unlock post-mount debounce syncs.
                // Pass `hiDpi` and `hostPlatform` so Windows DPI-scaled physical dimensions keep
                // `lastSent` at logical `initial` without triggering a redundant 2nd configure.
                const reported =
                  curVd.width > 0 && curVd.height > 0
                    ? { w: curVd.width, h: curVd.height, hiDpi: curVd.hiDpi }
                    : null;
                const due = ipadSizeSyncRef.current.finishMount(
                  sess.id,
                  reported,
                  readIpadViewport(),
                  sess.hostPlatform,
                );
                if (due && (!tracker || tracker.isExtendEnabled(sess))) {
                  const followHiDpi = resolveIpadVirtualDisplayHiDpi(curVd, window.devicePixelRatio);
                  if (tracker) {
                    tracker.runProgrammatic(sess, () => {
                      sess.configureVirtualDisplay(true, due.w, due.h, followHiDpi, refreshHz);
                    });
                  } else {
                    sess.configureVirtualDisplay(true, due.w, due.h, followHiDpi, refreshHz);
                  }
                }
                return;
              }
              if (curVd !== prevVd && curVd?.state === "failed") {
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
        guard.finish(sess, myGen);
      }
    },
    [getIpadRefreshHz],
  );

  const syncSessionViewportNow = useCallback((sess: RemoteSession) => {
    const tracker = ipadSessionTrackerRef.current;
    if (
      sess.state !== "live" ||
      !isIpadExtendableSession(sess) ||
      (tracker && !tracker.shouldSyncViewport(sess))
    ) {
      return;
    }
    const vd = sess.virtualDisplay;
    if (!vd || vd.state !== "active") return;
    const viewport = readIpadViewport();
    if (
      doesActiveVirtualDisplayMatchViewport(
        vd,
        viewport,
        sess.hostPlatform,
        ipadSizeSyncRef.current.getLastSent(sess.id),
      )
    ) {
      return;
    }
    ipadSizeSyncRef.current.noteViewport(sess.id, viewport, true);
    const due = ipadSizeSyncRef.current.takeDueSync(sess.id, true);
    if (!due) return;
    const hiDpi = resolveIpadVirtualDisplayHiDpi(vd, window.devicePixelRatio);
    if (tracker) {
      tracker.runProgrammatic(sess, () => {
        sess.configureVirtualDisplay(true, due.w, due.h, hiDpi, ipadRefreshHzRef.current);
      });
    } else {
      sess.configureVirtualDisplay(true, due.w, due.h, hiDpi, ipadRefreshHzRef.current);
    }
  }, []);

  const mountIpadRef = useRef(mountIpadVirtualDisplay);
  mountIpadRef.current = mountIpadVirtualDisplay;
  const syncViewportNowRef = useRef(syncSessionViewportNow);
  syncViewportNowRef.current = syncSessionViewportNow;

  if (!ipadSessionTrackerRef.current) {
    ipadSessionTrackerRef.current = new IpadSessionExtendTracker<RemoteSession>({
      onSessionConnected: () => {
        if (ipadActiveRef.current) {
          store.setImmersive(true);
        }
      },
      onMountRequested: (sess, force) => {
        void mountIpadRef.current(sess, true, force);
      },
      onUserDisabled: (sess) => {
        ipadMountGuardRef.current.cancel(sess);
        ipadSizeSyncRef.current.clear(sess.id);
        ipadAutoSelectRef.current.clear(sess);
      },
      onUserEnabled: (sess, width, height) => {
        ipadMountGuardRef.current.cancel(sess);
        const vp = width > 0 && height > 0 ? { w: width, h: height } : readIpadViewport();
        ipadSizeSyncRef.current.recordConfigured(sess.id, vp);
      },
      onStopFollowing: (sess) => {
        ipadAutoSelectRef.current.clear(sess);
      },
      onResumeFollowing: (sess) => {
        syncViewportNowRef.current(sess);
      },
    });
  }

  const connectIpadSession = useCallback(async (targetHost?: IpadHostEntry) => {
    if (api.kind !== "web" || !ipadActive || ipadConnectingRef.current) return;
    const token = targetHost?.token ?? getIpadToken();
    const legacy = targetHost ? null : getLegacyIpadLaunchParams();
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
        } else if (targetHost && targetHost.code.length === 6) {
          // Cross-host switch: fall back to saved host credentials without clearing its token.
          launch = {
            code: targetHost.code,
            name: targetHost.name || targetHost.code,
            pairing: null,
            hostKey: targetHost.hostKey ?? null,
            resume: targetHost.resume ?? null,
            extendDisplay: ipadExtendRef.current,
          };
        } else if (res.reason === "unauthorized") {
          setIpadToken(null);
          setIpadActiveToken(null);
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
      if (token) {
        setIpadToken(token);
        setIpadActiveToken(token);
        setIpadHosts(
          upsertIpadHost({
            code: launch.code,
            name: launch.name || targetHost?.name || launch.code,
            hostKey: launch.hostKey ?? targetHost?.hostKey ?? null,
            resume: launch.resume ?? targetHost?.resume ?? null,
            token,
            placement: targetHost?.placement ?? null,
          }),
        );
      }

      // 清理已断开的旧会话标签，避免每次重连堆叠重复标签
      for (const existing of [...store.get().sessions]) {
        if (existing.state !== "live" || (targetHost && existing.code !== launch.code)) {
          closeTab(existing.id);
        }
      }

      // M3：唤醒可能处于 403/断网退避中的 WebSocket 通道，避免 openSession 首帧被 consoleLost 拒绝
      api.reconnectConsole?.(false);

      if (!store.get().devicesSaved) await loadDevices();
      const [decs, chroma444Ok] = await Promise.all([supportedDecoders(), supportedChroma444()]);
      store.setDecoders(decs);
      store.setChroma444Decoder(chroma444Ok);
      const codec = bestCodec(decs);
      void getIpadRefreshHz();
      const savedQuality = store.get().devices.find((d) => d.code === launch.code)?.quality ?? null;
      const resolvedQuality = resolveIpadConnectQuality(
        savedQuality,
        savedQuality,
        decs,
        codec,
        ipadRefreshHzRef.current,
      );
      await openSession(launch.code, resolvedQuality, {
        pairing: launch.pairing,
        hostKey: launch.hostKey,
        resume: launch.resume,
        name: launch.name,
      });

      const sess = store.get().sessions.find((x) => !x.application && x.code === launch.code);
      if (!sess) {
        setIpadOverlayMode("disconnected");
        return;
      }
      if (ipadRefreshHzRef.current >= 90 && resolvedQuality.fps >= 90 && (!savedQuality || savedQuality.fps < 90)) {
        ipadAutoUpgradedFpsRef.current.add(sess);
      }
      store.setImmersive(true);
      const ext = launch.extendDisplay;
      const tracker = ipadSessionTrackerRef.current!;
      if (!tracker.attach(sess, ext)) {
        tracker.setHostExtend(sess, ext);
        if (shouldStartIpadVirtualDisplayMount(sess.state, ext)) {
          void mountIpadVirtualDisplay(sess, ext, false);
        }
      }
    } catch {
      setIpadOverlayMode("disconnected");
    } finally {
      ipadConnectingRef.current = false;
      setIpadBusy(false);
    }
  }, [ipadActive, mountIpadVirtualDisplay, getIpadRefreshHz]);

  // Fallback recovery for returning iPad users opening bare `https://<host>:18443/` against
  // an older host build without the `<meta name="airhand-ipad-display">` marker (runs only when
  // a saved iPad token already exists, producing zero extra requests on standard `airhand-web`).
  useEffect(() => {
    if (api.kind !== "web" || ipadActive || isIpadModeExited()) return;
    const savedTok = getIpadToken();
    if (!savedTok) return;
    let alive = true;
    void fetchIpadLaunch(savedTok).then((res) => {
      if (!alive || isIpadModeExited()) return;
      if (res.ok || res.reason === "not_ready") {
        enterIpadMode();
        setIpadActive(true);
      }
    });
    return () => {
      alive = false;
    };
  }, [ipadActive]);

  const ipadLaunched = useRef(false);
  useEffect(() => {
    if (!ipadActive || ipadLaunched.current) return;
    ipadLaunched.current = true;
    void connectIpadSession();
  }, [ipadActive, connectIpadSession]);

  // Pre-warm iPad ProMotion / 60 Hz refresh detection and auto-attach virtual extended display
  // hooks to desktop sessions opened from normal `airhand-web` (`ConnectView`, `MyDevices`, etc.).
  useEffect(() => {
    if (!ipadDisplayActive) return;
    void getIpadRefreshHz();
  }, [ipadDisplayActive, getIpadRefreshHz]);

  useEffect(() => {
    ipadSizeSyncRef.current.retainSessions(new Set(sessions.map((s) => s.id)));
    if (!ipadDisplayActive) return;
    const tracker = ipadSessionTrackerRef.current!;
    const defaultExtend = ipadActive ? ipadExtendRef.current : true;
    for (const sess of sessions) {
      if (!isIpadExtendableSession(sess)) continue;
      tracker.attach(sess, defaultExtend);
    }
  }, [ipadDisplayActive, ipadActive, sessions]);

  // Sync virtual display resolution on iPad rotation, resize, or Safari fullscreen entry/exit.
  useEffect(() => {
    if (!ipadDisplayActive) return;
    let timer: number | undefined;
    const tracker = ipadSessionTrackerRef.current!;
    const scheduleSync = (forceExact: boolean) => {
      const st = store.get();
      const cur = st.sessions.find((s) => s.id === st.view);
      if (cur && cur.state === "live" && isIpadExtendableSession(cur) && tracker.shouldSyncViewport(cur)) {
        ipadSizeSyncRef.current.noteViewport(cur.id, readIpadViewport(), forceExact);
      }
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        const latest = store.get();
        const sess = latest.sessions.find((s) => s.id === latest.view);
        if (!sess || sess.state !== "live" || !isIpadExtendableSession(sess) || !tracker.shouldSyncViewport(sess)) {
          return;
        }
        const isActive = sess.virtualDisplay?.state === "active";
        // Re-record latest dimensions right before flushing while preserving accumulated forceExact.
        ipadSizeSyncRef.current.noteViewport(sess.id, readIpadViewport(), false);
        const due = ipadSizeSyncRef.current.takeDueSync(sess.id, isActive);
        if (!due) return;
        const hiDpi = resolveIpadVirtualDisplayHiDpi(sess.virtualDisplay, window.devicePixelRatio);
        tracker.runProgrammatic(sess, () => {
          sess.configureVirtualDisplay(true, due.w, due.h, hiDpi, ipadRefreshHzRef.current);
        });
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
  }, [ipadDisplayActive]);

  // Live Mirror <-> Extend sync: poll GET /api/ipad-launch while connected so toggling Extend
  // on the host dynamically mounts or unmounts the virtual display without reloading the page.
  useEffect(() => {
    if (api.kind !== "web" || !ipadActive) return;
    let alive = true;
    let inFlight = false;
    const syncExtendMode = async () => {
      if (!alive || inFlight) return;
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      const st = store.get();
      const sess = st.sessions.find((s) => s.id === st.view) ?? st.sessions.find((s) => !s.application);
      if (!sess || sess.state !== "live") return;
      const token = getIpadToken();
      if (!token) return;
      inFlight = true;
      try {
        const res = await fetchIpadLaunch(token);
        if (!alive || !res.ok) return;
        const nextExtend = res.launch.extendDisplay;
        if (nextExtend === ipadExtendRef.current) return;
        ipadExtendRef.current = nextExtend;
        if (sess.state !== "live") return;
        const tracker = ipadSessionTrackerRef.current!;
        tracker.setHostExtend(sess, nextExtend);
        if (nextExtend) {
          void mountIpadVirtualDisplay(sess, true, true);
        } else {
          ipadMountGuardRef.current.cancel(sess);
          ipadSizeSyncRef.current.clear(sess.id);
          ipadAutoSelectRef.current.clear(sess);
          tracker.runProgrammatic(sess, () => {
            sess.configureVirtualDisplay(false, 0, 0, false, ipadRefreshHzRef.current);
            const primaryIdx = sess.displays.findIndex((d) => d.primary);
            sess.selectDisplay(primaryIdx >= 0 ? primaryIdx : 0);
          });
        }
      } finally {
        inFlight = false;
      }
    };
    const timer = window.setInterval(() => {
      void syncExtendMode();
    }, 2000);
    const onVisibility = () => {
      if (document.visibilityState === "visible") void syncExtendMode();
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      alive = false;
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [ipadActive, mountIpadVirtualDisplay]);

  // 退出沉浸模式（包括关掉了全屏中的会话、切到了别的页面）时，窗口也退出全屏
  const wasImmersive = useRef(immersive);
  useEffect(() => {
    if (wasImmersive.current && !immersive) void applyFullscreen(false);
    wasImmersive.current = immersive;
  }, [immersive]);

  const active = sessions.find((s) => s.id === view);
  useSession(active);

  const handleSwitchIpadHost = useCallback(
    (host: IpadHostEntry) => {
      setIpadToken(host.token);
      setIpadActiveToken(host.token);
      setIpadHosts(upsertIpadHost({ ...host, lastUsed: Date.now() }));
      setIpadHostName(host.name || host.code);
      void connectIpadSession(host);
    },
    [connectIpadSession],
  );

  const handleForgetIpadHost = useCallback((host: IpadHostEntry) => {
    const next = removeIpadHost(host.token);
    setIpadHosts(next);
    setIpadActiveToken(getIpadToken());
  }, []);

  // Keep paired host friendly name fresh once Hello arrives from the connected host.
  useEffect(() => {
    if (!ipadActive || !active?.hostName || !ipadActiveToken) return;
    const match = ipadHosts.find((h) => h.token === ipadActiveToken);
    if (!match || (match.name === active.hostName && match.code === active.code)) return;
    setIpadHosts(
      upsertIpadHost({
        ...match,
        code: active.code || match.code,
        name: active.hostName,
        hostKey: active.hostKey ?? match.hostKey ?? null,
        resume: active.resumeToken ?? match.resume ?? null,
        lastUsed: match.lastUsed,
      }),
    );
  }, [ipadActive, active?.hostName, active?.code, active?.hostKey, active?.resumeToken, ipadActiveToken, ipadHosts]);

  // Re-sync viewport resolution when switching back to a background session tab after an iPad rotation.
  useEffect(() => {
    if (!ipadDisplayActive || !active) return;
    syncSessionViewportNow(active);
  }, [ipadDisplayActive, active, syncSessionViewportNow]);

  // Reconcile active iPad stream FPS/bitrate against the host virtual display's reported refreshHz:
  // upgrades default 60fps streams to 120fps/35Mbps on >=90Hz virtual displays, and caps
  // auto-upgraded 120fps streams back to 60fps/25Mbps if the host virtual display fell back to 60Hz.
  useEffect(() => {
    if (!ipadDisplayActive || !active || active.state !== "live" || !isIpadExtendableSession(active)) return;
    const vd = active.virtualDisplay;
    if (!vd || vd.state !== "active") return;
    if (ipadReconciledVdRef.current.get(active) === vd) return;
    ipadReconciledVdRef.current.set(active, vd);
    const rec = reconcileIpadVirtualDisplayQuality(
      active.settings,
      vd,
      ipadAutoUpgradedFpsRef.current.has(active),
    );
    if (!rec) return;
    if (rec.autoUpgraded) ipadAutoUpgradedFpsRef.current.add(active);
    else ipadAutoUpgradedFpsRef.current.delete(active);
    if (rec.next.fps !== active.settings.fps || rec.next.bitrateKbps !== active.settings.bitrateKbps) {
      active.updateSettings(rec.next);
    }
  }, [ipadDisplayActive, active, active?.state, active?.virtualDisplay]);

  // Re-select virtual display after post-mount resize / rotation / Safari fullscreen recreates
  // (e.g. MttVDD or CGVirtualDisplay recreation briefly snapping host follow_view back to Main [0]).
  useEffect(() => {
    if (!ipadDisplayActive || !active || active.state !== "live" || !isIpadExtendableSession(active)) return;
    const tracker = ipadSessionTrackerRef.current!;
    const targetIdx = ipadAutoSelectRef.current.observe(
      active,
      tracker.shouldSyncViewport(active),
      active.virtualDisplay,
      (idx) => Boolean(active.displays[idx]),
      active.currentDisplay,
      active.shown[0],
    );
    if (targetIdx !== null) {
      tracker.runProgrammatic(active, () => {
        active.selectDisplay(targetIdx);
      });
    }
  }, [
    ipadDisplayActive,
    active,
    active?.state,
    active?.virtualDisplay,
    active?.displays,
    active?.currentDisplay,
    active?.shown,
    active?.allDisplays,
  ]);

  const showIpadOverlay = ipadActive && (!active || active.state !== "live");
  const showIpadFsPill = shouldShowIpadFullscreenPill({
    ipadActive: ipadDisplayActive && isIpadExtendableSession(active),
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
          <SessionView
            key={active.id}
            s={active}
            ipadHosts={ipadActive ? ipadHosts : undefined}
            ipadActiveToken={ipadActive ? ipadActiveToken : undefined}
            onSwitchIpadHost={ipadActive ? handleSwitchIpadHost : undefined}
            onForgetIpadHost={ipadActive ? handleForgetIpadHost : undefined}
          />
        ) : (
          <ConnectView />
        )}
      </main>
      {showIpadFsPill && (
        <div
          className="ipad-fs-pill"
          role="region"
          aria-label={t("ipad.fullscreenTap")}
          style={
            !immersive
              ? { top: "calc(env(safe-area-inset-top, 0px) + var(--titlebar-h) + var(--toolbar-h) + 12px)" }
              : undefined
          }
        >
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
          hosts={ipadHosts}
          activeToken={ipadActiveToken}
          onSwitchHost={handleSwitchIpadHost}
          onForgetHost={handleForgetIpadHost}
          onSubmitPin={async (pin) => {
            setIpadError(null);
            const res = await pairIpadPin(pin);
            if (res.ok) {
              setIpadActiveToken(res.token);
              api.reconnectConsole?.(true);
              setIpadOverlayMode("connecting");
              void connectIpadSession();
            } else {
              const key =
                res.error === "pairing_closed"
                  ? "ipad.pinClosed"
                  : res.error === "pin_rotated" || res.error === "rate_limited"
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
      {privacyModalOpen && (
        <PrivacyWallpaperModal
          initialGallery={privacyGallery}
          onGalleryChange={store.setPrivacyGallery}
          onClose={() => store.setPrivacyModalOpen(false)}
        />
      )}
      <ConfirmDialog />
      {/* 放在单独窗口里的显示器：界面渲染到那些窗口里（portal） */}
      <Popouts />
    </div>
  );
}
