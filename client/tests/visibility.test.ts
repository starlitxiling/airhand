import assert from "node:assert/strict";
import { test } from "node:test";
import { setImmediate } from "node:timers/promises";
import { watchVisibility, type VisibilityWindow } from "../src/lib/visibility.ts";

function page(hidden = false) {
  const doc = Object.assign(new EventTarget(), { hidden }) as Document & { hidden: boolean };
  return {
    doc,
    hide(value: boolean) {
      doc.hidden = value;
      doc.dispatchEvent(new Event("visibilitychange"));
    },
  };
}

test("网页和弹窗独立读取初值、隐藏和恢复，移除监听后不再通知", () => {
  const main = page(true);
  const popout = page();
  const values: boolean[] = [];
  const off = watchVisibility(main.doc, (v) => values.push(v));
  popout.hide(true);
  main.hide(true);
  main.hide(false);
  main.hide(true);
  off();
  main.hide(false);
  assert.deepEqual(values, [true, false, true]);
});

test("WebView 未发 visibilitychange 时仍能识别最小化；失焦和过期的查询不能暂停视频", async () => {
  const { doc, hide } = page();
  const values: boolean[] = [];
  const checks: ((value: boolean) => void)[] = [];
  let resize!: () => void;
  let focus!: () => void;
  let removed = 0;
  const native: VisibilityWindow = {
    isMinimized: () => new Promise((resolve) => checks.push(resolve)),
    async onResized(cb) {
      resize = cb;
      return () => {
        removed++;
      };
    },
    async onFocusChanged(cb) {
      focus = cb;
      return () => {
        removed++;
      };
    },
  };
  const off = watchVisibility(doc, (v) => values.push(v), Promise.resolve(native));
  await setImmediate();
  checks.shift()!(false);
  focus();
  checks.shift()!(false);
  await setImmediate();
  assert.deepEqual(values, [false]);

  resize();
  checks.shift()!(true);
  await setImmediate();
  assert.deepEqual(values, [false, true]);
  hide(true);
  resize();
  checks.pop()!(false);
  checks.pop()!(true); // 还原之前发出的查询最后返回
  await setImmediate();
  assert.deepEqual(values, [false, true], "网页也恢复后才算可见");
  hide(false);
  assert.deepEqual(values, [false, true, false]);
  off();
  checks.shift()!(true);
  await setImmediate();
  assert.equal(removed, 2);
  assert.deepEqual(values, [false, true, false]);
});
