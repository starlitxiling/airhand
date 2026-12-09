// 要用户确认的操作（收不回来的）：关闭窗口（断开所有会话）、更换控制码、忘掉配对过的设备、退出 Airhand。
//
// 原生的 <dialog>（showModal）：页面其余部分不能点、焦点留在对话框里、Esc 和点外面关掉、关掉后焦点回到原来的地方，
// 都是浏览器做的。默认焦点在"取消"上：手滑按了回车也不会做收不回来的事。
import { useEffect, useRef } from "react";
import { closeWindow, hostAction, quitApp } from "../lib/actions";
import { useT } from "../lib/i18n";
import { store, useStore, type Confirm } from "../lib/store";
import { IconKey, IconLogOut, IconPower, IconRefresh } from "./Icons";

const ICONS = { close: IconPower, newCode: IconRefresh, forgetPaired: IconKey, quit: IconLogOut };

function run(c: NonNullable<Confirm>) {
  switch (c.kind) {
    case "close":
      return void closeWindow();
    case "quit":
      return void quitApp();
    case "newCode":
      store.setConfirm(null);
      return hostAction({ cmd: "newCode" });
    case "forgetPaired":
      store.setConfirm(null);
      return hostAction({ cmd: "forgetPaired" });
  }
}

export function ConfirmDialog() {
  const t = useT();
  const c = useStore((s) => s.confirm);
  const ref = useRef<HTMLDialogElement>(null);

  useEffect(() => {
    const d = ref.current;
    if (!d) return;
    if (c && !d.open) d.showModal();
    else if (!c && d.open) d.close();
  }, [c]);

  const n = c && "sessions" in c ? c.sessions : c && "n" in c ? c.n : 0;
  const Icon = c ? ICONS[c.kind] : IconPower;
  return (
    <dialog
      ref={ref}
      className="dialog"
      aria-labelledby="confirm-title"
      aria-describedby="confirm-body"
      {...({ closedby: "any" } as object)}
      onClose={() => {
        if (store.get().confirm) store.setConfirm(null);
      }}
      data-tauri-drag-region="false"
    >
      {c && (
        <>
          <div className={`dialog-icon ${c.kind === "newCode" ? "" : "danger"}`}>
            <Icon size={20} />
          </div>
          <h1 id="confirm-title" className="dialog-title">
            {t(`confirm.${c.kind}.title`)}
          </h1>
          <p id="confirm-body" className="dialog-body">
            {t(`confirm.${c.kind}.body`, { n })}
          </p>
          <div className="dialog-actions">
            <button className="ghost-btn" autoFocus onClick={() => store.setConfirm(null)}>
              {t("confirm.cancel")}
            </button>
            <button className={c.kind === "newCode" ? "primary-btn" : "danger-btn"} onClick={() => run(c)}>
              {t(`confirm.${c.kind}.ok`)}
            </button>
          </div>
        </>
      )}
    </dialog>
  );
}
