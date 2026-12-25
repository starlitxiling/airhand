import assert from "node:assert/strict";
import { test } from "node:test";
import { MIN_VIEW_SHORT, ApplicationFit, fitSize, stricter, targetSize, viewMaxShort } from "../src/lib/fit.ts";

test("an application only leaves the console when its own popout is ready", async () => {
  const { applicationHandoff } = await import("../src/lib/visibility.ts");
  assert.equal(applicationHandoff(false, true, true, []), null);
  assert.equal(applicationHandoff(true, false, true, []), null);
  assert.equal(applicationHandoff(true, true, false, []), null);
  assert.equal(applicationHandoff(true, true, true, []), "minimize");
  assert.equal(applicationHandoff(true, true, true, ["desktop"]), "desktop");
});

test("fullscreen fits small gaps without cropping and restores windowed snapping", () => {
  assert.deepEqual(fitSize(1920, 1080, 1984, 1116, false, true), { w: 1984, h: 1116, exact: false });
  assert.deepEqual(fitSize(1920, 1080, 1984, 1200, false, true), { w: 1984, h: 1116, exact: false });
  assert.deepEqual(fitSize(1920, 1080, 1984, 1116), { w: 1920, h: 1080, exact: true });
});

test("native application streams retain source pixels across Retina viewport changes", () => {
  for (const [vw, vh] of [[2560, 1440], [1280, 720], [1440, 860]]) {
    const limit = viewMaxShort(2866, 1718, vw, vh, true);
    assert.deepEqual(targetSize(2866, 1718, limit), [2866, 1718]);
    assert.ok(viewMaxShort(2866, 1718, vw, vh) > 0);
    assert.equal(stricter(1080, limit), 1080);
  }
});

test("standalone resizes coalesce to the latest target and trigger on >6% logical size change", () => {
  const fit = new ApplicationFit();
  assert.deepEqual(fit.request(400, 200), [400, 200]);
  assert.equal(fit.request(500, 400), null);
  assert.equal(fit.request(200, 400), null);
  assert.deepEqual(fit.finish(true), [200, 400]);
  assert.equal(fit.finish(false), null);
  assert.deepEqual(fit.request(200, 400), [200, 400]);
  assert.equal(fit.finish(true), null);
  // Same aspect ratio within <=6% logical size delta (e.g. +4%) is deduplicated.
  assert.equal(fit.request(208, 416), null);
  // Genuine >6% logical window resize at the same aspect ratio triggers native resize.
  assert.deepEqual(fit.request(100, 200), [100, 200]);
  assert.equal(fit.finish(true), null);

  // Seeding initial open dimensions avoids a redundant post-open RPC until size or ratio changes.
  const seeded = new ApplicationFit();
  seeded.seed(900, 620);
  assert.equal(seeded.request(900, 620), null);
  assert.deepEqual(seeded.request(1200, 826.67), [1200, 826.67]);
});

test("ApplicationFit deduplicates float jitter within epsilon against pending and applied ratios", () => {
  const fit = new ApplicationFit();
  assert.equal(fit.request(0, 200), null);
  assert.equal(fit.request(200, 0), null);
  assert.equal(fit.request(Number.NaN, 200), null);
  assert.deepEqual(fit.request(1000, 500), [1000, 500]); // ratio = 2.0
  // Queue a distinct aspect first, then send a ratio within 0.0005 of pending (2.0004):
  // should clear the queued duplicate instead of firing another native resize RPC.
  assert.equal(fit.request(1000, 600), null);
  assert.equal(fit.request(1000.2, 500), null);
  assert.equal(fit.finish(true), null);
  // Small jitter against applied ratio (2.0 vs 2.0004) is ignored.
  assert.equal(fit.request(1000.2, 500), null);
  // Delta >= 0.0005 triggers a new resize.
  assert.deepEqual(fit.request(1000.3, 500), [1000.3, 500]);
});

test("standalone application fills the native content area without pixel snapping", () => {
  assert.deepEqual(fitSize(1433, 859, 1440, 863, true), { w: 1440, h: 863, exact: false });
  assert.deepEqual(fitSize(1433, 859, 1433, 859, true), { w: 1433, h: 859, exact: true });
});

test("targetSize 与被控端 encoder::target_size 一致", () => {
  // 与 client/src-tauri/src/host/encoder/mod.rs 的 sizes 测试相同
  assert.deepEqual(targetSize(1920, 1080, 0), [1920, 1080]);
  assert.deepEqual(targetSize(1921, 1081, 0), [1920, 1080]);
  assert.deepEqual(targetSize(5120, 2880, 0), [3840, 2160]);
  assert.deepEqual(targetSize(1440, 2560, 0), [1440, 2560]);
  assert.deepEqual(targetSize(3840, 2160, 1080), [1920, 1080]);
  assert.deepEqual(targetSize(2560, 1600, 1080), [1728, 1080]);
  assert.deepEqual(targetSize(1280, 720, 1080), [1280, 720]);
  assert.deepEqual(targetSize(1080, 1920, 720), [720, 1280]);
});

test("按显示区域请求的分辨率：编出来的画面不超出显示区域，并且有一边贴满", () => {
  const screens = [[2880, 1800], [3024, 1964], [3456, 2234], [1920, 1080], [2560, 1440], [3840, 2160], [5120, 2880], [1080, 2400], [1366, 768]];
  for (const [w, h] of screens) {
    for (let vw = 400; vw <= 3000; vw += 37) {
      for (let vh = 300; vh <= 2000; vh += 41) {
        const ms = viewMaxShort(w, h, vw, vh);
        const [fw, fh] = targetSize(w, h, ms);
        if (ms === 0) {
          // 屏幕本来就放得下：不限
          assert.ok(w <= vw && h <= vh, `${w}x${h} in ${vw}x${vh}`);
          continue;
        }
        if (ms === MIN_VIEW_SHORT) continue; // 缩略图：允许比显示区域大，由浏览器缩
        const where = `${w}x${h} in ${vw}x${vh}: max_short ${ms} -> ${fw}x${fh}`;
        assert.ok(fw <= vw && fh <= vh, where);
        // 4K 上限之外，至少有一边贴满：短边向下取整最多少 1 个像素（长边少宽高比那么多），
        // 再加上四舍五入和偶数取整
        const slack = Math.ceil(Math.max(w, h) / Math.min(w, h)) + 2;
        if (fw < 3840 && fh < 3840) assert.ok(vw - fw <= slack || vh - fh <= slack, where);
        assert.equal(fitSize(fw, fh, vw, vh).exact, true, where);
      }
    }
  }
});

test("显示区域比屏幕大时不限；缩略图有下限", () => {
  assert.equal(viewMaxShort(1920, 1080, 1920, 1080), 0);
  assert.equal(viewMaxShort(1920, 1080, 2560, 1400), 0);
  assert.equal(viewMaxShort(1920, 1080, 1919, 1080), 1079);
  assert.equal(viewMaxShort(2880, 1800, 320, 200), MIN_VIEW_SHORT);
  assert.equal(viewMaxShort(0, 0, 100, 100), 0);
  assert.equal(viewMaxShort(1920, 1080, 0, 0), 0);
});

test("短边上限取较严的", () => {
  assert.equal(stricter(0, 0), 0);
  assert.equal(stricter(1080, 0), 1080);
  assert.equal(stricter(0, 1001), 1001);
  assert.equal(stricter(1080, 1001), 1001);
  assert.equal(stricter(720, 1001), 720);
});

test("显示：差不多大时 1:1，否则等比缩放", () => {
  assert.deepEqual(fitSize(1600, 1000, 1600, 1000), { w: 1600, h: 1000, exact: true });
  assert.deepEqual(fitSize(1602, 1000, 1920, 1001), { w: 1602, h: 1000, exact: true });
  // 用户选的分辨率比窗口小很多：放大填满
  assert.deepEqual(fitSize(1280, 720, 1920, 1080), { w: 1920, h: 1080, exact: false });
  // 比窗口大（例如窗口刚缩小，新尺寸的画面还没到）：缩小
  assert.deepEqual(fitSize(1728, 1080, 1600, 1000), { w: 1600, h: 1000, exact: false });
});
