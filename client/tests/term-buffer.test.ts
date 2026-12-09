import assert from "node:assert/strict";
import test from "node:test";
import { TermBuffer } from "../src/lib/term-buffer.ts";

test("TermBuffer replies to ConPTY / PSReadLine DSR cursor position and DA1 queries", () => {
  const replies: string[] = [];
  const buf = new TermBuffer(80, 24);
  buf.onReply = (seq) => replies.push(seq);

  buf.feedText("PS C:\\Users\\starlitxiling> ");
  buf.feedText("\x1b[6n\x1b[c");

  assert.equal(replies.length, 2);
  assert.equal(replies[0], "\x1b[1;28R");
  assert.equal(replies[1], "\x1b[?1;2c");
});

test("TermBuffer preserves Nerd Font PUA icons and double-width CJK alignment", () => {
  const buf = new TermBuffer(60, 10);
  buf.feedText("\uf179 \uf07c ~/github/airhand \ue0a0 main\r\n中文双宽测试 OK");
  const plain = buf.toPlainText();
  assert.ok(plain.includes("\uf179 \uf07c ~/github/airhand \ue0a0 main"));
  assert.ok(plain.includes("中文双宽测试 OK"));
});
