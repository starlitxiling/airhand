// 端到端加密本地 TCP 端口映射面板（127.0.0.1:<localPort> -> 127.0.0.1:<remotePort>）：
// 支持常用开发端口一键填入、本地随机空闲端口（0）、实时活跃连接数与上下行流量监控。
import { useCallback, useEffect, useState } from "react";
import { api, type PortForwardInfo } from "../lib/api";
import { t, useT } from "../lib/i18n";
import { errorText } from "../lib/messages";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import { IconCheck, IconClose, IconCopy, IconPlus, IconPort, IconTrash, IconWarn } from "./Icons";

const PRESETS: { label: string; port: number }[] = [
  { label: "3000 · Web", port: 3000 },
  { label: "5173 · Vite", port: 5173 },
  { label: "8000 · API", port: 8000 },
  { label: "8080 · HTTP", port: 8080 },
  { label: "8888 · Jupyter", port: 8888 },
  { label: "5432 · Postgres", port: 5432 },
  { label: "6379 · Redis", port: 6379 },
];

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function PortForwardModal({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  useT();
  useSession(s);
  const [rules, setRules] = useState<PortForwardInfo[]>([]);
  const [localPort, setLocalPort] = useState("8080");
  const [remotePort, setRemotePort] = useState("8080");
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<number | null>(null);

  const refresh = useCallback(async () => {
    if (s.sid === null) return;
    try {
      const list = await api.tunnelList(s.sid);
      setRules(list);
    } catch {
      /* session closing */
    }
  }, [s.sid]);

  useEffect(() => {
    void refresh();
    const timer = setInterval(() => void refresh(), 1500);
    return () => clearInterval(timer);
  }, [refresh]);

  const handleAdd = async () => {
    if (s.sid === null || s.viewOnly || adding) return;
    const lp = Number.parseInt(localPort.trim() || "0", 10);
    const rp = Number.parseInt(remotePort.trim(), 10);
    if (Number.isNaN(lp) || lp < 0 || lp > 65535 || Number.isNaN(rp) || rp < 1 || rp > 65535) {
      setError("Port must be between 1 and 65535");
      return;
    }
    setAdding(true);
    setError(null);
    try {
      await api.tunnelAdd(s.sid, lp, rp, "127.0.0.1");
      await refresh();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setAdding(false);
    }
  };

  const handleRemove = async (id: number) => {
    if (s.sid === null) return;
    try {
      await api.tunnelRemove(s.sid, id);
      await refresh();
    } catch (e) {
      setError(errorText(e));
    }
  };

  const copyUrl = async (r: PortForwardInfo) => {
    const url = `http://127.0.0.1:${r.localPort}`;
    try {
      await navigator.clipboard.writeText(url);
      setCopiedId(r.id);
      setTimeout(() => setCopiedId((cur) => (cur === r.id ? null : cur)), 1500);
    } catch {
      /* ignore */
    }
  };

  return (
    <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="tool-modal pf-modal" role="dialog" aria-label={t("pf.title")}>
        <header className="tool-modal-head">
          <div className="tool-modal-title">
            <IconPort size={18} />
            <div>
              <div>{t("pf.title")}</div>
              <div className="muted small" style={{ fontWeight: 400 }}>{t("pf.subtitle")}</div>
            </div>
          </div>
          <button className="icon-btn" onClick={onClose} aria-label="Close">
            <IconClose size={16} />
          </button>
        </header>

        <div className="pf-body">
          <form
            className="pf-form"
            onSubmit={(e) => {
              e.preventDefault();
              void handleAdd();
            }}
          >
            <label className="pf-field">
              <span className="muted small">{t("pf.localPort")}</span>
              <input
                className="tool-input mono"
                inputMode="numeric"
                value={localPort}
                disabled={s.viewOnly}
                onChange={(e) => setLocalPort(e.target.value.replace(/\D/g, "").slice(0, 5))}
              />
            </label>
            <span className="pf-arrow muted">→</span>
            <label className="pf-field">
              <span className="muted small">{t("pf.remotePort")}</span>
              <input
                className="tool-input mono"
                inputMode="numeric"
                value={remotePort}
                disabled={s.viewOnly}
                onChange={(e) => setRemotePort(e.target.value.replace(/\D/g, "").slice(0, 5))}
              />
            </label>
            <button type="submit" className="primary-btn small pf-add-btn" disabled={s.viewOnly || adding}>
              <IconPlus size={15} />
              <span>{t("pf.add")}</span>
            </button>
          </form>

          <div className="pf-presets">
            <span className="muted small">{t("pf.presets")}:</span>
            {PRESETS.map((p) => (
              <button
                key={p.port}
                type="button"
                className="term-key-pill"
                disabled={s.viewOnly}
                onClick={() => {
                  setLocalPort(String(p.port));
                  setRemotePort(String(p.port));
                }}
              >
                {p.label}
              </button>
            ))}
          </div>

          {error && (
            <div className="tool-banner danger">
              <IconWarn size={15} />
              <span>{error}</span>
            </div>
          )}

          <div className="pf-section-title muted small">{t("pf.activeList")}</div>
          <div className="pf-list">
            {rules.length === 0 ? (
              <div className="pf-empty muted">{t("pf.empty")}</div>
            ) : (
              rules.map((r) => (
                <div key={r.id} className="pf-row">
                  <div className="pf-route mono">
                    <span className="pf-endpoint">127.0.0.1:{r.localPort}</span>
                    <span className="muted">→</span>
                    <span>
                      {r.remoteHost}:{r.remotePort}
                    </span>
                  </div>
                  <div className="pf-metrics muted small mono">
                    <span className={r.activeConns > 0 ? "pf-live" : ""}>
                      {t("pf.conns", { n: r.activeConns })}
                    </span>
                    <span>↑ {fmtBytes(r.bytesUp)}</span>
                    <span>↓ {fmtBytes(r.bytesDown)}</span>
                  </div>
                  <div className="pf-row-actions">
                    <button className="ghost-btn small" onClick={() => void copyUrl(r)}>
                      {copiedId === r.id ? <IconCheck size={14} /> : <IconCopy size={14} />}
                      <span>{t("pf.copyUrl")}</span>
                    </button>
                    <button className="ghost-btn small danger-text" onClick={() => void handleRemove(r.id)}>
                      <IconTrash size={14} />
                      <span>{t("pf.remove")}</span>
                    </button>
                  </div>
                </div>
              ))
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
