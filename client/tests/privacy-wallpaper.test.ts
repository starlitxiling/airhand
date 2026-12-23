import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import type { PrivacyWallpaperGallery, PrivacyWallpaperItem } from "../src/lib/api.ts";
import {
  emptyPrivacyWallpaperGallery,
  findActivePrivacyWallpaper,
  formatWallpaperDimensions,
  MAX_PRIVACY_WALLPAPER_BYTES,
  resolvePrivacyWallpaperPreview,
  validateWallpaperUploadFile,
} from "../src/lib/privacy-wallpaper.ts";

const ITEM_A: PrivacyWallpaperItem = {
  path: "/wallpapers/aurora.png",
  name: "aurora.png",
  thumbnailDataUrl: "data:image/jpeg;base64,AAA",
  width: 3840,
  height: 2160,
};

const ITEM_B: PrivacyWallpaperItem = {
  path: "/wallpapers/studio.jpg",
  name: "studio.jpg",
  thumbnailDataUrl: "data:image/jpeg;base64,BBB",
  width: 2560,
  height: 1600,
};

function makeGallery(activePath: string | null, items: PrivacyWallpaperItem[] = [ITEM_A, ITEM_B]): PrivacyWallpaperGallery {
  return {
    supported: true,
    privacyActive: false,
    activePath,
    items,
  };
}

test("findActivePrivacyWallpaper resolves active item or falls back to null for pure black / stale path", () => {
  assert.equal(findActivePrivacyWallpaper(null), null);
  assert.equal(findActivePrivacyWallpaper(emptyPrivacyWallpaperGallery()), null);
  assert.equal(findActivePrivacyWallpaper(makeGallery(null)), null);
  assert.equal(findActivePrivacyWallpaper(makeGallery(ITEM_A.path)), ITEM_A);
  assert.equal(findActivePrivacyWallpaper(makeGallery("/wallpapers/deleted.png")), null);
});

test("resolvePrivacyWallpaperPreview handles pure black active and hover transitions", () => {
  const g = makeGallery(null);

  // 未悬停：当前生效纯黑息屏
  assert.deepEqual(resolvePrivacyWallpaperPreview(g, undefined), {
    kind: "black",
    isActive: true,
    isHoverPreview: false,
  });

  // 悬停纯黑卡片：仍是当前生效，不算临时预览
  assert.deepEqual(resolvePrivacyWallpaperPreview(g, null), {
    kind: "black",
    isActive: true,
    isHoverPreview: false,
  });

  // 悬停历史壁纸：切换为临时预览
  assert.deepEqual(resolvePrivacyWallpaperPreview(g, ITEM_A.path), {
    kind: "wallpaper",
    item: ITEM_A,
    isActive: false,
    isHoverPreview: true,
  });
});

test("resolvePrivacyWallpaperPreview handles wallpaper active, hover preview, and stale hover fallback", () => {
  const g = makeGallery(ITEM_A.path);

  assert.deepEqual(resolvePrivacyWallpaperPreview(g, undefined), {
    kind: "wallpaper",
    item: ITEM_A,
    isActive: true,
    isHoverPreview: false,
  });

  assert.deepEqual(resolvePrivacyWallpaperPreview(g, ITEM_A.path), {
    kind: "wallpaper",
    item: ITEM_A,
    isActive: true,
    isHoverPreview: false,
  });

  // 悬停另一张壁纸
  assert.deepEqual(resolvePrivacyWallpaperPreview(g, ITEM_B.path), {
    kind: "wallpaper",
    item: ITEM_B,
    isActive: false,
    isHoverPreview: true,
  });

  // 悬停纯黑卡片
  assert.deepEqual(resolvePrivacyWallpaperPreview(g, null), {
    kind: "black",
    isActive: false,
    isHoverPreview: true,
  });

  // 悬停刚被删除的壁纸路径：安全回退到当前生效项
  assert.deepEqual(resolvePrivacyWallpaperPreview(g, "/wallpapers/removed.png"), {
    kind: "wallpaper",
    item: ITEM_A,
    isActive: true,
    isHoverPreview: false,
  });
});

test("validateWallpaperUploadFile enforces 32 MiB limit, non-empty size, and image formats", () => {
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "photo.png", size: 1024, type: "image/png" }),
    { ok: true },
  );
  // 恰好 32 MiB 允许通过
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "4k.jpg", size: MAX_PRIVACY_WALLPAPER_BYTES, type: "image/jpeg" }),
    { ok: true },
  );
  // 超过 32 MiB 拦截
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "huge.png", size: MAX_PRIVACY_WALLPAPER_BYTES + 1, type: "image/png" }),
    { ok: false, reason: "tooLarge" },
  );
  // 空文件拦截
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "empty.png", size: 0, type: "image/png" }),
    { ok: false, reason: "empty" },
  );
  // macOS 拖拽 HEIC 时 MIME type 可能为空：按扩展名放行
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "IMG_001.HEIC", size: 4096, type: "" }),
    { ok: true },
  );
  // 非图片拦截
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "notes.txt", size: 120, type: "text/plain" }),
    { ok: false, reason: "unsupportedType" },
  );
  assert.deepEqual(
    validateWallpaperUploadFile({ name: "archive.zip", size: 2048, type: "" }),
    { ok: false, reason: "unsupportedType" },
  );
});

test("formatWallpaperDimensions formats positive dimensions and ignores invalid values", () => {
  assert.equal(formatWallpaperDimensions(3840, 2160), "3840×2160");
  assert.equal(formatWallpaperDimensions(1920.4, 1080.2), "1920×1080");
  assert.equal(formatWallpaperDimensions(0, 1080), "");
  assert.equal(formatWallpaperDimensions(-10, 800), "");
  assert.equal(formatWallpaperDimensions(Number.NaN, 1080), "");
});

test("web backend privacy wallpaper methods return clean unsupported fallbacks", async () => {
  const source = fs
    .readFileSync(new URL("../src/lib/backend/web.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nglobalThis.WebConsole = WebConsole;";
  const sandbox: Record<string, unknown> = {
    ConsoleLink: class {},
  };
  vm.runInNewContext(js, sandbox);
  const WebConsoleCtor = sandbox.WebConsole as { prototype: Record<string, unknown> };
  const backend = Object.create(WebConsoleCtor.prototype) as {
    getPrivacyWallpapers(): Promise<PrivacyWallpaperGallery>;
    selectPrivacyWallpaper(path: string | null): Promise<PrivacyWallpaperGallery>;
    pickPrivacyWallpaper(): Promise<PrivacyWallpaperGallery | null>;
    uploadPrivacyWallpaper(name: string, bytes: Uint8Array): Promise<PrivacyWallpaperGallery>;
    removePrivacyWallpaper(path: string): Promise<PrivacyWallpaperGallery>;
    clearPrivacyWallpaperHistory(): Promise<PrivacyWallpaperGallery>;
    onOpenPrivacyWallpaperModal(cb: () => void): () => void;
  };

  const expected = { supported: false, privacyActive: false, activePath: null, items: [] };
  const plain = (v: unknown) => JSON.parse(JSON.stringify(v));
  assert.deepEqual(plain(await backend.getPrivacyWallpapers()), expected);
  assert.deepEqual(plain(await backend.selectPrivacyWallpaper(null)), expected);
  assert.equal(await backend.pickPrivacyWallpaper(), null);
  assert.deepEqual(plain(await backend.uploadPrivacyWallpaper("a.png", new Uint8Array([1, 2, 3]))), expected);
  assert.deepEqual(plain(await backend.removePrivacyWallpaper("/a.png")), expected);
  assert.deepEqual(plain(await backend.clearPrivacyWallpaperHistory()), expected);
  const unsub = backend.onOpenPrivacyWallpaperModal(() => {});
  assert.equal(typeof unsub, "function");
  unsub();
});

test("tauri backend invokes exact privacy wallpaper commands and event contract", () => {
  const tauriSrc = fs.readFileSync(new URL("../src/lib/backend/tauri.ts", import.meta.url), "utf8");
  for (const cmd of [
    '"privacy_wallpaper_state"',
    '"privacy_wallpaper_select"',
    '"privacy_wallpaper_pick"',
    '"privacy_wallpaper_upload"',
    '"privacy_wallpaper_remove"',
    '"privacy_wallpaper_clear_history"',
    '"airhand://open-privacy-wallpaper-modal"',
  ]) {
    assert.ok(tauriSrc.includes(cmd), `tauri.ts must reference ${cmd}`);
  }
});

test("privacy wallpaper entry is removed from ConnectView and relocated to AppMenu", () => {
  const connectSrc = fs.readFileSync(new URL("../src/components/ConnectView.tsx", import.meta.url), "utf8");
  const appMenuSrc = fs.readFileSync(new URL("../src/components/AppMenu.tsx", import.meta.url), "utf8");
  const cssSrc = fs.readFileSync(new URL("../src/styles.css", import.meta.url), "utf8");

  assert.equal(connectSrc.includes("nt-privacy-"), false, "ConnectView must not render .nt-privacy-* entry");
  assert.equal(connectSrc.includes("getPrivacyWallpapers"), false, "ConnectView must not fetch privacy wallpapers");
  assert.equal(connectSrc.includes("findActivePrivacyWallpaper"), false, "ConnectView must not import unused helper");
  assert.equal(cssSrc.includes(".nt-privacy-"), false, "styles.css must not keep dead .nt-privacy-* rules");

  assert.ok(appMenuSrc.includes('t("privacyGallery.entryTitle")'), "AppMenu must render privacy wallpaper entry");
  assert.match(appMenuSrc, /api\s*\.getPrivacyWallpapers\(\)/, "AppMenu must refresh privacy wallpaper gallery");
  assert.ok(appMenuSrc.includes("store.setPrivacyModalOpen(true)"), "AppMenu must open privacy wallpaper modal");
});
