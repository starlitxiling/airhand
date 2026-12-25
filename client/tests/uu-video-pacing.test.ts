import assert from "node:assert/strict";
import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import vm from "node:vm";
import type { Codec, QualitySettings } from "../src/lib/api.ts";
import { bestCodec, CODEC_PRIORITY } from "../src/lib/codec.ts";
import * as devices from "../src/lib/devices.ts";
import {
  DEFAULT_PRESET,
  ipadPresetSettings,
  matchPreset,
  PRESETS,
  presetSettings,
  resolveIpadQuality,
} from "../src/lib/presets.ts";
import { VideoPlayer } from "../src/lib/video.ts";
import en from "../src/locales/en.ts";
import zh from "../src/locales/zh.ts";

// ───────────────────── 1. Default crisp 60fps native preset & ProMotion iPad preset ─────────────────────

test("DEFAULT_PRESET is crisp 60fps native-resolution HD while preserving balanced and native presets", () => {
  assert.equal(DEFAULT_PRESET, "hd");
  assert.deepEqual(presetSettings(DEFAULT_PRESET, "h265"), {
    fps: 60,
    bitrateKbps: 20000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
  assert.equal(matchPreset(presetSettings("hd", "h265")), "hd");
  assert.equal(matchPreset(presetSettings("native", "h265")), "native");
  assert.equal(matchPreset(presetSettings("balanced", "h264")), "balanced");
  assert.deepEqual(PRESETS.find((p) => p.id === "balanced")?.settings, {
    fps: 30,
    bitrateKbps: 4000,
    maxShort: 1080,
    adaptive: true,
  });
});

test("ipadPresetSettings and resolveIpadQuality enable 120fps/35Mbps on >=90Hz ProMotion while keeping 60fps fallback and user overrides", () => {
  // Backward-compatible 60Hz defaults when refreshHz omitted or < 90
  assert.deepEqual(ipadPresetSettings("h265"), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
  assert.deepEqual(ipadPresetSettings("h265", false, 60), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // ProMotion >= 90Hz -> 120fps, 35Mbps, native resolution
  assert.deepEqual(ipadPresetSettings("h265", undefined, 120), {
    fps: 120,
    bitrateKbps: 35000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
  assert.deepEqual(ipadPresetSettings("h265", true, 90), {
    fps: 120,
    bitrateKbps: 35000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
    chroma444: true,
  });

  // resolveIpadQuality with no saved quality honors refreshHz
  assert.deepEqual(resolveIpadQuality(null, ["h264", "h265"], "h265", 120), {
    fps: 120,
    bitrateKbps: 35000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
  assert.deepEqual(resolveIpadQuality(null, ["h264", "h265"], "h265", 60), {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // Saved unmodified 60Hz iPad default upgrades cleanly to 120fps on ProMotion
  const savedDefault60: QualitySettings = {
    fps: 60,
    bitrateKbps: 25000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  };
  assert.deepEqual(resolveIpadQuality(savedDefault60, ["h264", "h265"], "h265", 120), {
    fps: 120,
    bitrateKbps: 35000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });

  // User-chosen lower FPS is NOT overridden even on 120Hz ProMotion
  const savedLowerFps: QualitySettings = {
    fps: 30,
    bitrateKbps: 12000,
    maxShort: 1440,
    adaptive: true,
    codec: "h265",
  };
  assert.deepEqual(resolveIpadQuality(savedLowerFps, ["h264", "h265"], "h265", 120), savedLowerFps);

  // Saved unpinned 4:4:4 preserves h265 + chroma444 even when AV1 is available
  const saved444: QualitySettings = {
    fps: 60,
    bitrateKbps: 40000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
    chroma444: true,
  };
  assert.deepEqual(resolveIpadQuality(saved444, ["h264", "h265", "av1"], "av1"), saved444);
});

// ───────────────────── 2. 4:4:4 reconnect preservation & fallback transparency ─────────────────────

test("openSession preserves h265 + chroma444 on reconnect when unpinned and AV1 decoder is also present", async () => {
  const source = fs
    .readFileSync(new URL("../src/lib/actions.ts", import.meta.url), "utf8")
    .replace(/^import[\s\S]*?from "[^"]+";\r?\n/gm, "")
    .replace(/^export\s+\{[^}]+\}\s+from\s+"[^"]+";\r?\n/gm, "");
  const js =
    stripTypeScriptTypes(source).replace(/\bexport\s+/g, "") +
    "\nglobalThis.openSession = openSession;";

  const created: any[] = [];
  const state: any = {
    view: "new",
    draft: { digits: [], mode: "desktop", preset: DEFAULT_PRESET, busy: false, error: null },
    sessions: [],
    devices: [],
    devicesSaved: true,
    immersive: false,
    decoders: ["h264", "h265", "av1"] as Codec[],
  };
  const store = {
    get: () => state,
    newTab: () => {
      state.draft = { digits: [], mode: "desktop", preset: DEFAULT_PRESET, busy: false, error: null };
    },
    closeDraft: () => {
      state.draft = null;
    },
    setView: (v: string) => {
      state.view = v;
    },
    patchDraft: (p: any) => Object.assign(state.draft, p),
    add: (s: any) => {
      state.sessions.push(s);
      state.draft = null;
    },
    setDevices: (d: any[]) => {
      state.devices = d;
    },
  };
  class FakeSession {
    id = `s${created.length + 1}`;
    code: string;
    settings: QualitySettings;
    application: boolean;
    hostKey = null;
    hostName = "studio-mac";
    hostOs = "macOS";
    resumeToken = null;
    mouseMode = "auto";
    sid: number | null = 1;
    state = "live";
    constructor(code: string, settings: QualitySettings, _saved: any, _pairing: any, _kind: any, app: boolean) {
      this.code = code;
      this.settings = settings;
      this.application = Boolean(app);
      created.push(this);
    }
    async open() {}
    dispose() {}
  }
  const sandbox: any = {
    console,
    Date,
    Promise,
    setTimeout,
    api: { kind: "desktop", saveDevices: async () => {}, frame: null },
    toProblem: (e: any) => e,
    bestCodec,
    CODEC_PRIORITY,
    checkWebBuildUpdate: async () => false,
    getDetectedIpadRefreshHz: async () => 60,
    isIpadMode: () => false,
    isIpadWebClient: () => false,
    resolveIpadConnectQuality: () => {
      throw new Error("desktop path must not use iPad resolver");
    },
    devices,
    OS: "mac",
    RemoteSession: FakeSession,
    emptyDraft: () => ({}),
    store,
  };
  vm.runInNewContext(js, sandbox);

  // 1. Saved unpinned h265 + chroma444 must NOT be upgraded to AV1 and lose chroma444
  await sandbox.openSession("111111", {
    fps: 60,
    bitrateKbps: 30000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
    chroma444: true,
  });
  assert.equal(created[0].settings.codec, "h265");
  assert.equal(created[0].settings.chroma444, true);

  // 2. Unpinned h264 with chroma444 requested upgrades to h265 + chroma444 when h265 decoder exists
  await sandbox.openSession("222222", {
    fps: 60,
    bitrateKbps: 20000,
    maxShort: 0,
    adaptive: true,
    codec: "h264",
    chroma444: true,
  });
  assert.equal(created[1].settings.codec, "h265");
  assert.equal(created[1].settings.chroma444, true);

  // 3. Unpinned standard 4:2:0 h265 still upgrades to AV1 when available
  await sandbox.openSession("333333", {
    fps: 60,
    bitrateKbps: 20000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
  });
  assert.equal(created[2].settings.codec, "av1");
  assert.equal(created[2].settings.chroma444, undefined);

  // 4. If h265 decoder is unavailable, falls back to AV1 and clears chroma444
  state.decoders = ["h264", "av1"];
  await sandbox.openSession("444444", {
    fps: 60,
    bitrateKbps: 20000,
    maxShort: 0,
    adaptive: true,
    codec: "h265",
    chroma444: true,
  });
  assert.equal(created[3].settings.codec, "av1");
  assert.equal(created[3].settings.chroma444, undefined);
});

test("QualityPanel 4:4:4 fallback i18n keys and markup stay aligned", () => {
  assert.ok(typeof zh["quality.chroma444Fallback"] === "string" && zh["quality.chroma444Fallback"].includes("4:2:0"));
  assert.ok(typeof en["quality.chroma444Fallback"] === "string" && en["quality.chroma444Fallback"].includes("4:2:0"));
  const panelSrc = fs.readFileSync(new URL("../src/components/QualityPanel.tsx", import.meta.url), "utf8");
  assert.match(panelSrc, /cur\.chroma444.*s\.encoder.*!s\.encoder\?\.chroma444/);
  assert.match(panelSrc, /quality\.chroma444Fallback/);
});

// ───────────────────── 3. High-Refresh 90/120/144Hz Pacing & True First-Paint Curtain Reveal ─────────────────────

function createHighRefreshHarness() {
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

  const timeline: string[] = [];
  const drawn: { seq: number; at: number }[] = [];
  let recoveredCount = 0;
  let presentedCount = 0;
  let createdFrames = 0;
  let closedFrames = 0;

  const makeFrame = (seq: number) => {
    createdFrames++;
    return {
      seq,
      timestamp: seq * 1000,
      displayWidth: 2560,
      displayHeight: 1440,
      closed: false,
      close() {
        assert.equal(this.closed, false, `frame ${seq} double-closed`);
        this.closed = true;
        closedFrames++;
      },
    };
  };

  const sync = { enabled: false, onVideo: (_h: number, now: number) => now };
  const player = new VideoPlayer({
    canvas: { width: 0, height: 0 } as any,
    ctx: {
      drawImage: (frame: any) => {
        assert.equal(frame.closed, false);
        timeline.push(`draw:${frame.seq}`);
        drawn.push({ seq: frame.seq, at: fakeNow });
      },
    } as any,
    sync: sync as any,
    requestKeyframe() {},
    unsupported() {},
    recovered() {
      recoveredCount++;
      timeline.push("recovered");
    },
    resized() {},
    presented() {
      presentedCount++;
      timeline.push("presented");
    },
  });

  const deliver = (seq: number, hostUs: number, arrivalMs: number, key = seq === 1) => {
    fakeNow = arrivalMs;
    player.push({ seq, key, codec: "av1", width: 2560, height: 1440, captureUs: hostUs }, new Uint8Array(4));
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
    timeline,
    drawn,
    deliver,
    tickRaf,
    recoveredCount: () => recoveredCount,
    presentedCount: () => presentedCount,
    counts: () => ({ createdFrames, closedFrames }),
    cleanup,
  };
}

test("VideoPlayer fires recovered() only AFTER actual canvas draw (true first-paint curtain reveal)", () => {
  const h = createHighRefreshHarness();
  try {
    // 1. Decode frame 1 — queued for rAF, NOT painted yet -> recovered() must NOT have fired!
    h.deliver(1, 0, 1000, true);
    assert.equal(h.drawn.length, 0);
    assert.equal(h.recoveredCount(), 0, "curtain must stay up until canvas is actually painted");
    assert.equal(h.player.latest, null);

    // 2. rAF paints frame 1 -> draw happens strictly BEFORE recovered() and presented()
    h.tickRaf(1008.33);
    assert.equal(h.drawn.length, 1);
    assert.equal(h.recoveredCount(), 1);
    assert.equal(h.presentedCount(), 1);
    assert.deepEqual(h.timeline, ["draw:1", "recovered", "presented"]);
    assert.ok(h.player.latest !== null);

    // 3. Subsequent frame paints without re-firing recovered()
    h.deliver(2, 8_333, 1010, false);
    h.tickRaf(1016.66);
    assert.equal(h.recoveredCount(), 1, "recovered() fires only once per configure/reset");
    assert.equal(h.presentedCount(), 2);

    // 4. reset() before rAF paints an uncommitted frame must NOT fire recovered()
    h.player.reset();
    h.deliver(3, 16_666, 1020, true);
    assert.equal(h.recoveredCount(), 1);
    h.player.reset();
    h.tickRaf(1025);
    assert.equal(h.recoveredCount(), 1, "discarded unrendered frame must never lift curtain");

    // 5. Next keyframe painted after reset fires recovered() once again
    h.deliver(4, 25_000, 1030, true);
    assert.equal(h.recoveredCount(), 1);
    h.tickRaf(1038);
    assert.equal(h.recoveredCount(), 2);
  } finally {
    h.cleanup();
  }
  assert.equal(h.counts().closedFrames, h.counts().createdFrames, "zero VideoFrame leaks");
});

test("VideoPlayer 120Hz and 144Hz passive streams lock onto high-refresh VSync and switch to 0ms interactive on noteInput", () => {
  for (const hz of [90, 120, 144]) {
    const h = createHighRefreshHarness();
    try {
      const period = 1000 / hz;
      const jitterPattern = [-2.0, 1.8, -1.5, 2.2, -1.7, 1.4, -2.1, 1.9];
      const events: { seq: number; hostUs: number; arrivalMs: number }[] = [];
      for (let i = 1; i <= 50; i++) {
        const hostMs = i * period;
        const jitter = i <= 12 ? 0 : jitterPattern[(i - 1) % jitterPattern.length];
        events.push({ seq: i, hostUs: Math.round(hostMs * 1000), arrivalMs: 1000 + hostMs + jitter });
      }
      events.sort((a, b) => a.arrivalMs - b.arrivalMs);

      let evIdx = 0;
      for (let tick = 0; tick <= 65; tick++) {
        const rafMs = 1000 + tick * period;
        while (evIdx < events.length && events[evIdx].arrivalMs <= rafMs) {
          const ev = events[evIdx++];
          h.deliver(ev.seq, ev.hostUs, ev.arrivalMs, ev.seq === 1);
        }
        h.tickRaf(rafMs);
      }

      // Verify steady-state passive high-refresh cadence: frames drawn smoothly without stalls or drops
      const steady = h.drawn.filter((d) => d.seq >= 20 && d.seq <= 45);
      assert.equal(steady.length, 26, `${hz}Hz passive stream should present every steady-state frame without drops`);
      for (let i = 1; i < steady.length; i++) {
        const dt = steady[i].at - steady[i - 1].at;
        assert.ok(
          dt >= period * 0.5 && dt <= period * 2.1,
          `${hz}Hz steady frame interval out of bounds: dt=${dt.toFixed(2)}ms (period=${period.toFixed(2)}ms)`,
        );
      }

      // Now verify noteInput immediately switches high-refresh passive mode to 0ms interactive mode!
      const baseMs = 1000 + 66 * period;
      const f51 = h.deliver(51, Math.round(51 * period * 1000), baseMs + 1, false);
      const f52 = h.deliver(52, Math.round(52 * period * 1000), baseMs + 2, false);
      assert.equal(f51.closed, false);
      assert.equal(f52.closed, false);
      h.player.noteInput(baseMs + 2.5);
      h.tickRaf(baseMs + period);
      assert.equal(f51.closed, true, `${hz}Hz interactive input must immediately close superseded frame`);
      assert.equal(h.drawn.at(-1)?.seq, 52, `${hz}Hz interactive input must present freshest frame with 0ms buffer`);
    } finally {
      h.cleanup();
    }
    assert.equal(h.counts().closedFrames, h.counts().createdFrames, `${hz}Hz zero VideoFrame leaks`);
  }
});
