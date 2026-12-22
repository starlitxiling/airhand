// Compact iPad multi-host switcher (1-tap switching across previously paired hosts without QR rescan).
import { fmtCode } from "../lib/devices";
import { useT } from "../lib/i18n";
import type { IpadHostEntry } from "../lib/ipad-launch";
import { IconCheck, IconClose, IconMonitor } from "./Icons";
import { Popover } from "./Popover";

function hostLabel(h: IpadHostEntry): string {
  return h.name.trim() || (h.code ? fmtCode(h.code) : "Host");
}

/** Popover menu rendered inside the iPad session toolbar when 2+ hosts are paired. */
export function IpadHostSwitcherMenu({
  hosts,
  activeToken,
  onSelect,
  onForget,
  onClose,
}: {
  hosts: readonly IpadHostEntry[];
  activeToken: string | null;
  onSelect: (host: IpadHostEntry) => void;
  onForget: (host: IpadHostEntry) => void;
  onClose: () => void;
}) {
  const t = useT();
  return (
    <Popover onClose={onClose} className="dropdown ipad-host-menu">
      <div className="dd-title pop-title">
        <span>{t("ipad.switchHost")}</span>
        <span className="muted small">{t("ipad.switchHostHint")}</span>
      </div>
      <div className="ipad-host-list" role="menu" aria-label={t("ipad.switchHost")}>
        {hosts.map((h) => {
          const active = activeToken !== null && h.token === activeToken;
          const label = hostLabel(h);
          return (
            <div key={h.token} className={`ipad-host-row ${active ? "active" : ""}`}>
              <button
                type="button"
                role="menuitemradio"
                aria-checked={active}
                className="ipad-host-pick"
                onClick={() => {
                  onClose();
                  if (!active) onSelect(h);
                }}
              >
                <span className="ipad-host-icon" aria-hidden>
                  <IconMonitor size={14} />
                </span>
                <span className="ipad-host-meta">
                  <span className="ipad-host-name ellipsis">{label}</span>
                  {h.code && <span className="ipad-host-code">{fmtCode(h.code)}</span>}
                </span>
                {active && (
                  <span className="ipad-host-active" aria-label={t("ipad.hostActive")}>
                    <IconCheck size={14} />
                  </span>
                )}
              </button>
              <button
                type="button"
                className="ipad-host-forget"
                title={t("ipad.forgetHost")}
                aria-label={`${t("ipad.forgetHost")} ${label}`}
                onClick={(e) => {
                  e.stopPropagation();
                  onForget(h);
                }}
              >
                <IconClose size={12} />
              </button>
            </div>
          );
        })}
      </div>
    </Popover>
  );
}

/** Inline chip strip rendered on the iPad reconnect/entry overlay when 2+ hosts are paired. */
export function IpadHostChipBar({
  hosts,
  activeToken,
  onSelect,
  onForget,
}: {
  hosts: readonly IpadHostEntry[];
  activeToken: string | null;
  onSelect: (host: IpadHostEntry) => void;
  onForget: (host: IpadHostEntry) => void;
}) {
  const t = useT();
  if (hosts.length < 2) return null;
  return (
    <div className="ipad-host-strip" role="group" aria-label={t("ipad.switchHost")}>
      <div className="ipad-host-strip-label">{t("ipad.switchHost")}</div>
      <div className="ipad-host-chips">
        {hosts.map((h) => {
          const active = activeToken !== null && h.token === activeToken;
          const label = hostLabel(h);
          return (
            <div key={h.token} className={`ipad-host-chip ${active ? "active" : ""}`}>
              <button
                type="button"
                className="ipad-host-chip-btn"
                title={h.code ? `${label} · ${fmtCode(h.code)}` : label}
                onClick={() => {
                  if (!active) onSelect(h);
                }}
              >
                <span className={`dot ${active ? "live" : ""}`} aria-hidden />
                <span className="ellipsis">{label}</span>
              </button>
              <button
                type="button"
                className="ipad-host-chip-del"
                title={t("ipad.forgetHost")}
                aria-label={`${t("ipad.forgetHost")} ${label}`}
                onClick={(e) => {
                  e.stopPropagation();
                  onForget(h);
                }}
              >
                <IconClose size={11} />
              </button>
            </div>
          );
        })}
      </div>
    </div>
  );
}
