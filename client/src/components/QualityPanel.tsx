import { useEffect, useId, useRef, useState } from "react";
import type { Codec, QualitySettings } from "../lib/api";
import { useT } from "../lib/i18n";
import { bestCodec, CODEC_PRIORITY, codecUsable } from "../lib/codec";
import { ENHANCE_LEVELS } from "../lib/enhance";
import { CODEC_LABEL, PRESETS, codecHint, matchPreset, presetDesc, presetName, presetSettings } from "../lib/presets";
import type { RemoteSession } from "../lib/session";
import { FULLSCREEN_TOOLBAR_MODES, store, useSession, useStore } from "../lib/store";
import { IconInfo } from "./Icons";
import { Popover } from "./Popover";

const FPS = [15, 24, 30, 60, 90, 120, 144];
/** 没有 label 的是"原始分辨率"（文字随界面语言） */
const RES: { v: number; label?: string }[] = [
  { v: 720, label: "720p" },
  { v: 1080, label: "1080p" },
  { v: 1440, label: "1440p" },
  { v: 2160, label: "4K" },
  { v: 0 },
];

// 码率滑块使用对数刻度：0.5 ~ 500 Mbps（局域网直连最高 500 Mbps，中转路径由服务端/宿主自动熔断在 35 Mbps）
const MIN_KBPS = 500;
const MAX_KBPS = 500000;
const RELAY_CAP_KBPS = 35000;
const toSlider = (kbps: number) =>
  (Math.log(Math.min(MAX_KBPS, Math.max(MIN_KBPS, kbps)) / MIN_KBPS) / Math.log(MAX_KBPS / MIN_KBPS)) * 100;
const fromSlider = (v: number) => {
  const k = MIN_KBPS * Math.pow(MAX_KBPS / MIN_KBPS, v / 100);
  if (k >= 100000) return Math.round(k / 5000) * 5000;
  return k >= 10000 ? Math.round(k / 1000) * 1000 : Math.round(k / 100) * 100;
};
export const fmtKbps = (k: number) =>
  k >= 1000 ? `${(k / 1000).toFixed(k >= 10000 ? 0 : 1)} Mbps` : `${Math.round(k)} kbps`;

/**
 * 左边一列的名称。有说明的带一个 ⓘ，鼠标停在名称上显示说明：说明文字不再平铺在面板里，窗口矮时也放得下。
 * `htmlFor`：点名称就切换右边的开关
 */
function Label({ text, hint, htmlFor }: { text: string; hint?: string; htmlFor?: string }) {
  return (
    <label className="qp-label" title={hint} htmlFor={htmlFor}>
      {text}
      {hint && <IconInfo size={12} />}
    </label>
  );
}

/**
 * 画质面板：预设一行，下面是发给对方的各项设置（左名称 / 右控件，一项一行），最后是只影响本机显示的画面增强
 * （光标怎么显示在工具栏的鼠标菜单里，见 SessionView）。
 * 标题与底部的编码器信息固定，中间放不下时滚动（高度上限见 Popover 的 --pop-max-h）
 */
export function QualityPanel({ s, onClose }: { s: RemoteSession; onClose: () => void }) {
  const t = useT();
  useSession(s);
  const decoders = useStore((st) => st.decoders);
  const chroma444Decoder = useStore((st) => st.chroma444Decoder);
  const enhance = useStore((st) => st.enhance);
  const hudVisible = useStore((st) => st.hudVisible);
  const fsToolbarMode = useStore((st) => st.fullscreenToolbarMode);
  const [draftKbps, setDraftKbps] = useState(s.settings.bitrateKbps);
  const timer = useRef<number | undefined>(undefined);
  const adaptiveId = useId();
  const chroma444Id = useId();
  const hudId = useId();
  const cur = s.settings;
  const preset = matchPreset(cur);
  const can444 = s.canChroma444 && chroma444Decoder;

  useEffect(() => setDraftKbps(cur.bitrateKbps), [cur.bitrateKbps]);

  const apply = (patch: Partial<QualitySettings>) => s.updateSettings({ ...s.settings, ...patch });
  const codecOk = (c: Codec) => codecUsable(c, decoders, s.hostCodecs);
  // 高亮对方实际在用的格式（与工具栏一致）：请求的格式对方建不起来时会回退到 H.264
  const activeCodec = s.encoder?.codec ?? cur.codec;
  const encoderName = s.encoder
    ? s.encoder.chroma444
      ? `${s.encoder.name} 4:4:4`
      : s.encoder.name
    : "";
  const encoderLine =
    s.encoder &&
    t("quality.encoder", {
      name: encoderName,
      kind: s.encoder.hardware ? t("quality.hardware") : t("quality.software"),
      size: `${s.encoder.width}×${s.encoder.height}`,
    });

  return (
    <Popover className="quality-panel" onClose={onClose}>
      <div className="qp-head pop-title">{t("quality.title")}</div>

      <div className="qp-body">
        <div className="segmented wrap" role="group" aria-label={t("quality.preset")}>
          {PRESETS.map((p) => (
            <button
              key={p.id}
              className={preset === p.id ? "active" : ""}
              title={presetDesc(p.id)}
              onClick={() => {
                const keep444 = Boolean(cur.chroma444) && can444 && codecOk("h265");
                const best = keep444 ? "h265" : bestCodec(decoders, s.hostCodecs);
                s.updateSettings(presetSettings(p.id, best, keep444));
              }}
            >
              {presetName(p.id)}
            </button>
          ))}
          <button className={preset === null ? "active" : ""} disabled>
            {t("quality.custom")}
          </button>
        </div>

        <div className="qp-grid">
          <Label text={t("quality.resolution")} />
          <div className="segmented">
            {RES.map((r) => (
              <button key={r.v} className={cur.maxShort === r.v ? "active" : ""} onClick={() => apply({ maxShort: r.v })}>
                {r.label ?? t("quality.native")}
              </button>
            ))}
          </div>

          <Label text={t("quality.fps")} />
          <div className="segmented">
            {FPS.map((f) => (
              <button key={f} className={cur.fps === f ? "active" : ""} onClick={() => apply({ fps: f })}>
                {f}
              </button>
            ))}
          </div>

          <Label text={t("quality.bitrate")} hint={`0.5 ~ 500 Mbps · ${t("quality.idleHint")}`} />
          <div className="qp-bitrate-wrap">
            <div className="qp-bitrate">
              <input
                type="range"
                min={0}
                max={100}
                step={0.5}
                value={toSlider(draftKbps)}
                aria-label={t("quality.bitrate")}
                onChange={(e) => {
                  const k = fromSlider(Number(e.target.value));
                  setDraftKbps(k);
                  clearTimeout(timer.current);
                  timer.current = window.setTimeout(() => apply({ bitrateKbps: k }), 250);
                }}
              />
              <span className="qp-value">{fmtKbps(draftKbps)}</span>
            </div>
            {draftKbps > RELAY_CAP_KBPS && !s.stats.direct && (
              <div className="qp-relay-note">{t("quality.relayCapHint")}</div>
            )}
          </div>

          <Label text={t("quality.adaptive")} hint={t("quality.adaptiveHint")} htmlFor={adaptiveId} />
          <input
            id={adaptiveId}
            type="checkbox"
            className="switch"
            checked={cur.adaptive}
            onChange={(e) => apply({ adaptive: e.target.checked })}
          />

          <Label text={t("quality.codec")} />
          <div className="segmented">
            {CODEC_PRIORITY.map((c) => {
              const ok = codecOk(c);
              const why = !decoders.includes(c) ? t("quality.noDecoder") : t("quality.noEncoder");
              return (
                <button
                  key={c}
                  className={activeCodec === c ? "active" : ""}
                  disabled={!ok}
                  onClick={() =>
                    apply(
                      c === "h265"
                        ? { codec: c, codecPinned: true }
                        : { codec: c, chroma444: false, codecPinned: true },
                    )
                  }
                  title={ok ? codecHint(c) : why}
                >
                  {CODEC_LABEL[c]}
                </button>
              );
            })}
          </div>

          <Label
            text={t("quality.chroma444")}
            hint={can444 ? t("quality.chroma444Hint") : t("quality.chroma444Unsupported")}
            htmlFor={chroma444Id}
          />
          <input
            id={chroma444Id}
            type="checkbox"
            className="switch"
            disabled={!can444}
            checked={can444 && Boolean(cur.chroma444) && activeCodec === "h265"}
            onChange={(e) =>
              apply(e.target.checked ? { codec: "h265", chroma444: true } : { chroma444: false })
            }
          />
          {Boolean(cur.chroma444) && Boolean(s.encoder) && !s.encoder?.chroma444 && (
            <div
              className="qp-chroma-fallback"
              style={{
                gridColumn: "1 / -1",
                fontSize: 11,
                color: "var(--text-3)",
                lineHeight: 1.35,
                marginTop: -4,
              }}
            >
              {t("quality.chroma444Fallback")}
            </div>
          )}

          {/* 本机显示的偏好，不发给对方；所有连接通用（见 store.ts） */}
          <div className="qp-section">{t("quality.local")}</div>
          <Label text={t("quality.enhance")} hint={t("quality.enhance.hint")} />
          <div className="segmented">
            {ENHANCE_LEVELS.map((l) => (
              <button key={l} className={enhance === l ? "active" : ""} onClick={() => store.setEnhance(l)}>
                {t(`quality.enhance.${l}`)}
              </button>
            ))}
          </div>

          <Label text={t("quality.hud")} hint={t("quality.hudHint")} htmlFor={hudId} />
          <input
            id={hudId}
            type="checkbox"
            className="switch"
            checked={hudVisible}
            onChange={(e) => store.setHudVisible(e.target.checked)}
          />

          <Label text={t("quality.fsToolbar")} hint={t("quality.fsToolbar.hint")} />
          <div className="segmented">
            {FULLSCREEN_TOOLBAR_MODES.map((m) => (
              <button
                key={m}
                className={fsToolbarMode === m ? "active" : ""}
                onClick={() => store.setFullscreenToolbarMode(m)}
              >
                {t(`quality.fsToolbar.${m}`)}
              </button>
            ))}
          </div>
        </div>
      </div>

      {encoderLine && (
        <div className="qp-foot" title={encoderLine}>
          {encoderLine}
        </div>
      )}
    </Popover>
  );
}
