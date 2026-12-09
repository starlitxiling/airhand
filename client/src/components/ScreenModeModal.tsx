// 副屏借用、无缝边缘键鼠直控（Edge KVM）与 iPad / 浏览器虚拟扩展副屏面板：
//
// 1. 在副屏全屏借用：Windows 控制端自动唤醒关闭中的笔记本小屏为扩展模式（SetDisplayConfig），
//    可选在远端 Mac 动态创建 1:1 匹配分辨率的 CGVirtualDisplay，将弹出窗口移入副屏全屏并开启滑入自动聚焦；
// 2. 键鼠跨屏直控（Edge KVM）：当对方电脑自带小屏亮在旁边时，暂停视频流，鼠标滑过本机大屏指定边缘即可接管对方键鼠与剪贴板；
// 3. iPad Safari Web 虚拟扩展副屏：无需原生客户端签名，一键按当前 iPad 视口尺寸挂载 Retina 虚拟扩展屏。
import { useEffect, useRef, useState } from "react";
import { api, type InputEvent, type KvmEdge, type MouseButton } from "../lib/api";
import { t, useT } from "../lib/i18n";
import { physicalCode } from "../lib/input";
import { errorText } from "../lib/messages";
import { Popout } from "../lib/popout";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import { IconCheck, IconClose, IconDualScreen, IconKeyboard, IconMonitor, IconMouse, IconPopIn, IconWarn } from "./Icons";

const CTRL_COMMAND_SWAP: Record<string, string> = {
  ControlLeft: "MetaLeft",
  MetaLeft: "ControlLeft",
  ControlRight: "MetaRight",
  MetaRight: "ControlRight",
};

export function ScreenModeModal({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  useT();
  useSession(s);

  const vd = s.virtualDisplay;
  const canVirtualDisplay = vd !== null && vd.state !== "unsupported";

  const [matchRes, setMatchRes] = useState(true);
  const [borrowingBusy, setBorrowingBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [kvmEdge, setKvmEdge] = useState<KvmEdge>(s.kvmMode?.edge ?? "right");
  const [kvmPauseVideo, setKvmPauseVideo] = useState(s.kvmMode?.pauseVideo ?? true);

  const [ipadHiDpi, setIpadHiDpi] = useState(() => (typeof window !== "undefined" ? window.devicePixelRatio >= 1.5 : true));

  const vpW = typeof window !== "undefined" ? Math.max(640, Math.round(window.innerWidth) & ~1) : 1366;
  const vpH = typeof window !== "undefined" ? Math.max(480, Math.round(window.innerHeight) & ~1) : 1024;

  const startBorrow = async () => {
    if (s.viewOnly || s.state !== "live" || borrowingBusy) return;
    setBorrowingBusy(true);
    setError(null);
    // 在点击同步栈内预先打开弹出窗口，兼容浏览器的用户手势限制
    const preOpened = Popout.open(s.hostName || s.code);
    if (!preOpened) {
      setBorrowingBusy(false);
      setError("Popout window was blocked");
      return;
    }

    try {
      let wokeSecondary = false;
      let targetW = vpW;
      let targetH = vpH;
      let hiDpi = ipadHiDpi;
      if (api.prepareSecondaryDisplay) {
        const prep = await api.prepareSecondaryDisplay();
        wokeSecondary = prep.wokeSecondary;
        targetW = prep.logicalWidth;
        targetH = prep.logicalHeight;
        hiDpi = prep.hiDpi;
      }

      let targetDisplay = s.currentDisplay;
      let createdVirtual = false;

      if (canVirtualDisplay && matchRes) {
        s.configureVirtualDisplay(true, targetW, targetH, hiDpi, 60);
        const deadline = performance.now() + 2600;
        while (performance.now() < deadline) {
          await new Promise((r) => setTimeout(r, 80));
          if (s.virtualDisplay?.state === "active" && s.virtualDisplay.displayIndex !== null) {
            targetDisplay = s.virtualDisplay.displayIndex;
            createdVirtual = true;
            break;
          }
          if (s.virtualDisplay?.state === "failed") {
            break;
          }
        }
      } else if (s.displays.length > 1) {
        const alt = s.displays.find((d) => d.index !== s.currentDisplay);
        if (alt) targetDisplay = alt.index;
      }

      s.borrowDisplayToSecondary(targetDisplay, {
        createdVirtual,
        wokeSecondary,
        existingPopout: preOpened,
      });
      onClose();
    } catch (e) {
      preOpened.close();
      setError(errorText(e));
    } finally {
      setBorrowingBusy(false);
    }
  };

  const handleMountViewportVirtualDisplay = async () => {
    if (!canVirtualDisplay || s.viewOnly) return;
    s.configureVirtualDisplay(true, vpW, vpH, ipadHiDpi, 60);
    const deadline = performance.now() + 2400;
    while (performance.now() < deadline) {
      await new Promise((r) => setTimeout(r, 80));
      if (s.virtualDisplay?.state === "active" && s.virtualDisplay.displayIndex !== null) {
        s.selectDisplay(s.virtualDisplay.displayIndex);
        onClose();
        return;
      }
      if (s.virtualDisplay?.state === "failed") {
        setError(s.virtualDisplay.detail ?? "Virtual display creation failed");
        return;
      }
    }
  };

  return (
    <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="tool-modal sm-modal" role="dialog" aria-label={t("sm.title")}>
        <header className="tool-modal-head">
          <div className="tool-modal-title">
            <IconDualScreen size={18} />
            <span>{t("sm.title")}</span>
          </div>
          <button className="icon-btn" onClick={onClose} aria-label="Close">
            <IconClose size={16} />
          </button>
        </header>

        <div className="sm-body">
          {error && (
            <div className="tool-banner danger">
              <IconWarn size={15} />
              <span>{error}</span>
            </div>
          )}

          {/* 场景一：在副屏全屏借用 */}
          <section className="sm-card">
            <div className="sm-card-head">
              <IconMonitor size={18} />
              <div>
                <div className="sm-card-title">{t("sm.borrowTitle")}</div>
                <div className="muted small">{t("sm.borrowDesc")}</div>
              </div>
            </div>
            <div className="sm-options">
              {canVirtualDisplay && (
                <label className="sm-check">
                  <input
                    type="checkbox"
                    className="switch"
                    checked={matchRes}
                    onChange={(e) => setMatchRes(e.target.checked)}
                  />
                  <span>{t("sm.borrowMatchRes")}</span>
                </label>
              )}
              {s.canSwapCtrlCommand && (
                <label className="sm-check">
                  <input
                    type="checkbox"
                    className="switch"
                    checked={s.swapCtrlCommand}
                    onChange={(e) => s.setSwapCtrlCommand(e.target.checked)}
                  />
                  <span>{t("sm.borrowSwapKeys")}</span>
                </label>
              )}
            </div>
            <div className="sm-card-foot">
              {s.isBorrowingSecondary ? (
                <button
                  className="ghost-btn small danger-text"
                  onClick={() => {
                    s.stopBorrowSecondary();
                    onClose();
                  }}
                >
                  <IconPopIn size={15} />
                  <span>{t("sm.borrowStop")}</span>
                </button>
              ) : (
                <button
                  className="primary-btn small"
                  disabled={s.viewOnly || s.state !== "live" || borrowingBusy}
                  onClick={() => void startBorrow()}
                >
                  <IconDualScreen size={15} />
                  <span>{t("sm.borrowStart")}</span>
                </button>
              )}
            </div>
          </section>

          {/* 场景二：键鼠跨屏直控（Edge KVM） */}
          <section className="sm-card">
            <div className="sm-card-head">
              <IconMouse size={18} />
              <div>
                <div className="sm-card-title">{t("sm.kvmTitle")}</div>
                <div className="muted small">{t("sm.kvmDesc")}</div>
              </div>
            </div>
            <div className="sm-options">
              <div className="sm-edge-row">
                <span className="small muted">{t("sm.kvmEdge")}</span>
                <div className="segmented sm-edge-seg">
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
                      className={kvmEdge === edge ? "active" : ""}
                      onClick={() => setKvmEdge(edge)}
                    >
                      {t(key)}
                    </button>
                  ))}
                </div>
              </div>
              <label className="sm-check">
                <input
                  type="checkbox"
                  className="switch"
                  checked={kvmPauseVideo}
                  onChange={(e) => setKvmPauseVideo(e.target.checked)}
                />
                <span>{t("sm.kvmPauseVideo")}</span>
              </label>
            </div>
            <div className="sm-card-foot">
              {s.kvmMode ? (
                <button
                  className="ghost-btn small danger-text"
                  onClick={() => {
                    s.stopEdgeKvm();
                    onClose();
                  }}
                >
                  <span>{t("sm.kvmStop")}</span>
                </button>
              ) : (
                <button
                  className="primary-btn small"
                  disabled={s.viewOnly || s.state !== "live"}
                  onClick={() => {
                    s.startEdgeKvm(kvmEdge, kvmPauseVideo);
                    onClose();
                  }}
                >
                  <IconKeyboard size={15} />
                  <span>{t("sm.kvmStart")}</span>
                </button>
              )}
            </div>
          </section>

          {/* 场景三：iPad / 浏览器按需虚拟扩展副屏 */}
          <section className="sm-card">
            <div className="sm-card-head">
              <IconDualScreen size={18} />
              <div>
                <div className="sm-card-title">{t("sm.vdisplayTitle")}</div>
                <div className="muted small">{t("sm.vdisplayDesc")}</div>
              </div>
            </div>
            {canVirtualDisplay ? (
              <>
                <div className="sm-options">
                  <label className="sm-check">
                    <input
                      type="checkbox"
                      className="switch"
                      checked={ipadHiDpi}
                      onChange={(e) => setIpadHiDpi(e.target.checked)}
                    />
                    <span>{t("sm.vdisplayHiDpi")}</span>
                  </label>
                </div>
                <div className="sm-card-foot">
                  {vd?.state === "active" ? (
                    <>
                      <span className="sm-active-pill">
                        <IconCheck size={14} />
                        {t("sm.vdisplayActive", { w: vd.width, h: vd.height })}
                      </span>
                      <button
                        className="ghost-btn small danger-text"
                        disabled={s.viewOnly}
                        onClick={() => s.configureVirtualDisplay(false)}
                      >
                        {t("sm.vdisplayDisable")}
                      </button>
                    </>
                  ) : (
                    <button
                      className="primary-btn small"
                      disabled={s.viewOnly || s.state !== "live"}
                      onClick={() => void handleMountViewportVirtualDisplay()}
                    >
                      {t("sm.vdisplayEnable", { w: vpW, h: vpH })}
                    </button>
                  )}
                </div>
              </>
            ) : (
              <div className="muted small">{t("sm.vdisplayUnsupported")}</div>
            )}
          </section>
        </div>
      </div>
    </div>
  );
}

/** 会话舞台上的无缝边缘键鼠直控（Edge KVM）工作层 */
export function EdgeKvmStage({ s }: { s: RemoteSession }) {
  useT();
  useSession(s);
  const padRef = useRef<HTMLDivElement>(null);
  const posRef = useRef({ x: 0.5, y: 0.5, push: 0 });
  const pressedRef = useRef(new Map<string, string>());
  const kvm = s.kvmMode;

  const remoteDisplay = s.displays[s.currentDisplay] ?? s.displays[0];
  const remoteW = Math.max(800, remoteDisplay?.width ?? 1920);
  const remoteH = Math.max(600, remoteDisplay?.height ?? 1080);

  useEffect(() => {
    if (!kvm) return;
    const edge = kvm.edge;
    let alive = true;

    const resetEntryPos = () => {
      if (edge === "right") posRef.current = { x: 0.02, y: 0.5, push: 0 };
      else if (edge === "left") posRef.current = { x: 0.98, y: 0.5, push: 0 };
      else if (edge === "bottom") posRef.current = { x: 0.5, y: 0.02, push: 0 };
      else posRef.current = { x: 0.5, y: 0.98, push: 0 };
    };

    const releaseBack = () => {
      for (const outCode of pressedRef.current.values()) {
        s.sendRawInput([{ type: "key", code: outCode, down: false }]);
      }
      pressedRef.current.clear();
      s.sendRawInput([{ type: "releaseAll" }]);
      if (document.pointerLockElement === padRef.current) {
        document.exitPointerLock();
      }
      void api.kvmReleaseCursor?.(edge);
      s.setEdgeKvmCaptured(false);
    };

    const applyDelta = (dx: number, dy: number) => {
      if (dx === 0 && dy === 0) return;
      const nx = posRef.current.x + dx / remoteW;
      const ny = posRef.current.y + dy / remoteH;

      // 检测反向边缘滑回本机大屏（越界累计 48px 释放）
      let returning = false;
      if (edge === "right" && nx <= 0) {
        posRef.current.push += -dx;
        returning = true;
      } else if (edge === "left" && nx >= 1) {
        posRef.current.push += dx;
        returning = true;
      } else if (edge === "bottom" && ny <= 0) {
        posRef.current.push += -dy;
        returning = true;
      } else if (edge === "top" && ny >= 1) {
        posRef.current.push += dy;
        returning = true;
      } else {
        posRef.current.push = 0;
      }

      if (returning && posRef.current.push >= 48) {
        releaseBack();
        return;
      }

      posRef.current.x = Math.max(0, Math.min(1, nx));
      posRef.current.y = Math.max(0, Math.min(1, ny));
      s.sendRawInput([{ type: "mouseMove", x: posRef.current.x, y: posRef.current.y }], false);
    };

    // 桌面版：轮询系统全局光标边缘触发与锚定位移
    let timer: ReturnType<typeof setInterval> | undefined;
    if (api.kvmPollCursor) {
      timer = setInterval(() => {
        if (!alive || !s.kvmMode) return;
        const cap = s.kvmMode.captured;
        void api.kvmPollCursor!(edge, cap).then((res) => {
          if (!alive || !res || !s.kvmMode) return;
          if (!cap && res.edgeHit) {
            resetEntryPos();
            s.setEdgeKvmCaptured(true);
            padRef.current?.focus();
            s.sendRawInput([{ type: "mouseMove", x: posRef.current.x, y: posRef.current.y }]);
          } else if (cap) {
            if (!res.focused) {
              releaseBack();
            } else if (res.dx !== 0 || res.dy !== 0) {
              applyDelta(res.dx, res.dy);
            }
          }
        });
      }, 16);
    }

    // 浏览器 PointerLock 兜底监听
    const onLockChange = () => {
      if (!api.kvmPollCursor && s.kvmMode) {
        const locked = document.pointerLockElement === padRef.current;
        if (locked) {
          resetEntryPos();
          s.setEdgeKvmCaptured(true);
          padRef.current?.focus();
        } else if (s.kvmMode.captured) {
          s.setEdgeKvmCaptured(false);
        }
      }
    };
    document.addEventListener("pointerlockchange", onLockChange);

    return () => {
      alive = false;
      if (timer) clearInterval(timer);
      document.removeEventListener("pointerlockchange", onLockChange);
    };
  }, [kvm?.edge, s, remoteW, remoteH]);

  if (!kvm) return null;

  const edgeLabel = t(
    kvm.edge === "left"
      ? "sm.edgeLeft"
      : kvm.edge === "right"
        ? "sm.edgeRight"
        : kvm.edge === "top"
          ? "sm.edgeTop"
          : "sm.edgeBottom",
  );

  const mapButton = (b: number): MouseButton | null =>
    b === 0 ? "left" : b === 2 ? "right" : b === 1 ? "middle" : b === 3 ? "back" : b === 4 ? "forward" : null;

  return (
    <div className="kvm-stage">
      <div className="kvm-card">
        <div className="kvm-header">
          <span className={`dot ${kvm.captured ? "live" : "waiting"}`} />
          <span className="kvm-title">
            {kvm.captured
              ? t("sm.kvmCapturingTitle", { host: s.hostName || s.code })
              : t("sm.kvmReadyTitle")}
          </span>
        </div>
        <div className="muted small">{t("sm.kvmReadyHint", { edge: edgeLabel })}</div>

        <div
          ref={padRef}
          className={`kvm-pad ${kvm.captured ? "captured" : ""}`}
          tabIndex={0}
          onContextMenu={(e) => e.preventDefault()}
          onMouseDown={(e) => {
            e.preventDefault();
            padRef.current?.focus();
            if (!kvm.captured) {
              if (!api.kvmPollCursor) {
                padRef.current?.requestPointerLock?.();
              } else {
                s.setEdgeKvmCaptured(true);
              }
              return;
            }
            const btn = mapButton(e.button);
            if (btn) s.sendRawInput([{ type: "mouseButton", button: btn, down: true }]);
          }}
          onMouseUp={(e) => {
            if (!kvm.captured) return;
            e.preventDefault();
            const btn = mapButton(e.button);
            if (btn) s.sendRawInput([{ type: "mouseButton", button: btn, down: false }]);
          }}
          onMouseMove={(e) => {
            if (!kvm.captured || api.kvmPollCursor) return;
            if (e.movementX || e.movementY) {
              const nx = Math.max(0, Math.min(1, posRef.current.x + e.movementX / remoteW));
              const ny = Math.max(0, Math.min(1, posRef.current.y + e.movementY / remoteH));
              posRef.current.x = nx;
              posRef.current.y = ny;
              s.sendRawInput([{ type: "mouseMove", x: nx, y: ny }], false);
            }
          }}
          onWheel={(e) => {
            if (!kvm.captured) return;
            e.preventDefault();
            const sign = s.invertScroll ? -1 : 1;
            const unit = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 360 : 1.2;
            const dx = Math.trunc(e.deltaX * sign * unit);
            const dy = Math.trunc(-e.deltaY * sign * unit);
            if (dx || dy) s.sendRawInput([{ type: "wheel", dx, dy }]);
          }}
          onKeyDown={(e) => {
            if (!kvm.captured) return;
            e.preventDefault();
            e.stopPropagation();
            if (e.ctrlKey && e.altKey && e.code === "KeyK") {
              for (const outCode of pressedRef.current.values()) {
                s.sendRawInput([{ type: "key", code: outCode, down: false }]);
              }
              pressedRef.current.clear();
              s.sendRawInput([{ type: "releaseAll" }]);
              void api.kvmReleaseCursor?.(kvm.edge);
              s.setEdgeKvmCaptured(false);
              return;
            }
            const code = physicalCode(e.nativeEvent);
            if (!code) return;
            const swap = s.canSwapCtrlCommand && s.swapCtrlCommand;
            const outgoing = pressedRef.current.get(code) ?? (swap ? (CTRL_COMMAND_SWAP[code] ?? code) : code);
            pressedRef.current.set(code, outgoing);
            s.sendRawInput([{ type: "key", code: outgoing, down: true }]);
          }}
          onKeyUp={(e) => {
            if (!kvm.captured) return;
            e.preventDefault();
            e.stopPropagation();
            const code = physicalCode(e.nativeEvent);
            if (!code) return;
            const outgoing = pressedRef.current.get(code) ?? code;
            pressedRef.current.delete(code);
            const evs: InputEvent[] = [{ type: "key", code: outgoing, down: false }];
            s.sendRawInput(evs);
          }}
        >
          <IconMouse size={22} />
          <span>{kvm.captured ? t("sm.kvmPadActive") : t("sm.kvmPadClick")}</span>
        </div>

        <div className="kvm-actions">
          <button className="ghost-btn small danger-text" onClick={() => s.stopEdgeKvm()}>
            {t("sm.kvmStop")}
          </button>
        </div>
      </div>
    </div>
  );
}
