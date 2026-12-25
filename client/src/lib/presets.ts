import type { Codec, QualitySettings } from "./api";
import { bestCodec, codecUsable } from "./codec.ts";
import { t } from "./i18n.ts";

export type PresetId = "saver" | "balanced" | "smooth" | "hd" | "native";

export interface Preset {
  id: PresetId;
  settings: Omit<QualitySettings, "codec">;
}

/** 预设：从省流到原画。码率是上限，画面静止时几乎不占带宽。名称与说明见 i18n.ts 的 preset.* */
export const PRESETS: Preset[] = [
  { id: "saver", settings: { fps: 24, bitrateKbps: 1200, maxShort: 720, adaptive: true } },
  { id: "balanced", settings: { fps: 30, bitrateKbps: 4000, maxShort: 1080, adaptive: true } },
  { id: "smooth", settings: { fps: 60, bitrateKbps: 8000, maxShort: 1080, adaptive: true } },
  { id: "hd", settings: { fps: 60, bitrateKbps: 20000, maxShort: 0, adaptive: true } },
  { id: "native", settings: { fps: 60, bitrateKbps: 60000, maxShort: 0, adaptive: true } },
];

export const DEFAULT_PRESET: PresetId = "hd";

const IPAD_PROMOTION_HZ = 90;

export const presetName = (id: PresetId) => t(`preset.${id}`);
export const presetDesc = (id: PresetId) => t(`preset.${id}.desc`);
export const codecHint = (c: Codec) => t(`codec.hint.${c}`);

export function presetSettings(id: PresetId, codec: Codec, chroma444?: boolean): QualitySettings {
  const p = PRESETS.find((p) => p.id === id) ?? PRESETS.find((p) => p.id === DEFAULT_PRESET) ?? PRESETS[3];
  return { ...p.settings, codec, ...(chroma444 ? { chroma444: true } : {}) };
}

/** iPad 无线扩展副屏默认高流畅原生视网膜画质（60fps / 25Mbps；ProMotion ≥90Hz 自动启用 120fps / 35Mbps） */
export function ipadPresetSettings(codec: Codec, chroma444?: boolean, refreshHz?: number): QualitySettings {
  const highRefresh = typeof refreshHz === "number" && Number.isFinite(refreshHz) && refreshHz >= IPAD_PROMOTION_HZ;
  return {
    fps: highRefresh ? 120 : 60,
    bitrateKbps: highRefresh ? 35000 : 25000,
    maxShort: 0,
    adaptive: true,
    codec,
    ...(chroma444 ? { chroma444: true } : {}),
  };
}

function isDefaultIpad60Preset(q: QualitySettings): boolean {
  return q.fps === 60 && q.bitrateKbps === 25000 && q.maxShort === 0 && q.adaptive === true;
}

/**
 * 解析 iPad 连接初始画质：若已有该设备的保存画质则沿用，但未显式固定编码格式（`!codecPinned`）时
 * 自动升级到本机解码器支持的最高优先级编码（若开启真彩 4:4:4 且本机支持 `h265`，保留 `h265` + `chroma444`），
 * 否则使用 60fps（ProMotion ≥90Hz 为 120fps）Retina 默认预设。
 */
export function resolveIpadQuality(
  savedQuality: QualitySettings | null | undefined,
  decoders: Codec[],
  fallbackCodec: Codec,
  refreshHz?: number,
): QualitySettings {
  if (!savedQuality) return ipadPresetSettings(fallbackCodec, undefined, refreshHz);
  const highRefresh = typeof refreshHz === "number" && Number.isFinite(refreshHz) && refreshHz >= IPAD_PROMOTION_HZ;
  const upgradedBase: QualitySettings =
    highRefresh && isDefaultIpad60Preset(savedQuality)
      ? { ...savedQuality, fps: 120, bitrateKbps: 35000 }
      : { ...savedQuality };
  if (!upgradedBase.codecPinned) {
    const keepH265For444 = Boolean(upgradedBase.chroma444) && codecUsable("h265", decoders);
    const preferred = keepH265For444
      ? "h265"
      : decoders.length > 0
        ? bestCodec(decoders)
        : fallbackCodec;
    const nextCodec = codecUsable(preferred, decoders) ? preferred : fallbackCodec;
    const next: QualitySettings = {
      ...upgradedBase,
      codec: nextCodec,
    };
    delete next.codecPinned;
    if (nextCodec !== "h265") delete next.chroma444;
    return next;
  }
  const validCodec =
    upgradedBase.codec === "h264" ||
    ((upgradedBase.codec === "h265" || upgradedBase.codec === "av1") && decoders.includes(upgradedBase.codec));
  if (validCodec) {
    return upgradedBase;
  }
  const next: QualitySettings = {
    ...upgradedBase,
    codec: fallbackCodec,
  };
  delete next.codecPinned;
  if (fallbackCodec !== "h265") delete next.chroma444;
  return next;
}

/** 判断当前设置是否与某个预设一致 */
export function matchPreset(s: QualitySettings): PresetId | null {
  const p = PRESETS.find(
    (p) =>
      p.settings.fps === s.fps &&
      p.settings.bitrateKbps === s.bitrateKbps &&
      p.settings.maxShort === s.maxShort,
  );
  return p?.id ?? null;
}

export const CODEC_LABEL: Record<Codec, string> = {
  h264: "H.264",
  h265: "H.265 / HEVC",
  av1: "AV1",
};
