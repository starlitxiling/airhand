import assert from "node:assert/strict";
import { test } from "node:test";
import { RemoteInput, isLockShortcut, physicalCode } from "../src/lib/input.ts";

/** 记下注册的事件处理函数，测试里直接调用 */
function fakeCanvas() {
  const handlers = new Map<string, (e: any) => void>();
  const locks: any[] = [];
  const canvas: any = {
    addEventListener(name: string, fn: (e: any) => void) { handlers.set(name, fn); },
    focus() {},
    setPointerCapture() {},
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }),
    requestPointerLock(options?: any) { locks.push(options); return Promise.resolve(); },
  };
  const fire = (name: string, e: any) => handlers.get(name)!({ preventDefault() {}, stopPropagation() {}, ...e });
  return { canvas, fire, locks };
}

/** 假的 document：指针锁定马上成功、马上解除（要在创建 RemoteInput 之前装上） */
function fakeLockDocument(canvas: any) {
  const handlers = new Map<string, () => void>();
  const doc: any = {
    pointerLockElement: null,
    addEventListener(name: string, fn: () => void) { handlers.set(name, fn); },
    exitPointerLock() { doc.pointerLockElement = null; handlers.get("pointerlockchange")?.(); },
  };
  canvas.requestPointerLock = () => {
    doc.pointerLockElement = canvas;
    handlers.get("pointerlockchange")?.();
    return Promise.resolve();
  };
  (globalThis as any).document = doc;
  return () => { delete (globalThis as any).document; };
}

test("Ctrl / Command 按左右互换，开关不改变按住的组合或菜单发出的按键", async () => {
  const { canvas, fire } = fakeCanvas();
  const sent: string[] = [];
  const input = new RemoteInput(canvas, () => true, events => {
    for (const e of events) if (e.type === "key") sent.push(`${e.code}${e.down ? "+" : "-"}`);
  });
  input.interactive = true;
  let swap = false;
  input.shouldSwapCtrlCommand = () => swap;
  const down = (code: string, repeat = false) => fire("keydown", { code, repeat });
  const up = (code: string) => fire("keyup", { code });
  down("ControlLeft");
  swap = true;
  down("ControlLeft", true); down("MetaLeft"); up("MetaLeft"); up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), ["ControlLeft+", "ControlLeft+", "MetaLeft+", "MetaLeft-", "ControlLeft-"]);
  for (const side of ["Left", "Right"]) {
    for (const [local, remote] of [["Control", "Meta"], ["Meta", "Control"]]) {
      down(local + side); down("KeyC"); up("KeyC"); up(local + side);
      await Promise.resolve();
      assert.deepEqual(sent.splice(0), [remote + side + "+", "KeyC+", "KeyC-", remote + side + "-"]);
    }
  }
  // sendCombo 的键码已经是远端语义，直接入队不能再互换。
  input.enqueue([{ type: "key", code: "MetaLeft", down: true }, { type: "key", code: "MetaLeft", down: false }], true);
  await Promise.resolve();
  assert.deepEqual(sent, ["MetaLeft+", "MetaLeft-"]);
  input.dispose();
});

test("Mac 控制端按本地 Command 清理漏报的 keyup，不跟随远端映射", async (t) => {
  t.mock.getter(globalThis, "navigator", () => ({ platform: "MacIntel" } as Navigator));
  // IS_MAC 在模块加载时判断；用独立的模块实例模拟 Mac 控制端。
  const moduleUrl = new URL("../src/lib/input.ts?mac-controller", import.meta.url);
  const { RemoteInput: MacInput } = await import(moduleUrl.href) as typeof import("../src/lib/input.ts");
  const { canvas, fire } = fakeCanvas();
  const sent: string[] = [];
  const input = new MacInput(canvas, () => true, events => {
    for (const e of events) if (e.type === "key" && !e.down) sent.push(e.code);
  });
  input.interactive = true;
  input.shouldSwapCtrlCommand = () => true;
  fire("keydown", { code: "ControlLeft" }); fire("keydown", { code: "KeyC" });
  fire("keyup", { code: "ControlLeft" });
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), ["MetaLeft"], "本机 Ctrl 不冲刷其他键");
  // 本机 Command 的按下可能发生在画面获得焦点之前。
  fire("keyup", { code: "MetaLeft" });
  await Promise.resolve();
  assert.deepEqual(sent, ["KeyC", "ControlLeft"]);
  input.dispose();
});

const LOCK_SHORTCUT = { code: "KeyM", ctrlKey: true, altKey: true, shiftKey: true, metaKey: false, repeat: false };
const ESC = { code: "Escape", repeat: false };

test("pending input cannot leak into a replacement session", async () => {
  const batches: unknown[] = [];
  const input = new RemoteInput({ addEventListener() {} } as any, () => true, events => batches.push(events));
  input.enqueue([{ type: "key", code: "KeyA", down: true }], true);
  input.reset();
  input.enqueue([{ type: "key", code: "KeyB", down: false }], true);
  await Promise.resolve();
  assert.deepEqual(batches, [[{ type: "key", code: "KeyB", down: false }]]);
  input.dispose();
});

test("mouse moves coalesce, ordered key edges stay in bounded batches", async () => {
  const batches: any[][] = [];
  const input = new RemoteInput({ addEventListener() {} } as any, () => true, events => batches.push(events));
  for (let i = 0; i < 1000; i++) input.enqueue([{ type: "mouseMove", x: i / 1000, y: 0 }], false);
  input.enqueue([{ type: "releaseAll" }], true);
  await Promise.resolve();
  assert.equal(batches[0].length, 2);
  for (let i = 0; i < 200; i++) input.enqueue([{ type: "key", code: "KeyA", down: i % 2 === 0 }], true);
  await Promise.resolve();
  assert.ok(batches.every(b => b.length <= 64));
  assert.equal(batches.slice(1).flat().length, 200);
  input.dispose();
});

test("鼠标移动前沿节流：闲着之后的第一下马上发，紧跟着的合并到间隔到了再发", async () => {
  const batches: any[][] = [];
  const input = new RemoteInput({ addEventListener() {} } as any, () => true, events => batches.push(events));
  input.enqueue([{ type: "mouseMove", x: 0.1, y: 0 }], false);
  await Promise.resolve();
  assert.deepEqual(batches, [[{ type: "mouseMove", x: 0.1, y: 0 }]]);
  // 刚发过：等到间隔到了，只发最后一个位置
  input.enqueue([{ type: "mouseMove", x: 0.2, y: 0 }], false);
  input.enqueue([{ type: "mouseMove", x: 0.3, y: 0 }], false);
  await Promise.resolve();
  assert.equal(batches.length, 1);
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(batches, [[{ type: "mouseMove", x: 0.1, y: 0 }], [{ type: "mouseMove", x: 0.3, y: 0 }]]);
  // 点击不等：和排着的移动一起马上发
  input.enqueue([{ type: "mouseMove", x: 0.4, y: 0 }], false);
  input.enqueue([{ type: "mouseButton", button: "left", down: true }], true);
  await Promise.resolve();
  assert.deepEqual(batches[2], [{ type: "mouseMove", x: 0.4, y: 0 }, { type: "mouseButton", button: "left", down: true }]);
  input.dispose();
});

test("相对移动加起来，不越过点击", async () => {
  const batches: any[][] = [];
  const input = new RemoteInput({ addEventListener() {} } as any, () => true, events => batches.push(events));
  for (let i = 0; i < 10; i++) input.enqueue([{ type: "mouseDelta", dx: 2, dy: -1 }], false);
  input.enqueue([{ type: "mouseButton", button: "right", down: false }], true);
  input.enqueue([{ type: "mouseDelta", dx: 1, dy: 1 }], true);
  await Promise.resolve();
  assert.deepEqual(batches[0], [
    { type: "mouseDelta", dx: 20, dy: -10 },
    { type: "mouseButton", button: "right", down: false },
    { type: "mouseDelta", dx: 1, dy: 1 },
  ]);
  input.dispose();
});

test("被控端光标隐藏时：按着右键就锁定、发相对移动，松开时不带绝对坐标", async () => {
  const batches: any[][] = [];
  const { canvas, fire, locks } = fakeCanvas();
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;
  let modes = 0;
  input.onModeChange = () => modes++;

  // 光标可见：绝对坐标，按下右键前先移到按下的位置
  fire("pointerdown", { button: 2, buttons: 2, clientX: 50, clientY: 25, pointerId: 1, movementX: 0, movementY: 0 });
  await Promise.resolve();
  assert.deepEqual(batches.shift(), [{ type: "mouseMove", x: 0.5, y: 0.25 }, { type: "mouseButton", button: "right", down: true }]);
  assert.equal(input.relative, false);

  // 游戏开始转视角：光标隐藏了。按着键，马上请求锁定（原始计数）
  input.setRemoteCursorHidden(true);
  assert.equal(input.relative, true);
  assert.deepEqual(locks, [{ unadjustedMovement: true }]);
  assert.equal(modes, 1);

  // 还没锁定也发相对移动（CSS 像素 × devicePixelRatio，这里没有 devicePixelRatio 就是 1），小数部分留到下次
  fire("pointermove", { buttons: 2, movementX: 3.5, movementY: -2, clientX: 99, clientY: 99 });
  fire("pointermove", { buttons: 2, movementX: 0.5, movementY: 0, clientX: 100, clientY: 100 });
  // 同时按下左键（WoW 里两个键一起按是往前走）：只在 pointermove 里出现
  fire("pointermove", { buttons: 3, movementX: 0, movementY: 0, clientX: 100, clientY: 100 });
  fire("pointerup", { button: 2, buttons: 1, movementX: 0, movementY: 0, clientX: 100, clientY: 100 });
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(batches.flat(), [
    { type: "mouseDelta", dx: 4, dy: -2 },
    { type: "mouseButton", button: "left", down: true },
    { type: "mouseButton", button: "right", down: false },
  ]);
  batches.length = 0;

  // 光标出现了，可左键还按着：松开之前照样发相对移动；松开那一下也是（不带绝对坐标），之后回到绝对坐标
  input.setRemoteCursorHidden(false);
  assert.equal(input.relative, true);
  fire("pointerup", { button: 0, buttons: 0, movementX: 1, movementY: 1, clientX: 10, clientY: 10 });
  assert.equal(input.relative, false);
  assert.equal(modes, 2);
  fire("pointermove", { buttons: 0, movementX: 1, movementY: 1, clientX: 20, clientY: 20 });
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(batches.flat(), [
    { type: "mouseDelta", dx: 1, dy: 1 },
    { type: "mouseButton", button: "left", down: false },
    { type: "mouseMove", x: 0.2, y: 0.2 },
  ]);
  input.dispose();
});

test("按着键时被控端光标来回跳（防御性，见 input.ts 开头）：一直锁定、发相对移动，松开所有键才解除", async (t) => {
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  let lockRequests = 0;
  const request = canvas.requestPointerLock;
  canvas.requestPointerLock = () => { lockRequests++; return request(); };
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;

  fire("pointerdown", { button: 2, buttons: 2, clientX: 50, clientY: 50, pointerId: 1, movementX: 0, movementY: 0 });
  input.setRemoteCursorHidden(true);
  assert.equal(input.locked, true);
  await Promise.resolve();
  batches.length = 0;

  // 转视角期间光标出现、隐藏来回跳：不解除、不再请求锁定，一直发移动量
  for (let i = 0; i < 5; i++) {
    input.setRemoteCursorHidden(false);
    assert.equal(input.locked, true);
    assert.equal(input.relative, true);
    fire("pointermove", { buttons: 2, movementX: 2, movementY: 0, clientX: 50, clientY: 50 });
    input.setRemoteCursorHidden(true);
  }
  assert.equal(lockRequests, 1);

  // 最后一次是隐藏：松开之后照样锁着，等光标真的出现了才解除
  fire("pointerup", { button: 2, buttons: 0, movementX: 0, movementY: 0, clientX: 50, clientY: 50 });
  assert.equal(input.locked, true);
  input.setRemoteCursorHidden(false);
  assert.equal(input.locked, false);

  // 再转一次，最后一次是出现：松开的那一下（还是相对移动）之后马上解除
  fire("pointerdown", { button: 2, buttons: 2, clientX: 50, clientY: 50, pointerId: 1, movementX: 0, movementY: 0 });
  input.setRemoteCursorHidden(true);
  input.setRemoteCursorHidden(false);
  assert.equal(input.locked, true);
  fire("pointerup", { button: 2, buttons: 0, movementX: 3, movementY: 0, clientX: 50, clientY: 50 });
  assert.equal(input.locked, false);
  assert.equal(input.relative, false);
  assert.equal(lockRequests, 2);

  await new Promise((r) => setTimeout(r, 20));
  // 转视角期间只发移动量；唯一的绝对坐标是第二次按下之前（那时光标显示着）
  const sent = batches.flat();
  assert.equal(sent.filter(e => e.type === "mouseDelta").reduce((n, e) => n + e.dx, 0), 13);
  assert.deepEqual(sent.filter(e => e.type !== "mouseDelta"), [
    { type: "mouseButton", button: "right", down: false },
    { type: "mouseMove", x: 0.5, y: 0.5 },
    { type: "mouseButton", button: "right", down: true },
    { type: "mouseButton", button: "right", down: false },
  ]);
  input.dispose();
});

test("锁定时单纯移动的 buttons 是 0（Windows 的 Raw Input）：不当成松开，按键状态只跟着按下 / 松开", async (t) => {
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  let lockRequests = 0;
  const request = canvas.requestPointerLock;
  canvas.requestPointerLock = () => { lockRequests++; return request(); };
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;

  // 实测（WebView2 157）：按着右键拖动，游戏隐藏光标、锁定之后，每个 pointermove 都是 buttons 0、button -1
  fire("pointerdown", { button: 2, buttons: 2, clientX: 50, clientY: 50, pointerId: 1, movementX: 0, movementY: 0 });
  fire("pointermove", { button: -1, buttons: 2, movementX: 4, movementY: 0, clientX: 54, clientY: 50 });
  input.setRemoteCursorHidden(true);
  assert.equal(input.locked, true);
  for (let i = 0; i < 5; i++) {
    fire("pointermove", { button: -1, buttons: 0, movementX: 5, movementY: 0, clientX: 54, clientY: 50 });
  }
  // 被控端光标闪了一下：照样锁着
  input.setRemoteCursorHidden(false);
  input.setRemoteCursorHidden(true);
  // 锁定时又按下左键（同时按两个键，只在 pointermove 里出现，button 是变化的那个键）
  fire("pointermove", { button: 0, buttons: 3, movementX: 0, movementY: 0, clientX: 54, clientY: 50 });
  fire("pointermove", { button: -1, buttons: 0, movementX: 1, movementY: 0, clientX: 54, clientY: 50 });
  assert.equal(input.locked, true);
  assert.equal(lockRequests, 1);

  // 真的松开：Raw Input 先来一个 buttons 0 的移动，再是 pointerup
  fire("pointermove", { button: -1, buttons: 0, movementX: 0, movementY: 0, clientX: 54, clientY: 50 });
  fire("pointerup", { button: 0, buttons: 2, movementX: 0, movementY: 0, clientX: 54, clientY: 50 });
  fire("pointerup", { button: 2, buttons: 0, movementX: 0, movementY: 0, clientX: 54, clientY: 50 });
  input.setRemoteCursorHidden(false);
  assert.equal(input.locked, false);

  await new Promise((r) => setTimeout(r, 20));
  const sent = batches.flat();
  assert.deepEqual(sent.filter(e => e.type === "mouseButton"), [
    { type: "mouseButton", button: "right", down: true },
    { type: "mouseButton", button: "left", down: true },
    { type: "mouseButton", button: "left", down: false },
    { type: "mouseButton", button: "right", down: false },
  ]);
  // 锁定之后只发移动量
  assert.equal(sent.filter(e => e.type === "mouseDelta").reduce((n, e) => n + e.dx, 0), 26);
  input.dispose();
});

test("按着键时失去焦点（全部松开）：按着键期间出现的光标也就算数了", (t) => {
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  const input = new RemoteInput(canvas, () => true, () => {});
  input.interactive = true;
  fire("pointerdown", { button: 2, buttons: 2, clientX: 0, clientY: 0, pointerId: 1, movementX: 0, movementY: 0 });
  input.setRemoteCursorHidden(true);
  input.setRemoteCursorHidden(false);
  assert.equal(input.locked, true);
  fire("blur", {});
  assert.equal(input.locked, false);
  assert.equal(input.relative, false);
  input.dispose();
});

test("右 Shift 没有 code（Windows 11 + 微软输入法下的 Chromium）：当成 ShiftRight 发，按下、松开都是", async () => {
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;
  // 抓到的真实事件：key 是 Shift，code 是空的，location 是 0
  const rshift = { key: "Shift", code: "", location: 0, repeat: false };
  fire("keydown", rshift);
  fire("keydown", { key: "!", code: "Digit1", location: 0, repeat: false });
  fire("keyup", { key: "!", code: "Digit1", location: 0, repeat: false });
  fire("keydown", { ...rshift, repeat: true });
  fire("keyup", rshift);
  // 别的认不出的键照样不发
  fire("keydown", { key: "Unidentified", code: "", location: 0, repeat: false });
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [
    { type: "key", code: "ShiftRight", down: true },
    { type: "key", code: "Digit1", down: true },
    { type: "key", code: "Digit1", down: false },
    { type: "key", code: "ShiftRight", down: true },
    { type: "key", code: "ShiftRight", down: false },
  ]);
  assert.equal(physicalCode({ key: "Shift", code: "", location: 1 } as KeyboardEvent), "ShiftLeft");
  assert.equal(physicalCode({ key: "Shift", code: "ShiftLeft", location: 1 } as KeyboardEvent), "ShiftLeft");
  input.dispose();
});

test("Ctrl+Alt+Shift+M 进入 / 退出游戏模式（退出时回到之前的模式），快捷键不发给被控端", async () => {
  const batches: any[][] = [];
  const { canvas, fire, locks } = fakeCanvas();
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  const modes: string[] = [];
  input.onMouseMode = (m) => modes.push(m);
  input.interactive = true;
  assert.equal(input.mode, "auto");
  input.setMode("desktop");
  assert.ok(isLockShortcut(LOCK_SHORTCUT as KeyboardEvent));
  fire("keydown", LOCK_SHORTCUT);
  fire("keyup", LOCK_SHORTCUT);
  await Promise.resolve();
  assert.equal(input.mode, "game");
  // 进入游戏模式就请求锁定（原始计数）；这里没有真的锁定：等用户点画面，鼠标先不发
  assert.deepEqual(locks, [{ unadjustedMovement: true }]);
  assert.equal(input.gamePaused, true);
  assert.deepEqual(batches, []);
  fire("keydown", LOCK_SHORTCUT);
  assert.equal(input.mode, "desktop");
  assert.deepEqual(modes, ["desktop", "game", "desktop"]);
  // 会话刚建好时用记着的模式：不算换，不通知
  input.setMode("game", false);
  assert.deepEqual(modes, ["desktop", "game", "desktop"]);
  input.dispose();
});

test("游戏模式：一直锁定、只发移动量，不管对方的光标；放开之后鼠标什么也不发，点一下画面重新锁定（这一下不发）", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;
  input.setMode("game");
  assert.equal(input.locked, true);
  assert.equal(input.relative, true);
  // 对方的光标出现、隐藏都不管：一直锁定
  input.setRemoteCursorHidden(true);
  input.setRemoteCursorHidden(false);
  assert.equal(input.locked, true);
  const at = { clientX: 5, clientY: 5, pointerId: 1, movementX: 0, movementY: 0 };
  fire("pointermove", { ...at, button: -1, buttons: 0, movementX: 3, movementY: -1 });
  fire("pointerdown", { ...at, button: 0, buttons: 1 });
  fire("pointerup", { ...at, button: 0, buttons: 0 });

  // 长按 Esc：放开鼠标，还是游戏模式
  fire("keydown", ESC);
  t.mock.timers.tick(1000);
  assert.equal(input.locked, false);
  assert.equal(input.gamePaused, true);
  assert.equal(input.mode, "game");
  fire("keyup", ESC);
  // 放开之后：移动、滚轮、点击都不发（不发绝对坐标，对方的光标留在原处）
  fire("pointermove", { ...at, button: -1, buttons: 0, movementX: 9, movementY: 9 });
  fire("wheel", { deltaX: 0, deltaY: 100, deltaMode: 0 });
  // 点一下画面：重新锁定，这一下从按下到松开都不发
  fire("pointerdown", { ...at, button: 0, buttons: 1 });
  assert.equal(input.locked, true);
  fire("pointerup", { ...at, button: 0, buttons: 0 });
  fire("pointermove", { ...at, button: -1, buttons: 0, movementX: 2, movementY: 0 });
  t.mock.timers.tick(20);
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [
    { type: "mouseDelta", dx: 3, dy: -1 },
    { type: "mouseButton", button: "left", down: true },
    { type: "mouseButton", button: "left", down: false },
    { type: "key", code: "Escape", down: true },
    { type: "key", code: "Escape", down: false },
    { type: "mouseDelta", dx: 2, dy: 0 },
  ]);

  // 换成桌面模式：解除锁定，发绝对坐标
  input.setMode("desktop");
  assert.equal(input.locked, false);
  assert.equal(input.relative, false);
  input.dispose();
});

test("桌面模式：对方隐藏了光标也发绝对坐标、不锁定；换回自动模式就按对方的光标来", async (t) => {
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;
  input.setMode("desktop");
  input.setRemoteCursorHidden(true);
  fire("pointerdown", { button: 2, buttons: 2, clientX: 50, clientY: 25, pointerId: 1, movementX: 0, movementY: 0 });
  assert.equal(input.locked, false);
  assert.equal(input.relative, false);
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [{ type: "mouseMove", x: 0.5, y: 0.25 }, { type: "mouseButton", button: "right", down: true }]);
  fire("pointerup", { button: 2, buttons: 0, clientX: 50, clientY: 25, pointerId: 1, movementX: 0, movementY: 0 });
  input.setMode("auto");
  assert.equal(input.relative, true);
  input.dispose();
});

test("全屏时 Esc 交给了网页：锁定时短按照常发给对方，长按在本地解除，按住时不发自动重复", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;
  fire("keydown", LOCK_SHORTCUT);
  fire("keyup", LOCK_SHORTCUT);
  assert.equal(input.mode, "game");
  assert.equal(input.locked, true);
  const escEdges = [{ type: "key", code: "Escape", down: true }, { type: "key", code: "Escape", down: false }];

  // 短按：发给对方（游戏要用），不解除
  fire("keydown", ESC);
  t.mock.timers.tick(500);
  fire("keyup", ESC);
  t.mock.timers.tick(1000);
  await Promise.resolve();
  assert.equal(input.locked, true);
  assert.deepEqual(batches.flat(), escEdges);
  batches.length = 0;

  // 长按：按下照常发，按够 1 秒解除；从按下到松开都不发自动重复
  fire("keydown", ESC);
  fire("keydown", { ...ESC, repeat: true });
  t.mock.timers.tick(999);
  assert.equal(input.locked, true);
  t.mock.timers.tick(1);
  assert.equal(input.locked, false);
  assert.equal(input.relative, false);
  // 还是游戏模式：点一下画面再锁定
  assert.equal(input.gamePaused, true);
  fire("keydown", { ...ESC, repeat: true });
  fire("keyup", ESC);
  await Promise.resolve();
  assert.deepEqual(batches.flat(), escEdges);
  input.dispose();
});

test("长按 Esc 也能放开自动锁定（被控端光标隐藏着），点一下又锁定", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { canvas, fire } = fakeCanvas();
  t.after(fakeLockDocument(canvas));
  const input = new RemoteInput(canvas, () => true, () => {});
  input.interactive = true;
  const click = { button: 0, buttons: 1, clientX: 0, clientY: 0, pointerId: 1, movementX: 0, movementY: 0 };
  input.setRemoteCursorHidden(true);
  fire("pointerdown", click);
  fire("pointerup", { ...click, buttons: 0 });
  assert.equal(input.locked, true);
  assert.equal(input.mode, "auto");

  fire("keydown", ESC);
  t.mock.timers.tick(1000);
  fire("keyup", ESC);
  assert.equal(input.locked, false);
  // 和按 Esc 一样：到下一次点击之前不自动锁定，发绝对坐标
  assert.equal(input.relative, false);

  fire("pointerdown", click);
  assert.equal(input.locked, true);
  input.dispose();
});

test("macOS 原生事件拦截注入 Ctrl+方向键与 Cmd+W/Q/H/M：自动补发修饰键并遵循 Ctrl/Command 互换", async () => {
  const batches: any[][] = [];
  const { canvas, fire } = fakeCanvas();
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.interactive = true;

  // 正常场景：先通过网页收到 ControlLeft down，再由原生 CGEventTap 注入 ArrowLeft down/up
  fire("keydown", { code: "ControlLeft", key: "Control", repeat: false });
  input.injectNativeKey("ArrowLeft", true, "ControlLeft");
  input.injectNativeKey("ArrowLeft", false, null);
  fire("keyup", { code: "ControlLeft", key: "Control", repeat: false });
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [
    { type: "key", code: "ControlLeft", down: true },
    { type: "key", code: "ArrowLeft", down: true },
    { type: "key", code: "ArrowLeft", down: false },
    { type: "key", code: "ControlLeft", down: false },
  ]);

  // 聚焦前已按住 Control：pressed 里尚无 ControlLeft，injectNativeKey 自动补发 ControlLeft down
  batches.length = 0;
  input.injectNativeKey("ArrowUp", true, "ControlLeft");
  input.injectNativeKey("ArrowUp", false, null);
  fire("keyup", { code: "ControlLeft", key: "Control", repeat: false });
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [
    { type: "key", code: "ControlLeft", down: true },
    { type: "key", code: "ArrowUp", down: true },
    { type: "key", code: "ArrowUp", down: false },
    { type: "key", code: "ControlLeft", down: false },
  ]);

  // macOS 控制 macOS（不互换）：Cmd+W 发送 MetaLeft + KeyW
  batches.length = 0;
  input.shouldSwapCtrlCommand = () => false;
  fire("keydown", { code: "MetaLeft", key: "Meta", repeat: false });
  input.injectNativeKey("KeyW", true, "MetaLeft");
  input.injectNativeKey("KeyW", false, null);
  fire("keyup", { code: "MetaLeft", key: "Meta", repeat: false });
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [
    { type: "key", code: "MetaLeft", down: true },
    { type: "key", code: "KeyW", down: true },
    { type: "key", code: "KeyW", down: false },
    { type: "key", code: "MetaLeft", down: false },
  ]);

  // macOS 控制 Windows（互换开启）：Cmd+W/Q 映射为 ControlLeft/Right + KeyW/Q；聚焦前已按住 MetaRight 也能自动补发 ControlRight
  batches.length = 0;
  input.shouldSwapCtrlCommand = () => true;
  fire("keydown", { code: "MetaLeft", key: "Meta", repeat: false });
  input.injectNativeKey("KeyW", true, "MetaLeft");
  input.injectNativeKey("KeyW", false, null);
  fire("keyup", { code: "MetaLeft", key: "Meta", repeat: false });
  input.injectNativeKey("KeyQ", true, "MetaRight");
  input.injectNativeKey("KeyQ", false, null);
  fire("keyup", { code: "MetaRight", key: "Meta", repeat: false });
  await Promise.resolve();
  assert.deepEqual(batches.flat(), [
    { type: "key", code: "ControlLeft", down: true },
    { type: "key", code: "KeyW", down: true },
    { type: "key", code: "KeyW", down: false },
    { type: "key", code: "ControlLeft", down: false },
    { type: "key", code: "ControlRight", down: true },
    { type: "key", code: "KeyQ", down: true },
    { type: "key", code: "KeyQ", down: false },
    { type: "key", code: "ControlRight", down: false },
  ]);
  input.dispose();
});

test("Mac 控制 Windows（互换开启）网页端 Cmd+V 粘贴：先触发 paste 再发 Ctrl+V，快速松开不卡键，Ctrl+V 不走粘贴延迟", async (t) => {
  t.mock.getter(globalThis, "navigator", () => ({ platform: "MacIntel" } as Navigator));
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const moduleUrl = new URL("../src/lib/input.ts?mac-paste", import.meta.url);
  const { RemoteInput: MacInput } = await import(moduleUrl.href) as typeof import("../src/lib/input.ts");
  const { canvas, fire } = fakeCanvas();
  const sent: string[] = [];
  let pasted = 0;
  const input = new MacInput(canvas, () => true, events => {
    for (const e of events) if (e.type === "key") sent.push(`${e.code}${e.down ? "+" : "-"}`);
  });
  input.interactive = true;
  input.shouldSwapCtrlCommand = () => true;
  input.onPaste = () => { pasted++; };

  // 1) 标准 Cmd+V：不 preventDefault，paste 触发后立刻补发 KeyV+，松开 MetaLeft 时冲刷 KeyV- 和 ControlLeft-
  let prevented = false;
  fire("keydown", { code: "MetaLeft", metaKey: true, repeat: false });
  fire("keydown", { code: "KeyV", metaKey: true, ctrlKey: false, altKey: false, repeat: false, preventDefault() { prevented = true; } });
  assert.equal(prevented, false);
  fire("paste", {});
  assert.equal(pasted, 1);
  fire("keyup", { code: "MetaLeft", metaKey: false });
  t.mock.timers.tick(10);
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), ["ControlLeft+", "KeyV+", "KeyV-", "ControlLeft-"]);

  // 2) 快速轻点 Cmd+V：在 paste 和 setTimeout 之前就松开 MetaLeft，仍按序先发 KeyV+ 再发 KeyV-、ControlLeft-，定时器到点不重复发
  fire("keydown", { code: "MetaLeft", metaKey: true, repeat: false });
  fire("keydown", { code: "KeyV", metaKey: true, ctrlKey: false, altKey: false, repeat: false });
  fire("keyup", { code: "MetaLeft", metaKey: false });
  t.mock.timers.tick(10);
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), ["ControlLeft+", "KeyV+", "KeyV-", "ControlLeft-"]);

  // 3) Mac 上按物理 Ctrl+V（不是 Mac 的粘贴键）：直接 preventDefault 并同步发 MetaLeft+ KeyV+（Windows 的 Win+V）
  prevented = false;
  fire("keydown", { code: "ControlLeft", ctrlKey: true, repeat: false });
  fire("keydown", { code: "KeyV", ctrlKey: true, metaKey: false, altKey: false, repeat: false, preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  fire("keyup", { code: "KeyV", ctrlKey: true });
  fire("keyup", { code: "ControlLeft", ctrlKey: false });
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), ["MetaLeft+", "KeyV+", "KeyV-", "MetaLeft-"]);
  input.dispose();
});

test("滚轮方向反转：shouldInvertScroll 为 true 时翻转 deltaX 与 deltaY，保持小数累计与限幅", async () => {
  const { canvas, fire } = fakeCanvas();
  const sent: any[] = [];
  const input = new RemoteInput(canvas, () => true, events => sent.push(...events));
  input.interactive = true;
  let invert = false;
  input.shouldInvertScroll = () => invert;

  // 默认不反转：deltaX 正 → dx 正，deltaY 正 → dy 负
  fire("wheel", { deltaX: 10, deltaY: 20, deltaMode: 0 });
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), [{ type: "wheel", dx: 12, dy: -24 }]);

  // 开启反转：deltaX 与 deltaY 均取反
  invert = true;
  fire("wheel", { deltaX: 10, deltaY: 20, deltaMode: 0 });
  fire("wheel", { deltaX: 0, deltaY: 1, deltaMode: 1 });
  fire("wheel", { deltaX: -1, deltaY: -1, deltaMode: 2 });
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), [
    { type: "wheel", dx: -12, dy: 24 },
    { type: "wheel", dx: 0, dy: 40 },
    { type: "wheel", dx: 360, dy: -360 },
  ]);

  // 小数累计在反转状态下同样正常工作
  fire("wheel", { deltaX: 0.5, deltaY: 0.5, deltaMode: 0 }); // -0.6, +0.6 → trunc 0
  fire("wheel", { deltaX: 0.5, deltaY: 0.5, deltaMode: 0 }); // -1.2, +1.2 → trunc -1, +1
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), [{ type: "wheel", dx: -1, dy: 1 }]);

  // 超大值仍正确限幅到 [-32000, 32000]
  fire("wheel", { deltaX: 100000, deltaY: 100000, deltaMode: 1 });
  await Promise.resolve();
  assert.deepEqual(sent.splice(0), [{ type: "wheel", dx: -32000, dy: 32000 }]);
  input.dispose();
});

test("Win → Mac 开启 Ctrl/Command 互换时，纯 Ctrl+方向键豁免互换并安全追踪实际下发键码", async () => {
  const { canvas, fire } = fakeCanvas();
  const events: any[] = [];
  const input = new RemoteInput(canvas, () => true, batch => events.push(...batch));
  input.interactive = true;
  input.shouldSwapCtrlCommand = () => true;
  input.shouldExemptCtrlArrowSwap = () => true;

  const keyLog = () => events.splice(0).map(e => e.type === "key" ? `${e.code}${e.down ? "+" : "-"}` : e.type);
  const down = (code: string, repeat = false) => fire("keydown", { code, repeat });
  const up = (code: string) => fire("keyup", { code });

  // 1) ControlLeft + ArrowLeft 触发 MetaLeft → ControlLeft 过渡；保持按住 ControlLeft 连按方向键与 repeat 均不回弹、不卡键
  down("ControlLeft");
  down("ArrowLeft");
  down("ArrowLeft", true);
  up("ArrowLeft");
  down("ControlLeft", true);
  down("ArrowRight");
  up("ArrowRight");
  down("ArrowUp");
  up("ArrowUp");
  down("ArrowDown");
  up("ArrowDown");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+",
    "MetaLeft-", "ControlLeft+", "ArrowLeft+",
    "ArrowLeft+",
    "ArrowLeft-",
    "ControlLeft+",
    "ArrowRight+", "ArrowRight-",
    "ArrowUp+", "ArrowUp-",
    "ArrowDown+", "ArrowDown-",
    "ControlLeft-",
  ]);

  // 2) ControlRight + ArrowUp 同样过渡 MetaRight → ControlRight 并正确释放 ControlRight
  down("ControlRight");
  down("ArrowUp");
  up("ArrowUp");
  up("ControlRight");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaRight+",
    "MetaRight-", "ControlRight+", "ArrowUp+",
    "ArrowUp-",
    "ControlRight-",
  ]);

  // 3) Ctrl+C 仍正常互换为 MetaLeft + KeyC
  down("ControlLeft");
  down("KeyC");
  up("KeyC");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), ["MetaLeft+", "KeyC+", "KeyC-", "MetaLeft-"]);

  // 4) Ctrl+Shift+ArrowLeft / Ctrl+Alt+ArrowLeft 不豁免（保留 Cmd+Shift/Alt+方向键）
  down("ControlLeft");
  down("ShiftLeft");
  down("ArrowLeft");
  up("ArrowLeft");
  up("ShiftLeft");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+", "ShiftLeft+", "ArrowLeft+",
    "ArrowLeft-", "ShiftLeft-", "MetaLeft-",
  ]);

  // 5) 同一组合中先按了非方向键（Ctrl+A）再按方向键（未松开 Ctrl），不中途翻转修饰键
  down("ControlLeft");
  down("KeyA");
  up("KeyA");
  down("ArrowLeft");
  up("ArrowLeft");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+", "KeyA+", "KeyA-", "ArrowLeft+", "ArrowLeft-", "MetaLeft-",
  ]);

  // 6) releaseAll() 发出 releaseAll 并清空 pressed Map 与 chordUsedNonArrow，后续 Ctrl+ArrowLeft 仍可正常豁免
  down("ControlLeft");
  down("KeyA");
  input.releaseAll();
  down("ControlLeft");
  down("ArrowLeft");
  up("ArrowLeft");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+", "KeyA+",
    "releaseAll",
    "MetaLeft+", "MetaLeft-", "ControlLeft+", "ArrowLeft+", "ArrowLeft-", "ControlLeft-",
  ]);

  // 7) 豁免关闭时，ControlLeft + ArrowLeft 保持互换为 MetaLeft + ArrowLeft
  input.shouldExemptCtrlArrowSwap = () => false;
  down("ControlLeft");
  down("ArrowLeft");
  up("ArrowLeft");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), ["MetaLeft+", "ArrowLeft+", "ArrowLeft-", "MetaLeft-"]);

  input.dispose();
});

test("多屏快捷键 Ctrl+Alt+1~9/0/`：命中处理时吞掉按下/重复/抬起，未命中时照常透传给远端", async () => {
  const { canvas, fire } = fakeCanvas();
  const sent: string[] = [];
  const actions: Array<"all" | "cycle" | number> = [];
  const input = new RemoteInput(canvas, () => true, events => {
    for (const e of events) if (e.type === "key") sent.push(`${e.code}${e.down ? "+" : "-"}`);
  });
  input.interactive = true;

  let handle = true;
  input.onDisplayShortcut = (action) => {
    actions.push(action);
    return handle;
  };
  const combo = (code: string, repeat = false, extra: Record<string, boolean> = {}) => ({
    code,
    ctrlKey: true,
    altKey: true,
    shiftKey: false,
    metaKey: false,
    repeat,
    ...extra,
  });

  // 1) 多屏场景（回调返回 true）：Ctrl+Alt+1 / 2 / 0 / ` 被拦截，repeat 与 keyup 均不泄露到远端
  for (const code of ["Digit1", "Digit2", "Digit0", "Backquote"]) {
    fire("keydown", combo(code));
    fire("keydown", combo(code, true));
    fire("keyup", combo(code));
  }
  await Promise.resolve();
  assert.deepEqual(actions.splice(0), [0, 1, "all", "cycle"]);
  assert.deepEqual(sent.splice(0), []);

  // 2) 带 Shift 或 Meta 时不触发显示器快捷键，照常发给远端
  fire("keydown", combo("Digit1", false, { shiftKey: true }));
  fire("keyup", combo("Digit1", false, { shiftKey: true }));
  fire("keydown", combo("Digit0", false, { metaKey: true }));
  fire("keyup", combo("Digit0", false, { metaKey: true }));
  await Promise.resolve();
  assert.deepEqual(actions.splice(0), []);
  assert.deepEqual(sent.splice(0), ["Digit1+", "Digit1-", "Digit0+", "Digit0-"]);

  // 3) 单屏或未命中场景（回调返回 false）：keydown / repeat / keyup 全部透传给远端
  handle = false;
  fire("keydown", combo("Digit1"));
  fire("keydown", combo("Digit1", true));
  fire("keyup", combo("Digit1"));
  fire("keydown", combo("Backquote"));
  fire("keyup", combo("Backquote"));
  await Promise.resolve();
  assert.deepEqual(actions.splice(0), [0, "cycle"]);
  assert.deepEqual(sent.splice(0), ["Digit1+", "Digit1+", "Digit1-", "Backquote+", "Backquote-"]);

  input.dispose();
});

test("控 Android 手机鼠标快捷键：开启时映射为 back/home 且不重复发 mouseButton/Escape，关闭时吞掉防双触", async () => {
  const batches: any[][] = [];
  const sysActions: string[] = [];
  const { canvas, fire } = fakeCanvas();
  let mode: "on" | "off" | null = "on";
  const input = new RemoteInput(canvas, () => true, events => batches.push(events));
  input.androidShortcuts = () => mode;
  input.onAndroidSystem = (a) => sysActions.push(a);
  input.interactive = true;

  // 1) 开启态：右键 -> back，中键 -> home，侧键(button=3) -> back，Esc -> back；不发 mouseButton/Escape
  const pt = { clientX: 40, clientY: 50, pointerId: 1, pointerType: "mouse" };
  fire("pointerdown", { ...pt, button: 2, buttons: 2 });
  fire("pointerup", { ...pt, button: 2, buttons: 0 });
  fire("pointerdown", { ...pt, button: 1, buttons: 4 });
  fire("pointerup", { ...pt, button: 1, buttons: 0 });
  fire("pointerdown", { ...pt, button: 3, buttons: 8 });
  fire("pointerup", { ...pt, button: 3, buttons: 0 });
  fire("keydown", ESC);
  fire("keyup", ESC);
  await Promise.resolve();
  assert.deepEqual(sysActions.splice(0), ["back", "home", "back", "back"]);
  assert.deepEqual(batches.splice(0), []);

  // 2) 关闭态：右键/中键/Esc 全部吞掉，不触发 system 也不泄漏给 Android InputService
  mode = "off";
  fire("pointerdown", { ...pt, button: 2, buttons: 2 });
  fire("pointerup", { ...pt, button: 2, buttons: 0 });
  fire("pointerdown", { ...pt, button: 1, buttons: 4 });
  fire("pointerup", { ...pt, button: 1, buttons: 0 });
  fire("keydown", ESC);
  fire("keyup", ESC);
  // 左键仍正常发
  fire("pointerdown", { ...pt, button: 0, buttons: 1 });
  fire("pointerup", { ...pt, button: 0, buttons: 0 });
  await Promise.resolve();
  assert.deepEqual(sysActions.splice(0), []);
  const flat = batches.splice(0).flat();
  assert.ok(flat.some((e) => e.type === "mouseButton" && e.button === "left" && e.down === true));
  assert.ok(!flat.some((e) => e.type === "mouseButton" && e.button !== "left"));
  assert.ok(!flat.some((e) => e.type === "key" && e.code === "Escape"));

  input.dispose();
});

test("injectNativeKey 透传 CapsLock 按下、长按重复与抬起（支持 macOS 短按切中英 / 长按切大写锁定）", async () => {
  const batches: any[][] = [];
  const { canvas } = fakeCanvas();
  const input = new RemoteInput(canvas, () => true, (events) => batches.push(events));
  input.interactive = true;

  input.injectNativeKey("CapsLock", true, null);
  input.injectNativeKey("CapsLock", true, null);
  input.injectNativeKey("CapsLock", false, null);
  await Promise.resolve();

  assert.deepEqual(batches.flat(), [
    { type: "key", code: "CapsLock", down: true },
    { type: "key", code: "CapsLock", down: true },
    { type: "key", code: "CapsLock", down: false },
  ]);
  input.dispose();
});

test("Mac → Windows 开启 Ctrl/Command 互换时，纯 Control+Space 豁免互换并避免误弹开始菜单", async () => {
  const { canvas, fire } = fakeCanvas();
  const events: any[] = [];
  const input = new RemoteInput(canvas, () => true, batch => events.push(...batch));
  input.interactive = true;
  input.shouldSwapCtrlCommand = () => true;
  input.shouldExemptCtrlSpaceSwap = () => true;

  const keyLog = () => events.splice(0).map(e => e.type === "key" ? `${e.code}${e.down ? "+" : "-"}` : e.type);
  const down = (code: string, repeat = false) => fire("keydown", { code, repeat });
  const up = (code: string) => fire("keyup", { code });

  // 1) 聚焦后先按 ControlLeft（先发 MetaLeft+），再由原生 CGEventTap 注入 Space：
  //    先按真实 ControlLeft 再抬 MetaLeft（抑制 Windows 开始菜单），随后发 Space，保持 ControlLeft 连续按 Space 也不回弹
  down("ControlLeft");
  input.injectNativeKey("Space", true, "ControlLeft");
  input.injectNativeKey("Space", false, null);
  input.injectNativeKey("Space", true, "ControlLeft");
  input.injectNativeKey("Space", false, null);
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+",
    "ControlLeft+", "MetaLeft-", "Space+",
    "Space-",
    "Space+",
    "Space-",
    "ControlLeft-",
  ]);

  // 2) 聚焦前已按住 ControlLeft（pressed 为空）：直接补发真实 ControlLeft+，绝不触碰 MetaLeft
  input.injectNativeKey("Space", true, "ControlLeft");
  input.injectNativeKey("Space", false, null);
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "ControlLeft+", "Space+",
    "Space-",
    "ControlLeft-",
  ]);

  // 3) 网页版 / 无 CGEventTap 场景通过普通 keydown 触发纯 ControlRight + Space 同样豁免
  down("ControlRight");
  down("Space");
  up("Space");
  up("ControlRight");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaRight+",
    "ControlRight+", "MetaRight-", "Space+",
    "Space-",
    "ControlRight-",
  ]);

  // 4) 同组合先按了非豁免键（ControlLeft + ArrowLeft = Win+Left 贴靠窗口）再按 Space，不中途翻转修饰键
  down("ControlLeft");
  input.injectNativeKey("ArrowLeft", true, "ControlLeft");
  input.injectNativeKey("ArrowLeft", false, null);
  input.injectNativeKey("Space", true, "ControlLeft");
  input.injectNativeKey("Space", false, null);
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+",
    "ArrowLeft+", "ArrowLeft-",
    "Space+", "Space-",
    "MetaLeft-",
  ]);

  // 5) ControlLeft + ShiftLeft + Space 不豁免（保留 Win+Shift+Space）
  down("ControlLeft");
  down("ShiftLeft");
  down("Space");
  up("Space");
  up("ShiftLeft");
  up("ControlLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), [
    "MetaLeft+", "ShiftLeft+", "Space+",
    "Space-", "ShiftLeft-", "MetaLeft-",
  ]);

  // 6) Command+C 照常互换为 Windows Ctrl+C
  down("MetaLeft");
  down("KeyC");
  up("KeyC");
  up("MetaLeft");
  await Promise.resolve();
  assert.deepEqual(keyLog(), ["ControlLeft+", "KeyC+", "KeyC-", "ControlLeft-"]);

  input.dispose();
});

test("单应用会话（allowGame=false）收到远端光标隐藏时绝不切相对移动或请求指针锁定", async () => {
  const { canvas, fire } = fakeCanvas();
  const cleanupDoc = fakeLockDocument(canvas);
  let lockRequests = 0;
  const origLock = canvas.requestPointerLock;
  canvas.requestPointerLock = (...args: any[]) => {
    lockRequests += 1;
    return origLock(...args);
  };
  let now = 1000;
  const origNow = performance.now;
  performance.now = () => now;
  try {
    const sent: any[] = [];
    const input = new RemoteInput(canvas, () => true, (events) => sent.push(...events));
    input.allowGame = false;
    input.interactive = true;

    // 1. 尝试显式切游戏模式或按锁定快捷键（Ctrl+Alt+Shift+M）：必须拒绝进入 game 模式且 gamePaused 恒为 false
    input.setMode("desktop");
    input.setMode("game");
    assert.equal(input.mode, "desktop");
    assert.equal(input.gamePaused, false);
    fire("keydown", LOCK_SHORTCUT);
    fire("keyup", { code: "KeyM", repeat: false });
    assert.equal(input.mode, "desktop");
    assert.equal(input.gamePaused, false);
    input.setMode("auto");

    // 2. 按住鼠标键期间收到远端光标隐藏（applyRemoteHidden 按键态分支）：不得锁定
    fire("pointerdown", { pointerType: "mouse", button: 0, buttons: 1, clientX: 10, clientY: 20 });
    input.setRemoteCursorHidden(true);
    assert.equal(input.relative, false, "application session must stay in absolute pointer mode");
    assert.equal(lockRequests, 0);
    fire("pointerup", { pointerType: "mouse", button: 0, buttons: 0, clientX: 10, clientY: 20 });

    // 3. 光标保持隐藏时点击 + 持续超过 AUTO_LOCK_AFTER_MS (300ms) 的移动：绝不触发自动锁定，始终发送绝对 mouseMove
    fire("pointerdown", { pointerType: "mouse", button: 0, buttons: 1, clientX: 25, clientY: 50 });
    now += 200;
    fire("pointermove", { pointerType: "mouse", buttons: 1, clientX: 40, clientY: 60, movementX: 15, movementY: 10 });
    now += 250;
    fire("pointermove", { pointerType: "mouse", buttons: 0, clientX: 55, clientY: 70, movementX: 15, movementY: 10 });
    fire("pointerup", { pointerType: "mouse", button: 0, buttons: 0, clientX: 55, clientY: 70 });
    await Promise.resolve();

    assert.equal(lockRequests, 0, "application session must never invoke canvas.requestPointerLock");
    assert.equal(input.locked, false);
    assert.ok(sent.every((e) => e.type !== "mouseDelta"), "application session must never emit mouseDelta");
    assert.ok(sent.some((e) => e.type === "mouseMove"), "application session must continue emitting absolute mouseMove");
    input.dispose();
  } finally {
    performance.now = origNow;
    cleanupDoc();
  }
});

test("macOS WKWebView 触控板轻点与滑块拖拽松手：兼容 buttons=0 竞态、拦截 Force Click 抢占并消除 pointerup 原地冗余移动", async () => {
  let capturedId: number | null = null;
  const { canvas, fire } = fakeCanvas();
  canvas.setPointerCapture = (id: number) => { capturedId = id; };
  canvas.hasPointerCapture = (id: number) => capturedId === id;

  const batches: any[][] = [];
  const input = new RemoteInput(canvas, () => true, (events) => batches.push(events));
  input.interactive = true;

  // 1. Force Click 第二段压感预备事件与原生 dragstart 必须被 preventDefault 拦截，避免触发 pointercancel 打断滑块拖拽
  let forcePrevented = false;
  let dragPrevented = false;
  fire("webkitmouseforcewillbegin", { preventDefault() { forcePrevented = true; } });
  fire("dragstart", { preventDefault() { dragPrevented = true; } });
  assert.equal(forcePrevented, true);
  assert.equal(dragPrevented, true);

  // 2. macOS 触控板轻点（Tap-to-Click）：WKWebView 处理 mouseDown 时物理按键已抬起，pointerdown 的 button=0 但 buttons=0
  fire("pointerdown", { pointerType: "mouse", pointerId: 1, button: 0, buttons: 0, clientX: 30, clientY: 40 });
  capturedId = null;
  fire("pointerup", { pointerType: "mouse", pointerId: 1, button: 0, buttons: 0, clientX: 30, clientY: 40 });
  await Promise.resolve();
  assert.deepEqual(batches.splice(0).flat(), [
    { type: "mouseMove", x: 0.3, y: 0.4 },
    { type: "mouseButton", button: "left", down: true },
    { type: "mouseButton", button: "left", down: false },
  ]);

  // 3. 拖拽滑块后松手：
  //    a) 持有 pointer capture 期间若尾部 LeftMouseDragged 在抬手后才反序列化（pointermove 带 button=-1, buttons=0），
  //       不得提前在半途坐标发 mouseButton(down:false)；
  //    b) 到达最终刻度并停稳后的 pointerup 不得在 mouseButton(down:false) 前重复附带原地冗余 mouseMove。
  fire("pointerdown", { pointerType: "mouse", pointerId: 2, button: 0, buttons: 1, clientX: 80, clientY: 50 });
  await Promise.resolve();
  batches.length = 0;

  fire("pointermove", { pointerType: "mouse", pointerId: 2, button: -1, buttons: 1, clientX: 55, clientY: 50 });
  await new Promise((r) => setTimeout(r, 15));
  // 模拟 WKWebView 抬手竞态：排在队列里的最后一帧拖拽移动读到 pressedMouseButtons=0，但仍在 pointerup 之前且持有 capture
  fire("pointermove", { pointerType: "mouse", pointerId: 2, button: -1, buttons: 0, clientX: 40, clientY: 50 });
  await new Promise((r) => setTimeout(r, 15));
  assert.deepEqual(
    batches.splice(0).flat(),
    [
      { type: "mouseMove", x: 0.55, y: 0.5 },
      { type: "mouseMove", x: 0.4, y: 0.5 },
    ],
    "captured trailing drag move with buttons=0 must not prematurely release left button",
  );

  // 真正 pointerup 落在同一坐标 (40, 50)：只发干净的 mouseButton(down:false)，不夹带零位移 mouseMove
  fire("pointerup", { pointerType: "mouse", pointerId: 2, button: 0, buttons: 0, clientX: 40, clientY: 50 });
  capturedId = null;
  fire("lostpointercapture", { pointerType: "mouse", pointerId: 2, button: -1, buttons: 0, clientX: 40, clientY: 50 });
  await Promise.resolve();
  assert.deepEqual(batches.splice(0), [[{ type: "mouseButton", button: "left", down: false }]]);

  // 4. 若浏览器在未派发 pointerup 的异常情况下直接丢失 pointer capture（buttons=0），lostpointercapture 仍兜底释放按键不卡键
  fire("pointerdown", { pointerType: "mouse", pointerId: 3, button: 0, buttons: 1, clientX: 60, clientY: 50 });
  await Promise.resolve();
  batches.length = 0;
  capturedId = null;
  fire("lostpointercapture", { pointerType: "mouse", pointerId: 3, button: -1, buttons: 0, clientX: 60, clientY: 50 });
  await Promise.resolve();
  assert.deepEqual(batches.splice(0), [[{ type: "mouseButton", button: "left", down: false }]]);

  input.dispose();
});

test("双指触控滚动与右键轻点严格互斥，且亚像素缓慢平移通过小数残差平滑累积", async () => {
  const origNow = performance.now.bind(performance);
  let fakeNow = 1000;
  performance.now = () => fakeNow;
  try {
    const { canvas, fire } = fakeCanvas();
    const sent: any[] = [];
    const input = new RemoteInput(canvas, () => true, (events) => sent.push(...events));
    input.interactive = true;

    // 1) 短促双指滑动（< 320ms、10px 总位移）：只发 wheel，绝不误触发右键
    fire("pointerdown", { pointerType: "touch", pointerId: 1, clientX: 40, clientY: 40 });
    fire("pointerdown", { pointerType: "touch", pointerId: 2, clientX: 60, clientY: 40 });
    fakeNow += 80;
    fire("pointermove", { pointerType: "touch", pointerId: 1, clientX: 40, clientY: 50 });
    fire("pointermove", { pointerType: "touch", pointerId: 2, clientX: 60, clientY: 50 });
    fakeNow += 40;
    fire("pointerup", { pointerType: "touch", pointerId: 1, clientX: 40, clientY: 50 });
    fire("pointerup", { pointerType: "touch", pointerId: 2, clientX: 60, clientY: 50 });
    await Promise.resolve();
    const panEvents = sent.splice(0);
    assert.ok(panEvents.some((e) => e.type === "wheel" && e.dy > 0), "short 10px two-finger pan must emit wheel");
    assert.equal(
      panEvents.filter((e) => e.type === "mouseButton" && e.button === "right").length,
      0,
      "short 10px two-finger pan must emit 0 right-click events",
    );

    // 2) 亚像素慢速双指滑动（0.3px × 4 次，单步 < 0.45px）：小数残差累积后正常发出 wheel 且不误触右键
    fakeNow += 500;
    fire("pointerdown", { pointerType: "touch", pointerId: 3, clientX: 40, clientY: 40 });
    fire("pointerdown", { pointerType: "touch", pointerId: 4, clientX: 60, clientY: 40 });
    for (let i = 1; i <= 4; i++) {
      fakeNow += 20;
      fire("pointermove", { pointerType: "touch", pointerId: 3, clientX: 40, clientY: 40 + i * 0.3 });
      fire("pointermove", { pointerType: "touch", pointerId: 4, clientX: 60, clientY: 40 + i * 0.3 });
    }
    fakeNow += 20;
    fire("pointerup", { pointerType: "touch", pointerId: 3, clientX: 40, clientY: 41.2 });
    fire("pointerup", { pointerType: "touch", pointerId: 4, clientX: 60, clientY: 41.2 });
    await Promise.resolve();
    const slowEvents = sent.splice(0);
    assert.ok(
      slowEvents.some((e) => e.type === "wheel" && e.dy > 0),
      "sub-pixel 0.3px x 4 two-finger moves must accumulate and emit wheel",
    );
    assert.equal(
      slowEvents.filter((e) => e.type === "mouseButton" && e.button === "right").length,
      0,
      "sub-pixel wheel scroll must lock out right-click",
    );

    // 3) 快速静止双指轻点（< 320ms、微抖动未触发滚轮）：干净触发右键按下/抬起
    fakeNow += 500;
    fire("pointerdown", { pointerType: "touch", pointerId: 5, clientX: 40, clientY: 40 });
    fire("pointerdown", { pointerType: "touch", pointerId: 6, clientX: 60, clientY: 40 });
    fakeNow += 60;
    fire("pointermove", { pointerType: "touch", pointerId: 5, clientX: 40.1, clientY: 40.1 });
    fire("pointermove", { pointerType: "touch", pointerId: 6, clientX: 59.9, clientY: 40.1 });
    fakeNow += 50;
    fire("pointerup", { pointerType: "touch", pointerId: 5, clientX: 40.1, clientY: 40.1 });
    fire("pointerup", { pointerType: "touch", pointerId: 6, clientX: 59.9, clientY: 40.1 });
    await Promise.resolve();
    const tapEvents = sent.splice(0);
    assert.equal(tapEvents.filter((e) => e.type === "wheel").length, 0);
    assert.deepEqual(
      tapEvents.filter((e) => e.type === "mouseButton"),
      [
        { type: "mouseButton", button: "right", down: true },
        { type: "mouseButton", button: "right", down: false },
      ],
    );

    input.dispose();
  } finally {
    performance.now = origNow;
  }
});

test("Apple Pencil 240Hz getCoalescedEvents() 保留落笔轨迹采样点且不被 enqueue 覆盖，hover 仍合并为最新点", async () => {
  const { canvas, fire } = fakeCanvas();
  const batches: any[][] = [];
  const input = new RemoteInput(canvas, () => true, (events) => batches.push(events));
  input.interactive = true;
  input.shouldUseStylus = () => true;

  // 1) 悬停（hover）连续多帧仍合并为最新一点，避免空转带宽浪费
  fire("pointermove", { pointerType: "pen", pointerId: 7, clientX: 10, clientY: 10, pressure: 0, buttons: 0 });
  await Promise.resolve();
  batches.length = 0;
  fire("pointermove", { pointerType: "pen", pointerId: 7, clientX: 15, clientY: 15, pressure: 0, buttons: 0 });
  fire("pointermove", { pointerType: "pen", pointerId: 7, clientX: 20, clientY: 20, pressure: 0, buttons: 0 });
  await new Promise((r) => setTimeout(r, 20));
  const hoverEvents = batches.splice(0).flat().filter((e) => e.type === "stylus" && e.phase === "hover");
  assert.equal(hoverEvents.length, 1);
  assert.equal(hoverEvents[0].x, 0.2);
  assert.equal(hoverEvents[0].y, 0.2);

  // 2) 落笔后通过 getCoalescedEvents() 吐出中间高刷轨迹点，enqueue 绝不互相覆盖
  fire("pointerdown", { pointerType: "pen", pointerId: 7, clientX: 20, clientY: 20, pressure: 0.6, button: 0, buttons: 1 });
  await Promise.resolve();
  batches.length = 0;

  const mkPt = (x: number, y: number, pressure: number) => ({
    pointerType: "pen",
    pointerId: 7,
    clientX: x,
    clientY: y,
    pressure,
    tiltX: 5,
    tiltY: -5,
    twist: 0,
    button: -1,
    buttons: 1,
  });
  fire("pointermove", {
    ...mkPt(50, 50, 0.8),
    getCoalescedEvents: () => [
      mkPt(30, 25, 0.65),
      mkPt(40, 35, 0.72),
      mkPt(50, 50, 0.8),
    ],
  });
  // 紧接着再来一帧 move，同样不能覆盖前 3 个点
  fire("pointermove", mkPt(60, 65, 0.85));
  await new Promise((r) => setTimeout(r, 20));

  const moveEvents = batches.splice(0).flat().filter((e) => e.type === "stylus" && e.phase === "move");
  assert.deepEqual(
    moveEvents.map((e) => [e.x, e.y]),
    [
      [0.3, 0.25],
      [0.4, 0.35],
      [0.5, 0.5],
      [0.6, 0.65],
    ],
  );

  // 3) 超过 8 个 coalesced 点时均匀降采样到 8 个并保证末尾是最新点
  const many = Array.from({ length: 15 }, (_, i) => mkPt(10 + i * 5, 10 + i * 5, 0.7));
  fire("pointermove", {
    ...many[many.length - 1],
    getCoalescedEvents: () => many,
  });
  await new Promise((r) => setTimeout(r, 20));
  const sampled = batches.splice(0).flat().filter((e) => e.type === "stylus" && e.phase === "move");
  assert.equal(sampled.length, 8);
  assert.equal(sampled[0].x, 0.1);
  assert.equal(sampled[sampled.length - 1].x, 0.8);

  input.dispose();
});

test("远程应用会话 Locate 提供的 windowId 透传到 mouseMove，且不同 windowId 同坐标 pointerup 不跳过 mouseMove", async () => {
  const { canvas, fire } = fakeCanvas();
  const batches: any[][] = [];
  let activeWindowId = 201;
  const input = new RemoteInput(
    canvas,
    () => true,
    (events) => batches.push(events),
    (cx, cy) => ({ x: cx / 100, y: cy / 100, stream: 1, windowId: activeWindowId }),
  );
  input.interactive = true;

  // 1) 同窗口原地点击：pointerdown 携带 windowId=201，pointerup 原地省略冗余 mouseMove
  fire("pointerdown", { pointerType: "mouse", pointerId: 1, button: 0, buttons: 1, clientX: 50, clientY: 50 });
  fire("pointerup", { pointerType: "mouse", pointerId: 1, button: 0, buttons: 0, clientX: 50, clientY: 50 });
  await Promise.resolve();
  assert.deepEqual(batches.splice(0).flat(), [
    { type: "mouseMove", x: 0.5, y: 0.5, stream: 1, windowId: 201 },
    { type: "mouseButton", button: "left", down: true },
    { type: "mouseButton", button: "left", down: false },
  ]);

  // 2) 若 windowId 在同一坐标处切换（槽位压缩后），pointerup 不应把不同 windowId 当成同位置跳过 mouseMove
  fire("pointerdown", { pointerType: "mouse", pointerId: 2, button: 0, buttons: 1, clientX: 50, clientY: 50 });
  await Promise.resolve();
  batches.length = 0;
  activeWindowId = 202;
  fire("pointerup", { pointerType: "mouse", pointerId: 2, button: 0, buttons: 0, clientX: 50, clientY: 50 });
  await Promise.resolve();
  assert.deepEqual(batches.splice(0).flat(), [
    { type: "mouseMove", x: 0.5, y: 0.5, stream: 1, windowId: 202 },
    { type: "mouseButton", button: "left", down: false },
  ]);

  input.dispose();
});
