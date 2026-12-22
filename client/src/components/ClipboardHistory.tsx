// 多设备剪贴板历史（桌面版内存环形列表，挂在 SessionView 的剪贴板下拉菜单内）。
import { useCallback, useEffect, useRef, useState } from "react";
import { api, toProblem, type ClipboardHistoryEntry } from "../lib/api";
import { t, useT } from "../lib/i18n";
import { problemText } from "../lib/messages";
import type { RemoteSession } from "../lib/session";
import { IconCheck, IconClose, IconPin, IconTrash } from "./Icons";

export function ClipboardHistory({
  s,
  onFeedback,
}: {
  s: RemoteSession;
  onFeedback: (msg: string) => void;
}) {
  useT();
  const [entries, setEntries] = useState<ClipboardHistoryEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [copiedId, setCopiedId] = useState<number | null>(null);
  const copiedTimer = useRef<number | null>(null);

  const refresh = useCallback(async () => {
    if (!api.clipboardHistoryList) return;
    try {
      const list = await api.clipboardHistoryList();
      setEntries(list);
    } catch (err) {
      onFeedback(problemText(toProblem(err)));
    } finally {
      setLoading(false);
    }
  }, [onFeedback]);

  useEffect(() => {
    void refresh();
    return () => {
      if (copiedTimer.current !== null) window.clearTimeout(copiedTimer.current);
    };
  }, [refresh]);

  const applyEntry = async (entry: ClipboardHistoryEntry) => {
    if (!api.clipboardHistoryApply) return;
    try {
      await api.clipboardHistoryApply(entry.id, s.state === "live" && s.sid !== null ? s.sid : undefined);
      setCopiedId(entry.id);
      if (copiedTimer.current !== null) window.clearTimeout(copiedTimer.current);
      copiedTimer.current = window.setTimeout(() => setCopiedId(null), 1500);
      void refresh();
    } catch (err) {
      onFeedback(problemText(toProblem(err)));
    }
  };

  const togglePin = async (entry: ClipboardHistoryEntry) => {
    if (!api.clipboardHistoryPin) return;
    try {
      await api.clipboardHistoryPin(entry.id, !entry.pinned);
      void refresh();
    } catch (err) {
      onFeedback(problemText(toProblem(err)));
    }
  };

  const removeEntry = async (entry: ClipboardHistoryEntry) => {
    if (!api.clipboardHistoryRemove) return;
    try {
      await api.clipboardHistoryRemove(entry.id);
      void refresh();
    } catch (err) {
      onFeedback(problemText(toProblem(err)));
    }
  };

  const clearUnpinned = async () => {
    if (!api.clipboardHistoryClear) return;
    try {
      await api.clipboardHistoryClear();
      void refresh();
    } catch (err) {
      onFeedback(problemText(toProblem(err)));
    }
  };

  const hasUnpinned = entries.some((e) => !e.pinned);

  return (
    <div className="clip-hist">
      <div className="clip-hist-head">
        <span className="clip-hist-title">
          {t("clipHistory.title")}
          {entries.length > 0 && <span className="clip-hist-count">{entries.length}</span>}
        </span>
        <button
          type="button"
          className="clip-hist-clear"
          disabled={!hasUnpinned}
          title={t("clipHistory.clearHint")}
          onClick={() => void clearUnpinned()}
        >
          <IconTrash size={12} />
          <span>{t("clipHistory.clear")}</span>
        </button>
      </div>
      <div className="clip-hist-list" role="list">
        {loading ? (
          <div className="clip-hist-empty muted small">{t("clipHistory.loading")}</div>
        ) : entries.length === 0 ? (
          <div className="clip-hist-empty muted small">{t("clipHistory.empty")}</div>
        ) : (
          entries.map((entry) => {
            const copied = copiedId === entry.id;
            return (
              <div
                key={entry.id}
                role="listitem"
                className={`clip-hist-row ${entry.pinned ? "pinned" : ""} ${copied ? "copied" : ""}`}
              >
                <button
                  type="button"
                  className="clip-hist-main"
                  title={t("clipHistory.applyHint")}
                  onClick={() => void applyEntry(entry)}
                >
                  <span className="clip-hist-meta">
                    <span className={`clip-hist-src ${entry.source}`}>
                      {entry.source === "local" ? t("clipHistory.local") : t("clipHistory.remote")}
                    </span>
                    <span className="clip-hist-chars">{t("clipHistory.chars", { n: entry.charLen })}</span>
                    {copied && (
                      <span className="clip-hist-copied">
                        <IconCheck size={11} />
                        {t("clipHistory.copied")}
                      </span>
                    )}
                  </span>
                  <span className="clip-hist-preview">{entry.preview}</span>
                </button>
                <span className="clip-hist-actions">
                  <button
                    type="button"
                    className={`clip-hist-act ${entry.pinned ? "on" : ""}`}
                    title={entry.pinned ? t("clipHistory.unpin") : t("clipHistory.pin")}
                    aria-label={entry.pinned ? t("clipHistory.unpin") : t("clipHistory.pin")}
                    onClick={() => void togglePin(entry)}
                  >
                    <IconPin size={12} />
                  </button>
                  <button
                    type="button"
                    className="clip-hist-act danger"
                    title={t("clipHistory.remove")}
                    aria-label={t("clipHistory.remove")}
                    onClick={() => void removeEntry(entry)}
                  >
                    <IconClose size={12} />
                  </button>
                </span>
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
