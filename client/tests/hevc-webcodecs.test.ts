import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import { ACK_INTERVAL_MS, AckCoalescer } from "../src/lib/ack.ts";
import type { Codec, QualitySettings, SavedDevice } from "../src/lib/api.ts";
import { annexBToHvcc, codecString, hvcC, parseHevcSps } from "../src/lib/codec.ts";
import { supportsRemoteAppOs } from "../src/lib/devices.ts";
import { ipadPresetSettings, resolveIpadQuality } from "../src/lib/presets.ts";
import { VideoPlayer } from "../src/lib/video.ts";

// ───────────────────── Test helpers: spec-compliant HEVC SPS builder ─────────────────────

class BitWriter {
  private bits: number[] = [];

  writeBits(val: number, count: number) {
    for (let i = count - 1; i >= 0; i--) {
      this.bits.push((val >>> i) & 1);
    }
  }

  writeUE(val: number) {
    const codeNum = val + 1;
    const bitLen = Math.floor(Math.log2(codeNum)) + 1;
    for (let i = 0; i < bitLen - 1; i++) this.bits.push(0);
    this.writeBits(codeNum, bitLen);
  }

  toUint8Array(): Uint8Array {
    // rbsp_trailing_bits: 1 followed by 0s to byte boundary
    this.bits.push(1);
    while (this.bits.length % 8 !== 0) this.bits.push(0);
    const out = new Uint8Array(this.bits.length / 8);
    for (let i = 0; i < out.length; i++) {
      let b = 0;
      for (let j = 0; j < 8; j++) b = (b << 1) | this.bits[i * 8 + j];
      out[i] = b;
    }
    return out;
  }
}

/** Insert ITU-T H.265 emulation-prevention byte 0x03 after 0x00 0x00 when next byte is 0x00..0x03 */
function rbspToEbsp(rbsp: Uint8Array): Uint8Array {
  const out: number[] = [];
  let zeros = 0;
  for (const b of rbsp) {
    if (zeros === 2 && b <= 0x03) {
      out.push(0x03);
      zeros = 0;
    }
    out.push(b);
    zeros = b === 0 ? zeros + 1 : 0;
  }
  return new Uint8Array(out);
}

interface SyntheticSpsOpts {
  maxSubLayersMinus1?: number;
  temporalIdNesting?: number;
  profileSpace?: number;
  tierFlag?: number;
  profileIdc: number;
  compatFlags: number;
  constraintFlags: number[];
  levelIdc: number;
  chromaFormatIdc: number;
  width: number;
  height: number;
  conformanceWindow?: [number, number, number, number];
  bitDepthLumaMinus8?: number;
  bitDepthChromaMinus8?: number;
}

function buildHevcSpsNal(o: SyntheticSpsOpts): Uint8Array {
  const maxSub = o.maxSubLayersMinus1 ?? 0;
  const bw = new BitWriter();
  // sps_video_parameter_set_id(4), sps_max_sub_layers_minus1(3), sps_temporal_id_nesting_flag(1)
  bw.writeBits(0, 4);
  bw.writeBits(maxSub, 3);
  bw.writeBits(o.temporalIdNesting ?? 1, 1);
  // profile_tier_level(1, maxSub)
  bw.writeBits(o.profileSpace ?? 0, 2);
  bw.writeBits(o.tierFlag ?? 0, 1);
  bw.writeBits(o.profileIdc, 5);
  bw.writeBits((o.compatFlags >>> 16) & 0xffff, 16);
  bw.writeBits(o.compatFlags & 0xffff, 16);
  for (let i = 0; i < 6; i++) bw.writeBits(o.constraintFlags[i] ?? 0, 8);
  bw.writeBits(o.levelIdc, 8);
  if (maxSub > 0) {
    for (let i = 0; i < maxSub; i++) {
      // sub_layer_profile_present_flag[i] = 0, sub_layer_level_present_flag[i] = 1
      bw.writeBits(0, 1);
      bw.writeBits(1, 1);
    }
    for (let i = maxSub; i < 8; i++) bw.writeBits(0, 2);
    for (let i = 0; i < maxSub; i++) bw.writeBits(o.levelIdc, 8);
  }
  // sps_seq_parameter_set_id
  bw.writeUE(0);
  // chroma_format_idc
  bw.writeUE(o.chromaFormatIdc);
  if (o.chromaFormatIdc === 3) bw.writeBits(0, 1); // separate_colour_plane_flag
  bw.writeUE(o.width);
  bw.writeUE(o.height);
  if (o.conformanceWindow) {
    bw.writeBits(1, 1);
    for (const v of o.conformanceWindow) bw.writeUE(v);
  } else {
    bw.writeBits(0, 1);
  }
  bw.writeUE(o.bitDepthLumaMinus8 ?? 0);
  bw.writeUE(o.bitDepthChromaMinus8 ?? 0);

  const ebsp = rbspToEbsp(bw.toUint8Array());
  const nal = new Uint8Array(2 + ebsp.length);
  nal[0] = 33 << 1; // 0x42 (SPS_NUT = 33)
  nal[1] = 0x01;
  nal.set(ebsp, 2);
  return nal;
}

const SAMPLE_VPS = new Uint8Array([0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x99, 0xac, 0x09]);
const SAMPLE_PPS = new Uint8Array([0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40]);
const SAMPLE_PPS_V2 = new Uint8Array([0x44, 0x01, 0xc0, 0xf2, 0xf0, 0x3c, 0x90]);
const SAMPLE_AUD = new Uint8Array([0x46, 0x01, 0x10]);
const SAMPLE_IDR = new Uint8Array([0x26, 0x01, 0xaf, 0x08, 0x00, 0x00, 0x03, 0x00, 0x42]);

function packAnnexB(nals: { startCode: number[]; nal: Uint8Array }[]): Uint8Array {
  const total = nals.reduce((n, x) => n + x.startCode.length + x.nal.length, 0);
  const out = new Uint8Array(total);
  let o = 0;
  for (const x of nals) {
    out.set(x.startCode, o);
    o += x.startCode.length;
    out.set(x.nal, o);
    o += x.nal.length;
  }
  return out;
}

// ───────────────────── 1. HEVC Annex-B -> hvcC + hvc1.* codec string ─────────────────────

test("HEVC Main 4:2:0 SPS with RBSP emulation-prevention bytes produces spec-compliant hvcC and hvc1 codec string", () => {
  const sps = buildHevcSpsNal({
    profileIdc: 1,
    tierFlag: 0,
    compatFlags: 0x60000000,
    constraintFlags: [0xb0, 0x00, 0x00, 0x00, 0x00, 0x00],
    levelIdc: 153,
    chromaFormatIdc: 1,
    width: 1920,
    height: 1088,
    conformanceWindow: [0, 0, 0, 4],
    bitDepthLumaMinus8: 0,
    bitDepthChromaMinus8: 0,
  });

  // Confirm RBSP->EBSP genuinely inserted 0x00 0x00 0x03 sequences inside profile_tier_level
  let epbCount = 0;
  for (let i = 2; i + 2 < sps.length; i++) {
    if (sps[i] === 0 && sps[i + 1] === 0 && sps[i + 2] === 3) epbCount++;
  }
  assert.ok(epbCount >= 2, `expected >=2 emulation-prevention sequences in SPS, got ${epbCount}`);

  const parsed = parseHevcSps(sps);
  assert.ok(parsed);
  assert.equal(parsed.generalProfileSpace, 0);
  assert.equal(parsed.generalTierFlag, 0);
  assert.equal(parsed.generalProfileIdc, 1);
  assert.equal(parsed.generalProfileCompatibilityFlags, 0x60000000);
  assert.deepEqual(Array.from(parsed.generalConstraintIndicatorFlags), [0xb0, 0, 0, 0, 0, 0]);
  assert.equal(parsed.generalLevelIdc, 153);
  assert.equal(parsed.chromaFormatIdc, 1);
  assert.equal(parsed.bitDepthLumaMinus8, 0);
  assert.equal(parsed.bitDepthChromaMinus8, 0);

  const keyframe = packAnnexB([
    { startCode: [0, 0, 0, 1], nal: SAMPLE_AUD },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
    { startCode: [0, 0, 1], nal: sps },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS },
    { startCode: [0, 0, 1], nal: SAMPLE_IDR },
  ]);

  assert.equal(codecString("h265", keyframe), "hvc1.1.6.L153.B0");

  const conv = annexBToHvcc(keyframe);
  assert.equal(conv.codec, "hvc1.1.6.L153.B0");
  assert.deepEqual(conv.vps, SAMPLE_VPS);
  assert.deepEqual(conv.sps, sps);
  assert.deepEqual(conv.pps, SAMPLE_PPS);
  // Payload must contain only 4-byte big-endian length-prefixed IDR (VPS/SPS/PPS/AUD stripped)
  assert.deepEqual(Array.from(conv.data), [0, 0, 0, SAMPLE_IDR.length, ...SAMPLE_IDR]);

  const desc = conv.description!;
  assert.ok(desc);
  // Check 23-byte ISO/IEC 14496-15 hvcC header
  assert.equal(desc[0], 1, "configurationVersion = 1");
  assert.equal(desc[1], 0x01, "space=0, tier=0, profile_idc=1");
  assert.deepEqual(Array.from(desc.subarray(2, 6)), [0x60, 0x00, 0x00, 0x00]);
  assert.deepEqual(Array.from(desc.subarray(6, 12)), [0xb0, 0x00, 0x00, 0x00, 0x00, 0x00]);
  assert.equal(desc[12], 153, "general_level_idc = 153");
  assert.equal(desc[13], 0xf0);
  assert.equal(desc[14], 0x00);
  assert.equal(desc[15], 0xfc);
  assert.equal(desc[16], 0xfd, "chromaFormat = 1 (4:2:0)");
  assert.equal(desc[17], 0xf8, "bitDepthLumaMinus8 = 0");
  assert.equal(desc[18], 0xf8, "bitDepthChromaMinus8 = 0");
  assert.equal(desc[19], 0x00);
  assert.equal(desc[20], 0x00);
  assert.equal(desc[21], 0x0f, "numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3");
  assert.equal(desc[22], 3, "numOfArrays = 3 (VPS, SPS, PPS)");

  // Walk the 3 NALU arrays
  let o = 23;
  const expectedArrays: [number, Uint8Array][] = [
    [0x80 | 32, SAMPLE_VPS],
    [0x80 | 33, sps],
    [0x80 | 34, SAMPLE_PPS],
  ];
  for (const [headerByte, expectedNal] of expectedArrays) {
    assert.equal(desc[o++], headerByte);
    const numNalus = (desc[o++] << 8) | desc[o++];
    assert.equal(numNalus, 1);
    const nalLen = (desc[o++] << 8) | desc[o++];
    assert.equal(nalLen, expectedNal.length);
    assert.deepEqual(desc.subarray(o, o + nalLen), expectedNal);
    o += nalLen;
  }
  assert.equal(o, desc.length);
});

test("HEVC Main 4:4:4 10-bit High-tier SPS with sub-layers produces exact hvcC and hvc1.4.10.H156.BE.00.08", () => {
  const sps444 = buildHevcSpsNal({
    maxSubLayersMinus1: 2,
    temporalIdNesting: 1,
    profileSpace: 0,
    tierFlag: 1,
    profileIdc: 4,
    compatFlags: 0x08000000,
    constraintFlags: [0xbe, 0x00, 0x08, 0x00, 0x00, 0x00],
    levelIdc: 156,
    chromaFormatIdc: 3,
    width: 2388,
    height: 1668,
    bitDepthLumaMinus8: 2,
    bitDepthChromaMinus8: 2,
  });

  const keyframe = packAnnexB([
    { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
    { startCode: [0, 0, 0, 1], nal: sps444 },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_IDR },
  ]);

  assert.equal(codecString("h265", keyframe), "hvc1.4.10.H156.BE.00.08");
  const desc = hvcC(SAMPLE_VPS, sps444, SAMPLE_PPS)!;
  assert.ok(desc);
  assert.equal(desc[1], (1 << 5) | 4, "tier=1 (H), profile_idc=4");
  assert.equal(desc[12], 156);
  assert.equal(desc[16], 0xfc | 3, "chromaFormat = 3 (4:4:4)");
  assert.equal(desc[17], 0xf8 | 2, "bitDepthLumaMinus8 = 2 (10-bit)");
  assert.equal(desc[18], 0xf8 | 2, "bitDepthChromaMinus8 = 2 (10-bit)");
  assert.equal(desc[21], (3 << 3) | (1 << 2) | 3, "numTemporalLayers = 3");
});

test("HEVC delta frame conversion length-prefixes multiple slices without corrupting internal 00 00 03", () => {
  const slice1 = new Uint8Array([0x02, 0x01, 0xd0, 0x00, 0x00, 0x03, 0x00, 0x55]);
  const slice2 = new Uint8Array([0x02, 0x01, 0xd1, 0xaa, 0xbb]);
  const delta = packAnnexB([
    { startCode: [0, 0, 1], nal: slice1 },
    { startCode: [0, 0, 0, 1], nal: slice2 },
  ]);
  const conv = annexBToHvcc(delta);
  assert.equal(conv.description, undefined);
  assert.deepEqual(Array.from(conv.data), [0, 0, 0, slice1.length, ...slice1, 0, 0, 0, slice2.length, ...slice2]);
});

// ───────────────────── 2. codec.ts supportedDecoders h265 probing ─────────────────────

test("supportedDecoders tries prefer-hardware first for h265 (with hvcC description) and falls back to no-preference", async () => {
  const previous = (globalThis as any).VideoDecoder;
  try {
    // Case A: prefer-hardware succeeds directly on Safari/VideoToolbox with hvc1 L120 + hvcC
    const callsA: Array<{ codec: string; hw: string; hasDesc: boolean; opt?: boolean }> = [];
    (globalThis as any).VideoDecoder = {
      isConfigSupported: async (cfg: any) => {
        callsA.push({
          codec: cfg.codec,
          hw: cfg.hardwareAcceleration,
          hasDesc: cfg.description instanceof Uint8Array && cfg.description.length > 23,
          opt: cfg.optimizeForLatency,
        });
        return { supported: cfg.codec.startsWith("hvc1") || cfg.codec.startsWith("avc1") };
      },
    };
    const modA = await import(`../src/lib/codec.ts?probe-case=a-${Date.now()}`);
    const decsA: Codec[] = await modA.supportedDecoders();
    assert.deepEqual(decsA, ["h264", "h265"]);
    assert.deepEqual(
      callsA.filter((c) => c.codec.startsWith("hvc1") || c.codec.startsWith("hev1")),
      [{ codec: "hvc1.1.6.L120.90", hw: "prefer-hardware", hasDesc: true, opt: true }],
    );

    // Case B: prefer-hardware returns supported:false for h265, no-preference succeeds
    const callsB: Array<{ codec: string; hw: string; hasDesc: boolean; opt?: boolean }> = [];
    (globalThis as any).VideoDecoder = {
      isConfigSupported: async (cfg: any) => {
        callsB.push({
          codec: cfg.codec,
          hw: cfg.hardwareAcceleration,
          hasDesc: cfg.description instanceof Uint8Array && cfg.description.length > 23,
          opt: cfg.optimizeForLatency,
        });
        if (cfg.hardwareAcceleration === "prefer-hardware") return { supported: false };
        return { supported: cfg.codec.startsWith("hvc1") || cfg.codec.startsWith("avc1") };
      },
    };
    const modB = await import(`../src/lib/codec.ts?probe-case=b-${Date.now()}`);
    const decsB: Codec[] = await modB.supportedDecoders();
    assert.deepEqual(decsB, ["h264", "h265"]);
    const hevcB = callsB.filter((c) => c.codec.startsWith("hvc1") || c.codec.startsWith("hev1"));
    assert.ok(hevcB.some((c) => c.hw === "prefer-hardware"));
    assert.deepEqual(hevcB.at(-1), {
      codec: "hvc1.1.6.L120.90",
      hw: "no-preference",
      hasDesc: true,
      opt: true,
    });
    // AV1 must NOT fall back to software no-preference
    const av1B = callsB.filter((c) => c.codec.startsWith("av01"));
    assert.ok(av1B.length >= 1 && av1B.every((c) => c.hw === "prefer-hardware"));
  } finally {
    (globalThis as any).VideoDecoder = previous;
  }
});

test("supportedDecoders and supportedChroma444 detect HEVC on iPadOS Safari mocks rejecting bare hvc1, L153, and optimizeForLatency", async () => {
  const previous = (globalThis as any).VideoDecoder;
  try {
    // Subcase 1: iPadOS Safari rejects bare hvc1 (no hvcC description), rejects L153, and rejects/throws on optimizeForLatency:true
    const seen1: any[] = [];
    (globalThis as any).VideoDecoder = {
      isConfigSupported: async (cfg: any) => {
        seen1.push(cfg);
        if (cfg.optimizeForLatency === true) {
          if (cfg.codec.startsWith("hvc1")) throw new TypeError("optimizeForLatency unsupported");
          return { supported: false };
        }
        if (cfg.codec.startsWith("avc1")) return { supported: true };
        if (cfg.codec.startsWith("hvc1.")) {
          if (cfg.codec.includes("L153")) return { supported: false };
          const d = cfg.description;
          const validHvcc = d instanceof Uint8Array && d.length > 23 && d[0] === 1 && d[12] === 120 && d[22] === 3;
          return { supported: validHvcc };
        }
        return { supported: false };
      },
    };
    const mod1 = await import(`../src/lib/codec.ts?ipad-safari-1-${Date.now()}`);
    assert.deepEqual(await mod1.supportedDecoders(), ["h264", "h265"]);
    assert.equal(await mod1.supportedChroma444(), true);
    const winningMain = seen1.find(
      (c) => c.codec === "hvc1.1.6.L120.90" && c.optimizeForLatency === undefined && c.description instanceof Uint8Array,
    );
    assert.ok(winningMain, "expected hvc1.1.6.L120.90 with valid hvcC and without optimizeForLatency");
    assert.equal(winningMain.hardwareAcceleration, "prefer-hardware");
    assert.equal(winningMain.description[16] & 0x03, 1, "Main 4:2:0 hvcC chromaFormat = 1");

    const winning444 = seen1.find(
      (c) => c.codec.startsWith("hvc1.4.") && c.optimizeForLatency === undefined && c.description instanceof Uint8Array,
    );
    assert.ok(winning444, "expected Main 4:4:4 hvc1.4.* with valid hvcC and without optimizeForLatency");
    assert.equal(winning444.description[16] & 0x03, 3, "Main 4:4:4 hvcC chromaFormat = 3");

    // Subcase 2: Browser rejects out-of-band hvc1.* but accepts in-band hev1.1.6.L120.90
    (globalThis as any).VideoDecoder = {
      isConfigSupported: async (cfg: any) => {
        if (cfg.codec.startsWith("avc1")) return { supported: true };
        if (cfg.codec === "hev1.1.6.L120.90" && !cfg.description && cfg.hardwareAcceleration === "prefer-hardware") {
          return { supported: true };
        }
        return { supported: false };
      },
    };
    const mod2 = await import(`../src/lib/codec.ts?ipad-safari-2-${Date.now()}`);
    assert.deepEqual(await mod2.supportedDecoders(), ["h264", "h265"]);
  } finally {
    (globalThis as any).VideoDecoder = previous;
  }
});

// ───────────────────── 3. video.ts HEVC hvcC + prefer-hardware + reconfigure ─────────────────────

test("VideoPlayer decodes HEVC as hvc1+hvcC with prefer-hardware and reconfigures only when hvcC changes", () => {
  const prevDecoder = (globalThis as any).VideoDecoder;
  const prevChunk = (globalThis as any).EncodedVideoChunk;
  const decoders: any[] = [];
  const configured: any[] = [];
  const decodedChunks: any[] = [];

  class MockVideoDecoder {
    static isConfigSupported = async () => ({ supported: true });
    state = "unconfigured";
    decodeQueueSize = 0;
    callbacks: any;
    constructor(cb: any) {
      this.callbacks = cb;
      decoders.push(this);
    }
    configure(cfg: any) {
      configured.push(cfg);
      this.state = "configured";
    }
    decode(chunk: any) {
      decodedChunks.push(chunk);
    }
    close() {
      this.state = "closed";
    }
  }
  (globalThis as any).VideoDecoder = MockVideoDecoder;
  (globalThis as any).EncodedVideoChunk = class {
    type: string;
    timestamp: number;
    data: Uint8Array;
    constructor(init: any) {
      this.type = init.type;
      this.timestamp = init.timestamp;
      this.data = new Uint8Array(init.data);
    }
  };

  const player = new VideoPlayer({
    canvas: { width: 0, height: 0 } as any,
    ctx: { drawImage() {} } as any,
    sync: { onVideo: (_h: number, now: number) => now } as any,
    requestKeyframe() {},
    unsupported() {
      throw new Error("unexpected unsupported");
    },
    recovered() {},
    resized() {},
  });

  try {
    const sps1 = buildHevcSpsNal({
      profileIdc: 1,
      compatFlags: 0x60000000,
      constraintFlags: [0xb0, 0, 0, 0, 0, 0],
      levelIdc: 153,
      chromaFormatIdc: 1,
      width: 2388,
      height: 1668,
    });
    const key1 = packAnnexB([
      { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
      { startCode: [0, 0, 0, 1], nal: sps1 },
      { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS },
      { startCode: [0, 0, 0, 1], nal: SAMPLE_IDR },
    ]);
    const delta = packAnnexB([{ startCode: [0, 0, 0, 1], nal: new Uint8Array([0x02, 0x01, 0xd0, 0x11]) }]);

    player.push({ seq: 1, key: true, codec: "h265", width: 2388, height: 1668, captureUs: 0 }, key1);
    assert.equal(configured.length, 1);
    assert.equal(configured[0].codec, "hvc1.1.6.L153.B0");
    assert.equal(configured[0].hardwareAcceleration, "prefer-hardware");
    assert.equal(configured[0].optimizeForLatency, true);
    assert.ok(configured[0].description instanceof Uint8Array);
    assert.equal(configured[0].description[0], 1);
    assert.deepEqual(Array.from(decodedChunks[0].data), [0, 0, 0, SAMPLE_IDR.length, ...SAMPLE_IDR]);

    // Delta frame must also be length-prefixed
    player.push({ seq: 2, key: false, codec: "h265", width: 2388, height: 1668, captureUs: 16_000 }, delta);
    assert.equal(configured.length, 1);
    assert.deepEqual(Array.from(decodedChunks[1].data), [0, 0, 0, 4, 0x02, 0x01, 0xd0, 0x11]);

    // Identical keyframe (same VPS/SPS/PPS) must NOT reconfigure
    player.push({ seq: 3, key: true, codec: "h265", width: 2388, height: 1668, captureUs: 32_000 }, key1);
    assert.equal(configured.length, 1);

    // Keyframe with changed PPS (hvcC changed) MUST close old decoder and reconfigure
    const key2 = packAnnexB([
      { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
      { startCode: [0, 0, 0, 1], nal: sps1 },
      { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS_V2 },
      { startCode: [0, 0, 0, 1], nal: SAMPLE_IDR },
    ]);
    player.push({ seq: 4, key: true, codec: "h265", width: 2388, height: 1668, captureUs: 48_000 }, key2);
    assert.equal(configured.length, 2);
    assert.equal(decoders[0].state, "closed");
    assert.equal(decoders[1].state, "configured");
    assert.notDeepEqual(configured[0].description, configured[1].description);
  } finally {
    player.dispose();
    (globalThis as any).VideoDecoder = prevDecoder;
    (globalThis as any).EncodedVideoChunk = prevChunk;
  }
});

test("VideoPlayer gracefully falls back from prefer-hardware to no-preference on configure or isConfigSupported rejection", async () => {
  const prevDecoder = (globalThis as any).VideoDecoder;
  const prevChunk = (globalThis as any).EncodedVideoChunk;
  const sps = buildHevcSpsNal({
    profileIdc: 1,
    compatFlags: 0x60000000,
    constraintFlags: [0xb0, 0, 0, 0, 0, 0],
    levelIdc: 153,
    chromaFormatIdc: 1,
    width: 1920,
    height: 1080,
  });
  const keyframe = packAnnexB([
    { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
    { startCode: [0, 0, 0, 1], nal: sps },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_IDR },
  ]);

  try {
    // Subcase 1: synchronous configure() throws on prefer-hardware, accepts no-preference
    const hwAttempts1: string[] = [];
    let unsupportedCount = 0;
    (globalThis as any).VideoDecoder = class {
      state = "unconfigured";
      decodeQueueSize = 0;
      constructor(_cb: any) {}
      configure(cfg: any) {
        hwAttempts1.push(cfg.hardwareAcceleration);
        if (cfg.hardwareAcceleration === "prefer-hardware") throw new Error("hw rejected");
        this.state = "configured";
      }
      decode() {}
      close() {
        this.state = "closed";
      }
    };
    (globalThis as any).EncodedVideoChunk = class {
      constructor(_init: any) {}
    };
    const p1 = new VideoPlayer({
      canvas: { width: 0, height: 0 } as any,
      ctx: { drawImage() {} } as any,
      sync: { onVideo: (_h: number, now: number) => now } as any,
      requestKeyframe() {},
      unsupported() {
        unsupportedCount++;
      },
      recovered() {},
      resized() {},
    });
    p1.push({ seq: 1, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 0 }, keyframe);
    assert.deepEqual(hwAttempts1, ["prefer-hardware", "no-preference"]);
    assert.equal(unsupportedCount, 0);
    p1.dispose();

    // Subcase 2: isConfigSupported rejects prefer-hardware asynchronously before first output frame
    const hwAttempts2: string[] = [];
    let keyRequests = 0;
    (globalThis as any).VideoDecoder = class {
      static isConfigSupported = async (cfg: any) => ({
        supported: cfg.hardwareAcceleration !== "prefer-hardware",
      });
      state = "unconfigured";
      decodeQueueSize = 0;
      constructor(_cb: any) {}
      configure(cfg: any) {
        hwAttempts2.push(cfg.hardwareAcceleration);
        this.state = "configured";
      }
      decode() {}
      close() {
        this.state = "closed";
      }
    };
    const p2 = new VideoPlayer({
      canvas: { width: 0, height: 0 } as any,
      ctx: { drawImage() {} } as any,
      sync: { onVideo: (_h: number, now: number) => now } as any,
      requestKeyframe() {
        keyRequests++;
      },
      unsupported() {
        throw new Error("should fall back to no-preference before declaring unsupported");
      },
      recovered() {},
      resized() {},
    });
    p2.push({ seq: 1, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 0 }, keyframe);
    await new Promise((r) => setTimeout(r, 0));
    assert.equal(keyRequests, 1);
    p2.push({ seq: 2, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 16_000 }, keyframe);
    assert.deepEqual(hwAttempts2, ["prefer-hardware", "no-preference"]);
    p2.dispose();
  } finally {
    (globalThis as any).VideoDecoder = prevDecoder;
    (globalThis as any).EncodedVideoChunk = prevChunk;
  }
});

test("VideoPlayer falls back cleanly when VideoDecoder rejects optimizeForLatency:true on hvc1 + hvcC", async () => {
  const prevDecoder = (globalThis as any).VideoDecoder;
  const prevChunk = (globalThis as any).EncodedVideoChunk;
  const sps = buildHevcSpsNal({
    profileIdc: 1,
    compatFlags: 0x60000000,
    constraintFlags: [0x90, 0, 0, 0, 0, 0],
    levelIdc: 120,
    chromaFormatIdc: 1,
    width: 1920,
    height: 1080,
  });
  const keyframe = packAnnexB([
    { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
    { startCode: [0, 0, 0, 1], nal: sps },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_IDR },
  ]);

  try {
    (globalThis as any).EncodedVideoChunk = class {
      constructor(_init: any) {}
    };

    // Subcase A: synchronous configure() throws whenever optimizeForLatency:true, accepts prefer-hardware without it
    const attemptsA: Array<{ opt?: boolean; hw: string }> = [];
    let unsupportedA = 0;
    (globalThis as any).VideoDecoder = class {
      state = "unconfigured";
      decodeQueueSize = 0;
      constructor(_cb: any) {}
      configure(cfg: any) {
        attemptsA.push({ opt: cfg.optimizeForLatency, hw: cfg.hardwareAcceleration });
        if (cfg.optimizeForLatency === true) throw new Error("optimizeForLatency rejected");
        this.state = "configured";
      }
      decode() {}
      close() {
        this.state = "closed";
      }
    };
    const pA = new VideoPlayer({
      canvas: { width: 0, height: 0 } as any,
      ctx: { drawImage() {} } as any,
      sync: { onVideo: (_h: number, now: number) => now } as any,
      requestKeyframe() {},
      unsupported() {
        unsupportedA++;
      },
      recovered() {},
      resized() {},
    });
    pA.push({ seq: 1, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 0 }, keyframe);
    assert.deepEqual(attemptsA, [
      { opt: true, hw: "prefer-hardware" },
      { opt: true, hw: "no-preference" },
      { opt: undefined, hw: "prefer-hardware" },
    ]);
    assert.equal(unsupportedA, 0);
    pA.dispose();

    // Subcase B: isConfigSupported asynchronously rejects optimizeForLatency:true and accepts prefer-hardware without it
    const attemptsB: Array<{ opt?: boolean; hw: string; hasDesc: boolean }> = [];
    let keyReqsB = 0;
    (globalThis as any).VideoDecoder = class {
      static isConfigSupported = async (cfg: any) => ({
        supported: cfg.optimizeForLatency !== true && cfg.description instanceof Uint8Array,
      });
      state = "unconfigured";
      decodeQueueSize = 0;
      constructor(_cb: any) {}
      configure(cfg: any) {
        attemptsB.push({
          opt: cfg.optimizeForLatency,
          hw: cfg.hardwareAcceleration,
          hasDesc: cfg.description instanceof Uint8Array,
        });
        this.state = "configured";
      }
      decode() {}
      close() {
        this.state = "closed";
      }
    };
    const pB = new VideoPlayer({
      canvas: { width: 0, height: 0 } as any,
      ctx: { drawImage() {} } as any,
      sync: { onVideo: (_h: number, now: number) => now } as any,
      requestKeyframe() {
        keyReqsB++;
      },
      unsupported() {
        throw new Error("should fall back to non-optimizeForLatency before reporting unsupported");
      },
      recovered() {},
      resized() {},
    });
    pB.push({ seq: 1, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 0 }, keyframe);
    await new Promise((r) => setTimeout(r, 0));
    assert.equal(keyReqsB, 1);
    pB.push({ seq: 2, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 16_000 }, keyframe);
    assert.deepEqual(attemptsB, [
      { opt: true, hw: "prefer-hardware", hasDesc: true },
      { opt: undefined, hw: "prefer-hardware", hasDesc: true },
    ]);
    pB.dispose();

    // Subcase C: rejects optimizeForLatency:true and prefer-hardware, accepts no-preference without optimizeForLatency
    const attemptsC: Array<{ opt?: boolean; hw: string }> = [];
    let unsupportedC = 0;
    (globalThis as any).VideoDecoder = class {
      state = "unconfigured";
      decodeQueueSize = 0;
      constructor(_cb: any) {}
      configure(cfg: any) {
        attemptsC.push({ opt: cfg.optimizeForLatency, hw: cfg.hardwareAcceleration });
        if (cfg.optimizeForLatency === true || cfg.hardwareAcceleration === "prefer-hardware") {
          throw new Error("rejected");
        }
        this.state = "configured";
      }
      decode() {}
      close() {
        this.state = "closed";
      }
    };
    const pC = new VideoPlayer({
      canvas: { width: 0, height: 0 } as any,
      ctx: { drawImage() {} } as any,
      sync: { onVideo: (_h: number, now: number) => now } as any,
      requestKeyframe() {},
      unsupported() {
        unsupportedC++;
      },
      recovered() {},
      resized() {},
    });
    pC.push({ seq: 1, key: true, codec: "h265", width: 1920, height: 1080, captureUs: 0 }, keyframe);
    assert.deepEqual(attemptsC, [
      { opt: true, hw: "prefer-hardware" },
      { opt: true, hw: "no-preference" },
      { opt: undefined, hw: "prefer-hardware" },
      { opt: undefined, hw: "no-preference" },
    ]);
    assert.equal(unsupportedC, 0);
    pC.dispose();
  } finally {
    (globalThis as any).VideoDecoder = prevDecoder;
    (globalThis as any).EncodedVideoChunk = prevChunk;
  }
});

// ───────────────────── 3b. Remote Application OS gate (Windows & macOS) ─────────────────────

test("supportsRemoteAppOs enables Windows and macOS devices while rejecting Android and Linux", () => {
  for (const os of [
    "Windows 11",
    "Windows 10 Pro",
    "windows",
    "macOS 15.3",
    "macOS",
    "Mac OS X 10.15",
    "OS X",
    "Darwin 24.1.0",
  ]) {
    assert.equal(supportsRemoteAppOs(os), true, `expected true for ${os}`);
  }
  for (const os of ["Android 15", "Android", "Linux", "Ubuntu 24.04", "Debian 12", "Fedora 41", ""]) {
    assert.equal(supportsRemoteAppOs(os), false, `expected false for ${os}`);
  }
});

// ───────────────────── 4. web.ts localStorage persistence & corrupt-JSON resilience ─────────────────────

function webStorageHarness(lsImpl: unknown) {
  const source = fs
    .readFileSync(new URL("../src/lib/backend/web.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") + "\nglobalThis.WebConsole = WebConsole;";
  const sandbox: any = {
    localStorage: lsImpl,
    document: { hasFocus: () => true },
    navigator: { clipboard: {} },
    ConsoleLink: class {},
  };
  vm.runInNewContext(js, sandbox);
  return Object.create(sandbox.WebConsole.prototype) as {
    loadDevices(): Promise<SavedDevice[] | null>;
    saveDevices(devices: SavedDevice[]): Promise<void>;
  };
}

test("web.ts loadDevices/saveDevices persists across reloads and handles corrupt JSON / Safari Private Mode", async () => {
  const store = new Map<string, string>();
  const ls = {
    getItem: (k: string) => store.get(k) ?? null,
    setItem: (k: string, v: string) => {
      store.set(k, v);
    },
  };
  const backend = webStorageHarness(ls);

  // Empty localStorage returns [] (not null, so actions.ts marks devicesSaved=true)
  const clone = (v: unknown) => JSON.parse(JSON.stringify(v));
  assert.deepEqual(clone(await backend.loadDevices()), []);

  const device: SavedDevice = {
    code: "482913",
    alias: "Mac Studio",
    name: "Mac-Studio",
    os: "macOS",
    resume: [1, 2, 3, 4],
    lastUsed: 1700000000000,
    quality: { fps: 60, bitrateKbps: 25000, maxShort: 0, adaptive: true, codec: "h265" },
    hostKey: "ab".repeat(32),
  };
  await backend.saveDevices([device]);
  assert.deepEqual(clone(await backend.loadDevices()), [device]);

  // Corrupt JSON degrades to [] cleanly
  store.set("airhand_web_devices_v1", "{not valid json");
  assert.deepEqual(clone(await backend.loadDevices()), []);

  // Non-array JSON degrades to [] cleanly
  store.set("airhand_web_devices_v1", JSON.stringify({ code: "482913" }));
  assert.deepEqual(clone(await backend.loadDevices()), []);

  // Mixed array filters out malformed entries while keeping valid ones
  store.set(
    "airhand_web_devices_v1",
    JSON.stringify([
      device,
      { code: 123, name: "bad" },
      { ...device, code: "111222", quality: { fps: -1, bitrateKbps: 1000, maxShort: 0, adaptive: true, codec: "h264" } },
      null,
    ]),
  );
  assert.deepEqual(clone(await backend.loadDevices()), [device]);

  // Safari Private Mode / QuotaExceededError: loadDevices returns null, saveDevices never throws
  const blocked = webStorageHarness({
    getItem: () => {
      throw new Error("SecurityError");
    },
    setItem: () => {
      throw new Error("QuotaExceededError");
    },
  });
  assert.equal(await blocked.loadDevices(), null);
  await assert.doesNotReject(() => blocked.saveDevices([device]));
});

// ───────────────────── 5. 1ms AckCoalescer ─────────────────────

test("AckCoalescer uses 1ms interval so 60fps/120fps frames never stall 8ms", () => {
  assert.equal(ACK_INTERVAL_MS, 1);
  let now = 0;
  let timers: { at: number; fn: () => void; id: number }[] = [];
  let next = 1;
  const clock = {
    now: () => now,
    setTimeout: (fn: () => void, ms: number) => {
      const id = next++;
      timers.push({ at: now + ms, fn, id });
      return id;
    },
    clearTimeout: (id: unknown) => {
      timers = timers.filter((t) => t.id !== id);
    },
  };
  const advance = (ms: number) => {
    now += ms;
    const due = timers.filter((t) => t.at <= now);
    timers = timers.filter((t) => t.at > now);
    for (const t of due) t.fn();
  };

  const sent: number[] = [];
  const acks = new AckCoalescer((s) => sent.push(s), clock);
  acks.push(1);
  assert.deepEqual(sent, [1]);
  // Sub-millisecond burst coalesces and flushes at 1ms (not 8ms)
  acks.push(2);
  acks.push(3);
  assert.deepEqual(sent, [1]);
  advance(1);
  assert.deepEqual(sent, [1, 3]);
  // 120fps (8.3ms) and 60fps (16.6ms) frames ACK immediately without scheduling a timer
  advance(8.3);
  acks.push(4);
  advance(16.6);
  acks.push(5);
  assert.deepEqual(sent, [1, 3, 4, 5]);
  assert.equal(timers.length, 0);
});

// ───────────────────── 6. iPad 60fps Retina default vs saved device quality ─────────────────────

test("ipadPresetSettings defaults to 60fps 25Mbps native Retina and resolveIpadQuality respects saved settings", () => {
  assert.deepEqual(ipadPresetSettings("h265"), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // No saved quality -> iPad 60fps Retina default
  assert.deepEqual(resolveIpadQuality(null, ["h264", "h265"], "h265"), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // Legacy unpinned saved quality with h264 -> auto-upgrades to best supported codec (h265)
  const savedLegacy: QualitySettings = {
    fps: 30,
    bitrateKbps: 12000,
    maxShort: 1440,
    adaptive: false,
    codec: "h264",
  };
  assert.deepEqual(resolveIpadQuality(savedLegacy, ["h264", "h265"], "h265"), {
    ...savedLegacy,
    codec: "h265",
  });

  // Explicitly pinned saved quality with supported codec -> respected verbatim
  const savedPinned: QualitySettings = {
    ...savedLegacy,
    codecPinned: true,
  };
  assert.deepEqual(resolveIpadQuality(savedPinned, ["h264", "h265"], "h265"), savedPinned);

  // Saved quality whose pinned codec is unavailable on current browser -> keeps user parameters with valid fallback codec & unpins
  const savedAv1: QualitySettings = {
    fps: 60,
    bitrateKbps: 40000,
    maxShort: 0,
    adaptive: true,
    codec: "av1",
    codecPinned: true,
  };
  assert.deepEqual(resolveIpadQuality(savedAv1, ["h264", "h265"], "h265"), {
    fps: 60,
    bitrateKbps: 40000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
});

// ───────────────────── 7. console-worker stale WebSocket closure & guards ─────────────────────

test("console-worker closes superseded WebSocket and ignores stale socket callbacks", () => {
  const source = fs
    .readFileSync(new URL("../src/lib/console-worker.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/import\.meta\.env\.DEV/g, "false");
  const js = stripTypeScriptTypes(source).replace(/\bexport\s+/g, "");

  const posted: any[] = [];
  const sockets: any[] = [];
  class MockWS {
    static OPEN = 1;
    url: string;
    binaryType = "";
    readyState = 1;
    bufferedAmount = 0;
    onopen: (() => void) | null = null;
    onmessage: ((e: any) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: ((e: any) => void) | null = null;
    closedWith: [number, string] | null = null;
    constructor(url: string) {
      this.url = url;
      sockets.push(this);
    }
    close(code: number, reason: string) {
      this.closedWith = [code, reason];
    }
    send() {}
  }

  const workerSelf: any = {
    onmessage: null,
    postMessage(msg: any) {
      posted.push(msg);
    },
  };
  const sandbox: any = {
    self: workerSelf,
    WebSocket: MockWS,
    setInterval: () => 1,
    setTimeout,
    clearTimeout,
    performance,
    AckCoalescer,
    ackMessage: () => new ArrayBuffer(10),
    AudioStream: class {},
    AvSync: class {},
    MicEncoder: class {},
    VideoPlayer: class {},
    media: { VIDEO: 1, AUDIO: 2, CURSOR: 3 },
  };
  vm.runInNewContext(js, sandbox);

  // Open first WebSocket
  workerSelf.onmessage({ data: { t: "open", url: "wss://host:18443/ws?n=1" } });
  assert.equal(sockets.length, 1);
  const ws1 = sockets[0];
  const staleOpen = ws1.onopen!;
  const staleMessage = ws1.onmessage!;
  const staleClose = ws1.onclose!;

  // Open second WebSocket before first closes -> first must be cleanly closed and detached
  workerSelf.onmessage({ data: { t: "open", url: "wss://host:18443/ws?n=2" } });
  assert.equal(sockets.length, 2);
  const ws2 = sockets[1];
  assert.deepEqual(ws1.closedWith, [1000, "superseded"]);
  assert.equal(ws1.onopen, null);
  assert.equal(ws1.onmessage, null);
  assert.equal(ws1.onclose, null);
  assert.equal(ws1.onerror, null);

  // Even if stale callbacks were already queued before nulling, ws !== s guards must block them
  staleOpen();
  staleMessage({ data: '{"stale":true}' });
  staleClose();
  assert.deepEqual(posted, []);

  // Active ws2 still delivers open, text, and close normally
  ws2.onopen!();
  ws2.onmessage!({ data: '{"ok":true}' });
  ws2.onclose!();
  assert.deepEqual(JSON.parse(JSON.stringify(posted)), [{ t: "open" }, { t: "text", text: '{"ok":true}' }, { t: "closed" }]);
});

test("annexBToHvcc strips Windows HW encoder EOS (36), EOB (37), and FD_NUT filler (38) NALUs alongside AUD (35)", () => {
  const sps = buildHevcSpsNal({
    profileIdc: 1,
    compatFlags: 0x60000000,
    constraintFlags: [0xb0, 0, 0, 0, 0, 0],
    levelIdc: 153,
    chromaFormatIdc: 1,
    width: 1920,
    height: 1080,
  });
  const eos = new Uint8Array([36 << 1, 0x01]);
  const eob = new Uint8Array([37 << 1, 0x01]);
  const fdNut = new Uint8Array([38 << 1, 0x01, 0xff, 0xff, 0x80]);
  const prefixSei = new Uint8Array([39 << 1, 0x01, 0x05, 0x01, 0xaa]);
  const au = packAnnexB([
    { startCode: [0, 0, 0, 1], nal: SAMPLE_AUD },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_VPS },
    { startCode: [0, 0, 0, 1], nal: sps },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_PPS },
    { startCode: [0, 0, 0, 1], nal: prefixSei },
    { startCode: [0, 0, 0, 1], nal: SAMPLE_IDR },
    { startCode: [0, 0, 0, 1], nal: fdNut },
    { startCode: [0, 0, 0, 1], nal: eos },
    { startCode: [0, 0, 0, 1], nal: eob },
  ]);
  const res = annexBToHvcc(au);
  assert.ok(res.description instanceof Uint8Array);
  // Parse length-prefixed NALUs in output payload: only prefixSei (39) and IDR (19) remain.
  const keptTypes: number[] = [];
  let o = 0;
  while (o + 4 <= res.data.length) {
    const len =
      ((res.data[o] << 24) | (res.data[o + 1] << 16) | (res.data[o + 2] << 8) | res.data[o + 3]) >>> 0;
    const nal = res.data.subarray(o + 4, o + 4 + len);
    keptTypes.push((nal[0] >> 1) & 0x3f);
    o += 4 + len;
  }
  assert.equal(o, res.data.length);
  assert.deepEqual(keptTypes, [39, 19]);
});
