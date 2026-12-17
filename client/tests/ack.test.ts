import assert from "node:assert/strict";
import { test } from "node:test";
import { ACK_INTERVAL_MS, AckCoalescer, ackMessage } from "../src/lib/ack.ts";
import { micMessage } from "../src/lib/media.ts";

test("二进制确认与 crates/airhand-link/src/console.rs 的 parse_ack 一致", () => {
  assert.deepEqual([...new Uint8Array(ackMessage(3, 298))], [1, 3, 0, 0, 0, 0x2a, 1, 0, 0, 0]);
  // 多屏：最后一个字节是第几路画面
  assert.deepEqual([...new Uint8Array(ackMessage(3, 298, 2))], [1, 3, 0, 0, 0, 0x2a, 1, 0, 0, 2]);
  // 18 字节扩展确认：附带客户端收到该帧的微秒时间戳（u64 LE，含超过 32 位的值）
  const tsUs = 5_000_000_123;
  const ext = ackMessage(3, 298, 2, tsUs);
  assert.equal(ext.byteLength, 18);
  const dv = new DataView(ext);
  assert.equal(dv.getUint8(0), 1);
  assert.equal(dv.getUint32(1, true), 3);
  assert.equal(dv.getUint32(5, true), 298);
  assert.equal(dv.getUint8(9), 2);
  assert.equal(dv.getBigUint64(10, true), BigInt(tsUs));
  // arrivedUs = 0 退回 10 字节兼容包
  assert.equal(ackMessage(3, 298, 0, 0).byteLength, 10);
});

test("麦克风的声音包与 crates/airhand-link/src/console.rs 的 parse_mic 一致", () => {
  assert.deepEqual([...new Uint8Array(micMessage(259, Uint8Array.of(9, 8, 7)))], [2, 3, 1, 0, 0, 9, 8, 7]);
});

/** 手动拨动的时钟 */
function fakeClock() {
  let now = 0;
  let timers: { at: number; fn: () => void; id: number }[] = [];
  let next = 1;
  return {
    clock: {
      now: () => now,
      setTimeout: (fn: () => void, ms: number) => {
        const id = next++;
        timers.push({ at: now + ms, fn, id });
        return id;
      },
      clearTimeout: (id: unknown) => {
        timers = timers.filter((t) => t.id !== id);
      },
    },
    advance(ms: number) {
      now += ms;
      const due = timers.filter((t) => t.at <= now);
      timers = timers.filter((t) => t.at > now);
      for (const t of due) t.fn();
    },
    pending: () => timers.length,
  };
}

test("确认：隔得够久就马上发，连着到的几帧只确认最后一帧", () => {
  const c = fakeClock();
  const sent: number[] = [];
  const acks = new AckCoalescer((s) => sent.push(s), c.clock);
  acks.push(1);
  assert.deepEqual(sent, [1]);
  // 紧跟着到的几帧：等到间隔满了只发最新的
  acks.push(2);
  acks.push(3);
  acks.push(4);
  assert.deepEqual(sent, [1]);
  c.advance(ACK_INTERVAL_MS);
  assert.deepEqual(sent, [1, 4]);
  // 帧率不高时（60 fps）每帧都马上确认
  for (let seq = 5; seq < 10; seq++) {
    c.advance(16);
    acks.push(seq);
  }
  assert.deepEqual(sent, [1, 4, 5, 6, 7, 8, 9]);
  assert.equal(c.pending(), 0);
});

test("确认：会话结束后不再发", () => {
  const c = fakeClock();
  const sent: number[] = [];
  const acks = new AckCoalescer((s) => sent.push(s), c.clock);
  acks.push(1);
  acks.push(2);
  acks.dispose();
  c.advance(100);
  assert.deepEqual(sent, [1]);
});

test("AckCoalescer 保留并传递最新帧的 arrivedUs 时间戳", () => {
  const c = fakeClock();
  const sent: [number, number][] = [];
  const acks = new AckCoalescer((seq, arrivedUs) => sent.push([seq, arrivedUs]), c.clock);
  acks.push(1, 123_456);
  assert.deepEqual(sent, [[1, 123_456]]);
  // 合并窗口内到达多帧：发出最新一帧及其 arrivedUs
  acks.push(2, 123_700);
  acks.push(3, 124_100);
  assert.deepEqual(sent, [[1, 123_456]]);
  c.advance(ACK_INTERVAL_MS);
  assert.deepEqual(sent, [
    [1, 123_456],
    [3, 124_100],
  ]);
  // 未显式传 arrivedUs 时使用 clock.now() * 1000
  c.advance(16);
  acks.push(4);
  assert.deepEqual(sent.at(-1), [4, Math.round((ACK_INTERVAL_MS + 16) * 1000)]);
});
