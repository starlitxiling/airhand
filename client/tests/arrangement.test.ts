import assert from "node:assert/strict";
import test from "node:test";
import {
  computeStageLayout,
  encodePlacement,
  projectDragToPlacement,
  sanitizePlacement,
} from "../src/lib/arrangement.ts";

test("sanitizes and encodes placement consistently with Rust backend", () => {
  assert.equal(encodePlacement({ edge: "right", align: 0.5 }), "right:0.50");
  assert.equal(encodePlacement({ edge: "bottom", align: Number.NaN }), "bottom:0.50");
  assert.deepEqual(sanitizePlacement({ edge: "left", align: 3.2 }), { edge: "left", align: 1.35 });
  assert.deepEqual(sanitizePlacement({ edge: "top", align: -2.0 }), { edge: "top", align: -0.35 });
});

test("keeps primary centered and secondary touching every snapped edge inside stage bounds", () => {
  const stageW = 460;
  const stageH = 136;
  const primary = { width: 3840, height: 2160 };
  const secondary = { width: 1920, height: 1080 };

  for (const edge of ["left", "right", "top", "bottom"] as const) {
    const layout = computeStageLayout(stageW, stageH, primary, secondary, { edge, align: 0.5 });
    assert.ok(Math.abs(layout.primary.x + layout.primary.w / 2 - stageW / 2) < 0.5);
    assert.ok(Math.abs(layout.primary.y + layout.primary.h / 2 - stageH / 2) < 0.5);
    assert.ok(layout.secondary.x >= 0);
    assert.ok(layout.secondary.y >= 0);
    assert.ok(layout.secondary.x + layout.secondary.w <= stageW + 0.5);
    assert.ok(layout.secondary.y + layout.secondary.h <= stageH + 0.5);

    if (edge === "right") {
      assert.ok(Math.abs(layout.secondary.x - (layout.primary.x + layout.primary.w)) < 0.5);
    } else if (edge === "left") {
      assert.ok(Math.abs(layout.secondary.x + layout.secondary.w - layout.primary.x) < 0.5);
    } else if (edge === "bottom") {
      assert.ok(Math.abs(layout.secondary.y - (layout.primary.y + layout.primary.h)) < 0.5);
    } else {
      assert.ok(Math.abs(layout.secondary.y + layout.secondary.h - layout.primary.y) < 0.5);
    }
  }
});

test("projects drag positions to the right edge with magnetic center and flush detents", () => {
  const layout = computeStageLayout(
    460,
    136,
    { width: 3840, height: 2160 },
    { width: 1920, height: 1080 },
    { edge: "right", align: 0.5 },
  );
  const { primary, secondary } = layout;

  const below = projectDragToPlacement(
    primary.x + primary.w / 2 + 1,
    primary.y + primary.h + secondary.h / 2,
    primary,
    secondary.w,
    secondary.h,
  );
  assert.deepEqual(below.placement, { edge: "bottom", align: 0.5 });
  assert.equal(below.snappedDetent, 0.5);

  const leftTop = projectDragToPlacement(
    primary.x - secondary.w / 2,
    primary.y + secondary.h / 2,
    primary,
    secondary.w,
    secondary.h,
  );
  assert.deepEqual(leftTop.placement, { edge: "left", align: 0 });
  assert.equal(leftTop.snappedDetent, 0);

  const topRight = projectDragToPlacement(
    primary.x + primary.w - secondary.w / 2,
    primary.y - secondary.h / 2,
    primary,
    secondary.w,
    secondary.h,
  );
  assert.deepEqual(topRight.placement, { edge: "top", align: 1 });
  assert.equal(topRight.snappedDetent, 1);
});
