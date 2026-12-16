import assert from "node:assert/strict";
import test from "node:test";
import type { InputEvent } from "../src/lib/api";
import { RemoteInput } from "../src/lib/input.ts";

class FakeCanvas {
  private listeners = new Map<string, Set<(e: unknown) => void>>();
  ownerDocument = null;
  addEventListener(type: string, fn: (e: unknown) => void, opts?: { signal?: AbortSignal }) {
    let set = this.listeners.get(type);
    if (!set) {
      set = new Set();
      this.listeners.set(type, set);
    }
    set.add(fn);
    opts?.signal?.addEventListener("abort", () => set?.delete(fn));
  }
  dispatch(type: string, event: Record<string, unknown>) {
    const ev = {
      preventDefault() {},
      stopPropagation() {},
      clientX: 50,
      clientY: 50,
      pointerId: 1,
      pointerType: "pen",
      button: 0,
      buttons: 0,
      pressure: 0,
      tiltX: 0,
      tiltY: 0,
      twist: 0,
      ...event,
    };
    for (const fn of this.listeners.get(type) ?? []) fn(ev);
  }
  getBoundingClientRect() {
    return { left: 0, top: 0, width: 100, height: 100 };
  }
  focus() {}
  setPointerCapture() {}
}

function flushMicrotasks(): Promise<void> {
  return new Promise((r) => queueMicrotask(() => queueMicrotask(r)));
}

test("RemoteInput emits Apple Pencil Stylus events with eraser and pressure when shouldUseStylus is true", async () => {
  const canvas = new FakeCanvas();
  const sent: InputEvent[] = [];
  const input = new RemoteInput(
    canvas as unknown as HTMLElement,
    () => true,
    (evs) => sent.push(...evs),
  );
  input.interactive = true;
  input.shouldUseStylus = () => true;

  canvas.dispatch("pointermove", { pointerType: "pen", clientX: 20, clientY: 30, pressure: 0 });
  canvas.dispatch("pointerdown", {
    pointerType: "pen",
    clientX: 25,
    clientY: 35,
    pressure: 0.75,
    tiltX: -12,
    tiltY: 28,
    twist: 90,
    button: 0,
    buttons: 1,
  });
  canvas.dispatch("pointermove", {
    pointerType: "pen",
    clientX: 40,
    clientY: 50,
    pressure: 0.85,
    tiltX: 10,
    tiltY: -5,
    twist: 100,
    buttons: 1,
  });
  canvas.dispatch("pointerup", {
    pointerType: "pen",
    clientX: 40,
    clientY: 50,
    pressure: 0,
    buttons: 0,
  });
  await flushMicrotasks();

  assert.equal(sent.length, 4);
  assert.equal(sent[0].type, "stylus");
  assert.equal(sent[0].phase, "hover");
  assert.equal(sent[1].type, "stylus");
  assert.equal(sent[1].phase, "down");
  assert.equal(sent[1].pressure, 0.75);
  assert.equal(sent[1].tiltX, -12);
  assert.equal(sent[1].tiltY, 28);
  assert.equal(sent[1].twist, 90);
  assert.equal(sent[1].eraser, false);
  assert.equal(sent[2].type, "stylus");
  assert.equal(sent[2].phase, "move");
  assert.equal(sent[3].type, "stylus");
  assert.equal(sent[3].phase, "up");

  // Eraser button detection
  sent.length = 0;
  canvas.dispatch("pointerdown", {
    pointerType: "pen",
    clientX: 60,
    clientY: 60,
    pressure: 0.6,
    button: 5,
    buttons: 32,
  });
  await flushMicrotasks();
  assert.equal(sent.length, 1);
  assert.equal(sent[0].type, "stylus");
  assert.equal(sent[0].eraser, true);

  input.dispose();
});

test("RemoteInput enforces 350ms Palm Rejection during and after Apple Pencil strokes", async () => {
  const origNow = performance.now.bind(performance);
  let fakeNow = 1000;
  performance.now = () => fakeNow;
  try {
    const canvas = new FakeCanvas();
    const sent: InputEvent[] = [];
    const input = new RemoteInput(
      canvas as unknown as HTMLElement,
      () => true,
      (evs) => sent.push(...evs),
    );
    input.interactive = true;
    input.shouldUseStylus = () => true;

    // Pen down & up at t=1000
    canvas.dispatch("pointerdown", { pointerType: "pen", pointerId: 10, pressure: 0.5, buttons: 1 });
    canvas.dispatch("pointerup", { pointerType: "pen", pointerId: 10, pressure: 0, buttons: 0 });
    await flushMicrotasks();
    sent.length = 0;

    // Touch at t=1200 (200ms < 350ms) MUST be rejected as palm!
    fakeNow = 1200;
    canvas.dispatch("pointerdown", { pointerType: "touch", pointerId: 20, clientX: 80, clientY: 80 });
    canvas.dispatch("pointerup", { pointerType: "touch", pointerId: 20, clientX: 80, clientY: 80 });
    await flushMicrotasks();
    assert.equal(sent.length, 0, "touch within 350ms after pen up must be ignored");

    // Touch at t=1400 (400ms >= 350ms) MUST be accepted as normal tap!
    fakeNow = 1400;
    canvas.dispatch("pointerdown", { pointerType: "touch", pointerId: 21, clientX: 80, clientY: 80 });
    canvas.dispatch("pointerup", { pointerType: "touch", pointerId: 21, clientX: 80, clientY: 80 });
    await flushMicrotasks();
    assert.ok(
      sent.some((e) => e.type === "mouseButton" && e.button === "left" && e.down),
      "touch after 350ms cooldown must work normally",
    );

    input.dispose();
  } finally {
    performance.now = origNow;
  }
});

test("RemoteInput falls back to standard mouse events when shouldUseStylus is false (legacy host)", async () => {
  const canvas = new FakeCanvas();
  const sent: InputEvent[] = [];
  const input = new RemoteInput(
    canvas as unknown as HTMLElement,
    () => true,
    (evs) => sent.push(...evs),
  );
  input.interactive = true;
  input.shouldUseStylus = () => false;

  canvas.dispatch("pointerdown", { pointerType: "pen", clientX: 50, clientY: 50, buttons: 1 });
  canvas.dispatch("pointerup", { pointerType: "pen", clientX: 50, clientY: 50, buttons: 0 });
  await flushMicrotasks();

  assert.ok(sent.every((e) => e.type !== "stylus"));
  assert.ok(sent.some((e) => e.type === "mouseButton" && e.button === "left" && e.down));
  assert.ok(sent.some((e) => e.type === "mouseButton" && e.button === "left" && !e.down));

  input.dispose();
});

test("RemoteInput hover without pointerleave never permanently locks touch input", async () => {
  const origNow = performance.now.bind(performance);
  let fakeNow = 2000;
  performance.now = () => fakeNow;
  try {
    const canvas = new FakeCanvas();
    const sent: InputEvent[] = [];
    const input = new RemoteInput(
      canvas as unknown as HTMLElement,
      () => true,
      (evs) => sent.push(...evs),
    );
    input.interactive = true;
    input.shouldUseStylus = () => true;

    // Hover over screen without touching down, and without firing pointerleave
    canvas.dispatch("pointermove", { pointerType: "pen", pointerId: 30, clientX: 50, clientY: 50, pressure: 0 });
    await flushMicrotasks();
    sent.length = 0;

    // Touch within 350ms is rejected as palm
    fakeNow = 2200;
    canvas.dispatch("pointerdown", { pointerType: "touch", pointerId: 31, clientX: 70, clientY: 70 });
    canvas.dispatch("pointerup", { pointerType: "touch", pointerId: 31, clientX: 70, clientY: 70 });
    await flushMicrotasks();
    assert.equal(sent.length, 0);

    // After 350ms without further pen events, touch MUST recover even if pointerleave was never fired
    fakeNow = 2400;
    canvas.dispatch("pointerdown", { pointerType: "touch", pointerId: 32, clientX: 70, clientY: 70 });
    canvas.dispatch("pointerup", { pointerType: "touch", pointerId: 32, clientX: 70, clientY: 70 });
    await flushMicrotasks();
    assert.ok(sent.some((e) => e.type === "mouseButton" && e.button === "left" && e.down));

    input.dispose();
  } finally {
    performance.now = origNow;
  }
});

test("RemoteInput sends cancel on pointerleave after pointerup so host exits proximity", async () => {
  const canvas = new FakeCanvas();
  const sent: InputEvent[] = [];
  const input = new RemoteInput(
    canvas as unknown as HTMLElement,
    () => true,
    (evs) => sent.push(...evs),
  );
  input.interactive = true;
  input.shouldUseStylus = () => true;

  canvas.dispatch("pointerdown", { pointerType: "pen", pointerId: 40, pressure: 0.6, buttons: 1 });
  canvas.dispatch("pointerup", { pointerType: "pen", pointerId: 40, pressure: 0, buttons: 0 });
  canvas.dispatch("pointerleave", { pointerType: "pen", pointerId: 40, pressure: 0, buttons: 0 });
  await flushMicrotasks();

  assert.equal(sent.length, 3);
  assert.equal(sent[0].type, "stylus");
  assert.equal(sent[0].phase, "down");
  assert.equal(sent[1].type, "stylus");
  assert.equal(sent[1].phase, "up");
  assert.equal(sent[2].type, "stylus");
  assert.equal(sent[2].phase, "cancel");

  input.dispose();
});
