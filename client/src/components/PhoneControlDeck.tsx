// 电脑控 Android 手机时的专属舞台容器：
// 采用兄弟 flex 布局（外框包裹 CanvasHost + 底部常驻三键导航栏 + 右侧实体键栏），
// 绝不叠压在 .canvas-host 内部，确保 ResizeObserver 精确测量视频视口而不触发编码分辨率抖动；
// 横屏（videoW > videoH）时自动收起外框留白并将侧边键栏切换为紧凑可折叠条。
import { type ReactNode, useState } from "react";
import { api, type SystemAction } from "../lib/api";
import { t, useT } from "../lib/i18n";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import {
  IconAndroidBack,
  IconAndroidHome,
  IconAndroidRecents,
  IconBell,
  IconCamera,
  IconClipboard,
  IconKey,
  IconLock,
  IconPower,
  IconSliders,
  IconVolumeDown,
  IconVolumeUp,
} from "./Icons";

export function PhoneControlDeck({
  s,
  live,
  onOpenPinModal,
  onToast,
  screenOverlay,
  children,
}: {
  s: RemoteSession;
  live: boolean;
  onOpenPinModal: () => void;
  onToast: (msg: string) => void;
  screenOverlay?: ReactNode;
  children: ReactNode;
}) {
  useT();
  useSession(s);
  const [railExpanded, setRailExpanded] = useState(false);
  const landscape = s.phoneVideoLandscape;
  const actions = new Set<SystemAction>(s.hostActions);
  const has = (a: SystemAction) => actions.size === 0 || actions.has(a);
  const disabled = !live || s.viewOnly;

  const act = (a: SystemAction) => {
    if (disabled) return;
    s.sendSystem(a);
    s.focus();
  };

  const pasteClipboard = async () => {
    if (disabled) return;
    try {
      const text = await api.localClipboardText();
      if (!text) {
        onToast(t("phone.pasteEmpty"));
        return;
      }
      s.sendText(text);
      onToast(t("phone.pasteSent"));
      s.focus();
    } catch {
      onToast(t("phone.pasteEmpty"));
    }
  };

  const handlePinClick = async () => {
    if (disabled) return;
    if (!s.hasUnlockSecret) {
      onOpenPinModal();
      return;
    }
    const res = await s.triggerUnlock();
    if (res) {
      onToast(t("phone.fillPinSent"));
    }
  };

  const railButtons = (
    <>
      {has("volumeUp") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.volumeUp")} onClick={() => act("volumeUp")}>
          <IconVolumeUp size={16} />
        </button>
      )}
      {has("volumeDown") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.volumeDown")} onClick={() => act("volumeDown")}>
          <IconVolumeDown size={16} />
        </button>
      )}
      <span className="phone-rail-sep" />
      {has("notifications") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.notifications")} onClick={() => act("notifications")}>
          <IconBell size={16} />
        </button>
      )}
      {has("quickSettings") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.quickSettings")} onClick={() => act("quickSettings")}>
          <IconSliders size={16} />
        </button>
      )}
      {has("screenshot") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.screenshot")} onClick={() => act("screenshot")}>
          <IconCamera size={16} />
        </button>
      )}
      <span className="phone-rail-sep" />
      {has("lockScreen") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.lockScreen")} onClick={() => act("lockScreen")}>
          <IconLock size={16} />
        </button>
      )}
      {has("powerMenu") && (
        <button className="phone-rail-btn" disabled={disabled} title={t("action.powerMenu")} onClick={() => act("powerMenu")}>
          <IconPower size={16} />
        </button>
      )}
      <button className="phone-rail-btn" disabled={disabled} title={t("phone.pasteToPhone")} onClick={() => void pasteClipboard()}>
        <IconClipboard size={16} />
      </button>
      {api.unlockSecretHas && (
        <button
          className={`phone-rail-btn ${s.hasUnlockSecret ? "accent" : ""}`}
          disabled={disabled || s.unlockBusy}
          title={t("phone.fillPinHint")}
          onClick={() => void handlePinClick()}
          onContextMenu={(e) => {
            e.preventDefault();
            onOpenPinModal();
          }}
        >
          {s.unlockBusy ? <span className="spinner tiny" /> : <IconKey size={16} />}
        </button>
      )}
    </>
  );

  return (
    <div className={`phone-stage-layout ${landscape ? "landscape" : "portrait"}`}>
      <div className={`phone-bezel-card ${landscape ? "landscape" : "portrait"}`}>
        <div className="phone-bezel-screen">
          {children}
          {screenOverlay}
        </div>
        <div className="phone-nav-bar" role="toolbar" aria-label="Android navigation">
          {has("back") && (
            <button className="phone-nav-btn" disabled={disabled} title={t("action.back")} onClick={() => act("back")}>
              <IconAndroidBack size={16} />
            </button>
          )}
          {has("home") && (
            <button className="phone-nav-btn" disabled={disabled} title={t("action.home")} onClick={() => act("home")}>
              <IconAndroidHome size={16} />
            </button>
          )}
          {has("recents") && (
            <button className="phone-nav-btn" disabled={disabled} title={t("action.recents")} onClick={() => act("recents")}>
              <IconAndroidRecents size={15} />
            </button>
          )}
          {landscape && (
            <button
              className={`phone-nav-btn ${railExpanded ? "on" : ""}`}
              title={t("phone.railToggle")}
              onClick={() => setRailExpanded((v) => !v)}
            >
              <IconSliders size={15} />
            </button>
          )}
        </div>
      </div>

      {(!landscape || railExpanded) && (
        <aside className={`phone-side-rail ${landscape ? "compact" : ""}`} aria-label="Phone hardware keys">
          {railButtons}
        </aside>
      )}
    </div>
  );
}
