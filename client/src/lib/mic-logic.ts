// Pure, zero-DOM microphone device filtering, level meter normalization, and silence/staleness
// tracking shared by mic.ts, SessionView.tsx, and unit tests without external browser fakes.

export type MicDevice = { deviceId: string; label: string };
export type MicLevel = { rms: number; peak: number };
export type MicCaptureOutcome = {
  deviceId: string;
  label: string;
  fellBackToDefault: boolean;
};
export type MicSessionCaptureState = {
  ready: boolean;
  activeDeviceId: string | null;
  activeLabel: string | null;
  fallbackNotice: boolean;
};

/**
 * Transitions session microphone state when `MicCapture.start/restart` resolves.
 * Strictly requires a concrete `MicCaptureOutcome`: returns `null` on stale generation,
 * stopped capture, or `null` cancellation.
 */
export function applyMicCaptureCompleted(
  isCurrentGen: boolean,
  isCapturing: boolean,
  res: MicCaptureOutcome | null,
): MicSessionCaptureState | null {
  if (!isCurrentGen || !isCapturing || !res) return null;
  return {
    ready: true,
    activeDeviceId: res.deviceId || null,
    activeLabel: res.label || null,
    fallbackNotice: Boolean(res.fellBackToDefault),
  };
}

/** Filters raw MediaDeviceInfo entries to real, unique audio input devices. */
export function filterMicDevices(
  raw: ReadonlyArray<{ kind: string; deviceId: string; label: string }>,
): MicDevice[] {
  const seen = new Set<string>();
  const out: MicDevice[] = [];
  for (const d of raw) {
    if (d.kind !== "audioinput") continue;
    if (!d.deviceId || d.deviceId === "default" || d.deviceId === "communications") continue;
    if (seen.has(d.deviceId)) continue;
    seen.add(d.deviceId);
    out.push({ deviceId: d.deviceId, label: d.label });
  }
  return out;
}

/** Maps AudioWorklet RMS/peak readings onto a 0..1 perceptual level meter scale (strict 0 for silence). */
export function normalizeMicLevel(msg: MicLevel): number {
  if (!Number.isFinite(msg.rms) || !Number.isFinite(msg.peak)) return 0;
  if (msg.peak < 0.0025 && msg.rms < 0.0012) return 0;
  const db = 20 * Math.log10(Math.max(msg.rms, 1e-5));
  const norm = (db + 55) / 47; // -55 dB -> 0, -8 dB -> 1
  return Math.max(0.04, Math.min(1, norm));
}

export type MicMeterState = {
  level: number;
  voiceActive: boolean;
  silentWarn: boolean;
};

const VOICE_ACTIVE_THRESHOLD = 0.02;
const METER_SNAP_ZERO = 0.005;
const ATTACK_TAU_MS = 40;
const RELEASE_TAU_MS = 280;
const VOICE_HOLD_MS = 450;
const STALL_RESET_MS = 500;
const SILENT_WARN_MS = 3000;
const DEFAULT_FRAME_DT_MS = 60;

/**
 * Tracks real-time microphone meter decay and 3-second silence/zero-frame diagnostics using
 * caller-supplied monotonic timestamps (decoupled from wall-clock timers for deterministic tests).
 */
/**
 * Pure, zero-DOM microphone resampling, mono mixdown, framing, and 3-frame RMS/peak metering
 * engine shared by mic-worklet.ts and unit tests.
 */
export class MicResamplerMeter {
  private readonly step: number;
  private readonly frameSize: number;
  private readonly meterWindowFrames: number;
  private pos = 1;
  private prev = 0;
  private frame: Float32Array;
  private n = 0;
  private sumSq = 0;
  private peak = 0;
  private meterFrames = 0;

  constructor(inputSampleRate: number, outputSampleRate = 48_000, frameSize = 960, meterWindowFrames = 3) {
    this.step = inputSampleRate / outputSampleRate;
    this.frameSize = frameSize;
    this.meterWindowFrames = meterWindowFrames;
    this.frame = new Float32Array(frameSize);
  }

  reset() {
    this.n = 0;
    this.sumSq = 0;
    this.peak = 0;
    this.meterFrames = 0;
  }

  push(
    channels: ReadonlyArray<Float32Array>,
    onFrame: (frame: Float32Array) => void,
    onLevel: (level: MicLevel) => void,
  ) {
    if (channels.length === 0) return;
    const len = channels[0].length;
    for (let i = 0; i < len; i++) {
      let x = 0;
      for (const c of channels) x += c[i];
      x /= channels.length;
      while (this.pos <= 1) {
        this.emitSample(this.prev + (x - this.prev) * this.pos, onFrame, onLevel);
        this.pos += this.step;
      }
      this.pos -= 1;
      this.prev = x;
    }
  }

  private emitSample(
    v: number,
    onFrame: (frame: Float32Array) => void,
    onLevel: (level: MicLevel) => void,
  ) {
    this.frame[this.n++] = v;
    this.sumSq += v * v;
    const abs = v < 0 ? -v : v;
    if (abs > this.peak) this.peak = abs;
    if (this.n < this.frameSize) return;
    const full = this.frame;
    this.frame = new Float32Array(this.frameSize);
    this.n = 0;
    onFrame(full);
    this.meterFrames++;
    if (this.meterFrames >= this.meterWindowFrames) {
      const rms = Math.sqrt(this.sumSq / (this.frameSize * this.meterFrames));
      onLevel({ rms, peak: this.peak });
      this.sumSq = 0;
      this.peak = 0;
      this.meterFrames = 0;
    }
  }
}

export class MicLevelTracker {
  private lastFrameAt = 0;
  private lastVoiceAt: number;
  private voiceHoldUntil = 0;
  private level = 0;
  private silentWarn = false;

  constructor(startedAtMs: number) {
    this.lastVoiceAt = startedAtMs;
  }

  onLevel(rawLevel: number, nowMs: number): MicMeterState {
    const raw = Number.isFinite(rawLevel) ? Math.max(0, Math.min(1, rawLevel)) : 0;
    const rawGap = this.lastFrameAt > 0 ? nowMs - this.lastFrameAt : DEFAULT_FRAME_DT_MS;
    const dt =
      this.lastFrameAt === 0 || rawGap >= STALL_RESET_MS
        ? DEFAULT_FRAME_DT_MS
        : Math.max(0, rawGap);
    if (this.lastFrameAt > 0 && rawGap >= STALL_RESET_MS) {
      this.level = 0;
    }
    this.lastFrameAt = nowMs;

    if (raw >= this.level) {
      const alpha = dt <= 0 ? 1 : 1 - Math.exp(-dt / ATTACK_TAU_MS);
      this.level += (raw - this.level) * alpha;
    } else {
      const decay = dt <= 0 ? 1 : Math.exp(-dt / RELEASE_TAU_MS);
      this.level = raw + (this.level - raw) * decay;
    }
    if (this.level < METER_SNAP_ZERO) {
      this.level = 0;
    }

    if (raw >= VOICE_ACTIVE_THRESHOLD) {
      this.lastVoiceAt = nowMs;
      this.voiceHoldUntil = nowMs + VOICE_HOLD_MS;
      this.silentWarn = false;
    } else if (nowMs - this.lastVoiceAt >= SILENT_WARN_MS) {
      this.silentWarn = true;
    }
    const voiceActive = raw >= VOICE_ACTIVE_THRESHOLD || (this.voiceHoldUntil > 0 && nowMs < this.voiceHoldUntil);
    return { level: this.level, voiceActive, silentWarn: this.silentWarn };
  }

  onTick(nowMs: number): MicMeterState {
    if (this.lastFrameAt > 0 && nowMs - this.lastFrameAt >= STALL_RESET_MS) {
      this.level = 0;
      this.voiceHoldUntil = 0;
    }
    if (nowMs - this.lastVoiceAt >= SILENT_WARN_MS) {
      this.silentWarn = true;
    }
    const voiceActive = this.voiceHoldUntil > 0 && nowMs < this.voiceHoldUntil;
    return { level: this.level, voiceActive, silentWarn: this.silentWarn };
  }
}
