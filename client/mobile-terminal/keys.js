// 手机上的远程终端（index.html）：快捷键栏上的特殊键、软键盘打的字（带着快捷键栏上点了的 Ctrl / Alt）
// 换成发给终端的字节，和 xterm.js 自己处理键盘时发的一样（xterm 的 src/common/input/Keyboard.ts）。
//
// 普通脚本（不是模块）：Android 的 WebView 从 file:///android_asset 打开页面，模块脚本加载不了。
// 测试在 client/tests/mobile-terminal.test.ts。
(function (root) {
  "use strict";
  var ESC = "\x1b";

  /** 光标键：CSI / SS3 后面的字母（Home、End 和方向键一样跟着"应用光标键"模式） */
  var CURSOR = { ArrowUp: "A", ArrowDown: "B", ArrowRight: "C", ArrowLeft: "D", Home: "H", End: "F" };
  /** F1–F4：SS3 P–S */
  var SS3 = { F1: "P", F2: "Q", F3: "R", F4: "S" };
  /** CSI n ~ 的键 */
  var TILDE = {
    Insert: 2, Delete: 3, PageUp: 5, PageDown: 6,
    F5: 15, F6: 17, F7: 18, F8: 19, F9: 20, F10: 21, F11: 23, F12: 24,
  };

  /** 修饰键参数（CSI 1;m X 里的 m）：1 + Shift 1 + Alt 2 + Ctrl 4 */
  function modParam(m) {
    return 1 + (m.shift ? 1 : 0) + (m.alt ? 2 : 0) + (m.ctrl ? 4 : 0);
  }

  /**
   * 特殊键 → 字节。`name` 是 W3C 的 KeyboardEvent.key（ArrowUp、Escape、F5……），`mods` 是 {ctrl, alt, shift}，
   * `appCursor`：终端在"应用光标键"模式（vim、less 这类程序打开的）。不认识的键返回 null
   */
  function key(name, mods, appCursor) {
    var m = mods || {};
    var p = modParam(m);
    if (Object.prototype.hasOwnProperty.call(CURSOR, name)) {
      if (p > 1) return ESC + "[1;" + p + CURSOR[name];
      return ESC + (appCursor ? "O" : "[") + CURSOR[name];
    }
    if (Object.prototype.hasOwnProperty.call(SS3, name)) {
      return p > 1 ? ESC + "[1;" + p + SS3[name] : ESC + "O" + SS3[name];
    }
    if (Object.prototype.hasOwnProperty.call(TILDE, name)) {
      return ESC + "[" + TILDE[name] + (p > 1 ? ";" + p : "") + "~";
    }
    var alt = m.alt ? ESC : "";
    switch (name) {
      case "Escape":
        return alt + ESC;
      case "Tab":
        return m.shift ? ESC + "[Z" : alt + "\t";
      case "Enter":
        return alt + "\r";
      case "Backspace":
        return alt + (m.ctrl ? "\b" : "\x7f");
      case " ":
      case "Space":
        return alt + (m.ctrl ? "\x00" : " ");
    }
    return null;
  }

  /** Ctrl + 一个字符：字母是 0x01–0x1a，几个符号和数字照 xterm 的规矩；别的不变（返回 null） */
  function ctrlChar(ch) {
    var c = ch.charCodeAt(0);
    if (ch.length !== 1) return null;
    if (c >= 97 && c <= 122) return String.fromCharCode(c - 96);
    if (c >= 65 && c <= 90) return String.fromCharCode(c - 64);
    switch (ch) {
      case "@":
      case " ":
      case "2":
        return "\x00";
      case "[":
      case "3":
        return ESC;
      case "\\":
      case "4":
        return "\x1c";
      case "]":
      case "5":
        return "\x1d";
      case "^":
      case "6":
        return "\x1e";
      case "_":
      case "-":
      case "/":
      case "7":
        return "\x1f";
      case "?":
      case "8":
        return "\x7f";
    }
    return null;
  }

  /**
   * 软键盘打的字 → 字节：换行变成回车（和按回车键一样）。点了 Ctrl 的每个字符换成控制字符（Ctrl + c → 0x03），
   * 点了 Alt 的每个字符前面加 ESC（和 xterm 的"Alt 当作 Meta"一样）。Shift 不管：字已经是输入法按 Shift 打出来的
   */
  function text(s, mods) {
    var m = mods || {};
    s = String(s).replace(/\r?\n/g, "\r");
    if (!m.ctrl && !m.alt) return s;
    var out = "";
    for (var ch of s) {
      var c = m.ctrl ? ctrlChar(ch) || ch : ch;
      out += (m.alt ? ESC : "") + c;
    }
    return out;
  }

  root.AirhandKeys = { key: key, text: text };
})(globalThis);
