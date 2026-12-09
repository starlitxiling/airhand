// 手机上的远程终端页面（Android 的 WebView、iOS 的 WKWebView 打开 index.html）：用 xterm.js 显示对方电脑的终端，
// 和桌面控制台（client/src/lib/terminal.ts）是同一个 xterm.js、同样的配色。
//
// 连接、断线重连、开终端都在原生那边（Android 的 TerminalSession.kt、iOS 的 TerminalSession.swift），这里只管显示、
// 手势和把按键换成字节。和原生之间互相传消息：
//
// * 原生 → 页面：调用 window.airhand 的方法（见最后的 api）；
// * 页面 → 原生：JSON 字符串，Android 是 AirhandAndroid.post(json)，iOS 是 webkit.messageHandlers.airhand.postMessage(json)：
//   - {t:"ready", cols, rows, measured}：页面好了（在这之前原生调的方法不算数，原生要等它）。measured：已经按页面的大小
//     算过几列几行了（页面还没显示出来时是 false，cols、rows 是默认的 80×24）
//   - {t:"data", d}：要发给终端的输入（按键、粘贴、终端回答程序的查询）
//   - {t:"size", cols, rows}：终端的大小（字符数）变了
//   - {t:"ack", term, offset}：显示了到 offset 为止的输出（流量控制：xterm 处理完才确认，见 airhand_proto::terminal）
//   - {t:"tap"} / {t:"longPress"}：点了一下（原生弹出键盘）/ 长按（原生打开"复制文字"）
//   - {t:"font", size}：双指缩放换了字号（原生记下来，下次用）
//   - {t:"bell"}：终端响铃
//
// 键盘在原生那边（输入法、快捷键栏、外接键盘）：打的字、按的特殊键交给 airhand.text / airhand.key，这里按终端现在的
// 模式（应用光标键）换成字节（keys.js），和终端自己的回答一样从 onData 发出去。xterm 自己的输入框不用：手机上一碰它
// 就会弹出网页的键盘，输入法在网页里也不好用。
//
// 普通脚本（不是模块）：Android 的 WebView 从 file:///android_asset 打开页面，模块脚本加载不了。
(function () {
  "use strict";

  /** 终端的配色：和桌面控制台一样 */
  var THEME = {
    background: "#0b0d14",
    foreground: "#e3e6ef",
    cursor: "#aab8ff",
    cursorAccent: "#0b0d14",
    selectionBackground: "rgba(124, 149, 255, 0.35)",
    black: "#1b1e28",
    red: "#ff5d6c",
    green: "#35d49a",
    yellow: "#f5b84a",
    blue: "#7c95ff",
    magenta: "#c792ea",
    cyan: "#5ccfe6",
    white: "#d5d8e2",
    brightBlack: "#5c6370",
    brightRed: "#ff7a86",
    brightGreen: "#5ee3b0",
    brightYellow: "#ffcc6b",
    brightBlue: "#9aaeff",
    brightMagenta: "#dcb0f5",
    brightCyan: "#86e1f0",
    brightWhite: "#ffffff",
  };
  var FONT_MIN = 8;
  var FONT_MAX = 28;
  var FONT_DEFAULT = 13;
  /** 显示了这么多还没确认就马上确认，不然攒一会儿（对方的窗口是 128 KiB），和桌面一样 */
  var ACK_BYTES = 32 * 1024;
  var ACK_DELAY_MS = 30;
  /** 大小停下来这么久才告诉原生（弹出键盘、转屏的动画里不用每一帧都让对方重排） */
  var RESIZE_DELAY_MS = 80;
  /** 手指移动超过这么多（CSS 像素）才算滑动，不算点 */
  var SLOP = 10;
  var LONG_PRESS_MS = 550;
  /** 甩一下之后的惯性：速度（像素 / 毫秒）每这么多毫秒衰减到 1/e，低于 MIN 停下 */
  var FLING_DECAY_MS = 325;
  var FLING_START = 0.25;
  var FLING_MIN = 0.02;
  /** #term 的边（index.html 的 padding） */
  var PAD_X = 4;
  var PAD_Y = 2;

  function post(msg) {
    var s = JSON.stringify(msg);
    try {
      if (window.AirhandAndroid) {
        window.AirhandAndroid.post(s);
      } else if (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.airhand) {
        window.webkit.messageHandlers.airhand.postMessage(s);
      }
    } catch (e) {
      // 原生那边不在了（页面正在关）：没关系
    }
  }

  function clampFont(px) {
    px = Math.round(Number(px));
    if (!isFinite(px) || px <= 0) return FONT_DEFAULT;
    return Math.min(FONT_MAX, Math.max(FONT_MIN, px));
  }

  var fontSize = clampFont(new URLSearchParams(location.search).get("font") || FONT_DEFAULT);

  var term = new Terminal({
    allowProposedApi: true,
    cursorBlink: false,
    // 终端一直没有键盘焦点（键盘在原生那边）：光标照样画成实心的方块，不画成空心的
    cursorInactiveStyle: "block",
    fontFamily:
      'ui-monospace, Menlo, "SF Mono", "Roboto Mono", "Droid Sans Mono", "Noto Sans Mono", "Cascadia Mono", monospace',
    fontSize: fontSize,
    lineHeight: 1.1,
    scrollback: 10000,
    smoothScrollDuration: 0,
    theme: THEME,
  });
  term.loadAddon(new Unicode11Addon.Unicode11Addon());
  term.unicode.activeVersion = "11";
  var box = document.getElementById("term");
  term.open(box);
  // xterm 的输入框不用（见文件开头）：碰到了也不弹出网页的键盘
  if (term.textarea) {
    term.textarea.setAttribute("inputmode", "none");
    term.textarea.readOnly = true;
    term.textarea.tabIndex = -1;
  }
  var screen = term.element.querySelector(".xterm-screen") || term.element;

  term.onData(function (d) {
    post({ t: "data", d: d });
  });
  term.onBell(function () {
    post({ t: "bell" });
  });

  // ───────────────────────── 大小 ─────────────────────────

  /** 一个字符格的大小（CSS 像素）。和 xterm 的 FitAddon 一样从内部的 renderService 取 */
  function cell() {
    var core = term._core;
    var d = core && core._renderService && core._renderService.dimensions;
    return d && d.css && d.css.cell && d.css.cell.width > 0 && d.css.cell.height > 0 ? d.css.cell : null;
  }

  /** 页面里放得下几列几行。不用 FitAddon：它给滚动条留了一列的位置，手机上没有滚动条 */
  function fit() {
    var c = cell();
    if (!c && box.clientWidth > 0) {
      // 页面刚打开时还没显示出来（大小是 0），xterm 量不出字符格：显示出来之后再量一次
      try {
        term._core._charSizeService.measure();
      } catch (e) {
        // 量不了：等下一次
      }
      c = cell();
    }
    var w = box.clientWidth - 2 * PAD_X;
    var h = box.clientHeight - 2 * PAD_Y;
    if (!c || w <= 0 || h <= 0) return false;
    var cols = Math.max(2, Math.floor(w / c.width));
    var rows = Math.max(1, Math.floor(h / c.height));
    if (cols !== term.cols || rows !== term.rows) {
      term._core._renderService.clear();
      term.resize(cols, rows);
    }
    return true;
  }

  var reportTimer = 0;
  var reported = "";
  function report() {
    clearTimeout(reportTimer);
    reportTimer = 0;
    var s = term.cols + "x" + term.rows;
    if (s === reported) return;
    reported = s;
    post({ t: "size", cols: term.cols, rows: term.rows });
  }
  term.onResize(function () {
    clearTimeout(reportTimer);
    reportTimer = setTimeout(report, RESIZE_DELAY_MS);
  });
  new ResizeObserver(function () {
    fit();
  }).observe(box);
  window.addEventListener("resize", fit);
  if (document.fonts && document.fonts.ready) document.fonts.ready.then(fit);

  function setFont(px) {
    px = clampFont(px);
    if (px === fontSize) return;
    fontSize = px;
    term.options.fontSize = px;
    fit();
    // 字符格的大小有时下一帧才量好
    requestAnimationFrame(fit);
  }

  // ───────────────────────── 软键盘挡住的部分 ─────────────────────────
  // 弹出软键盘时终端不改大小（不然每开关一次键盘对方就重排一次：claude 这类程序会整屏重画，Windows 的 ConPTY
  // 改多了光标还会对不上）：键盘盖在终端上，原生说挡住了底下多高（inset），这里把终端往上挪，刚好让光标所在的
  // 那一行露在键盘上面（光标在上面、本来就看得到的不挪）

  var inset = 0;
  var shift = 0;

  function updateShift() {
    var want = 0;
    var c = cell();
    if (inset > 0 && c) {
      var b = term.buffer.active;
      // 往回看着的时候光标不在屏幕上：露出最底下
      var row = b.viewportY === b.baseY ? b.cursorY : term.rows - 1;
      var bottom = PAD_Y + (row + 1) * c.height + 4;
      want = Math.max(0, Math.min(inset, bottom - (box.clientHeight - inset)));
    }
    if (want === shift) return;
    shift = want;
    box.style.transform = want ? "translateY(" + -want + "px)" : "";
  }
  term.onCursorMove(updateShift);
  term.onScroll(updateShift);
  term.onResize(updateShift);

  // ───────────────────────── 输出和确认 ─────────────────────────

  /** 原生那边第几个终端（开一个、接回一次加一）：换了之后之前的写入完成了也不再确认 */
  var gen = 0;
  var processed = 0;
  var acked = 0;
  var ackTimer = 0;

  function scheduleAck() {
    if (processed - acked >= ACK_BYTES) sendAck();
    else if (!ackTimer) ackTimer = setTimeout(sendAck, ACK_DELAY_MS);
  }

  function sendAck() {
    clearTimeout(ackTimer);
    ackTimer = 0;
    if (processed <= acked) return;
    acked = processed;
    post({ t: "ack", term: gen, offset: acked });
  }

  // ───────────────────────── 手势 ─────────────────────────
  // 一个手指滑：看前面的输出（全屏的程序里是上下键，程序要鼠标时是滚轮），甩一下有惯性；点一下：弹出键盘；
  // 长按：复制文字；两个手指捏：改字号。网页自己的点击（xterm 拿它选字、弹键盘）都不要

  var touch = null;
  var pinch = null;
  /** 捏完了还有手指在屏幕上：等都抬起来再算新的手势 */
  var waitAllUp = false;
  var longTimer = 0;
  var scrollRest = 0;
  var flingFrame = 0;

  /** 程序要鼠标的滚轮（vim 的 set mouse=a、htop……） */
  function wheelReports() {
    var m = term.modes.mouseTrackingMode;
    return m === "vt200" || m === "drag" || m === "any";
  }

  /** 滚 `n` 行：n > 0 是手指往下（看前面的） */
  function scrollLines(n, x, y) {
    if (!n) return;
    var count = Math.abs(n);
    if (wheelReports()) {
      // 照样做成滚轮事件交给 xterm：它按程序要的格式、在手指的位置报告
      for (var i = 0; i < count; i++) {
        screen.dispatchEvent(
          new WheelEvent("wheel", {
            deltaY: n > 0 ? -1 : 1,
            deltaMode: 1,
            clientX: x,
            clientY: y,
            bubbles: true,
            cancelable: true,
          }),
        );
      }
      return;
    }
    if (term.buffer.active.type === "alternate") {
      // 全屏的程序（vim、less……）没有可以往回看的输出：和 xterm 处理滚轮一样换成上下键
      var seq = "\x1b" + (term.modes.applicationCursorKeysMode ? "O" : "[") + (n > 0 ? "A" : "B");
      var s = "";
      for (var j = 0; j < count; j++) s += seq;
      term.input(s, true);
      return;
    }
    term.scrollLines(-n);
  }

  function scrollPixels(dy, x, y) {
    scrollRest += dy;
    var c = cell();
    var h = c ? c.height : fontSize * 1.1;
    var n = scrollRest > 0 ? Math.floor(scrollRest / h) : Math.ceil(scrollRest / h);
    if (n) {
      scrollRest -= n * h;
      scrollLines(n, x, y);
    }
  }

  /** 惯性只在能往回看的时候有（上下键、滚轮报告一甩就是一大串） */
  function canFling() {
    return term.buffer.active.type === "normal" && !wheelReports();
  }

  function stopFling() {
    if (flingFrame) cancelAnimationFrame(flingFrame);
    flingFrame = 0;
  }

  function startFling(v, x, y) {
    stopFling();
    if (Math.abs(v) < FLING_START || !canFling()) return;
    var last = performance.now();
    function step(now) {
      var dt = Math.min(now - last, 50);
      last = now;
      scrollPixels(v * dt, x, y);
      v *= Math.exp(-dt / FLING_DECAY_MS);
      flingFrame = Math.abs(v) > FLING_MIN && canFling() ? requestAnimationFrame(step) : 0;
    }
    flingFrame = requestAnimationFrame(step);
  }

  function distance(e) {
    var a = e.touches[0];
    var b = e.touches[1];
    return Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY) || 1;
  }

  /** 最近 100 毫秒的移动算出的速度（像素 / 毫秒，往下为正） */
  function velocity(samples) {
    if (samples.length < 2) return 0;
    var a = samples[0];
    var b = samples[samples.length - 1];
    var dt = b.t - a.t;
    return dt > 0 ? (b.y - a.y) / dt : 0;
  }

  box.addEventListener(
    "touchstart",
    function (e) {
      e.preventDefault();
      stopFling();
      clearTimeout(longTimer);
      if (e.touches.length >= 2) {
        touch = null;
        pinch = { d: distance(e), size: fontSize };
        return;
      }
      if (waitAllUp || pinch) return;
      var t = e.touches[0];
      var now = performance.now();
      touch = { x: t.clientX, y: t.clientY, lastY: t.clientY, start: now, moved: false, long: false, samples: [] };
      scrollRest = 0;
      longTimer = setTimeout(function () {
        if (touch && !touch.moved) {
          touch.long = true;
          post({ t: "longPress" });
        }
      }, LONG_PRESS_MS);
    },
    { passive: false },
  );

  box.addEventListener(
    "touchmove",
    function (e) {
      e.preventDefault();
      if (pinch) {
        if (e.touches.length >= 2) setFont(Math.round((pinch.size * distance(e)) / pinch.d));
        return;
      }
      if (!touch || touch.long) return;
      var t = e.touches[0];
      if (!touch.moved) {
        if (Math.hypot(t.clientX - touch.x, t.clientY - touch.y) < SLOP) return;
        touch.moved = true;
        clearTimeout(longTimer);
      }
      var now = performance.now();
      touch.samples.push({ t: now, y: t.clientY });
      while (touch.samples.length > 2 && now - touch.samples[0].t > 100) touch.samples.shift();
      var dy = t.clientY - touch.lastY;
      touch.lastY = t.clientY;
      scrollPixels(dy, t.clientX, t.clientY);
    },
    { passive: false },
  );

  function touchEnd(e, cancelled) {
    e.preventDefault();
    clearTimeout(longTimer);
    if (pinch) {
      if (e.touches.length < 2) {
        post({ t: "font", size: fontSize });
        pinch = null;
        waitAllUp = e.touches.length > 0;
      }
      return;
    }
    if (waitAllUp) {
      waitAllUp = e.touches.length > 0;
      return;
    }
    var t = touch;
    touch = null;
    if (!t || cancelled) return;
    if (t.moved) {
      var last = e.changedTouches[0];
      startFling(velocity(t.samples), last ? last.clientX : t.x, last ? last.clientY : t.y);
    } else if (!t.long) {
      post({ t: "tap" });
    }
  }
  box.addEventListener("touchend", function (e) {
    touchEnd(e, false);
  }, { passive: false });
  box.addEventListener("touchcancel", function (e) {
    touchEnd(e, true);
  }, { passive: false });
  box.addEventListener("contextmenu", function (e) {
    e.preventDefault();
  });

  // ───────────────────────── 给原生调用的 ─────────────────────────

  window.airhand = {
    /** 第 `g` 个终端开好了 / 接回来了：接下来的输出从第 `offset` 个字节开始 */
    begin: function (g, offset) {
      gen = g;
      processed = acked = offset;
      clearTimeout(ackTimer);
      ackTimer = 0;
    },
    /** 第 `g` 个终端的一段输出（解好的文字），`end`：这段之后收到了哪里。xterm 处理完了才确认 */
    write: function (data, end, g) {
      term.write(data, function () {
        if (g !== gen) return;
        if (end > processed) processed = end;
        scheduleAck();
      });
    },
    /** 本机的提示（断开期间丢了一段输出、换了一个新的终端……）：暗色的一行，不算终端的输出 */
    note: function (text) {
      term.write("\r\n\x1b[2m" + text + "\x1b[0m\r\n");
    },
    /** 清掉一切（开一个新的终端之前） */
    reset: function () {
      term.reset();
    },
    /** 快捷键栏 / 外接键盘的特殊键（见 keys.js） */
    key: function (name, mods) {
      var s = AirhandKeys.key(name, mods, term.modes.applicationCursorKeysMode);
      if (s) term.input(s, true);
    },
    /** 软键盘 / 外接键盘打的字 */
    text: function (s, mods) {
      var d = AirhandKeys.text(s, mods);
      if (d) term.input(d, true);
    },
    /** 粘贴（程序打开了括号粘贴模式时 xterm 会加上标记） */
    paste: function (s) {
      term.paste(s);
    },
    font: setFont,
    /** 软键盘（和它上面的快捷键栏）挡住了页面底下多高（CSS 像素），0 是没挡住 */
    inset: function (px) {
      inset = Math.max(0, Number(px) || 0);
      updateShift();
    },
    /** 对方是 Windows：输出来自 ConPTY（换行、改大小时的重排由它做），和桌面一样告诉 xterm */
    windows: function (on) {
      term.options.windowsPty = on ? { backend: "conpty", buildNumber: 22000 } : {};
    },
    /** 最近 `max` 行的文字（"复制文字"用）：折行的行接起来，末尾的空行去掉 */
    copyText: function (max) {
      var b = term.buffer.active;
      var n = b.length;
      var lines = [];
      var cur = null;
      for (var i = Math.max(0, n - (max || 2000)); i < n; i++) {
        var line = b.getLine(i);
        if (!line) continue;
        var next = b.getLine(i + 1);
        var s = line.translateToString(!(next && next.isWrapped));
        if (line.isWrapped && cur !== null) {
          cur += s;
        } else {
          if (cur !== null) lines.push(cur);
          cur = s;
        }
      }
      if (cur !== null) lines.push(cur);
      while (lines.length && !lines[lines.length - 1].trim()) lines.pop();
      return lines.join("\n");
    },
    /** 回到最新的输出 */
    bottom: function () {
      stopFling();
      term.scrollToBottom();
    },
    /** 排查问题用（调试版用电脑上的 Chrome 连上来看）：终端现在的大小、光标、滚到了哪里 */
    state: function () {
      var b = term.buffer.active;
      return { cols: term.cols, rows: term.rows, cursorX: b.cursorX, cursorY: b.cursorY, baseY: b.baseY, viewportY: b.viewportY, type: b.type, gen: gen, processed: processed, acked: acked };
    },
  };

  // 不用 requestAnimationFrame：页面还没显示出来时（Android 的 WebView 还没放进界面）它不会被调用
  setTimeout(function () {
    var measured = fit();
    reported = term.cols + "x" + term.rows;
    post({ t: "ready", cols: term.cols, rows: term.rows, measured: measured });
  }, 0);
})();
