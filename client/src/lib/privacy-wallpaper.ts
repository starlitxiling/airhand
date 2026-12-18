// 防窥隐私屏背景画廊的状态辅助与上传前校验逻辑（纯函数，便于单测复用）。
import type { PrivacyWallpaperGallery, PrivacyWallpaperItem } from "./api";

/** 与 Rust 端 MAX_WALLPAPER_FILE_BYTES 一致（32 MiB） */
export const MAX_PRIVACY_WALLPAPER_BYTES = 32 * 1024 * 1024;

const IMAGE_EXTENSIONS = new Set([
  ".png",
  ".jpg",
  ".jpeg",
  ".webp",
  ".bmp",
  ".gif",
  ".heic",
  ".heif",
  ".tif",
  ".tiff",
  ".avif",
]);

export function emptyPrivacyWallpaperGallery(): PrivacyWallpaperGallery {
  return {
    supported: false,
    privacyActive: false,
    activePath: null,
    items: [],
  };
}

/** 找到当前生效的壁纸项；纯黑息屏（activePath === null）或未匹配到时返回 null */
export function findActivePrivacyWallpaper(gallery: PrivacyWallpaperGallery | null): PrivacyWallpaperItem | null {
  if (!gallery || !gallery.activePath) return null;
  return gallery.items.find((item) => item.path === gallery.activePath) ?? null;
}

export type PrivacyWallpaperPreviewTarget =
  | { kind: "black"; isActive: boolean; isHoverPreview: boolean }
  | { kind: "wallpaper"; item: PrivacyWallpaperItem; isActive: boolean; isHoverPreview: boolean };

/**
 * 解析顶部显示器模型当前要预览的目标：
 * - `hoveredPath === undefined`：未悬停任何卡片，展示当前生效项；
 * - `hoveredPath === null`：悬停「纯黑息屏」卡片；
 * - `typeof hoveredPath === "string"`：悬停某张历史壁纸卡片（若该卡刚被删除则回退到当前生效项）。
 */
export function resolvePrivacyWallpaperPreview(
  gallery: PrivacyWallpaperGallery | null,
  hoveredPath: string | null | undefined,
): PrivacyWallpaperPreviewTarget {
  const activeItem = findActivePrivacyWallpaper(gallery);
  const activeIsBlack = activeItem === null;

  if (hoveredPath === null) {
    return {
      kind: "black",
      isActive: activeIsBlack,
      isHoverPreview: !activeIsBlack,
    };
  }

  if (typeof hoveredPath === "string" && gallery) {
    const hoveredItem = gallery.items.find((item) => item.path === hoveredPath);
    if (hoveredItem) {
      const isActive = gallery.activePath === hoveredItem.path;
      return {
        kind: "wallpaper",
        item: hoveredItem,
        isActive,
        isHoverPreview: !isActive,
      };
    }
  }

  if (activeItem) {
    return {
      kind: "wallpaper",
      item: activeItem,
      isActive: true,
      isHoverPreview: false,
    };
  }

  return {
    kind: "black",
    isActive: true,
    isHoverPreview: false,
  };
}

export type WallpaperUploadValidation =
  | { ok: true }
  | { ok: false; reason: "empty" | "tooLarge" | "unsupportedType" };

function hasImageExtension(name: string): boolean {
  const dot = name.lastIndexOf(".");
  if (dot < 0) return false;
  return IMAGE_EXTENSIONS.has(name.slice(dot).toLowerCase());
}

/** 上传前校验：空文件、超过 32 MiB 或明显非图片类型直接拦截提示 */
export function validateWallpaperUploadFile(file: {
  name: string;
  size: number;
  type?: string;
}): WallpaperUploadValidation {
  if (!Number.isFinite(file.size) || file.size <= 0) {
    return { ok: false, reason: "empty" };
  }
  if (file.size > MAX_PRIVACY_WALLPAPER_BYTES) {
    return { ok: false, reason: "tooLarge" };
  }
  const mime = (file.type ?? "").trim().toLowerCase();
  if (mime) {
    if (mime.startsWith("image/")) return { ok: true };
    if (hasImageExtension(file.name)) return { ok: true };
    return { ok: false, reason: "unsupportedType" };
  }
  // 某些系统拖拽（如 macOS HEIC）可能不填 MIME type，按扩展名放行
  if (hasImageExtension(file.name)) return { ok: true };
  return { ok: false, reason: "unsupportedType" };
}

export function formatWallpaperDimensions(width: number, height: number): string {
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
    return "";
  }
  return `${Math.round(width)}×${Math.round(height)}`;
}
