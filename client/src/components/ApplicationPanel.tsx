import { type CSSProperties, useEffect, useId, useRef, useState } from "react";
import { openSession } from "../lib/actions";
import { api } from "../lib/api";
import {
  clampSelectedIndex,
  filterWindows,
  moveSelectedIndex,
  parseWindowTitle,
  resolvePickerView,
  shouldShowInactiveChip,
} from "../lib/app-picker";
import { useT } from "../lib/i18n";
import type { RemoteSession } from "../lib/session";
import { resolveUnlockBanner } from "../lib/session-unlock";
import { useSessionTitle } from "../lib/store";
import { loadQuickApps, togglePinQuickApp } from "../lib/workspaces";
import {
  IconAppWindow,
  IconArrowRight,
  IconClose,
  IconInfo,
  IconKey,
  IconLock,
  IconMonitor,
  IconPin,
  IconPopIn,
  IconPopOut,
  IconRefresh,
  IconSearch,
  IconWarn,
} from "./Icons";

const UNLOCK_HOLD_MS = 3000;
const ACTIVATE_FEEDBACK_MS = 650;

/** 只列标题，不用桌面截图作预览。选中之前没有可操作的远程画面。 */
export function ApplicationPicker({ s }: { s: RemoteSession }) {
  const t = useT();
  const hostTitle = useSessionTitle(s);
  const [query, setQuery] = useState("");
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [unlockHolding, setUnlockHolding] = useState(false);
  const [manual, setManual] = useState(false);
  const [quickApps, setQuickApps] = useState(() => loadQuickApps(s.code));
  const password = useRef<HTMLInputElement>(null);
  const unlockTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const searchRef = useRef<HTMLInputElement>(null);
  const rowRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const searchId = useId();

  const view = resolvePickerView(s.appState, s.sid, s.appWindows.length);
  const loading = view === "loading";
  const windows = view === "list" ? filterWindows(s.appWindows, query) : [];
  const activeIdx = clampSelectedIndex(selectedIndex, windows.length);

  const canManual = api.kind === "desktop" &&
    Boolean(api.unlockSession) &&
    !s.viewOnly &&
    (s.hostPlatform === "windows" || s.hostPlatform === "mac");
  const canUnlock = canManual && s.hasUnlockSecret;
  const unlocking = s.unlockBusy || unlockHolding;

  useEffect(() => {
    setManual(false);
    s.cancelManualUnlock();
  }, [s.sid, s.appState, canManual]);

  useEffect(() => () => s.cancelManualUnlock(), [s]);

  useEffect(() => {
    if (s.appState !== "locked" || s.unlockLatched || Boolean(s.unlockError)) {
      if (unlockTimerRef.current !== undefined) {
        clearTimeout(unlockTimerRef.current);
        unlockTimerRef.current = undefined;
      }
      setUnlockHolding(false);
    }
  }, [s.appState, s.unlockLatched, s.unlockError]);

  useEffect(() => {
    return () => {
      if (unlockTimerRef.current !== undefined) {
        clearTimeout(unlockTimerRef.current);
      }
    };
  }, []);

  useEffect(() => {
    if (view !== "list" || activeIdx < 0) return;
    rowRefs.current[activeIdx]?.scrollIntoView({ block: "nearest" });
  }, [view, activeIdx]);

  const openDesktop = () => {
    void openSession(s.code, s.settings, { application: false });
  };

  const triggerUnlock = () => {
    if (unlocking || s.unlockLatched) return;
    setUnlockHolding(true);
    if (unlockTimerRef.current !== undefined) clearTimeout(unlockTimerRef.current);
    unlockTimerRef.current = setTimeout(() => {
      unlockTimerRef.current = undefined;
      setUnlockHolding(false);
    }, UNLOCK_HOLD_MS);
    void s.triggerUnlock();
  };

  const clearQuery = () => {
    setQuery("");
    setSelectedIndex(0);
    searchRef.current?.focus();
  };

  useEffect(() => {
    setQuickApps(loadQuickApps(s.code));
  }, [s.code, s.appState]);

  const pinnedNames = new Set(
    quickApps.filter((qa) => qa.pinned).map((qa) => qa.appName.toLocaleLowerCase()),
  );

  const togglePin = (windowTitle: string) => {
    setQuickApps(togglePinQuickApp(s.code, windowTitle));
  };

  const showBanner = view === "list" && (s.appState === "closed" || s.appState === "failed");
  const showPreferredMiss = view === "list" && Boolean(s.preferredAppMiss);

  return (
    <section className="app-picker">
      <div className="app-chooser">
        <header className="app-chooser-head">
          <div className="app-chooser-title">
            <span className="app-chooser-badge" aria-hidden>
              <IconAppWindow size={16} />
            </span>
            <h2>{t("apps.choose")}</h2>
            <span className="app-host-pill ellipsis" title={hostTitle}>
              {hostTitle}
            </span>
          </div>
          <div className="app-chooser-actions">
            {view === "list" && (
              <button
                type="button"
                className="app-head-desktop"
                title={t("apps.openDesktop")}
                onClick={openDesktop}
              >
                <IconMonitor size={14} />
                <span>{t("apps.desktopShort")}</span>
              </button>
            )}
            {view !== "locked" && (
              <button
                type="button"
                className="icon-btn app-head-icon"
                disabled={loading}
                title={t("apps.refresh")}
                aria-label={t("apps.refresh")}
                onClick={() => s.listApplications()}
              >
                <IconRefresh size={15} className={loading ? "app-spin" : undefined} />
              </button>
            )}
            <span
              className="icon-btn app-head-info"
              role="note"
              tabIndex={0}
              title={t("apps.hint")}
              aria-label={t("apps.hint")}
            >
              <IconInfo size={15} />
            </span>
          </div>
        </header>

        {view === "locked" && (
          <div className="app-hero locked" role="status">
            <div className="app-hero-icon locked" aria-hidden>
              <IconLock size={22} />
            </div>
            <div className="app-hero-title">{t("apps.lockedTitle", { host: hostTitle })}</div>
            <p className="app-hero-sub">
              <span className="app-pulse-dot" aria-hidden />
              <span>{t("apps.lockedSub")}</span>
            </p>
            {(() => {
              const banner = resolveUnlockBanner(s.unlockLatched, s.unlockError, t("unlock.latched"));
              return banner ? (
                <div className="app-hero-warn" role="alert">
                  {banner}
                </div>
              ) : null;
            })()}
            {manual && canManual ? (
              <form className="app-hero-actions" autoComplete="off"
                onKeyDown={(e) => {
                  e.stopPropagation();
                  if (e.key === "Escape") {
                    setManual(false);
                    s.cancelManualUnlock();
                  }
                }}
                onSubmit={(e) => {
                  e.preventDefault();
                  const field = password.current;
                  if (!field || !field.value || unlocking || s.appState !== "locked") return;
                  const text = field.value;
                  field.value = "";
                  setManual(false);
                  void s.triggerUnlock(text);
                }}>
                <input ref={password} type="password" required autoFocus autoComplete="off"
                  maxLength={256} className="app-once-password" aria-label={t("apps.oncePassword")}
                  placeholder={t("apps.oncePassword")} />
                <button className="primary-btn small" type="submit" disabled={unlocking}>{t("apps.manualUnlock")}</button>
                <button className="ghost-btn small" type="button" onClick={() => { setManual(false); s.cancelManualUnlock(); }}>{t("confirm.cancel")}</button>
              </form>
            ) : (
              <div className="app-hero-actions">
                {canManual && (
                  <button type="button" className="primary-btn small"
                    title={!canUnlock ? t("unlock.menuHintUnset") : undefined}
                    disabled={!canUnlock || unlocking || s.unlockLatched} onClick={triggerUnlock}>
                    {unlocking ? <span className="spinner tiny" /> : <IconKey size={15} />}
                    <span>{unlocking ? t("unlock.filling") : t("apps.oneClickUnlock")}</span>
                  </button>
                )}
                {canManual ? (
                  <button type="button" className={canUnlock ? "ghost-btn small" : "primary-btn small"}
                    disabled={unlocking} onClick={() => { s.beginManualUnlock(); setManual(true); }}>
                    <IconKey size={15} />{t("apps.manualUnlock")}
                  </button>
                ) : (
                  <button type="button" className="ghost-btn small" onClick={openDesktop}>
                    <IconMonitor size={15} />{t("apps.openDesktopUnlock")}
                  </button>
                )}
                <button type="button" className="ghost-btn small subtle" disabled={unlocking} onClick={() => void s.recheckApplicationLock()}>
                  <IconRefresh size={14} />{t("apps.recheck")}
                </button>
              </div>
            )}
          </div>
        )}

        {view === "loading" && (
          <div className="app-hero loading" role="status">
            <span className="spinner large" />
            <div className="app-hero-title">{t("apps.loadingWindows")}</div>
          </div>
        )}

        {view === "empty" && (
          <div className="app-hero empty" role="status">
            <div className={`app-hero-icon ${s.appState === "failed" ? "warn" : ""}`} aria-hidden>
              {s.appState === "failed" ? <IconWarn size={22} /> : <IconAppWindow size={22} />}
            </div>
            <div className="app-hero-title">
              {t(
                s.appState === "closed"
                  ? "apps.closedTitle"
                  : s.appState === "failed"
                    ? "apps.failedTitle"
                    : "apps.emptyTitle",
              )}
            </div>
            <p className="app-hero-sub">
              {t(
                s.appState === "closed"
                  ? "apps.closed"
                  : s.appState === "failed"
                    ? "apps.failed"
                    : "apps.emptySub",
              )}
            </p>
            <div className="app-hero-actions">
              <button type="button" className="primary-btn small" onClick={openDesktop}>
                <IconMonitor size={15} />
                <span>{t("apps.openDesktop")}</span>
              </button>
              <button type="button" className="ghost-btn small" onClick={() => s.listApplications()}>
                <IconRefresh size={14} />
                <span>{t("apps.refresh")}</span>
              </button>
            </div>
          </div>
        )}

        {view === "list" && (
          <>
            {showBanner && (
              <div className={`app-banner ${s.appState}`} role="status">
                <IconWarn size={14} />
                <span>{t(s.appState === "closed" ? "apps.closed" : s.dedicated ? "apps.dedicatedFailed" : "apps.failed")}</span>
              </div>
            )}
            {showPreferredMiss && s.preferredAppMiss && (
              <div className="app-banner info" role="status">
                <IconInfo size={14} />
                <span>{t("apps.preferredMiss", { app: s.preferredAppMiss })}</span>
                <button
                  type="button"
                  className="app-filter-clear"
                  aria-label={t("apps.dismissChip")}
                  onClick={() => s.clearPreferredAppMiss()}
                >
                  <IconClose size={12} />
                </button>
              </div>
            )}
            <div className="app-filter">
              <label htmlFor={searchId} className="sr-only">
                {t("apps.search")}
              </label>
              <IconSearch size={15} />
              <input
                ref={searchRef}
                id={searchId}
                type="text"
                autoFocus
                autoComplete="off"
                spellCheck={false}
                placeholder={t("apps.search")}
                value={query}
                onChange={(e) => {
                  setQuery(e.currentTarget.value);
                  setSelectedIndex(0);
                  if (s.preferredAppMiss) s.clearPreferredAppMiss();
                }}
                onKeyDown={(e) => {
                  if (e.nativeEvent.isComposing) return;
                  if (e.key === "ArrowDown" && windows.length > 0) {
                    e.preventDefault();
                    setSelectedIndex((cur) => moveSelectedIndex(cur, 1, windows.length));
                  } else if (e.key === "ArrowUp" && windows.length > 0) {
                    e.preventDefault();
                    setSelectedIndex((cur) => moveSelectedIndex(cur, -1, windows.length));
                  } else if (e.key === "Enter" && windows.length > 0) {
                    e.preventDefault();
                    const target = windows[activeIdx];
                    if (target) s.selectApplication(target.id, s.appSeparate);
                  } else if (e.key === "Escape" && query) {
                    e.preventDefault();
                    clearQuery();
                  }
                }}
              />
              {query && (
                <button
                  type="button"
                  className="app-filter-clear"
                  aria-label={t("connect.clear")}
                  title={t("connect.clear")}
                  onClick={clearQuery}
                >
                  <IconClose size={13} />
                </button>
              )}
            </div>

            {windows.length === 0 ? (
              <div className="app-nomatch" role="status">
                <span>{t("apps.noMatch")}</span>
                <button type="button" className="text-btn" onClick={clearQuery}>
                  {t("apps.clearSearch")}
                </button>
              </div>
            ) : (
              <ul className="app-list" role="listbox" aria-label={t("apps.choose")}>
                {windows.map((w, idx) => {
                  const parsed = parseWindowTitle(w.title);
                  const selected = idx === activeIdx;
                  const isPinned = pinnedNames.has(parsed.primary.toLocaleLowerCase());
                  return (
                    <li key={w.id} role="presentation" className={`app-row ${isPinned ? "pinned" : ""}`}>
                      <button
                        ref={(el) => {
                          rowRefs.current[idx] = el;
                        }}
                        type="button"
                        role="option"
                        aria-selected={selected}
                        className={selected ? "selected" : undefined}
                        title={`${w.title} (${w.width} × ${w.height})`}
                        onMouseEnter={() => setSelectedIndex(idx)}
                        onClick={() => s.selectApplication(w.id, s.appSeparate)}
                      >
                        <span
                          className="app-monogram"
                          style={{ "--hue": parsed.hue } as CSSProperties}
                          aria-hidden
                        >
                          {parsed.monogram}
                        </span>
                        <span className="app-row-text">
                          <bdi className="app-row-primary ellipsis">{parsed.primary}</bdi>
                          {parsed.secondary && (
                            <bdi className="app-row-sub ellipsis">{parsed.secondary}</bdi>
                          )}
                        </span>
                        <span className="app-row-arrow" aria-hidden>
                          {s.appSeparate ? <IconPopOut size={14} /> : <IconArrowRight size={14} />}
                        </span>
                      </button>
                      <button
                        type="button"
                        className={`app-pin-btn ${isPinned ? "active" : ""}`}
                        aria-pressed={isPinned}
                        title={t(isPinned ? "apps.unpinQuick" : "apps.pinQuick")}
                        aria-label={`${t(isPinned ? "apps.unpinQuick" : "apps.pinQuick")} ${parsed.primary}`}
                        onClick={(e) => {
                          e.stopPropagation();
                          togglePin(w.title);
                        }}
                      >
                        <IconPin size={13} />
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}

            <footer className="app-footer">
              <div className="app-footer-meta">
                <span>{t("apps.kbdHint")}</span>
                <span className="app-footer-sep" aria-hidden>
                  ·
                </span>
                <span>
                  {windows.length === s.appWindows.length
                    ? t("apps.count", { n: s.appWindows.length })
                    : t("apps.countFiltered", { shown: windows.length, total: s.appWindows.length })}
                </span>
              </div>
              {s.supportsDedicated && (
                <div className="segmented app-mode-seg" role="group" aria-label={t("apps.displayMode")}>
                  <button type="button" className={!s.dedicated ? "active" : undefined}
                    aria-pressed={!s.dedicated} onClick={() => s.setDedicated(false)}>{t("apps.single")}</button>
                  <button type="button" className={s.dedicated ? "active" : undefined}
                    title={t("apps.dedicatedHint")} aria-pressed={s.dedicated}
                    onClick={() => s.setDedicated(true)}>{t("apps.dedicated")}</button>
                </div>
              )}
              <div className="segmented app-mode-seg" role="group" aria-label={t("apps.openMode")}>
                <button
                  type="button"
                  className={!s.appSeparate ? "active" : undefined}
                  onClick={() => s.setAppSeparate(false)}
                >
                  {t("apps.inTab")}
                </button>
                <button
                  type="button"
                  className={s.appSeparate ? "active" : undefined}
                  onClick={() => s.setAppSeparate(true)}
                >
                  {t("apps.inWindow")}
                </button>
              </div>
            </footer>
          </>
        )}
      </div>
    </section>
  );
}

export function ApplicationStatus({ s }: { s: RemoteSession }) {
  const t = useT();
  const [activating, setActivating] = useState(false);
  const [dismissedWinId, setDismissedWinId] = useState<number | null>(null);
  const activateTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  useEffect(() => {
    if (s.appState !== "inactive") {
      setDismissedWinId(null);
    }
    if (s.appState === "active") {
      if (activateTimerRef.current !== undefined) {
        clearTimeout(activateTimerRef.current);
        activateTimerRef.current = undefined;
      }
      setActivating(false);
    }
  }, [s.appState, s.appWindow?.id]);

  useEffect(() => {
    return () => {
      if (activateTimerRef.current !== undefined) {
        clearTimeout(activateTimerRef.current);
      }
    };
  }, []);

  const triggerActivate = () => {
    if (activating) return;
    setActivating(true);
    if (activateTimerRef.current !== undefined) clearTimeout(activateTimerRef.current);
    activateTimerRef.current = setTimeout(() => {
      activateTimerRef.current = undefined;
      setActivating(false);
    }, ACTIVATE_FEEDBACK_MS);
    s.activateApplication();
  };

  if (s.appState === "closed") {
    return (
      <div className="stage-overlay">
        <div className="overlay-card app-status-card" role="status">
          <div className="app-hero-icon warn" aria-hidden>
            <IconAppWindow size={22} />
          </div>
          <div className="overlay-title">{t("apps.closedTitle")}</div>
          <p className="muted small">{t("apps.closed")}</p>
          <div className="overlay-actions">
            <button type="button" className="primary-btn small" onClick={() => s.listApplications()}>
              {t("apps.rechoose")}
            </button>
            <button
              type="button"
              className="ghost-btn small"
              onClick={() => void openSession(s.code, s.settings, { application: false })}
            >
              <IconMonitor size={15} />
              <span>{t("apps.openDesktop")}</span>
            </button>
          </div>
        </div>
      </div>
    );
  }

  if (s.appState === "minimized") {
    return (
      <div className="app-status-chip minimized" role="status">
        <span className="app-chip-dot amber" aria-hidden />
        <span className="app-chip-label">{t("apps.minimizedShort")}</span>
        <button
          type="button"
          className="app-chip-action primary"
          disabled={activating}
          onClick={triggerActivate}
        >
          {activating && <span className="spinner tiny" />}
          <span>{activating ? t("apps.activating") : t("apps.restoreShort")}</span>
        </button>
        <button
          type="button"
          className="app-chip-action"
          onClick={() => s.listApplications()}
        >
          {t("apps.switchShort")}
        </button>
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

  if (shouldShowInactiveChip(s.appState, s.appWindow?.id ?? null, dismissedWinId)) {
    return (
      <div className="app-status-chip inactive" role="status" title={t("apps.inactiveHint")}>
        <span className="app-chip-dot amber" aria-hidden />
        <span className="app-chip-label">{t("apps.inactiveShort")}</span>
        <button
          type="button"
          className="app-chip-action primary"
          disabled={activating}
          onClick={triggerActivate}
        >
          {activating && <span className="spinner tiny" />}
          <span>{activating ? t("apps.activating") : t("apps.bringFront")}</span>
        </button>
        <button
          type="button"
          className="app-chip-action"
          onClick={() => s.listApplications()}
        >
          {t("apps.switchShort")}
        </button>
        <button
          type="button"
          className="app-chip-close"
          aria-label={t("apps.dismissChip")}
          title={t("apps.dismissChip")}
          onClick={() => setDismissedWinId(s.appWindow?.id ?? -1)}
        >
          <IconClose size={13} />
        </button>
      </div>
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
        <p className="muted small">{t(s.onApplicationClosed ? "apps.detachedMac" : "apps.detached")}</p>
        <div className="overlay-actions">
          <button className="primary-btn small" onClick={() => s.focusPopout(0)}>
            <IconPopOut size={15} />
            {t("apps.focus")}
          </button>
          {s.onApplicationClosed ? (
            <button className="ghost-btn small" onClick={s.onApplicationClosed}>{t("session.disconnect")}</button>
          ) : (
            <button className="ghost-btn small" onClick={() => s.dockDisplay(0)}>
              <IconPopIn size={15} />
              {t("session.popIn")}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
