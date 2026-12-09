// 手机远程终端的按键换成的字节（mobile-terminal/keys.js，Android 和 iOS 的终端页面共用）：和 xterm.js 自己处理键盘时发的一样
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

type Mods = { ctrl?: boolean; alt?: boolean; shift?: boolean };
type Keys = {
  key(name: string, mods?: Mods, appCursor?: boolean): string | null;
  text(s: string, mods?: Mods): string;
};

// 页面里的普通脚本（不是模块）：照页面那样运行，从全局拿
function load(): Keys {
  const ctx: { globalThis?: unknown; AirhandKeys?: Keys } = {};
  ctx.globalThis = ctx;
  runInNewContext(readFileSync(new URL("../mobile-terminal/keys.js", import.meta.url), "utf8"), ctx);
  return ctx.AirhandKeys!;
}

const keys = load();

test("方向键跟着应用光标键模式，带修饰键时是 CSI 1;m", () => {
  assert.equal(keys.key("ArrowUp"), "\x1b[A");
  assert.equal(keys.key("ArrowUp", {}, true), "\x1bOA");
  assert.equal(keys.key("ArrowLeft", { ctrl: true }), "\x1b[1;5D");
  assert.equal(keys.key("ArrowRight", { shift: true, alt: true }, true), "\x1b[1;4C");
  assert.equal(keys.key("Home"), "\x1b[H");
  assert.equal(keys.key("End", {}, true), "\x1bOF");
});

test("编辑键、翻页键、功能键", () => {
  assert.equal(keys.key("Delete"), "\x1b[3~");
  assert.equal(keys.key("PageUp", { ctrl: true }), "\x1b[5;5~");
  assert.equal(keys.key("F1"), "\x1bOP");
  assert.equal(keys.key("F4", { shift: true }), "\x1b[1;2S");
  assert.equal(keys.key("F5"), "\x1b[15~");
  assert.equal(keys.key("F12"), "\x1b[24~");
  assert.equal(keys.key("Nope"), null);
});

test("Esc、Tab、回车、退格", () => {
  assert.equal(keys.key("Escape"), "\x1b");
  assert.equal(keys.key("Tab"), "\t");
  // Shift + Tab：反向（claude code 用它切换模式）
  assert.equal(keys.key("Tab", { shift: true }), "\x1b[Z");
  assert.equal(keys.key("Enter"), "\r");
  assert.equal(keys.key("Enter", { alt: true }), "\x1b\r");
  assert.equal(keys.key("Backspace"), "\x7f");
  assert.equal(keys.key("Backspace", { ctrl: true }), "\b");
  assert.equal(keys.key("Backspace", { alt: true }), "\x1b\x7f");
});

test("打的字：换行变成回车，Ctrl 换成控制字符，Alt 前面加 ESC", () => {
  assert.equal(keys.text("ls -la\n"), "ls -la\r");
  assert.equal(keys.text("你好🙂"), "你好🙂");
  assert.equal(keys.text("c", { ctrl: true }), "\x03");
  assert.equal(keys.text("C", { ctrl: true }), "\x03");
  assert.equal(keys.text("[", { ctrl: true }), "\x1b");
  assert.equal(keys.text(" ", { ctrl: true }), "\x00");
  assert.equal(keys.text("?", { ctrl: true }), "\x7f");
  assert.equal(keys.text("b", { alt: true }), "\x1bb");
  assert.equal(keys.text("x", { ctrl: true, alt: true }), "\x1b\x18");
  // 没有控制字符的照原样
  assert.equal(keys.text("好", { ctrl: true }), "好");
  assert.equal(keys.text("A", { shift: true }), "A");
});
