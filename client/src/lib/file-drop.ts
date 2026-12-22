// 桌面版原生文件拖放纯逻辑辅助（主控制台窗口、独立弹出窗口与壁纸弹窗共用）。
//
// * 纯函数 `canAcceptFileDrop` / `filterDropPaths` / `handleDragDropPayload` 与 Tauri 运行时完全解耦，
//   Tauri 窗口事件订阅统一收束在 `src/lib/backend/tauri.ts` (`api.onNativeFileDrop`)；
// * 仅允许向活跃的**桌面**会话（`!session.application && session.state === "live"`）拖放文件，
//   避免单应用窗口（host/application.rs 未接入 OfferFiles）触发无效传输。

export interface DropTargetSession {
  application?: boolean;
  state: string;
}

export interface NativeFileDropOptions {
  label?: string;
  canDrop: () => boolean;
  onHover: (hovering: boolean) => void;
  onDrop: (paths: string[]) => void;
}

export type NativeDragDropPayload =
  | { type: "enter"; paths: string[] }
  | { type: "over" }
  | { type: "drop"; paths: string[] }
  | { type: "leave" };

/** 过滤并去重拖入的本地文件路径。 */
export function filterDropPaths(paths: readonly string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of paths) {
    const trimmed = raw.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    out.push(trimmed);
  }
  return out;
}

/** 当前会话是否支持接收原生拖拽文件（仅活跃桌面会话，排除单应用窗口与断线/重连中会话）。 */
export function canAcceptFileDrop(
  session: DropTargetSession | null | undefined,
  paths?: readonly string[],
): boolean {
  if (!session || session.application || session.state !== "live") return false;
  if (paths !== undefined) return filterDropPaths(paths).length > 0;
  return true;
}

/** 纯事件分发器：供 `backend/tauri.ts` 的 `onDragDropEvent` 与单元测试共用。 */
export function handleDragDropPayload(
  payload: NativeDragDropPayload,
  opts: Omit<NativeFileDropOptions, "label">,
): void {
  if (payload.type === "enter") {
    const paths = filterDropPaths(payload.paths);
    opts.onHover(opts.canDrop() && paths.length > 0);
    return;
  }
  if (payload.type === "over") {
    if (!opts.canDrop()) opts.onHover(false);
    return;
  }
  if (payload.type === "leave") {
    opts.onHover(false);
    return;
  }
  if (payload.type === "drop") {
    opts.onHover(false);
    if (!opts.canDrop()) return;
    const paths = filterDropPaths(payload.paths);
    if (paths.length > 0) opts.onDrop(paths);
  }
}
