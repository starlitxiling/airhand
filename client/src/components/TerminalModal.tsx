// 免亮屏加密交互式伪终端面板：
// 支持最多 4 个并发标签页、窗口大小自适应（TIOCSWINSZ）、xterm-256color / truecolor 渲染、剪贴板复制粘贴与触屏快捷按键。
import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "../lib/api";
import { base64ToBytes, bytesToBase64, textToBase64 } from "../lib/b64";
import { t, useT } from "../lib/i18n";
import type { RemoteSession } from "../lib/session";
import { useSession } from "../lib/store";
import { encodeTermKey, TermBuffer } from "../lib/term-buffer";
import { IconCheck, IconClipboard, IconClose, IconCopy, IconPlus, IconTerminal, IconWarn } from "./Icons";

interface TabState {
  id: number;
  label: string;
  shell: string;
  admin: boolean;
  opened: boolean;
  exited: number | null | undefined;
  error: string | null;
  buf: TermBuffer;
}

const MAX_TABS = 4;
const CHAR_W = 8.4;
const LINE_H = 18;

export function TerminalModal({
  s,
  onClose,
  fullPage = false,
}: {
  s: RemoteSession;
  onClose: () => void;
  fullPage?: boolean;
}) {
  useT();
  useSession(s);
  const isWinHost = s.hostPlatform === "windows";
  const nextTermId = useRef(1);
  const [tabs, setTabs] = useState<TabState[]>([]);
  const [activeId, setActiveId] = useState<number>(0);
  const [shellChoice, setShellChoice] = useState<string>("auto");
  const shellChoiceRef = useRef(shellChoice);
  shellChoiceRef.current = shellChoice;
  const [, setTick] = useState(0);
  const [copied, setCopied] = useState(false);
  const [mobileCmd, setMobileCmd] = useState("");
  const viewportRef = useRef<HTMLDivElement>(null);
  const dimsRef = useRef({ cols: 96, rows: 26 });
  const tabsRef = useRef<TabState[]>([]);
  tabsRef.current = tabs;

  const bump = useCallback(() => setTick((n) => n + 1), []);

  const openNewTab = useCallback(
    (opts?: { shell?: string; admin?: boolean }) => {
      if (tabsRef.current.length >= MAX_TABS || s.viewOnly) return;
      const id = nextTermId.current++;
      const { cols, rows } = dimsRef.current;
      const reqShell = opts?.shell ?? shellChoiceRef.current;
      const reqAdmin = Boolean(opts?.admin);
      const buf = new TermBuffer(cols, rows);
      buf.onReply = (seq) => {
        if (!s.viewOnly) {
          s.termInput(id, textToBase64(seq));
        }
      };
      const tab: TabState = {
        id,
        label: `#${id}`,
        shell: "",
        admin: reqAdmin,
        opened: false,
        exited: undefined,
        error: null,
        buf,
      };
      setTabs((prev) => [...prev, tab]);
      setActiveId(id);
      s.termOpen(id, cols, rows, {
        shell: reqShell === "auto" ? null : reqShell,
        admin: reqAdmin,
      });
      requestAnimationFrame(() => viewportRef.current?.focus());
    },
    [s],
  );

  const closeTab = useCallback(
    (id: number) => {
      s.termClose(id);
      setTabs((prev) => {
        const next = prev.filter((x) => x.id !== id);
        if (next.length === 0) {
          onClose();
          return next;
        }
        setActiveId((cur) => (cur === id ? next[next.length - 1].id : cur));
        return next;
      });
    },
    [s, onClose],
  );

  // 初次打开时自动创建一个终端标签，并在面板关闭时回收所有远端 PTY 子进程
  useEffect(() => {
    if (!s.viewOnly && tabsRef.current.length === 0) {
      openNewTab();
    }
    const unsub = s.onTermEvent((ev) => {
      const target = tabsRef.current.find((x) => x.id === ev.termId);
      if (!target) return;
      if (ev.type === "termOpened") {
        target.opened = ev.ok;
        target.shell = ev.shell;
        if (typeof ev.admin === "boolean") {
          target.admin = ev.admin;
        }
        if (!ev.ok) {
          target.error = ev.detail ?? "failed to open terminal";
        } else {
          const base = ev.shell.split(/[\\/]/).pop() || ev.shell;
          target.label = `${base} #${target.id}`;
        }
        bump();
      } else if (ev.type === "termOutput") {
        target.buf.feedBytes(base64ToBytes(ev.dataB64));
        if (target.buf.title) {
          target.label = target.buf.title.slice(0, 28);
        }
        bump();
        requestAnimationFrame(() => {
          const vp = viewportRef.current;
          if (vp) vp.scrollTop = vp.scrollHeight;
        });
      } else if (ev.type === "termExited") {
        target.exited = ev.exitCode ?? 0;
        target.buf.feedText(`\r\n\x1b[90m[${t("term.exited", { code: String(ev.exitCode ?? 0) })}]\x1b[0m\r\n`);
        bump();
      }
    });
    return () => {
      unsub();
      for (const tab of tabsRef.current) {
        s.termClose(tab.id);
      }
    };
  }, [s, openNewTab, bump]);

  // 监听视口尺寸变化，实时调整 cols × rows 并同步给远端 PTY
  useEffect(() => {
    const el = viewportRef.current;
    if (!el) return;
    const measure = () => {
      const rect = el.getBoundingClientRect();
      if (rect.width < 120 || rect.height < 80) return;
      const cols = Math.max(40, Math.min(240, Math.floor((rect.width - 28) / CHAR_W)));
      const rows = Math.max(10, Math.min(100, Math.floor((rect.height - 20) / LINE_H)));
      if (cols === dimsRef.current.cols && rows === dimsRef.current.rows) return;
      dimsRef.current = { cols, rows };
      for (const tab of tabsRef.current) {
        tab.buf.resize(cols, rows);
        if (tab.opened && tab.exited === undefined) {
          s.termResize(tab.id, cols, rows);
        }
      }
      bump();
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [s, bump]);

  const active = tabs.find((x) => x.id === activeId) ?? tabs[0] ?? null;

  const sendBytes = (bytes: Uint8Array) => {
    if (!active || s.viewOnly || active.exited !== undefined) return;
    s.termInput(active.id, bytesToBase64(bytes));
  };

  const sendText = (txt: string) => {
    if (!active || !txt || s.viewOnly || active.exited !== undefined) return;
    s.termInput(active.id, textToBase64(txt));
  };

  const handlePaste = async () => {
    try {
      const txt = await api.localClipboardText();
      if (txt) sendText(txt);
    } catch {
      /* clipboard blocked */
    }
  };

  const handleCopyAll = async () => {
    if (!active) return;
    const sel = window.getSelection()?.toString();
    const txt = sel && sel.trim().length > 0 ? sel : active.buf.toPlainText();
    try {
      await navigator.clipboard.writeText(txt);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {
      /* ignore */
    }
  };

  const lines = active ? active.buf.renderLines(true) : [];

  const panel = (
      <div
        className={`tool-modal term-modal ${fullPage ? "term-fullpage" : ""}`}
        role={fullPage ? undefined : "dialog"}
        aria-label={t("term.title")}
      >
        <header className="tool-modal-head term-head">
          <div className="term-tabs">
            <span className="term-brand">
              <IconTerminal size={17} />
            </span>
            {tabs.map((tab) => (
              <div
                key={tab.id}
                className={`term-tab ${tab.id === active?.id ? "active" : ""} ${tab.admin ? "is-admin" : ""}`}
                onClick={() => {
                  setActiveId(tab.id);
                  viewportRef.current?.focus();
                }}
              >
                {tab.admin && (
                  <span className="term-admin-badge" title={t("term.adminBadgeTip")}>
                    {t("term.adminBadge")}
                  </span>
                )}
                <span className="ellipsis">{tab.label}</span>
                <button
                  className="term-tab-close"
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTab(tab.id);
                  }}
                >
                  <IconClose size={12} />
                </button>
              </div>
            ))}
          </div>

          {tabs.length < MAX_TABS && !s.viewOnly && (
            <div className="term-new-group">
              <select
                className="term-shell-select"
                value={shellChoice}
                aria-label={t("term.shellSelect")}
                title={t("term.shellSelect")}
                onChange={(e) => setShellChoice(e.target.value)}
              >
                {isWinHost ? (
                  <>
                    <option value="auto">{t("term.shellAutoWin")}</option>
                    <option value="pwsh">PowerShell 7 (pwsh)</option>
                    <option value="powershell">Windows PowerShell</option>
                    <option value="cmd">CMD (cmd.exe)</option>
                  </>
                ) : (
                  <>
                    <option value="auto">{t("term.shellAutoUnix")}</option>
                    <option value="zsh">zsh</option>
                    <option value="bash">bash</option>
                    <option value="sh">sh</option>
                  </>
                )}
              </select>
              <button
                type="button"
                className="icon-btn term-add-btn"
                title={t("term.newTab")}
                onClick={() => openNewTab({ admin: false })}
              >
                <IconPlus size={15} />
              </button>
              {isWinHost && (
                <button
                  type="button"
                  className="term-admin-btn"
                  title={t("term.newAdminTabTip")}
                  onClick={() => openNewTab({ admin: true })}
                >
                  <span className="term-admin-bolt" aria-hidden="true">⚡</span>
                  <span>{t("term.newAdminTab")}</span>
                </button>
              )}
            </div>
          )}

          <div className="term-actions">
            {active && (
              <span className="muted small mono">
                {active.buf.cols}×{active.buf.rows}
              </span>
            )}
            <button className="ghost-btn small" onClick={() => void handleCopyAll()}>
              {copied ? <IconCheck size={14} /> : <IconCopy size={14} />}
              <span>{copied ? t("term.copied") : t("term.copyAll")}</span>
            </button>
            <button className="ghost-btn small" disabled={s.viewOnly} onClick={() => void handlePaste()}>
              <IconClipboard size={14} />
              <span>{t("term.paste")}</span>
            </button>
            <button
              className="ghost-btn small"
              onClick={() => {
                if (!active) return;
                active.buf.clear();
                bump();
              }}
            >
              {t("term.clear")}
            </button>
            <button className="icon-btn" onClick={onClose} aria-label="Close">
              <IconClose size={16} />
            </button>
          </div>
        </header>

        {s.viewOnly && (
          <div className="tool-banner warn">
            <IconWarn size={15} />
            <span>{t("term.readOnly")}</span>
          </div>
        )}

        {active?.error && (
          <div className="tool-banner danger">
            <IconWarn size={15} />
            <span>{active.error}</span>
          </div>
        )}

        <div
          ref={viewportRef}
          className="term-viewport mono"
          tabIndex={0}
          autoFocus
          onPaste={(e) => {
            const txt = e.clipboardData.getData("text");
            if (txt) {
              e.preventDefault();
              sendText(txt);
            }
          }}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "v" && !e.altKey) {
              return; // 交给原生 onPaste
            }
            if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "c" && window.getSelection()?.toString()) {
              return; // 有选中文本时允许系统复制
            }
            const encoded = encodeTermKey(e, active?.buf.appCursorKeys ?? false);
            if (encoded) {
              e.preventDefault();
              e.stopPropagation();
              sendBytes(encoded);
            }
          }}
        >
          {!active ? null : !active.opened && !active.error ? (
            <div className="term-loading muted">
              <span className="spinner" />
              <span>{t("term.connecting")}</span>
            </div>
          ) : (
            lines.map((row, rIdx) => (
              <div key={rIdx} className="term-line">
                {row.length === 0 ? (
                  "\u00a0"
                ) : (
                  row.map((sp, sIdx) => (
                    <span
                      key={sIdx}
                      className={`term-span ${sp.cursor ? "term-cursor" : ""} ${sp.flags & 1 ? "bold" : ""} ${sp.flags & 2 ? "dim" : ""} ${sp.flags & 4 ? "italic" : ""} ${sp.flags & 8 ? "under" : ""}`}
                      style={{
                        color: sp.fg ?? undefined,
                        backgroundColor: sp.bg ?? undefined,
                      }}
                    >
                      {sp.text}
                    </span>
                  ))
                )}
              </div>
            ))
          )}
        </div>

        <footer className="term-foot">
          <div className="term-quick-keys">
            {[
              { label: "Tab", seq: "\t" },
              { label: "Ctrl+C", seq: "\x03" },
              { label: "Ctrl+D", seq: "\x04" },
              { label: "Esc", seq: "\x1b" },
              { label: "↑", seq: "\x1b[A" },
              { label: "↓", seq: "\x1b[B" },
            ].map((k) => (
              <button
                key={k.label}
                type="button"
                className="term-key-pill"
                disabled={s.viewOnly}
                onClick={() => {
                  sendText(k.seq);
                  viewportRef.current?.focus();
                }}
              >
                {k.label}
              </button>
            ))}
          </div>
          <form
            className="term-cmd-form"
            onSubmit={(e) => {
              e.preventDefault();
              if (!mobileCmd) return;
              sendText(`${mobileCmd}\r`);
              setMobileCmd("");
            }}
          >
            <input
              className="tool-input small mono"
              value={mobileCmd}
              disabled={s.viewOnly}
              placeholder={t("term.inputPlaceholder")}
              onChange={(e) => setMobileCmd(e.target.value)}
            />
          </form>
        </footer>
      </div>
  );
  if (fullPage) return panel;
  return (
    <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      {panel}
    </div>
  );
}
