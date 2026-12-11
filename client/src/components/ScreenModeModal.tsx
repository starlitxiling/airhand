// 副屏借用、一套键鼠控两台电脑（带双屏方位示意图与 Windows 笔记本内置屏自动点亮）与 iPad 扫码无线副屏面板：
import { useEffect, useRef, useState } from "react";
import {
  api,
  type DisplayArrangementInfo,
  type InputEvent,
  type KvmEdge,
  type MouseButton,
  type RelativePlacement,
} from "../lib/api";
import { t, useT } from "../lib/i18n";
import { physicalCode } from "../lib/input";
import { errorText } from "../lib/messages";
import { Popout } from "../lib/popout";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import { DisplayArrangementEditor } from "./DisplayArrangementEditor";
import { IconCheck, IconClose, IconDualScreen, IconKeyboard, IconMonitor, IconMouse, IconPopIn, IconWarn } from "./Icons";
import { IpadDisplayPanel } from "./IpadDisplayModal";
import { OS } from "../lib/platform";

const CTRL_COMMAND_SWAP: Record<string, string> = {
  ControlLeft: "MetaLeft",
  MetaLeft: "ControlLeft",
  ControlRight: "MetaRight",
  MetaRight: "ControlRight",
};

/** 双屏桌面方位示意图：随用户选择的 左/右/上/下 实时摆放两台电脑的相对方位与鼠标穿屏箭头 */
function DualScreenDiagram({
  edge,
  remoteName,
  captured = false,
}: {
  edge: KvmEdge;
  remoteName: string;
  captured?: boolean;
}) {
  const vertical = edge === "top" || edge === "bottom";
  const remoteFirst = edge === "left" || edge === "top";
  const arrow =
    edge === "left" ? "⟵ ⇄" : edge === "right" ? "⇄ ⟶" : edge === "top" ? "↑ ⇅" : "⇅ ↓";

  const localTile = (
    <div className={`kvm-screen-tile local ${!captured ? "active" : ""}`}>
      <div className="kvm-tile-title">{t("sm.kvmLocalBox")}</div>
      <div className="kvm-tile-sub">{t("sm.kvmLocalSub")}</div>
    </div>
  );
  const remoteTile = (
    <div className={`kvm-screen-tile remote ${captured ? "active" : ""}`}>
      <div className="kvm-tile-title">{t("sm.kvmRemoteBox", { host: remoteName })}</div>
      <div className="kvm-tile-sub">{t("sm.kvmRemoteSub")}</div>
    </div>
  );

  return (
    <div className={`kvm-diagram ${vertical ? "vertical" : "horizontal"}`}>
      {remoteFirst ? remoteTile : localTile}
      <div className="kvm-arrow-pill" aria-hidden="true">
        {arrow}
      </div>
      {remoteFirst ? localTile : remoteTile}
    </div>
  );
}

export function ScreenModeModal({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  useT();
  useSession(s);

  const vd = s.virtualDisplay;
  const canVirtualDisplay = vd !== null && vd.state !== "unsupported";

  // 默认 false：直接复用并展示对方现有的主桌面（保留所有已打开窗口），不再默认新建空白虚拟桌面
  const [matchRes, setMatchRes] = useState(false);
  const [secondaryStandby, setSecondaryStandby] = useState(false);
  const [standbyBusy, setStandbyBusy] = useState(false);
  const [arrangement, setArrangement] = useState<DisplayArrangementInfo | null>(null);
  const [secPlacementBusy, setSecPlacementBusy] = useState(false);
  const [dpiBusy, setDpiBusy] = useState(false);
  const [borrowingBusy, setBorrowingBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    if (api.standbyStatus) {
      void api
        .standbyStatus()
        .then((st) => {
          if (alive) setSecondaryStandby(st.secondaryStandby);
        })
        .catch(() => {});
    }
    if (api.getDisplayArrangement) {
      void api
        .getDisplayArrangement()
        .then((arr) => {
          if (alive) setArrangement(arr);
        })
        .catch(() => {});
    }
    return () => {
      alive = false;
    };
  }, []);

  const handleSecondaryPlacementCommit = async (next: RelativePlacement) => {
    if (!api.setSecondaryPlacement) return;
    setSecPlacementBusy(true);
    setError(null);
    try {
      const updated = await api.setSecondaryPlacement(next);
      setArrangement(updated);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setSecPlacementBusy(false);
    }
  };

  const toggleSecondaryStandby = async (next: boolean) => {
    setSecondaryStandby(next);
    if (!api.setSecondaryStandby) return;
    setStandbyBusy(true);
    try {
      const st = await api.setSecondaryStandby(next);
      setSecondaryStandby(st.secondaryStandby);
    } catch (e) {
      setSecondaryStandby(!next);
      setError(errorText(e));
    } finally {
      setStandbyBusy(false);
    }
  };

  const toggleMatchPrimaryDpi = async (next: boolean) => {
    if (!api.setMatchPrimaryDpi) return;
    setDpiBusy(true);
    setError(null);
    try {
      const updated = await api.setMatchPrimaryDpi(next);
      setArrangement(updated);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setDpiBusy(false);
    }
  };

  const [kvmEdge, setKvmEdge] = useState<KvmEdge>(s.kvmMode?.edge ?? "right");
  const [kvmPauseVideo, setKvmPauseVideo] = useState(s.kvmMode?.pauseVideo ?? true);
  // 对方是 Windows 电脑（常见如外接大屏切到了本机 Mac，而 Windows 笔记本自带内屏还处于关闭状态）时默认开启自动点亮内置屏
  const [kvmWakeWin, setKvmWakeWin] = useState(
    s.kvmMode?.wakeHostInternal ?? (s.hostPlatform === "windows"),
  );

  const [ipadHiDpi, setIpadHiDpi] = useState(() =>
    typeof window !== "undefined" ? window.devicePixelRatio >= 1.5 : true,
  );

  const vpW = typeof window !== "undefined" ? Math.max(640, Math.round(window.innerWidth) & ~1) : 1366;
  const vpH = typeof window !== "undefined" ? Math.max(480, Math.round(window.innerHeight) & ~1) : 1024;
  const remoteLabel = s.hostName || s.code;

  const startBorrow = async () => {
    if (s.viewOnly || s.state !== "live" || borrowingBusy) return;
    setBorrowingBusy(true);
    setError(null);
    const preOpened = Popout.open(remoteLabel);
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

      // 默认直接展示对方当前正在看的显示器（主桌面，已打开的窗口都在）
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
          {api.kind === "desktop" && (
            <section className="sm-card">
              <div className="sm-card-head">
                <IconMonitor size={18} />
                <div>
                  <div className="sm-card-title">{t("sm.borrowTitle")}</div>
                  <div className="muted small">{t("sm.borrowDesc")}</div>
                </div>
              </div>
              <div className="sm-options">
                {arrangement?.physicalSecondary && (
                  <DisplayArrangementEditor
                    title={t("arr.secondaryTitle")}
                    primaryLabel={arrangement.primary?.name || t("arr.primaryFallback")}
                    secondaryLabel={arrangement.physicalSecondary.name || t("arr.secondaryTile")}
                    secondarySubLabel={
                      arrangement.physicalSecondary.active
                        ? t("arr.activeSub")
                        : t("arr.sleepingSub")
                    }
                    primarySize={{
                      width: arrangement.primary?.width ?? 1920,
                      height: arrangement.primary?.height ?? 1080,
                    }}
                    secondarySize={{
                      width: arrangement.physicalSecondary.width,
                      height: arrangement.physicalSecondary.height,
                    }}
                    value={arrangement.secondaryPlacement}
                    disabled={secPlacementBusy || borrowingBusy}
                    dimSecondary={!arrangement.physicalSecondary.active}
                    onCommit={(next) => void handleSecondaryPlacementCommit(next)}
                  />
                )}
                {canVirtualDisplay && (
                  <div className="sm-mode-choice">
                    <span className="small muted">{t("sm.borrowTargetLabel")}</span>
                    <div className="segmented sm-edge-seg">
                      <button
                        type="button"
                        className={!matchRes ? "active" : ""}
                        onClick={() => setMatchRes(false)}
                      >
                        {t("sm.borrowReuseMain")}
                      </button>
                      <button
                        type="button"
                        className={matchRes ? "active" : ""}
                        onClick={() => setMatchRes(true)}
                      >
                        {t("sm.borrowNewVirtual")}
                      </button>
                    </div>
                  </div>
                )}
                {api.setSecondaryStandby && (
                  <div className="sm-win-wake-box">
                    <label className="sm-check">
                      <input
                        type="checkbox"
                        className="switch"
                        checked={secondaryStandby}
                        disabled={standbyBusy}
                        onChange={(e) => void toggleSecondaryStandby(e.target.checked)}
                      />
                      <span>{t("sm.borrowStandby")}</span>
                    </label>
                    <div className="muted small sm-sub-hint">{t("sm.borrowStandbyHint")}</div>
                  </div>
                )}
                {OS === "win" && arrangement && api.setMatchPrimaryDpi && (
                  <div className="sm-win-wake-box">
                    <label className="sm-check">
                      <input
                        type="checkbox"
                        className="switch"
                        checked={arrangement.matchPrimaryDpi}
                        disabled={dpiBusy}
                        onChange={(e) => void toggleMatchPrimaryDpi(e.target.checked)}
                      />
                      <span>{t("sm.matchPrimaryDpi")}</span>
                    </label>
                    <div className="muted small sm-sub-hint">{t("sm.matchPrimaryDpiHint")}</div>
                  </div>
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
          )}

          {/* 场景二：一套键鼠控两台已亮屏电脑（带直观双屏方位示意图 + Windows 笔记本内置屏自动点亮） */}
          <section className="sm-card">
            <div className="sm-card-head">
              <IconMouse size={18} />
              <div>
                <div className="sm-card-title">{t("sm.kvmTitle")}</div>
                <div className="muted small">{t("sm.kvmDesc")}</div>
              </div>
            </div>
            <div className="sm-options">
              <DualScreenDiagram edge={kvmEdge} remoteName={remoteLabel} />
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

              {s.hostPlatform === "windows" && (
                <div className="sm-win-wake-box">
                  <label className="sm-check">
                    <input
                      type="checkbox"
                      className="switch"
                      checked={kvmWakeWin}
                      onChange={(e) => setKvmWakeWin(e.target.checked)}
                    />
                    <span>{t("sm.kvmWakeWin")}</span>
                  </label>
                  <div className="muted small sm-sub-hint">{t("sm.kvmWakeWinHint")}</div>
                </div>
              )}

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
                    s.startEdgeKvm(
                      kvmEdge,
                      kvmPauseVideo,
                      s.hostPlatform === "windows" && kvmWakeWin,
                    );
                    onClose();
                  }}
                >
                  <IconKeyboard size={15} />
                  <span>{t("sm.kvmStart")}</span>
                </button>
              )}
            </div>
          </section>

          {/* 场景三：让 iPad 作为无线扩展副屏（电脑端展示二维码 + 局域网直连引导；iPad 浏览器端展示一键挂载当前视口） */}
          <section className="sm-card">
            <div className="sm-card-head">
              <IconDualScreen size={18} />
              <div>
                <div className="sm-card-title">{t("sm.vdisplayTitle")}</div>
                <div className="muted small">{t("sm.vdisplayDesc")}</div>
              </div>
            </div>
            {api.kind === "desktop" ? (
              <IpadDisplayPanel
                targetCode={s.code}
                remotePlatform={s.hostPlatform}
                remoteSession={s}
              />
            ) : canVirtualDisplay ? (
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

/** 会话顶部的紧凑型跨屏键鼠状态条（不再铺满整个黑屏遮挡窗口） */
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

  const remoteName = s.hostName || s.code;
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

  const releaseAllKeys = () => {
    for (const outCode of pressedRef.current.values()) {
      s.sendRawInput([{ type: "key", code: outCode, down: false }]);
    }
    pressedRef.current.clear();
    s.sendRawInput([{ type: "releaseAll" }]);
    void api.kvmReleaseCursor?.(kvm.edge);
    s.setEdgeKvmCaptured(false);
  };

  return (
    <>
      {/* 顶部紧凑悬浮状态条：无论是否暂停视频都不再铺满黑屏 */}
      <div
        ref={padRef}
        className={`kvm-bar ${kvm.captured ? "captured" : ""}`}
        tabIndex={0}
        onContextMenu={(e) => e.preventDefault()}
        onMouseDown={(e) => {
          if (!kvm.captured) return;
          e.preventDefault();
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
          if (e.code === "Escape" || (e.ctrlKey && e.altKey && e.code === "KeyK")) {
            releaseAllKeys();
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
        <span className={`dot ${kvm.captured ? "live" : "waiting"}`} />
        <span className="kvm-bar-text">
          {kvm.captured
            ? t("sm.kvmCapturingTitle", { host: remoteName })
            : t("sm.kvmReadyTitle", { edge: edgeLabel, host: remoteName })}
        </span>
        {kvm.wakeHostInternal && (
          <span className="sm-active-pill kvm-mini-pill">
            <IconCheck size={12} />
            <span>{t("sm.kvmWokeBadge")}</span>
          </span>
        )}
        <div className="kvm-bar-actions">
          {!kvm.captured ? (
            <button
              type="button"
              className="primary-btn small"
              onClick={() => {
                padRef.current?.focus();
                if (!api.kvmPollCursor) {
                  padRef.current?.requestPointerLock?.();
                } else {
                  s.setEdgeKvmCaptured(true);
                }
              }}
            >
              <IconMouse size={14} />
              <span>{t("sm.kvmPadClick")}</span>
            </button>
          ) : (
            <button type="button" className="ghost-btn small" onClick={releaseAllKeys}>
              <span>{t("sm.kvmPadActive")}</span>
            </button>
          )}
          <button
            type="button"
            className="ghost-btn small danger-text"
            onClick={() => s.stopEdgeKvm()}
          >
            <span>{t("sm.kvmStop")}</span>
          </button>
        </div>
      </div>

      {/* 仅当用户勾选了"暂停画面回传"时，在背景区域温和展示双屏方位示意图，不再是一片莫名其妙的黑屏 */}
      {kvm.pauseVideo && (
        <div className="kvm-desk-backdrop">
          <div className="kvm-desk-illustration">
            <DualScreenDiagram edge={kvm.edge} remoteName={remoteName} captured={kvm.captured} />
            <div className="muted small">{t("sm.kvmStageHint")}</div>
          </div>
        </div>
      )}
    </>
  );
}
