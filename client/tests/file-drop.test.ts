// 桌面版原生文件拖放门控与路径过滤（src/lib/file-drop.ts）
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  canAcceptFileDrop,
  filterDropPaths,
  handleDragDropPayload,
} from "../src/lib/file-drop.ts";

test("filterDropPaths: 去空白、剔除空项并保持顺序去重", () => {
  assert.deepEqual(
    filterDropPaths(["  /tmp/a.txt ", "", "   ", "/tmp/b.png", "/tmp/a.txt"]),
    ["/tmp/a.txt", "/tmp/b.png"],
  );
});

test("canAcceptFileDrop: 仅活跃桌面会话接收，单应用窗口与非 live 会话一律拒绝", () => {
  assert.equal(canAcceptFileDrop({ application: false, state: "live" }), true);
  assert.equal(canAcceptFileDrop({ state: "live" }, ["/tmp/file.zip"]), true);
  assert.equal(canAcceptFileDrop({ state: "live" }, ["", "  "]), false);
  // 单应用窗口不支持 OfferFiles，禁止激活拖放遮罩或提交传输
  assert.equal(canAcceptFileDrop({ application: true, state: "live" }), false);
  assert.equal(canAcceptFileDrop({ application: true, state: "live" }, ["/tmp/a.txt"]), false);
  // 连接中、重连中、已关闭均不可接收
  assert.equal(canAcceptFileDrop({ application: false, state: "connecting" }), false);
  assert.equal(canAcceptFileDrop({ application: false, state: "reconnecting" }), false);
  assert.equal(canAcceptFileDrop({ application: false, state: "closed" }), false);
  assert.equal(canAcceptFileDrop(null), false);
});

test("handleDragDropPayload: enter/over/leave/drop 状态转换与门控保护", () => {
  let allowed = true;
  const hovers: boolean[] = [];
  const drops: string[][] = [];
  const opts = {
    canDrop: () => allowed,
    onHover: (h: boolean) => hovers.push(h),
    onDrop: (paths: string[]) => drops.push(paths),
  };

  handleDragDropPayload({ type: "enter", paths: ["/tmp/a.txt", "/tmp/a.txt"] }, opts);
  assert.equal(hovers.at(-1), true);

  handleDragDropPayload({ type: "drop", paths: [" /tmp/a.txt ", "", "/tmp/b.txt"] }, opts);
  assert.equal(hovers.at(-1), false);
  assert.deepEqual(drops, [["/tmp/a.txt", "/tmp/b.txt"]]);

  // 切到单应用或断开后，over / enter / drop 全部被拦截
  allowed = false;
  handleDragDropPayload({ type: "enter", paths: ["/tmp/c.txt"] }, opts);
  assert.equal(hovers.at(-1), false);
  handleDragDropPayload({ type: "over" }, opts);
  assert.equal(hovers.at(-1), false);
  handleDragDropPayload({ type: "drop", paths: ["/tmp/c.txt"] }, opts);
  assert.equal(drops.length, 1);
  assert.equal(hovers.at(-1), false);

  handleDragDropPayload({ type: "leave" }, opts);
  assert.equal(hovers.at(-1), false);
});
