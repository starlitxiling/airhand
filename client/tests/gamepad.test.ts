import assert from "node:assert/strict";
import { test } from "node:test";
import { BUTTONS, changed, GamepadHub, padEvent, readPad, STICK_STEP, type GamepadTarget } from "../src/lib/gamepad.ts";
import type { InputEvent } from "../src/lib/api.ts";

/** 假的标准布局手柄：17 个按钮、4 个轴 */
function fakePad(index: number, id = `pad ${index}`) {
  const buttons = Array.from({ length: 17 }, () => ({ pressed: false, value: 0 }));
  const axes = [0, 0, 0, 0];
  const effects: { large: number; small: number }[] = [];
  const pad: any = {
    index, id, connected: true, mapping: "standard", buttons, axes,
    vibrationActuator: {
      playEffect: async (_type: string, p: any) => effects.push({ large: p.strongMagnitude, small: p.weakMagnitude }),
    },
    press(i: number, down = true) { buttons[i] = { pressed: down, value: down ? 1 : 0 }; },
    effects,
  };
  return pad;
}

/** 收手柄输入的假会话 */
function target() {
  const got: [InputEvent[], boolean][] = [];
  const t: GamepadTarget & { got: typeof got } = { got, gamepadInput: (e, urgent) => got.push([e, urgent]) };
  return t;
}

test("标准布局按 XInput 读：按钮的位、扳机 0-255、Y 轴反过来", () => {
  const p = fakePad(0);
  p.press(0); // A
  p.press(5); // RB
  p.press(12); // 上
  p.press(16); // 西瓜键
  p.buttons[6] = { pressed: false, value: 0.5 };
  p.buttons[7] = { pressed: true, value: 0 }; // 只报按下了：当作按到底
  p.axes.splice(0, 4, -1, -1, 1, 1);
  assert.deepEqual(readPad(p), {
    buttons: BUTTONS.a | BUTTONS.rightShoulder | BUTTONS.dpadUp | BUTTONS.guide,
    leftTrigger: 128,
    rightTrigger: 255,
    leftX: -32768,
    leftY: 32767, // 向上推（网页里是 -1）
    rightX: 32767,
    rightY: -32768,
  });
  // 少了按钮、轴的手柄（不是标准布局）：没有的当作没按、在正中间
  assert.deepEqual(readPad({ buttons: [{ pressed: true, value: 1 }], axes: [] }), {
    buttons: BUTTONS.a, leftTrigger: 0, rightTrigger: 0, leftX: 0, leftY: 0, rightX: 0, rightY: 0,
  });
});

test("变了才发：摇杆的小抖动不算，回到正中间算；是 0 的字段不写", () => {
  const rest = readPad(fakePad(0));
  assert.equal(changed(null, rest), true);
  assert.equal(changed(rest, { ...rest, leftX: STICK_STEP - 1 }), true, "离开正中间");
  const off = { ...rest, leftX: 1000 };
  assert.equal(changed(off, { ...off, leftX: 1000 + STICK_STEP - 1 }), false);
  assert.equal(changed(off, { ...off, leftX: 1000 + STICK_STEP }), true);
  assert.equal(changed(off, { ...off, leftTrigger: 1 }), true);
  assert.equal(changed(off, { ...off, buttons: BUTTONS.b }), true);
  assert.deepEqual(padEvent(2, { ...rest, buttons: BUTTONS.x, rightY: -5 }), { type: "gamepad", pad: 2, buttons: BUTTONS.x, rightY: -5 });
});

test("交给正在操作的会话：编号按接上的先后，变了才发，按钮马上发；拔掉了告诉对方；换了会话重新发完整的", () => {
  const pads: any[] = [fakePad(3), fakePad(0)];
  const hub = new GamepadHub({ getGamepads: () => pads });
  const a = target();
  hub.claim(a);
  // 一开始：空着的编号是"拔掉了"（对方可能还以为插着），接着的手柄发完整的状态
  assert.deepEqual(a.got[0], [[{ type: "gamepadRemoved", pad: 2 }, { type: "gamepadRemoved", pad: 3 }], true]);
  assert.deepEqual(a.got[1], [[{ type: "gamepad", pad: 0 }, { type: "gamepad", pad: 1 }], true]);
  assert.deepEqual(hub.pads.map((p) => [p.pad, p.name]), [[0, "pad 3"], [1, "pad 0"]]);
  hub.poll();
  assert.equal(a.got.length, 2, "没变不发");
  // 只动了摇杆：不急
  pads[0].axes[0] = 0.5;
  hub.poll();
  assert.deepEqual(a.got[2], [[{ type: "gamepad", pad: 0, leftX: 16384 }], false]);
  // 按钮：马上发
  pads[1].press(1);
  hub.poll();
  assert.deepEqual(a.got[3], [[{ type: "gamepad", pad: 1, buttons: BUTTONS.b }], true]);
  // 拔掉了：告诉对方；再接上一个，用空出来的编号
  pads.splice(0, 1);
  hub.poll();
  assert.deepEqual(a.got[4], [[{ type: "gamepadRemoved", pad: 0 }], true]);
  pads.push(fakePad(5));
  hub.poll();
  assert.deepEqual(a.got[5], [[{ type: "gamepad", pad: 0 }], true]);
  // 换了会话：新的先收到完整的；旧的不再收到
  const b = target();
  hub.claim(b);
  assert.deepEqual(b.got[0], [[{ type: "gamepadRemoved", pad: 2 }, { type: "gamepadRemoved", pad: 3 }], true]);
  assert.deepEqual(b.got[1], [[{ type: "gamepad", pad: 0 }, { type: "gamepad", pad: 1, buttons: BUTTONS.b }], true]);
  pads[0].press(0);
  hub.poll();
  assert.equal(a.got.length, 6);
  // 对方放回了原位：重新发
  hub.resync(b);
  hub.poll();
  assert.deepEqual(b.got.at(-1), [[{ type: "gamepad", pad: 0 }, { type: "gamepad", pad: 1, buttons: BUTTONS.a | BUTTONS.b }], true]);
  // 不再收手柄：先让对方把按着的放回原位（第 0 个本来就在原位，不用说），之后不再收
  hub.release(b);
  assert.deepEqual(b.got.at(-1), [[{ type: "gamepad", pad: 1 }], true]);
  pads[0].press(2);
  hub.poll();
  assert.equal(b.got.length, 5, "放开之后不再收");
  hub.claim(a);
  hub.release(a);
  assert.deepEqual(a.got.at(-1), [[{ type: "gamepad", pad: 1 }], true], "按着的放回原位");
});

test("震动：只认正在操作的会话的；震着时定时重新放；换了会话、拔掉时停下", () => {
  const pad = fakePad(0);
  const hub = new GamepadHub({ getGamepads: () => [pad] });
  const a = target();
  const b = target();
  hub.claim(a);
  hub.rumble(b, 0, 255, 0);
  assert.deepEqual(pad.effects, [], "不是在操作的会话");
  hub.rumble(a, 0, 255, 51);
  assert.deepEqual(pad.effects, [{ large: 1, small: 0.2 }]);
  hub.rumble(a, 0, 0, 0);
  assert.deepEqual(pad.effects.at(-1), { large: 0, small: 0 });
  hub.rumble(a, 0, 128, 0);
  hub.claim(b);
  assert.deepEqual(pad.effects.at(-1), { large: 0, small: 0 }, "换了会话：停下");
  hub.release(b);
});
