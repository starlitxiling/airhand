// 本机麦克风的采集（主线程只负责打开和关掉）：getUserMedia → AudioWorklet（mic-worklet.ts：混成单声道、换成 48 kHz、
// 每 20 ms 一块）→ 经 MessageChannel 直接交给控制台的 Worker（mic-encoder.ts：编成 Opus、打包、发给控制端服务）。
//
// 被控端把这些声音放进它的虚拟麦克风（Windows：Steam Streaming Microphone），那台电脑上的程序就听得到
// （协议见 crates/airhand-proto/src/session.rs 的"麦克风"）。打开浏览器的回声消除：远程的声音从这台电脑的扬声器放出来，
// 不会再被麦克风录回去。
import workletUrl from "./mic-worklet?worker&url";
import { MIC_CONFIG } from "./mic-encoder";
import type { MicControl, MicLevel } from "./mic-worklet";
import { filterMicDevices, normalizeMicLevel, type MicDevice } from "./mic-logic";

/** 本机为什么采集不了：浏览器不支持、没允许、没有麦克风、别的原因 */
export type MicError = "unsupported" | "denied" | "noDevice" | "failed";

export type { MicDevice };

/** 实际打开的本机麦克风信息（若指定设备已拔出并回退到系统默认，fellBackToDefault 为 true） */
export type MicStartResult = {
  deviceId: string;
  label: string;
  fellBackToDefault: boolean;
};

let support: Promise<boolean> | null = null;

/** Checks whether this browser/WebView supports getUserMedia + AudioWorklet + WebCodecs Opus. */
function micSupported(): Promise<boolean> {
  support ??= (async () => {
    if (!navigator.mediaDevices?.getUserMedia || typeof AudioWorkletNode === "undefined") return false;
    if (typeof AudioEncoder === "undefined") return false;
    try {
      return (await AudioEncoder.isConfigSupported(MIC_CONFIG)).supported === true;
    } catch {
      return false;
    }
  })();
  return support;
}

/** Lists real audio input devices (excluding browser pseudo-entries "default"/"communications"). */
export async function listMicDevices(): Promise<MicDevice[]> {
  if (!navigator.mediaDevices?.enumerateDevices) return [];
  try {
    return filterMicDevices(await navigator.mediaDevices.enumerateDevices());
  } catch {
    return [];
  }
}

function errorOf(e: unknown): MicError {
  const name = e instanceof DOMException ? e.name : (e as { name?: string } | null)?.name ?? "";
  if (name === "NotAllowedError" || name === "SecurityError") return "denied";
  if (name === "NotFoundError" || name === "OverconstrainedError") return "noDevice";
  return "failed";
}

function isDeviceConstraintMissing(e: unknown): boolean {
  const name = e instanceof DOMException ? e.name : (e as { name?: string } | null)?.name ?? "";
  return name === "NotFoundError" || name === "OverconstrainedError";
}

function stopStream(stream: MediaStream | null) {
  for (const t of stream?.getTracks() ?? []) t.stop();
}

type PendingCapture = {
  gen: number;
  stream: MediaStream | null;
  ctx: AudioContext | null;
  node: AudioWorkletNode | null;
};

function disposePending(p: PendingCapture) {
  if (p.node) {
    p.node.port.onmessage = null;
    p.node.port.postMessage({ port: null } satisfies MicControl);
    p.node.disconnect();
    p.node = null;
  }
  if (p.ctx) {
    void p.ctx.close().catch(() => {});
    p.ctx = null;
  }
  if (p.stream) {
    stopStream(p.stream);
    p.stream = null;
  }
}

export class MicCapture {
  /** Fired when the active microphone track ends unexpectedly (unplugged or revoked). */
  onEnded: (() => void) | null = null;
  /** Real-time normalized input level (0..1, ~60ms cadence; emits 0 on stop). */
  onLevel: ((level: number) => void) | null = null;

  private gen = 0;
  private stream: MediaStream | null = null;
  private ctx: AudioContext | null = null;
  private node: AudioWorkletNode | null = null;
  private pending: PendingCapture | null = null;
  private currentResult: MicStartResult | null = null;
  private readonly attach: (port: MessagePort | null) => void;

  constructor(attach: (port: MessagePort | null) => void) {
    this.attach = attach;
  }

  get running(): boolean {
    return this.node !== null;
  }

  /** Starts local mic capture. Returns null if superseded by stop()/restart(); throws MicError on failure. */
  async start(deviceId?: string | null): Promise<MicStartResult | null> {
    if (this.running) return this.currentResult;
    const gen = ++this.gen;
    const supported = await micSupported();
    if (gen !== this.gen) return null;
    if (!supported) throw "unsupported" satisfies MicError;

    const base: MediaTrackConstraints = {
      echoCancellation: true,
      noiseSuppression: true,
      autoGainControl: true,
      channelCount: 1,
    };
    const requested = deviceId?.trim() || null;
    let stream: MediaStream;
    let fellBackToDefault = false;
    try {
      stream = await navigator.mediaDevices.getUserMedia({
        audio: requested ? { ...base, deviceId: { exact: requested } } : base,
      });
    } catch (e) {
      if (gen !== this.gen) return null;
      if (requested && isDeviceConstraintMissing(e)) {
        fellBackToDefault = true;
        try {
          stream = await navigator.mediaDevices.getUserMedia({ audio: base });
        } catch (fallbackErr) {
          if (gen !== this.gen) return null;
          throw errorOf(fallbackErr);
        }
      } else {
        throw errorOf(e);
      }
    }
    if (gen !== this.gen) {
      stopStream(stream);
      return null;
    }

    // Register cancellable pending handle immediately so stop() during addModule/resume
    // synchronously releases the hardware mic track and AudioContext without waiting.
    const pending: PendingCapture = { gen, stream, ctx: null, node: null };
    this.pending = pending;
    const track = stream.getAudioTracks()[0];
    let endedEarly = false;
    const onTrackEnded = () => {
      endedEarly = true;
      if (gen !== this.gen) return;
      this.stop();
      this.onEnded?.();
    };
    track?.addEventListener("ended", onTrackEnded);

    try {
      const ctx = new AudioContext({ latencyHint: "interactive" });
      pending.ctx = ctx;
      await ctx.audioWorklet.addModule(workletUrl);
      if (gen !== this.gen) throw new Error("superseded");
      const node = new AudioWorkletNode(ctx, "airhand-mic", {
        numberOfInputs: 1,
        numberOfOutputs: 1,
        outputChannelCount: [1],
      });
      pending.node = node;
      ctx.createMediaStreamSource(stream).connect(node);
      // Output is silent; connecting destination keeps the audio rendering graph alive.
      node.connect(ctx.destination);
      await ctx.resume();
      if (gen !== this.gen) throw new Error("superseded");
      if (endedEarly || (track && track.readyState !== "live")) {
        throw "noDevice" satisfies MicError;
      }

      const pipe = new MessageChannel();
      node.port.onmessage = (ev: MessageEvent<MicLevel>) => {
        if (gen !== this.gen) return;
        const data = ev.data;
        if (data && typeof data.rms === "number" && typeof data.peak === "number") {
          this.onLevel?.(normalizeMicLevel(data));
        }
      };
      node.port.postMessage({ port: pipe.port2 } satisfies MicControl, [pipe.port2]);
      // Commit to Worker and instance state only after all async setup succeeds on matching gen.
      if (this.pending === pending) this.pending = null;
      this.attach(pipe.port1);
      this.stream = stream;
      this.ctx = ctx;
      this.node = node;
    } catch (e) {
      if (this.pending === pending) this.pending = null;
      disposePending(pending);
      if (gen !== this.gen) return null;
      if (e === "noDevice" || e === "denied" || e === "unsupported") throw e;
      console.warn("can't start the microphone", e);
      throw "failed" satisfies MicError;
    }

    const settings = typeof track?.getSettings === "function" ? track.getSettings() : undefined;
    const result: MicStartResult = {
      deviceId: settings?.deviceId ?? "",
      label: track?.label ?? "",
      fellBackToDefault,
    };
    this.currentResult = result;
    return result;
  }

  /** Hot-switches local input device without tearing down the remote virtual microphone lease. */
  async restart(deviceId?: string | null): Promise<MicStartResult | null> {
    this.stop();
    return this.start(deviceId);
  }

  stop() {
    this.gen++;
    this.currentResult = null;
    if (this.pending) {
      const p = this.pending;
      this.pending = null;
      disposePending(p);
    }
    if (this.node) {
      this.attach(null);
      this.node.port.onmessage = null;
      this.node.port.postMessage({ port: null } satisfies MicControl);
      this.node.disconnect();
      this.node = null;
    }
    void this.ctx?.close().catch(() => {});
    this.ctx = null;
    stopStream(this.stream);
    this.stream = null;
    this.onLevel?.(0);
  }
}
