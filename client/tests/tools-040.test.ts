// Airhand 0.4.0 前端核心模块单元测试：Base64、VT100 终端屏幕缓冲与按键编码、iPad 触屏多指手势与滑入自动聚焦。
import assert from "node:assert/strict";
import { test } from "node:test";
import { base64ToBytes, bytesToBase64, textToBase64 } from "../src/lib/b64.ts";
import { RemoteInput } from "../src/lib/input.ts";
import { encodeTermKey, TermBuffer } from "../src/lib/term-buffer.ts";

test("Base64 编解码：空数组、UTF-8 多字节文本与 100 KiB 二进制块无损往返", () => {
  assert.equal(bytesToBase64(new Uint8Array(0)), "");
  assert.equal(base64ToBytes("").length, 0);

  const utf8B64 = textToBase64("Airhand 0.4.0 副屏借用 🚀");
  const decodedText = new TextDecoder().decode(base64ToBytes(utf8B64));
  assert.equal(decodedText, "Airhand 0.4.0 副屏借用 🚀");

  const large = new Uint8Array(100 * 1024);
  for (let i = 0; i < large.length; i++) large[i] = (i * 73 + 19) & 0xff;
  assert.deepEqual(base64ToBytes(bytesToBase64(large)), large);
});

test("TermBuffer：支持 ANSI 真彩、光标寻址、回滚缓冲、备用屏幕与窗口缩放", () => {
  const buf = new TermBuffer(40, 6, 50);
  buf.feedText("\x1b]0;wujie@mac-xiling:~\x07");
  assert.equal(buf.title, "wujie@mac-xiling:~");

  buf.feedText("\x1b[1;38;2;53;212;154mREADY\x1b[0m\r\nline2");
  const lines = buf.renderLines(false);
  assert.equal(lines[0][0].text, "READY");
  assert.equal(lines[0][0].fg, "rgb(53,212,154)");
  assert.ok(Boolean(lines[0][0].flags & 1));
  assert.match(buf.toPlainText(), /READY\nline2/);

  // 进入备用屏幕（如 vim / htop）后退出，主屏幕内容应完整恢复
  buf.feedText("\x1b[?1049hALT_SCREEN_CONTENT");
  assert.match(buf.toPlainText(), /ALT_SCREEN_CONTENT/);
  buf.feedText("\x1b[?1049l");
  assert.match(buf.toPlainText(), /READY\nline2/);
  assert.doesNotMatch(buf.toPlainText(), /ALT_SCREEN_CONTENT/);

  // 连续换行触发回滚缓冲
  for (let i = 0; i < 12; i++) buf.feedText(`\r\nrow-${i}`);
  assert.ok(buf.scrollback.length > 0);
  buf.resize(80, 12);
  assert.equal(buf.cols, 80);
  assert.equal(buf.rows, 12);
});

test("encodeTermKey：支持 Ctrl+C、方向键应用模式、Shift+Tab 与 Alt 组合键", () => {
  const base = { ctrlKey: false, altKey: false, metaKey: false, shiftKey: false };
  assert.deepEqual(encodeTermKey({ ...base, key: "c", ctrlKey: true }), new Uint8Array([0x03]));
  assert.deepEqual(encodeTermKey({ ...base, key: "ArrowUp" }, false), new TextEncoder().encode("\x1b[A"));
  assert.deepEqual(encodeTermKey({ ...base, key: "ArrowUp" }, true), new TextEncoder().encode("\x1bOA"));
  assert.deepEqual(encodeTermKey({ ...base, key: "Tab", shiftKey: true }), new TextEncoder().encode("\x1b[Z"));
  assert.deepEqual(encodeTermKey({ ...base, key: "f", altKey: true }), new TextEncoder().encode("\x1bf"));
  // Cmd+V / Ctrl+Shift+C 留给浏览器剪贴板
  assert.equal(encodeTermKey({ ...base, key: "v", metaKey: true }), null);
  assert.equal(encodeTermKey({ ...base, key: "C", ctrlKey: true, shiftKey: true }), null);
});

test("RemoteInput：滑入自动聚焦（hoverToFocus）与 iPad 多指触屏手势（单指点击/拖拽、双指轻点右键/滚动）", async () => {
  const handlers = new Map<string, (e: any) => void>();
  let focusedCount = 0;
  let hoverCallbackCount = 0;
  const canvas: any = {
    addEventListener(name: string, fn: (e: any) => void) {
      handlers.set(name, fn);
    },
    focus() {
      focusedCount++;
    },
    setPointerCapture() {},
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 200, height: 100 }),
  };
  const fire = (name: string, e: any = {}) =>
    handlers.get(name)!({ preventDefault() {}, stopPropagation() {}, ...e });

  const sent: any[] = [];
  const input = new RemoteInput(canvas, () => true, (evs) => sent.push(...evs));
  input.interactive = true;
  input.hoverToFocus = () => true;
  input.onHoverFocus = () => {
    hoverCallbackCount++;
  };

  // 1. 滑入画面自动夺取键盘焦点
  fire("pointerenter");
  assert.equal(focusedCount, 1);
  assert.equal(hoverCallbackCount, 1);

  // 2. 单指轻点 = 左键单击
  fire("pointerdown", { pointerType: "touch", pointerId: 1, clientX: 100, clientY: 50 });
  fire("pointerup", { pointerType: "touch", pointerId: 1, clientX: 100, clientY: 50 });
  await Promise.resolve();
  assert.ok(sent.some((e) => e.type === "mouseButton" && e.button === "left" && e.down === true));
  assert.ok(sent.some((e) => e.type === "mouseButton" && e.button === "left" && e.down === false));
  sent.length = 0;

  // 3. 单指拖动 >= 10px = 按住左键拖拽并在抬起时释放
  fire("pointerdown", { pointerType: "touch", pointerId: 2, clientX: 20, clientY: 20 });
  fire("pointermove", { pointerType: "touch", pointerId: 2, clientX: 60, clientY: 40 });
  fire("pointerup", { pointerType: "touch", pointerId: 2, clientX: 80, clientY: 50 });
  await new Promise((r) => setTimeout(r, 20));
  const dragBtns = sent.filter((e) => e.type === "mouseButton");
  assert.deepEqual(dragBtns, [
    { type: "mouseButton", button: "left", down: true },
    { type: "mouseButton", button: "left", down: false },
  ]);
  sent.length = 0;

  // 4. 双指轻点 = 右键单击
  fire("pointerdown", { pointerType: "touch", pointerId: 10, clientX: 80, clientY: 50 });
  fire("pointerdown", { pointerType: "touch", pointerId: 11, clientX: 120, clientY: 50 });
  fire("pointerup", { pointerType: "touch", pointerId: 10, clientX: 80, clientY: 50 });
  fire("pointerup", { pointerType: "touch", pointerId: 11, clientX: 120, clientY: 50 });
  await Promise.resolve();
  assert.deepEqual(
    sent.filter((e) => e.type === "mouseButton"),
    [
      { type: "mouseButton", button: "right", down: true },
      { type: "mouseButton", button: "right", down: false },
    ],
  );
  sent.length = 0;

  // 5. 双指滑动 = 平滑滚轮事件
  fire("pointerdown", { pointerType: "touch", pointerId: 20, clientX: 80, clientY: 80 });
  fire("pointerdown", { pointerType: "touch", pointerId: 21, clientX: 120, clientY: 80 });
  fire("pointermove", { pointerType: "touch", pointerId: 20, clientX: 80, clientY: 40 });
  fire("pointermove", { pointerType: "touch", pointerId: 21, clientX: 120, clientY: 40 });
  fire("pointerup", { pointerType: "touch", pointerId: 20, clientX: 80, clientY: 40 });
  fire("pointerup", { pointerType: "touch", pointerId: 21, clientX: 120, clientY: 40 });
  await Promise.resolve();
  assert.ok(sent.some((e) => e.type === "wheel" && e.dy !== 0));
  input.dispose();
});
