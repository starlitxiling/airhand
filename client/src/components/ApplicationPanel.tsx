import { useId, useState } from "react";
import { useT } from "../lib/i18n";
import type { RemoteSession } from "../lib/session";
import { IconAppWindow, IconArrowRight, IconPopIn, IconPopOut, IconRefresh, IconSearch } from "./Icons";

/** 只列标题，不用桌面截图作预览。选中之前没有可操作的远程画面。 */
export function ApplicationPicker({ s }: { s: RemoteSession }) {
  const t = useT();
  const [query, setQuery] = useState("");
  const [separate, setSeparate] = useState(s.appSeparate);
  const search = useId();
  const filter = query.trim().toLocaleLowerCase();
  const windows = s.appWindows.filter((w) => w.title.toLocaleLowerCase().includes(filter));
  const loading = !s.appState || s.sid === null;
  const locked = s.appState === "locked";
  const status = loading
    ? t("apps.loading")
    : locked
      ? t("apps.locked")
      : s.appState === "closed"
        ? t("apps.closed")
        : s.appState === "failed"
          ? t("apps.failed")
          : null;
  return (
    <section className="app-picker">
      <div className="app-chooser">
        <header>
          <h2>
            <IconAppWindow size={20} />
            {t("apps.choose")}
          </h2>
          <button type="button" className="ghost-btn small" disabled={loading} onClick={() => s.listApplications()}>
            <IconRefresh size={15} />
            {t("apps.refresh")}
          </button>
        </header>
        <p className="muted small">{t("apps.hint")}</p>
        <div className="app-filter">
          <label htmlFor={search} className="sr-only">
            {t("apps.search")}
          </label>
          <IconSearch size={16} />
          <input
            id={search}
            type="search"
            autoFocus
            autoComplete="off"
            spellCheck={false}
            placeholder={t("apps.search")}
            value={query}
            onChange={(e) => setQuery(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.nativeEvent.isComposing && windows.length === 1) {
                e.preventDefault();
                s.selectApplication(windows[0].id, separate);
              }
            }}
          />
        </div>
        <div role="status" className="app-result">
          {status ?? (windows.length ? null : t(s.appWindows.length ? "apps.noMatch" : "apps.empty"))}
        </div>
        {windows.length > 0 && (
          <ul className="app-list" role="list">
            {windows.map((w) => (
              <li key={w.id}>
                <button
                  type="button"
                  title={w.title}
                  disabled={loading}
                  onClick={() => s.selectApplication(w.id, separate)}
                >
                  <IconAppWindow size={18} />
                  <bdi className="ellipsis">{w.title}</bdi>
                  <span className="muted small">
                    {w.width} × {w.height}
                  </span>
                  {separate ? <IconPopOut size={15} /> : <IconArrowRight size={15} />}
                </button>
              </li>
            ))}
          </ul>
        )}
        <label className="app-location">
          <input
            type="checkbox"
            className="switch"
            checked={separate}
            onChange={(e) => setSeparate(e.currentTarget.checked)}
          />
          <span>{t("session.popOut")}</span>
        </label>
      </div>
    </section>
  );
}

export function ApplicationStatus({ s }: { s: RemoteSession }) {
  const t = useT();
  if (s.appState === "minimized") {
    return (
      <div className="stage-overlay">
        <div className="overlay-card">
          <p role="status">{t("apps.minimized")}</p>
          <button className="primary-btn small" onClick={() => s.activateApplication()}>
            {t("apps.restore")}
          </button>
        </div>
      </div>
    );
  }
  if (!s.appReady) {
    return (
      <div className="stage-overlay">
        <div className="overlay-card" role="status">
          <span className="spinner large" />
          <div className="overlay-title">{t("apps.starting")}</div>
        </div>
      </div>
    );
  }
  if (s.appState === "inactive") {
    return (
      <button className="toast app-activate" onClick={() => s.activateApplication()}>
        {t("apps.inactive")}
      </button>
    );
  }
  return null;
}

export function DetachedApplication({ s }: { s: RemoteSession }) {
  const t = useT();
  return (
    <div className="stage-overlay">
      <div className="overlay-card">
        <div className="overlay-title">{s.appWindow?.title}</div>
        <p className="muted small">{t("apps.detached")}</p>
        <div className="overlay-actions">
          <button className="primary-btn small" onClick={() => s.focusPopout(0)}>
            <IconPopOut size={15} />
            {t("apps.focus")}
          </button>
          <button className="ghost-btn small" onClick={() => s.dockDisplay(0)}>
            <IconPopIn size={15} />
            {t("session.popIn")}
          </button>
        </div>
      </div>
    </div>
  );
}
