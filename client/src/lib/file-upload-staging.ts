// 原子化远程文件上传编排器（纯逻辑、零 DOM 依赖）：
// 将待上传文件先分块写入同目录隐藏暂存文件 `.airhand-upload-<name>.<nonce>.part`，
// 仅在 100% 字节全部确认写入成功后，再通过 `fsRename` 原子替换目标路径；
// 任意分块失败、用户取消或弹窗卸载时均尽力删除 `.part` 暂存文件且绝不调用 `fsRename`，确保远端原有文件零损毁。

import { bytesToBase64 } from "./b64.ts";

export const FS_UPLOAD_CHUNK_SIZE = 256 * 1024;
const UPLOAD_PART_PREFIX = ".airhand-upload-";
const UPLOAD_PART_SUFFIX = ".part";

const MAX_STAGING_FILENAME_BYTES = 240;
const utf8Encoder = new TextEncoder();

export interface FsOpResult {
  ok: boolean;
  error: string | null;
}

export interface UploadChunkSource {
  readonly name: string;
  readonly size: number;
  readSlice(offset: number, end: number): Promise<Uint8Array>;
}

export interface AtomicUploadTransport {
  writeChunk(path: string, offset: number, truncate: boolean, dataB64: string): Promise<FsOpResult>;
  rename(from: string, to: string): Promise<FsOpResult>;
  delete(path: string): Promise<FsOpResult>;
}

export interface AtomicUploadOptions {
  cwd: string;
  sep: string;
  file: UploadChunkSource;
  transport: AtomicUploadTransport;
  chunkSize?: number;
  nonce?: string;
  signal?: AbortSignal;
  onProgress?: (pct: number, uploadedBytes: number, totalBytes: number) => void;
}

export type AtomicUploadResult =
  | { status: "committed"; targetPath: string; partPath: string }
  | { status: "cancelled"; targetPath: string; partPath: string; cleanedUp: boolean };

/** 识别内部上传暂存保留文件名 `.airhand-upload-*.part` */
export function isReservedStagingName(name: string): boolean {
  return (
    name.startsWith(UPLOAD_PART_PREFIX) &&
    name.endsWith(UPLOAD_PART_SUFFIX) &&
    name.length > UPLOAD_PART_PREFIX.length + UPLOAD_PART_SUFFIX.length
  );
}

/** 拼接远端目录与文件名，兼容 Unix (`/`) 与 Windows (`\`) 路径分隔符 */
export function joinRemotePath(dir: string, sep: string, name: string): string {
  if (!dir) return name;
  const hasTrailing = sep === "\\" ? dir.endsWith("\\") || dir.endsWith("/") : dir.endsWith(sep);
  return hasTrailing ? `${dir}${name}` : `${dir}${sep}${name}`;
}

/** 生成与操作系统文件名长度限制兼容的随机暂存后缀（12 位小写十六进制） */
function generateUploadNonce(): string {
  if (typeof globalThis.crypto?.randomUUID === "function") {
    return globalThis.crypto.randomUUID().replace(/-/g, "").slice(0, 12);
  }
  if (typeof globalThis.crypto?.getRandomValues === "function") {
    const buf = new Uint8Array(6);
    globalThis.crypto.getRandomValues(buf);
    return Array.from(buf, (b) => b.toString(16).padStart(2, "0")).join("");
  }
  return `${Date.now().toString(36)}${Math.floor(Math.random() * 1e6).toString(36)}`.slice(0, 12);
}

function truncateUtf8(str: string, maxBytes: number): string {
  if (maxBytes <= 0) return "";
  if (utf8Encoder.encode(str).byteLength <= maxBytes) return str;
  let out = "";
  let used = 0;
  for (const ch of str) {
    const len = utf8Encoder.encode(ch).byteLength;
    if (used + len > maxBytes) break;
    out += ch;
    used += len;
  }
  return out;
}

/**
 * 构造同目录隐藏暂存文件名：`.airhand-upload-<name>.<nonce>.part`。
 * 若原文件名超长，则按 UTF-8 字节截断中间展示部分，避免超出 POSIX 255 字节单段名上限。
 */
export function buildStagingPartName(fileName: string, nonce: string): string {
  const safeName = fileName.replace(/[\\/]/g, "_") || "file";
  const safeNonce = nonce.replace(/[^a-zA-Z0-9_-]/g, "") || "0";
  const tail = `.${safeNonce}${UPLOAD_PART_SUFFIX}`;
  const budget = Math.max(8, MAX_STAGING_FILENAME_BYTES - UPLOAD_PART_PREFIX.length - utf8Encoder.encode(tail).byteLength);
  const base = truncateUtf8(safeName, budget) || "file";
  return `${UPLOAD_PART_PREFIX}${base}${tail}`;
}

/** 将浏览器原生 `File` 对象适配为 `UploadChunkSource` */
export function browserFileSource(file: File): UploadChunkSource {
  return {
    name: file.name,
    size: file.size,
    async readSlice(offset: number, end: number): Promise<Uint8Array> {
      return new Uint8Array(await file.slice(offset, end).arrayBuffer());
    },
  };
}

/**
 * 原子分块上传单个文件：
 * 1. 全部分块写入同目录 `.airhand-upload-<name>.<nonce>.part`；
 * 2. 仅当全部字节写入确认 `ok: true` 且未被取消时，调用 `rename(partPath, targetPath)` 原子提交；
 * 3. 若发生任意错误或取消，尽力调用 `delete(partPath)` 清理残留，绝不触碰或覆盖 `targetPath`。
 */
export async function uploadFileAtomically(opts: AtomicUploadOptions): Promise<AtomicUploadResult> {
  const { cwd, sep, file, transport, signal, onProgress } = opts;
  if (isReservedStagingName(file.name)) {
    throw new Error(`reserved upload staging filename: ${file.name}`);
  }
  const chunkSize = Math.max(1, opts.chunkSize ?? FS_UPLOAD_CHUNK_SIZE);
  const nonce = opts.nonce ?? generateUploadNonce();
  const targetPath = joinRemotePath(cwd, sep, file.name);
  const partPath = joinRemotePath(cwd, sep, buildStagingPartName(file.name, nonce));

  let partCreated = false;
  let committed = false;
  let cleaned = false;

  const cleanupPart = async (): Promise<boolean> => {
    if (cleaned) return true;
    cleaned = true;
    if (!partCreated) return true;
    try {
      const del = await transport.delete(partPath);
      return del.ok;
    } catch {
      return false;
    }
  };

  if (signal?.aborted) {
    return { status: "cancelled", targetPath, partPath, cleanedUp: true };
  }

  try {
    if (file.size === 0) {
      const res = await transport.writeChunk(partPath, 0, true, "");
      if (!res.ok) {
        throw new Error(res.error ?? "write failed");
      }
      partCreated = true;
      if (signal?.aborted) {
        const cleanedUp = await cleanupPart();
        return { status: "cancelled", targetPath, partPath, cleanedUp };
      }
      onProgress?.(100, 0, 0);
      const rn = await transport.rename(partPath, targetPath);
      if (!rn.ok) {
        await cleanupPart();
        throw new Error(rn.error ?? "rename failed");
      }
      committed = true;
      return { status: "committed", targetPath, partPath };
    }

    let offset = 0;
    let first = true;
    onProgress?.(0, 0, file.size);

    while (offset < file.size) {
      if (signal?.aborted) {
        const cleanedUp = await cleanupPart();
        return { status: "cancelled", targetPath, partPath, cleanedUp };
      }
      const end = Math.min(file.size, offset + chunkSize);
      const buf = await file.readSlice(offset, end);
      if (signal?.aborted) {
        const cleanedUp = await cleanupPart();
        return { status: "cancelled", targetPath, partPath, cleanedUp };
      }
      const expectedLen = end - offset;
      if (buf.byteLength !== expectedLen) {
        await cleanupPart();
        throw new Error(`unexpected short read: expected ${expectedLen} bytes, got ${buf.byteLength}`);
      }
      const b64 = bytesToBase64(buf);
      const res = await transport.writeChunk(partPath, offset, first, b64);
      if (!res.ok) {
        await cleanupPart();
        throw new Error(res.error ?? "write failed");
      }
      if (first) partCreated = true;
      offset = end;
      first = false;
      const pct = Math.min(100, Math.round((offset / file.size) * 100));
      onProgress?.(pct, offset, file.size);
    }

    if (signal?.aborted) {
      const cleanedUp = await cleanupPart();
      return { status: "cancelled", targetPath, partPath, cleanedUp };
    }

    if (offset !== file.size) {
      await cleanupPart();
      throw new Error(`incomplete upload: wrote ${offset} of ${file.size} bytes`);
    }

    const rn = await transport.rename(partPath, targetPath);
    if (!rn.ok) {
      await cleanupPart();
      throw new Error(rn.error ?? "rename failed");
    }
    committed = true;
    return { status: "committed", targetPath, partPath };
  } catch (err) {
    if (!committed && !cleaned) {
      await cleanupPart();
    }
    throw err;
  }
}
