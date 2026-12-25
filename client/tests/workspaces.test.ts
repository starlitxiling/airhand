import assert from "node:assert/strict";
import { test } from "node:test";
import type { AppWindow, QualitySettings, SavedDevice } from "../src/lib/api.ts";
import { resolvePreferredAppAction } from "../src/lib/session-app.ts";
import {
  defaultWorkspaceName,
  deleteWorkspace,
  loadAppWindowArea,
  loadQuickApps,
  loadWorkspaces,
  matchPreferredAppWindow,
  recordAppWindowSize,
  recordQuickApp,
  saveWorkspaceSnapshot,
  snapshotSessionsForWorkspace,
  togglePinQuickApp,
} from "../src/lib/workspaces.ts";

function installMockStorage() {
  const map = new Map<string, string>();
  const ls = {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => {
      map.set(k, v);
    },
    removeItem: (k: string) => {
      map.delete(k);
    },
    clear: () => map.clear(),
  };
  Object.defineProperty(globalThis, "localStorage", { value: ls, configurable: true });
  return map;
}

const balanced: QualitySettings = {
  fps: 30,
  bitrateKbps: 4000,
  maxShort: 1080,
  adaptive: true,
  codec: "h264",
};

const sampleDevices: SavedDevice[] = [
  {
    code: "123456",
    alias: "办公 Mac",
    name: "MacBook-Pro",
    os: "macOS 15",
    resume: null,
    lastUsed: 1000,
    quality: balanced,
    hostKey: "hk-mac",
    mouse: "auto",
  },
  {
    code: "654321",
    alias: null,
    name: "Win-Desktop",
    os: "Windows 11",
    resume: null,
    lastUsed: 900,
    quality: balanced,
    hostKey: "hk-win",
    mouse: "auto",
  },
];

test("quick apps record, dedup, cap at 4, and preserve pinned entries", () => {
  installMockStorage();
  recordQuickApp("123 456", "Cursor — app.tsx", 10);
  recordQuickApp("123456", "微信", 20);
  togglePinQuickApp("123456", "微信", 20);
  recordQuickApp("123456", "飞书 — 日历", 30);
  recordQuickApp("123456", "Safari — Docs", 40);
  recordQuickApp("123456", "Terminal — zsh", 50);

  const list = loadQuickApps("123456");
  assert.equal(list.length, 4);
  assert.equal(list[0].appName, "微信");
  assert.equal(list[0].pinned, true);
  assert.equal(list[1].appName, "Terminal");
  assert.equal(list[2].appName, "Safari");
  assert.equal(list[3].appName, "飞书");
  // Oldest unpinned entry (Cursor) was evicted while pinned 微信 stayed.
  assert.equal(list.some((x) => x.appName === "Cursor"), false);

  // Updating an existing pinned app keeps pinned flag and refreshes title/lastUsed.
  const updated = recordQuickApp("123456", "微信 — 工作群", 99);
  assert.equal(updated[0].appName, "微信");
  assert.equal(updated[0].pinned, true);
  assert.equal(updated[0].windowTitle, "微信 — 工作群");
  assert.equal(updated[0].lastUsed, 99);

  // Unpinning works cleanly and restores recency-based sorting.
  const unpinned = togglePinQuickApp("123456", "微信", 100);
  assert.equal(unpinned.find((x) => x.appName === "微信")?.pinned, undefined);
});

test("matchPreferredAppWindow prioritizes exact title then parsed app name", () => {
  const windows: AppWindow[] = [
    { id: 1, title: "Cursor — index.ts", width: 1200, height: 800 },
    { id: 2, title: "Cursor — settings.json", width: 1200, height: 800 },
    { id: 3, title: "报告.docx - Microsoft Word", width: 1000, height: 700 },
    { id: 4, title: "微信", width: 900, height: 650 },
  ];

  assert.equal(matchPreferredAppWindow(windows, "Cursor — settings.json")?.id, 2);
  assert.equal(matchPreferredAppWindow(windows, "cursor — SETTINGS.JSON")?.id, 2);
  // App-name fallback picks first/frontmost matching window.
  assert.equal(matchPreferredAppWindow(windows, "Cursor")?.id, 1);
  // Windows `Title - App` parsing.
  assert.equal(matchPreferredAppWindow(windows, "Microsoft Word")?.id, 3);
  assert.equal(matchPreferredAppWindow(windows, "微信")?.id, 4);
  assert.equal(matchPreferredAppWindow(windows, "Figma"), null);
  assert.equal(matchPreferredAppWindow([], "微信"), null);
});

test("resolvePreferredAppAction preserves preferredApp across locked -> unlocked and handles miss", () => {
  const windows: AppWindow[] = [
    { id: 10, title: "飞书 — 群聊", width: 1100, height: 750 },
    { id: 11, title: "微信", width: 900, height: 650 },
  ];

  // Still loading / null: keep pending.
  assert.deepEqual(resolvePreferredAppAction("微信", null, []), {
    nextPreferred: "微信",
    matched: null,
    missedApp: null,
  });

  // Remote locked: keep pending so 1-click unlock auto-opens the app once windows load.
  assert.deepEqual(resolvePreferredAppAction("微信", "locked", []), {
    nextPreferred: "微信",
    matched: null,
    missedApp: null,
  });

  // Unlocked and window exists: auto-select immediately and clear pending.
  assert.deepEqual(resolvePreferredAppAction("微信", "choose", windows), {
    nextPreferred: null,
    matched: windows[1],
    missedApp: null,
  });

  // Unlocked and target app is missing: clear pending and report missedApp hint.
  assert.deepEqual(resolvePreferredAppAction("Photoshop", "choose", windows), {
    nextPreferred: null,
    matched: null,
    missedApp: "Photoshop",
  });
});

test("workspaces snapshot, deduplicate, cap at 8, overwrite, and delete cleanly", () => {
  installMockStorage();
  const snapshot = snapshotSessionsForWorkspace(
    [
      {
        code: "123456",
        hostName: "MacBook-Pro",
        hostKey: null,
        application: true,
        appWindow: { title: "Cursor — main.ts" },
        settings: balanced,
      },
      // Duplicate of same code+mode+preferredApp should collapse.
      {
        code: "123456",
        hostName: "MacBook-Pro",
        hostKey: "hk-mac",
        application: true,
        appWindow: { title: "Cursor — other.ts" },
        settings: balanced,
      },
      {
        code: "654321",
        hostName: "Win-Desktop",
        hostKey: null,
        application: false,
        appWindow: null,
        settings: balanced,
      },
    ],
    sampleDevices,
  );

  assert.equal(snapshot.length, 2);
  assert.equal(snapshot[0].name, "办公 Mac");
  assert.equal(snapshot[0].hostKey, "hk-mac");
  assert.equal(snapshot[0].mode, "application");
  assert.equal(snapshot[0].preferredApp, "Cursor");
  assert.equal(snapshot[0].preset, "balanced");
  assert.equal(snapshot[1].mode, "desktop");
  assert.equal(snapshot[1].preferredApp, undefined);

  assert.equal(defaultWorkspaceName(snapshot, "2 devices"), "办公 Mac + Win-Desktop");

  // Create and overwrite in-place.
  const first = saveWorkspaceSnapshot("Work", snapshot, undefined, 100);
  assert.equal(first.length, 1);
  const wsId = first[0].id;
  const overwritten = saveWorkspaceSnapshot("Work Updated", [snapshot[1]], wsId, 200);
  assert.equal(overwritten.length, 1);
  assert.equal(overwritten[0].id, wsId);
  assert.equal(overwritten[0].name, "Work Updated");
  assert.equal(overwritten[0].items.length, 1);

  // Cap at 8 workspaces.
  for (let i = 0; i < 10; i++) {
    saveWorkspaceSnapshot(`WS ${i}`, snapshot, undefined, 300 + i);
  }
  const capped = loadWorkspaces();
  assert.equal(capped.length, 8);
  assert.equal(capped[0].name, "WS 9");

  // Delete works.
  const afterDel = deleteWorkspace(capped[0].id);
  assert.equal(afterDel.length, 7);
  assert.equal(afterDel.some((w) => w.name === "WS 9"), false);
});

test("workspaces handle corrupt localStorage payloads without throwing", () => {
  const storage = installMockStorage();
  storage.set("airhand.workspaces", "{not valid json");
  storage.set("airhand.quick_apps", "[1,2,3]");
  storage.set("airhand.app_window_sizes", "{broken");
  assert.deepEqual(loadWorkspaces(), []);
  assert.deepEqual(loadQuickApps("123456"), []);
  assert.equal(loadAppWindowArea("123456", "微信"), null);
});

test("per-app window sizes persist by (deviceCode, parsedAppName), cap at 32 entries, and reject tiny/invalid sizes", () => {
  installMockStorage();
  assert.equal(recordAppWindowSize("123 456", "微信 — 工作群", 1160, 800, 100), 928_000);
  // Matches across different chat/document titles of the same app on the same host
  assert.equal(loadAppWindowArea("123456", "微信 — 文件传输助手"), 928_000);
  assert.equal(loadAppWindowArea("123456", "微信"), 928_000);
  // Distinct device does not collide
  assert.equal(loadAppWindowArea("654321", "微信"), null);

  // Windows `Doc - App` title parsing normalizes to the app name
  assert.equal(
    recordAppWindowSize("654321", "report.docx - Microsoft Word", 1320, 880, 200),
    1_161_600,
  );
  assert.equal(loadAppWindowArea("654321", "budget.docx - MICROSOFT WORD"), 1_161_600);

  // Rejects sub-120pt or non-finite values without clobbering existing remembered area
  assert.equal(recordAppWindowSize("123456", "微信", 80, 800, 300), null);
  assert.equal(recordAppWindowSize("123456", "微信", Number.NaN, 800, 300), null);
  assert.equal(loadAppWindowArea("123456", "微信"), 928_000);

  // Caps at 32 most recent entries
  for (let i = 0; i < 35; i++) {
    recordAppWindowSize("123456", `App${i} — doc`, 800 + i, 600, 1000 + i);
  }
  assert.equal(loadAppWindowArea("123456", "微信"), null);
  assert.equal(loadAppWindowArea("123456", "App0 — doc"), null);
  assert.equal(loadAppWindowArea("123456", "App34 — doc"), (800 + 34) * 600);
});
