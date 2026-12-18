import type { ApplicationState } from "./api";

/** 远程应用选择器当前的视图状态：除 `list` 外均不渲染搜索栏与底部打开方式切换条 */
export type AppPickerView = "loading" | "locked" | "empty" | "list";

export function resolvePickerView(
  appState: ApplicationState | null,
  sid: number | null,
  totalWindows: number,
): AppPickerView {
  if (appState === "locked") return "locked";
  if (!appState || sid === null) return "loading";
  if (totalWindows <= 0) return "empty";
  return "list";
}

export interface ParsedWindowTitle {
  primary: string;
  secondary: string | null;
  monogram: string;
  hue: number;
}

const MONOGRAM_HUES = [228, 258, 196, 158, 34, 336, 208, 282] as const;

function hashHue(label: string): number {
  let h = 2166136261;
  const norm = label.toLocaleLowerCase();
  for (let i = 0; i < norm.length; i++) {
    h ^= norm.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return MONOGRAM_HUES[(h >>> 0) % MONOGRAM_HUES.length];
}

function firstMonogram(label: string): string {
  for (const ch of label.trim()) {
    if (ch.trim()) return ch.toLocaleUpperCase();
  }
  return "?";
}

/**
 * 将远端窗口标题拆分为主标签（应用名/主标题）与次标题（文档/会话名），
 * 兼容 macOS 的 `App — Title`、Windows 的 `Title - App` 与单段标题（如 `微信`）。
 */
export function parseWindowTitle(rawTitle: string): ParsedWindowTitle {
  const title = rawTitle.trim();
  if (!title) {
    return { primary: "Window", secondary: null, monogram: "W", hue: MONOGRAM_HUES[0] };
  }

  let primary = title;
  let secondary: string | null = null;

  const emDash = title.indexOf(" — ");
  if (emDash > 0) {
    const left = title.slice(0, emDash).trim();
    const right = title.slice(emDash + 3).trim();
    if (left && right) {
      primary = left;
      secondary = right;
    }
  } else {
    const sep = title.lastIndexOf(" - ") >= 0 ? " - " : title.lastIndexOf(" – ") >= 0 ? " – " : null;
    if (sep) {
      const idx = title.lastIndexOf(sep);
      const left = title.slice(0, idx).trim();
      const right = title.slice(idx + sep.length).trim();
      if (left && right) {
        primary = right;
        secondary = left;
      }
    }
  }

  return {
    primary,
    secondary,
    monogram: firstMonogram(primary),
    hue: hashHue(primary),
  };
}

export function filterWindows<T extends { title: string }>(windows: readonly T[], query: string): T[] {
  const needle = query.trim().toLocaleLowerCase();
  if (!needle) return [...windows];
  return windows.filter((w) => w.title.toLocaleLowerCase().includes(needle));
}

export function clampSelectedIndex(index: number, count: number): number {
  if (count <= 0) return -1;
  if (index < 0) return 0;
  if (index >= count) return count - 1;
  return index;
}

export function moveSelectedIndex(current: number, delta: 1 | -1, count: number): number {
  if (count <= 0) return -1;
  const base = current < 0 || current >= count ? (delta > 0 ? -1 : 0) : current;
  return (base + delta + count) % count;
}

/** 计算“窗口未在前台”浮条当前是否应显示（同一窗口同一次 inactive 期间可临时收起） */
export function shouldShowInactiveChip(
  appState: ApplicationState | null,
  windowId: number | null,
  dismissedWindowId: number | null,
): boolean {
  if (appState !== "inactive") return false;
  if (dismissedWindowId === null) return true;
  return dismissedWindowId !== (windowId ?? -1);
}
