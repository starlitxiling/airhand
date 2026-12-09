import assert from "node:assert/strict";
import test from "node:test";
import { encodeQrMatrix, qrSvgPath } from "../src/lib/qr.ts";
import { TermBuffer } from "../src/lib/term-buffer.ts";

test("QR matrix encoder generates valid finder patterns and SVG paths for short and full iPad URLs", () => {
  const short = encodeQrMatrix("https://192.168.1.8:18443");
  assert.equal(short.size, 25); // Version 2 (25x25)
  for (let r = 2; r <= 4; r++) {
    for (let c = 2; c <= 4; c++) {
      assert.equal(short.modules[r * short.size + c], 1);
    }
  }

  const full = encodeQrMatrix(
    "https://192.168.31.108:18443/#ipad=1&token=0123456789abcdef0123456789abcdef&code=368235&ext=1&pair=654321",
  );
  assert.ok(full.size >= 37);
  const svg = qrSvgPath(full);
  assert.ok(svg.d.startsWith("M"));
  assert.equal(svg.viewBox, `0 0 ${full.size + 8} ${full.size + 8}`);
});

test("TermBuffer preserves Nerd Font PUA glyphs, supplementary codepoints, and CJK wide column alignment", () => {
  const buf = new TermBuffer(40, 6);
  // Powerlevel10k prompt with Nerd Font PUA icons (\uf179 Apple, \uf07c Folder, \uf017 Clock) + supplementary icon + CJK
  buf.feedText("\uf179 \uf07c ~/桌面 \u{f0001} \u276f echo 好\r\n");
  const plain = buf.toPlainText();
  assert.equal(plain, "\uf179 \uf07c ~/桌面 \u{f0001} \u276f echo 好");
});
