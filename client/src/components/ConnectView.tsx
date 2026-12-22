// 新建连接标签：输入控制码连接；下面是"我的设备"（连接过的电脑，保存在 config.toml 里），点一下就连。
//
// 输入的内容放在 store 里（Draft），切到别的标签再回来时还在。
import { type CSSProperties, useEffect, useRef, useState } from "react";
import { api, type SavedDevice } from "../lib/api";
import {
  fmtCode,
  forgetDevice,
  openSession,
  renameDevice,
  resetDraft,
  restoreDevice,
  restoreWorkspace,
  setDeviceAutoUnlock,
  setDeviceMac,
  wakeDeviceWithRelay,
} from "../lib/actions";
import { parseWindowTitle } from "../lib/app-picker";
import { classifyDevicePresence, deviceTitle, matchDevice, relativeTime, supportsRemoteAppOs } from "../lib/devices";
import { findActivePrivacyWallpaper } from "../lib/privacy-wallpaper";
import { getLang, useT } from "../lib/i18n";
import { errorText, problemText, sessionStateText } from "../lib/messages";
import { bestCodec } from "../lib/codec";
import { CODEC_LABEL, PRESETS, matchPreset, presetDesc, presetName, presetSettings } from "../lib/presets";
import type { RemoteSession } from "../lib/session";
import { store, useSession, useStore, type Draft } from "../lib/store";
import {
  defaultWorkspaceName,
  deleteWorkspace,
  loadQuickApps,
  loadWorkspaces,
  saveWorkspaceSnapshot,
  snapshotSessionsForWorkspace,
  type Workspace,
} from "../lib/workspaces";

/** 这些问题要用户输入配对码（对方的身份变了也是：重新配对才认新的身份） */
const PAIRING_PROBLEMS = new Set(["pairingRequired", "pairingFailed", "pairingUnavailable", "hostKeyChanged"]);
import {
  IconAppWindow,
  IconArrowRight,
  IconBolt,
  IconClose,
  IconDualScreen,
  IconKey,
  IconMonitor,
  IconNetwork,
  IconPencil,
  IconSearch,
  IconWarn,
} from "./Icons";
import { IpadDisplayModal } from "./IpadDisplayModal";
import { UnlockSecretModal } from "./UnlockSecretModal";

export function ConnectView() {
  const t = useT();
  const [ipadOpen, setIpadOpen] = useState(false);
  const draft = useStore((s) => s.draft);
  const server = useStore((s) => s.server);
  const serverProblem = useStore((s) => s.serverProblem);
  const decoders = useStore((s) => s.decoders);
  const devices = useStore((s) => s.devices);
  const privacyGallery = useStore((s) => s.privacyGallery);
  const inputs = useRef<(HTMLInputElement | null)[]>([]);

  // 每次回到新建连接页刷新本机防窥隐私屏背景状态（同步系统托盘切换）
  useEffect(() => {
    if (api.kind !== "desktop") return;
    let alive = true;
    void api
      .getPrivacyWallpapers()
      .then((res) => {
        if (alive) store.setPrivacyGallery(res);
      })
      .catch((err) => {
        console.warn("[privacy-wallpaper] failed to load gallery:", err);
      });
    return () => {
      alive = false;
    };
  }, []);

  // 新建连接标签总是有的时候才显示这一页；万一没有（例如状态不一致），补一个
  useEffect(() => {
    if (!draft) store.newTab();
  }, [draft]);

  const busy = draft?.busy ?? false;
  const error = draft?.error ?? null;

  // 打开这一页时光标放在第一个空格里；连接失败后放在最后一格，方便改
  useEffect(() => {
    const digits = store.get().draft?.digits ?? [];
    const i = digits.findIndex((d) => !d);
    inputs.current[i < 0 ? 5 : i]?.focus();
  }, []);
  useEffect(() => {
    // 要配对码时光标留在配对码里
    if (!busy && error && !PAIRING_PROBLEMS.has(error.kind)) inputs.current[5]?.focus();
  }, [busy, error]);

  if (!draft) return null;
  const { digits, preset, mode, pairing } = draft;
  const application = mode === "application";
  // 还不知道对方支持什么：先按本机能解码的选，连上后会按双方都支持的重新选（见 RemoteSession.fitCodec）
  const codec = bestCodec(decoders);
  const code = digits.join("");
  const ready = /^\d{6}$/.test(code) && code[0] !== "0";
  const online = server.state === "connected";
  // 输入的是我的设备里的：告诉用户是哪台
  const known = ready ? devices.find((d) => d.code === code) : undefined;

  // 对方要配对码（或者已经粘贴 / 输入了配对码）：显示配对码一栏
  const pairingProblem = error && PAIRING_PROBLEMS.has(error.kind);
  const showPairing = pairingProblem || pairing.length > 0;
  const pairingReady = /^\d{6}$/.test(pairing);

  const setFrom = (start: number, text: string) => {
    const only = text.replace(/\D/g, "");
    if (!only) return;
    const next = [...digits];
    let i = start;
    let used = 0;
    for (const ch of only) {
      if (i > 5) break;
      next[i++] = ch;
      used++;
    }
    // 一次粘贴了控制码和配对码（12 位）：后面 6 位是配对码
    const rest = only.slice(used);
    const patch: Partial<Draft> = { digits: next, error: null };
    if (start === 0 && rest.length === 6) patch.pairing = rest;
    store.patchDraft(patch);
    inputs.current[Math.min(i, 5)]?.focus();
  };

  const canLanDirect = Boolean(known?.hostKey && !showPairing);
  const canConnect = ready && !busy && (online || canLanDirect);

  const connect = () => {
    if (!canConnect) return;
    void openSession(code, presetSettings(preset, codec), { pairing: pairingReady ? pairing : null, application });
  };

  /** 我的设备：用上次的画质连（没记下画质的用默认预设） */
  const openDevice = (d: SavedDevice) =>
    void openSession(d.code, d.quality ?? presetSettings(preset, codec), { application });
  const openDeviceApp = (d: SavedDevice, preferredApp?: string) =>
    void openSession(d.code, d.quality ?? presetSettings(preset, codec), {
      application: true,
      ...(preferredApp ? { preferredApp } : {}),
    });

  return (
    <div className="newtab">
      <div className="nt-wrap">
        <section className="nt-card">
          <div className="nt-head">
            <div className="hero-icon">
              {application ? <IconAppWindow size={26} /> : <IconMonitor size={26} />}
            </div>
            <h1>{t("connect.title")}</h1>
            <p className="muted">{application ? t("connect.applicationTip") : t("connect.hint")}</p>
          </div>

          <div className="nt-field">
            <div className="segmented nt-modes" role="group" aria-label={t("connect.mode")}>
              <button
                type="button"
                className={!application ? "active" : ""}
                disabled={busy}
                onClick={() => store.patchDraft({ mode: "desktop", ...(!pairingProblem && { error: null }) })}
              >
                <IconMonitor size={15} />
                <span>{t("connect.desktop")}</span>
              </button>
              <button
                type="button"
                className={application ? "active" : ""}
                disabled={busy}
                onClick={() => store.patchDraft({ mode: "application", ...(!pairingProblem && { error: null }) })}
              >
                <IconAppWindow size={15} />
                <span>{t("connect.application")}</span>
              </button>
            </div>
          </div>

          <div className="nt-field">
            <div className="nt-label">
              <span>
                {t("connect.code")}
                {known && <span className="nt-known">{t("devices.known", { name: deviceTitle(known) })}</span>}
              </span>
              {code.length > 0 && !busy && (
                <button className="text-btn" onClick={() => (resetDraft(), inputs.current[0]?.focus())}>
                  {t("connect.clear")}
                </button>
              )}
            </div>
            <div
              className={`code-inputs ${error ? "invalid" : ""}`}
              onPaste={(e) => (e.preventDefault(), setFrom(0, e.clipboardData.getData("text")))}
            >
              {digits.map((d, i) => (
                <input
                  key={i}
                  ref={(el) => {
                    inputs.current[i] = el;
                  }}
                  className={`code-box ${d ? "filled" : ""} ${i === 3 ? "gap" : ""}`}
                  value={d}
                  inputMode="numeric"
                  autoComplete="off"
                  maxLength={1}
                  disabled={busy}
                  aria-label={`${t("connect.code")} ${i + 1}`}
                  onFocus={(e) => e.target.select()}
                  onChange={(e) => {
                    const v = e.target.value;
                    if (v.length > 1) return setFrom(i, v);
                    if (/^\d$/.test(v)) setFrom(i, v);
                  }}
                  onKeyDown={(e) => {
                    if (e.key === "Backspace") {
                      e.preventDefault();
                      const next = [...digits];
                      if (next[i]) next[i] = "";
                      else if (i > 0) {
                        next[i - 1] = "";
                        inputs.current[i - 1]?.focus();
                      }
                      store.patchDraft({ digits: next, error: null });
                    } else if (e.key === "Delete") {
                      e.preventDefault();
                      const next = [...digits];
                      next[i] = "";
                      store.patchDraft({ digits: next, error: null });
                    } else if (e.key === "ArrowLeft" && i > 0) inputs.current[i - 1]?.focus();
                    else if (e.key === "ArrowRight" && i < 5) inputs.current[i + 1]?.focus();
                    else if (e.key === "Home") inputs.current[0]?.focus();
                    else if (e.key === "End") inputs.current[5]?.focus();
                    else if (e.key === "Enter") connect();
                  }}
                />
              ))}
            </div>
          </div>

          {showPairing && (
            <div className="nt-field">
              <div className="nt-label">
                <span>{t("connect.pairing")}</span>
              </div>
              <input
                className={`pairing-input ${pairingProblem && !pairingReady ? "invalid" : ""}`}
                value={pairing}
                inputMode="numeric"
                autoComplete="off"
                maxLength={7}
                placeholder="000 000"
                disabled={busy}
                aria-label={t("connect.pairing")}
                autoFocus={!!pairingProblem}
                onChange={(e) => store.patchDraft({ pairing: e.target.value.replace(/\D/g, "").slice(0, 6) })}
                onKeyDown={(e) => {
                  if (e.key === "Enter") connect();
                }}
              />
              <div className="preset-desc muted small">{t("connect.pairingHint")}</div>
            </div>
          )}

          <div className="nt-field">
            <div className="nt-label">
              <span>{t("connect.quality")}</span>
            </div>
            <div className="segmented presets">
              {PRESETS.map((p) => (
                <button
                  key={p.id}
                  className={preset === p.id ? "active" : ""}
                  title={presetDesc(p.id)}
                  onClick={() => store.patchDraft({ preset: p.id })}
                  disabled={busy}
                >
                  {presetName(p.id)}
                </button>
              ))}
            </div>
            <div className="preset-desc muted small">
              {presetDesc(preset)} · {t("connect.prefer", { codec: CODEC_LABEL[codec] })}
            </div>
          </div>

          {error && (
            <div className="error-box" role="alert">
              <IconWarn size={15} />
              <span>{problemText(error)}</span>
            </div>
          )}
          {/* 连不上服务器：说明为什么连接按钮不能点（会自动重试，重试期间也留着） */}
          {!online && serverProblem && (
            <div className="error-box soft" role="status">
              <span className={`dot ${server.state === "connecting" ? "connecting" : "closed"}`} />
              <span>
                {problemText(serverProblem)}
                <span className="muted small block">
                  {t(server.state === "connecting" ? "server.retrying" : "server.retryLater")}
                </span>
              </span>
            </div>
          )}

          <button className="primary-btn" disabled={!canConnect} onClick={connect}>
            {busy ? <span className="spinner" /> : application ? <IconAppWindow size={18} /> : <IconBolt size={18} />}
            <span>
              {busy
                ? t("connect.busy")
                : !online && !canLanDirect
                  ? t("connect.waitServer")
                  : application
                    ? t("apps.choose")
                    : t("connect.go")}
            </span>
          </button>

          {api.kind === "desktop" && (
            <button
              type="button"
              className="nt-ipad-btn"
              onClick={() => setIpadOpen(true)}
            >
              <IconDualScreen size={17} />
              <div className="nt-ipad-text">
                <span>{t("ipad.entryBtn")}</span>
                <span className="muted small">{t("ipad.entryHint")}</span>
              </div>
            </button>
          )}

          {privacyGallery?.supported && (() => {
            const activeWallpaper = findActivePrivacyWallpaper(privacyGallery);
            const subtitle = activeWallpaper
              ? t("privacyGallery.entryActiveWallpaper", { name: activeWallpaper.name })
              : privacyGallery.items.length > 0
                ? t("privacyGallery.entryPureBlackCount", { n: privacyGallery.items.length })
                : t("privacyGallery.entryPureBlack");
            return (
              <button
                type="button"
                className="nt-privacy-btn"
                onClick={() => store.setPrivacyModalOpen(true)}
              >
                <span
                  className={`nt-privacy-swatch ${activeWallpaper ? "" : "is-black"}`}
                  aria-hidden
                >
                  {activeWallpaper &&
                    (activeWallpaper.thumbnailDataUrl ? (
                      <img
                        className="nt-privacy-swatch-img"
                        src={activeWallpaper.thumbnailDataUrl}
                        alt=""
                        draggable={false}
                      />
                    ) : (
                      <span className="nt-privacy-swatch-fallback">
                        <IconMonitor size={14} />
                      </span>
                    ))}
                </span>
                <div className="nt-privacy-text">
                  <span>{t("privacyGallery.entryTitle")}</span>
                  <span className="muted small ellipsis">{subtitle}</span>
                </div>
                <IconArrowRight size={15} className="nt-privacy-arrow" />
              </button>
            );
          })()}
        </section>

        <WorkspaceStrip busy={busy} online={online} />

        <MyDevices onOpen={openDevice} onOpenApp={openDeviceApp} application={application} busy={busy} online={online} />
      </div>
      {ipadOpen && <IpadDisplayModal onClose={() => setIpadOpen(false)} />}
    </div>
  );
}

/** 超过这么多台时显示搜索框 */
const SEARCH_FROM = 7;

/** 跨设备工作区：仅在已有保存工作区或存在打开会话时出现，保持新用户首页干净无干扰 */
function WorkspaceStrip({ busy, online }: { busy: boolean; online: boolean }) {
  const t = useT();
  const sessions = useStore((s) => s.sessions);
  const devices = useStore((s) => s.devices);
  const [workspaces, setWorkspaces] = useState<Workspace[]>(() => loadWorkspaces());
  const [naming, setNaming] = useState(false);
  const [draftName, setDraftName] = useState("");
  const [notice, setNotice] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 3200);
    return () => clearTimeout(timer);
  }, [notice]);

  useEffect(() => {
    if (naming) {
      inputRef.current?.focus();
      inputRef.current?.select();
    }
  }, [naming]);

  if (workspaces.length === 0 && sessions.length === 0) return null;

  const currentItems = snapshotSessionsForWorkspace(sessions, devices);
  const startSave = () => {
    if (currentItems.length === 0) {
      setNotice(t("workspace.emptySessions"));
      return;
    }
    const fallback = t("workspace.defaultCount", { n: currentItems.length });
    setDraftName(defaultWorkspaceName(currentItems, fallback));
    setNaming(true);
  };

  const commitSave = () => {
    const name = draftName.trim();
    if (!name || currentItems.length === 0) {
      setNaming(false);
      return;
    }
    setWorkspaces(saveWorkspaceSnapshot(name, currentItems));
    setNaming(false);
    setNotice(t("workspace.savedToast", { name }));
  };

  const overwriteWorkspace = (ws: Workspace) => {
    if (currentItems.length === 0) return;
    setWorkspaces(saveWorkspaceSnapshot(ws.name, currentItems, ws.id));
    setNotice(t("workspace.savedToast", { name: ws.name }));
  };

  const canLaunch = (ws: Workspace) =>
    !busy && (online || ws.items.some((item) => Boolean(item.hostKey || devices.find((d) => d.code === item.code)?.hostKey)));

  return (
    <section className="nt-workspaces" aria-label={t("workspace.title")}>
      <div className="section-title">
        <span>
          <IconDualScreen size={14} />
          {t("workspace.title")}
          {workspaces.length > 0 && <span className="count">{workspaces.length}</span>}
        </span>
        {sessions.length > 0 && !naming && (
          <button type="button" className="text-btn ws-save-trigger" onClick={startSave}>
            {t("workspace.saveCurrent")}
          </button>
        )}
      </div>

      {naming && (
        <form
          className="ws-inline-form"
          onSubmit={(e) => {
            e.preventDefault();
            commitSave();
          }}
        >
          <input
            ref={inputRef}
            type="text"
            className="ws-name-input"
            maxLength={48}
            placeholder={t("workspace.namePlaceholder")}
            aria-label={t("workspace.namePlaceholder")}
            value={draftName}
            onChange={(e) => setDraftName(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setNaming(false);
            }}
          />
          <button type="submit" className="primary-btn small" disabled={!draftName.trim()}>
            {t("workspace.save")}
          </button>
          <button type="button" className="ghost-btn small" onClick={() => setNaming(false)}>
            {t("confirm.cancel")}
          </button>
        </form>
      )}

      {notice && (
        <div className="undo-bar" role="status">
          <span>{notice}</span>
        </div>
      )}

      {workspaces.length > 0 && (
        <div className="ws-list">
          {workspaces.map((ws) => {
            const disabled = !canLaunch(ws);
            return (
              <div key={ws.id} className={`ws-chip ${disabled ? "disabled" : ""}`}>
                <button
                  type="button"
                  className="ws-chip-launch"
                  disabled={disabled}
                  title={t("workspace.restore", { name: ws.name })}
                  onClick={() => void restoreWorkspace(ws)}
                >
                  <span className="ws-chip-name ellipsis">{ws.name}</span>
                  <span className="ws-chip-count">{t("workspace.itemCount", { n: ws.items.length })}</span>
                </button>
                <span className="ws-chip-actions">
                  {sessions.length > 0 && (
                    <button
                      type="button"
                      className="icon-btn subtle"
                      title={t("workspace.update")}
                      aria-label={`${t("workspace.update")} ${ws.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        overwriteWorkspace(ws);
                      }}
                    >
                      <IconBolt size={12} />
                    </button>
                  )}
                  <button
                    type="button"
                    className="icon-btn subtle"
                    title={t("workspace.delete")}
                    aria-label={`${t("workspace.delete")} ${ws.name}`}
                    onClick={(e) => {
                      e.stopPropagation();
                      setWorkspaces(deleteWorkspace(ws.id));
                    }}
                  >
                    <IconClose size={12} />
                  </button>
                </span>
              </div>
            );
          })}
        </div>
      )}
    </section>
  );
}

/** 我的设备：连接过的电脑，最近连过的在前面。点一下就连；可以重命名、移除（能撤销） */
function MyDevices({
  onOpen,
  onOpenApp,
  application,
  busy,
  online,
}: {
  onOpen: (d: SavedDevice) => void;
  onOpenApp: (d: SavedDevice, preferredApp?: string) => void;
  application: boolean;
  busy: boolean;
  online: boolean;
}) {
  const t = useT();
  const devices = useStore((s) => s.devices);
  const saved = useStore((s) => s.devicesSaved);
  const sessions = useStore((s) => s.sessions);
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<{ code: string; mode: "rename" | "mac" } | null>(null);
  const [removed, setRemoved] = useState<SavedDevice | null>(null);
  const [wolNotice, setWolNotice] = useState<{ text: string; error?: boolean } | null>(null);
  const [unlockModalDevice, setUnlockModalDevice] = useState<{ d: SavedDevice; hasSecret: boolean } | null>(null);

  const openUnlockModal = async (d: SavedDevice) => {
    if (!api.unlockSecretHas) return;
    try {
      const hasSecret = await api.unlockSecretHas(d.code);
      setUnlockModalDevice({ d, hasSecret });
    } catch {
      setWolNotice({ text: t("unlock.unreadable"), error: true });
    }
  };
  const [waking, setWaking] = useState<string | null>(null);

  // 撤销的机会只保留一会儿
  useEffect(() => {
    if (!removed) return;
    const timer = window.setTimeout(() => setRemoved(null), 6000);
    return () => clearTimeout(timer);
  }, [removed]);

  useEffect(() => {
    if (!wolNotice) return;
    const timer = window.setTimeout(() => setWolNotice(null), 4000);
    return () => clearTimeout(timer);
  }, [wolNotice]);

  const wakeDevice = async (d: SavedDevice) => {
    if ((!api.sendWol && !api.wakeRelay) || !d.mac || waking) return;
    setWaking(d.code);
    try {
      const { forwarded } = await wakeDeviceWithRelay(d.mac, d.code);
      setWolNotice({
        text: forwarded > 0 ? t("wol.sentRelayed", { mac: d.mac, n: forwarded }) : t("wol.sent", { mac: d.mac }),
      });
    } catch (e) {
      setWolNotice({ text: t("wol.failed", { detail: errorText(e) }), error: true });
    } finally {
      setWaking(null);
    }
  };

  if (devices.length === 0 && !removed) {
    // 第一次用：告诉用户连过的电脑会出现在这里
    return saved ? <p className="nt-empty muted small">{t("devices.empty")}</p> : null;
  }
  const open = new Map(sessions.filter((s) => !s.application).map((s) => [s.code, s]));
  const shown = devices.filter((d) => matchDevice(d, query));

  return (
    <section className="nt-devices">
      <div className="section-title">
        <span>
          <IconMonitor size={14} />
          {t("devices.title")}
          <span className="count">{devices.length}</span>
        </span>
        {devices.length >= SEARCH_FROM ? (
          <label className="nt-search">
            <IconSearch size={14} />
            <input
              value={query}
              placeholder={t("devices.search")}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => e.key === "Escape" && setQuery("")}
            />
          </label>
        ) : (
          <span className="small">{t(saved ? "devices.hint" : "devices.hintWeb")}</span>
        )}
      </div>

      {removed && (
        <div className="undo-bar" role="status">
          <span>{t("devices.removed", { name: deviceTitle(removed) })}</span>
          <button
            className="text-btn"
            onClick={() => {
              restoreDevice(removed);
              setRemoved(null);
            }}
          >
            {t("devices.undo")}
          </button>
        </div>
      )}

      {wolNotice && (
        <div className={wolNotice.error ? "error-box" : "undo-bar"} role={wolNotice.error ? "alert" : "status"}>
          {wolNotice.error && <IconWarn size={15} />}
          <span>{wolNotice.text}</span>
        </div>
      )}

      <div className="device-list">
        {shown.map((d) => (
          <DeviceItem
            key={d.code}
            d={d}
            session={application ? undefined : open.get(d.code)}
            disabled={busy || (!online && !d.hostKey)}
            application={application}
            editMode={editing?.code === d.code ? editing.mode : null}
            waking={waking === d.code}
            onOpen={() => onOpen(d)}
            onOpenApp={(preferredApp) => onOpenApp(d, preferredApp)}
            onEdit={(mode) => setEditing(mode ? { code: d.code, mode } : null)}
            onWake={() => void wakeDevice(d)}
            onManageUnlock={() => void openUnlockModal(d)}
            onMacError={(msg) => setWolNotice({ text: msg, error: true })}
            onForget={() => {
              forgetDevice(d.code);
              setRemoved(d);
            }}
          />
        ))}
      </div>
      {shown.length === 0 && <p className="nt-empty muted small">{t("devices.noMatch")}</p>}
      {unlockModalDevice && (
        <UnlockSecretModal
          code={unlockModalDevice.d.code}
          hostTitle={deviceTitle(unlockModalDevice.d)}
          isAndroid={/android/i.test(unlockModalDevice.d.os)}
          hasSecret={unlockModalDevice.hasSecret}
          autoUnlock={Boolean(
            devices.find((x) => x.code === unlockModalDevice.d.code)?.autoUnlock ?? unlockModalDevice.d.autoUnlock,
          )}
          onToggleAutoUnlock={
            /android/i.test(unlockModalDevice.d.os)
              ? undefined
              : (on) => {
                  setDeviceAutoUnlock(unlockModalDevice.d.code, on);
                  const openSess = open.get(unlockModalDevice.d.code);
                  if (openSess) openSess.setAutoUnlock(on);
                }
          }
          onSaved={() => {
            setWolNotice({ text: t("unlock.savedToast") });
            const openSess = open.get(unlockModalDevice.d.code);
            if (openSess) void openSess.refreshUnlockSecretState(true);
          }}
          onDeleted={() => {
            setWolNotice({ text: t("unlock.deletedToast") });
            const openSess = open.get(unlockModalDevice.d.code);
            if (openSess) void openSess.refreshUnlockSecretState(true);
          }}
          onClose={() => setUnlockModalDevice(null)}
        />
      )}
    </section>
  );
}

function DeviceItem({
  d,
  session,
  disabled,
  application,
  editMode,
  waking,
  onOpen,
  onOpenApp,
  onEdit,
  onWake,
  onManageUnlock,
  onMacError,
  onForget,
}: {
  d: SavedDevice;
  /** 已经打开的标签（点一下就切过去） */
  session: RemoteSession | undefined;
  disabled: boolean;
  application: boolean;
  editMode: "rename" | "mac" | null;
  waking: boolean;
  onOpen: () => void;
  onOpenApp: (preferredApp?: string) => void;
  onEdit: (mode: "rename" | "mac" | null) => void;
  onWake: () => void;
  onManageUnlock: () => void;
  onMacError: (msg: string) => void;
  onForget: () => void;
}) {
  const t = useT();
  useSession(session);
  const [macError, setMacError] = useState(false);
  const skippedBlur = useRef(false);
  const editing = editMode !== null;
  const title = deviceTitle(d);
  const quickApps = !application && supportsRemoteAppOs(d.os) ? loadQuickApps(d.code).slice(0, 3) : [];
  // 打开着的可以随时切过去；其余的要等服务器连上、没有正在进行的连接
  const off = disabled && !session;
  const presence = session && session.state === "live" ? classifyDevicePresence(session.systemStatus) : null;
  const presenceLabel = presence
    ? t(
        presence.kind === "uac"
          ? "presence.uac"
          : presence.kind === "locked"
            ? "presence.locked"
            : presence.kind === "active"
              ? "presence.active"
              : "presence.idle",
      )
    : null;
  const status = session
    ? session.state === "live"
      ? t("devices.open")
      : sessionStateText(session)
    : relativeTime(d.lastUsed, Date.now(), getLang() === "zh" ? "zh-CN" : "en");
  const p = d.quality ? matchPreset(d.quality) : null;
  const finishRename = (value: string | null) => {
    if (value !== null) renameDevice(d.code, value);
    onEdit(null);
  };
  const finishMac = (value: string, fromBlur: boolean) => {
    if (skippedBlur.current) {
      skippedBlur.current = false;
      return;
    }
    if (setDeviceMac(d.code, value)) {
      setMacError(false);
      onEdit(null);
      return;
    }
    if (fromBlur) {
      setMacError(false);
      onMacError(t("devices.macInvalid"));
      onEdit(null);
    } else {
      setMacError(true);
    }
  };

  return (
    <div
      role="button"
      tabIndex={0}
      className={`device-item ${session ? "open" : ""} ${off ? "disabled" : ""} ${editing ? "editing" : ""}`}
      title={[title !== d.name && d.name, d.os, fmtCode(d.code), d.mac].filter(Boolean).join(" · ")}
      onClick={() => !off && !editing && onOpen()}
      onKeyDown={(e) => e.key === "Enter" && !off && !editing && onOpen()}
    >
      <span className="avatar">{title.slice(0, 1).toUpperCase()}</span>
      <span className="device-meta">
        {editMode === "rename" ? (
          <input
            className="device-rename"
            autoFocus
            defaultValue={title}
            maxLength={60}
            onClick={(e) => e.stopPropagation()}
            onFocus={(e) => e.target.select()}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") finishRename(e.currentTarget.value);
              else if (e.key === "Escape") finishRename(null);
            }}
            onBlur={(e) => finishRename(e.currentTarget.value)}
          />
        ) : editMode === "mac" ? (
          <input
            className="device-rename"
            autoFocus
            defaultValue={d.mac ?? ""}
            maxLength={32}
            placeholder={t("devices.macPlaceholder")}
            aria-label={t("devices.setMac")}
            onClick={(e) => e.stopPropagation()}
            onFocus={(e) => {
              skippedBlur.current = false;
              e.target.select();
            }}
            onChange={() => macError && setMacError(false)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") finishMac(e.currentTarget.value, false);
              else if (e.key === "Escape") {
                skippedBlur.current = true;
                setMacError(false);
                onEdit(null);
              }
            }}
            onBlur={(e) => finishMac(e.currentTarget.value, true)}
          />
        ) : (
          <span className="device-name">{title}</span>
        )}
        <span className="device-sub">
          {editMode === "mac" && macError ? (
            <span style={{ color: "var(--danger)" }}>{t("devices.macInvalid")}</span>
          ) : (
            <>
              {session && <span className={`dot ${session.state}`} />}
              {fmtCode(d.code)}
              {presence && presenceLabel ? (
                <span className={`presence-badge ${presence.tone}`}>{presenceLabel}</span>
              ) : (
                status && ` · ${status}`
              )}
              {!session && d.quality && ` · ${p ? presetName(p) : t("connect.customQuality")}`}
            </>
          )}
        </span>
        {!editing && quickApps.length > 0 && (
          <span className="device-quick-apps">
            {quickApps.map((qa) => {
              const parsed = parseWindowTitle(qa.windowTitle);
              return (
                <button
                  key={qa.appName}
                  type="button"
                  className="quick-app-pill"
                  disabled={disabled}
                  title={t("apps.quickLaunch", { app: qa.appName })}
                  onClick={(e) => {
                    e.stopPropagation();
                    onOpenApp(qa.appName);
                  }}
                >
                  <span
                    className="quick-app-dot"
                    style={{ "--hue": parsed.hue } as CSSProperties}
                    aria-hidden
                  />
                  <span className="ellipsis">{qa.appName}</span>
                </button>
              );
            })}
          </span>
        )}
      </span>
      {!editing && (
        <span className="device-actions">
          {!application && supportsRemoteAppOs(d.os) && (
            <button
              className="icon-btn subtle"
              title={t("apps.choose")}
              disabled={disabled}
              onClick={(e) => {
                e.stopPropagation();
                onOpenApp();
              }}
            >
              <IconAppWindow size={13} />
            </button>
          )}
          {(api.sendWol || api.wakeRelay) && d.mac && (
            <button
              className="icon-btn subtle"
              title={t("devices.wake", { mac: d.mac })}
              disabled={waking}
              onClick={(e) => {
                e.stopPropagation();
                onWake();
              }}
            >
              <IconBolt size={13} />
            </button>
          )}
          {api.unlockSecretHas && !/linux|ubuntu|debian|fedora|arch/i.test(d.os) && (
            <button
              className="icon-btn subtle"
              title={t("unlock.deviceBtn")}
              onClick={(e) => {
                e.stopPropagation();
                onManageUnlock();
              }}
            >
              <IconKey size={13} />
            </button>
          )}
          {(api.sendWol || api.wakeRelay) && (
            <button
              className="icon-btn subtle"
              title={d.mac ? t("devices.editMac", { mac: d.mac }) : t("devices.setMac")}
              onClick={(e) => {
                e.stopPropagation();
                setMacError(false);
                onEdit("mac");
              }}
            >
              <IconNetwork size={13} />
            </button>
          )}
          <button
            className="icon-btn subtle"
            title={t("devices.rename")}
            onClick={(e) => {
              e.stopPropagation();
              onEdit("rename");
            }}
          >
            <IconPencil size={13} />
          </button>
          <button
            className="icon-btn subtle"
            title={t("devices.forget")}
            onClick={(e) => {
              e.stopPropagation();
              onForget();
            }}
          >
            <IconClose size={13} />
          </button>
        </span>
      )}
    </div>
  );
}
