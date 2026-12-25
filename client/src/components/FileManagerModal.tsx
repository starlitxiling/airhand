// 独立双栏远程文件管理器（免剪贴板、免亮屏）：
// 支持快捷目录/磁盘根切换、路径直达、搜索过滤、新建目录、重命名、安全删除，以及 256 KiB 分块流式上传与下载。
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, type FsItem, type FsRoot } from "../lib/api";
import { base64ToBytes } from "../lib/b64";
import {
  browserFileSource,
  FS_UPLOAD_CHUNK_SIZE,
  joinRemotePath,
  uploadFileAtomically,
} from "../lib/file-upload-staging";
import { t, useT } from "../lib/i18n";
import { errorText } from "../lib/messages";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import {
  IconArrowUp,
  IconCheck,
  IconClose,
  IconDownload,
  IconFile,
  IconFolder,
  IconPencil,
  IconPlus,
  IconRefresh,
  IconSearch,
  IconTrash,
  IconUpload,
  IconWarn,
} from "./Icons";

const CHUNK_SIZE = FS_UPLOAD_CHUNK_SIZE;

function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatTime(ms: number | null): string {
  if (!ms) return "—";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function FileManagerModal({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  useT();
  useSession(s);
  const [roots, setRoots] = useState<FsRoot[]>([]);
  const [sep, setSep] = useState("/");
  const [currentPath, setCurrentPath] = useState("");
  const [pathInput, setPathInput] = useState("");
  const [parentPath, setParentPath] = useState<string | null>(null);
  const [items, setItems] = useState<FsItem[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");

  const [creatingFolder, setCreatingFolder] = useState(false);
  const [newFolderName, setNewFolderName] = useState("");
  const [renamingPath, setRenamingPath] = useState<string | null>(null);
  const [renameValue, setRenameValue] = useState("");
  const [confirmDeletePath, setConfirmDeletePath] = useState<string | null>(null);
  const [busyProgress, setBusyProgress] = useState<{
    kind: "upload" | "download";
    label: string;
    pct: number;
    cancelling?: boolean;
  } | null>(null);
  const uploadInputRef = useRef<HTMLInputElement>(null);
  const abortRef = useRef(false);
  const uploadAbortRef = useRef<AbortController | null>(null);

  const loadDir = useCallback(
    async (targetPath: string, opts?: { preserveError?: boolean }) => {
      if (s.sid === null) return;
      const preserveError = Boolean(opts?.preserveError);
      setLoading(true);
      if (!preserveError) setError(null);
      try {
        const rep = await api.fsListDir(s.sid, targetPath);
        if (rep.error) {
          if (!preserveError) setError(rep.error);
        } else {
          setCurrentPath(rep.path);
          setPathInput(rep.path);
          setParentPath(rep.parent);
          setItems(rep.items);
          setConfirmDeletePath(null);
          setRenamingPath(null);
        }
      } catch (e) {
        if (!preserveError) setError(errorText(e));
      } finally {
        setLoading(false);
      }
    },
    [s],
  );

  useEffect(() => {
    abortRef.current = false;
    if (s.sid === null) return;
    let cancelled = false;
    void (async () => {
      try {
        const r = await api.fsListRoots(s.sid!);
        if (cancelled) return;
        setRoots(r.roots);
        if (r.sep) setSep(r.sep);
        await loadDir(r.home || r.roots[0]?.path || "");
      } catch (e) {
        if (!cancelled) {
          setError(errorText(e));
          setLoading(false);
        }
      }
    })();
    return () => {
      cancelled = true;
      abortRef.current = true;
      uploadAbortRef.current?.abort();
    };
  }, [s.sid, loadDir]);

  const filteredItems = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return items;
    return items.filter((it) => it.name.toLowerCase().includes(q));
  }, [items, filter]);

  const handleCreateFolder = async () => {
    const trimmed = newFolderName.trim();
    if (!trimmed || s.sid === null || s.viewOnly) return;
    setError(null);
    try {
      const target = joinRemotePath(currentPath, sep, trimmed);
      const res = await api.fsMkdir(s.sid, target);
      if (!res.ok) {
        setError(res.error ?? "mkdir failed");
        return;
      }
      setCreatingFolder(false);
      setNewFolderName("");
      await loadDir(currentPath);
    } catch (e) {
      setError(errorText(e));
    }
  };

  const handleRename = async (item: FsItem) => {
    const trimmed = renameValue.trim();
    if (!trimmed || trimmed === item.name || s.sid === null || s.viewOnly) {
      setRenamingPath(null);
      return;
    }
    setError(null);
    try {
      const to = joinRemotePath(currentPath, sep, trimmed);
      const res = await api.fsRename(s.sid, item.path, to);
      if (!res.ok) {
        setError(res.error ?? "rename failed");
        return;
      }
      setRenamingPath(null);
      await loadDir(currentPath);
    } catch (e) {
      setError(errorText(e));
    }
  };

  const handleDelete = async (item: FsItem) => {
    if (s.sid === null || s.viewOnly) return;
    setError(null);
    try {
      const res = await api.fsDelete(s.sid, item.path);
      if (!res.ok) {
        setError(res.error ?? "delete failed");
        return;
      }
      setConfirmDeletePath(null);
      await loadDir(currentPath);
    } catch (e) {
      setError(errorText(e));
    }
  };

  const handleDownload = async (item: FsItem) => {
    if (s.sid === null || item.isDir || busyProgress) return;
    setError(null);
    const sid = s.sid;
    try {
      const chunks: BlobPart[] = [];
      let offset = 0;
      const totalHint = Math.max(1, item.size);
      setBusyProgress({ kind: "download", label: t("fm.downloading", { name: item.name, pct: 0 }), pct: 0 });
      for (;;) {
        if (abortRef.current) return;
        const rep = await api.fsReadChunk(sid, item.path, offset, CHUNK_SIZE);
        if (rep.error) {
          setError(rep.error);
          return;
        }
        const bytes = base64ToBytes(rep.dataB64);
        if (bytes.length > 0) {
          chunks.push(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer);
          offset += bytes.length;
        }
        const denom = Math.max(1, rep.totalSize || totalHint);
        const pct = Math.min(100, Math.round((offset / denom) * 100));
        setBusyProgress({ kind: "download", label: t("fm.downloading", { name: item.name, pct }), pct });
        if (rep.eof || bytes.length === 0) break;
      }
      const blob = new Blob(chunks, { type: "application/octet-stream" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = item.name;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 5_000);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusyProgress(null);
    }
  };

  const handleCancelUpload = () => {
    uploadAbortRef.current?.abort();
    setBusyProgress((prev) => (prev && prev.kind === "upload" ? { ...prev, cancelling: true } : prev));
  };

  const handleUploadFiles = async (files: FileList | null) => {
    if (!files || files.length === 0 || s.sid === null || s.viewOnly || busyProgress) return;
    const sid = s.sid;
    const controller = new AbortController();
    uploadAbortRef.current = controller;
    setError(null);
    let committedAny = false;
    let activeFileName: string | null = null;
    const transport = {
      writeChunk: (path: string, offset: number, truncate: boolean, dataB64: string) =>
        api.fsWriteChunk(sid, path, offset, truncate, dataB64),
      rename: (from: string, to: string) => api.fsRename(sid, from, to),
      delete: (path: string) => api.fsDelete(sid, path),
    };
    try {
      for (const file of Array.from(files)) {
        if (abortRef.current || controller.signal.aborted) break;
        activeFileName = file.name;
        setBusyProgress({
          kind: "upload",
          label: t("fm.uploading", { name: file.name, pct: 0 }),
          pct: 0,
        });
        const result = await uploadFileAtomically({
          cwd: currentPath,
          sep,
          file: browserFileSource(file),
          transport,
          chunkSize: CHUNK_SIZE,
          signal: controller.signal,
          onProgress: (pct) => {
            if (!abortRef.current && !controller.signal.aborted) {
              setBusyProgress({
                kind: "upload",
                label: t("fm.uploading", { name: file.name, pct }),
                pct,
              });
            }
          },
        });
        if (result.status === "cancelled") {
          break;
        }
        committedAny = true;
      }
      if (committedAny && !abortRef.current) {
        await loadDir(currentPath);
      }
    } catch (e) {
      if (!abortRef.current) {
        const rawErr = errorText(e);
        const displayErr =
          activeFileName && !rawErr.includes(activeFileName) ? `${activeFileName}: ${rawErr}` : rawErr;
        if (committedAny) {
          await loadDir(currentPath, { preserveError: true });
        }
        if (!abortRef.current) {
          setError(displayErr);
        }
      }
    } finally {
      if (uploadAbortRef.current === controller) {
        uploadAbortRef.current = null;
      }
      if (!abortRef.current) {
        setBusyProgress(null);
        if (uploadInputRef.current) uploadInputRef.current.value = "";
      }
    }
  };

  return (
    <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="tool-modal fm-modal" role="dialog" aria-label={t("fm.title")}>
        <header className="tool-modal-head">
          <div className="tool-modal-title">
            <IconFolder size={18} />
            <span>{t("fm.title")}</span>
            <span className="muted small">· {s.hostName || s.code}</span>
          </div>
          <button className="icon-btn" onClick={onClose} aria-label="Close">
            <IconClose size={16} />
          </button>
        </header>

        {s.viewOnly && (
          <div className="tool-banner warn">
            <IconWarn size={15} />
            <span>{t("fm.readOnlyHint")}</span>
          </div>
        )}

        <div className="fm-toolbar">
          <button
            className="ghost-btn small"
            title={t("fm.up")}
            disabled={!parentPath || loading}
            onClick={() => parentPath && void loadDir(parentPath)}
          >
            <IconArrowUp size={15} />
          </button>
          <form
            className="fm-path-form"
            onSubmit={(e) => {
              e.preventDefault();
              void loadDir(pathInput.trim());
            }}
          >
            <input
              className="tool-input mono"
              value={pathInput}
              placeholder={t("fm.pathPlaceholder")}
              onChange={(e) => setPathInput(e.target.value)}
            />
          </form>
          <button className="ghost-btn small" title={t("fm.refresh")} disabled={loading} onClick={() => void loadDir(currentPath)}>
            <IconRefresh size={15} />
          </button>
          <div className="fm-search-box">
            <IconSearch size={14} />
            <input
              className="fm-search-input"
              value={filter}
              placeholder={t("fm.search")}
              onChange={(e) => setFilter(e.target.value)}
            />
          </div>
          <button
            className="ghost-btn small"
            disabled={s.viewOnly || loading || Boolean(busyProgress)}
            onClick={() => {
              setCreatingFolder((v) => !v);
              setNewFolderName("");
            }}
          >
            <IconPlus size={15} />
            <span>{t("fm.newFolder")}</span>
          </button>
          <button
            className="primary-btn small"
            disabled={s.viewOnly || loading || Boolean(busyProgress)}
            onClick={() => uploadInputRef.current?.click()}
          >
            <IconUpload size={15} />
            <span>{t("fm.upload")}</span>
          </button>
          <input
            ref={uploadInputRef}
            type="file"
            multiple
            hidden
            onChange={(e) => void handleUploadFiles(e.target.files)}
          />
        </div>

        {creatingFolder && (
          <form
            className="fm-inline-bar"
            onSubmit={(e) => {
              e.preventDefault();
              void handleCreateFolder();
            }}
          >
            <IconFolder size={15} />
            <input
              className="tool-input"
              autoFocus
              value={newFolderName}
              placeholder={t("fm.newFolderPrompt")}
              onChange={(e) => setNewFolderName(e.target.value)}
            />
            <button type="submit" className="primary-btn small" disabled={!newFolderName.trim()}>
              {t("fm.create")}
            </button>
            <button type="button" className="ghost-btn small" onClick={() => setCreatingFolder(false)}>
              {t("confirm.cancel")}
            </button>
          </form>
        )}

        {busyProgress && (
          <div className="fm-progress-bar">
            <div className="fm-progress-meta">
              <span className="small">{busyProgress.label}</span>
              <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                <span className="muted small mono">{busyProgress.pct}%</span>
                {busyProgress.kind === "upload" && (
                  <button
                    type="button"
                    className="ghost-btn small"
                    disabled={busyProgress.cancelling}
                    onClick={handleCancelUpload}
                  >
                    {t("transfer.cancel")}
                  </button>
                )}
              </div>
            </div>
            <div className="transfer-track">
              <div className="transfer-fill" style={{ width: `${busyProgress.pct}%` }} />
            </div>
          </div>
        )}

        {error && (
          <div className="tool-banner danger">
            <IconWarn size={15} />
            <span className="ellipsis">{error}</span>
            <button className="ghost-btn small" onClick={() => setError(null)}>
              ✕
            </button>
          </div>
        )}

        <div className="fm-body">
          <aside className="fm-sidebar">
            {roots.map((r) => (
              <button
                key={r.path}
                className={`fm-root-btn ${currentPath === r.path ? "active" : ""}`}
                onClick={() => void loadDir(r.path)}
                title={r.path}
              >
                <IconFolder size={15} />
                <span className="ellipsis">{r.name}</span>
              </button>
            ))}
          </aside>

          <div className="fm-list-wrap">
            <div className="fm-table-head">
              <span>{t("fm.name")}</span>
              <span>{t("fm.size")}</span>
              <span>{t("fm.modified")}</span>
              <span>{t("fm.actions")}</span>
            </div>
            <div className="fm-table-body">
              {loading ? (
                <div className="fm-empty">
                  <span className="spinner" />
                  <span>{t("fm.loading")}</span>
                </div>
              ) : filteredItems.length === 0 ? (
                <div className="fm-empty muted">{t("fm.empty")}</div>
              ) : (
                filteredItems.map((it) => (
                  <div
                    key={it.path}
                    className={`fm-row ${it.isDir ? "is-dir" : ""}`}
                    onDoubleClick={() => {
                      if (it.isDir) void loadDir(it.path);
                    }}
                  >
                    <div className="fm-col-name">
                      {it.isDir ? <IconFolder size={16} /> : <IconFile size={16} />}
                      {renamingPath === it.path ? (
                        <form
                          className="fm-rename-form"
                          onSubmit={(e) => {
                            e.preventDefault();
                            void handleRename(it);
                          }}
                        >
                          <input
                            className="tool-input small"
                            autoFocus
                            value={renameValue}
                            onChange={(e) => setRenameValue(e.target.value)}
                            onKeyDown={(e) => e.key === "Escape" && setRenamingPath(null)}
                          />
                          <button type="submit" className="icon-btn" title={t("fm.rename")}>
                            <IconCheck size={14} />
                          </button>
                        </form>
                      ) : it.isDir ? (
                        <button className="fm-dir-link ellipsis" onClick={() => void loadDir(it.path)} title={it.name}>
                          {it.name}
                          {it.isSymlink && <span className="fm-badge">↗</span>}
                        </button>
                      ) : (
                        <span className="ellipsis" title={it.name}>
                          {it.name}
                          {it.isSymlink && <span className="fm-badge">↗</span>}
                        </span>
                      )}
                    </div>
                    <span className="fm-col-size mono muted">{it.isDir ? "—" : formatSize(it.size)}</span>
                    <span className="fm-col-time mono muted">{formatTime(it.mtimeMs)}</span>
                    <div className="fm-col-actions">
                      {!it.isDir && (
                        <button
                          className="icon-btn"
                          title={t("fm.download")}
                          disabled={Boolean(busyProgress)}
                          onClick={() => void handleDownload(it)}
                        >
                          <IconDownload size={15} />
                        </button>
                      )}
                      {!s.viewOnly && (
                        <>
                          <button
                            className="icon-btn"
                            title={t("fm.rename")}
                            onClick={() => {
                              setRenamingPath(it.path);
                              setRenameValue(it.name);
                            }}
                          >
                            <IconPencil size={14} />
                          </button>
                          {confirmDeletePath === it.path ? (
                            <button
                              className="danger-pill"
                              onClick={() => void handleDelete(it)}
                            >
                              {t("fm.confirmDelete")}
                            </button>
                          ) : (
                            <button
                              className="icon-btn"
                              title={t("fm.delete")}
                              onClick={() => setConfirmDeletePath(it.path)}
                            >
                              <IconTrash size={14} />
                            </button>
                          )}
                        </>
                      )}
                    </div>
                  </div>
                ))
              )}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
