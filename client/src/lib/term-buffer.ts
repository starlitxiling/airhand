// 轻量级纯 TypeScript VT100 / xterm-256color / truecolor 终端屏幕缓冲与键盘编码器。
//
// 支持：增量 UTF-8 流解码、光标寻址、擦除、滚动区域（DECSTBM）、备用屏幕缓冲（?1049h / ?1049l，支持 vim / htop）、
// 16 色 / 256 色 / 24-bit RGB 真彩与粗体/反色/下划线属性、2000 行回滚缓冲，以及物理按键到终端字节序列映射。

export interface CellStyle {
  fg: string | null;
  bg: string | null;
  bold: boolean;
  dim: boolean;
  italic: boolean;
  underline: boolean;
  inverse: boolean;
}

export interface TermCell {
  ch: string;
  fg: string | null;
  bg: string | null;
  flags: number; // 1=bold, 2=dim, 4=italic, 8=underline, 16=inverse
  /** 双宽字符（中日韩汉字/全角符号）占用的右侧占位格 */
  cont?: boolean;
}

/** 判断 Unicode 码点在等宽终端中是否占 2 列宽度（中日韩表意文字、全角标点等；Nerd Font PUA 图标保持 1 列） */
function isWideCodePoint(cp: number): boolean {
  return (
    (cp >= 0x1100 && cp <= 0x115f) ||
    cp === 0x2329 ||
    cp === 0x232a ||
    (cp >= 0x2e80 && cp <= 0x303e) ||
    (cp >= 0x3040 && cp <= 0x33bf) ||
    (cp >= 0x3400 && cp <= 0x4dbf) ||
    (cp >= 0x4e00 && cp <= 0xa4cf) ||
    (cp >= 0xa960 && cp <= 0xa97c) ||
    (cp >= 0xac00 && cp <= 0xd7a3) ||
    (cp >= 0xf900 && cp <= 0xfaff) ||
    (cp >= 0xfe10 && cp <= 0xfe6f) ||
    (cp >= 0xff01 && cp <= 0xff60) ||
    (cp >= 0xffe0 && cp <= 0xffe6) ||
    (cp >= 0x20000 && cp <= 0x3fffd)
  );
}

export interface TermSpan {
  text: string;
  fg: string | null;
  bg: string | null;
  flags: number;
  cursor?: boolean;
}

const F_BOLD = 1;
const F_DIM = 2;
const F_ITALIC = 4;
const F_UNDER = 8;
const F_INV = 16;

const ANSI_16 = [
  "#1d202f", "#f7768e", "#73daca", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#c0caf5",
  "#565f89", "#ff899d", "#9ece6a", "#f0c674", "#89b4fa", "#cba6f7", "#89dceb", "#eef0f8",
];

function color256(n: number): string | null {
  if (n < 0 || n > 255) return null;
  if (n < 16) return ANSI_16[n];
  if (n < 232) {
    const idx = n - 16;
    const r = Math.floor(idx / 36);
    const g = Math.floor((idx % 36) / 6);
    const b = idx % 6;
    const map = [0, 95, 135, 175, 215, 255];
    return `rgb(${map[r]},${map[g]},${map[b]})`;
  }
  const gray = 8 + (n - 232) * 10;
  return `rgb(${gray},${gray},${gray})`;
}

function emptyCell(fg: string | null = null, bg: string | null = null, flags = 0): TermCell {
  return { ch: " ", fg, bg, flags };
}

function blankRow(cols: number, fg: string | null = null, bg: string | null = null, flags = 0): TermCell[] {
  const row: TermCell[] = new Array(cols);
  for (let i = 0; i < cols; i++) row[i] = emptyCell(fg, bg, flags);
  return row;
}

export class TermBuffer {
  cols: number;
  rows: number;
  readonly maxScrollback: number;
  scrollback: TermCell[][] = [];
  grid: TermCell[][] = [];
  cx = 0;
  cy = 0;
  title = "";
  cursorVisible = true;
  appCursorKeys = false;
  /** 当远端 ConPTY / PSReadLine 发送终端查询序列（如 `\x1b[6n` 光标位置查询）时回写给 PTY 输入流 */
  onReply?: (seq: string) => void;

  private fg: string | null = null;
  private bg: string | null = null;
  private flags = 0;
  private scrollTop = 0;
  private scrollBottom: number;
  private savedCursor = { x: 0, y: 0 };
  private altSaved: { grid: TermCell[][]; cx: number; cy: number } | null = null;
  private decoder = new TextDecoder("utf-8", { fatal: false });
  private state: "ground" | "esc" | "csi" | "osc" | "osc_esc" = "ground";
  private csiBuf = "";
  private oscBuf = "";

  constructor(cols = 80, rows = 24, maxScrollback = 1800) {
    this.cols = Math.max(20, cols);
    this.rows = Math.max(5, rows);
    this.maxScrollback = maxScrollback;
    this.scrollBottom = this.rows - 1;
    this.grid = Array.from({ length: this.rows }, () => blankRow(this.cols));
  }

  resize(cols: number, rows: number) {
    const nc = Math.max(20, Math.min(400, cols));
    const nr = Math.max(5, Math.min(200, rows));
    if (nc === this.cols && nr === this.rows) return;
    const nextGrid: TermCell[][] = Array.from({ length: nr }, (_, r) => {
      const old = this.grid[r];
      if (!old) return blankRow(nc);
      const row = blankRow(nc);
      for (let c = 0; c < Math.min(nc, old.length); c++) row[c] = old[c];
      return row;
    });
    this.cols = nc;
    this.rows = nr;
    this.grid = nextGrid;
    this.scrollTop = 0;
    this.scrollBottom = nr - 1;
    this.cx = Math.min(this.cx, nc - 1);
    this.cy = Math.min(this.cy, nr - 1);
  }

  clear() {
    this.scrollback = [];
    this.grid = Array.from({ length: this.rows }, () => blankRow(this.cols));
    this.cx = 0;
    this.cy = 0;
  }

  feedBytes(bytes: Uint8Array) {
    const text = this.decoder.decode(bytes, { stream: true });
    if (text) this.feedText(text);
  }

  feedText(text: string) {
    for (const ch of text) {
      const code = ch.codePointAt(0) ?? 0;

      if (this.state === "osc") {
        if (code === 0x07) {
          this.finishOsc();
          this.state = "ground";
        } else if (code === 0x1b) {
          this.state = "osc_esc";
        } else if (this.oscBuf.length < 512) {
          this.oscBuf += ch;
        }
        continue;
      }
      if (this.state === "osc_esc") {
        if (ch === "\\") this.finishOsc();
        this.state = "ground";
        continue;
      }
      if (this.state === "esc") {
        if (ch === "[") {
          this.csiBuf = "";
          this.state = "csi";
        } else if (ch === "]") {
          this.oscBuf = "";
          this.state = "osc";
        } else {
          if (ch === "7") this.savedCursor = { x: this.cx, y: this.cy };
          else if (ch === "8") {
            this.cx = Math.min(this.cols - 1, this.savedCursor.x);
            this.cy = Math.min(this.rows - 1, this.savedCursor.y);
          } else if (ch === "M") {
            if (this.cy === this.scrollTop) this.scrollDownRegion(1);
            else if (this.cy > 0) this.cy--;
          } else if (ch === "c") {
            this.resetAttrs();
            this.clear();
          }
          this.state = "ground";
        }
        continue;
      }
      if (this.state === "csi") {
        if (code >= 0x40 && code <= 0x7e) {
          this.execCsi(this.csiBuf, ch);
          this.state = "ground";
        } else if (this.csiBuf.length < 128) {
          this.csiBuf += ch;
        } else {
          this.state = "ground";
        }
        continue;
      }

      // ground 状态
      if (code === 0x1b) {
        this.state = "esc";
      } else if (ch === "\r") {
        this.cx = 0;
      } else if (ch === "\n" || code === 0x0b || code === 0x0c) {
        this.lineFeed();
      } else if (ch === "\b" || code === 0x08) {
        if (this.cx > 0) this.cx--;
      } else if (ch === "\t") {
        this.cx = Math.min(this.cols - 1, (Math.floor(this.cx / 8) + 1) * 8);
      } else if (code >= 0x20) {
        const wide = isWideCodePoint(code);
        if (this.cx >= this.cols || (wide && this.cx + 1 >= this.cols)) {
          if (this.cx < this.cols) {
            this.grid[this.cy][this.cx] = emptyCell(this.fg, this.bg, this.flags);
          }
          this.cx = 0;
          this.lineFeed();
        }
        const row = this.grid[this.cy];
        // 若覆盖到了前一个双宽字符的右半格，先把左半格清空为空格
        if (row[this.cx]?.cont && this.cx > 0) {
          row[this.cx - 1] = emptyCell(row[this.cx - 1].fg, row[this.cx - 1].bg, row[this.cx - 1].flags);
        }
        if (!wide && this.cx + 1 < this.cols && row[this.cx + 1]?.cont) {
          row[this.cx + 1] = emptyCell(row[this.cx + 1].fg, row[this.cx + 1].bg, row[this.cx + 1].flags);
        }
        row[this.cx] = {
          ch,
          fg: this.fg,
          bg: this.bg,
          flags: this.flags,
        };
        if (wide && this.cx + 1 < this.cols) {
          if (this.cx + 2 < this.cols && row[this.cx + 2]?.cont) {
            row[this.cx + 2] = emptyCell(row[this.cx + 2].fg, row[this.cx + 2].bg, row[this.cx + 2].flags);
          }
          row[this.cx + 1] = {
            ch: "",
            fg: this.fg,
            bg: this.bg,
            flags: this.flags,
            cont: true,
          };
          this.cx += 2;
        } else {
          this.cx++;
        }
      }
    }
  }

  private lineFeed() {
    if (this.cy === this.scrollBottom) {
      this.scrollUpRegion(1);
    } else if (this.cy < this.rows - 1) {
      this.cy++;
    }
  }

  private scrollUpRegion(count: number) {
    const n = Math.max(1, Math.min(this.rows, count));
    for (let i = 0; i < n; i++) {
      const removed = this.grid.splice(this.scrollTop, 1)[0];
      if (this.scrollTop === 0 && !this.altSaved && removed) {
        this.scrollback.push(removed);
        if (this.scrollback.length > this.maxScrollback) {
          this.scrollback.shift();
        }
      }
      this.grid.splice(this.scrollBottom, 0, blankRow(this.cols));
    }
  }

  private scrollDownRegion(count: number) {
    const n = Math.max(1, Math.min(this.rows, count));
    for (let i = 0; i < n; i++) {
      this.grid.splice(this.scrollBottom, 1);
      this.grid.splice(this.scrollTop, 0, blankRow(this.cols));
    }
  }

  private finishOsc() {
    const semi = this.oscBuf.indexOf(";");
    if (semi > 0) {
      const cmd = this.oscBuf.slice(0, semi);
      if (cmd === "0" || cmd === "2") {
        this.title = this.oscBuf.slice(semi + 1);
      }
    }
  }

  private resetAttrs() {
    this.fg = null;
    this.bg = null;
    this.flags = 0;
  }

  private execCsi(raw: string, finalCh: string) {
    const priv = raw.startsWith("?");
    const body = priv ? raw.slice(1) : raw;
    const nums = body.length
      ? body.split(";").map((s) => (s === "" ? 0 : Number.parseInt(s, 10) || 0))
      : [];
    const p0 = nums[0] || 0;
    const p1 = nums[1] || 0;

    if (priv) {
      const on = finalCh === "h";
      if (finalCh === "h" || finalCh === "l") {
        for (const mode of nums) {
          if (mode === 1) this.appCursorKeys = on;
          else if (mode === 25) this.cursorVisible = on;
          else if (mode === 1049 || mode === 47 || mode === 1047) {
            if (on && !this.altSaved) {
              this.altSaved = {
                grid: this.grid.map((row) => row.map((cell) => ({ ...cell }))),
                cx: this.cx,
                cy: this.cy,
              };
              this.grid = Array.from({ length: this.rows }, () => blankRow(this.cols));
              this.cx = 0;
              this.cy = 0;
            } else if (!on && this.altSaved) {
              const saved = this.altSaved;
              this.altSaved = null;
              this.grid = saved.grid;
              this.resize(this.cols, this.rows);
              this.cx = Math.min(this.cols - 1, saved.cx);
              this.cy = Math.min(this.rows - 1, saved.cy);
            }
          }
        }
      }
      return;
    }

    switch (finalCh) {
      case "A":
        this.cy = Math.max(0, this.cy - Math.max(1, p0));
        break;
      case "B":
        this.cy = Math.min(this.rows - 1, this.cy + Math.max(1, p0));
        break;
      case "C":
        this.cx = Math.min(this.cols - 1, this.cx + Math.max(1, p0));
        break;
      case "D":
        this.cx = Math.max(0, this.cx - Math.max(1, p0));
        break;
      case "E":
        this.cy = Math.min(this.rows - 1, this.cy + Math.max(1, p0));
        this.cx = 0;
        break;
      case "F":
        this.cy = Math.max(0, this.cy - Math.max(1, p0));
        this.cx = 0;
        break;
      case "G":
        this.cx = Math.max(0, Math.min(this.cols - 1, Math.max(1, p0) - 1));
        break;
      case "d":
        this.cy = Math.max(0, Math.min(this.rows - 1, Math.max(1, p0) - 1));
        break;
      case "H":
      case "f":
        this.cy = Math.max(0, Math.min(this.rows - 1, Math.max(1, p0) - 1));
        this.cx = Math.max(0, Math.min(this.cols - 1, Math.max(1, p1) - 1));
        break;
      case "J": {
        if (p0 === 2 || p0 === 3) {
          if (p0 === 3) this.scrollback = [];
          this.grid = Array.from({ length: this.rows }, () => blankRow(this.cols, null, this.bg));
        } else if (p0 === 0) {
          for (let c = this.cx; c < this.cols; c++) this.grid[this.cy][c] = emptyCell(null, this.bg);
          for (let r = this.cy + 1; r < this.rows; r++) this.grid[r] = blankRow(this.cols, null, this.bg);
        } else if (p0 === 1) {
          for (let r = 0; r < this.cy; r++) this.grid[r] = blankRow(this.cols, null, this.bg);
          for (let c = 0; c <= Math.min(this.cx, this.cols - 1); c++) this.grid[this.cy][c] = emptyCell(null, this.bg);
        }
        break;
      }
      case "K": {
        const row = this.grid[this.cy];
        if (!row) break;
        if (p0 === 0) {
          for (let c = Math.min(this.cx, this.cols); c < this.cols; c++) row[c] = emptyCell(null, this.bg);
        } else if (p0 === 1) {
          for (let c = 0; c <= Math.min(this.cx, this.cols - 1); c++) row[c] = emptyCell(null, this.bg);
        } else if (p0 === 2) {
          this.grid[this.cy] = blankRow(this.cols, null, this.bg);
        }
        break;
      }
      case "X": {
        const n = Math.max(1, p0);
        for (let c = this.cx; c < Math.min(this.cols, this.cx + n); c++) {
          this.grid[this.cy][c] = emptyCell(null, this.bg);
        }
        break;
      }
      case "P": {
        const n = Math.max(1, p0);
        const row = this.grid[this.cy];
        row.splice(this.cx, n);
        while (row.length < this.cols) row.push(emptyCell(null, this.bg));
        break;
      }
      case "@": {
        const n = Math.max(1, p0);
        const row = this.grid[this.cy];
        for (let i = 0; i < n; i++) row.splice(this.cx, 0, emptyCell(null, this.bg));
        row.length = this.cols;
        break;
      }
      case "L": {
        const n = Math.max(1, p0);
        for (let i = 0; i < n && this.cy <= this.scrollBottom; i++) {
          this.grid.splice(this.scrollBottom, 1);
          this.grid.splice(this.cy, 0, blankRow(this.cols));
        }
        break;
      }
      case "M": {
        const n = Math.max(1, p0);
        for (let i = 0; i < n && this.cy <= this.scrollBottom; i++) {
          this.grid.splice(this.cy, 1);
          this.grid.splice(this.scrollBottom, 0, blankRow(this.cols));
        }
        break;
      }
      case "S":
        this.scrollUpRegion(Math.max(1, p0));
        break;
      case "T":
        this.scrollDownRegion(Math.max(1, p0));
        break;
      case "r": {
        const top = Math.max(0, (p0 || 1) - 1);
        const bot = Math.min(this.rows - 1, (p1 || this.rows) - 1);
        if (top < bot) {
          this.scrollTop = top;
          this.scrollBottom = bot;
          this.cx = 0;
          this.cy = 0;
        }
        break;
      }
      case "s":
        this.savedCursor = { x: this.cx, y: this.cy };
        break;
      case "u":
        this.cx = Math.min(this.cols - 1, this.savedCursor.x);
        this.cy = Math.min(this.rows - 1, this.savedCursor.y);
        break;
      case "m":
        this.applySgr(nums.length ? nums : [0]);
        break;
      case "n":
        if (p0 === 6) {
          this.onReply?.(`\x1b[${this.cy + 1};${this.cx + 1}R`);
        } else if (p0 === 5) {
          this.onReply?.("\x1b[0n");
        }
        break;
      case "c":
        if (!raw.startsWith(">") && p0 === 0) {
          this.onReply?.("\x1b[?1;2c");
        }
        break;
    }
  }

  private applySgr(codes: number[]) {
    for (let i = 0; i < codes.length; i++) {
      const c = codes[i];
      if (c === 0) this.resetAttrs();
      else if (c === 1) this.flags |= F_BOLD;
      else if (c === 2) this.flags |= F_DIM;
      else if (c === 3) this.flags |= F_ITALIC;
      else if (c === 4) this.flags |= F_UNDER;
      else if (c === 7) this.flags |= F_INV;
      else if (c === 22) this.flags &= ~(F_BOLD | F_DIM);
      else if (c === 23) this.flags &= ~F_ITALIC;
      else if (c === 24) this.flags &= ~F_UNDER;
      else if (c === 27) this.flags &= ~F_INV;
      else if (c >= 30 && c <= 37) this.fg = ANSI_16[c - 30];
      else if (c === 39) this.fg = null;
      else if (c >= 40 && c <= 47) this.bg = ANSI_16[c - 40];
      else if (c === 49) this.bg = null;
      else if (c >= 90 && c <= 97) this.fg = ANSI_16[c - 90 + 8];
      else if (c >= 100 && c <= 107) this.bg = ANSI_16[c - 100 + 8];
      else if (c === 38 || c === 48) {
        const isFg = c === 38;
        const mode = codes[i + 1];
        if (mode === 5 && i + 2 < codes.length) {
          const col = color256(codes[i + 2]);
          if (isFg) this.fg = col;
          else this.bg = col;
          i += 2;
        } else if (mode === 2 && i + 4 < codes.length) {
          const r = Math.max(0, Math.min(255, codes[i + 2]));
          const g = Math.max(0, Math.min(255, codes[i + 3]));
          const b = Math.max(0, Math.min(255, codes[i + 4]));
          const col = `rgb(${r},${g},${b})`;
          if (isFg) this.fg = col;
          else this.bg = col;
          i += 4;
        }
      }
    }
  }

  /** 将所有行（scrollback + 当前屏幕）合成为分段样式行，供 React 高性能渲染 */
  renderLines(showCursor: boolean): TermSpan[][] {
    const total = this.scrollback.length + this.grid.length;
    const lines: TermSpan[][] = new Array(total);
    const activeRow = this.scrollback.length + this.cy;
    const activeCol = Math.min(this.cols - 1, this.cx);

    for (let idx = 0; idx < total; idx++) {
      const row =
        idx < this.scrollback.length
          ? this.scrollback[idx]
          : this.grid[idx - this.scrollback.length];
      let end = row.length;
      const hasCursor = showCursor && this.cursorVisible && idx === activeRow;
      while (
        end > 0 &&
        !row[end - 1].cont &&
        row[end - 1].ch === " " &&
        !row[end - 1].bg &&
        !(row[end - 1].flags & F_INV)
      ) {
        if (hasCursor && end - 1 <= activeCol) break;
        end--;
      }
      const spans: TermSpan[] = [];
      for (let c = 0; c < end; c++) {
        const cell = row[c];
        if (cell.cont) continue;
        const isCur = hasCursor && (c === activeCol || (c + 1 < end && row[c + 1]?.cont && c + 1 === activeCol));
        const inv = Boolean(cell.flags & F_INV);
        const fg = inv ? (cell.bg ?? "#07080e") : cell.fg;
        const bg = inv ? (cell.fg ?? "#eef0f8") : cell.bg;
        const flags = cell.flags & ~F_INV;
        const prev = spans[spans.length - 1];
        if (prev && !prev.cursor && !isCur && prev.fg === fg && prev.bg === bg && prev.flags === flags) {
          prev.text += cell.ch;
        } else {
          spans.push({ text: cell.ch, fg, bg, flags, cursor: isCur });
        }
      }
      lines[idx] = spans;
    }
    return lines;
  }

  /** 导出纯文本以供一键复制整屏/回滚日志 */
  toPlainText(): string {
    const all = [...this.scrollback, ...this.grid];
    return all
      .map((row) =>
        row
          .filter((c) => !c.cont)
          .map((c) => c.ch)
          .join("")
          .replace(/\s+$/, ""),
      )
      .join("\n")
      .replace(/\n+$/, "");
  }
}

const enc = new TextEncoder();

/** 将浏览器 KeyboardEvent 转换为发送给远端 PTY 的字节序列（返回 null 表示交给剪贴板/系统快捷键） */
export function encodeTermKey(e: {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  shiftKey: boolean;
}, appCursor = false): Uint8Array | null {
  if (e.metaKey) return null;
  if (e.ctrlKey && !e.altKey) {
    if (e.key === "C" && e.shiftKey) return null; // Ctrl+Shift+C 留给复制
    if (e.key === "V" && e.shiftKey) return null; // Ctrl+Shift+V 留给粘贴
    if (e.key.length === 1) {
      const upper = e.key.toUpperCase().charCodeAt(0);
      if (upper >= 65 && upper <= 90) return new Uint8Array([upper - 64]);
      if (e.key === "[" || e.key === "3") return new Uint8Array([0x1b]);
      if (e.key === "\\") return new Uint8Array([0x1c]);
      if (e.key === "]") return new Uint8Array([0x1d]);
      if (e.key === "^" || e.key === "6") return new Uint8Array([0x1e]);
      if (e.key === "_" || e.key === "/") return new Uint8Array([0x1f]);
    }
  }

  const pfx = appCursor ? "\x1bO" : "\x1b[";
  let seq: string | null = null;
  switch (e.key) {
    case "Enter":
      seq = "\r";
      break;
    case "Backspace":
      seq = "\x7f";
      break;
    case "Tab":
      seq = e.shiftKey ? "\x1b[Z" : "\t";
      break;
    case "Escape":
      seq = "\x1b";
      break;
    case "ArrowUp":
      seq = `${pfx}A`;
      break;
    case "ArrowDown":
      seq = `${pfx}B`;
      break;
    case "ArrowRight":
      seq = `${pfx}C`;
      break;
    case "ArrowLeft":
      seq = `${pfx}D`;
      break;
    case "Home":
      seq = "\x1b[H";
      break;
    case "End":
      seq = "\x1b[F";
      break;
    case "Delete":
      seq = "\x1b[3~";
      break;
    case "Insert":
      seq = "\x1b[2~";
      break;
    case "PageUp":
      seq = "\x1b[5~";
      break;
    case "PageDown":
      seq = "\x1b[6~";
      break;
    default:
      if (e.key.length === 1) {
        seq = e.altKey ? `\x1b${e.key}` : e.key;
      }
      break;
  }
  return seq !== null ? enc.encode(seq) : null;
}
