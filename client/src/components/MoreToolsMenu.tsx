// "更多工具"弹出抽屉菜单：
// 整合独立文件传输、观看模式（防误触只读锁）、免亮屏加密终端、端到端加密端口映射、副屏借用/跨屏直控，以及远程电源快捷操作。
import { useState } from "react";
import { api, type PowerAction } from "../lib/api";
import { t, useT } from "../lib/i18n";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import {
  IconChevron,
  IconClose,
  IconDualScreen,
  IconEye,
  IconFolder,
  IconKey,
  IconLock,
  IconMoon,
  IconMouse,
  IconPhone,
  IconPort,
  IconPower,
  IconRefresh,
  IconTerminal,
} from "./Icons";
import { Popover } from "./Popover";

export type ToolDialogKind = "files" | "terminal" | "portForward" | "screenMode" | "unlockSecret";

export function MoreToolsMenu({
  s,
  live,
  onOpenTool,
  onClose,
}: {
  s: RemoteSession;
  live: boolean;
  onOpenTool: (kind: ToolDialogKind) => void;
  onClose: () => void;
}) {
  useT();
  useSession(s);
  const [confirmPower, setConfirmPower] = useState<"reboot" | "shutdown" | null>(null);
  const isDesktopHost = s.hostPlatform !== "android";

  const runPower = (action: PowerAction) => {
    s.sendPower(action);
    onClose();
  };

  return (
    <Popover onClose={onClose} className="dropdown more-tools-menu">
      <div className="dd-title pop-title">{t("tools.more")}</div>

      {isDesktopHost && (
        <button
          className="dd-item tools-row"
          disabled={!live}
          onClick={() => {
            onClose();
            onOpenTool("files");
          }}
        >
          <span className="tools-row-icon">
            <IconFolder size={17} />
          </span>
          <span className="tools-row-text">
            <span>{t("tools.files")}</span>
            <span className="muted small block">{t("tools.filesHint")}</span>
          </span>
          <span className="tools-row-chevron">
            <IconChevron size={14} />
          </span>
        </button>
      )}

      <label className="dd-item toggle tools-row">
        <span className="tools-row-icon">
          <IconEye size={17} />
        </span>
        <span className="tools-row-text">
          <span>{t("tools.viewOnly")}</span>
          <span className="muted small block">{t("tools.viewOnlyHint")}</span>
        </span>
        <input
          type="checkbox"
          className="switch"
          checked={s.viewOnly}
          onChange={(e) => s.setViewOnly(e.target.checked)}
        />
      </label>

      {!isDesktopHost && (
        <>
          <label className="dd-item toggle tools-row">
            <span className="tools-row-icon">
              <IconMouse size={17} />
            </span>
            <span className="tools-row-text">
              <span>{t("phone.mouseShortcuts")}</span>
              <span className="muted small block">{t("phone.mouseShortcutsHint")}</span>
            </span>
            <input
              type="checkbox"
              className="switch"
              checked={s.mousePhoneShortcuts}
              onChange={(e) => s.setMousePhoneShortcuts(e.target.checked)}
            />
          </label>
          {api.kind === "desktop" && (
            <button
              className="dd-item tools-row"
              disabled={!live}
              onClick={() => {
                onClose();
                if (s.isPhonePopped) s.dockPhone();
                else s.popOutPhone();
              }}
            >
              <span className="tools-row-icon">
                <IconPhone size={17} />
              </span>
              <span className="tools-row-text">
                <span>{s.isPhonePopped ? t("phone.pipDock") : t("phone.pip")}</span>
                <span className="muted small block">{t("phone.pipTitle")}</span>
              </span>
            </button>
          )}
          {api.unlockSecretHas && (
            <button
              className="dd-item tools-row"
              onClick={() => {
                onClose();
                onOpenTool("unlockSecret");
              }}
            >
              <span className="tools-row-icon">
                <IconKey size={17} />
              </span>
              <span className="tools-row-text">
                <span>{t("phone.fillPin")}</span>
                <span className="muted small block">
                  {t(s.hasUnlockSecret ? "unlock.menuHintSaved" : "unlock.menuHintUnset")}
                </span>
              </span>
              <span className="tools-row-chevron">
                <IconChevron size={14} />
              </span>
            </button>
          )}
        </>
      )}

      {isDesktopHost && (
        <>
          <button
            className="dd-item tools-row"
            disabled={!live || s.viewOnly}
            onClick={() => {
              onClose();
              onOpenTool("terminal");
            }}
          >
            <span className="tools-row-icon">
              <IconTerminal size={17} />
            </span>
            <span className="tools-row-text">
              <span>{t("tools.terminal")}</span>
              <span className="muted small block">{t("tools.terminalHint")}</span>
            </span>
            <span className="tools-row-chevron">
              <IconChevron size={14} />
            </span>
          </button>

          <button
            className="dd-item tools-row"
            disabled={!live || s.viewOnly}
            onClick={() => {
              onClose();
              onOpenTool("portForward");
            }}
          >
            <span className="tools-row-icon">
              <IconPort size={17} />
            </span>
            <span className="tools-row-text">
              <span>{t("tools.portForward")}</span>
              <span className="muted small block">{t("tools.portForwardHint")}</span>
            </span>
            <span className="tools-row-chevron">
              <IconChevron size={14} />
            </span>
          </button>

          <button
            className="dd-item tools-row"
            disabled={!live || s.viewOnly}
            onClick={() => {
              onClose();
              onOpenTool("screenMode");
            }}
          >
            <span className="tools-row-icon">
              <IconDualScreen size={17} />
            </span>
            <span className="tools-row-text">
              <span>{t("tools.screenMode")}</span>
              <span className="muted small block">{t("tools.screenModeHint")}</span>
            </span>
            {(s.isBorrowingSecondary || Boolean(s.kvmMode) || s.virtualDisplay?.state === "active") && (
              <span className="tb-dot" style={{ position: "static" }} />
            )}
            <span className="tools-row-chevron">
              <IconChevron size={14} />
            </span>
          </button>

          {api.unlockSecretHas && (s.hostPlatform === "windows" || s.hostPlatform === "mac") && (
            <button
              className="dd-item tools-row"
              onClick={() => {
                onClose();
                onOpenTool("unlockSecret");
              }}
            >
              <span className="tools-row-icon">
                <IconKey size={17} />
              </span>
              <span className="tools-row-text">
                <span>{t("unlock.menuTitle")}</span>
                <span className="muted small block">
                  {t(s.hasUnlockSecret ? "unlock.menuHintSaved" : "unlock.menuHintUnset")}
                </span>
              </span>
              {s.hasUnlockSecret && <span className="tb-dot" style={{ position: "static" }} />}
              <span className="tools-row-chevron">
                <IconChevron size={14} />
              </span>
            </button>
          )}

          <div className="dd-sep" />

          <div className="tools-power-grid">
            <button className="dd-item" disabled={!live || s.viewOnly} onClick={() => runPower("lock")}>
              <span className="dd-main">
                <IconLock size={15} />
                <span>{t("power.lock")}</span>
              </span>
            </button>
            <button className="dd-item" disabled={!live || s.viewOnly} onClick={() => runPower("sleep")}>
              <span className="dd-main">
                <IconMoon size={15} />
                <span>{t("power.sleep")}</span>
              </span>
            </button>
          </div>

          {confirmPower === "reboot" ? (
            <div className="dd-row">
              <button
                className="dd-item"
                style={{ background: "var(--danger)", color: "#fff" }}
                disabled={!live || s.viewOnly}
                onClick={() => runPower("reboot")}
              >
                <span className="dd-main">
                  <IconRefresh size={16} />
                  <span>{t("power.confirmReboot")}</span>
                </span>
              </button>
              <button className="dd-icon" title={t("confirm.cancel")} onClick={() => setConfirmPower(null)}>
                <IconClose size={15} />
              </button>
            </div>
          ) : (
            <button className="dd-item" disabled={!live || s.viewOnly} onClick={() => setConfirmPower("reboot")}>
              <span className="dd-main">
                <IconRefresh size={16} />
                <span>{t("power.reboot")}</span>
              </span>
            </button>
          )}

          {confirmPower === "shutdown" ? (
            <div className="dd-row">
              <button
                className="dd-item"
                style={{ background: "var(--danger)", color: "#fff" }}
                disabled={!live || s.viewOnly}
                onClick={() => runPower("shutdown")}
              >
                <span className="dd-main">
                  <IconPower size={16} />
                  <span>{t("power.confirmShutdown")}</span>
                </span>
              </button>
              <button className="dd-icon" title={t("confirm.cancel")} onClick={() => setConfirmPower(null)}>
                <IconClose size={15} />
              </button>
            </div>
          ) : (
            <button className="dd-item" disabled={!live || s.viewOnly} onClick={() => setConfirmPower("shutdown")}>
              <span className="dd-main">
                <IconPower size={16} />
                <span>{t("power.shutdown")}</span>
              </span>
            </button>
          )}
        </>
      )}
    </Popover>
  );
}
