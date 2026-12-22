// 桌面版：控制台是 Tauri 窗口，控制端服务在同一个进程里（client/src-tauri）。
//
// 会话和网页版一样走 WebSocket（console.ts）：连的是本程序只监听 127.0.0.1 的服务，地址由 `console_url` 命令给出，
// 带着随机令牌（见 src-tauri/src/console.rs）。窗口、语言、我的设备这些还是 Tauri 的命令和事件。
// 剪贴板由 Rust 同步这台电脑的。
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow, Window as TauriWindow } from "@tauri-apps/api/window";
import type {
  Backend,
  ClipboardHistoryEntry,
  DisplayArrangementInfo,
  FlowNeighbor,
  FlowStateEvent,
  FlowStatus,
  IpadDisplayStatus,
  MacMicDriverStatus,
  NativeKeyEvent,
  Platform,
  PopoutFrames,
  PrivacyWallpaperGallery,
  RelativePlacement,
  SavedDevice,
  SecondaryDisplayPrep,
  StandbyStatus,
  WindowFrame,
} from "../api";
import { ConsoleLink } from "../console";
import { handleDragDropPayload, type NativeFileDropOptions } from "../file-drop";
import type { Lang } from "../i18n";

/** 把异步注册的监听变成同步返回的取消函数 */
function unlistenLater(p: Promise<UnlistenFn>): () => void {
  return () => void p.then((f) => f());
}

function windowFrame(): WindowFrame {
  const w = getCurrentWindow();
  return {
    visibilityWindow: async (label) => (label ? TauriWindow.getByLabel(label) : w),
    minimize: () => w.minimize(),
    toggleMaximize: () => w.toggleMaximize(),
    isMaximized: () => w.isMaximized(),
    onResized: (cb) => unlistenLater(w.onResized(() => cb())),
    close: () => w.close(),
    destroy: () => w.destroy(),
    onCloseRequested: (cb) =>
      unlistenLater(
        w.onCloseRequested((e) => {
          if (cb()) return;
          e.preventDefault();
          // 例如在任务栏上关闭最小化的窗口：先把窗口拿出来，用户才看得到询问
          void w.unminimize().then(() => w.setFocus());
        }),
      ),
  };
}

/** 弹出窗口（见 lib/popout.ts、src-tauri/src/popout.rs） */
const popoutFrames: PopoutFrames = {
  setFullscreen: (label, on) => invoke<void>("popout_set_fullscreen", { label, on }),
  isFullscreen: (label) => invoke<boolean>("popout_fullscreen", { label }),
  focus: (label) => invoke<void>("popout_focus", { label }),
  close: (label) => invoke<void>("popout_close", { label }),
  dragApplication: async (label) => {
    if (!label.startsWith("popout-app-")) throw new Error("invalid application label");
    const window = await TauriWindow.getByLabel(label);
    if (window) await window.startDragging();
  },
  fitApplication: (label, width, height) => invoke<void>("popout_fit_application", { label, width, height }),
  configurePhone: (label, width, height, alwaysOnTop) =>
    invoke<void>("popout_configure_phone", { label, width, height, alwaysOnTop: alwaysOnTop ?? null }),
  setAlwaysOnTop: (label, on) => invoke<void>("popout_set_always_on_top", { label, on }),
};

class DesktopConsole extends ConsoleLink implements Backend {
  readonly kind = "desktop" as const;
  readonly frame = windowFrame();
  readonly popouts = popoutFrames;

  constructor() {
    super(() => invoke<string>("console_url"));
  }

  localClipboardText() {
    return invoke<string>("clipboard_text");
  }

  clipboardHistoryList() {
    return invoke<ClipboardHistoryEntry[]>("clipboard_history_list");
  }

  clipboardHistoryApply(id: number, sid?: number) {
    return invoke<void>("clipboard_history_apply", { id, sid: sid ?? null });
  }

  clipboardHistoryPin(id: number, pinned: boolean) {
    return invoke<boolean>("clipboard_history_pin", { id, pinned });
  }

  clipboardHistoryRemove(id: number) {
    return invoke<boolean>("clipboard_history_remove", { id });
  }

  clipboardHistoryClear() {
    return invoke<number>("clipboard_history_clear");
  }

  sessionOfferPaths(sid: number, paths: string[]) {
    return invoke<number>("session_offer_paths", { sid, paths });
  }

  onNativeFileDrop(opts: NativeFileDropOptions): () => void {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void (async () => {
      try {
        const win = opts.label ? await TauriWindow.getByLabel(opts.label) : getCurrentWindow();
        if (disposed || !win) return;
        const stop = await win.onDragDropEvent((event) => {
          if (disposed) return;
          const p = event.payload;
          if (p.type === "enter") {
            handleDragDropPayload({ type: "enter", paths: p.paths }, opts);
          } else if (p.type === "over") {
            handleDragDropPayload({ type: "over" }, opts);
          } else if (p.type === "drop") {
            handleDragDropPayload({ type: "drop", paths: p.paths }, opts);
          } else {
            handleDragDropPayload({ type: "leave" }, opts);
          }
        });
        if (disposed) stop();
        else unlisten = stop;
      } catch (err) {
        console.warn("[file-drop] failed to attach native drag-drop listener:", err);
      }
    })();
    return () => {
      disposed = true;
      opts.onHover(false);
      unlisten?.();
      unlisten = null;
    };
  }

  loadDevices() {
    return invoke<SavedDevice[]>("devices_load");
  }

  saveDevices(devices: SavedDevice[]) {
    return invoke<void>("devices_save", { devices });
  }

  sendWol(mac: string) {
    return invoke<void>("send_wol", { mac });
  }

  switchToHost() {
    return invoke<void>("switch_to_host");
  }

  setLanguage(lang: Lang) {
    return invoke<void>("set_language", { lang });
  }

  onLangChanged(cb: (lang: Lang) => void) {
    return unlistenLater(listen<Lang>("lang-changed", (e) => cb(e.payload)));
  }

  // 换成物理像素交给 Rust：各系统怎么移、移不了时报错，见 src-tauri/src/pointer.rs
  readonly warpPointer = (x: number, y: number) => {
    const dpr = devicePixelRatio || 1;
    return invoke<void>("warp_pointer", { x: Math.round(x * dpr), y: Math.round(y * dpr) });
  };

  // 不直接用 setFullscreen：无边框窗口全屏时还要停用拖动边缘改大小（见 src-tauri/src/fullscreen.rs）
  setWindowFullscreen(on: boolean) {
    return invoke<void>("set_fullscreen", { on });
  }

  // 不用 isFullscreen：macOS 上的全屏是自己把窗口铺满屏幕（见 src-tauri/src/fullscreen.rs），它不知道，进全屏时窗口一变大就会被当成退出了
  onWindowFullscreenChange(cb: (on: boolean) => void) {
    let revision = 0;
    const stop = unlistenLater(
      getCurrentWindow().onResized(async () => {
        const request = ++revision;
        try {
          const on = await invoke<boolean>("window_fullscreen");
          if (revision === request) cb(on);
        } catch (error) {
          console.warn("Cannot read window fullscreen state", error);
        }
      }),
    );
    return () => {
      revision++;
      stop();
    };
  }

  setShortcutCapture(active: boolean) {
    return invoke<void>("set_mac_shortcut_capture", { active });
  }

  onNativeKey(cb: (ev: NativeKeyEvent) => void) {
    return unlistenLater(listen<NativeKeyEvent>("mac-native-key", (e) => cb(e.payload)));
  }

  prepareSecondaryDisplay() {
    return invoke<SecondaryDisplayPrep>("prepare_secondary_display");
  }

  restoreSecondaryDisplay() {
    return invoke<boolean>("restore_secondary_display");
  }

  placePopoutOnSecondary(label: string, fullscreen: boolean) {
    return invoke<boolean>("place_popout_on_secondary", { label, fullscreen });
  }

  flowConfigure(enabled: boolean, neighbors: FlowNeighbor[]) {
    return invoke<FlowStatus>("flow_configure", { enabled, neighbors });
  }

  flowStatus() {
    return invoke<FlowStatus>("flow_status");
  }

  flowSwitchPeer(peerId: string | null) {
    return invoke<FlowStatus>("flow_switch_peer", { peerId });
  }

  flowPeerHeartbeat(peerId: string, online: boolean, clamshell: boolean, lockedOrUac?: boolean) {
    return invoke<FlowStatus>("flow_peer_heartbeat", {
      peerId,
      online,
      clamshell,
      lockedOrUac: lockedOrUac ?? null,
    });
  }

  onFlowState(cb: (ev: FlowStateEvent) => void) {
    return unlistenLater(listen<FlowStateEvent>("flow-state", (e) => cb(e.payload)));
  }

  ipadDisplayStatus() {
    return invoke<IpadDisplayStatus>("ipad_display_status");
  }

  ipadDisplayStart(opts: {
    targetCode?: string | null;
    remotePlatform?: Platform | null;
    extendDisplay: boolean;
  }) {
    return invoke<IpadDisplayStatus>("ipad_display_start", {
      targetCode: opts.targetCode ?? null,
      remotePlatform: opts.remotePlatform ?? null,
      extendDisplay: opts.extendDisplay,
    });
  }

  ipadDisplayStop() {
    return invoke<IpadDisplayStatus>("ipad_display_stop");
  }

  ipadDisplaySetAutostart(enabled: boolean) {
    return invoke<IpadDisplayStatus>("ipad_display_set_autostart", { enabled });
  }

  ipadDisplayResetToken() {
    return invoke<IpadDisplayStatus>("ipad_display_reset_token");
  }

  ipadDisplaySetModalOpen(open: boolean) {
    return invoke<IpadDisplayStatus>("ipad_display_set_modal_open", { open });
  }

  standbyStatus() {
    return invoke<StandbyStatus>("standby_status");
  }

  setSecondaryStandby(enabled: boolean) {
    return invoke<StandbyStatus>("set_secondary_standby", { enabled });
  }

  setSecondaryBorrowActive(active: boolean) {
    return invoke<StandbyStatus>("set_secondary_borrow_active", { active });
  }

  setIpadWarmStandby(enabled: boolean, width?: number, height?: number) {
    return invoke<StandbyStatus>("set_ipad_warm_standby", {
      enabled,
      width: width ?? null,
      height: height ?? null,
    });
  }

  getDisplayArrangement() {
    return invoke<DisplayArrangementInfo>("get_display_arrangement");
  }

  setSecondaryPlacement(placement: RelativePlacement) {
    return invoke<DisplayArrangementInfo>("set_secondary_placement", { placement });
  }

  setIpadPlacement(placement: RelativePlacement) {
    return invoke<DisplayArrangementInfo>("set_ipad_placement", { placement });
  }

  setMatchPrimaryDpi(enabled: boolean) {
    return invoke<DisplayArrangementInfo>("set_match_primary_dpi", { enabled });
  }

  macMicDriverStatus() {
    return invoke<MacMicDriverStatus | null>("mac_mic_driver_status");
  }

  installMacMicDriver(restartCoreAudio: boolean) {
    return invoke<MacMicDriverStatus>("install_mac_mic_driver", {
      restartCoreaudiod: restartCoreAudio,
    });
  }

  reloadMacMicDriver() {
    return invoke<MacMicDriverStatus>("reload_mac_mic_driver");
  }

  uninstallMacMicDriver(restartCoreAudio: boolean) {
    return invoke<MacMicDriverStatus>("uninstall_mac_mic_driver", {
      restartCoreaudiod: restartCoreAudio,
    });
  }

  unlockSecretHas(code: string) {
    return invoke<boolean>("unlock_secret_has", { code });
  }

  unlockSecretSave(code: string, secret: string) {
    return invoke<void>("unlock_secret_save", { code, secret });
  }

  unlockSecretDelete(code: string) {
    return invoke<boolean>("unlock_secret_delete", { code });
  }

  getPrivacyWallpapers() {
    return invoke<PrivacyWallpaperGallery>("privacy_wallpaper_state");
  }

  selectPrivacyWallpaper(path: string | null) {
    return invoke<PrivacyWallpaperGallery>("privacy_wallpaper_select", { path });
  }

  pickPrivacyWallpaper() {
    return invoke<PrivacyWallpaperGallery | null>("privacy_wallpaper_pick");
  }

  uploadPrivacyWallpaper(name: string, bytes: number[] | Uint8Array) {
    return invoke<PrivacyWallpaperGallery>("privacy_wallpaper_upload", {
      name,
      bytes: Array.isArray(bytes) ? bytes : Array.from(bytes),
    });
  }

  removePrivacyWallpaper(path: string) {
    return invoke<PrivacyWallpaperGallery>("privacy_wallpaper_remove", { path });
  }

  clearPrivacyWallpaperHistory() {
    return invoke<PrivacyWallpaperGallery>("privacy_wallpaper_clear_history");
  }

  onOpenPrivacyWallpaperModal(cb: () => void) {
    return unlistenLater(
      listen("airhand://open-privacy-wallpaper-modal", () => cb()).catch((err) => {
        console.warn("[privacy-wallpaper] failed to register open-modal event listener:", err);
        return () => {};
      }),
    );
  }
}

export function tauriBackend(): Backend {
  return new DesktopConsole();
}
