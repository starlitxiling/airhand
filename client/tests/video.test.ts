import assert from "node:assert/strict";
import { test } from "node:test";
import { computeVisibleCrop, VideoPlayer } from "../src/lib/video.ts";

test("decoder configure errors recover; late output is closed without drawing", () => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  let fail = true;
  let drawn = 0, closed = 0, unsupported = 0, keys = 0;
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure() { if (fail) throw new Error("unsupported config"); this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const player = new VideoPlayer({
    canvas: { width: 16, height: 16 } as any,
    ctx: { drawImage() { drawn++; } } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() { keys++; }, unsupported() { unsupported++; }, recovered() {}, resized() {},
  });
  const key = { seq: 1, key: true, codec: "av1" as const, width: 16, height: 16, captureUs: 0 };
  const data = new Uint8Array(1);
  try {
    assert.doesNotThrow(() => player.push(key, data));
    assert.equal(unsupported, 1);
    assert.equal(keys, 1);
    assert.equal(decoders[0].state, "closed");
    fail = false;
    player.push(key, data);
    player.reset();
    decoders[1].callbacks.output({ close() { closed++; } });
    assert.equal(closed, 1);
    assert.equal(drawn, 0);
  } finally {
    player.reset();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("画面增强：canvas 变成显示的大小、用最后一帧马上重画；增强不了时用浏览器缩放；报的是画面的大小", () => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const canvas = { width: 16, height: 16 };
  const draws: any[][] = [];
  const ctx: any = { drawImage: (...args: any[]) => draws.push([...args, ctx.imageSmoothingQuality]) };
  const sizes: number[][] = [];
  const enhanced: any[][] = [];
  let enhanceWorks = true;
  const enhancedCanvas = { width: 0, height: 0 };
  const player = new VideoPlayer({
    canvas: canvas as any, ctx,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() {}, unsupported() {}, recovered() {},
    resized: (w, h) => sizes.push([w, h]),
    enhance: (frame, w, h, level) => {
      enhanced.push([frame.timestamp, w, h, level]);
      return enhanceWorks ? enhancedCanvas as any : null;
    },
  });
  const frame = (timestamp: number, w = 1280, h = 720) => ({
    timestamp, displayWidth: w, displayHeight: h, closed: false, close() { this.closed = true; },
  });
  try {
    player.push({ seq: 1, key: true, codec: "av1", width: 1280, height: 720, captureUs: 0 }, new Uint8Array(1));
    const output = (f: any) => decoders[0].callbacks.output(f);

    // 不增强：和以前一样按画面的大小画
    const a = frame(1);
    output(a);
    assert.deepEqual(sizes, [[1280, 720]]);
    assert.deepEqual([canvas.width, canvas.height], [1280, 720]);
    assert.deepEqual(draws.at(-1)!.slice(0, 3), [a, 0, 0]);
    assert.equal(a.closed, false, "最后一帧留着重画用");
    const b = frame(2);
    output(b);
    assert.equal(a.closed, true);
    assert.deepEqual(sizes, [[1280, 720]], "大小没变不再报");

    // 打开增强：没有新的帧也马上按显示的大小重画
    player.setLayout({ w: 1920, h: 1080 }, "medium");
    assert.deepEqual(enhanced, [[2, 1920, 1080, "medium"]]);
    assert.deepEqual([canvas.width, canvas.height], [1920, 1080]);
    assert.deepEqual(draws.at(-1)!.slice(0, 3), [enhancedCanvas, 0, 0]);
    assert.deepEqual(sizes, [[1280, 720]], "报的还是画面的大小，不是 canvas 的");
    const n = draws.length;
    player.setLayout({ w: 1920, h: 1080 }, "medium");
    assert.equal(draws.length, n, "没变不重画");

    // 新的帧也增强
    output(frame(3));
    assert.deepEqual(enhanced.at(-1), [3, 1920, 1080, "medium"]);

    // 增强不了（没有 WebGL2、出错）：用浏览器的高质量缩放画到显示的大小
    enhanceWorks = false;
    player.setLayout({ w: 2560, h: 1440 }, "high");
    assert.deepEqual([canvas.width, canvas.height], [2560, 1440]);
    assert.deepEqual(draws.at(-1)!.slice(1), [0, 0, 2560, 1440, "high"]);

    // 要缩小：交给浏览器
    enhanceWorks = true;
    const calls = enhanced.length;
    player.setLayout({ w: 1000, h: 600 }, "high");
    assert.equal(enhanced.length, calls);
    assert.deepEqual([canvas.width, canvas.height], [1280, 720]);

    // 关掉：回到画面的大小
    player.setLayout(null, "off");
    assert.deepEqual([canvas.width, canvas.height], [1280, 720]);
    assert.deepEqual(draws.at(-1)!.length, 4);

    // 增强的结果画不上去（浏览器不支持）：这次和以后都用浏览器缩放，不再增强
    const drawImage = ctx.drawImage;
    ctx.drawImage = (...args: any[]) => {
      if (args[0] === enhancedCanvas) throw new Error("unsupported");
      return drawImage(...args);
    };
    player.setLayout({ w: 1920, h: 1080 }, "low");
    assert.deepEqual(draws.at(-1)!.slice(1, 5), [0, 0, 1920, 1080]);
    const tried = enhanced.length;
    player.setLayout({ w: 2560, h: 1440 }, "low");
    assert.equal(enhanced.length, tried);
    assert.deepEqual(draws.at(-1)!.slice(1, 5), [0, 0, 2560, 1440]);

    const last = frame(4);
    output(last);
    player.dispose();
    assert.equal(last.closed, true, "不要这个画面了：最后一帧也放掉");
  } finally {
    player.dispose();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("AV1 small-resolution superblock padding is cropped to exact logical frame dimensions (#198)", () => {
  // Pure helper invariants
  assert.deepEqual(computeVisibleCrop(1200, 848, 1194, 834), { w: 1194, h: 834, cropped: true });
  assert.deepEqual(computeVisibleCrop(1376, 768, 1366, 768), { w: 1366, h: 768, cropped: true });
  assert.deepEqual(computeVisibleCrop(1920, 1080, 1920, 1080), { w: 1920, h: 1080, cropped: false });
  // Large resolution jump (>64px) is not misclassified as hardware padding
  assert.deepEqual(computeVisibleCrop(2560, 1440, 1280, 720), { w: 2560, h: 1440, cropped: false });

  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) { this.callbacks = callbacks; decoders.push(this); }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };
  const canvas = { width: 0, height: 0 };
  const draws: any[][] = [];
  const sizes: number[][] = [];
  const ctx: any = { drawImage: (...args: any[]) => draws.push(args) };
  const player = new VideoPlayer({
    canvas: canvas as any,
    ctx,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() {},
    unsupported() {},
    recovered() {},
    resized: (w, h) => sizes.push([w, h]),
  });
  try {
    // Host encodes 1194x834 AV1; hardware MFT pads coded output to 1200x848
    player.push({ seq: 1, key: true, codec: "av1", width: 1194, height: 834, captureUs: 0 }, new Uint8Array(4));
    const paddedFrame = { timestamp: 1000, displayWidth: 1200, displayHeight: 848, close() {} };
    decoders[0].callbacks.output(paddedFrame);
    assert.deepEqual(sizes, [[1194, 834]]);
    assert.deepEqual([canvas.width, canvas.height], [1194, 834]);
    // Must use 9-arg drawImage cropping (0, 0, 1194, 834) -> (0, 0, 1194, 834)
    assert.deepEqual(draws.at(-1), [paddedFrame, 0, 0, 1194, 834, 0, 0, 1194, 834]);
  } finally {
    player.dispose();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  }
});

test("VideoPlayer falls back via unsupported('h265') when unconfigured HEVC keyframes lack VPS/SPS/PPS", () => {
  const prevDecoder = (globalThis as any).VideoDecoder;
  const prevChunk = (globalThis as any).EncodedVideoChunk;
  const prevNow = performance.now.bind(performance);
  let fakeNow = 1000;
  performance.now = () => fakeNow;

  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    constructor(_cb: any) {}
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };

  const unsupported: string[] = [];
  let keyRequests = 0;
  const player = new VideoPlayer({
    canvas: { width: 0, height: 0 } as any,
    ctx: { drawImage() {} } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() { keyRequests++; },
    unsupported(c) { unsupported.push(c); },
    recovered() {},
    resized() {},
  });

  // HEVC IDR without VPS/SPS/PPS (annexBToHvcc yields description: undefined)
  const idrOnly = new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaf, 0x08]);
  // Valid HEVC keyframe with VPS + SPS + PPS + IDR (from codec.ts probe bytes + IDR)
  const validHevc = new Uint8Array([
    0x00, 0x00, 0x00, 0x01,
    0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0x95, 0x98, 0x09,
    0x00, 0x00, 0x00, 0x01,
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0xa0, 0x03, 0xc0, 0x80, 0x10, 0xe5, 0x96, 0x56, 0x69, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0f, 0x04,
    0x00, 0x00, 0x00, 0x01,
    0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40,
    0x00, 0x00, 0x00, 0x01,
    0x26, 0x01, 0xaf, 0x08,
  ]);
  const hdr = (seq: number) => ({ seq, key: true, codec: "h265" as const, width: 1920, height: 1080, captureUs: seq * 16_000 });

  try {
    // 1. Three consecutive missing-description keyframes trigger unsupported("h265") fallback.
    player.push(hdr(1), idrOnly);
    player.push(hdr(2), idrOnly);
    assert.deepEqual(unsupported, []);
    assert.equal(keyRequests, 2);
    player.push(hdr(3), idrOnly);
    assert.deepEqual(unsupported, ["h265"]);

    // 2. Two keyframes spanning >= 2000ms without description also trigger unsupported("h265").
    unsupported.length = 0;
    fakeNow = 5000;
    player.push(hdr(4), idrOnly);
    assert.deepEqual(unsupported, []);
    fakeNow = 7000;
    player.push(hdr(5), idrOnly);
    assert.deepEqual(unsupported, ["h265"]);

    // 3. Valid HEVC keyframe configures decoder and resets missing-config counter; subsequent
    //    transient missing-config keyframes on an already-configured decoder do NOT mark unsupported.
    unsupported.length = 0;
    fakeNow = 10000;
    player.push(hdr(6), idrOnly);
    player.push(hdr(7), validHevc);
    player.push(hdr(8), idrOnly);
    player.push(hdr(9), idrOnly);
    player.push(hdr(10), idrOnly);
    assert.deepEqual(unsupported, []);
  } finally {
    performance.now = prevNow;
    player.dispose();
    (globalThis as any).VideoDecoder = prevDecoder;
    (globalThis as any).EncodedVideoChunk = prevChunk;
  }
});
