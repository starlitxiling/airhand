// 标签栏：也是无边框窗口的标题栏。
//
// [主页] [多屏总览] [会话标签…] [+]  ……空白（拖动窗口 / 双击最大化）……  [正在被控制] [服务器状态] [设置] [— □ ×]
//
// 主页一直在最左边、不能关：本机的控制码和连接别的设备都在那里。连上一台就多一个标签，和浏览器一样：按下就切换、
// 拖动排序、中键关闭、关掉当前标签后显示右边的。设置不是标签，齿轮按钮打开 / 关上它。
// macOS 上最左边是系统的红绿灯按钮，右边没有窗口按钮。
// 空白处靠 Tauri 的 data-tauri-drag-region="deep" 拖动窗口：按钮、标签（role="tab"）不会触发拖动。
import { useEffect, useRef, useState, type PointerEvent as ReactPointerEvent } from "react";
import { api } from "../lib/api";
import { closeTab, fmtCode } from "../lib/actions";
import { useT } from "../lib/i18n";
import { sessionStateText } from "../lib/messages";
import { NATIVE_WINDOW_BUTTONS } from "../lib/platform";
import {
  controlledBy,
  isDesktop,
  serverStatus,
  showGrid,
  store,
  useSession,
  useSessionTitle,
  useStore,
  type Session,
} from "../lib/store";
import {
  IconClose,
  IconGrid,
  IconPlus,
  IconSettings,
  IconTerminal,
  IconWarn,
  IconWinClose,
  IconWinMaximize,
  IconWinMinimize,
  IconWinRestore,
} from "./Icons";
import { Logo } from "./Logo";

export function TitleBar() {
  return (
    <header className={`titlebar ${NATIVE_WINDOW_BUTTONS ? "native-buttons" : ""}`} data-tauri-drag-region="deep">
      <TabStrip />
      <div className="title-actions">
        <ControlledIndicator />
        <ServerIndicator />
        <SettingsButton />
      </div>
      {api.frame && !NATIVE_WINDOW_BUTTONS && <WindowButtons />}
    </header>
  );
}

// ───────────────────────── 标签 ─────────────────────────

/** 拖动多远才算拖动（不然就只是点一下） */
const DRAG_THRESHOLD = 4;

function TabStrip() {
  const t = useT();
  const sessions = useStore((s) => s.sessions);
  const view = useStore((s) => s.view);
  const busy = useStore((s) => s.draft.busy);
  const grid = useStore(showGrid);
  const strip = useRef<HTMLDivElement>(null);

  // 标签放不下时可以用滚轮横向滚动；切换后把当前标签滚到看得见的地方
  useEffect(() => {
    const el = strip.current!;
    const wheel = (e: WheelEvent) => {
      if (el.scrollWidth <= el.clientWidth || Math.abs(e.deltaX) > Math.abs(e.deltaY)) return;
      e.preventDefault();
      el.scrollLeft += e.deltaY;
    };
    el.addEventListener("wheel", wheel, { passive: false });
    return () => el.removeEventListener("wheel", wheel);
  }, []);
  useEffect(() => {
    strip.current?.querySelector(".tab.active")?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [view, sessions.length]);

  /** 按下会话标签：切过去，按住拖动就排序 */
  const press = (e: ReactPointerEvent<HTMLElement>, id: string) => {
    if (e.button !== 0) return;
    store.setView(id);
    const el = e.currentTarget;
    let startX = e.clientX;
    let dragging = false;
    const move = (ev: PointerEvent) => {
      let dx = ev.clientX - startX;
      if (!dragging) {
        if (Math.abs(dx) < DRAG_THRESHOLD) return;
        dragging = true;
        el.classList.add("dragging");
      }
      const tabs = [...el.parentElement!.querySelectorAll<HTMLElement>(".tab[data-session]")];
      const i = tabs.indexOf(el);
      const next = tabs[i + 1];
      const prev = tabs[i - 1];
      if (next) {
        const shift = next.offsetLeft + next.offsetWidth - (el.offsetLeft + el.offsetWidth);
        if (dx > shift / 2) {
          store.move(id, i + 1);
          startX += shift;
          dx -= shift;
        }
      }
      if (prev) {
        const shift = el.offsetLeft - prev.offsetLeft;
        if (dx < -shift / 2) {
          store.move(id, i - 1);
          startX -= shift;
          dx += shift;
        }
      }
      const first = tabs[0];
      const last = tabs[tabs.length - 1];
      const min = first.offsetLeft - el.offsetLeft;
      const max = last.offsetLeft + last.offsetWidth - (el.offsetLeft + el.offsetWidth);
      el.style.transform = `translateX(${Math.max(min, Math.min(max, dx))}px)`;
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      window.removeEventListener("pointercancel", up);
      el.style.transform = "";
      el.classList.remove("dragging");
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    window.addEventListener("pointercancel", up);
  };

  return (
    <div className="tabstrip" ref={strip} role="tablist">
      {/* 主页：Logo 就是它的图标，正在连接时转圈 */}
      <div
        role="tab"
        aria-selected={view === "home"}
        className={`tab home ${view === "home" ? "active" : ""} ${sessions.length > 0 ? "compact" : ""}`}
        title={t("tabs.homeTip")}
        onPointerDown={(e) => e.button === 0 && store.setView("home")}
        onMouseDown={keepFocus}
      >
        <span className="tab-icon">{busy ? <span className="spinner tiny" /> : <Logo size={17} />}</span>
        <span className="tab-title">{sessions.length > 0 ? t("tabs.home") : "Airhand"}</span>
      </div>
      {grid && (
        <div
          role="tab"
          aria-selected={view === "grid"}
          className={`tab pinned ${view === "grid" ? "active" : ""}`}
          title={t("tabs.grid")}
          onPointerDown={(e) => e.button === 0 && store.setView("grid")}
          onMouseDown={keepFocus}
        >
          <IconGrid size={15} />
          <span className="tab-count">{sessions.filter(isDesktop).length}</span>
        </div>
      )}
      {sessions.length > 0 && <span className="tab-divider" aria-hidden />}
      {sessions.map((s) => (
        <SessionTab key={s.id} s={s} active={view === s.id} onPress={press} />
      ))}
      {sessions.length > 0 && (
        <button className="tab-add" title={t("tabs.newTip")} onMouseDown={keepFocus} onClick={store.goHome}>
          <IconPlus size={16} />
        </button>
      )}
    </div>
  );
}

const BUSY = new Set(["connecting", "reconnecting"]);

function SessionTab({
  s,
  active,
  onPress,
}: {
  s: Session;
  active: boolean;
  onPress: (e: ReactPointerEvent<HTMLElement>, id: string) => void;
}) {
  const t = useT();
  useSession(s);
  const name = useSessionTitle(s);
  const terminal = s.kind === "terminal";
  return (
    <div
      role="tab"
      aria-selected={active}
      data-session={s.id}
      className={`tab ${active ? "active" : ""} ${s.state} ${terminal ? "terminal" : ""}`}
      title={`${name}${terminal ? ` · ${t("host.viaTerminal")}` : ""} · ${fmtCode(s.code)}\n${sessionStateText(s)}`}
      onPointerDown={(e) => onPress(e, s.id)}
      onMouseDown={keepFocus}
      onAuxClick={(e) => {
        if (e.button === 1) closeTab(s.id);
      }}
    >
      <span className="tab-icon">
        {BUSY.has(s.state) ? (
          <span className="spinner tiny" />
        ) : s.state === "closed" ? (
          <IconWarn size={14} className="tab-warn" />
        ) : terminal ? (
          <IconTerminal size={14} />
        ) : (
          <span className={`avatar tiny ${s.state}`}>{name.slice(0, 1).toUpperCase()}</span>
        )}
      </span>
      <span className="tab-title">{name}</span>
      <button
        className="tab-close"
        title={t("tabs.closeSession")}
        onPointerDown={(e) => e.stopPropagation()}
        onMouseDown={keepFocus}
        onClick={(e) => {
          e.stopPropagation();
          closeTab(s.id);
        }}
      >
        <IconClose size={12} />
      </button>
    </div>
  );
}

const keepFocus = (e: React.MouseEvent) => e.preventDefault();

// ───────────────────────── 右侧 ─────────────────────────

/** 有人在控制本机（桌面版）：一直提醒着，点一下回主页看是谁、断开他们 */
function ControlledIndicator() {
  const t = useT();
  const n = useStore(controlledBy);
  if (n === 0) return null;
  return (
    <button
      className="pill-btn warn"
      title={t("host.controlledBy", { n })}
      onMouseDown={keepFocus}
      onClick={() => store.setView("home")}
    >
      <span className="dot live-ring" />
      <span className="pill-text">{t("tabs.controlled")}</span>
      {n > 1 && <span className="pill-count">{n}</span>}
    </button>
  );
}

/** 控制端和服务器的连接：连着时只是一个小绿点，连不上时写出来。点一下打开设置里的服务器 */
function ServerIndicator() {
  const t = useT();
  const status = useStore(serverStatus);
  const server = useStore((s) => s.server);
  const app = useStore((s) => s.app);
  const label = t(`server.${server.state}`);
  return (
    <button
      className={`pill-btn server ${status} ${server.state === "connecting" ? "trying" : ""}`}
      title={`${t("server.title")} · ${label}${app && server.state === "connected" ? ` · ${app.server}` : ""}`}
      onMouseDown={keepFocus}
      onClick={() => store.openSettings("server")}
    >
      <span className="dot" />
      {status !== "connected" && <span className="pill-text">{t(`server.short.${status}`)}</span>}
    </button>
  );
}

/** 设置：再点一次回到原来的页面 */
function SettingsButton() {
  const t = useT();
  const on = useStore((s) => s.view === "settings");
  const title = t("tabs.settingsTip");
  return (
    <button
      className={`title-btn ${on ? "on" : ""}`}
      title={title}
      aria-label={title}
      aria-pressed={on}
      onMouseDown={keepFocus}
      onClick={() => store.openSettings()}
    >
      <IconSettings size={17} />
    </button>
  );
}

// ───────────────────────── 窗口按钮 ─────────────────────────

function WindowButtons() {
  const t = useT();
  const frame = api.frame!;
  const [maximized, setMaximized] = useState(false);
  useEffect(() => {
    const update = () =>
      void frame.isMaximized().then((m) => {
        setMaximized(m);
        document.documentElement.classList.toggle("maximized", m);
      });
    update();
    return frame.onResized(update);
  }, [frame]);
  return (
    <div className="win-buttons">
      <button className="win-btn" title={t("window.minimize")} onMouseDown={keepFocus} onClick={() => void frame.minimize()}>
        <IconWinMinimize />
      </button>
      <button
        className="win-btn"
        title={t(maximized ? "window.restore" : "window.maximize")}
        onMouseDown={keepFocus}
        onClick={() => void frame.toggleMaximize()}
      >
        {maximized ? <IconWinRestore /> : <IconWinMaximize />}
      </button>
      <button className="win-btn close" title={t("window.close")} onMouseDown={keepFocus} onClick={() => void frame.close()}>
        <IconWinClose />
      </button>
    </div>
  );
}
