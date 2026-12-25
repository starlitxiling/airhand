import assert from "node:assert/strict";
import { test } from "node:test";
import { hasExposedPadding, VideoPlayer } from "../src/lib/video.ts";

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
      enhanced.push([(frame as VideoFrame).timestamp, w, h, level]);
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

test("AV1：按包头裁掉硬解暴露的右侧和底部填充，重画和增强都取有效画面（#198）", (t) => {
  const previous = (globalThis as any).VideoDecoder;
  const chunks = (globalThis as any).EncodedVideoChunk;
  const prevOffscreen = globalThis.OffscreenCanvas;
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
  const crops: any[][] = [];
  Object.assign(globalThis, {
    OffscreenCanvas: class {
      width: number;
      height: number;
      constructor(w: number, h: number) { this.width = w; this.height = h; }
      getContext() { return { canvas: this, drawImage: (...args: any[]) => crops.push(args) }; }
    },
  });
  const canvas = { width: 64, height: 64 };
  const draws: any[][] = [];
  const sizes: number[][] = [];
  const enhanced: any[][] = [];
  const keys: number[] = [];
  const player = new VideoPlayer({
    canvas: canvas as any,
    ctx: { drawImage: (...args: any[]) => draws.push(args) } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() { keys.push(0); },
    unsupported() {},
    recovered() {},
    resized: (w, h) => sizes.push([0, w, h]),
    enhance: (...args) => { enhanced.push(args); return null; },
  });
  t.after(() => {
    player.dispose();
    globalThis.OffscreenCanvas = prevOffscreen;
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  });

  const push = (seq: number, width: number, height: number) =>
    player.push({ seq, stream: 0, key: true, codec: "av1", width, height, captureUs: 0 }, new Uint8Array(1));
  let closed = 0;
  const padded = (seq: number) => ({
    timestamp: seq * 1000,
    codedWidth: 1920,
    codedHeight: 1088,
    displayWidth: 1920,
    displayHeight: 1088,
    visibleRect: { x: 0, y: 0, width: 1920, height: 1088 },
    close() { closed++; },
  });

  push(1, 1238, 696);
  const first = padded(1);
  assert.equal(hasExposedPadding(first as any, 1238, 696), true);
  decoders[0].callbacks.output(first);
  const image = player.latest as OffscreenCanvas;
  assert.deepEqual([image.width, image.height], [1238, 696]);
  assert.deepEqual(crops, [[first, 0, 0]], "原尺寸贴到左上角，不把整张缓冲区缩进画布");
  assert.deepEqual(draws[0], [image, 0, 0]);
  assert.equal(closed, 1);
  player.setLayout({ w: 2476, h: 1392 }, "medium");
  assert.deepEqual(enhanced[0], [image, 2476, 1392, "medium"]);
  assert.deepEqual(draws[1], [image, 0, 0, 2476, 1392]);
  push(2, 1238, 696);
  decoders[0].callbacks.output(padded(2));
  assert.equal(player.latest, image, "同一解码器复用裁剪画布");
  assert.equal(crops.length, 2);

  push(3, 1920, 1080);
  decoders[0].callbacks.output(padded(2)); // 旧解码器迟到的帧
  decoders[1].callbacks.output(padded(3));
  assert.equal(closed, 4);
  assert.equal(crops.length, 3);
  assert.deepEqual(sizes, [[0, 1238, 696], [0, 1920, 1080]]);
  assert.deepEqual(keys, []);
});

test("解码器已裁剪、按比例显示、画面小于包头或不是普通 AV1 时保留原帧", (t) => {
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
  const player = new VideoPlayer({
    canvas: { width: 64, height: 64 } as any,
    ctx: { drawImage() {} } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() {},
    unsupported() {},
    recovered() {},
    resized() {},
  });
  t.after(() => {
    player.dispose();
    (globalThis as any).VideoDecoder = previous;
    (globalThis as any).EncodedVideoChunk = chunks;
  });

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
  const configure = (codec: "av1" | "h265") =>
    player.push(
      { seq: 1, stream: 0, key: true, codec, width: 1238, height: 696, captureUs: 0 },
      codec === "h265" ? validHevc : new Uint8Array(1),
    );
  const original = (overrides = {}) => {
    const frame = {
      timestamp: 1000,
      codedWidth: 1920,
      codedHeight: 1088,
      displayWidth: 1920,
      displayHeight: 1088,
      visibleRect: { x: 0, y: 0, width: 1920, height: 1088 },
      close() {},
      ...overrides,
    };
    decoders.at(-1).callbacks.output(frame);
    assert.equal(player.latest, frame);
  };
  configure("av1");
  original({ displayWidth: 1238, displayHeight: 696, visibleRect: { x: 0, y: 0, width: 1238, height: 696 } });
  original({ visibleRect: { x: 8, y: 0, width: 1904, height: 1088 } });
  original({ displayWidth: 1700 });
  original({ codedHeight: 680, displayHeight: 680, visibleRect: { x: 0, y: 0, width: 1920, height: 680 } });
  configure("h265");
  original();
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

// ───────────────────── VSync rAF Presentation Queue & Dual-Mode Pacing Tests ─────────────────────

function createRafTestHarness(opts: { syncEnabled?: boolean } = {}) {
  const prevDecoder = (globalThis as any).VideoDecoder;
  const prevChunk = (globalThis as any).EncodedVideoChunk;
  const prevRaf = (globalThis as any).requestAnimationFrame;
  const prevCancelRaf = (globalThis as any).cancelAnimationFrame;
  const prevNow = performance.now.bind(performance);

  let fakeNow = 1000;
  performance.now = () => fakeNow;

  let nextRafId = 1;
  const rafQueue = new Map<number, (ts: number) => void>();
  (globalThis as any).requestAnimationFrame = (cb: (ts: number) => void) => {
    const id = nextRafId++;
    rafQueue.set(id, cb);
    return id;
  };
  (globalThis as any).cancelAnimationFrame = (id: number) => {
    rafQueue.delete(id);
  };

  const decoders: any[] = [];
  (globalThis as any).VideoDecoder = class {
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(callbacks: any) {
      this.callbacks = callbacks;
      decoders.push(this);
    }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
    decode() {}
  };
  (globalThis as any).EncodedVideoChunk = class { constructor(_: any) {} };

  const drawn: { seq: number; at: number }[] = [];
  let createdFrames = 0;
  let closedFrames = 0;
  const makeFrame = (seq: number) => {
    createdFrames++;
    const f: any = {
      seq,
      timestamp: seq * 1000,
      displayWidth: 1920,
      displayHeight: 1080,
      closed: false,
      close() {
        assert.equal(this.closed, false, `VideoFrame seq=${seq} must not be closed twice`);
        this.closed = true;
        closedFrames++;
      },
    };
    return f;
  };

  const sync = {
    enabled: Boolean(opts.syncEnabled),
    onVideo: (_h: number, now: number) => now,
  };
  const player = new VideoPlayer({
    canvas: { width: 0, height: 0 } as any,
    ctx: {
      drawImage: (frame: any) => {
        assert.equal(frame.closed, false, `must never draw an already-closed VideoFrame seq=${frame.seq}`);
        drawn.push({ seq: frame.seq, at: fakeNow });
      },
    } as any,
    sync: sync as any,
    requestKeyframe() {},
    unsupported() {},
    recovered() {},
    resized() {},
  });

  const deliver = (seq: number, hostUs: number, arrivalMs: number, key = seq === 1) => {
    fakeNow = arrivalMs;
    player.push({ seq, key, codec: "av1", width: 1920, height: 1080, captureUs: hostUs }, new Uint8Array(4));
    const frame = makeFrame(seq);
    decoders.at(-1).callbacks.output(frame);
    return frame;
  };

  const tickRaf = (atMs: number) => {
    fakeNow = atMs;
    const entries = [...rafQueue.entries()];
    rafQueue.clear();
    for (const [, cb] of entries) cb(atMs);
  };

  const cleanup = () => {
    player.dispose();
    performance.now = prevNow;
    (globalThis as any).VideoDecoder = prevDecoder;
    (globalThis as any).EncodedVideoChunk = prevChunk;
    (globalThis as any).requestAnimationFrame = prevRaf;
    (globalThis as any).cancelAnimationFrame = prevCancelRaf;
  };

  return {
    player,
    sync,
    drawn,
    deliver,
    tickRaf,
    setNow: (ms: number) => { fakeNow = ms; },
    getNow: () => fakeNow,
    rafPending: () => rafQueue.size,
    counts: () => ({ createdFrames, closedFrames }),
    cleanup,
  };
}

test("VideoPlayer rAF passive 25fps pacing: 2-frame Wi-Fi burst in 2ms does not overwrite Frame 1 in same VSync", () => {
  const h = createRafTestHarness();
  try {
    const VSYNC = 1000 / 60;
    // Warm up 10 frames at clean 25fps (40ms host_dt) to enter passive Mode B.
    let nextRaf = 1000;
    for (let i = 1; i <= 10; i++) {
      const hostMs = i * 40;
      const arrivalMs = 1000 + hostMs;
      while (nextRaf <= arrivalMs) {
        h.tickRaf(nextRaf);
        nextRaf += VSYNC;
      }
      h.deliver(i, hostMs * 1000, arrivalMs, i === 1);
    }
    // Drain warmup frames through VSyncs up to 1460ms
    while (nextRaf <= 1460) {
      h.tickRaf(nextRaf);
      nextRaf += VSYNC;
    }
    const beforeCount = h.drawn.length;

    // Simulate Wi-Fi burst: Frame 11 (host 440ms) delayed +38ms -> arrives at 1478ms,
    // followed 2ms later by Frame 12 (host 480ms) on time -> arrives at 1480ms.
    h.deliver(11, 440_000, 1478, false);
    h.deliver(12, 480_000, 1480, false);

    // Advance VSyncs through 1560ms
    while (nextRaf <= 1560) {
      h.tickRaf(nextRaf);
      nextRaf += VSYNC;
    }

    const burstDrawn = h.drawn.slice(beforeCount);
    assert.deepEqual(
      burstDrawn.map((d) => d.seq),
      [11, 12],
      "both frames in the 2ms burst must be presented without overwriting Frame 11",
    );
    assert.ok(
      burstDrawn[1].at - burstDrawn[0].at >= VSYNC - 0.5,
      `Frame 11 and Frame 12 must draw on separate VSync ticks, got dt=${burstDrawn[1].at - burstDrawn[0].at}ms`,
    );
  } finally {
    h.cleanup();
  }
  assert.equal(h.counts().closedFrames, h.counts().createdFrames, "zero VideoFrame leaks");
});

test("VideoPlayer rAF passive 25fps over ±12ms Wi-Fi jitter locks onto clean 2:3 60Hz VSync ticks (no 66.7ms stalls)", () => {
  const h = createRafTestHarness();
  try {
    const VSYNC = 1000 / 60;
    // Deterministic ±12ms Wi-Fi arrival jitter across 45 frames of 25fps (40.0ms host_dt)
    const jitterPattern = [-12, 11, -8, 12, -10, 9, -12, 12, -6, 10, -11, 8, -9, 12, -12, 7];
    const events: { seq: number; hostUs: number; arrivalMs: number }[] = [];
    for (let i = 1; i <= 45; i++) {
      const hostMs = i * 40;
      const jitter = jitterPattern[(i - 1) % jitterPattern.length];
      events.push({ seq: i, hostUs: hostMs * 1000, arrivalMs: 1000 + hostMs + jitter });
    }
    events.sort((a, b) => a.arrivalMs - b.arrivalMs);

    let evIdx = 0;
    for (let tick = 0; tick <= 130; tick++) {
      const rafMs = 1000 + tick * VSYNC;
      while (evIdx < events.length && events[evIdx].arrivalMs <= rafMs) {
        const ev = events[evIdx++];
        h.deliver(ev.seq, ev.hostUs, ev.arrivalMs, ev.seq === 1);
      }
      h.tickRaf(rafMs);
    }

    // Inspect steady-state frames (seq 15..44): every frame shown, intervals strictly 2 or 3 VSync ticks (33.3 / 50.0ms)
    const steady = h.drawn.filter((d) => d.seq >= 15 && d.seq <= 44);
    assert.equal(steady.length, 30, "no frames dropped during ±12ms jittered 25fps playback");
    const tickGaps: number[] = [];
    for (let i = 1; i < steady.length; i++) {
      const ticks = Math.round((steady[i].at - steady[i - 1].at) / VSYNC);
      tickGaps.push(ticks);
      assert.ok(
        ticks === 2 || ticks === 3,
        `expected clean 2:3 cadence (2 or 3 VSync ticks), got ${ticks} ticks between seq ${steady[i - 1].seq} and ${steady[i].seq}`,
      );
    }
    assert.ok(tickGaps.includes(2) && tickGaps.includes(3), "25fps on 60Hz should exhibit both 2-tick and 3-tick intervals");
  } finally {
    h.cleanup();
  }
  assert.equal(h.counts().closedFrames, h.counts().createdFrames, "zero VideoFrame leaks");
});

test("VideoPlayer noteInput immediately switches to 0ms interactive mode and closes superseded queued frames", () => {
  const h = createRafTestHarness();
  try {
    const VSYNC = 1000 / 60;
    // Warm up into passive Mode B
    let nextRaf = 1000;
    for (let i = 1; i <= 10; i++) {
      const hostMs = i * 40;
      const arrivalMs = 1000 + hostMs;
      while (nextRaf <= arrivalMs) {
        h.tickRaf(nextRaf);
        nextRaf += VSYNC;
      }
      h.deliver(i, hostMs * 1000, arrivalMs, i === 1);
    }
    while (nextRaf <= 1450) {
      h.tickRaf(nextRaf);
      nextRaf += VSYNC;
    }

    // Deliver two future-paced frames that would normally wait in passive Mode B
    const f11 = h.deliver(11, 440_000, 1452, false);
    const f12 = h.deliver(12, 480_000, 1455, false);
    assert.equal(f11.closed, false);
    assert.equal(f12.closed, false);

    // Local user input arrives -> immediate switch to 0ms interactive mode!
    h.player.noteInput(1456);
    h.tickRaf(nextRaf); // immediate next VSync (~1466.7ms)

    assert.equal(f11.closed, true, "older queued frame must be closed immediately on interactive fast-forward");
    assert.equal(h.drawn.at(-1)?.seq, 12, "latest frame must be drawn on the very next VSync with 0ms buffer");
  } finally {
    h.cleanup();
  }
  assert.equal(h.counts().closedFrames, h.counts().createdFrames, "zero VideoFrame leaks");
});

test("VideoPlayer closes every evicted/reset/watchdog/disposed VideoFrame and paces AvSync 1-frame-per-rAF", async () => {
  // 1. Overflow eviction (> MAX_PRESENT_FRAMES=3), reset(), and hidden-tab 100ms watchdog
  const h = createRafTestHarness({ syncEnabled: true });
  try {
    const f1 = h.deliver(1, 0, 1000, true);
    const f2 = h.deliver(2, 40_000, 1001, false);
    const f3 = h.deliver(3, 80_000, 1002, false);
    assert.equal(f1.closed, false);
    const f4 = h.deliver(4, 120_000, 1003, false);
    assert.equal(f1.closed, true, "oldest frame evicted when queue exceeds MAX_PRESENT_FRAMES=3");
    assert.equal(f2.closed, false);

    // Under AvSync enabled, a single rAF drains at most 1 frame (does not burst all queued frames in one VSync)
    const before = h.drawn.length;
    h.tickRaf(1010);
    assert.equal(h.drawn.length - before, 1, "AvSync mode draws at most 1 frame per rAF");
    assert.equal(h.drawn.at(-1)?.seq, 2);

    // reset() must immediately close all remaining queued frames (f3, f4)
    h.player.reset();
    assert.equal(f3.closed, true);
    assert.equal(f4.closed, true);

    // Hidden-tab watchdog: queue frames and never fire rAF -> watchdog drains within ~120ms
    const f5 = h.deliver(5, 200_000, 2000, true);
    const f6 = h.deliver(6, 240_000, 2005, false);
    assert.equal(f5.closed, false);
    assert.equal(f6.closed, false);
    await new Promise((r) => setTimeout(r, 130));
    assert.equal(f5.closed, true, "watchdog must close older queued frame when rAF is suspended");
    assert.equal(h.drawn.at(-1)?.seq, 6, "watchdog must drain latest frame to release decoder surfaces");
  } finally {
    h.cleanup();
  }
  assert.equal(h.counts().closedFrames, h.counts().createdFrames, "100% of created VideoFrames must be closed");
});
