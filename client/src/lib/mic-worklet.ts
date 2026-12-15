// AudioWorklet：本机麦克风的采集（由 mic.ts 通过 `?worker&url` 加载）。
// 把麦克风的声音混成单声道、换成 48 kHz，每 20 ms（960 个采样）一块，经主线程给的端口直接交给控制台的 Worker
// （mic-encoder.ts 在那里编成 Opus 发出去），不经过主线程。

import { MIC_FRAME, MIC_RATE } from "./mic-encoder";
import { MicResamplerMeter, type MicLevel } from "./mic-logic";

// AudioWorkletGlobalScope globals (not included in standard DOM lib).
declare const sampleRate: number;
declare function registerProcessor(name: string, ctor: unknown): void;
declare class AudioWorkletProcessor {
  readonly port: MessagePort;
}

/** Main thread -> audio thread: target PCM port; `null` stops forwarding. */
export type MicControl = { port: MessagePort | null };
export type { MicLevel };

class AirhandMic extends AudioWorkletProcessor {
  private out: MessagePort | null = null;
  private readonly meter = new MicResamplerMeter(sampleRate, MIC_RATE, MIC_FRAME, 3);

  constructor() {
    super();
    this.port.onmessage = (e: MessageEvent<MicControl>) => {
      this.out?.close();
      this.out = e.data.port;
      this.meter.reset();
    };
  }

  process(inputs: Float32Array[][]): boolean {
    const chans = inputs[0];
    if (!this.out || !chans || chans.length === 0) return true;
    const out = this.out;
    this.meter.push(
      chans,
      (frame) => out.postMessage(frame, [frame.buffer]),
      (level) => this.port.postMessage(level satisfies MicLevel),
    );
    return true;
  }
}

registerProcessor("airhand-mic", AirhandMic);
