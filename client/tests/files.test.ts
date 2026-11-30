// 剪贴板里的文件（src/lib/files.ts）：粘贴键、内存里拼的 ZIP
import assert from "node:assert/strict";
import { test } from "node:test";
import { crc32, download, fmtBytes, fmtSpeed, isPasteKey, ZipWriter, type TransferProgress } from "../src/lib/files.ts";

test("粘贴键：Ctrl+V、⌘V、Shift+Insert，别的组合不算", () => {
  const key = (code: string, mods: Partial<KeyboardEvent> = {}) =>
    ({ code, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...mods }) as KeyboardEvent;
  assert.ok(isPasteKey(key("KeyV", { ctrlKey: true })));
  assert.ok(isPasteKey(key("KeyV", { metaKey: true })));
  assert.ok(isPasteKey(key("Insert", { shiftKey: true })));
  assert.ok(!isPasteKey(key("KeyV")));
  assert.ok(!isPasteKey(key("KeyV", { ctrlKey: true, altKey: true })));
  assert.ok(!isPasteKey(key("KeyC", { ctrlKey: true })));
});

test("CRC-32 和标准的一样", () => {
  const enc = new TextEncoder();
  assert.equal(crc32([enc.encode("123456789")]), 0xcbf43926);
  // 分成几段算的和整段一样
  assert.equal(crc32([enc.encode("1234"), enc.encode("56789")]), 0xcbf43926);
  assert.equal(crc32([]), 0);
});

test("ZIP：本地头、中央目录、结尾的偏移和个数对得上，名字是 UTF-8", async () => {
  const zip = new ZipWriter();
  zip.dir("文件夹");
  zip.file("文件夹/a.txt", [new TextEncoder().encode("hello")], Date.UTC(2024, 0, 2, 3, 4, 6));
  const bytes = new Uint8Array(await zip.finish().arrayBuffer());
  const dv = new DataView(bytes.buffer);
  assert.equal(dv.getUint32(0, true), 0x04034b50);
  // 第 11 位：UTF-8
  assert.equal(dv.getUint16(6, true) & 0x0800, 0x0800);
  const end = bytes.length - 22;
  assert.equal(dv.getUint32(end, true), 0x06054b50);
  assert.equal(dv.getUint16(end + 10, true), 2);
  const cdSize = dv.getUint32(end + 12, true);
  const cdOffset = dv.getUint32(end + 16, true);
  assert.equal(cdOffset + cdSize, end);
  assert.equal(dv.getUint32(cdOffset, true), 0x02014b50);
  // 第二个条目（文件）：中央目录里记着它的本地头在哪、CRC
  const nameLen = dv.getUint16(cdOffset + 28, true);
  const second = cdOffset + 46 + nameLen;
  assert.equal(dv.getUint32(second + 16, true), crc32([new TextEncoder().encode("hello")]));
  const local = dv.getUint32(second + 42, true);
  assert.equal(dv.getUint32(local, true), 0x04034b50);
  const n = dv.getUint16(local + 26, true);
  assert.equal(new TextDecoder().decode(bytes.subarray(local + 30, local + 30 + n)), "文件夹/a.txt");
  assert.equal(new TextDecoder().decode(bytes.subarray(local + 30 + n, local + 30 + n + 5)), "hello");
});

test("字节与速率格式化", () => {
  assert.equal(fmtBytes(0), "0 B");
  assert.equal(fmtBytes(512), "512 B");
  assert.equal(fmtBytes(1536), "1.5 KB");
  assert.equal(fmtBytes(5 * 1024 * 1024), "5.0 MB");
  assert.equal(fmtBytes(1.5 * 1024 * 1024 * 1024), "1.50 GB");
  assert.equal(fmtBytes(-10), "0 B");
  assert.equal(fmtSpeed(2 * 1024 * 1024), "2.0 MB/s");
});

test("download 报告多文件进度（字节/文件计数/当前文件名）并支持旧签名兼容", async () => {
  const closed: number[] = [];
  const data: Record<string, Uint8Array> = {
    "dir/a.txt": new TextEncoder().encode("hello"),
    "dir/b.txt": new TextEncoder().encode("world!!"),
  };
  const api: any = {
    async remoteList() {
      return [
        { path: ["a.txt"], kind: "file", size: 5, mtime: null },
        { path: ["b.txt"], kind: "file", size: 7, mtime: null },
      ];
    },
    async remoteRead(_sid: number, _clip: number, _file: number, path: string[], _size: number, _mtime: number | null, offset: number, len: number) {
      const buf = data[path.join("/")];
      return buf.subarray(offset, offset + len);
    },
    remoteClose(_sid: number, file: number) {
      closed.push(file);
    },
  };
  const legacy: [number, number][] = [];
  const snaps: TransferProgress[] = [];
  const ok = await download(
    api,
    1,
    10,
    [{ path: ["dir"], kind: "dir", size: 0, mtime: null }],
    (done, total) => legacy.push([done, total]),
    { onProgress: (p) => snaps.push({ ...p }) },
  );
  assert.equal(ok, true);
  assert.equal(closed.length, 2, "每个文件完成后关闭远端句柄");
  assert.deepEqual(legacy[0], [0, 12]);
  assert.deepEqual(legacy.at(-1), [12, 12]);
  assert.equal(snaps[0].totalFiles, 2);
  assert.equal(snaps[0].totalBytes, 12);
  assert.equal(snaps[0].doneFiles, 0);
  const last = snaps.at(-1)!;
  assert.equal(last.doneBytes, 12);
  assert.equal(last.totalBytes, 12);
  assert.equal(last.doneFiles, 2);
  assert.equal(last.totalFiles, 2);
  assert.equal(last.currentName, "b.txt");
  assert.ok(snaps.some((s) => s.currentName === "a.txt"));
});

test("download 中途取消（AbortSignal）：立即中止等待中的读取、关闭远端句柄并返回 false", async () => {
  const closed: number[] = [];
  let pendingReadResolve: ((v: Uint8Array) => void) | null = null;
  const api: any = {
    async remoteList() {
      return [];
    },
    remoteRead(_sid: number, _clip: number, _file: number, _path: string[], _size: number, _mtime: number | null, offset: number) {
      if (offset === 0) return Promise.resolve(new Uint8Array(1024));
      return new Promise<Uint8Array>((resolve) => {
        pendingReadResolve = resolve;
      });
    },
    remoteClose(_sid: number, file: number) {
      closed.push(file);
    },
  };
  const ctrl = new AbortController();
  const snaps: TransferProgress[] = [];
  const run = download(
    api,
    7,
    2,
    [{ path: ["big.bin"], kind: "file", size: 2048, mtime: null }],
    {
      signal: ctrl.signal,
      onProgress: (p) => {
        snaps.push({ ...p });
        if (p.doneBytes >= 1024) ctrl.abort();
      },
    },
  );
  // 等第一个 chunk 读完触发 second remoteRead
  await new Promise((r) => setTimeout(r, 10));
  if (!ctrl.signal.aborted) ctrl.abort();
  const ok = await run;
  assert.equal(ok, false, "取消返回 false 而不是抛错");
  assert.equal(closed.length, 1, "取消时必须释放远端文件句柄");
  // 晚到的 remoteRead 响应不应触发未处理异常
  pendingReadResolve?.(new Uint8Array(1024));
  await Promise.resolve();
});
