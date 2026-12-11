// iPad / 平板 Safari 扫码即连无线扩展副屏面板与独立弹窗：
// 自动拉起内嵌局域网 HTTPS + WebSocket 副屏通道，离线生成可被 iPad 系统相机直接识别的二维码 SVG 与三步图文引导。
import { useCallback, useEffect, useMemo, useState } from "react";
import {
  api,
  type DisplayArrangementInfo,
  type IpadDisplayStatus,
  type Platform,
  type RelativePlacement,
} from "../lib/api";
import { DEFAULT_PLACEMENT, encodePlacement } from "../lib/arrangement";
import { t, useT } from "../lib/i18n";
import { errorText } from "../lib/messages";
import { encodeQrMatrix, qrSvgPath } from "../lib/qr";
import type { RemoteSession } from "../lib/session";
import { DisplayArrangementEditor } from "./DisplayArrangementEditor";
import { IconCheck, IconClose, IconCopy, IconDualScreen, IconWarn } from "./Icons";

export function QrCodeSvg({ value, size = 160 }: { value: string; size?: number }) {
  const { viewBox, d } = useMemo(() => qrSvgPath(encodeQrMatrix(value), 4), [value]);
  return (
    <svg
      className="ipad-qr-svg"
      width={size}
      height={size}
      viewBox={viewBox}
      shapeRendering="crispEdges"
      role="img"
      aria-label="QR Code"
    >
      <rect width="100%" height="100%" fill="#ffffff" rx="2" />
      <path d={d} fill="#0b0d14" />
    </svg>
  );
}

export function IpadDisplayPanel({
  targetCode = null,
  remotePlatform = null,
  remoteSession = null,
}: {
  targetCode?: string | null;
  remotePlatform?: Platform | null;
  remoteSession?: RemoteSession | null;
}) {
  useT();
  const [status, setStatus] = useState<IpadDisplayStatus | null>(null);
  const [extendDisplay, setExtendDisplay] = useState(true);
  const [warmStandby, setWarmStandby] = useState(false);
  const [warmBusy, setWarmBusy] = useState(false);
  const [epIdx, setEpIdx] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [arrangement, setArrangement] = useState<DisplayArrangementInfo | null>(null);
  const [remotePlacement, setRemotePlacement] = useState<RelativePlacement>(DEFAULT_PLACEMENT);
  const [placementBusy, setPlacementBusy] = useState(false);

  useEffect(() => {
    let alive = true;
    if (!targetCode || status?.isLocalHost) {
      if (api.standbyStatus) {
        void api
          .standbyStatus()
          .then((st) => {
            if (alive) setWarmStandby(st.ipadWarmStandby);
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
    }
    return () => {
      alive = false;
    };
  }, [targetCode, status?.isLocalHost]);

  const handleIpadPlacementCommit = async (next: RelativePlacement) => {
    if (status && !status.isLocalHost && remoteSession) {
      setRemotePlacement(next);
      const vd = remoteSession.virtualDisplay;
      // 始终同步排布给远端被控端（仅当本会话本身挂载了虚拟屏时才传 enabled: true，避免占用远端 ACTIVE_VD_SESSIONS 破坏热待命护栏）
      remoteSession.configureVirtualDisplay(
        vd?.state === "active",
        vd?.width || 1194,
        vd?.height || 834,
        vd?.hiDpi ?? remoteSession.hostPlatform === "mac",
        60,
        undefined,
        encodePlacement(next),
      );
      return;
    }
    if (!api.setIpadPlacement) return;
    setPlacementBusy(true);
    setError(null);
    try {
      const updated = await api.setIpadPlacement(next);
      setArrangement(updated);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setPlacementBusy(false);
    }
  };

  const toggleWarmStandby = async (next: boolean) => {
    setWarmStandby(next);
    if (status && !status.isLocalHost && remoteSession) {
      const vd = remoteSession.virtualDisplay;
      // 传 enabled: vd?.state === "active" + keepWarm: next，在远端后台待命池挂载/卸载热待命虚拟屏而不占用活动会话计数
      remoteSession.configureVirtualDisplay(
        vd?.state === "active",
        vd?.width || 1194,
        vd?.height || 834,
        vd?.hiDpi ?? remoteSession.hostPlatform === "mac",
        60,
        next,
        encodePlacement(remotePlacement),
      );
      return;
    }
    if (!api.setIpadWarmStandby) return;
    setWarmBusy(true);
    setError(null);
    try {
      const st = await api.setIpadWarmStandby(next);
      setWarmStandby(st.ipadWarmStandby);
    } catch (e) {
      setWarmStandby(!next);
      setError(errorText(e));
    } finally {
      setWarmBusy(false);
    }
  };

  const startOrRefresh = useCallback(
    async (ext: boolean) => {
      if (!api.ipadDisplayStart) return;
      setBusy(true);
      setError(null);
      try {
        const res = await api.ipadDisplayStart({
          targetCode,
          remotePlatform,
          extendDisplay: ext,
        });
        setStatus(res);
        setExtendDisplay(res.extendDisplay);
        setEpIdx(0);
      } catch (e) {
        setError(errorText(e));
      } finally {
        setBusy(false);
      }
    },
    [targetCode, remotePlatform],
  );

  useEffect(() => {
    void startOrRefresh(extendDisplay);
  }, [startOrRefresh]);

  const stopService = async () => {
    if (!api.ipadDisplayStop) return;
    setBusy(true);
    setError(null);
    try {
      const res = await api.ipadDisplayStop();
      setStatus(res);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const activeEp = status?.endpoints[epIdx] ?? status?.endpoints[0] ?? null;

  const isLocal = status?.isLocalHost ?? !targetCode;
  const remotePrimary =
    remoteSession?.displays.find((d) => d.primary) ?? remoteSession?.displays[0] ?? null;
  const ipadEditorPrimarySize = isLocal
    ? { width: arrangement?.primary?.width ?? 1920, height: arrangement?.primary?.height ?? 1080 }
    : { width: remotePrimary?.width ?? 1920, height: remotePrimary?.height ?? 1080 };
  const ipadEditorPrimaryLabel = isLocal
    ? arrangement?.primary?.name || t("arr.primaryFallback")
    : status?.targetName || remoteSession?.hostName || t("arr.primaryFallback");
  const ipadEditorSecSize = isLocal
    ? {
        width: arrangement?.virtualDisplay?.width ?? 1194,
        height: arrangement?.virtualDisplay?.height ?? 834,
      }
    : {
        width: remoteSession?.virtualDisplay?.width || 1194,
        height: remoteSession?.virtualDisplay?.height || 834,
      };
  const ipadEditorValue = isLocal
    ? (arrangement?.ipadPlacement ?? DEFAULT_PLACEMENT)
    : remotePlacement;
  const ipadEditorSub = isLocal
    ? arrangement?.virtualDisplay
      ? t("arr.activeSub")
      : undefined
    : remoteSession?.virtualDisplay?.state === "active"
      ? t("arr.activeSub")
      : undefined;

  return (
    <div className="ipad-panel">
      {error && (
        <div className="tool-banner danger">
          <IconWarn size={15} />
          <span>{error}</span>
        </div>
      )}

      {busy && !status?.active && (
        <div className="ipad-loading muted small">
          <span className="spinner" />
          <span>{t("ipad.starting")}</span>
        </div>
      )}

      {status?.active && activeEp ? (
        <>
          <div className="ipad-top-bar">
            <span className="sm-active-pill">
              <IconCheck size={14} />
              <span>
                {status.isLocalHost
                  ? t("ipad.targetLocal", { name: status.targetName || status.targetCode })
                  : t("ipad.targetRemote", { name: status.targetName || status.targetCode })}
              </span>
            </span>

            {status.supportsVirtualDisplay ? (
              <label className="sm-check">
                <input
                  type="checkbox"
                  className="switch"
                  checked={extendDisplay}
                  disabled={busy}
                  onChange={(e) => {
                    const next = e.target.checked;
                    setExtendDisplay(next);
                    void startOrRefresh(next);
                  }}
                />
                <span>{t("ipad.modeExtend")}</span>
              </label>
            ) : (
              <span className="muted small">{t("ipad.modeMirrorNote")}</span>
            )}
          </div>

          {status.supportsVirtualDisplay && extendDisplay && (
            <>
              <DisplayArrangementEditor
                title={t("arr.ipadTitle")}
                primaryLabel={ipadEditorPrimaryLabel}
                secondaryLabel={t("arr.ipadTile")}
                secondarySubLabel={ipadEditorSub}
                primarySize={ipadEditorPrimarySize}
                secondarySize={ipadEditorSecSize}
                value={ipadEditorValue}
                disabled={busy || placementBusy}
                onCommit={(next) => void handleIpadPlacementCommit(next)}
              />

              <div className="sm-win-wake-box">
                <label className="sm-check">
                  <input
                    type="checkbox"
                    className="switch"
                    checked={warmStandby}
                    disabled={warmBusy || busy}
                    onChange={(e) => void toggleWarmStandby(e.target.checked)}
                  />
                  <span>{t("ipad.warmStandby")}</span>
                </label>
                <div className="muted small sm-sub-hint">{t("ipad.warmStandbyHint")}</div>
              </div>
            </>
          )}

          <div className="ipad-qr-grid">
            <div className="ipad-qr-col">
              <div className="ipad-qr-frame">
                <QrCodeSvg value={activeEp.httpsUrl} size={132} />
              </div>
              <div className="ipad-qr-caption">{t("ipad.scanCaption")}</div>
              {status.endpoints.length > 1 && (
                <div className="ipad-ep-pills">
                  {status.endpoints.map((ep, idx) => (
                    <button
                      key={ep.ip}
                      type="button"
                      className={`ipad-ep-pill ${idx === epIdx ? "active" : ""}`}
                      onClick={() => setEpIdx(idx)}
                    >
                      {ep.ip}
                    </button>
                  ))}
                </div>
              )}
            </div>

            <div className="ipad-steps-col">
              <ol className="ipad-steps">
                <li>
                  <span className="ipad-step-num">1</span>
                  <div>
                    <div className="ipad-step-title">{t("ipad.step1Title")}</div>
                    <div className="muted small">{t("ipad.step1Desc")}</div>
                  </div>
                </li>
                <li>
                  <span className="ipad-step-num">2</span>
                  <div>
                    <div className="ipad-step-title">{t("ipad.step2Title")}</div>
                    <div className="muted small">{t("ipad.step2Desc")}</div>
                  </div>
                </li>
                <li>
                  <span className="ipad-step-num">3</span>
                  <div>
                    <div className="ipad-step-title">{t("ipad.step3Title")}</div>
                    <div className="muted small">{t("ipad.step3Desc")}</div>
                  </div>
                </li>
              </ol>

              <div className="ipad-url-bar">
                <code className="ipad-url-code">{activeEp.shortHttp.replace(/^http:\/\//, "")}</code>
                <div className="ipad-url-actions">
                  <button
                    type="button"
                    className="ghost-btn small"
                    onClick={() =>
                      void navigator.clipboard?.writeText(activeEp.httpsUrl).then(() => {
                        setCopied(true);
                        setTimeout(() => setCopied(false), 1500);
                      })
                    }
                  >
                    {copied ? <IconCheck size={14} /> : <IconCopy size={14} />}
                    <span>{t(copied ? "ipad.copiedUrl" : "ipad.copyUrl")}</span>
                  </button>
                  <button
                    type="button"
                    className="ghost-btn small danger-text"
                    disabled={busy}
                    onClick={() => void stopService()}
                  >
                    <span>{t("ipad.stopBtn")}</span>
                  </button>
                </div>
              </div>
              <div className="muted small">{t("ipad.manualTip", { addr: activeEp.shortHttp.replace(/^http:\/\//, "") })}</div>
            </div>
          </div>
        </>
      ) : (
        !busy && (
          <div className="sm-card-foot">
            <button
              type="button"
              className="primary-btn small"
              disabled={busy}
              onClick={() => void startOrRefresh(extendDisplay)}
            >
              <IconDualScreen size={15} />
              <span>{t("ipad.startBtn")}</span>
            </button>
          </div>
        )
      )}
    </div>
  );
}

export function IpadDisplayModal({
  onClose,
  targetCode = null,
  remotePlatform = null,
}: {
  onClose: () => void;
  targetCode?: string | null;
  remotePlatform?: Platform | null;
}) {
  useT();
  return (
    <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="tool-modal sm-modal" role="dialog" aria-label={t("ipad.modalTitle")}>
        <header className="tool-modal-head">
          <div className="tool-modal-title">
            <IconDualScreen size={18} />
            <span>{t("ipad.modalTitle")}</span>
          </div>
          <button className="icon-btn" onClick={onClose} aria-label="Close">
            <IconClose size={16} />
          </button>
        </header>
        <div className="sm-body">
          <section className="sm-card">
            <div className="sm-card-head">
              <IconDualScreen size={18} />
              <div>
                <div className="sm-card-title">{t("sm.vdisplayTitle")}</div>
                <div className="muted small">{t("sm.vdisplayDesc")}</div>
              </div>
            </div>
            <IpadDisplayPanel targetCode={targetCode} remotePlatform={remotePlatform} />
          </section>
        </div>
      </div>
    </div>
  );
}
