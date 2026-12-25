// 原子化同目录暂存上传编排器单元测试（src/lib/file-upload-staging.ts）
import assert from "node:assert/strict";
import fs from "node:fs";
import { test } from "node:test";
import { base64ToBytes } from "../src/lib/b64.ts";
import {
  buildStagingPartName,
  isReservedStagingName,
  joinRemotePath,
  uploadFileAtomically,
  type AtomicUploadTransport,
  type UploadChunkSource,
} from "../src/lib/file-upload-staging.ts";

function makeMemorySource(name: string, payload: Uint8Array): UploadChunkSource {
  return {
    name,
    size: payload.byteLength,
    async readSlice(offset: number, end: number): Promise<Uint8Array> {
      return payload.subarray(offset, end);
    },
  };
}

class MemoryRemoteFs {
  readonly files = new Map<string, Uint8Array>();
  readonly writes: Array<{ path: string; offset: number; truncate: boolean; len: number }> = [];
  readonly renames: Array<{ from: string; to: string }> = [];
  readonly deletes: string[] = [];

  transport(overrides?: {
    failWriteAtCall?: number;
    rejectWriteAtCall?: number;
    failRename?: string;
    onWrite?: (callIndex: number, path: string, offset: number) => void;
  }): AtomicUploadTransport {
    let writeCall = 0;
    return {
      writeChunk: async (path, offset, truncate, dataB64) => {
        writeCall += 1;
        overrides?.onWrite?.(writeCall, path, offset);
        if (overrides?.rejectWriteAtCall === writeCall) {
          throw new Error("connection reset mid-upload");
        }
        if (overrides?.failWriteAtCall === writeCall) {
          return { ok: false, error: "ENOSPC: disk full" };
        }
        const chunk = base64ToBytes(dataB64);
        this.writes.push({ path, offset, truncate, len: chunk.byteLength });
        const prev = truncate && offset === 0 ? new Uint8Array(0) : (this.files.get(path) ?? new Uint8Array(0));
        const nextLen = Math.max(prev.byteLength, offset + chunk.byteLength);
        const merged = new Uint8Array(nextLen);
        merged.set(prev, 0);
        merged.set(chunk, offset);
        this.files.set(path, merged);
        return { ok: true, error: null };
      },
      rename: async (from, to) => {
        this.renames.push({ from, to });
        if (overrides?.failRename) {
          return { ok: false, error: overrides.failRename };
        }
        const data = this.files.get(from);
        if (!data) {
          return { ok: false, error: "source not found" };
        }
        this.files.set(to, data);
        this.files.delete(from);
        return { ok: true, error: null };
      },
      delete: async (path) => {
        this.deletes.push(path);
        this.files.delete(path);
        return { ok: true, error: null };
      },
    };
  }
}

test("joinRemotePath 与 buildStagingPartName：兼容 Unix/Windows 分隔符并防止超长文件名溢出", () => {
  assert.equal(joinRemotePath("/Users/alice/Docs", "/", "report.pdf"), "/Users/alice/Docs/report.pdf");
  assert.equal(joinRemotePath("/", "/", "report.pdf"), "/report.pdf");
  assert.equal(joinRemotePath("C:\\Users\\Alice", "\\", "report.pdf"), "C:\\Users\\Alice\\report.pdf");
  assert.equal(joinRemotePath("C:\\", "\\", "report.pdf"), "C:\\report.pdf");
  assert.equal(buildStagingPartName("foo.txt", "abc123"), ".airhand-upload-foo.txt.abc123.part");

  const longName = `${"中文文件名".repeat(40)}.bin`;
  const staged = buildStagingPartName(longName, "deadbeef");
  assert.ok(staged.startsWith(".airhand-upload-"));
  assert.ok(staged.endsWith(".deadbeef.part"));
  assert.ok(new TextEncoder().encode(staged).byteLength <= 240);
});

test("多块完整上传：全部写入 .part 暂存文件后再原子 rename 替换已有目标文件", async () => {
  const fs = new MemoryRemoteFs();
  const existing = new TextEncoder().encode("OLD-IMPORTANT-DATA");
  fs.files.set("/remote/dir/foo.txt", existing);

  const payload = new Uint8Array(10);
  for (let i = 0; i < payload.length; i++) payload[i] = 65 + i; // "ABCDEFGHIJ"

  const progressLog: number[] = [];
  const res = await uploadFileAtomically({
    cwd: "/remote/dir",
    sep: "/",
    file: makeMemorySource("foo.txt", payload),
    transport: fs.transport(),
    chunkSize: 4,
    nonce: "nonce01",
    onProgress: (pct) => progressLog.push(pct),
  });

  const expectedPart = "/remote/dir/.airhand-upload-foo.txt.nonce01.part";
  assert.deepEqual(res, {
    status: "committed",
    targetPath: "/remote/dir/foo.txt",
    partPath: expectedPart,
  });
  // 3 chunks: 4 + 4 + 2 bytes, 全部写向 .part，从未直接写目标文件
  assert.equal(fs.writes.length, 3);
  assert.ok(fs.writes.every((w) => w.path === expectedPart));
  assert.deepEqual(
    fs.writes.map((w) => [w.offset, w.truncate, w.len]),
    [
      [0, true, 4],
      [4, false, 4],
      [8, false, 2],
    ],
  );
  // 全部写入确认后再执行一次原子 rename
  assert.deepEqual(fs.renames, [{ from: expectedPart, to: "/remote/dir/foo.txt" }]);
  assert.deepEqual(fs.deletes, []);
  assert.equal(fs.files.has(expectedPart), false);
  assert.deepEqual(fs.files.get("/remote/dir/foo.txt"), payload);
  assert.deepEqual(progressLog, [0, 40, 80, 100]);
});

test("分块传输中途失败：清理 .part 暂存文件、绝不调用 rename 且原有目标文件完好无损", async () => {
  const fs = new MemoryRemoteFs();
  const original = new TextEncoder().encode("EXISTING-ORIGINAL-CONTENT");
  fs.files.set("C:\\Work\\data.bin", original);

  const payload = new Uint8Array(12).fill(0x5a);
  const expectedPart = "C:\\Work\\.airhand-upload-data.bin.err002.part";

  await assert.rejects(
    () =>
      uploadFileAtomically({
        cwd: "C:\\Work",
        sep: "\\",
        file: makeMemorySource("data.bin", payload),
        transport: fs.transport({ failWriteAtCall: 2 }),
        chunkSize: 4,
        nonce: "err002",
      }),
    /ENOSPC: disk full/,
  );

  assert.equal(fs.writes.length, 1, "第 1 块已写入，第 2 块失败");
  assert.deepEqual(fs.renames, [], "失败时严禁调用 fsRename");
  assert.deepEqual(fs.deletes, [expectedPart], "失败后必须尽力删除 .part");
  assert.equal(fs.files.has(expectedPart), false);
  assert.deepEqual(fs.files.get("C:\\Work\\data.bin"), original, "原有文件必须一字节不变");
});

test("分块传输中途断连抛错（reject）：同样清理 .part 且不调用 rename", async () => {
  const fs = new MemoryRemoteFs();
  const original = new TextEncoder().encode("SAFE-ORIGINAL");
  fs.files.set("/srv/app.db", original);

  const expectedPart = "/srv/.airhand-upload-app.db.netdrop.part";
  await assert.rejects(
    () =>
      uploadFileAtomically({
        cwd: "/srv",
        sep: "/",
        file: makeMemorySource("app.db", new Uint8Array(10).fill(9)),
        transport: fs.transport({ rejectWriteAtCall: 2 }),
        chunkSize: 4,
        nonce: "netdrop",
      }),
    /connection reset mid-upload/,
  );

  assert.deepEqual(fs.renames, []);
  assert.deepEqual(fs.deletes, [expectedPart]);
  assert.deepEqual(fs.files.get("/srv/app.db"), original);
});

test("用户中途取消上传（AbortSignal）：立即停止后续分块、删除 .part 且绝不调用 rename", async () => {
  const fs = new MemoryRemoteFs();
  const original = new TextEncoder().encode("DO-NOT-OVERWRITE-ME");
  fs.files.set("/home/u/video.mp4", original);

  const ctrl = new AbortController();
  const payload = new Uint8Array(16).fill(0x22);
  const expectedPart = "/home/u/.airhand-upload-video.mp4.cancel99.part";

  const res = await uploadFileAtomically({
    cwd: "/home/u",
    sep: "/",
    file: makeMemorySource("video.mp4", payload),
    transport: fs.transport(),
    chunkSize: 4,
    nonce: "cancel99",
    signal: ctrl.signal,
    onProgress: (_pct, uploaded) => {
      if (uploaded >= 8) {
        ctrl.abort();
      }
    },
  });

  assert.deepEqual(res, {
    status: "cancelled",
    targetPath: "/home/u/video.mp4",
    partPath: expectedPart,
    cleanedUp: true,
  });
  assert.equal(fs.writes.length, 2, "取消后不得继续发送第 3、4 块");
  assert.deepEqual(fs.renames, [], "取消后严禁调用 fsRename");
  assert.deepEqual(fs.deletes, [expectedPart], "取消后必须删除 .part 暂存文件");
  assert.equal(fs.files.has(expectedPart), false);
  assert.deepEqual(fs.files.get("/home/u/video.mp4"), original);
});

test("最后一块在途时被取消：不执行 rename，清理 .part 并保留原文件", async () => {
  const fs = new MemoryRemoteFs();
  const original = new TextEncoder().encode("KEEP-ORIGINAL");
  fs.files.set("/tmp/last.txt", original);

  const ctrl = new AbortController();
  const expectedPart = "/tmp/.airhand-upload-last.txt.race01.part";

  const res = await uploadFileAtomically({
    cwd: "/tmp",
    sep: "/",
    file: makeMemorySource("last.txt", new Uint8Array([1, 2, 3])),
    transport: fs.transport({
      onWrite: () => {
        ctrl.abort();
      },
    }),
    chunkSize: 4,
    nonce: "race01",
    signal: ctrl.signal,
  });

  assert.equal(res.status, "cancelled");
  assert.deepEqual(fs.renames, [], "在途取消不得提交 rename");
  assert.deepEqual(fs.deletes, [expectedPart]);
  assert.deepEqual(fs.files.get("/tmp/last.txt"), original);
});

test("0 字节空文件上传：先暂存空 .part 再原子 rename 替换目标文件", async () => {
  const fs = new MemoryRemoteFs();
  fs.files.set("/remote/empty.log", new TextEncoder().encode("previous-non-empty"));

  const progressLog: number[] = [];
  const res = await uploadFileAtomically({
    cwd: "/remote",
    sep: "/",
    file: makeMemorySource("empty.log", new Uint8Array(0)),
    transport: fs.transport(),
    nonce: "zero00",
    onProgress: (pct) => progressLog.push(pct),
  });

  const expectedPart = "/remote/.airhand-upload-empty.log.zero00.part";
  assert.deepEqual(res, {
    status: "committed",
    targetPath: "/remote/empty.log",
    partPath: expectedPart,
  });
  assert.deepEqual(fs.writes, [{ path: expectedPart, offset: 0, truncate: true, len: 0 }]);
  assert.deepEqual(fs.renames, [{ from: expectedPart, to: "/remote/empty.log" }]);
  assert.deepEqual(fs.deletes, []);
  assert.equal(fs.files.has(expectedPart), false);
  assert.deepEqual(fs.files.get("/remote/empty.log"), new Uint8Array(0));
  assert.deepEqual(progressLog, [100]);
});

test("rename 提交失败（如目标为同名目录）：自动清理 .part 并向上抛出错误", async () => {
  const fs = new MemoryRemoteFs();
  const expectedPart = "/remote/.airhand-upload-docs.dircol.part";

  await assert.rejects(
    () =>
      uploadFileAtomically({
        cwd: "/remote",
        sep: "/",
        file: makeMemorySource("docs", new Uint8Array([10, 20, 30])),
        transport: fs.transport({ failRename: "refusing to overwrite existing directory with a file" }),
        nonce: "dircol",
      }),
    /refusing to overwrite existing directory with a file/,
  );

  assert.equal(fs.writes.length, 1);
  assert.deepEqual(fs.renames, [{ from: expectedPart, to: "/remote/docs" }]);
  assert.deepEqual(fs.deletes, [expectedPart], "rename 失败后必须清理孤儿 .part");
  assert.equal(fs.files.has(expectedPart), false);
});

test("保留暂存名 `.airhand-upload-*.part` 直接拒传，零写入且零删除", async () => {
  assert.equal(isReservedStagingName(".airhand-upload-report.part"), true);
  assert.equal(isReservedStagingName(".airhand-upload-.part"), false);
  assert.equal(isReservedStagingName("report.part"), false);

  const remote = new MemoryRemoteFs();
  await assert.rejects(
    () =>
      uploadFileAtomically({
        cwd: "/remote",
        sep: "/",
        file: makeMemorySource(".airhand-upload-secret.part", new Uint8Array([1, 2, 3])),
        transport: remote.transport(),
        nonce: "resv01",
      }),
    /reserved upload staging filename/,
  );
  assert.equal(remote.writes.length, 0);
  assert.equal(remote.renames.length, 0);
  assert.equal(remote.deletes.length, 0);
});

test("FileManagerModal 多文件上传部分提交后失败：先 preserveError 刷新目录再展示失败文件名与错误横幅", () => {
  const modalSrc = fs.readFileSync(
    new URL("../src/components/FileManagerModal.tsx", import.meta.url),
    "utf8",
  );
  // 1) loadDir supports `{ preserveError?: boolean }` and does not call setError(null) when preserveError is true
  assert.match(modalSrc, /opts\?:\s*\{\s*preserveError\?:\s*boolean\s*\}/);
  assert.match(modalSrc, /if\s*\(!preserveError\)\s*setError\(null\)/);

  // 2) In handleUploadFiles catch block, loadDir(..., { preserveError: true }) runs BEFORE setError(displayErr)
  const catchIdx = modalSrc.indexOf("const displayErr =");
  assert.ok(catchIdx > 0, "handleUploadFiles catch block must compose displayErr with activeFileName");
  const catchSlice = modalSrc.slice(catchIdx, catchIdx + 360);
  const refreshPos = catchSlice.indexOf("await loadDir(currentPath, { preserveError: true })");
  const setErrPos = catchSlice.indexOf("setError(displayErr)");
  assert.ok(refreshPos > 0, "must refresh directory with preserveError: true after partial commit");
  assert.ok(setErrPos > refreshPos, "must set upload error AFTER loadDir completes so error banner is preserved");
});

test("首块 writeChunk(0, truncate=true) 冲突失败绝不触发 delete，且 Unix 末尾反斜杠目录名不误当路径分隔符", async () => {
  // 1) Unix 目录名末尾带反斜杠时绝不误判为 Windows 分隔符
  assert.equal(joinRemotePath("/tmp/dir\\", "/", "a.txt"), "/tmp/dir\\/a.txt");
  assert.equal(joinRemotePath("/tmp/dir/", "/", "a.txt"), "/tmp/dir/a.txt");
  assert.equal(joinRemotePath("C:\\Users\\demo\\", "\\", "a.txt"), "C:\\Users\\demo\\a.txt");
  assert.equal(joinRemotePath("C:\\Users\\demo", "\\", "a.txt"), "C:\\Users\\demo\\a.txt");

  // 2) 非空文件首块 create_new 冲突失败 -> partCreated 保持 false，绝不调用 delete(partPath)
  const deletes: string[] = [];
  const failingTransport: AtomicUploadTransport = {
    async writeChunk() {
      return { ok: false, error: "File exists (os error 17)" };
    },
    async rename() {
      throw new Error("rename must not run");
    },
    async delete(path: string) {
      deletes.push(path);
      return { ok: true, error: null };
    },
  };
  await assert.rejects(
    () =>
      uploadFileAtomically({
        cwd: "/remote",
        sep: "/",
        file: makeMemorySource("report.bin", new Uint8Array([1, 2, 3, 4])),
        transport: failingTransport,
        nonce: "coll01",
      }),
    /File exists/,
  );
  assert.deepEqual(deletes, [], "failed initial writeChunk(0, true) must NEVER delete a pre-existing path");

  // 3) 0 字节文件首块冲突失败同样绝不调用 delete(partPath)
  await assert.rejects(
    () =>
      uploadFileAtomically({
        cwd: "/remote",
        sep: "/",
        file: makeMemorySource("empty.bin", new Uint8Array(0)),
        transport: failingTransport,
        nonce: "coll02",
      }),
    /File exists/,
  );
  assert.deepEqual(deletes, [], "failed 0-byte initial writeChunk(0, true) must NEVER delete a pre-existing path");
});
