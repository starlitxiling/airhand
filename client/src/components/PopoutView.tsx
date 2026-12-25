// 弹出窗口里的界面（对方的一个显示器放在单独的窗口里，见 lib/popout.ts）：主窗口的 React 用 portal 渲染进那个窗口，
// 事件、状态都和主窗口共用。平时是窗口顶上的一条工具栏；全屏时和主窗口一样悬浮在顶端，鼠标碰到屏幕顶端时出现
// （useToolbarReveal）。这里只有这个窗口自己的操作：全屏、放回主窗口；画质、声音、键盘这些还在主窗口的工具栏里。
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { api, toProblem, type SystemAction } from "../lib/api";
import { canAcceptFileDrop } from "../lib/file-drop";
import { t, useT } from "../lib/i18n";
import { problemText, sessionStateText } from "../lib/messages";
import type { Popout } from "../lib/popout";
import type { RemoteSession } from "../lib/session";
import { useSession, useSessionTitle, useStore } from "../lib/store";
import {
  IconAndroidBack,
  IconAndroidHome,
  IconAndroidRecents,
  IconExpand,
  IconPin,
  IconPopIn,
  IconShrink,
  IconWarn,
} from "./Icons";
import { useToolbarReveal } from "./SessionView";

/** 所有会话的弹出窗口里的界面 */
export function Popouts() {
  const sessions = useStore((st) => st.sessions);
  return (
    <>
      {sessions.map((s) => (
        <SessionPopouts key={s.id} s={s} />
      ))}
    </>
  );
}

function SessionPopouts({ s }: { s: RemoteSession }) {
  useSession(s);
  return (
    <>
      {s.popoutWindows.map(({ display, popout, gamePaused }) => (
        <span key={popout.label} style={{ display: "contents" }}>
          {createPortal(
            <PopoutView s={s} p={popout} display={display} gamePaused={gamePaused} />,
            popout.ui,
            popout.label,
          )}
          {popout.isPhone &&
            !popout.fullscreen &&
            createPortal(<PhonePopoutNav s={s} p={popout} />, popout.bottomUi, `${popout.label}-nav`)}
        </span>
      ))}
    </>
  );
}

function PhonePopoutNav({ s, p }: { s: RemoteSession; p: Popout }) {
  useT();
  const live = s.state === "live";
  const disabled = !live || s.viewOnly;
  const act = (a: SystemAction) => {
    if (disabled) return;
    s.sendSystem(a);
    p.focus();
  };
  return (
    <div className="popout-phone-nav" role="toolbar" aria-label="Phone navigation">
      <button className="phone-nav-btn" disabled={disabled} title={t("action.back")} onClick={() => act("back")}>
        <IconAndroidBack size={16} />
      </button>
      <button className="phone-nav-btn" disabled={disabled} title={t("action.home")} onClick={() => act("home")}>
        <IconAndroidHome size={16} />
      </button>
      <button className="phone-nav-btn" disabled={disabled} title={t("action.recents")} onClick={() => act("recents")}>
        <IconAndroidRecents size={15} />
      </button>
    </div>
  );
}

function PopoutView({ s, p, display, gamePaused }: { s: RemoteSession; p: Popout; display: number; gamePaused: boolean }) {
  // 订阅语言切换（文案直接用导入的 t）
  useT();
  const host = useSessionTitle(s);
  const appWin = s.appWindowForDisplay(display);
  const title = appWin
    ? appWin.title
    : p.isPhone
      ? host
      : `${host} · ${t("session.display", { n: display + 1 })}`;
  // 窗口标题（桌面版由 Rust 同步到系统标题栏）
  useEffect(() => p.setTitle(title), [p, title]);
  const fullscreen = p.fullscreen;
  const bar = useRef<HTMLElement>(null);
  const floating = fullscreen && !s.application;
  const revealed = useToolbarReveal(floating && !s.onApplicationClosed, bar, p.win);
  const live = s.state === "live";
  const st = s.stats;
  const rtt = st.rttMs != null ? Math.round(st.rttMs) : null;
  const [dropping, setDropping] = useState(false);
  const [toast, setToast] = useState<string | null>(null);

  useEffect(() => {
    if (!toast) return;
    const timer = window.setTimeout(() => setToast(null), 2400);
    return () => window.clearTimeout(timer);
  }, [toast]);

  useEffect(() => {
    if (api.kind !== "desktop" || !api.sessionOfferPaths || !api.onNativeFileDrop) return;
    const offerPaths = api.sessionOfferPaths.bind(api);
    return api.onNativeFileDrop({
      label: p.label,
      canDrop: () => canAcceptFileDrop(s),
      onHover: setDropping,
      onDrop: (paths) => {
        if (s.sid === null || !canAcceptFileDrop(s, paths)) return;
        void offerPaths(s.sid, paths)
          .then((count) => {
            if (count > 0) setToast(t("session.filesOffered"));
          })
          .catch((err) => setToast(problemText(toProblem(err))));
      },
    });
  }, [s, p.label]);

  return (
    <>
      {!s.application && floating && !s.onApplicationClosed && <div className="hot-edge" />}
      {!s.application && !s.onApplicationClosed && <header ref={bar} className={`popout-bar ${revealed ? "revealed" : ""}`}>
        <span className={`dot ${s.state}`} />
        <span className="popout-title ellipsis">{title}</span>
        <span className="popout-stats">
          {live ? `${Math.round(st.fps)} fps · ${rtt != null ? rtt : "—"} ms` : sessionStateText(s)}
        </span>
        {p.isPhone && api.popouts?.setAlwaysOnTop && (
          <button
            className={`tb-btn icon ${p.alwaysOnTop ? "on" : ""}`}
            title={p.alwaysOnTop ? t("phone.pinOn") : t("phone.pinOff")}
            onClick={() => void p.setAlwaysOnTop(!p.alwaysOnTop)}
          >
            <IconPin size={16} />
          </button>
        )}
        <button
          className={`tb-btn icon ${fullscreen ? "on" : ""}`}
          title={fullscreen ? t("session.exitFullscreen") : t("session.fullscreen")}
          // 在这个窗口里的点击里进入全屏：浏览器只在用户操作里让网页全屏
          onClick={() => void p.setFullscreen(!fullscreen)}
        >
          {fullscreen ? <IconShrink size={17} /> : <IconExpand size={17} />}
        </button>
        <button
          className="tb-btn icon"
          title={p.isPhone ? t("phone.pipDock") : t("session.popIn")}
          onClick={() => {
            if (p.isPhone) s.dockPhone();
            else s.dockDisplay(display);
            window.focus();
            s.focus();
          }}
        >
          <IconPopIn size={17} />
        </button>
      </header>}
      {!live && (
        <div className="stage-overlay">
          <div className="overlay-card">
            {s.state === "closed" ? <IconWarn size={28} /> : <span className="spinner large" />}
            <div className="overlay-title">{sessionStateText(s)}</div>
            {s.state === "closed" && <div className="muted small">{t("session.popoutClosedHint")}</div>}
          </div>
        </div>
      )}
      {live && gamePaused && <div className="lock-hint">{t("session.clickToLock")}</div>}
      {dropping && (
        <>
          <div className="popout-drop-frame" aria-hidden />
          <div className="drop-hint">{t("session.dropFiles")}</div>
        </>
      )}
      {toast && <div className="toast">{toast}</div>}
    </>
  );
}
