import assert from "node:assert/strict";
import { test } from "node:test";
import {
  applyMicCaptureCompleted,
  filterMicDevices,
  MicLevelTracker,
  MicResamplerMeter,
  normalizeMicLevel,
  type MicLevel,
} from "../src/lib/mic-logic.ts";

const MIC_RATE = 48_000;
const MIC_FRAME = 960;

test("MicResamplerMeter emits 960-sample frames and accurate RMS/peak every 3 frames", () => {
  const meter = new MicResamplerMeter(MIC_RATE, MIC_RATE, MIC_FRAME, 3);
  const frames: Float32Array[] = [];
  const levels: MicLevel[] = [];

  // 3 frames (2880 samples) of silence: emits 3 PCM frames and 1 zero level reading.
  const silence = new Float32Array(MIC_FRAME * 3);
  meter.push([silence], (f) => frames.push(f), (l) => levels.push(l));
  assert.equal(frames.length, 3);
  assert.equal(levels.length, 1);
  assert.deepEqual(levels[0], { rms: 0, peak: 0 });
  assert.equal(normalizeMicLevel(levels[0]), 0);

  // 3 frames of 0.5-amplitude 1 kHz stereo sine wave: RMS ~= 0.5 / sqrt(2) ~= 0.3535, peak ~= 0.5.
  const tone = new Float32Array(MIC_FRAME * 3);
  for (let i = 0; i < tone.length; i++) {
    tone[i] = 0.5 * Math.sin((2 * Math.PI * 1000 * i) / MIC_RATE);
  }
  meter.push([tone, tone], (f) => frames.push(f), (l) => levels.push(l));
  assert.equal(frames.length, 6);
  assert.equal(levels.length, 2);
  const lvl = levels[1];
  assert.ok(lvl.rms > 0.33 && lvl.rms < 0.37, `expected rms ~0.353, got ${lvl.rms}`);
  assert.ok(lvl.peak > 0.49 && lvl.peak <= 0.501, `expected peak ~0.5, got ${lvl.peak}`);

  const displayLevel = normalizeMicLevel(lvl);
  assert.ok(displayLevel > 0.85 && displayLevel <= 1, `displayLevel=${displayLevel}`);

  // Reset discards partial frame/meter accumulators cleanly.
  const partial = new Float32Array(MIC_FRAME);
  partial.fill(0.4);
  meter.push([partial], (f) => frames.push(f), (l) => levels.push(l));
  assert.equal(frames.length, 7);
  assert.equal(levels.length, 2);
  meter.reset();
  meter.push([silence], (f) => frames.push(f), (l) => levels.push(l));
  assert.equal(levels.length, 3);
  assert.deepEqual(levels[2], { rms: 0, peak: 0 });
});

test("filterMicDevices drops non-audioinput, empty, duplicate, and default/communications entries", () => {
  const list = filterMicDevices([
    { kind: "audiooutput", deviceId: "spk-1", label: "Speakers" },
    { kind: "audioinput", deviceId: "", label: "" },
    { kind: "audioinput", deviceId: "default", label: "Default - Mic" },
    { kind: "audioinput", deviceId: "communications", label: "Communications - Mic" },
    { kind: "audioinput", deviceId: "usb-1", label: "Arctis Nova 7" },
    { kind: "audioinput", deviceId: "usb-1", label: "Arctis Nova 7 Duplicate" },
    { kind: "audioinput", deviceId: "mac-1", label: "MacBook Air Mic" },
  ]);
  assert.deepEqual(list, [
    { deviceId: "usb-1", label: "Arctis Nova 7" },
    { deviceId: "mac-1", label: "MacBook Air Mic" },
  ]);
});

test("normalizeMicLevel handles non-finite inputs, noise floor, and monotonic growth", () => {
  assert.equal(normalizeMicLevel({ rms: Number.NaN, peak: 0 }), 0);
  assert.equal(normalizeMicLevel({ rms: 0.0005, peak: 0.001 }), 0);
  const low = normalizeMicLevel({ rms: 0.01, peak: 0.02 });
  const high = normalizeMicLevel({ rms: 0.25, peak: 0.5 });
  assert.ok(low >= 0.04 && low < high && high <= 1, `low=${low} high=${high}`);
});

test("MicLevelTracker applies 40ms/280ms VU ballistics, 450ms voiceActive hold, 500ms stall reset, and 3s silence warning", () => {
  const t0 = 1000;
  const tracker = new MicLevelTracker(t0);

  // Zero frames for 3 seconds triggers silentWarn while keeping level=0 and voiceActive=false.
  assert.deepEqual(tracker.onTick(t0 + 2500), { level: 0, voiceActive: false, silentWarn: false });
  assert.deepEqual(tracker.onTick(t0 + 3000), { level: 0, voiceActive: false, silentWarn: true });

  // Fast attack (tau=40ms): first 60ms frame from 0 -> 0.65 reaches ~77.7% (~0.505) immediately,
  // clears silentWarn, and latches voiceActive=true.
  const attack1 = tracker.onLevel(0.65, t0 + 3100);
  assert.equal(attack1.silentWarn, false);
  assert.equal(attack1.voiceActive, true);
  assert.ok(attack1.level > 0.49 && attack1.level < 0.52, `attack1.level=${attack1.level}`);

  const attack2 = tracker.onLevel(0.65, t0 + 3160);
  assert.ok(attack2.level > 0.6 && attack2.level <= 0.65, `attack2.level=${attack2.level}`);

  // Smooth exponential release (tau=280ms) + 450ms voiceActive hold across inter-syllable gaps:
  // 3 zero frames (180ms gap) glide down monotonically instead of slamming to 0%, and voiceActive
  // stays true without flickering between syllables.
  const rel1 = tracker.onLevel(0, t0 + 3220);
  const rel2 = tracker.onLevel(0, t0 + 3280);
  const rel3 = tracker.onLevel(0, t0 + 3340);
  assert.ok(
    attack2.level > rel1.level && rel1.level > rel2.level && rel2.level > rel3.level && rel3.level > 0.25,
    `expected smooth release decay: ${attack2.level} -> ${rel1.level} -> ${rel2.level} -> ${rel3.level}`,
  );
  assert.equal(rel1.voiceActive, true);
  assert.equal(rel2.voiceActive, true);
  assert.equal(rel3.voiceActive, true);

  // Next syllable recovers smoothly without dropping voiceActive.
  const resume = tracker.onLevel(0.65, t0 + 3400);
  assert.equal(resume.voiceActive, true);
  assert.ok(resume.level > rel3.level && resume.level > 0.55, `resume.level=${resume.level}`);

  // If worklet frames stall mid-stream, meter holds <500ms, resets to 0 & clears voiceActive at +500ms,
  // and flags silentWarn at +3000ms.
  const holdTick = tracker.onTick(t0 + 3800);
  assert.equal(holdTick.level, resume.level);
  assert.equal(holdTick.voiceActive, true);
  assert.equal(holdTick.silentWarn, false);

  assert.deepEqual(tracker.onTick(t0 + 3860), {
    level: resume.level,
    voiceActive: false, // 460ms >= 450ms hold expired, <500ms stall
    silentWarn: false,
  });
  assert.deepEqual(tracker.onTick(t0 + 3900), { level: 0, voiceActive: false, silentWarn: false });
  assert.deepEqual(tracker.onTick(t0 + 6400), { level: 0, voiceActive: false, silentWarn: true });

  // Continuous zero-level frames after speech: hold expires at +450ms, level snaps <0.005 cleanly to 0,
  // and silentWarn triggers at exactly +3000ms.
  const speech = tracker.onLevel(0.4, t0 + 6500);
  assert.equal(speech.voiceActive, true);
  assert.equal(speech.silentWarn, false);

  let cur = t0 + 6500;
  let state = speech;
  while (cur < t0 + 9440) {
    cur += 60;
    state = tracker.onLevel(0, cur);
    if (cur < t0 + 6950) {
      assert.equal(state.voiceActive, true, `expected hold active at +${cur - (t0 + 6500)}ms`);
    } else {
      assert.equal(state.voiceActive, false, `expected hold expired at +${cur - (t0 + 6500)}ms`);
    }
    assert.equal(state.silentWarn, false);
  }
  assert.equal(state.level, 0, "expected decayed level to snap cleanly to 0");
  assert.deepEqual(tracker.onLevel(0, t0 + 9499), { level: 0, voiceActive: false, silentWarn: false });
  assert.deepEqual(tracker.onLevel(0, t0 + 9500), { level: 0, voiceActive: false, silentWarn: true });
});

test("applyMicCaptureCompleted guards stale/cancelled completions and maps active device & fallback state", () => {
  // Stale generation, stopped capture, or explicit null cancellation must be ignored.
  assert.equal(
    applyMicCaptureCompleted(false, true, { deviceId: "usb-1", label: "USB Mic", fellBackToDefault: false }),
    null,
  );
  assert.equal(
    applyMicCaptureCompleted(true, false, { deviceId: "usb-1", label: "USB Mic", fellBackToDefault: false }),
    null,
  );
  assert.equal(applyMicCaptureCompleted(true, true, null), null);

  // Active capture with fallback notice surfaces exact device id, label, and fallback flag.
  assert.deepEqual(
    applyMicCaptureCompleted(true, true, { deviceId: "builtin", label: "Built-in Mic", fellBackToDefault: true }),
    { ready: true, activeDeviceId: "builtin", activeLabel: "Built-in Mic", fallbackNotice: true },
  );
});
