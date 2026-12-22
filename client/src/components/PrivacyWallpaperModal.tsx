// UU 远程风格的防窥隐私屏视觉壁纸画廊弹窗：
// 顶部 16:10 桌面显示器实时预览模型（悬停任意卡片临时预览、移开恢复当前生效项）+ 响应式缩略图网格 + 拖拽/原生文件选择器上传。
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type PrivacyWallpaperGallery } from "../lib/api";
import { t, useT } from "../lib/i18n";
import { errorText } from "../lib/messages";
import {
  formatWallpaperDimensions,
  resolvePrivacyWallpaperPreview,
  validateWallpaperUploadFile,
} from "../lib/privacy-wallpaper";
import { IconCheck, IconClose, IconEyeOff, IconMonitor, IconPlus, IconTrash, IconUpload, IconWarn } from "./Icons";

export function PrivacyWallpaperModal({
  initialGallery = null,
  onGalleryChange,
  onClose,
}: {
  initialGallery?: PrivacyWallpaperGallery | null;
  onGalleryChange?: (gallery: PrivacyWallpaperGallery) => void;
  onClose: () => void;
}) {
  useT();
  const [gallery, setGallery] = useState<PrivacyWallpaperGallery | null>(initialGallery);
  const [loading, setLoading] = useState(initialGallery === null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // undefined = 未悬停（显示当前生效）；null = 悬停纯黑息屏；string = 悬停某张历史壁纸
  const [hoveredPath, setHoveredPath] = useState<string | null | undefined>(undefined);
  const [dragging, setDragging] = useState(false);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const dragDepthRef = useRef(0);
  const busyRef = useRef(busy);
  const supportedRef = useRef(Boolean(gallery?.supported));
  const selectRef = useRef<(path: string | null) => Promise<void>>(async () => {});
  busyRef.current = busy;
  supportedRef.current = Boolean(gallery?.supported);

  const applyGallery = useCallback(
    (next: PrivacyWallpaperGallery) => {
      setGallery(next);
      onGalleryChange?.(next);
    },
    [onGalleryChange],
  );

  // 打开弹窗时刷新一次最新画廊状态（同步托盘菜单或磁盘变更）
  useEffect(() => {
    let alive = true;
    void api
      .getPrivacyWallpapers()
      .then((res) => {
        if (!alive) return;
        applyGallery(res);
      })
      .catch((err) => {
        if (!alive) return;
        setError(errorText(err));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [applyGallery]);

  // Esc 关闭弹窗（处理异步操作期间屏蔽误关）
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !busy) {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [busy, onClose]);

  const handleSelect = async (path: string | null) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      const next = await api.selectPrivacyWallpaper(path);
      applyGallery(next);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };
  selectRef.current = handleSelect;

  // 桌面版启用了 Tauri 原生文件拖放，系统文件拖入弹窗时会绕过 HTML5 onDrop；在此接管原生路径选择。
  useEffect(() => {
    if (!api.onNativeFileDrop) return;
    return api.onNativeFileDrop({
      canDrop: () => !busyRef.current && supportedRef.current,
      onHover: setDragging,
      onDrop: (paths) => {
        if (busyRef.current || !supportedRef.current) return;
        const first = paths[0];
        if (first) void selectRef.current(first).then(() => setHoveredPath(undefined));
      },
    });
  }, []);

  const handleUploadFile = async (file: File) => {
    const check = validateWallpaperUploadFile(file);
    if (!check.ok) {
      setError(
        t(
          check.reason === "tooLarge"
            ? "privacyGallery.errTooLarge"
            : check.reason === "empty"
              ? "privacyGallery.errEmpty"
              : "privacyGallery.errUnsupportedType",
        ),
      );
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const buf = await file.arrayBuffer();
      const next = await api.uploadPrivacyWallpaper(file.name, new Uint8Array(buf));
      applyGallery(next);
      setHoveredPath(undefined);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const handlePickClick = async () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      const res = await api.pickPrivacyWallpaper();
      if (res) {
        applyGallery(res);
        setHoveredPath(undefined);
      }
    } catch (err) {
      // 原生选择器不可用时回退到隐藏文件输入，否则向用户展示明确错误
      const msg = errorText(err);
      if (/not supported|unsupported/i.test(msg) && fileInputRef.current) {
        fileInputRef.current.click();
      } else {
        setError(msg);
      }
    } finally {
      setBusy(false);
    }
  };

  const handleRemove = async (path: string) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      const next = await api.removePrivacyWallpaper(path);
      applyGallery(next);
      if (hoveredPath === path) setHoveredPath(undefined);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const handleClearHistory = async () => {
    if (busy || !gallery || gallery.items.length === 0) return;
    setBusy(true);
    setError(null);
    try {
      const next = await api.clearPrivacyWallpaperHistory();
      applyGallery(next);
      setHoveredPath(undefined);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const preview = resolvePrivacyWallpaperPreview(gallery, hoveredPath);
  const previewDims = preview.kind === "wallpaper" ? formatWallpaperDimensions(preview.item.width, preview.item.height) : "";
  const items = gallery?.items ?? [];
  const activePath = gallery?.activePath ?? null;

  return (
    <div
      className="modal-backdrop"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
    >
      <div
        className="tool-modal pw-modal"
        role="dialog"
        aria-modal="true"
        aria-label={t("privacyGallery.modalTitle")}
      >
        <header className="tool-modal-head">
          <div className="tool-modal-title">
            <IconEyeOff size={18} />
            <span>{t("privacyGallery.modalTitle")}</span>
            {gallery?.privacyActive && (
              <span className="pw-live-pill">
                <span className="dot live" />
                <span>{t("privacyGallery.privacyActiveBadge")}</span>
              </span>
            )}
          </div>
          <button
            type="button"
            className="icon-btn"
            onClick={onClose}
            disabled={busy}
            aria-label={t("session.close")}
          >
            <IconClose size={16} />
          </button>
        </header>

        {error && (
          <div className="tool-banner danger pw-error-banner" role="alert">
            <IconWarn size={15} />
            <span className="pw-error-text">{error}</span>
            <button
              type="button"
              className="icon-btn subtle"
              onClick={() => setError(null)}
              aria-label={t("session.close")}
            >
              <IconClose size={13} />
            </button>
          </div>
        )}

        <div className="pw-body">
          {loading && !gallery ? (
            <div className="ipad-loading muted small pw-loading">
              <span className="spinner" />
              <span>{t("privacyGallery.loading")}</span>
            </div>
          ) : gallery && !gallery.supported ? (
            <div className="pw-unsupported muted small">{t("privacyGallery.unsupported")}</div>
          ) : (
            <>
              {/* 顶部 16:10 桌面显示器实时预览区 */}
              <section className="pw-stage" aria-live="polite">
                <span className={`pw-stage-badge ${preview.isHoverPreview ? "preview" : "active"}`}>
                  {preview.isHoverPreview ? t("privacyGallery.badgePreview") : t("privacyGallery.badgeActive")}
                </span>

                <div className="pw-monitor-wrap">
                  <div className="pw-monitor-bezel">
                    <div
                      className={`pw-monitor-screen ${preview.kind === "black" ? "is-black" : ""}`}
                      data-preview-kind={preview.kind}
                    >
                      {preview.kind === "wallpaper" &&
                        (preview.item.thumbnailDataUrl ? (
                          <img
                            className="pw-monitor-img"
                            src={preview.item.thumbnailDataUrl}
                            alt={preview.item.name}
                            draggable={false}
                          />
                        ) : (
                          <div className="pw-thumb-fallback" aria-hidden>
                            <IconMonitor size={28} />
                          </div>
                        ))}
                    </div>
                    <div className="pw-monitor-chin">
                      <span className={`pw-monitor-led ${preview.kind === "black" ? "off" : ""}`} />
                    </div>
                  </div>
                  <div className="pw-monitor-neck" aria-hidden />
                  <div className="pw-monitor-base" aria-hidden />
                </div>

                <div className="pw-stage-caption">
                  <div
                    className="pw-stage-title ellipsis"
                    title={preview.kind === "wallpaper" ? preview.item.name : t("privacyGallery.pureBlackFullTitle")}
                  >
                    {preview.kind === "wallpaper" ? preview.item.name : t("privacyGallery.pureBlackFullTitle")}
                  </div>
                  <div className="pw-stage-sub muted small">
                    {preview.kind === "black"
                      ? t("privacyGallery.pureBlackCaption")
                      : previewDims
                        ? t("privacyGallery.wallpaperCaption", { dims: previewDims })
                        : t("privacyGallery.wallpaperCaptionNoDims")}
                  </div>
                </div>
              </section>

              {/* 缩略图选择网格 */}
              <section className="pw-grid-section">
                <div className="pw-section-head">
                  <div className="pw-section-title-group">
                    <span className="pw-section-title">{t("privacyGallery.sectionTitle")}</span>
                    {items.length > 0 && (
                      <span className="pw-count-pill">{t("privacyGallery.historyCount", { n: items.length })}</span>
                    )}
                  </div>
                  {items.length > 0 && (
                    <button
                      type="button"
                      className="ghost-btn small danger-text pw-clear-btn"
                      disabled={busy}
                      onClick={() => void handleClearHistory()}
                    >
                      <IconTrash size={13} />
                      <span>{t("privacyGallery.clearHistory")}</span>
                    </button>
                  )}
                </div>

                <div className="pw-grid">
                  {/* 卡片 1：纯黑息屏（像没开机） */}
                  <button
                    type="button"
                    className={`pw-card ${activePath === null ? "active" : ""}`}
                    disabled={busy}
                    aria-pressed={activePath === null}
                    onMouseEnter={() => setHoveredPath(null)}
                    onMouseLeave={() => setHoveredPath(undefined)}
                    onFocus={() => setHoveredPath(null)}
                    onBlur={() => setHoveredPath(undefined)}
                    onClick={() => void handleSelect(null)}
                  >
                    <div className="pw-thumb pw-thumb-black">
                      {activePath === null && (
                        <span className="pw-active-pill">
                          <IconCheck size={11} />
                          <span>{t("privacyGallery.inUse")}</span>
                        </span>
                      )}
                      <span className="pw-off-tag">{t("privacyGallery.pureBlackOffTag")}</span>
                    </div>
                    <div className="pw-card-meta">
                      <span className="pw-card-name ellipsis">{t("privacyGallery.pureBlackTitle")}</span>
                      <span className="pw-card-sub muted small ellipsis">{t("privacyGallery.pureBlackSub")}</span>
                    </div>
                  </button>

                  {/* 历史壁纸缩略图卡片 */}
                  {items.map((item) => {
                    const isActive = activePath === item.path;
                    const dims = formatWallpaperDimensions(item.width, item.height);
                    return (
                      <div
                        key={item.path}
                        role="button"
                        tabIndex={busy ? -1 : 0}
                        aria-disabled={busy}
                        aria-pressed={isActive}
                        className={`pw-card ${isActive ? "active" : ""} ${busy ? "disabled" : ""}`}
                        onMouseEnter={() => setHoveredPath(item.path)}
                        onMouseLeave={() => setHoveredPath(undefined)}
                        onFocus={() => setHoveredPath(item.path)}
                        onBlur={() => setHoveredPath(undefined)}
                        onClick={() => !busy && void handleSelect(item.path)}
                        onKeyDown={(e) => {
                          if (!busy && (e.key === "Enter" || e.key === " ")) {
                            e.preventDefault();
                            void handleSelect(item.path);
                          }
                        }}
                      >
                        <div className="pw-thumb">
                          {item.thumbnailDataUrl ? (
                            <img
                              className="pw-thumb-img"
                              src={item.thumbnailDataUrl}
                              alt={item.name}
                              draggable={false}
                            />
                          ) : (
                            <div className="pw-thumb-fallback" aria-hidden>
                              <IconMonitor size={20} />
                            </div>
                          )}
                          {isActive && (
                            <span className="pw-active-pill">
                              <IconCheck size={11} />
                              <span>{t("privacyGallery.inUse")}</span>
                            </span>
                          )}
                          <button
                            type="button"
                            className="pw-remove-btn"
                            disabled={busy}
                            title={t("privacyGallery.removeItem")}
                            aria-label={t("privacyGallery.removeItem")}
                            onClick={(e) => {
                              e.stopPropagation();
                              void handleRemove(item.path);
                            }}
                          >
                            <IconClose size={12} />
                          </button>
                        </div>
                        <div className="pw-card-meta">
                          <span className="pw-card-name ellipsis" title={item.name}>
                            {item.name}
                          </span>
                          <span className="pw-card-sub muted small ellipsis">
                            {dims || t("privacyGallery.customWallpaper")}
                          </span>
                        </div>
                      </div>
                    );
                  })}

                  {/* 上传自定义壁纸卡片（支持点击调用原生选择器 + 拖拽图片上传） */}
                  <button
                    type="button"
                    className={`pw-card pw-upload-card ${dragging ? "dragging" : ""}`}
                    disabled={busy}
                    onClick={() => void handlePickClick()}
                    onDragEnter={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      dragDepthRef.current += 1;
                      setDragging(true);
                    }}
                    onDragOver={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      e.dataTransfer.dropEffect = "copy";
                    }}
                    onDragLeave={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
                      if (dragDepthRef.current === 0) setDragging(false);
                    }}
                    onDrop={(e) => {
                      e.preventDefault();
                      e.stopPropagation();
                      dragDepthRef.current = 0;
                      setDragging(false);
                      if (busy) return;
                      const file = e.dataTransfer.files?.[0];
                      if (file) void handleUploadFile(file);
                    }}
                  >
                    <div className="pw-thumb pw-thumb-upload">
                      {dragging ? (
                        <>
                          <IconUpload size={22} />
                          <span className="pw-upload-label">{t("privacyGallery.dropHint")}</span>
                        </>
                      ) : (
                        <IconPlus size={24} />
                      )}
                    </div>
                    <div className="pw-card-meta">
                      <span className="pw-card-name ellipsis">{t("privacyGallery.uploadTitle")}</span>
                      <span className="pw-card-sub muted small ellipsis">{t("privacyGallery.uploadSub")}</span>
                    </div>
                  </button>
                </div>

                <input
                  ref={fileInputRef}
                  type="file"
                  accept="image/*"
                  hidden
                  onChange={(e) => {
                    const file = e.target.files?.[0];
                    e.target.value = "";
                    if (file) void handleUploadFile(file);
                  }}
                />
              </section>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
