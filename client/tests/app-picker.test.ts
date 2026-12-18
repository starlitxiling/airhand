import assert from "node:assert/strict";
import { test } from "node:test";
import {
  clampSelectedIndex,
  filterWindows,
  moveSelectedIndex,
  parseWindowTitle,
  resolvePickerView,
  shouldShowInactiveChip,
} from "../src/lib/app-picker.ts";

test("resolvePickerView: locked/loading/empty 绝不进入 list 视图（避免渲染搜索栏和底部开关）", () => {
  assert.equal(resolvePickerView("locked", 7, 0), "locked");
  assert.equal(resolvePickerView("locked", 7, 3), "locked");
  assert.equal(resolvePickerView("locked", null, 0), "locked");
  assert.equal(resolvePickerView(null, 7, 0), "loading");
  assert.equal(resolvePickerView("choose", null, 2), "loading");
  assert.equal(resolvePickerView("choose", 7, 0), "empty");
  assert.equal(resolvePickerView("closed", 7, 0), "empty");
  assert.equal(resolvePickerView("failed", 7, 0), "empty");
  assert.equal(resolvePickerView("choose", 7, 1), "list");
  assert.equal(resolvePickerView("closed", 7, 2), "list");
  assert.equal(resolvePickerView("failed", 7, 1), "list");
});

test("parseWindowTitle: 正确拆分 macOS Em-dash、Windows Hyphen 与单段标题并生成稳定徽标", () => {
  const mac = parseWindowTitle("Safari — Apple — News");
  assert.equal(mac.primary, "Safari");
  assert.equal(mac.secondary, "Apple — News");
  assert.equal(mac.monogram, "S");

  const win = parseWindowTitle("session.ts - airhand - Visual Studio Code");
  assert.equal(win.primary, "Visual Studio Code");
  assert.equal(win.secondary, "session.ts - airhand");
  assert.equal(win.monogram, "V");

  const winEnDash = parseWindowTitle("Settings – Microsoft Edge");
  assert.equal(winEnDash.primary, "Microsoft Edge");
  assert.equal(winEnDash.secondary, "Settings");
  assert.equal(winEnDash.monogram, "M");

  const single = parseWindowTitle("微信");
  assert.equal(single.primary, "微信");
  assert.equal(single.secondary, null);
  assert.equal(single.monogram, "微");

  // 同一应用的不同窗口应获得相同色调
  const safari2 = parseWindowTitle("Safari — GitHub");
  assert.equal(safari2.hue, mac.hue);

  const empty = parseWindowTitle("   ");
  assert.equal(empty.primary, "Window");
  assert.equal(empty.secondary, null);
  assert.equal(empty.monogram, "W");
});

test("filterWindows 与键盘索引导航（ArrowUp/ArrowDown/Enter）在空列表和筛选后保持安全边界", () => {
  const list = [
    { id: 1, title: "微信" },
    { id: 2, title: "Safari — Apple" },
    { id: 3, title: "Cursor — session.ts" },
  ];

  assert.equal(filterWindows(list, "").length, 3);
  assert.equal(filterWindows(list, "  SAFARI ").map((w) => w.id).join(","), "2");
  assert.equal(filterWindows(list, "not-found").length, 0);

  assert.equal(clampSelectedIndex(0, 0), -1);
  assert.equal(clampSelectedIndex(5, 2), 1);
  assert.equal(clampSelectedIndex(-2, 2), 0);

  assert.equal(moveSelectedIndex(0, 1, 3), 1);
  assert.equal(moveSelectedIndex(2, 1, 3), 0);
  assert.equal(moveSelectedIndex(0, -1, 3), 2);
  assert.equal(moveSelectedIndex(-1, 1, 3), 0);
  assert.equal(moveSelectedIndex(0, 1, 0), -1);
});

test("shouldShowInactiveChip: 同窗口本次 inactive 可收起，换窗口或回到 active 后自动重置", () => {
  assert.equal(shouldShowInactiveChip("active", 10, null), false);
  assert.equal(shouldShowInactiveChip("minimized", 10, null), false);
  assert.equal(shouldShowInactiveChip("inactive", 10, null), true);
  // 用户点 × 收起窗口 10 的当前 inactive 提示
  assert.equal(shouldShowInactiveChip("inactive", 10, 10), false);
  // 切换到窗口 20 立即重新显示
  assert.equal(shouldShowInactiveChip("inactive", 20, 10), true);
  // 经过 active 后重置 dismissedWindowId 为 null，再次 inactive 时重新显示
  assert.equal(shouldShowInactiveChip("inactive", 10, null), true);
});
