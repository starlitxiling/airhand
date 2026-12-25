// Cross-device workspaces and per-device remote application quick-launch shortcuts.
// Persisted client-side in localStorage (`airhand.workspaces` and `airhand.quick_apps`) with
// zero protocol breakage.
import type { AppWindow, QualitySettings, SavedDevice } from "./api";
import { parseWindowTitle } from "./app-picker.ts";
import { deviceTitle, fmtCode } from "./devices.ts";
import { matchPreset, type PresetId } from "./presets.ts";

const QUICK_APPS_KEY = "airhand.quick_apps";
const APP_WINDOW_SIZES_KEY = "airhand.app_window_sizes";
const WORKSPACES_KEY = "airhand.workspaces";
const MAX_QUICK_APPS = 4;
const MAX_APP_WINDOW_SIZES = 32;
const MIN_APP_WINDOW_EDGE_PT = 120;
const MIN_APP_WINDOW_AREA = MIN_APP_WINDOW_EDGE_PT * MIN_APP_WINDOW_EDGE_PT;
const MAX_APP_WINDOW_AREA = 16_384 * 16_384;
const MAX_WORKSPACES = 8;
const MAX_WORKSPACE_ITEMS = 8;
const VALID_PRESETS = new Set<PresetId>(["saver", "balanced", "smooth", "hd", "native"]);

export interface QuickAppEntry {
  appName: string;
  windowTitle: string;
  pinned?: boolean;
  lastUsed: number;
}

export interface WorkspaceItem {
  code: string;
  name: string;
  hostKey?: string | null;
  mode: "desktop" | "application";
  preferredApp?: string | null;
  preset?: PresetId | null;
}

export interface Workspace {
  id: string;
  name: string;
  updatedAt: number;
  items: WorkspaceItem[];
}

function normalizeCode(raw: string): string {
  return raw.replace(/\D/g, "");
}

function readStorage(key: string): unknown {
  try {
    const raw = globalThis.localStorage?.getItem(key);
    if (!raw) return null;
    return JSON.parse(raw);
  } catch (err) {
    console.warn(`[workspaces] failed to read ${key}:`, err);
    return null;
  }
}

function writeStorage(key: string, value: unknown): void {
  try {
    globalThis.localStorage?.setItem(key, JSON.stringify(value));
  } catch (err) {
    console.warn(`[workspaces] failed to write ${key}:`, err);
  }
}

function sanitizeQuickApp(raw: unknown): QuickAppEntry | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const appName = typeof obj.appName === "string" ? obj.appName.trim() : "";
  const windowTitle = typeof obj.windowTitle === "string" ? obj.windowTitle.trim() : appName;
  const lastUsed = typeof obj.lastUsed === "number" && Number.isFinite(obj.lastUsed) ? obj.lastUsed : 0;
  if (!appName || !windowTitle) return null;
  return {
    appName,
    windowTitle,
    ...(obj.pinned === true ? { pinned: true } : {}),
    lastUsed,
  };
}

function sortAndCapQuickApps(entries: QuickAppEntry[]): QuickAppEntry[] {
  const sorted = [...entries].sort((a, b) => {
    const pinDiff = Number(Boolean(b.pinned)) - Number(Boolean(a.pinned));
    if (pinDiff !== 0) return pinDiff;
    return b.lastUsed - a.lastUsed;
  });
  return sorted.slice(0, MAX_QUICK_APPS);
}

function readQuickAppMap(): Record<string, QuickAppEntry[]> {
  const parsed = readStorage(QUICK_APPS_KEY);
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
  const map: Record<string, QuickAppEntry[]> = {};
  for (const [rawCode, list] of Object.entries(parsed as Record<string, unknown>)) {
    const code = normalizeCode(rawCode);
    if (!code || !Array.isArray(list)) continue;
    const valid = list.map(sanitizeQuickApp).filter((x): x is QuickAppEntry => x !== null);
    if (valid.length > 0) map[code] = sortAndCapQuickApps(valid);
  }
  return map;
}

function saveQuickAppMap(map: Record<string, QuickAppEntry[]>): void {
  writeStorage(QUICK_APPS_KEY, map);
}

export function loadQuickApps(code: string): QuickAppEntry[] {
  const key = normalizeCode(code);
  if (!key) return [];
  return readQuickAppMap()[key] ?? [];
}

/** Records a launched remote window into `airhand.quick_apps` for its host device. */
export function recordQuickApp(code: string, windowTitle: string, now = Date.now()): QuickAppEntry[] {
  const key = normalizeCode(code);
  const title = windowTitle.trim();
  if (!key || !title) return [];
  const appName = parseWindowTitle(title).primary.trim();
  if (!appName) return [];
  const map = readQuickAppMap();
  const current = map[key] ?? [];
  const needle = appName.toLocaleLowerCase();
  const existing = current.find((e) => e.appName.toLocaleLowerCase() === needle);
  const entry: QuickAppEntry = {
    appName: existing?.appName ?? appName,
    windowTitle: title,
    ...(existing?.pinned ? { pinned: true } : {}),
    lastUsed: now,
  };
  const next = sortAndCapQuickApps([
    entry,
    ...current.filter((e) => e.appName.toLocaleLowerCase() !== needle),
  ]);
  map[key] = next;
  saveQuickAppMap(map);
  return next;
}

/** Pins or unpins a remote application shortcut for the given device. */
export function togglePinQuickApp(code: string, windowTitle: string, now = Date.now()): QuickAppEntry[] {
  const key = normalizeCode(code);
  const title = windowTitle.trim();
  if (!key || !title) return [];
  const appName = parseWindowTitle(title).primary.trim();
  if (!appName) return [];
  const map = readQuickAppMap();
  const current = map[key] ?? [];
  const needle = appName.toLocaleLowerCase();
  const existing = current.find((e) => e.appName.toLocaleLowerCase() === needle);
  const pinned = !existing?.pinned;
  const entry: QuickAppEntry = {
    appName: existing?.appName ?? appName,
    windowTitle: existing ? existing.windowTitle : title,
    ...(pinned ? { pinned: true } : {}),
    lastUsed: existing?.lastUsed ?? now,
  };
  const next = sortAndCapQuickApps([
    entry,
    ...current.filter((e) => e.appName.toLocaleLowerCase() !== needle),
  ]);
  map[key] = next;
  saveQuickAppMap(map);
  return next;
}

interface AppWindowSizeEntry {
  area: number;
  updatedAt: number;
}

function appWindowSizeKey(code: string, windowTitle: string): string | null {
  const normCode = normalizeCode(code);
  const title = windowTitle.trim();
  if (!normCode || !title) return null;
  const appName = parseWindowTitle(title).primary.trim().toLocaleLowerCase();
  if (!appName) return null;
  return `${normCode}:${appName}`;
}

function readAppWindowSizeMap(): Record<string, AppWindowSizeEntry> {
  const parsed = readStorage(APP_WINDOW_SIZES_KEY);
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
  const entries: Array<[string, AppWindowSizeEntry]> = [];
  for (const [k, raw] of Object.entries(parsed as Record<string, unknown>)) {
    const colon = k.indexOf(":");
    if (colon <= 0 || colon >= k.length - 1 || !raw || typeof raw !== "object") continue;
    const normCode = normalizeCode(k.slice(0, colon));
    const appKey = k.slice(colon + 1).trim().toLocaleLowerCase();
    if (!normCode || !appKey) continue;
    const obj = raw as Record<string, unknown>;
    const area = typeof obj.area === "number" && Number.isFinite(obj.area) ? Math.round(obj.area) : 0;
    const updatedAt =
      typeof obj.updatedAt === "number" && Number.isFinite(obj.updatedAt) ? obj.updatedAt : 0;
    if (area < MIN_APP_WINDOW_AREA || area > MAX_APP_WINDOW_AREA) continue;
    entries.push([`${normCode}:${appKey}`, { area, updatedAt }]);
  }
  entries.sort((a, b) => b[1].updatedAt - a[1].updatedAt);
  return Object.fromEntries(entries.slice(0, MAX_APP_WINDOW_SIZES));
}

/** Loads the user's remembered logical window area (`logicalW * logicalH`) for `(code, appName)`. */
export function loadAppWindowArea(code: string, windowTitle: string): number | null {
  const key = appWindowSizeKey(code, windowTitle);
  if (!key) return null;
  return readAppWindowSizeMap()[key]?.area ?? null;
}

/** Records a user-driven remote application popout resize (`logicalW * logicalH`) in `localStorage`. */
export function recordAppWindowSize(
  code: string,
  windowTitle: string,
  logicalW: number,
  logicalH: number,
  now = Date.now(),
): number | null {
  const key = appWindowSizeKey(code, windowTitle);
  if (
    !key ||
    !Number.isFinite(logicalW) ||
    !Number.isFinite(logicalH) ||
    logicalW < MIN_APP_WINDOW_EDGE_PT ||
    logicalH < MIN_APP_WINDOW_EDGE_PT
  ) {
    return null;
  }
  const area = Math.round(logicalW * logicalH);
  if (area < MIN_APP_WINDOW_AREA || area > MAX_APP_WINDOW_AREA) return null;
  const current = readAppWindowSizeMap();
  current[key] = { area, updatedAt: now };
  const next = Object.fromEntries(
    Object.entries(current)
      .sort((a, b) => b[1].updatedAt - a[1].updatedAt)
      .slice(0, MAX_APP_WINDOW_SIZES),
  );
  writeStorage(APP_WINDOW_SIZES_KEY, next);
  return area;
}

/**
 * Matches a preferred application name or window title against open remote windows:
 * 1. Exact trimmed case-insensitive match against `window.title`.
 * 2. Exact trimmed case-insensitive match against `parseWindowTitle(window.title).primary`
 *    (returns the first/frontmost matching window when multiple windows share an app).
 */
export function matchPreferredAppWindow(
  windows: readonly AppWindow[],
  preferredApp: string,
): AppWindow | null {
  const needle = preferredApp.trim().toLocaleLowerCase();
  if (!needle || windows.length === 0) return null;
  const exactTitle = windows.find((w) => w.title.trim().toLocaleLowerCase() === needle);
  if (exactTitle) return exactTitle;
  const byApp = windows.find((w) => parseWindowTitle(w.title).primary.trim().toLocaleLowerCase() === needle);
  return byApp ?? null;
}

function sanitizeWorkspaceItem(raw: unknown): WorkspaceItem | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const code = typeof obj.code === "string" ? normalizeCode(obj.code) : "";
  if (code.length !== 6) return null;
  const mode = obj.mode === "application" ? "application" : "desktop";
  const name = typeof obj.name === "string" && obj.name.trim() ? obj.name.trim() : fmtCode(code);
  const hostKey = typeof obj.hostKey === "string" && obj.hostKey.trim() ? obj.hostKey.trim() : null;
  const preferredApp =
    mode === "application" && typeof obj.preferredApp === "string" && obj.preferredApp.trim()
      ? obj.preferredApp.trim()
      : null;
  const preset =
    typeof obj.preset === "string" && VALID_PRESETS.has(obj.preset as PresetId)
      ? (obj.preset as PresetId)
      : null;
  return {
    code,
    name,
    ...(hostKey ? { hostKey } : {}),
    mode,
    ...(preferredApp ? { preferredApp } : {}),
    ...(preset ? { preset } : {}),
  };
}

function dedupWorkspaceItems(items: readonly WorkspaceItem[]): WorkspaceItem[] {
  const seen = new Set<string>();
  const out: WorkspaceItem[] = [];
  for (const raw of items) {
    const item = sanitizeWorkspaceItem(raw);
    if (!item) continue;
    const key = `${item.code}:${item.mode}:${(item.preferredApp ?? "").toLocaleLowerCase()}`;
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(item);
    if (out.length >= MAX_WORKSPACE_ITEMS) break;
  }
  return out;
}

function sanitizeWorkspace(raw: unknown): Workspace | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const id = typeof obj.id === "string" ? obj.id.trim() : "";
  const name = typeof obj.name === "string" ? obj.name.trim() : "";
  const updatedAt =
    typeof obj.updatedAt === "number" && Number.isFinite(obj.updatedAt) ? obj.updatedAt : 0;
  if (!id || !name || !Array.isArray(obj.items)) return null;
  const items = dedupWorkspaceItems(obj.items as WorkspaceItem[]);
  if (items.length === 0) return null;
  return { id, name, updatedAt, items };
}

export function loadWorkspaces(): Workspace[] {
  const parsed = readStorage(WORKSPACES_KEY);
  if (!Array.isArray(parsed)) return [];
  return parsed
    .map(sanitizeWorkspace)
    .filter((x): x is Workspace => x !== null)
    .sort((a, b) => b.updatedAt - a.updatedAt)
    .slice(0, MAX_WORKSPACES);
}

function nextWorkspaceId(existing: readonly Workspace[], now: number): string {
  const used = new Set(existing.map((w) => w.id));
  let candidate = `ws-${now.toString(36)}`;
  let suffix = 1;
  while (used.has(candidate)) {
    candidate = `ws-${now.toString(36)}-${suffix++}`;
  }
  return candidate;
}

/** Creates a new workspace or updates an existing workspace in-place, persisting newest first. */
export function saveWorkspaceSnapshot(
  name: string,
  items: readonly WorkspaceItem[],
  existingId?: string,
  now = Date.now(),
): Workspace[] {
  const trimmedName = name.trim();
  const deduped = dedupWorkspaceItems(items);
  const current = loadWorkspaces();
  if (!trimmedName || deduped.length === 0) return current;
  const id = existingId && current.some((w) => w.id === existingId)
    ? existingId
    : nextWorkspaceId(current, now);
  const entry: Workspace = {
    id,
    name: trimmedName.slice(0, 48),
    updatedAt: now,
    items: deduped,
  };
  const next = [entry, ...current.filter((w) => w.id !== id)]
    .sort((a, b) => b.updatedAt - a.updatedAt)
    .slice(0, MAX_WORKSPACES);
  writeStorage(WORKSPACES_KEY, next);
  return next;
}

export function deleteWorkspace(id: string): Workspace[] {
  const next = loadWorkspaces().filter((w) => w.id !== id);
  writeStorage(WORKSPACES_KEY, next);
  return next;
}

/** Captures currently open sessions into a deduplicated workspace item list. */
export function snapshotSessionsForWorkspace(
  sessions: ReadonlyArray<{
    code: string;
    hostName: string;
    hostKey?: string | null;
    application: boolean;
    appWindow: { title: string } | null;
    settings: QualitySettings;
  }>,
  devices: readonly SavedDevice[],
): WorkspaceItem[] {
  const byCode = new Map(devices.map((d) => [normalizeCode(d.code), d]));
  const items: WorkspaceItem[] = sessions.map((s) => {
    const code = normalizeCode(s.code);
    const saved = byCode.get(code);
    const mode: "desktop" | "application" = s.application ? "application" : "desktop";
    const preferredApp =
      mode === "application" && s.appWindow?.title
        ? parseWindowTitle(s.appWindow.title).primary.trim() || null
        : null;
    return {
      code,
      name: saved ? deviceTitle(saved) : s.hostName.trim() || fmtCode(code),
      hostKey: s.hostKey || saved?.hostKey || null,
      mode,
      preferredApp,
      preset: matchPreset(s.settings),
    };
  });
  return dedupWorkspaceItems(items);
}

/** Generates a compact default name from the unique host names in a workspace snapshot. */
export function defaultWorkspaceName(items: readonly WorkspaceItem[], fallback: string): string {
  const uniqueNames: string[] = [];
  for (const item of items) {
    const label = item.name.trim();
    if (label && !uniqueNames.includes(label)) uniqueNames.push(label);
  }
  if (uniqueNames.length === 0) return fallback;
  const joined = uniqueNames.slice(0, 3).join(" + ");
  if (joined.length <= 28) return joined;
  return fallback;
}
