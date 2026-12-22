// iPad 无线扩展副屏一键重连与手输 6 位安全配对浮层：
// 当电脑重启、锁屏或网络中断时保留在全屏界面中央，提供大触控区「立即重连」按钮与渐进自动探测（3s → 5s → 8s），
// 并在手输网址未携带令牌或密钥已重置时支持输入电脑端弹窗的 6 位临时配对码换取持久书签。
import { useEffect, useRef, useState } from "react";
import { t, useT } from "../lib/i18n";
import type { IpadHostEntry } from "../lib/ipad-launch";
import { IconDualScreen, IconKey, IconRefresh, IconWarn } from "./Icons";
import { IpadHostChipBar } from "./IpadHostSwitcher";

export type IpadOverlayMode =
  | "connecting"
  | "disconnected"
  | "not_ready"
  | "needs_pin";

export function IpadReconnectOverlay({
  mode,
  hostName,
  busy,
  errorText,
  onReconnect,
  onSubmitPin,
  onExitIpadMode,
  hosts,
  activeToken,
  onSwitchHost,
  onForgetHost,
}: {
  mode: IpadOverlayMode;
  hostName: string | null;
  busy: boolean;
  errorText: string | null;
  onReconnect: () => void;
  onSubmitPin: (pin: string) => Promise<void>;
  onExitIpadMode: () => void;
  hosts?: readonly IpadHostEntry[];
  activeToken?: string | null;
  onSwitchHost?: (host: IpadHostEntry) => void;
  onForgetHost?: (host: IpadHostEntry) => void;
}) {
  useT();
  const [pin, setPin] = useState("");
  const [pinBusy, setPinBusy] = useState(false);
  const [countdown, setCountdown] = useState<number | null>(null);
  const backoffIdxRef = useRef(0);
  const onReconnectRef = useRef(onReconnect);
  onReconnectRef.current = onReconnect;

  // 断开 / 等待就绪时按 3s → 5s → 8s 自动探测恢复；页面切后台暂停，回到前台立即探测一次
  useEffect(() => {
    if (mode !== "disconnected" && mode !== "not_ready") {
      backoffIdxRef.current = 0;
      setCountdown(null);
      return;
    }
    const schedule = [3, 5, 8];
    let remaining = schedule[Math.min(backoffIdxRef.current, schedule.length - 1)];
    setCountdown(remaining);

    const tick = window.setInterval(() => {
      if (document.hidden) return;
      remaining -= 1;
      if (remaining <= 0) {
        backoffIdxRef.current = Math.min(backoffIdxRef.current + 1, schedule.length - 1);
        remaining = schedule[backoffIdxRef.current];
        setCountdown(remaining);
        onReconnectRef.current();
      } else {
        setCountdown(remaining);
      }
    }, 1000);

    const onVisibility = () => {
      if (!document.hidden) {
        backoffIdxRef.current = 0;
        setCountdown(schedule[0]);
        onReconnectRef.current();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);

    return () => {
      window.clearInterval(tick);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [mode]);

  const handlePinSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const digits = pin.replace(/\D/g, "");
    if (digits.length !== 6 || pinBusy) return;
    setPinBusy(true);
    try {
      await onSubmitPin(digits);
    } finally {
      setPinBusy(false);
    }
  };

  const title = hostName || t("ipad.reconnectTitle");
  const subtitle =
    mode === "connecting"
      ? t("ipad.reconnectConnecting")
      : mode === "not_ready"
        ? t("ipad.reconnectNotReady")
        : mode === "needs_pin"
          ? t("ipad.reconnectNeedsPin")
          : t("ipad.reconnectDisconnected");

  const statusTone =
    mode === "connecting" ? "connecting" : mode === "needs_pin" ? "auth" : "offline";

  return (
    <div className="ipad-reconnect-backdrop" role="dialog" aria-modal="true" aria-label={title}>
      <div className="ipad-reconnect-card">
        <div className={`ipad-reconnect-icon ${statusTone}`}>
          {mode === "needs_pin" ? <IconKey size={26} /> : <IconDualScreen size={26} />}
        </div>

        <div className="ipad-reconnect-head">
          <div className="ipad-reconnect-title">{title}</div>
          <div className="ipad-reconnect-sub">{subtitle}</div>
        </div>

        {errorText && (
          <div className="ipad-reconnect-err">
            <IconWarn size={15} />
            <span>{errorText}</span>
          </div>
        )}

        {mode === "needs_pin" ? (
          <form className="ipad-pin-form" onSubmit={(e) => void handlePinSubmit(e)}>
            <input
              type="text"
              inputMode="numeric"
              autoComplete="one-time-code"
              maxLength={6}
              className="ipad-pin-input"
              placeholder="000000"
              value={pin}
              onChange={(e) => setPin(e.target.value.replace(/\D/g, "").slice(0, 6))}
              aria-label={t("ipad.pinPlaceholder")}
              autoFocus
            />
            <button
              type="submit"
              className="primary-btn ipad-reconnect-btn"
              disabled={pin.replace(/\D/g, "").length !== 6 || pinBusy}
            >
              {pinBusy && <span className="spinner" />}
              <span>{t("ipad.pinSubmit")}</span>
            </button>
          </form>
        ) : (
          <div className="ipad-reconnect-actions">
            <button
              type="button"
              className="primary-btn ipad-reconnect-btn"
              disabled={busy}
              onClick={() => {
                backoffIdxRef.current = 0;
                onReconnect();
              }}
            >
              {busy ? <span className="spinner" /> : <IconRefresh size={17} />}
              <span>{busy ? t("ipad.reconnectTrying") : t("ipad.reconnectNow")}</span>
            </button>

            {countdown !== null && !busy && (
              <div className="ipad-reconnect-countdown">
                {t("ipad.reconnectAutoIn", { sec: countdown })}
              </div>
            )}
          </div>
        )}

        <button type="button" className="ghost-btn small ipad-reconnect-exit" onClick={onExitIpadMode}>
          {t("ipad.reconnectBackHome")}
        </button>

        {hosts && hosts.length >= 2 && onSwitchHost && onForgetHost && (
          <IpadHostChipBar
            hosts={hosts}
            activeToken={activeToken ?? null}
            onSelect={onSwitchHost}
            onForget={onForgetHost}
          />
        )}
      </div>
    </div>
  );
}
