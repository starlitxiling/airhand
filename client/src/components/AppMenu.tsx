// 标签栏右侧的两个按钮：
// * 服务器状态（ServerIndicator）：一直写着在线 / 连接中 / 离线，点开是服务器的详情，弹出层就在它下面；
// * 设置（SettingsButton）：本机名称、语言、配置文件、切换为被控端、快捷键说明。
//
// 以前主菜单在最左边的 Logo 上：macOS 上和系统的红绿灯按钮挤在一起，点服务器状态也会在最左边弹出菜单。
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { api, type MacMicDriverStatus } from "../lib/api";
import { focusActive, requestToHost } from "../lib/actions";
import { setLang, useLang, useT, type Lang } from "../lib/i18n";
import { problemText } from "../lib/messages";
import { findActivePrivacyWallpaper } from "../lib/privacy-wallpaper";
import { serverStatus, store, useStore } from "../lib/store";
import { IconCheck, IconChevron, IconCopy, IconEyeOff, IconKeyboard, IconServer, IconSettings, IconSwap, IconWarn } from "./Icons";
import { Logo } from "./Logo";
import { Popover } from "./Popover";

/** 弹出层的开关：关掉后键盘回到远程画面 */
function useMenu() {
  const [open, setOpen] = useState(false);
  const close = useCallback(() => {
    setOpen(false);
    focusActive();
  }, []);
  const toggle = useCallback(() => setOpen((o) => !o), []);
  return { open, close, toggle };
}

// ───────────────────────── 设置 ─────────────────────────

export function SettingsButton() {
  const t = useT();
  const { open, close, toggle } = useMenu();
  return (
    <div className="menu-anchor">
      <button
        className={`title-btn ${open ? "on" : ""}`}
        title={t("menu.title")}
        aria-label={t("menu.title")}
        aria-expanded={open}
        onClick={toggle}
      >
        <IconSettings size={17} />
      </button>
      {open && <AppMenu onClose={close} />}
    </div>
  );
}

function AppMenu({ onClose }: { onClose: () => void }) {
  const t = useT();
  const app = useStore((s) => s.app);
  const privacyGallery = useStore((s) => s.privacyGallery);
  const web = api.kind === "web";
  const hasPrivacyEntry = !web && typeof api.getPrivacyWallpapers === "function" && privacyGallery?.supported !== false;
  const activeWallpaper = findActivePrivacyWallpaper(privacyGallery);
  const privacySubtitle = privacyGallery
    ? activeWallpaper
      ? t("privacyGallery.entryActiveWallpaper", { name: activeWallpaper.name })
      : t("privacyGallery.entryPureBlack")
    : null;
  const [keys, setKeys] = useState(false);

  // 打开设置菜单时同步一次最新隐私屏壁纸状态（避免与系统托盘切换结果不一致）
  useEffect(() => {
    if (web || typeof api.getPrivacyWallpapers !== "function") return;
    let alive = true;
    void api
      .getPrivacyWallpapers()
      .then((g) => {
        if (alive) store.setPrivacyGallery(g);
      })
      .catch((err) => {
        console.warn("[privacy-wallpaper] failed to refresh gallery:", err);
      });
    return () => {
      alive = false;
    };
  }, [web]);

  const openPrivacyModal = () => {
    onClose();
    void api
      .getPrivacyWallpapers()
      .then((g) => store.setPrivacyGallery(g))
      .catch((err) => {
        console.warn("[privacy-wallpaper] failed to refresh gallery:", err);
      });
    store.setPrivacyModalOpen(true);
  };

  return (
    <Popover className="app-menu" onClose={onClose}>
      <div className="am-head">
        <Logo size={38} />
        <div className="am-head-text">
          <div className="am-name">Airhand</div>
          <div className="muted small">{t(web ? "menu.versionWeb" : "menu.version", { version: app?.version ?? "—" })}</div>
        </div>
      </div>

      <div className="am-group">
        <div className="am-row">
          <span className="am-label">{t("menu.name")}</span>
          <span className="am-value" title={web ? t("menu.nameHintWeb") : (app?.hostname ?? undefined)}>
            {app?.hostname || t("common.thisComputer")}
          </span>
        </div>
        <div className="am-row">
          <span className="am-label">{t("menu.language")}</span>
          <LangSwitch />
        </div>
        {/* 设置、本机的控制码、我的设备都在这个文件里 */}
        {app?.configPath && (
          <div className="am-row am-stack" title={t("menu.configHint")}>
            <div className="am-row-line">
              <span className="am-label">{t("menu.config")}</span>
              <CopyButton text={app.configPath} />
            </div>
            <div className="am-path">{breakablePath(app.configPath)}</div>
          </div>
        )}
      </div>

      {!web && api.macMicDriverStatus && <MacMicDriverCard />}

      {/* 网页版没有被控端模式，浏览器也会拦下这些快捷键 */}
      {!web && (
        <div className="am-actions">
          {hasPrivacyEntry && (
            <button type="button" className="am-item" onClick={openPrivacyModal}>
              <span className="am-item-icon">
                <IconEyeOff size={16} />
              </span>
              <span className="am-item-text">
                {t("privacyGallery.entryTitle")}
                {privacySubtitle && <span className="muted small block ellipsis">{privacySubtitle}</span>}
              </span>
            </button>
          )}
          <button
            className="am-item"
            onClick={() => {
              onClose();
              requestToHost();
            }}
          >
            <span className="am-item-icon">
              <IconSwap size={16} />
            </span>
            <span className="am-item-text">
              {t("menu.toHost")}
              <span className="muted small block">{t("menu.toHostHint")}</span>
            </span>
          </button>
          <button className={`am-item ${keys ? "open" : ""}`} aria-expanded={keys} onClick={() => setKeys((k) => !k)}>
            <span className="am-item-icon">
              <IconKeyboard size={16} />
            </span>
            <span className="am-item-text">
              {t("menu.shortcuts")}
              <span className="muted small block">{t("menu.shortcutsHint")}</span>
            </span>
            <IconChevron size={15} className="am-chevron" />
          </button>
          {keys && (
            <div className="am-keys">
              <Keys keys={["Ctrl", "T"]}>{t("shortcut.newTab")}</Keys>
              <Keys keys={["Ctrl", "W"]}>{t("shortcut.closeTab")}</Keys>
              <Keys keys={["Ctrl", "Tab"]}>{t("shortcut.nextTab")}</Keys>
              <Keys keys={["Ctrl", "1~9"]}>{t("shortcut.nthTab")}</Keys>
              <Keys keys={["Ctrl", "Shift", "T"]}>{t("shortcut.reopen")}</Keys>
            </div>
          )}
        </div>
      )}
    </Popover>
  );
}

/** 长路径只在分隔符后面换行，不把文件名从中间断开 */
function breakablePath(path: string): ReactNode[] {
  return path.split(/(?<=[\\/])/).map((part, i) => (
    <span key={i}>
      {part}
      <wbr />
    </span>
  ));
}

/** 复制配置文件的路径（复制不了就什么也不做，路径本身也可以选中复制） */
function MacMicDriverCard() {
  const t = useT();
  const [st, setSt] = useState<MacMicDriverStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    void api.macMicDriverStatus?.().then(
      (res) => {
        if (alive) setSt(res);
      },
      () => {},
    );
    return () => {
      alive = false;
    };
  }, []);

  if (!st) return null;

  const run = async (action: () => Promise<MacMicDriverStatus>) => {
    setBusy(true);
    setErr(null);
    try {
      const next = await action();
      setSt(next);
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      if (msg !== "cancelled") setErr(msg);
      // Always refresh actual disk/loaded state after a failure (e.g. reload timeout after disk
      // write) so the card transitions immediately to "Reload Audio" instead of re-invoking upgrade.
      try {
        const refreshed = await api.macMicDriverStatus?.();
        if (refreshed) setSt(refreshed);
      } catch {
        // Keep previous state + visible error message if status refresh also fails.
      }
    } finally {
      setBusy(false);
    }
  };

  const badgeKey =
    st.state === "ready"
      ? "micDriver.ready"
      : st.state === "outdated"
        ? "micDriver.outdated"
        : st.state === "pending_restart"
          ? "micDriver.pendingRestart"
          : "micDriver.missing";

  return (
    <div className="am-driver-card">
      <div className="am-row-line">
        <span className="am-driver-title">{t("micDriver.title")}</span>
        <span className={`am-driver-badge ${st.state}`}>
          {t(badgeKey)}
          {st.state === "ready" && st.loadedVersion ? ` v${st.loadedVersion}` : ""}
        </span>
      </div>
      <div className="muted small am-driver-hint">{t("micDriver.hint")}</div>
      {st.micActive && <div className="am-driver-warn">{t("micDriver.stopMicFirst")}</div>}
      {!st.canInstall && st.state !== "ready" && st.reason && (
        <div className="am-driver-warn">{t("micDriver.unsignedHint")}</div>
      )}
      {err && <div className="am-driver-err">{err}</div>}
      <div className="am-driver-actions">
        {(st.state === "missing" || st.state === "outdated") && (
          <>
            <button
              type="button"
              className="chip-btn primary"
              disabled={busy || !st.canInstall || st.micActive}
              onClick={() => void run(() => api.installMacMicDriver!(true))}
            >
              {busy ? t("micDriver.working") : t(st.state === "outdated" ? "micDriver.upgrade" : "micDriver.install")}
            </button>
            <button
              type="button"
              className="chip-btn"
              disabled={busy || !st.canInstall || st.micActive}
              onClick={() => void run(() => api.installMacMicDriver!(false))}
            >
              {t("micDriver.installLater")}
            </button>
          </>
        )}
        {st.state === "pending_restart" && (
          <button
            type="button"
            className="chip-btn primary"
            disabled={busy || st.micActive}
            onClick={() => void run(() => api.reloadMacMicDriver!())}
          >
            {busy ? t("micDriver.working") : t("micDriver.reloadAudio")}
          </button>
        )}
        {st.installedVersion !== null && (
          <button
            type="button"
            className="chip-btn"
            disabled={busy || st.micActive}
            onClick={() => void run(() => api.uninstallMacMicDriver!(true))}
          >
            {t("micDriver.uninstall")}
          </button>
        )}
      </div>
    </div>
  );
}

function CopyButton({ text }: { text: string }) {
  const t = useT();
  const [done, setDone] = useState(false);
  useEffect(() => {
    if (!done) return;
    const timer = window.setTimeout(() => setDone(false), 1500);
    return () => clearTimeout(timer);
  }, [done]);
  return (
    <button
      className={`chip-btn ${done ? "done" : ""}`}
      onClick={() =>
        void navigator.clipboard?.writeText(text).then(
          () => setDone(true),
          () => {},
        )
      }
    >
      {done ? <IconCheck size={13} /> : <IconCopy size={13} />}
      <span>{t(done ? "menu.copied" : "menu.copy")}</span>
    </button>
  );
}

function Keys({ keys, children }: { keys: string[]; children: ReactNode }) {
  return (
    <>
      <span className="keys">
        {keys.map((k) => (
          <kbd key={k}>{k}</kbd>
        ))}
      </span>
      <span>{children}</span>
    </>
  );
}

/** 每个选项都用它自己的语言书写，看不懂当前语言的人也能找到 */
const LANGS: { id: Lang; label: string }[] = [
  { id: "zh", label: "中文" },
  { id: "en", label: "EN" },
];

export function LangSwitch() {
  const lang = useLang();
  const choose = (l: Lang) => {
    setLang(l);
    // 同步给 Rust 端：托盘菜单、窗口标题、之后产生的提示与错误
    void api.setLanguage(l);
  };
  return (
    <div className="segmented lang-switch" role="group" aria-label="Language / 语言" title="Language / 语言">
      {LANGS.map((l) => (
        <button key={l.id} className={lang === l.id ? "active" : ""} aria-pressed={lang === l.id} onClick={() => choose(l.id)}>
          {l.label}
        </button>
      ))}
    </div>
  );
}

// ───────────────────────── 服务器状态 ─────────────────────────

/** 标签栏右侧的服务器状态：一直写着是什么状态；点一下在它下面打开服务器的详情 */
export function ServerIndicator() {
  const t = useT();
  const status = useStore(serverStatus);
  const server = useStore((s) => s.server);
  const app = useStore((s) => s.app);
  const { open, close, toggle } = useMenu();
  const label = t(`server.${server.state}`);
  return (
    <div className="menu-anchor">
      <button
        className={`server-ind ${status} ${server.state === "connecting" ? "trying" : ""} ${open ? "on" : ""}`}
        title={`${t("server.title")} · ${label}${app && server.state === "connected" ? ` · ${app.server}` : ""}`}
        aria-expanded={open}
        onClick={toggle}
      >
        <span className="dot" />
        <span className="server-ind-text">{t(`server.short.${status}`)}</span>
      </button>
      {open && <ServerPanel onClose={close} />}
    </div>
  );
}

function ServerPanel({ onClose }: { onClose: () => void }) {
  const t = useT();
  const status = useStore(serverStatus);
  const server = useStore((s) => s.server);
  const problem = useStore((s) => s.serverProblem);
  const app = useStore((s) => s.app);
  return (
    <Popover className="server-panel" onClose={onClose}>
      <div className="sp-head">
        <span className={`sp-icon ${status}`}>
          <IconServer size={18} />
        </span>
        <div className="sp-head-text">
          <div className="pop-title">{t("server.title")}</div>
          <div className={`sp-state ${status}`}>
            <span className="dot" />
            {t(`server.${server.state}`)}
          </div>
        </div>
      </div>

      {problem && status !== "connected" && (
        <div className="error-box left" role="alert">
          <IconWarn size={15} />
          <span>
            {problemText(problem)}
            <span className="block sp-retry">{t(server.state === "connecting" ? "server.retrying" : "server.retryLater")}</span>
          </span>
        </div>
      )}

      {app && (
        <div className="sp-field">
          <div className="am-row-line">
            <span className="am-label">{t("server.address")}</span>
            {!app.pinned && (
              <span className="badge warn" title={t("server.unpinnedHint")}>
                {t("server.unpinned")}
              </span>
            )}
          </div>
          <div className="sp-addr mono">{app.server}</div>
        </div>
      )}

      <p className="sp-hint">{t("server.hint")}</p>
    </Popover>
  );
}
