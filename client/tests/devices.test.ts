// "我的设备"的列表操作
import assert from "node:assert/strict";
import { test } from "node:test";
import type { SavedDevice } from "../src/lib/api.ts";
import {
  ACTIVE_IDLE_THRESHOLD_MS,
  MAX_DEVICES,
  autoSaveDeviceMac,
  classifyDevicePresence,
  deviceTitle,
  forgetDevice,
  matchDevice,
  normalizeMac,
  patchDevice,
  relativeTime,
  remember,
  renameDevice,
  restoreDevice,
  setDeviceMac,
} from "../src/lib/devices.ts";

const q = { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true, codec: "h264" as const };
const seen = (code: string, name = `PC-${code}`) => ({ code, name, os: "Windows 11", resume: [1, 2, 3], quality: q });

test("连上就记下，最近的在前面，再连一次只是更新", () => {
  let list: SavedDevice[] = [];
  list = remember(list, seen("482913"), 1000);
  list = remember(list, seen("731205"), 2000);
  assert.deepEqual(
    list.map((d) => d.code),
    ["731205", "482913"],
  );
  list = remember(list, { ...seen("482913", "DESIGN-WS"), resume: null, quality: null }, 3000);
  assert.equal(list.length, 2);
  assert.equal(list[0].code, "482913");
  assert.equal(list[0].name, "DESIGN-WS");
  assert.equal(list[0].lastUsed, 3000);
  // 这次没有的（凭证、画质）沿用上次的
  assert.deepEqual(list[0].resume, [1, 2, 3]);
  assert.deepEqual(list[0].quality, q);
});

test("classifyDevicePresence: 区分 UAC/SAS、锁屏、使用中与空闲并安全回退", () => {
  assert.equal(classifyDevicePresence(null), null);
  assert.equal(classifyDevicePresence(undefined), null);
  assert.equal(
    classifyDevicePresence({ locked: false, uacPrompt: false, sasRequired: false }),
    null,
  );
  // UAC / SAS 优先级高于 locked
  assert.deepEqual(
    classifyDevicePresence({ locked: true, uacPrompt: true, sasRequired: false, localIdleMs: 500 }),
    { kind: "uac", tone: "amber" },
  );
  assert.deepEqual(
    classifyDevicePresence({ locked: false, uacPrompt: false, sasRequired: true, localIdleMs: 500 }),
    { kind: "uac", tone: "amber" },
  );
  // 已锁屏
  assert.deepEqual(
    classifyDevicePresence({ locked: true, uacPrompt: false, sasRequired: false, localIdleMs: 120_000 }),
    { kind: "locked", tone: "amber" },
  );
  // 使用中 (< 60s) 与空闲 (>= 60s)
  assert.deepEqual(
    classifyDevicePresence({
      locked: false,
      uacPrompt: false,
      sasRequired: false,
      localIdleMs: ACTIVE_IDLE_THRESHOLD_MS - 1,
    }),
    { kind: "active", tone: "green", idleMs: ACTIVE_IDLE_THRESHOLD_MS - 1 },
  );
  assert.deepEqual(
    classifyDevicePresence({
      locked: false,
      uacPrompt: false,
      sasRequired: false,
      localIdleMs: ACTIVE_IDLE_THRESHOLD_MS,
    }),
    { kind: "idle", tone: "muted", idleMs: ACTIVE_IDLE_THRESHOLD_MS },
  );
});

test("鼠标模式按设备记住：连上时记下、换了就更新，这次没说就沿用上次的", () => {
  let list: SavedDevice[] = remember([], seen("482913"), 1);
  assert.equal(list[0].mouse, null, "auto by default");
  list = remember(list, { ...seen("482913"), mouse: "game" }, 2);
  assert.equal(list[0].mouse, "game");
  list = remember(list, seen("482913"), 3);
  assert.equal(list[0].mouse, "game");
  list = patchDevice(list, "482913", { mouse: "desktop" });
  assert.equal(list[0].mouse, "desktop");
  // 没记下的设备不变
  assert.equal(patchDevice(list, "111111", { mouse: "game" }), list);
});

test("Ctrl / Command 互换只记在选中的设备，未设置保持 undefined，显式开/关重连保留", () => {
  let list = remember([], seen("482913"), 1);
  list = remember(list, seen("731205"), 2);
  assert.equal(list.find((d) => d.code === "731205")?.swapCtrlCommand, undefined);
  list = patchDevice(list, "482913", { swapCtrlCommand: true });
  list = remember(list, seen("482913"), 3);
  assert.deepEqual(list.map(d => [d.code, d.swapCtrlCommand]), [["482913", true], ["731205", undefined]]);
  list = remember(list, { ...seen("482913"), swapCtrlCommand: false }, 4);
  assert.equal(list[0].swapCtrlCommand, false);
  // 显式关闭后，下次未带该字段重连仍保留 false（不会被默认开启覆盖）
  list = remember(list, seen("482913"), 5);
  assert.equal(list[0].swapCtrlCommand, false);
});

test("反转滚轮、自动隐私屏与断开后自动锁屏按设备独立记住：未设置保持 undefined，显式开/关重连保留", () => {
  let list = remember([], seen("482913"), 1);
  list = remember(list, seen("731205"), 2);
  assert.equal(list.find((d) => d.code === "731205")?.invertScroll, undefined);
  assert.equal(list.find((d) => d.code === "731205")?.autoPrivacy, undefined);
  assert.equal(list.find((d) => d.code === "731205")?.lockOnDisconnect, undefined);
  assert.equal(list.find((d) => d.code === "731205")?.muteHostAudio, undefined);

  list = patchDevice(list, "482913", { invertScroll: false, autoPrivacy: true, lockOnDisconnect: true, muteHostAudio: true });
  list = remember(list, seen("482913"), 3);
  assert.deepEqual(
    list.map((d) => [d.code, d.invertScroll, d.autoPrivacy, d.lockOnDisconnect, d.muteHostAudio]),
    [
      ["482913", false, true, true, true],
      ["731205", undefined, undefined, undefined, undefined],
    ],
  );

  // 通过 remember 更新并显式关闭后，下次未带该字段重连仍保留显式值
  list = remember(list, { ...seen("482913"), invertScroll: true, autoPrivacy: false, lockOnDisconnect: false, muteHostAudio: false }, 4);
  assert.equal(list[0].invertScroll, true);
  assert.equal(list[0].autoPrivacy, false);
  assert.equal(list[0].lockOnDisconnect, false);
  assert.equal(list[0].muteHostAudio, false);
  list = remember(list, seen("482913"), 5);
  assert.equal(list[0].invertScroll, true);
  assert.equal(list[0].autoPrivacy, false);
  assert.equal(list[0].lockOnDisconnect, false);
  assert.equal(list[0].muteHostAudio, false);
});

test("WOL MAC 地址校验与规范化，以及按设备保存/重连保留/清除", () => {
  assert.equal(normalizeMac("aa:bb:cc:dd:ee:ff"), "AA:BB:CC:DD:EE:FF");
  assert.equal(normalizeMac("  01-23-45-67-89-ab  "), "01:23:45:67:89:AB");
  assert.equal(normalizeMac("aabb.ccdd.eeff"), "AA:BB:CC:DD:EE:FF");
  assert.equal(normalizeMac("001122334455"), "00:11:22:33:44:55");
  for (const bad of ["", "   ", "AA:BB:CC:DD:EE", "AA:BB:CC:DD:EE:GG", "AA:BB-CC:DD:EE:FF", "AABB.CCDD.EEFF1"]) {
    assert.equal(normalizeMac(bad), null, bad);
  }

  let list = remember([], seen("482913"), 1);
  list = remember(list, seen("731205"), 2);
  assert.equal(list.find((d) => d.code === "482913")?.mac, undefined);

  // 非法 MAC 拒绝修改
  const badRes = setDeviceMac(list, "482913", "not-a-mac");
  assert.equal(badRes.ok, false);
  assert.equal(badRes.list, list);

  // 合法 MAC 规范化并仅记在目标设备，重连后保留
  const okRes = setDeviceMac(list, "482913", "aa-bb-cc-dd-ee-ff");
  assert.equal(okRes.ok, true);
  list = remember(okRes.list, seen("482913"), 3);
  assert.equal(list.find((d) => d.code === "482913")?.mac, "AA:BB:CC:DD:EE:FF");
  assert.equal(list.find((d) => d.code === "731205")?.mac, undefined);

  // 空串或 undefined 清除 MAC 字段
  const cleared = setDeviceMac(list, "482913", "   ");
  assert.equal(cleared.ok, true);
  assert.equal("mac" in cleared.list.find((d) => d.code === "482913")!, false);
  // 未知设备返回 false
  assert.equal(setDeviceMac(list, "999999", "001122334455").ok, false);
});

test("hello 自动上报 MAC：未设置时自动保存，不覆盖用户手动配置，非法/空/多播值忽略", () => {
  let list = remember([], seen("482913"), 1);
  assert.equal(list[0].mac, undefined);

  // 非法、空串、全零、广播、多播均安全忽略且保持列表引用不变
  for (const bad of [undefined, "", "   ", "not-a-mac", "00:00:00:00:00:00", "FF:FF:FF:FF:FF:FF", "01:00:5E:00:00:01"]) {
    assert.equal(autoSaveDeviceMac(list, "482913", bad), list, String(bad));
  }

  // 未设置时自动规范化并保存
  list = autoSaveDeviceMac(list, "482913", "ec-1a-c3-5f-cf-6c");
  assert.equal(list[0].mac, "EC:1A:C3:5F:CF:6C");

  // 已有 MAC 时不再覆盖（保护用户手动配置）
  const manual = setDeviceMac(list, "482913", "AA:BB:CC:DD:EE:FF").list;
  const afterHello = autoSaveDeviceMac(manual, "482913", "10:22:33:44:55:66");
  assert.equal(afterHello, manual);
  assert.equal(afterHello[0].mac, "AA:BB:CC:DD:EE:FF");

  // 未知设备忽略
  assert.equal(autoSaveDeviceMac(manual, "999999", "10:22:33:44:55:66"), manual);
});

test("autoUnlock 偏好按设备独立保存并在重连后保留", () => {
  let list = remember([], seen("482913"), 1);
  assert.equal(list[0].autoUnlock, undefined);
  list = patchDevice(list, "482913", { autoUnlock: true });
  assert.equal(list[0].autoUnlock, true);
  // 重连未传 autoUnlock 时沿用已存值
  list = remember(list, seen("482913"), 2);
  assert.equal(list[0].autoUnlock, true);
  list = patchDevice(list, "482913", { autoUnlock: false });
  assert.equal(list[0].autoUnlock, false);
});

test("自己起的名字：重连后保留；改回对方的名字或清空就是不另起名字", () => {
  let list = remember([], seen("482913"), 1);
  list = renameDevice(list, "482913", "  书房  ");
  assert.equal(list[0].alias, "书房");
  assert.equal(deviceTitle(list[0]), "书房");
  list = remember(list, seen("482913", "NEW-NAME"), 2);
  assert.equal(list[0].alias, "书房");
  assert.equal(list[0].name, "NEW-NAME");
  assert.equal(renameDevice(list, "482913", "NEW-NAME")[0].alias, null);
  assert.equal(renameDevice(list, "482913", " ")[0].alias, null);
  // 没有名字时显示控制码
  assert.equal(deviceTitle({ ...list[0], alias: null, name: "" }), "482 913");
});

test("移除后撤销：回到原来的位置", () => {
  let list: SavedDevice[] = [];
  for (const [i, c] of ["111111", "222222", "333333"].entries()) list = remember(list, seen(c), i);
  const removed = list[1];
  list = forgetDevice(list, removed.code);
  assert.deepEqual(
    list.map((d) => d.code),
    ["333333", "111111"],
  );
  list = restoreDevice(list, removed);
  assert.deepEqual(
    list.map((d) => d.code),
    ["333333", "222222", "111111"],
  );
});

test(`最多 ${MAX_DEVICES} 台，最久没用的先去掉`, () => {
  let list: SavedDevice[] = [];
  for (let i = 0; i < MAX_DEVICES + 5; i++) list = remember(list, seen(String(100000 + i)), i);
  assert.equal(list.length, MAX_DEVICES);
  assert.equal(list[0].code, String(100000 + MAX_DEVICES + 4));
  assert.ok(!list.some((d) => d.code === "100000"));
});

test("搜索名字或控制码", () => {
  const d = renameDevice(remember([], seen("482913", "DESIGN-WS"), 1), "482913", "书房")[0];
  assert.ok(matchDevice(d, "书"));
  assert.ok(matchDevice(d, "design"));
  assert.ok(matchDevice(d, "482 9"));
  assert.ok(matchDevice(d, "  "));
  assert.ok(!matchDevice(d, "999"));
  assert.ok(!matchDevice(d, "mac"));
});

test("多久以前", () => {
  const now = Date.UTC(2026, 10, 8, 12);
  assert.equal(relativeTime(now - 5_000, now, "en"), "now");
  assert.equal(relativeTime(now - 5 * 60_000, now, "en"), "5 minutes ago");
  assert.equal(relativeTime(now - 26 * 3600_000, now, "en"), "yesterday");
  assert.equal(relativeTime(now - 3 * 86400_000, now, "zh-CN"), "3天前");
  assert.equal(relativeTime(0, now, "en"), "");
});
