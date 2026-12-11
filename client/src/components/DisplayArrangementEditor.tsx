// Windows / macOS 显示设置风格的可拖拽多屏排布画布：
// 支持鼠标/触摸按住副屏环绕主大屏自由拖拽吸附（左/右/上/下 + 沿边居中/齐平磁吸），也支持一键快捷方位切换。
import { useEffect, useRef, useState } from "react";
import {
  computeStageLayout,
  placementEqual,
  projectDragToPlacement,
  sanitizePlacement,
  type PlacementEdge,
  type RelativePlacement,
  type Size2D,
} from "../lib/arrangement";
import { t, useT } from "../lib/i18n";

const STAGE_HEIGHT = 112;

export function DisplayArrangementEditor({
  title,
  primaryLabel,
  secondaryLabel,
  secondarySubLabel,
  primarySize,
  secondarySize,
  value,
  disabled = false,
  dimSecondary = false,
  onCommit,
}: {
  title: string;
  primaryLabel: string;
  secondaryLabel: string;
  secondarySubLabel?: string;
  primarySize: Size2D;
  secondarySize: Size2D;
  value: RelativePlacement;
  disabled?: boolean;
  /** 副屏当前休眠待唤醒时以虚线预览态展示 */
  dimSecondary?: boolean;
  onCommit: (next: RelativePlacement) => void;
}) {
  useT();
  const stageRef = useRef<HTMLDivElement | null>(null);
  const [stageWidth, setStageWidth] = useState(440);
  const [draft, setDraft] = useState<RelativePlacement>(() => sanitizePlacement(value));
  const [dragging, setDragging] = useState(false);
  const [snappedDetent, setSnappedDetent] = useState<number | null>(null);

  const dragOffsetRef = useRef<{ dx: number; dy: number } | null>(null);
  const draftRef = useRef<RelativePlacement>(draft);
  const layoutRef = useRef({ primary: { x: 0, y: 0, w: 1, h: 1 }, secondary: { x: 0, y: 0, w: 1, h: 1 } });
  const valueRef = useRef(value);
  const onCommitRef = useRef(onCommit);
  const disabledRef = useRef(disabled);
  draftRef.current = draft;
  valueRef.current = value;
  onCommitRef.current = onCommit;
  disabledRef.current = disabled;

  useEffect(() => {
    if (!dragging) {
      setDraft(sanitizePlacement(value));
    }
  }, [value.edge, value.align, dragging]);

  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const update = () => {
      const w = el.clientWidth;
      if (w >= 160) setStageWidth(w);
    };
    update();
    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(update);
      ro.observe(el);
      return () => ro.disconnect();
    }
    return undefined;
  }, []);

  const layout = computeStageLayout(stageWidth, STAGE_HEIGHT, primarySize, secondarySize, draft);
  const { primary, secondary } = layout;
  layoutRef.current = { primary, secondary };

  const commitIfChanged = (next: RelativePlacement) => {
    if (disabledRef.current) return;
    const clean = sanitizePlacement(next);
    draftRef.current = clean;
    setDraft(clean);
    if (!placementEqual(clean, valueRef.current)) {
      onCommitRef.current(clean);
    }
  };

  const handleQuickEdge = (edge: PlacementEdge) => {
    if (disabled) return;
    commitIfChanged({ edge, align: 0.5 });
  };

  useEffect(() => {
    const onMove = (e: PointerEvent) => {
      if (!dragOffsetRef.current) return;
      const stage = stageRef.current;
      if (!stage) return;
      const rect = stage.getBoundingClientRect();
      const px = e.clientX - rect.left;
      const py = e.clientY - rect.top;
      const centerX = px + dragOffsetRef.current.dx;
      const centerY = py + dragOffsetRef.current.dy;
      const { primary: p, secondary: s } = layoutRef.current;
      const proj = projectDragToPlacement(centerX, centerY, p, s.w, s.h);
      draftRef.current = proj.placement;
      setDraft(proj.placement);
      setSnappedDetent(proj.snappedDetent);
    };
    const onUp = () => {
      if (!dragOffsetRef.current) return;
      dragOffsetRef.current = null;
      setDragging(false);
      setSnappedDetent(null);
      commitIfChanged(draftRef.current);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onUp);
    return () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onUp);
    };
  }, []);

  const handlePointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (disabled || e.button !== 0) return;
    const stage = stageRef.current;
    if (!stage) return;
    e.preventDefault();
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // 某些 WebView 环境下忽略指针捕获失败，仍由 window 级监听兜底
    }
    const rect = stage.getBoundingClientRect();
    const px = e.clientX - rect.left;
    const py = e.clientY - rect.top;
    const secCx = secondary.x + secondary.w / 2;
    const secCy = secondary.y + secondary.h / 2;
    dragOffsetRef.current = { dx: secCx - px, dy: secCy - py };
    setDragging(true);
    setSnappedDetent(null);
  };

  const showCenterGuide = dragging && snappedDetent === 0.5;
  const horizontalEdge = draft.edge === "left" || draft.edge === "right";

  return (
    <div className={`disp-arr-box ${disabled ? "disabled" : ""}`}>
      <div className="disp-arr-head">
        <div className="disp-arr-title-group">
          <span className="disp-arr-title">{title}</span>
          <span
            className="disp-arr-legend"
            title={`1 ${primaryLabel} · 2 ${secondaryLabel}${secondarySubLabel ? ` (${secondarySubLabel})` : ""}`}
          >
            1 {primaryLabel} · 2 {secondaryLabel}
            {secondarySubLabel ? ` (${secondarySubLabel})` : ""}
          </span>
        </div>
        <div className="disp-arr-quick" role="group" aria-label={title}>
          {(
            [
              ["left", "sm.edgeLeft"],
              ["right", "sm.edgeRight"],
              ["top", "sm.edgeTop"],
              ["bottom", "sm.edgeBottom"],
            ] as const
          ).map(([edge, key]) => (
            <button
              key={edge}
              type="button"
              disabled={disabled}
              className={`disp-arr-pill ${draft.edge === edge ? "active" : ""}`}
              onClick={() => handleQuickEdge(edge)}
            >
              {t(key)}
            </button>
          ))}
        </div>
      </div>

      <div
        ref={stageRef}
        className={`disp-arr-stage ${dragging ? "dragging" : ""}`}
        style={{ height: `${STAGE_HEIGHT}px` }}
      >
        {showCenterGuide && (
          <div
            className={`disp-arr-guide ${horizontalEdge ? "horizontal" : "vertical"}`}
            style={
              horizontalEdge
                ? { top: `${primary.y + primary.h / 2}px` }
                : { left: `${primary.x + primary.w / 2}px` }
            }
            aria-hidden="true"
          />
        )}

        <div
          className="disp-arr-tile primary"
          title={`1: ${primaryLabel}`}
          style={{
            left: `${primary.x}px`,
            top: `${primary.y}px`,
            width: `${primary.w}px`,
            height: `${primary.h}px`,
          }}
        >
          <span className="disp-arr-num">1</span>
          {primary.h >= 30 && primary.w >= 54 && (
            <span className="disp-arr-name">{primaryLabel}</span>
          )}
          <span className="disp-arr-taskbar" aria-hidden="true" />
        </div>

        <div
          role="slider"
          tabIndex={disabled ? -1 : 0}
          aria-label={secondaryLabel}
          aria-valuemin={-35}
          aria-valuemax={135}
          aria-valuenow={Math.round(draft.align * 100)}
          aria-valuetext={`${draft.edge} ${Math.round(draft.align * 100)}%`}
          title={`2: ${secondaryLabel}${secondarySubLabel ? ` (${secondarySubLabel})` : ""}`}
          className={`disp-arr-tile secondary ${dragging ? "dragging" : ""} ${dimSecondary ? "sleeping" : ""}`}
          style={{
            left: `${secondary.x}px`,
            top: `${secondary.y}px`,
            width: `${secondary.w}px`,
            height: `${secondary.h}px`,
          }}
          onPointerDown={handlePointerDown}
          onKeyDown={(e) => {
            if (disabled) return;
            if (e.key === "ArrowLeft") {
              e.preventDefault();
              handleQuickEdge("left");
            } else if (e.key === "ArrowRight") {
              e.preventDefault();
              handleQuickEdge("right");
            } else if (e.key === "ArrowUp") {
              e.preventDefault();
              handleQuickEdge("top");
            } else if (e.key === "ArrowDown") {
              e.preventDefault();
              handleQuickEdge("bottom");
            }
          }}
        >
          <span className="disp-arr-num">2</span>
          {secondary.h >= 30 && secondary.w >= 54 && (
            <span className="disp-arr-name">{secondaryLabel}</span>
          )}
          {secondarySubLabel && secondary.h >= 42 && secondary.w >= 58 && (
            <span className="disp-arr-sub">{secondarySubLabel}</span>
          )}
        </div>

        <div className="disp-arr-hint">{t("arr.dragHint")}</div>
      </div>
    </div>
  );
}
