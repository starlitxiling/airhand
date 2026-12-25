// 控制台和控制端服务之间的连接（console.ts）和它的 Worker（console-worker.ts）：用假的 Worker / WebSocket 跑真的代码。
import assert from "node:assert/strict";
import { test } from "node:test";
import fs from "node:fs";
import vm from "node:vm";
import { stripTypeScriptTypes } from "node:module";
import { ACK_INTERVAL_MS, AckCoalescer, ackMessage } from "../src/lib/ack.ts";
import { AvSync } from "../src/lib/avsync.ts";
import { validControlCode } from "../src/lib/devices.ts";
import * as media from "../src/lib/media.ts";

/** 去掉 import / export 和类型，放进沙箱里跑 */
function load(file: string, sandbox: object, exports: string[]) {
  const source = fs.readFileSync(new URL(`../src/lib/${file}`, import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  // 沙箱跑的是脚本不是模块，没有 import.meta（这里当成发布构建）
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "").replace(/import\.meta\.env\.DEV/g, "false")
    + exports.map((e) => `\nglobalThis.${e} = ${e};`).join("");
  vm.runInNewContext(js, sandbox);
}

/** 沙箱里建的对象原型不同，按 JSON 比较 */
const plain = (v: unknown) => JSON.parse(JSON.stringify(v));
const tick = () => new Promise((r) => setTimeout(r, 0));

function linkHarness() {
  const posted: any[] = [];
  let worker: any;
  const sandbox: any = {
    console, JSON, performance, setTimeout, clearTimeout, validControlCode,
    setInterval: () => 0, clearInterval,
    ConsoleWorker: class {
      onmessage: ((e: { data: unknown }) => void) | null = null;
      constructor() { worker = this; }
      postMessage(m: any) { posted.push(m); }
      terminate() { posted.push({ t: "terminated" }); }
    },
  };
  load("console.ts", sandbox, ["ConsoleLink", "LOST"]);
  const link = new sandbox.ConsoleLink(async () => "ws://127.0.0.1:1/token");
  const fromWorker = (m: unknown) => worker.onmessage({ data: m });
  const text = (m: unknown) => fromWorker({ t: "text", text: JSON.stringify(m) });
  const sent = () => posted.filter((m) => m.t === "send").map((m) => JSON.parse(m.text));
  return { link, posted, fromWorker, text, sent, LOST: sandbox.LOST };
}

const settings = { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true, codec: "h264" };
const opts = { resume: null, hostKey: "ab".repeat(32), pairing: "482913", settings, audio: true };

test("设备列表：只订阅本服务器的有效凭证，快照替换且不唤醒等重连的会话", async () => {
  const h = linkHarness();
  await tick();
  h.fromWorker({ t: "open" });
  h.text({ type: "server", state: { state: "connected" } });
  h.link.onHostOnline(() => assert.fail("列表变化不能触发重连"));
  const server = "a:4433";
  const resume = Array(16).fill(7);
  const device = { server, code: "123456", resume };
  const saved = [
    { ...device, server: "b:4433", resume: Array(16).fill(8) },
    device,
    { code: "234567", resume }, // 桌面/网页版未存 server 字段的设备默认归属当前主服务器
    device,
    { ...device, code: "012345" },
    { ...device, code: "345678", resume: [1] },
    { ...device, code: "456789", resume: Array(16).fill(256) },
    { ...device, code: "567890", resume: null },
  ];
  let current: any[] = [];
  const update = (p: Map<string, boolean>) => { current = plain([...p]); };
  const watch = async () => {
    const stop = h.link.watchDevices(server, saved, update);
    const verify = h.sent().at(-1);
    assert.equal(verify.cmd, "appInfo");
    h.text({ type: "reply", id: verify.id, ok: { server } });
    await tick();
    const request = h.sent().at(-1);
    assert.equal(request.cmd, "watchDevices");
    assert.deepEqual(request.devices, [{ code: 123456, resume }, { code: 234567, resume }]);
    return { generation: request.generation, stop };
  };
  const push = (generation: number, online: number[], offline: number[]) =>
    h.text({ type: "devicePresence", generation, online, offline });
  const first = await watch();
  push(first.generation, [123456, 999999], [234567]);
  assert.deepEqual(current, [["123456", true], ["234567", false]]);
  push(first.generation, [], [123456]);
  assert.deepEqual(current, [["123456", false]]);
  push(first.generation, [], []);
  assert.deepEqual(current, []);
  first.stop();
  assert.deepEqual(h.sent().at(-1).devices, []);
  const second = await watch();
  assert.notEqual(first.generation, second.generation);
  push(first.generation, [123456], []);
  assert.deepEqual(current, []);
  push(second.generation, [123456], []);
  assert.deepEqual(current, [["123456", true]]);
  // 本地 WebSocket 还在，但中转掉线了。
  h.text({ type: "server", state: { state: "disconnected", reason: { kind: "serverLost" } } });
  assert.deepEqual(h.sent().at(-1).devices, []);
  push(second.generation, [123456], []);
  assert.deepEqual(current, []);
  h.text({ type: "server", state: { state: "connected" } });
  const info = h.sent().at(-1);
  h.text({ type: "reply", id: info.id, ok: { server } });
  await tick();
  const resumed = h.sent().at(-1);
  assert.notEqual(resumed.generation, second.generation);
  push(resumed.generation, [], [123456]);
  assert.deepEqual(current, [["123456", false]]);
  second.stop();
  h.link.dispose();
});

test("主服务器更换：核对当前 WebSocket 的地址，断线清空，重连不接受旧快照", async () => {
  const h = linkHarness();
  await tick();
  const connected = () => {
    h.fromWorker({ t: "open" });
    h.text({ type: "server", state: { state: "connected" } });
  };
  const a = { server: "a:4433", code: "123456", resume: Array(16).fill(1) };
  const b = { server: "b:4433", code: "123456", resume: Array(16).fill(2) };
  let current: any[] = [];
  const update = (p: Map<string, boolean>) => { current = plain([...p]); };
  connected();
  const stopA = h.link.watchDevices(a.server, [a, b], update);
  const pending = h.sent().at(-1);
  stopA();
  const stopB = h.link.watchDevices(b.server, [a, b], update);
  const verify = h.sent().at(-1);
  h.text({ type: "reply", id: pending.id, ok: { server: a.server } });
  h.text({ type: "reply", id: verify.id, ok: { server: a.server } });
  await tick();
  assert.equal(h.sent().some((m) => m.cmd === "watchDevices"), false);
  const reconnect = async () => {
    h.fromWorker({ t: "closed" });
    assert.deepEqual(current, []);
    connected();
    const info = h.sent().at(-1);
    assert.equal(info.cmd, "appInfo");
    h.text({ type: "reply", id: info.id, ok: { server: b.server } });
    await tick();
    const watch = h.sent().at(-1);
    assert.deepEqual(watch.devices, [{ code: 123456, resume: b.resume }]);
    return watch.generation;
  };
  const generation = await reconnect();
  const event = { type: "devicePresence", generation, online: [123456], offline: [] };
  h.text(event);
  assert.deepEqual(current, [["123456", true]]);
  assert.notEqual(await reconnect(), generation);
  h.text(event);
  assert.deepEqual(current, []);
  stopB();
  h.link.dispose();
});

test("连接：先把 ch 绑到画面上再发 connect，回复之后告诉 Worker sid；事件按 ch 交给会话，结束时解绑", async () => {
  const h = linkHarness();
  await tick();
  assert.deepEqual(plain(h.posted), [{ t: "open", url: "ws://127.0.0.1:1/token" }]);
  h.fromWorker({ t: "open" });

  const out: any[] = [];
  const canvas = { transferControlToOffscreen: () => ({ offscreen: true }) };
  const view = h.link.view(canvas, {
    size: (stream: number, w: number, hh: number) => out.push(["size", stream, w, hh]),
    cursor: () => {}, undecodable: () => {}, recovered: () => {}, stats: () => {},
  });
  assert.deepEqual(plain(h.posted.at(-1)), { t: "view", id: view.id, canvas: { offscreen: true } });
  h.fromWorker({ t: "size", id: view.id, stream: 0, w: 1920, h: 1080 });
  assert.deepEqual(out, [["size", 0, 1920, 1080]]);
  view.setLayout(0, { w: 1600, h: 900 }, "low");
  assert.deepEqual(plain(h.posted.at(-1)), { t: "layout", id: view.id, stream: 0, area: { w: 1600, h: 900 }, enhance: "low" });
  // 多屏：另一路画面的 canvas 也交给 Worker
  view.addCanvas(1, { transferControlToOffscreen: () => ({ second: true }) });
  assert.deepEqual(plain(h.posted.at(-1)), { t: "canvas", id: view.id, stream: 1, canvas: { second: true } });
  view.setLayout(1, null, "off");
  assert.deepEqual(plain(h.posted.at(-1)), { t: "layout", id: view.id, stream: 1, area: null, enhance: "off" });

  const events: any[] = [];
  const connected = h.link.connect("123456", opts, view, (ev: any) => events.push(ev), true);
  const bind = h.posted.findIndex((m) => m.t === "bind");
  const send = h.posted.findIndex((m) => m.t === "send");
  assert.ok(bind >= 0 && bind < send, "先绑定，会话的第一批数据可能比回复先到");
  const call = h.sent()[0];
  // connect 命令：ConnectOptions 的字段原样带上，加上控制码、ch、剪贴板开关
  assert.deepEqual(call, { id: call.id, cmd: "connect", ...opts, code: "123456", ch: h.posted[bind].ch, clipboard: true });
  const ch = call.ch;

  // 回复之前就到的事件
  h.text({ type: "event", ch, event: { type: "clipboard", text: "hi" } });
  h.text({ type: "reply", id: call.id, ok: { sid: 5 } });
  assert.equal((await connected).sid, 5);
  assert.deepEqual(plain(h.posted.at(-1)), { t: "sid", ch, sid: 5 });
  // 别的 ch 的事件不给它
  h.text({ type: "event", ch: ch + 1, event: { type: "clipboard", text: "hi" } });
  assert.deepEqual(events.map((e) => e.type), ["clipboard"]);

  // 高频的不带 id；其它的等回复
  void h.link.command({ cmd: "input", sid: 5, events: [{ type: "releaseAll" }] });
  assert.deepEqual(h.sent().at(-1), { cmd: "input", sid: 5, events: [{ type: "releaseAll" }] });
  const keyframe = h.link.command({ cmd: "keyframe", sid: 5 });
  const k = h.sent().at(-1);
  assert.equal(k.cmd, "keyframe");
  h.text({ type: "reply", id: k.id, err: { kind: "noSession" } });
  await assert.rejects(keyframe, (e: any) => e.kind === "noSession");

  h.text({ type: "event", ch, event: { type: "closed", reason: { kind: "hostEnded" }, retry: false } });
  assert.equal(events.at(-1).type, "closed");
  assert.deepEqual(plain(h.posted.at(-1)), { t: "unbind", ch });
  // 结束之后的事件不再给它
  h.text({ type: "event", ch, event: { type: "clipboard", text: "hi" } });
  assert.equal(events.length, 2);
});

test("断开会话时解绑；与控制端服务的连接断了：等着的命令失败，会话收到可以重试的 closed，然后重连", async () => {
  const h = linkHarness();
  await tick();
  h.fromWorker({ t: "open" });
  const statuses: any[] = [];
  h.link.onServerStatus((s: any) => statuses.push(s));
  h.text({ type: "server", state: { state: "connected" } });
  const view = h.link.view({ transferControlToOffscreen: () => ({}) }, {});

  const a: any[] = [];
  const first = h.link.connect("111111", opts, view, (ev: any) => a.push(ev), false);
  h.text({ type: "reply", id: h.sent()[0].id, ok: { sid: 1 } });
  await first;
  void h.link.command({ cmd: "disconnect", sid: 1 });
  assert.deepEqual(plain(h.posted.at(-2)), { t: "unbind", ch: h.sent()[0].ch });

  const b: any[] = [];
  const live = h.link.connect("222222", opts, view, (ev: any) => b.push(ev), false);
  h.text({ type: "reply", id: h.sent().at(-1).id, ok: { sid: 2 } });
  await live;
  const pending = h.link.connect("333333", opts, view, () => assert.fail("还没连上的会话由 connect 失败告诉它"), false);

  const opened = h.posted.filter((m) => m.t === "open").length;
  h.fromWorker({ t: "closed" });
  await assert.rejects(pending, (e: any) => e === h.LOST);
  assert.deepEqual(plain(b), [{ type: "closed", reason: { kind: "consoleLost" }, retry: true }]);
  assert.deepEqual(plain(statuses.at(-1)), { state: "disconnected", reason: { kind: "consoleLost" } });
  // 没连上时命令直接失败
  await assert.rejects(h.link.command({ cmd: "input", sid: 2, events: [] }), (e: any) => e === h.LOST);
  await new Promise((r) => setTimeout(r, 600));
  assert.equal(h.posted.filter((m) => m.t === "open").length, opened + 1, "过一会儿重连");
});

function workerHarness() {
  const posted: { m: any; transfer: unknown[] }[] = [];
  const sockets: any[] = [];
  const players: any[] = [];
  const mics: any[] = [];
  const self: any = { postMessage: (m: any, o: { transfer: unknown[] }) => posted.push({ m, transfer: o.transfer }) };
  class FakeSocket {
    static OPEN = 1;
    readyState = 0;
    bufferedAmount = 0;
    sent: unknown[] = [];
    closed: unknown[] | null = null;
    binaryType = "";
    url: string;
    onopen: () => void = () => {};
    onmessage: (e: { data: unknown }) => void = () => {};
    onclose: () => void = () => {};
    constructor(url: string) { this.url = url; sockets.push(this); }
    send(d: unknown) { this.sent.push(d); }
    close(code?: number, reason?: string) {
      if (code !== undefined && code !== 1000 && (code < 3000 || code > 4999)) {
        throw new DOMException("Invalid close code", "InvalidAccessError");
      }
      this.closed = [code, reason];
    }
  }
  const sandbox: any = {
    self, console, JSON, performance, setTimeout, clearTimeout,
    setInterval: () => 0,
    WebSocket: FakeSocket,
    AckCoalescer, ackMessage, AvSync, media,
    AudioStream: class { push() {} reset() {} setPort() {} setExtraDelay() {} },
    // 麦克风的编码器：测试直接拿它的输出回调，当作编好了一包
    MicEncoder: class {
      out: (pkt: Uint8Array) => void;
      ports: unknown[] = [];
      constructor(out: (pkt: Uint8Array) => void) { this.out = out; mics.push(this); }
      setPort(p: unknown) { this.ports.push(p); }
    },
    VideoPlayer: class {
      decodeAvg = 0;
      pushed: number[] = [];
      resets = 0;
      options: any;
      constructor(options: any) { this.options = options; players.push(this); }
      layouts: unknown[] = [];
      disposed = 0;
      inputs: number[] = [];
      push(h: { seq: number }) { this.pushed.push(h.seq); }
      reset() { this.resets++; }
      dispose() { this.disposed++; }
      setLayout(area: unknown, level: unknown) { this.layouts.push([area, level]); }
      noteInput(now: number) { this.inputs.push(now); }
      flush() {}
    },
  };
  load("console-worker.ts", sandbox, []);
  const toWorker = (m: unknown) => self.onmessage({ data: m });
  return { posted, sockets, players, mics, toWorker };
}

/** `ch | 媒体包`（头 24 字节 + 负载） */
function packet(ch: number, kind: number, seq: number, payload = [7]) {
  const b = new Uint8Array(4 + media.HEADER_LEN + payload.length);
  const dv = new DataView(b.buffer);
  dv.setUint32(0, ch, true);
  b[4] = kind;
  b[5] = 1; // 关键帧 / 可见
  b[7] = media.HEADER_LEN;
  dv.setUint32(8, seq, true);
  b.set(payload, 4 + media.HEADER_LEN);
  return b.buffer;
}

const acks = (ws: any) => ws.sent.filter((d: unknown) => d instanceof ArrayBuffer).map((d: ArrayBuffer) => [...new Uint8Array(d)]);
const ackArrivedUs = (bytes: number[]): bigint => {
  assert.equal(bytes.length, 18, "Worker video ACK must be 18 bytes with arrivedUs");
  const dv = new DataView(Uint8Array.from(bytes).buffer);
  return dv.getBigUint64(10, true);
};

test("Worker：媒体包按 ch 交给画面，画面一到就确认（sid 还不知道时等知道了再补），光标交给主线程", async () => {
  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://127.0.0.1:1/token" });
  const ws = w.sockets[0];
  assert.equal(ws.binaryType, "arraybuffer");
  ws.readyState = 1;
  ws.onopen();
  assert.deepEqual(plain(w.posted.map((p) => p.m)), [{ t: "open" }]);

  const canvas = { width: 16, height: 9, getContext: () => ({}) };
  w.toWorker({ t: "view", id: 1, canvas });
  w.toWorker({ t: "bind", ch: 3, id: 1 });
  const player = w.players[0];
  assert.equal(player.resets, 1, "新的连接从头开始");

  ws.onmessage({ data: packet(3, media.VIDEO, 9) });
  assert.deepEqual(player.pushed, [9]);
  assert.deepEqual(acks(ws), [], "还不知道 sid");
  w.toWorker({ t: "sid", ch: 3, sid: 5 });
  assert.equal(acks(ws).length, 1);
  assert.deepEqual(acks(ws)[0].slice(0, 10), [...new Uint8Array(ackMessage(5, 9))]);
  assert.ok(ackArrivedUs(acks(ws)[0]) > 0n);

  // 紧跟着到的几帧：合并，确认最新的那一帧
  ws.onmessage({ data: packet(3, media.VIDEO, 10) });
  ws.onmessage({ data: packet(3, media.VIDEO, 11) });
  await new Promise((r) => setTimeout(r, ACK_INTERVAL_MS + 20));
  assert.deepEqual(acks(ws).at(-1)!.slice(0, 10), [...new Uint8Array(ackMessage(5, 11))]);
  assert.ok(ackArrivedUs(acks(ws).at(-1)!) > 0n);
  assert.ok(acks(ws).length <= 3);

  // 不认识的编码格式：照样确认，但不解码
  const odd = packet(3, media.VIDEO, 12);
  new Uint8Array(odd)[6] = 9;
  ws.onmessage({ data: odd });
  await new Promise((r) => setTimeout(r, ACK_INTERVAL_MS + 20));
  assert.deepEqual(acks(ws).at(-1)!.slice(0, 10), [...new Uint8Array(ackMessage(5, 12))]);
  assert.ok(ackArrivedUs(acks(ws).at(-1)!) > 0n);
  assert.deepEqual(player.pushed, [9, 10, 11]);

  // 光标：整个缓冲区转给主线程
  const cursor = packet(3, media.CURSOR, 0);
  ws.onmessage({ data: cursor });
  const c = w.posted.at(-1)!;
  assert.equal(c.m.t, "cursor");
  assert.equal(c.m.id, 1);
  assert.equal(c.m.pkt.byteOffset, 4);
  assert.equal(c.transfer.length, 1);
  assert.equal(c.transfer[0], cursor);

  // 文本原样交给主线程；别的 ch 的包不要
  ws.onmessage({ data: '{"type":"server"}' });
  assert.deepEqual(plain(w.posted.at(-1)!.m), { t: "text", text: '{"type":"server"}' });
  ws.onmessage({ data: packet(4, media.VIDEO, 1) });
  assert.deepEqual(player.pushed, [9, 10, 11]);

  // 换了新的连接（重连）：旧 ch 作废
  w.toWorker({ t: "bind", ch: 6, id: 1 });
  ws.onmessage({ data: packet(3, media.VIDEO, 13) });
  ws.onmessage({ data: packet(6, media.VIDEO, 1) });
  assert.deepEqual(player.pushed, [9, 10, 11, 1]);

  // 主线程的命令原样发出去
  w.toWorker({ t: "send", text: '{"cmd":"input"}' });
  assert.equal(ws.sent.at(-1), '{"cmd":"input"}');

  // 断了：通道全部作废，告诉主线程
  ws.onclose();
  assert.deepEqual(plain(w.posted.at(-1)!.m), { t: "closed" });
  ws.onmessage({ data: packet(6, media.VIDEO, 2) });
  assert.deepEqual(player.pushed, [9, 10, 11, 1]);
});

test("Worker：换应用后不显示旧窗口的在途帧，跨序号回绕也适用", () => {
  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://x" });
  const ws = w.sockets[0];
  ws.readyState = 1;
  const canvas = { getContext: () => ({}) };
  w.toWorker({ t: "view", id: 1, canvas });
  w.toWorker({ t: "bind", ch: 3, id: 1 });
  w.toWorker({ t: "sid", ch: 3, sid: 5 });
  w.toWorker({ t: "canvas", id: 1, stream: 0, canvas, firstSeq: 2 });
  for (const n of [0xffff_ffff, 0, 1, 2, 3, 1]) ws.onmessage({ data: packet(3, media.VIDEO, n) });
  assert.deepEqual(w.players.at(-1).pushed, [2, 3]);
  assert.equal(w.players[0].disposed, 1);
  assert.ok(ws.sent.includes('{"cmd":"keyframe","sid":5}'));
});

test("Worker：关键帧不管是解码出错要的还是主线程要的，都在这里一起限流；还不知道 sid 时不要", async () => {
  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://x" });
  const ws = w.sockets[0];
  ws.readyState = 1;
  w.toWorker({ t: "view", id: 1, canvas: { width: 16, height: 9, getContext: () => ({}) } });
  w.toWorker({ t: "bind", ch: 3, id: 1 });
  const decoder = () => w.players[0].options.requestKeyframe();
  const sent = () => ws.sent.filter((d: unknown) => typeof d === "string").map((d: string) => JSON.parse(d));

  decoder();
  w.toWorker({ t: "keyframe", id: 1 });
  assert.deepEqual(sent(), [], "还没连上");
  w.toWorker({ t: "sid", ch: 3, sid: 5 });
  w.toWorker({ t: "keyframe", id: 1 });
  assert.deepEqual(sent(), [{ cmd: "keyframe", sid: 5 }]);
  // 紧跟着的：不管谁要的都不再发
  decoder();
  w.toWorker({ t: "keyframe", id: 1 });
  assert.equal(sent().length, 1);
  await new Promise((r) => setTimeout(r, 520));
  decoder();
  assert.equal(sent().length, 2);
});

test("Worker：显示方式交给画面；报给主线程的是画面的大小；画面不要了连最后一帧也放掉", () => {
  const w = workerHarness();
  w.toWorker({ t: "view", id: 1, canvas: { width: 16, height: 9, getContext: () => ({}) } });
  const player = w.players[0];
  w.toWorker({ t: "layout", id: 1, stream: 0, area: { w: 1920, h: 1080 }, enhance: "medium" });
  assert.deepEqual(plain(player.layouts), [[{ w: 1920, h: 1080 }, "medium"]]);
  player.options.resized(1280, 720);
  assert.deepEqual(plain(w.posted.at(-1)!.m), { t: "size", id: 1, stream: 0, w: 1280, h: 720 });
  // 还没有 canvas 的那一路：不管
  w.toWorker({ t: "layout", id: 1, stream: 2, area: null, enhance: "off" });
  w.toWorker({ t: "drop", id: 1 });
  assert.equal(player.disposed, 1);
  w.toWorker({ t: "layout", id: 1, stream: 0, area: null, enhance: "off" });
  assert.equal(player.layouts.length, 1, "画面已经不在了");
});

test("Worker：多屏时每一路画面一个解码器，按包头里的第几路交给它，各路分别确认、分别要关键帧", async () => {
  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://x" });
  const ws = w.sockets[0];
  ws.readyState = 1;
  const canvas = () => ({ width: 16, height: 9, getContext: () => ({}) });
  w.toWorker({ t: "view", id: 1, canvas: canvas() });
  w.toWorker({ t: "bind", ch: 3, id: 1 });
  w.toWorker({ t: "canvas", id: 1, stream: 1, canvas: canvas() });
  const [first, second] = w.players;
  const on = (stream: number, seq: number) => {
    const p = packet(3, media.VIDEO, seq);
    new Uint8Array(p)[4 + 12] = stream;
    return p;
  };
  ws.onmessage({ data: on(1, 7) });
  ws.onmessage({ data: on(0, 3) });
  // 还没有 canvas 的一路（不应该发生）：照样确认，画面丢掉
  ws.onmessage({ data: on(2, 5) });
  assert.deepEqual(first.pushed, [3]);
  assert.deepEqual(second.pushed, [7]);
  w.toWorker({ t: "sid", ch: 3, sid: 5 });
  const rawAcks = acks(ws);
  for (const a of rawAcks) assert.ok(ackArrivedUs(a) > 0n);
  const sorted = rawAcks.map((a: number[]) => a.slice(0, 10).join(",")).sort();
  assert.deepEqual(sorted, [ackMessage(5, 3, 0), ackMessage(5, 7, 1), ackMessage(5, 5, 2)].map((b) => [...new Uint8Array(b)].join(",")).sort());
  // 各路的大小分别报
  second.options.resized(1280, 1024);
  assert.deepEqual(plain(w.posted.at(-1)!.m), { t: "size", id: 1, stream: 1, w: 1280, h: 1024 });
  // 关键帧：各路分别限流；主线程要的是每一路（收到过画面的）
  const sent = () => ws.sent.filter((d: unknown) => typeof d === "string").map((d: string) => JSON.parse(d));
  second.options.requestKeyframe();
  first.options.requestKeyframe();
  assert.deepEqual(sent(), [{ cmd: "keyframe", sid: 5, stream: 1 }, { cmd: "keyframe", sid: 5 }]);
  second.options.requestKeyframe();
  assert.equal(sent().length, 2);
  await new Promise((r) => setTimeout(r, 520));
  w.toWorker({ t: "keyframe", id: 1 });
  assert.deepEqual(sent().slice(2), [{ cmd: "keyframe", sid: 5 }, { cmd: "keyframe", sid: 5, stream: 1 }]);
  // 新的连接：每一路都从头开始
  w.toWorker({ t: "bind", ch: 4, id: 1 });
  assert.ok(first.resets >= 2 && second.resets >= 1);
  // 画面不要了：每一路都放掉
  w.toWorker({ t: "drop", id: 1 });
  assert.equal(first.disposed + second.disposed, 2);
});

test("Worker：本机麦克风编好的声音包按会话的 sid 发给控制端服务（还不知道 sid 时丢掉），端口交给编码器", () => {
  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://x" });
  const ws = w.sockets[0];
  ws.readyState = 1;
  w.toWorker({ t: "view", id: 1, canvas: { width: 16, height: 9, getContext: () => ({}) } });
  const mic = w.mics[0];
  const port = { close() {} };
  w.toWorker({ t: "mic", id: 1, port });
  assert.deepEqual(mic.ports, [port]);
  const pkt = Uint8Array.of(3, 1, 0, 24);
  mic.out(pkt);
  assert.deepEqual(acks(ws), [], "还没连上");
  w.toWorker({ t: "bind", ch: 3, id: 1 });
  mic.out(pkt);
  assert.deepEqual(acks(ws), [], "还不知道 sid");
  w.toWorker({ t: "sid", ch: 3, sid: 5 });
  mic.out(pkt);
  assert.deepEqual(acks(ws), [[...new Uint8Array(media.micMessage(5, pkt))]]);
  // 画面不要了：编码器也停下
  w.toWorker({ t: "drop", id: 1 });
  assert.deepEqual(mic.ports, [port, null]);
  // 没有这个画面了：交过来的端口关掉
  let closed = false;
  w.toWorker({ t: "mic", id: 1, port: { close() { closed = true; } } });
  assert.ok(closed);
});

test("Worker：发不出去的积压太多就断开（使用合法 4013 关闭码且触发单次 closed）", () => {
  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://x" });
  const ws = w.sockets[0];
  ws.readyState = 1;
  ws.bufferedAmount = 3 * 1024 * 1024;
  assert.throws(
    () => ws.close(1013, "illegal browser code"),
    (err: unknown) => err instanceof DOMException && err.name === "InvalidAccessError",
  );
  w.toWorker({ t: "send", text: "{}" });
  assert.deepEqual(ws.sent, []);
  assert.equal(ws.closed[0], 4013);
  assert.equal(w.posted.filter((p) => p.m.t === "closed").length, 1);
  // 二次 close 或迟到的 onclose 都是幂等空操作
  w.toWorker({ t: "close", reason: "duplicate" });
  assert.equal(w.posted.filter((p) => p.m.t === "closed").length, 1);
});

test("ConsoleLink + Worker：30s 命令超时与背压断开使用合法 4013，绝不抛 InvalidAccessError 且仅调度 1 次重连", async () => {
  // 使用假定时器驱动真实 ConsoleLink + 真实 console-worker 联动
  let now = 1000;
  let nextTimer = 1;
  const timers = new Map<number, { fn: () => void; at: number }>();
  const fakeSetTimeout = (fn: () => void, ms = 0) => {
    const id = nextTimer++;
    timers.set(id, { fn, at: now + ms });
    return id as unknown as ReturnType<typeof setTimeout>;
  };
  const fakeClearTimeout = (id: unknown) => {
    timers.delete(id as number);
  };
  const advanceTo = (target: number) => {
    for (;;) {
      let earliestId: number | null = null;
      let earliestAt = Infinity;
      for (const [id, t] of timers) {
        if (t.at <= target && t.at < earliestAt) {
          earliestAt = t.at;
          earliestId = id;
        }
      }
      if (earliestId === null) break;
      const entry = timers.get(earliestId)!;
      timers.delete(earliestId);
      now = entry.at;
      entry.fn();
    }
    now = target;
  };

  let intervalCb: (() => void) | null = null;
  const sockets: any[] = [];
  const players: any[] = [];
  let throwOnClose = false;
  let syncOnCloseInClose = false;
  class StrictWebSocket {
    static OPEN = 1;
    readyState = 0;
    bufferedAmount = 0;
    sent: unknown[] = [];
    closed: [number | undefined, string | undefined] | null = null;
    binaryType = "";
    url: string;
    onopen: (() => void) | null = null;
    onmessage: ((e: { data: unknown }) => void) | null = null;
    onclose: ((ev?: { code?: number }) => void) | null = null;
    onerror: (() => void) | null = null;
    constructor(url: string) {
      this.url = url;
      sockets.push(this);
    }
    send(d: unknown) { this.sent.push(d); }
    close(code?: number, reason?: string) {
      if (code !== undefined && code !== 1000 && (code < 3000 || code > 4999)) {
        throw new DOMException("Invalid close code", "InvalidAccessError");
      }
      this.closed = [code, reason];
      if (throwOnClose) throw new DOMException("Already closing", "InvalidStateError");
      if (syncOnCloseInClose) this.onclose?.({ code });
    }
  }

  let workerToMain: ((m: unknown) => void) | null = null;
  const workerSelf: any = {
    onmessage: null as ((e: { data: unknown }) => void) | null,
    postMessage: (m: unknown) => workerToMain?.(m),
  };
  const fakePerf = { now: () => now, timeOrigin: 0 };
  const workerSandbox: any = {
    self: workerSelf,
    console,
    JSON,
    DOMException,
    performance: fakePerf,
    setTimeout: fakeSetTimeout,
    clearTimeout: fakeClearTimeout,
    setInterval: (fn: () => void) => { intervalCb = fn; return 1; },
    clearInterval: () => {},
    WebSocket: StrictWebSocket,
    AckCoalescer,
    ackMessage,
    AvSync,
    media,
    AudioStream: class { push() {} reset() {} setPort() {} setExtraDelay() {} },
    MicEncoder: class { setPort() {} },
    VideoPlayer: class {
      decodeAvg = 3;
      options: any;
      constructor(o: any) { this.options = o; players.push(this); }
      push() {} reset() {} dispose() {} setLayout() {} flush() {} noteInput() {}
    },
  };
  load("console-worker.ts", workerSandbox, []);

  const linkSandbox: any = {
    console,
    JSON,
    performance: fakePerf,
    setTimeout: fakeSetTimeout,
    clearTimeout: fakeClearTimeout,
    setInterval: () => 0,
    clearInterval: () => {},
    validControlCode,
    ConsoleWorker: class {
      onmessage: ((e: { data: unknown }) => void) | null = null;
      constructor() {
        workerToMain = (data) => this.onmessage?.({ data });
      }
      postMessage(m: unknown) {
        workerSelf.onmessage?.({ data: m });
      }
      terminate() {}
    },
  };
  load("console.ts", linkSandbox, ["ConsoleLink", "LOST"]);

  let openUrls = 0;
  const link = new linkSandbox.ConsoleLink(async () => `ws://127.0.0.1:1/t${++openUrls}`);
  await tick();
  assert.equal(sockets.length, 1);
  sockets[0].readyState = 1;
  sockets[0].onopen?.();

  // 验证 Worker presented() -> stats.presentFps -> ViewOutput.stats 透传
  const statsOut: any[] = [];
  const view = link.view(
    { transferControlToOffscreen: () => ({ getContext: () => ({}) }) },
    {
      size: () => {},
      cursor: () => {},
      undecodable: () => {},
      recovered: () => {},
      stats: (decodeMs: number, sync: unknown, presentFps?: number) => statsOut.push({ decodeMs, sync, presentFps }),
    },
  );
  const events: any[] = [];
  const connectP = link.connect("123456", opts, view, (ev: any) => events.push(ev), false);
  const connectReq = JSON.parse(sockets[0].sent.at(-1));
  sockets[0].onmessage?.({ data: JSON.stringify({ type: "reply", id: connectReq.id, ok: { sid: 7 } }) });
  await connectP;

  // 模拟 1 秒内绘制 120 帧 -> stats 报出 presentFps === 120
  for (let i = 0; i < 120; i++) players[0].options.presented?.();
  now += 1000;
  intervalCb?.();
  assert.equal(statsOut.length, 1);
  assert.equal(statsOut[0].presentFps, 120);

  // 1) 触发 30s 命令超时：必须用 4013 关闭，不抛异常，并仅调度 1 次重连
  syncOnCloseInClose = true;
  const timedOut = link.command({ cmd: "keyframe", sid: 7 });
  advanceTo(now + 30_000);
  await assert.rejects(timedOut, (e: unknown) => e === linkSandbox.LOST);
  assert.deepEqual(sockets[0].closed, [4013, "command timeout"]);
  assert.equal(events.at(-1).type, "closed");
  assert.equal(sockets.length, 1, "处于 500ms 退避等待中，尚未立即重连");
  advanceTo(now + 500);
  await tick();
  assert.equal(sockets.length, 2, "超时后应仅调度并建立 1 次重连");

  // 2) 底层 ws.close 抛异常时，背压溢出仍应安全清理并触发恰好 1 次重连
  sockets[1].readyState = 1;
  sockets[1].onopen?.();
  throwOnClose = true;
  sockets[1].bufferedAmount = 3 * 1024 * 1024;
  void link.command({ cmd: "input", sid: 7, events: [] });
  assert.deepEqual(sockets[1].closed, [4013, "outgoing queue overflow"]);
  advanceTo(now + 500);
  await tick();
  assert.equal(sockets.length, 3, "即使 ws.close 抛错也应干净重连一次");

  // 3) 服务端发来标准 1013 关闭码时正常接收并重连
  throwOnClose = false;
  sockets[2].readyState = 1;
  sockets[2].onopen?.();
  sockets[2].onclose?.({ code: 1013 });
  advanceTo(now + 500);
  await tick();
  assert.equal(sockets.length, 4, "服务端下发 1013 关闭码后应正常重连");

  link.dispose();
});

test("MediaView.removeCanvas 和 Worker removeCanvas 释放收缩掉的多屏流解码器且不影响第 0 路", async () => {
  const h = linkHarness();
  await tick();
  h.fromWorker({ t: "open" });
  const view = h.link.view({ transferControlToOffscreen: () => ({}) }, {});
  view.removeCanvas?.(1);
  assert.deepEqual(plain(h.posted.at(-1)), { t: "removeCanvas", id: view.id, stream: 1 });

  const w = workerHarness();
  w.toWorker({ t: "open", url: "ws://x" });
  const ws = w.sockets[0];
  ws.readyState = 1;
  const canvas = () => ({ width: 16, height: 9, getContext: () => ({}) });
  w.toWorker({ t: "view", id: 1, canvas: canvas() });
  w.toWorker({ t: "canvas", id: 1, stream: 1, canvas: canvas() });
  w.toWorker({ t: "bind", ch: 3, id: 1 });
  w.toWorker({ t: "sid", ch: 3, sid: 5 });
  const [first, second] = w.players;
  assert.equal(first.disposed, 0);
  assert.equal(second.disposed, 0);

  w.toWorker({ t: "removeCanvas", id: 1, stream: 1 });
  assert.equal(second.disposed, 1, "已移除流的 VideoPlayer 必须被 dispose");
  assert.equal(first.disposed, 0, "第 0 路不受影响");

  // 后续第 1 路迟到帧被丢弃（但仍确认），第 0 路照常解码
  const on = (stream: number, seq: number) => {
    const b = packet(3, media.VIDEO, seq);
    new Uint8Array(b)[6] = stream << 4;
    return b;
  };
  ws.onmessage({ data: on(1, 9) });
  ws.onmessage({ data: on(0, 4) });
  assert.deepEqual(second.pushed, []);
  assert.deepEqual(first.pushed, [4]);
});

test("ConsoleLink noteInputActivity 节流转发 {t:'input'}，Worker 通知所有路 VideoPlayer 且有 rAF 时关闭 desynchronized", async () => {
  const h = linkHarness();
  await tick();
  h.fromWorker({ t: "open" });
  const view = h.link.view({ transferControlToOffscreen: () => ({}) }, {});
  view.noteInputActivity?.();
  view.noteInputActivity?.();
  view.noteInputActivity?.();
  const inputPosts = () => h.posted.filter((m) => m.t === "input");
  assert.equal(inputPosts().length, 1, "80ms 内多次输入应节流为 1 条 input 消息");
  assert.deepEqual(plain(inputPosts()[0]), { t: "input", id: view.id });
  await new Promise((r) => setTimeout(r, 90));
  view.noteInputActivity?.();
  assert.equal(inputPosts().length, 2, "超过 80ms 后应再次发送");

  // Worker 端有 self.requestAnimationFrame 时 getContext 传 desynchronized: false，并把 input 通知到所有屏
  const ctxOpts: any[] = [];
  const posted: any[] = [];
  const players: any[] = [];
  const selfObj: any = {
    requestAnimationFrame: () => 1,
    postMessage: (m: any) => posted.push(m),
  };
  const sandbox: any = {
    self: selfObj, console, JSON, performance, setTimeout, clearTimeout,
    setInterval: () => 0,
    WebSocket: class {},
    AckCoalescer, ackMessage, AvSync, media,
    AudioStream: class { push() {} reset() {} setPort() {} setExtraDelay() {} },
    MicEncoder: class { setPort() {} },
    VideoPlayer: class {
      decodeAvg = 0;
      inputs: number[] = [];
      constructor(_o: any) { players.push(this); }
      push() {} reset() {} dispose() {} setLayout() {} flush() {}
      noteInput(now: number) { this.inputs.push(now); }
    },
  };
  load("console-worker.ts", sandbox, []);
  const canvas = () => ({ getContext: (_t: string, opts: any) => { ctxOpts.push(opts); return {}; } });
  selfObj.onmessage({ data: { t: "view", id: 1, canvas: canvas() } });
  selfObj.onmessage({ data: { t: "canvas", id: 1, stream: 1, canvas: canvas() } });
  assert.deepEqual(plain(ctxOpts), [
    { alpha: false, desynchronized: false },
    { alpha: false, desynchronized: false },
  ]);
  selfObj.onmessage({ data: { t: "input", id: 1 } });
  assert.equal(players[0].inputs.length, 1);
  assert.equal(players[1].inputs.length, 1);
});

test("ConsoleLink appInfo 命令超时后在异步 Worker 关闭边界下不陷入微任务死循环，重连一次并恢复成功", async () => {
  // Real async macrotask Worker boundary: close -> closed and open -> open are scheduled via setTimeout(..., 0).
  const posted: any[] = [];
  let worker: any = null;
  let openCount = 0;
  let appInfoAttempts = 0;

  const sandbox: any = {
    console, JSON, performance, Promise, Map, Set, ArrayBuffer, DataView, Uint8Array,
    setTimeout: (fn: () => void, ms?: number) => setTimeout(fn, ms && ms > 200 ? 30 : ms),
    clearTimeout,
    setInterval: () => 0,
    clearInterval: () => {},
    validControlCode: () => true,
    FILE_ERRORS: [],
    ConsoleWorker: class {
      onmessage: ((e: { data: any }) => void) | null = null;
      constructor() {
        worker = this;
      }
      postMessage(m: any) {
        posted.push(m);
        if (m.t === "open") {
          openCount++;
          setTimeout(() => this.onmessage?.({ data: { t: "open" } }), 0);
        } else if (m.t === "close") {
          // Real asynchronous macrotask close notification (would be starved if appInfo spun in microtasks!)
          setTimeout(() => this.onmessage?.({ data: { t: "closed" } }), 0);
        } else if (m.t === "send") {
          const req = JSON.parse(m.text);
          if (req.cmd === "appInfo") {
            appInfoAttempts++;
            if (appInfoAttempts >= 2) {
              setTimeout(
                () =>
                  this.onmessage?.({
                    data: {
                      t: "text",
                      text: JSON.stringify({
                        type: "reply",
                        id: req.id,
                        ok: { version: "0.5.24", server: "s", pinned: false, hostname: "h", lang: "zh" },
                      }),
                    },
                  }),
                0,
              );
            }
            // Attempt 1 intentionally never replies -> triggers CALL_TIMEOUT_MS -> requestClose()
          }
        }
      }
      terminate() {}
    },
  };
  load("console.ts", sandbox, ["ConsoleLink"]);
  const link = new sandbox.ConsoleLink(async () => "ws://127.0.0.1:9/ws");

  const info = await Promise.race([
    link.appInfo(),
    new Promise((_, rej) => setTimeout(() => rej(new Error("appInfo microtask spin / hung")), 1000)),
  ]);
  assert.equal(info.version, "0.5.24");
  assert.equal(openCount, 2, "must reopen exactly once after timeout close");
  assert.equal(appInfoAttempts, 2, "must not spin calling appInfo while closing");

  // Also verify reconnectConsole(true) during active closing schedules a single clean immediate reopen
  const opensBefore = openCount;
  link.reconnectConsole(true);
  link.reconnectConsole(true);
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(openCount, opensBefore + 1, "repeated reconnectConsole while closing must reopen only once");

  link.dispose();
  assert.ok(worker !== null);
});

test("ConsoleLink answerList 与 answerRead 携带 connGen：断线重连后迟到的旧连接文件回复被丢弃", async () => {
  const h = linkHarness();
  await tick();
  h.fromWorker({ t: "open" });

  let resolveList!: (entries: any[]) => void;
  let resolveRead!: (data: Uint8Array) => void;
  const delayedLocal = {
    has: () => true,
    items: () => [{ path: ["doc.txt"], kind: "file", size: 4, mtime: null }],
    list: () => new Promise<any[]>((r) => { resolveList = r; }),
    read: () => new Promise<Uint8Array>((r) => { resolveRead = r; }),
  };

  // Register local files via offerFiles (reply ok)
  const offerPromise = h.link.offerFiles(1, delayedLocal);
  const offerReq = JSON.parse(h.posted.find((m) => m.t === "send" && m.text.includes("offerFiles")).text);
  h.fromWorker({ t: "text", text: JSON.stringify({ type: "reply", id: offerReq.id, ok: null }) });
  await offerPromise;

  // Host requests fileList & fileRead on connection gen #1
  h.fromWorker({ t: "text", text: JSON.stringify({ type: "fileList", req: 1, path: ["doc.txt"] }) });
  h.fromWorker({ t: "text", text: JSON.stringify({ type: "fileRead", req: 2, path: ["doc.txt"], offset: 0, len: 4 }) });

  // Before async reads resolve, WebSocket disconnects and reconnects (connGen advances!)
  h.fromWorker({ t: "closed" });
  h.fromWorker({ t: "open" });
  const beforeCount = h.posted.length;

  // Now delayed reads from old connection resolve: MUST be dropped instead of colliding with req 1/2 on new socket
  resolveList([]);
  resolveRead(new Uint8Array([1, 2, 3, 4]));
  await tick();
  await tick();

  const leaked = h.posted.slice(beforeCount).filter(
    (m) => (m.t === "send" && m.text.includes("fileListed")) || m.t === "binary",
  );
  assert.deepEqual(leaked, [], "stale answerList/answerRead replies from old connGen must be dropped");
  h.link.dispose();
});
