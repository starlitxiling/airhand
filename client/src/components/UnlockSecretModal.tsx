// 加密锁屏密码 / 手机 PIN 配置弹窗（桌面版专用）：
// 凭据仅在点击保存时经 Tauri IPC 写入 Rust 本机加密库（DPAPI / 硬件绑定 AES-256-GCM），绝不读取或回显明文。
import { useState } from "react";
import { api } from "../lib/api";
import { t, useT } from "../lib/i18n";
import { IconClose, IconEye, IconEyeOff, IconKey, IconShieldCheck, IconTrash } from "./Icons";

export function UnlockSecretModal({
  code,
  hostTitle,
  isAndroid,
  hasSecret,
  autoUnlock,
  onToggleAutoUnlock,
  onSaved,
  onDeleted,
  onClose,
}: {
  code: string;
  hostTitle: string;
  isAndroid: boolean;
  hasSecret: boolean;
  autoUnlock?: boolean;
  onToggleAutoUnlock?: (enabled: boolean) => void;
  onSaved: () => void;
  onDeleted: () => void;
  onClose: () => void;
}) {
  useT();
  const [secret, setSecret] = useState("");
  const [reveal, setReveal] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!api.unlockSecretSave || !secret) return;
    setBusy(true);
    setError(null);
    try {
      await api.unlockSecretSave(code, secret);
      setSecret("");
      onSaved();
      onClose();
    } catch (err) {
      const msg =
        typeof err === "object" && err !== null && "detail" in err
          ? String((err as { detail?: unknown }).detail ?? "")
          : err instanceof Error
            ? err.message
            : String(err);
      setError(msg || "failed");
    } finally {
      setBusy(false);
    }
  };

  const handleDelete = async () => {
    if (!api.unlockSecretDelete) return;
    setBusy(true);
    setError(null);
    try {
      await api.unlockSecretDelete(code);
      setSecret("");
      onDeleted();
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className="modal-backdrop"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
    >
      <div className="modal-card unlock-modal" role="dialog" aria-modal="true">
        <div className="modal-head">
          <div className="modal-title-row">
            <IconKey size={18} />
            <h3>{t(isAndroid ? "unlock.modalTitlePhone" : "unlock.modalTitle", { host: hostTitle })}</h3>
          </div>
          <button className="icon-btn" onClick={onClose} disabled={busy} aria-label="Close">
            <IconClose size={16} />
          </button>
        </div>

        <div className="unlock-sec-banner">
          <IconShieldCheck size={16} />
          <span>{t(isAndroid ? "unlock.securityNotePhone" : "unlock.securityNote")}</span>
        </div>

        {hasSecret && (
          <div className="unlock-saved-note">
            <span className="dot live" />
            <span>{t("unlock.savedBadge")}</span>
          </div>
        )}

        <form onSubmit={(e) => void handleSave(e)} className="unlock-form">
          <label className="field-label">{t("unlock.inputLabel")}</label>
          <div className="unlock-input-row">
            <input
              type={reveal ? "text" : "password"}
              className="tool-input"
              value={secret}
              onChange={(e) => setSecret(e.target.value)}
              placeholder={t(isAndroid ? "unlock.inputPlaceholderPhone" : "unlock.inputPlaceholder")}
              autoComplete="new-password"
              autoCorrect="off"
              autoCapitalize="off"
              spellCheck={false}
              autoFocus
            />
            <button
              type="button"
              className="icon-btn"
              title={reveal ? "Hide" : "Show"}
              onClick={() => setReveal((v) => !v)}
            >
              {reveal ? <IconEyeOff size={16} /> : <IconEye size={16} />}
            </button>
          </div>

          {!isAndroid && onToggleAutoUnlock && (
            <label className="unlock-auto-row">
              <div>
                <div className="unlock-auto-title">{t("unlock.autoConnectLabel")}</div>
                <div className="muted small">{t("unlock.autoConnectHint")}</div>
              </div>
              <input
                type="checkbox"
                className="switch"
                checked={Boolean(autoUnlock)}
                onChange={(e) => onToggleAutoUnlock(e.target.checked)}
              />
            </label>
          )}

          {error && <div className="unlock-err">{error}</div>}

          <div className="modal-actions unlock-actions">
            {hasSecret && (
              <button
                type="button"
                className="ghost-btn danger-text small"
                disabled={busy}
                onClick={() => void handleDelete()}
              >
                <IconTrash size={14} />
                {t("unlock.delete")}
              </button>
            )}
            <div style={{ flex: 1 }} />
            <button type="button" className="ghost-btn small" disabled={busy} onClick={onClose}>
              {t("confirm.cancel")}
            </button>
            <button type="submit" className="primary-btn small" disabled={busy || !secret}>
              <IconKey size={14} />
              {t("unlock.save")}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
