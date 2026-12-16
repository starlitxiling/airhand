import assert from "node:assert/strict";
import { test } from "node:test";
import {
  decideStreamCanvasReplacement,
  findAdjacentDisplay,
  hitTest,
  layoutTiles,
  placeDisplays,
  shouldEnableEdgeSwitch,
} from "../src/lib/screens.ts";

const d = (x: number, y: number, width: number, height: number) => ({ x, y, width, height });

test("显示器按对方桌面上的位置摆，原点挪到左上角；位置对不上（重叠）时排成一排", () => {
  // 副屏在主屏左边、往下错开一点（桌面坐标可以是负的）
  assert.deepEqual(placeDisplays([d(0, 0, 1920, 1080), d(-1280, 200, 1280, 1024)]), [
    { x: 1280, y: 0, w: 1920, h: 1080 },
    { x: 0, y: 200, w: 1280, h: 1024 },
  ]);
  // 上下摆的
  assert.deepEqual(placeDisplays([d(0, 0, 2560, 1440), d(320, -1080, 1920, 1080)]), [
    { x: 0, y: 1080, w: 2560, h: 1440 },
    { x: 320, y: 0, w: 1920, h: 1080 },
  ]);
  // 重叠（例如对方报的坐标和大小不是一种单位）：从左到右一排
  assert.deepEqual(placeDisplays([d(0, 0, 2880, 1800), d(1440, 0, 1920, 1080)]), [
    { x: 0, y: 0, w: 2880, h: 1800 },
    { x: 2880, y: 0, w: 1920, h: 1080 },
  ]);
});

test("摆好的几块整体等比缩放进显示区域，边对齐到整数设备像素、相邻的正好接上", () => {
  const placed = placeDisplays([d(0, 0, 1920, 1080), d(1920, 0, 1920, 1080), d(3840, 0, 1920, 1080)]);
  const { tiles, w, h, scale } = layoutTiles(placed, { w: 2000, h: 1000 });
  assert.equal(scale, 2000 / 5760);
  assert.equal(w, 2000);
  assert.equal(h, Math.round(1080 * scale));
  // 每一块的右边就是下一块的左边：不留缝、不重叠
  assert.equal(tiles[0].x + tiles[0].w, tiles[1].x);
  assert.equal(tiles[1].x + tiles[1].w, tiles[2].x);
  assert.equal(tiles[2].x + tiles[2].w, w);
  for (const t of tiles) assert.ok(Number.isInteger(t.x) && Number.isInteger(t.w));
  // 原始大小：对方的一个像素一个设备像素
  const native = layoutTiles(placed, null);
  assert.deepEqual([native.w, native.h, native.scale], [5760, 1080, 1]);
  assert.deepEqual(native.tiles[1], { x: 1920, y: 0, w: 1920, h: 1080 });
  assert.deepEqual(layoutTiles([], { w: 10, h: 10 }).tiles, []);
});

test("指针落在哪一路画面上：里面就是它，缝里、外面时找最近的一块，坐标夹在 0..1", () => {
  const rects = [
    { left: 0, top: 0, width: 100, height: 100 },
    { left: 100, top: 50, width: 50, height: 50 },
  ];
  assert.deepEqual(hitTest(rects, 50, 50), { index: 0, x: 0.5, y: 0.5 });
  assert.deepEqual(hitTest(rects, 125, 75), { index: 1, x: 0.5, y: 0.5 });
  // 第二块上面的空白：离第二块的上边最近
  assert.deepEqual(hitTest(rects, 145, 10), { index: 1, x: 0.9, y: 0 });
  // 外面：最近的那一块的边上
  assert.deepEqual(hitTest(rects, -20, 120), { index: 0, x: 0, y: 1 });
  assert.equal(hitTest([], 0, 0), null);
});

test("layoutTiles fitHeight 模式：铺满容器高度并保留相邻拼接，不留上下黑边", () => {
  const wide = placeDisplays([d(0, 0, 1920, 1080), d(1920, 0, 1920, 1080)]);
  const fit = layoutTiles(wide, { w: 1920, h: 1080 }, "fit");
  assert.equal(fit.w, 1920);
  assert.equal(fit.h, 540);
  assert.equal(fit.scale, 0.5);

  const fitH = layoutTiles(wide, { w: 1920, h: 1080 }, "fitHeight");
  assert.equal(fitH.scale, 1);
  assert.equal(fitH.h, 1080);
  assert.equal(fitH.w, 3840);
  assert.equal(fitH.tiles[0].x + fitH.tiles[0].w, fitH.tiles[1].x);

  // 竖排双屏：fit 已经铺满高度，fitHeight 保持一致
  const tall = placeDisplays([d(0, 0, 1920, 1080), d(0, 1080, 1920, 1080)]);
  const tallFit = layoutTiles(tall, { w: 1920, h: 1080 }, "fit");
  const tallFitH = layoutTiles(tall, { w: 1920, h: 1080 }, "fitHeight");
  assert.deepEqual(tallFitH, tallFit);
});

test("findAdjacentDisplay：支持左右、上下、带间距选最近邻，无重叠或外边界返回 null", () => {
  const row = [
    { index: 0, x: 0, y: 0, width: 1920, height: 1080 },
    { index: 1, x: 2000, y: 100, width: 1920, height: 1080 },
    { index: 2, x: 4000, y: 0, width: 1920, height: 1080 },
  ];
  assert.equal(findAdjacentDisplay(row, 0, "right"), 1, "同侧有多个显示器时选间距最近的");
  assert.equal(findAdjacentDisplay(row, 0, "left"), null);
  assert.equal(findAdjacentDisplay(row, 1, "left"), 0);
  assert.equal(findAdjacentDisplay(row, 1, "right"), 2);
  assert.equal(findAdjacentDisplay(row, 2, "right"), null);
  assert.equal(findAdjacentDisplay(row, 1, "top"), null);
  assert.equal(findAdjacentDisplay(row, 1, "bottom"), null);

  // 上下排列（包含负坐标）
  const stacked = [
    { index: 0, x: 0, y: 0, width: 2560, height: 1440 },
    { index: 1, x: 320, y: -1080, width: 1920, height: 1080 },
  ];
  assert.equal(findAdjacentDisplay(stacked, 0, "top"), 1);
  assert.equal(findAdjacentDisplay(stacked, 0, "bottom"), null);
  assert.equal(findAdjacentDisplay(stacked, 1, "bottom"), 0);
  assert.equal(findAdjacentDisplay(stacked, 1, "top"), null);
  assert.equal(findAdjacentDisplay(stacked, 1, "left"), null);

  // 仅对角接触（投影重叠为 0）不算相邻
  const diagonal = [
    { index: 0, x: 0, y: 0, width: 1920, height: 1080 },
    { index: 1, x: 1920, y: 1080, width: 1920, height: 1080 },
  ];
  assert.equal(findAdjacentDisplay(diagonal, 0, "right"), null);
  assert.equal(findAdjacentDisplay(diagonal, 0, "bottom"), null);

  // 单屏或不存在的序号
  assert.equal(findAdjacentDisplay([row[0]], 0, "right"), null);
  assert.equal(findAdjacentDisplay(row, 99, "right"), null);
});

test("decideStreamCanvasReplacement preserves untouched streams, replaces on display switch, and requests targeted keyframe on static popout/return", () => {
  // Initial bind of existing stream 0 canvas -> display 0: keep canvas, no keyframe needed.
  assert.deepEqual(decideStreamCanvasReplacement(true, undefined, 0, false, false), {
    replace: false,
    requestTargetedKeyframe: false,
  });
  // Adding secondary stream 1 (no canvas yet): create canvas, host starts stream 1 with keyframe.
  assert.deepEqual(decideStreamCanvasReplacement(false, undefined, 1, false, false), {
    replace: true,
    requestTargetedKeyframe: false,
  });
  // Stream 0 kept on display 0 while display 1 is added or removed: preserve canvas.
  assert.deepEqual(decideStreamCanvasReplacement(true, 0, 0, false, false), {
    replace: false,
    requestTargetedKeyframe: false,
  });
  // Switching stream 0 from display 0 -> display 1: replace canvas (no stale frame), host reconfigures pipeline.
  assert.deepEqual(decideStreamCanvasReplacement(true, 0, 1, false, false), {
    replace: true,
    requestTargetedKeyframe: false,
  });
  // Moving static secondary display B (stream 1) to a popout window or back home (same display 1, homeChanged=true):
  // replace canvas AND request a targeted keyframe on stream 1 so static display B paints immediately.
  assert.deepEqual(decideStreamCanvasReplacement(true, 1, 1, true, false), {
    replace: true,
    requestTargetedKeyframe: true,
  });
  // Forced replacement on same display (e.g. decoder recovery): also requests targeted keyframe.
  assert.deepEqual(decideStreamCanvasReplacement(true, 1, 1, false, true), {
    replace: true,
    requestTargetedKeyframe: true,
  });
  // Replacing a canvas when host's last-reported shown[i] already equals nextDisplay (e.g. index shift
  // or host already switched to display 1): MUST request targeted keyframe so static screen paints.
  assert.deepEqual(decideStreamCanvasReplacement(true, 0, 1, false, false, true), {
    replace: true,
    requestTargetedKeyframe: true,
  });
});

test("shouldEnableEdgeSwitch is disabled in iPad display mode to prevent Pencil/trackpad edge hijacks", () => {
  const base = {
    ipadMode: false,
    showingAll: false,
    displayCount: 2,
    edgeSwitchPref: true,
    live: true,
    gameMode: false,
    pointerLocked: false,
  };
  assert.equal(shouldEnableEdgeSwitch(base), true);
  assert.equal(shouldEnableEdgeSwitch({ ...base, ipadMode: true }), false);
  assert.equal(shouldEnableEdgeSwitch({ ...base, showingAll: true }), false);
  assert.equal(shouldEnableEdgeSwitch({ ...base, displayCount: 1 }), false);
  assert.equal(shouldEnableEdgeSwitch({ ...base, edgeSwitchPref: false }), false);
  assert.equal(shouldEnableEdgeSwitch({ ...base, live: false }), false);
  assert.equal(shouldEnableEdgeSwitch({ ...base, gameMode: true }), false);
  assert.equal(shouldEnableEdgeSwitch({ ...base, pointerLocked: true }), false);
});
