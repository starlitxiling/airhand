// 标准 Base64 <-> Uint8Array 编解码工具（供免亮屏加密终端与独立文件管理器分块读写使用）。

export function bytesToBase64(bytes: Uint8Array): string {
  if (bytes.length === 0) return "";
  const CHUNK = 0x8000;
  const parts: string[] = [];
  for (let i = 0; i < bytes.length; i += CHUNK) {
    const sub = bytes.subarray(i, i + CHUNK);
    parts.push(String.fromCharCode(...sub));
  }
  return btoa(parts.join(""));
}

export function base64ToBytes(b64: string): Uint8Array {
  if (!b64) return new Uint8Array(0);
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) {
    out[i] = bin.charCodeAt(i);
  }
  return out;
}

const utf8Encoder = new TextEncoder();

export function textToBase64(text: string): string {
  return bytesToBase64(utf8Encoder.encode(text));
}
