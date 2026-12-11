// 多屏相对排布纯几何计算（供可拖拽多屏排布画布与单元测试共用）：
// 坐标模型与 Rust 端 `placement.rs` 完全一致（edge: left|right|top|bottom，align: 0.0=首端齐平 / 0.5=居中 / 1.0=尾端齐平）。

export type PlacementEdge = "left" | "right" | "top" | "bottom";

export interface RelativePlacement {
  edge: PlacementEdge;
  /** 沿公共边的对齐比例（0.0 = 顶/左齐平，0.5 = 居中，1.0 = 底/右齐平，允许 [-0.35, 1.35] 适度错位） */
  align: number;
}

export interface Size2D {
  width: number;
  height: number;
}

export interface RectPx {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface StageLayout {
  primary: RectPx;
  secondary: RectPx;
  scale: number;
}

export interface DragProjection {
  placement: RelativePlacement;
  snappedDetent: number | null;
}

export const DEFAULT_PLACEMENT: RelativePlacement = { edge: "right", align: 0.5 };
export const ALIGN_MIN = -0.35;
export const ALIGN_MAX = 1.35;
const SNAP_DETENTS = [0, 0.5, 1] as const;
const SNAP_THRESHOLD = 0.08;

export function sanitizePlacement(p: RelativePlacement): RelativePlacement {
  const raw = Number.isFinite(p.align) ? p.align : 0.5;
  const clamped = Math.max(ALIGN_MIN, Math.min(ALIGN_MAX, raw));
  return {
    edge: p.edge,
    align: Math.round(clamped * 100) / 100,
  };
}

export function encodePlacement(p: RelativePlacement): string {
  const s = sanitizePlacement(p);
  return `${s.edge}:${s.align.toFixed(2)}`;
}

export function placementEqual(a: RelativePlacement, b: RelativePlacement): boolean {
  const sa = sanitizePlacement(a);
  const sb = sanitizePlacement(b);
  return sa.edge === sb.edge && Math.abs(sa.align - sb.align) < 0.005;
}

function clampTangentialPx(val: number, span: number, anchorLo: number, anchorHi: number): number {
  const anchorSpan = Math.max(1, anchorHi - anchorLo);
  const small = Math.min(anchorSpan, span);
  const corridor = Math.max(10, Math.min(small, small * 0.35));
  const lo = anchorLo - span + corridor;
  const hi = anchorHi - corridor;
  if (lo <= hi) return Math.max(lo, Math.min(hi, val));
  return anchorLo + (anchorSpan - span) / 2;
}

/**
 * 在固定尺寸画布 `(stageW, stageH)` 中，以主屏稳居中心为基准，按统一比例尺摆放主屏与副屏矩形；
 * 无论副屏拖到左/右/上/下哪一侧，主屏位置都纹丝不动，副屏始终紧贴主屏且完全留在画布内。
 */
export function computeStageLayout(
  stageW: number,
  stageH: number,
  primarySize: Size2D,
  secondarySize: Size2D,
  placement: RelativePlacement,
): StageLayout {
  const pw = Math.max(320, primarySize.width || 1920);
  const ph = Math.max(240, primarySize.height || 1080);
  const swRaw = Math.max(320, secondarySize.width || 1440);
  const shRaw = Math.max(240, secondarySize.height || 1008);

  // 当副屏逻辑尺寸相比主屏极端悬殊（例如 5K 主屏配极小窗口）时保底最小可视比例，保留真实宽高比
  const rawRatio = Math.max(swRaw / pw, shRaw / ph);
  const boost = rawRatio < 0.38 ? 0.38 / rawRatio : rawRatio > 0.95 ? 0.95 / rawRatio : 1;
  const sw = swRaw * boost;
  const sh = shRaw * boost;

  const padX = 14;
  const padY = 7;
  const usableW = Math.max(120, stageW - padX * 2);
  const usableH = Math.max(80, stageH - padY * 2);

  // 为 4 个方向均预留对称空间（主屏居正中），同时额外兼容轻微角部错位
  const spanW = pw + 2 * sw;
  const spanH = ph + 2 * sh;
  const scale = Math.min(usableW / spanW, usableH / spanH);

  const pW = pw * scale;
  const pH = ph * scale;
  const sW = sw * scale;
  const sH = sh * scale;

  const pX = (stageW - pW) / 2;
  const pY = (stageH - pH) / 2;
  const primary: RectPx = { x: pX, y: pY, w: pW, h: pH };

  const clean = sanitizePlacement(placement);
  let sX: number;
  let sY: number;

  if (clean.edge === "right") {
    sX = pX + pW;
    sY = clampTangentialPx(pY + (pH - sH) * clean.align, sH, pY, pY + pH);
  } else if (clean.edge === "left") {
    sX = pX - sW;
    sY = clampTangentialPx(pY + (pH - sH) * clean.align, sH, pY, pY + pH);
  } else if (clean.edge === "bottom") {
    sX = clampTangentialPx(pX + (pW - sW) * clean.align, sW, pX, pX + pW);
    sY = pY + pH;
  } else {
    sX = clampTangentialPx(pX + (pW - sW) * clean.align, sW, pX, pX + pW);
    sY = pY - sH;
  }

  return {
    primary,
    secondary: { x: sX, y: sY, w: sW, h: sH },
    scale,
  };
}

/**
 * 将拖拽中的副屏中心点 `(dragCenterX, dragCenterY)` 吸附到主屏最近的一条边，
 * 计算归一化 `align` 并对 `0.0 / 0.5 / 1.0` 提供磁吸停靠。
 */
export function projectDragToPlacement(
  dragCenterX: number,
  dragCenterY: number,
  primary: RectPx,
  secW: number,
  secH: number,
): DragProjection {
  const pcx = primary.x + primary.w / 2;
  const pcy = primary.y + primary.h / 2;
  const dx = dragCenterX - pcx;
  const dy = dragCenterY - pcy;

  // 按主屏宽高归一化后比较斜对角象限，拖拽环绕宽屏时切换左/右/上/下自然无死区
  const normX = Math.abs(dx) / Math.max(1, primary.w / 2);
  const normY = Math.abs(dy) / Math.max(1, primary.h / 2);

  let edge: PlacementEdge;
  if (normX >= normY) {
    edge = dx >= 0 ? "right" : "left";
  } else {
    edge = dy >= 0 ? "bottom" : "top";
  }

  let align = 0.5;
  if (edge === "left" || edge === "right") {
    const denom = primary.h - secH;
    if (Math.abs(denom) >= 4) {
      const top = dragCenterY - secH / 2;
      align = (top - primary.y) / denom;
    }
  } else {
    const denom = primary.w - secW;
    if (Math.abs(denom) >= 4) {
      const left = dragCenterX - secW / 2;
      align = (left - primary.x) / denom;
    }
  }

  let snappedDetent: number | null = null;
  for (const detent of SNAP_DETENTS) {
    if (Math.abs(align - detent) <= SNAP_THRESHOLD) {
      align = detent;
      snappedDetent = detent;
      break;
    }
  }

  return {
    placement: sanitizePlacement({ edge, align }),
    snappedDetent,
  };
}
