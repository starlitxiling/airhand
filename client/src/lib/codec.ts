// WebCodecs 解码配置：根据码流生成 codec 字符串，并探测本机支持的硬件解码格式。
import type { Codec } from "./api";

/** 在 Annex-B 码流中找到第一个指定类型的 NAL，返回 NAL 头之后的字节 */
function findNal(data: Uint8Array, want: (header: number) => boolean): Uint8Array | null {
  for (let i = 0; i + 3 < data.length; i++) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1) {
      const h = data[i + 3];
      if (want(h)) return data.subarray(i + 3);
      i += 2;
    }
  }
  return null;
}

const hex2 = (v: number) => v.toString(16).padStart(2, "0");

/** 从 HEVC SPS NAL 读取 general_profile_idc（去掉 00 00 03 防竞争字节）；4 = Range Extensions / Main 4:4:4 */
function hevcProfileIdc(keyframe: Uint8Array): number | null {
  const sps = findNal(keyframe, (h) => ((h >> 1) & 0x3f) === 33);
  if (!sps || sps.length < 4) return null;
  // 去掉防竞争字节 00 00 03，取前 4 字节（2 字节 NAL 头 + 1 字节 vps/sublayers + 1 字节 profile_idc）
  const rbsp: number[] = [];
  for (let i = 0; i < sps.length && rbsp.length < 4; i++) {
    if (i >= 2 && sps[i] === 3 && sps[i - 1] === 0 && sps[i - 2] === 0) continue;
    rbsp.push(sps[i]);
  }
  return rbsp.length >= 4 ? rbsp[3] & 0x1f : null;
}

/** 去除 EBSP 中的防竞争字节（0x00 0x00 0x03 → 0x00 0x00）得到 RBSP */
function ebspToRbsp(payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(payload.length);
  let o = 0;
  let zeros = 0;
  for (let i = 0; i < payload.length; i++) {
    const b = payload[i];
    if (zeros >= 2 && b === 0x03) {
      zeros = 0;
      continue;
    }
    out[o++] = b;
    zeros = b === 0 ? zeros + 1 : 0;
  }
  return out.subarray(0, o);
}

/** 位流读取器（大端位序 + 无符号 Exp-Golomb ue(v)） */
class BitReader {
  private readonly buf: Uint8Array;
  private bitPos: number;
  overflow = false;

  constructor(buf: Uint8Array, byteOffset = 0) {
    this.buf = buf;
    this.bitPos = byteOffset * 8;
  }

  readBits(n: number): number {
    if (n <= 0) return 0;
    if (this.bitPos + n > this.buf.length * 8) {
      this.overflow = true;
      this.bitPos = this.buf.length * 8;
      return 0;
    }
    let val = 0;
    for (let i = 0; i < n; i++) {
      const byteIdx = this.bitPos >>> 3;
      const bitIdx = 7 - (this.bitPos & 7);
      val = val * 2 + ((this.buf[byteIdx] >>> bitIdx) & 1);
      this.bitPos++;
    }
    return val;
  }

  skipBits(n: number): void {
    if (n <= 0) return;
    if (this.bitPos + n > this.buf.length * 8) {
      this.overflow = true;
      this.bitPos = this.buf.length * 8;
      return;
    }
    this.bitPos += n;
  }

  readUE(): number {
    let leadingZeros = 0;
    while (!this.overflow && this.readBits(1) === 0) {
      leadingZeros++;
      if (leadingZeros > 31) {
        this.overflow = true;
        return 0;
      }
    }
    if (this.overflow || leadingZeros === 0) return 0;
    const suffix = this.readBits(leadingZeros);
    if (this.overflow) return 0;
    return 2 ** leadingZeros - 1 + suffix;
  }
}

export interface HevcSpsInfo {
  spsMaxSubLayersMinus1: number;
  spsTemporalIdNestingFlag: number;
  generalProfileSpace: number;
  generalTierFlag: number;
  generalProfileIdc: number;
  generalProfileCompatibilityFlags: number;
  generalConstraintIndicatorFlags: Uint8Array;
  generalLevelIdc: number;
  chromaFormatIdc: number;
  bitDepthLumaMinus8: number;
  bitDepthChromaMinus8: number;
}

/**
 * 解析 HEVC SPS NAL（不含起始码，包含 2 字节 NAL 头）的 profile_tier_level 与色度/位深信息。
 * 严格按 ITU-T H.265 7.3.2.2.1 / 7.3.3 剥离防竞争字节后逐位解码。
 */
export function parseHevcSps(spsNal: Uint8Array): HevcSpsInfo | null {
  if (spsNal.length < 2 || ((spsNal[0] >> 1) & 0x3f) !== 33) return null;
  const rbsp = ebspToRbsp(spsNal.subarray(2));
  // 1 字节 (vps_id + max_sub_layers_minus1 + temporal_id_nesting) + 12 字节 general profile_tier_level
  if (rbsp.length < 13) return null;

  const spsMaxSubLayersMinus1 = (rbsp[0] >> 1) & 0x07;
  const spsTemporalIdNestingFlag = rbsp[0] & 0x01;
  const generalProfileSpace = (rbsp[1] >> 6) & 0x03;
  const generalTierFlag = (rbsp[1] >> 5) & 0x01;
  const generalProfileIdc = rbsp[1] & 0x1f;
  const generalProfileCompatibilityFlags =
    ((rbsp[2] << 24) | (rbsp[3] << 16) | (rbsp[4] << 8) | rbsp[5]) >>> 0;
  const generalConstraintIndicatorFlags = rbsp.slice(6, 12);
  const generalLevelIdc = rbsp[12];

  let chromaFormatIdc = generalProfileIdc === 4 ? 3 : 1;
  let bitDepthLumaMinus8 = 0;
  let bitDepthChromaMinus8 = 0;

  const reader = new BitReader(rbsp, 13);
  if (spsMaxSubLayersMinus1 > 0) {
    const subProfilePresent: number[] = [];
    const subLevelPresent: number[] = [];
    for (let i = 0; i < spsMaxSubLayersMinus1; i++) {
      subProfilePresent.push(reader.readBits(1));
      subLevelPresent.push(reader.readBits(1));
    }
    reader.skipBits((8 - spsMaxSubLayersMinus1) * 2);
    for (let i = 0; i < spsMaxSubLayersMinus1; i++) {
      if (subProfilePresent[i]) reader.skipBits(88);
      if (subLevelPresent[i]) reader.skipBits(8);
    }
  }

  // sps_seq_parameter_set_id
  reader.readUE();
  const parsedChroma = reader.readUE();
  if (parsedChroma === 3) {
    // separate_colour_plane_flag
    reader.skipBits(1);
  }
  // pic_width_in_luma_samples, pic_height_in_luma_samples
  reader.readUE();
  reader.readUE();
  const conformanceWindowFlag = reader.readBits(1);
  if (conformanceWindowFlag === 1) {
    reader.readUE();
    reader.readUE();
    reader.readUE();
    reader.readUE();
  }
  const parsedBitDepthLuma = reader.readUE();
  const parsedBitDepthChroma = reader.readUE();

  if (!reader.overflow) {
    if (parsedChroma >= 0 && parsedChroma <= 3) chromaFormatIdc = parsedChroma;
    if (parsedBitDepthLuma >= 0 && parsedBitDepthLuma <= 7) bitDepthLumaMinus8 = parsedBitDepthLuma;
    if (parsedBitDepthChroma >= 0 && parsedBitDepthChroma <= 7) bitDepthChromaMinus8 = parsedBitDepthChroma;
  }

  return {
    spsMaxSubLayersMinus1,
    spsTemporalIdNestingFlag,
    generalProfileSpace,
    generalTierFlag,
    generalProfileIdc,
    generalProfileCompatibilityFlags,
    generalConstraintIndicatorFlags,
    generalLevelIdc,
    chromaFormatIdc,
    bitDepthLumaMinus8,
    bitDepthChromaMinus8,
  };
}

function reverseBits32(v: number): number {
  let r = 0;
  for (let i = 0; i < 32; i++) {
    r = (r << 1) | ((v >>> i) & 1);
  }
  return r >>> 0;
}

const HEVC_PROFILE_SPACE = ["", "A", "B", "C"] as const;

/** 按 ISO/IEC 14496-15 Annex E.3 生成 WebCodecs `hvc1.*` codec 字符串 */
function formatHevcCodecString(info: HevcSpsInfo): string {
  const space = HEVC_PROFILE_SPACE[info.generalProfileSpace & 0x03];
  const compat = reverseBits32(info.generalProfileCompatibilityFlags).toString(16).toUpperCase();
  const tier = info.generalTierFlag ? "H" : "L";
  const flags = info.generalConstraintIndicatorFlags;
  let last = flags.length - 1;
  while (last >= 0 && flags[last] === 0) last--;
  let constraints = "";
  if (last >= 0) {
    const parts: string[] = [];
    for (let i = 0; i <= last; i++) {
      parts.push(flags[i].toString(16).toUpperCase().padStart(2, "0"));
    }
    constraints = `.${parts.join(".")}`;
  }
  return `hvc1.${space}${info.generalProfileIdc}.${compat}.${tier}${info.generalLevelIdc}${constraints}`;
}

/** 从关键帧推导 codec 字符串（H.264 / HEVC 读取 SPS 的 profile，支持 HEVC Main 4:4:4） */
export function codecString(codec: Codec, keyframe: Uint8Array): string {
  switch (codec) {
    case "h264": {
      const sps = findNal(keyframe, (h) => (h & 0x1f) === 7);
      if (sps && sps.length >= 4) return `avc1.${hex2(sps[1])}${hex2(sps[2])}${hex2(sps[3])}`;
      return "avc1.640033"; // High@5.1
    }
    case "h265": {
      const sps = splitAnnexB(keyframe).find((n) => n.length >= 2 && ((n[0] >> 1) & 0x3f) === 33);
      if (sps) {
        const parsed = parseHevcSps(sps);
        if (parsed) return formatHevcCodecString(parsed);
      }
      return hevcProfileIdc(keyframe) === 4 ? "hvc1.4.10.L153.B0" : "hvc1.1.6.L153.B0";
    }
    case "av1":
      return "av01.0.13M.08"; // Main@5.1, 8bit
  }
}

const PROBE: Record<Codec, string> = {
  h264: "avc1.640033",
  h265: "hvc1.1.6.L153.B0",
  av1: "av01.0.13M.08",
};

export const HEVC_444_CODEC = "hvc1.4.10.L153.B0";

// ───────────────────── Annex-B → AVC（长度前缀）─────────────────────
//
// WebCodecs 规定：H.264 不带 description 时按 Annex-B（起始码）解析。Chromium/WebView2 都支持，
// 但 WebKitGTK（GStreamer 后端）不支持，只认"AVC 格式 + avcC 描述"。
// 遇到这种 WebView 时，在控制端把码流转换成 AVC 格式再解码（只是重新打包，开销很小）。

/** 拆分 Annex-B 码流里的 NAL 单元（不含起始码） */
export function splitAnnexB(data: Uint8Array): Uint8Array[] {
  const nals: Uint8Array[] = [];
  let start = -1;
  let i = 0;
  while (i + 2 < data.length) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1) {
      if (start >= 0) {
        // 4 字节起始码前面多出来的 0 属于起始码，不属于上一个 NAL
        let end = i;
        while (end > start && data[end - 1] === 0) end--;
        if (end > start) nals.push(data.subarray(start, end));
      }
      i += 3;
      start = i;
    } else {
      i++;
    }
  }
  if (start >= 0 && start < data.length) nals.push(data.subarray(start));
  return nals;
}

/** 由 SPS/PPS 生成 avcC（AVCDecoderConfigurationRecord），NAL 长度字段 4 字节 */
export function avcC(sps: Uint8Array, pps: Uint8Array): Uint8Array {
  const out = new Uint8Array(11 + sps.length + pps.length);
  out.set([1, sps[1], sps[2], sps[3], 0xff, 0xe1, sps.length >> 8, sps.length & 0xff]);
  out.set(sps, 8);
  let o = 8 + sps.length;
  out.set([1, pps.length >> 8, pps.length & 0xff], o);
  out.set(pps, o + 3);
  return out;
}

/** Annex-B H.264 访问单元 → AVC 格式：参数集单独拿出来（用于 avcC），其余 NAL 改为 4 字节长度前缀 */
export function annexBToAvc(data: Uint8Array): { sps?: Uint8Array; pps?: Uint8Array; data: Uint8Array } {
  let sps: Uint8Array | undefined;
  let pps: Uint8Array | undefined;
  const keep: Uint8Array[] = [];
  for (const nal of splitAnnexB(data)) {
    const type = nal[0] & 0x1f;
    if (type === 7) sps ??= nal;
    else if (type === 8) pps ??= nal;
    // 访问单元分隔符在 AVC 格式里没有意义
    else if (type !== 9) keep.push(nal);
  }
  const out = new Uint8Array(keep.reduce((n, k) => n + 4 + k.length, 0));
  let o = 0;
  for (const k of keep) {
    out.set([k.length >>> 24, (k.length >> 16) & 0xff, (k.length >> 8) & 0xff, k.length & 0xff], o);
    out.set(k, o + 4);
    o += 4 + k.length;
  }
  return { sps, pps, data: out };
}

// ───────────────────── Annex-B → HVCC（HEVC 长度前缀 + hvcC）─────────────────────
//
// Apple WebKit / Safari WebCodecs 要求 HEVC 使用 `hvc1.*` 编码串 + ISO/IEC 14496-15 `hvcC` 描述
// （包含 VPS/SPS/PPS），以及 4 字节大端长度前缀格式的视频载荷。

function buildHvcC(
  spsInfo: HevcSpsInfo,
  vpsList: Uint8Array[],
  spsList: Uint8Array[],
  ppsList: Uint8Array[],
): Uint8Array | null {
  const arrays: { type: number; nalus: Uint8Array[] }[] = [];
  if (vpsList.length > 0) arrays.push({ type: 32, nalus: vpsList });
  if (spsList.length > 0) arrays.push({ type: 33, nalus: spsList });
  if (ppsList.length > 0) arrays.push({ type: 34, nalus: ppsList });

  let arraysBytes = 0;
  for (const a of arrays) {
    if (a.nalus.length > 0xffff) return null;
    arraysBytes += 3;
    for (const n of a.nalus) {
      if (n.length > 0xffff) return null;
      arraysBytes += 2 + n.length;
    }
  }

  const out = new Uint8Array(23 + arraysBytes);
  // 23 字节 HEVCDecoderConfigurationRecord 头（configurationVersion = 1）
  out[0] = 1;
  out[1] =
    ((spsInfo.generalProfileSpace & 0x03) << 6) |
    ((spsInfo.generalTierFlag & 0x01) << 5) |
    (spsInfo.generalProfileIdc & 0x1f);
  const compat = spsInfo.generalProfileCompatibilityFlags;
  out[2] = (compat >>> 24) & 0xff;
  out[3] = (compat >>> 16) & 0xff;
  out[4] = (compat >>> 8) & 0xff;
  out[5] = compat & 0xff;
  out.set(spsInfo.generalConstraintIndicatorFlags, 6);
  out[12] = spsInfo.generalLevelIdc & 0xff;
  // reserved '1111' + min_spatial_segmentation_idc (12 bits = 0)
  out[13] = 0xf0;
  out[14] = 0x00;
  // reserved '111111' + parallelismType (2 bits = 0)
  out[15] = 0xfc;
  // reserved '111111' + chromaFormat (2 bits)
  out[16] = 0xfc | (spsInfo.chromaFormatIdc & 0x03);
  // reserved '11111' + bitDepthLumaMinus8 (3 bits)
  out[17] = 0xf8 | (spsInfo.bitDepthLumaMinus8 & 0x07);
  // reserved '11111' + bitDepthChromaMinus8 (3 bits)
  out[18] = 0xf8 | (spsInfo.bitDepthChromaMinus8 & 0x07);
  // avgFrameRate (16 bits = 0)
  out[19] = 0;
  out[20] = 0;
  // constantFrameRate(2)=0 | numTemporalLayers(3) | temporalIdNested(1) | lengthSizeMinusOne(2)=3 (4 字节长度前缀)
  const numTemporalLayers = Math.min(7, spsInfo.spsMaxSubLayersMinus1 + 1);
  out[21] =
    ((numTemporalLayers & 0x07) << 3) |
    ((spsInfo.spsTemporalIdNestingFlag & 0x01) << 2) |
    0x03;
  out[22] = arrays.length;

  let o = 23;
  for (const a of arrays) {
    // array_completeness = 1 (hvc1 参数集仅存在于 hvcC), reserved = 0, NAL_unit_type (6 bits)
    out[o++] = 0x80 | (a.type & 0x3f);
    out[o++] = (a.nalus.length >>> 8) & 0xff;
    out[o++] = a.nalus.length & 0xff;
    for (const n of a.nalus) {
      out[o++] = (n.length >>> 8) & 0xff;
      out[o++] = n.length & 0xff;
      out.set(n, o);
      o += n.length;
    }
  }
  return out;
}

/** 由 VPS/SPS/PPS 生成 ISO/IEC 14496-15 hvcC（HEVCDecoderConfigurationRecord, version 1），NAL 长度字段 4 字节 */
export function hvcC(
  vps: Uint8Array | Uint8Array[],
  sps: Uint8Array | Uint8Array[],
  pps: Uint8Array | Uint8Array[],
): Uint8Array | null {
  const vpsList = Array.isArray(vps) ? vps : [vps];
  const spsList = Array.isArray(sps) ? sps : [sps];
  const ppsList = Array.isArray(pps) ? pps : [pps];
  if (spsList.length === 0 || ppsList.length === 0) return null;
  const parsed = parseHevcSps(spsList[0]);
  if (!parsed) return null;
  return buildHvcC(parsed, vpsList, spsList, ppsList);
}

/** Annex-B HEVC 访问单元 → HVCC（4 字节大端长度前缀）格式：提取 VPS/SPS/PPS 生成 hvcC 与规范 codec 字符串 */
export function annexBToHvcc(data: Uint8Array): {
  vps?: Uint8Array;
  sps?: Uint8Array;
  pps?: Uint8Array;
  vpsList: Uint8Array[];
  spsList: Uint8Array[];
  ppsList: Uint8Array[];
  data: Uint8Array;
  description?: Uint8Array;
  codec?: string;
} {
  const vpsList: Uint8Array[] = [];
  const spsList: Uint8Array[] = [];
  const ppsList: Uint8Array[] = [];
  const keep: Uint8Array[] = [];
  for (const nal of splitAnnexB(data)) {
    if (nal.length < 2) continue;
    const type = (nal[0] >> 1) & 0x3f;
    if (type === 32) vpsList.push(nal);
    else if (type === 33) spsList.push(nal);
    else if (type === 34) ppsList.push(nal);
    // Strip AUD (35), EOS_NUT (36), EOB_NUT (37), and FD_NUT filler data (38) in HVCC samples
    // so Windows CBR/VBR hardware encoders never inject stream-end or filler NALUs into hvc1.
    else if (type !== 35 && type !== 36 && type !== 37 && type !== 38) keep.push(nal);
  }
  const out = new Uint8Array(keep.reduce((n, k) => n + 4 + k.length, 0));
  let o = 0;
  for (const k of keep) {
    out[o] = (k.length >>> 24) & 0xff;
    out[o + 1] = (k.length >>> 16) & 0xff;
    out[o + 2] = (k.length >>> 8) & 0xff;
    out[o + 3] = k.length & 0xff;
    out.set(k, o + 4);
    o += 4 + k.length;
  }
  const vps = vpsList[0];
  const sps = spsList[0];
  const pps = ppsList[0];
  const parsedSps = sps ? parseHevcSps(sps) : null;
  const description =
    vps && sps && pps && parsedSps ? (buildHvcC(parsedSps, vpsList, spsList, ppsList) ?? undefined) : undefined;
  const codec = parsedSps ? formatHevcCodecString(parsedSps) : undefined;
  return { vps, sps, pps, vpsList, spsList, ppsList, data: out, description, codec };
}

// Linux 上的 WebKitGTK：Annex-B 的 H.264 不能直接解码，一开始就用 AVC 格式。
// 其它 WebView 默认用 Annex-B；如果实际解码失败，会自动改用 AVC 格式（见 markH264NeedsAvc）。
const ua = typeof navigator === "undefined" ? "" : navigator.userAgent;
const isWebKitGtk = /Linux/.test(ua) && /AppleWebKit/.test(ua) && !/Chrome|Chromium|Edg\//.test(ua);
let needsAvc = isWebKitGtk;

/** H.264 是否需要转换为 AVC 格式再解码 */
export function h264NeedsAvc(): boolean {
  return needsAvc;
}

/** Annex-B 格式的 H.264 解码失败：之后都改用 AVC 格式 */
export function markH264NeedsAvc() {
  if (!needsAvc) console.info("Annex-B H.264 isn't supported here, decoding as AVC");
  needsAvc = true;
}

/** 编码格式的优先级：同画质下压缩率从高到低（界面上也按这个顺序列出） */
export const CODEC_PRIORITY: readonly Codec[] = ["av1", "h265", "h264"];

/**
 * 这种格式能不能用：本机能解码，并且被控端能编码。H.264 双方都一定支持。
 * `hostCodecs` 为 undefined 表示还不知道被控端支持什么（还没连上），这时只看本机。
 */
export function codecUsable(c: Codec, decoders: Codec[], hostCodecs?: Codec[]): boolean {
  return c === "h264" || (decoders.includes(c) && (hostCodecs?.includes(c) ?? true));
}

/** 按 {@link CODEC_PRIORITY} 选出能用的格式里压缩率最高的一个 */
export function bestCodec(decoders: Codec[], hostCodecs?: Codec[]): Codec {
  return CODEC_PRIORITY.find((c) => codecUsable(c, decoders, hostCodecs)) ?? "h264";
}

/**
 * 1920x1080 HEVC Main Profile Level 4.0（L120）最小合法 Annex-B 参数集（VPS/SPS/PPS），
 * 经由 `annexBToHvcc` 自洽生成 `hvc1.1.6.L120.90` 与 ISO/IEC 14496-15 `hvcC` `description`，
 * 供 iPadOS/iOS Safari WebKit `VideoDecoder.isConfigSupported` 探测硬件 HEVC 解码能力。
 */
const HEVC_MAIN_L120_PROBE_ANNEXB = new Uint8Array([
  // VPS (NAL type 32)
  0x00, 0x00, 0x00, 0x01,
  0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0x95, 0x98, 0x09,
  // SPS (NAL type 33, Main Profile L4.0 1920x1080 4:2:0 8-bit)
  0x00, 0x00, 0x00, 0x01,
  0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0xa0, 0x03, 0xc0, 0x80, 0x10, 0xe5, 0x96, 0x56, 0x69, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0f, 0x04,
  // PPS (NAL type 34)
  0x00, 0x00, 0x00, 0x01,
  0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40,
]);

/** 1920x1080 HEVC Main 4:4:4 Level 4.0（Range Extensions, profile_idc=4）最小合法 Annex-B 参数集 */
const HEVC_444_L120_PROBE_ANNEXB = new Uint8Array([
  // VPS (NAL type 32)
  0x00, 0x00, 0x00, 0x01,
  0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x78, 0x95, 0x98, 0x09,
  // SPS (NAL type 33, Main 4:4:4 8-bit L4.0 1920x1080)
  0x00, 0x00, 0x00, 0x01,
  0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x78, 0x90, 0x00, 0x78, 0x10, 0x02, 0x1c, 0xb2, 0xca, 0xcd, 0x24, 0x99, 0x5e, 0x02, 0xd0, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x80,
  // PPS (NAL type 34)
  0x00, 0x00, 0x00, 0x01,
  0x44, 0x01, 0xc1, 0x72, 0x86, 0x0c, 0x46, 0x24,
]);

interface ProbeCandidate {
  codec: string;
  description?: Uint8Array;
}

function hevcProbeCandidates(): ProbeCandidate[] {
  const parsed = annexBToHvcc(HEVC_MAIN_L120_PROBE_ANNEXB);
  const mainCodec = parsed.codec ?? "hvc1.1.6.L120.90";
  const inBandCodec = mainCodec.startsWith("hvc1.") ? `hev1.${mainCodec.slice(5)}` : "hev1.1.6.L120.90";
  const candidates: ProbeCandidate[] = [];
  if (parsed.description) candidates.push({ codec: mainCodec, description: parsed.description });
  candidates.push({ codec: inBandCodec });
  candidates.push({ codec: mainCodec });
  if (PROBE.h265 !== mainCodec) candidates.push({ codec: PROBE.h265 });
  return candidates;
}

function hevc444ProbeCandidates(): ProbeCandidate[] {
  const parsed = annexBToHvcc(HEVC_444_L120_PROBE_ANNEXB);
  const c444 = parsed.codec ?? "hvc1.4.10.L120.9E.08";
  const candidates: ProbeCandidate[] = [];
  if (parsed.description) candidates.push({ codec: c444, description: parsed.description });
  candidates.push({ codec: c444 });
  if (HEVC_444_CODEC !== c444) candidates.push({ codec: HEVC_444_CODEC });
  return candidates;
}

let probeCache: Promise<Codec[]> | null = null;
let probe444Cache: Promise<boolean> | null = null;

async function isCodecSupported(
  candidates: readonly ProbeCandidate[],
  modes: readonly HardwareAcceleration[],
): Promise<boolean> {
  if (typeof VideoDecoder === "undefined" || typeof VideoDecoder.isConfigSupported !== "function") {
    return false;
  }
  for (const hardwareAcceleration of modes) {
    for (const candidate of candidates) {
      for (const optimizeForLatency of [true, false] as const) {
        const cfg: VideoDecoderConfig = {
          codec: candidate.codec,
          codedWidth: 1920,
          codedHeight: 1080,
          hardwareAcceleration,
          ...(optimizeForLatency ? { optimizeForLatency: true } : {}),
          ...(candidate.description ? { description: candidate.description } : {}),
        };
        try {
          const r = await VideoDecoder.isConfigSupported(cfg);
          if (r?.supported) return true;
        } catch {
          /* 尝试下一个探测配置 */
        }
      }
    }
  }
  return false;
}

/** 探测本机可以（最好是硬件）解码的格式，H.264 必定可用 */
export function supportedDecoders(): Promise<Codec[]> {
  probeCache ??= (async () => {
    const out: Codec[] = [];
    const probeModes: Record<Codec, readonly HardwareAcceleration[]> = {
      h264: ["prefer-hardware", "no-preference"],
      h265: ["prefer-hardware", "no-preference"],
      av1: ["prefer-hardware"],
    };
    const probeCandidates: Record<Codec, ProbeCandidate[]> = {
      h264: [{ codec: PROBE.h264 }],
      h265: hevcProbeCandidates(),
      av1: [{ codec: PROBE.av1 }],
    };
    for (const c of ["h264", "h265", "av1"] as Codec[]) {
      if (await isCodecSupported(probeCandidates[c], probeModes[c])) out.push(c);
    }
    if (!out.includes("h264")) out.unshift("h264");
    return out;
  })();
  return probeCache;
}

/** 探测本机 WebCodecs 解码器是否支持 HEVC Main 4:4:4（Range Extensions） */
export function supportedChroma444(): Promise<boolean> {
  probe444Cache ??= isCodecSupported(hevc444ProbeCandidates(), ["prefer-hardware", "no-preference"]);
  return probe444Cache;
}
