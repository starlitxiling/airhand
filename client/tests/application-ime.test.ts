import assert from "node:assert/strict";
import test from "node:test";
import { ApplicationIme } from "../src/lib/application-ime.ts";

test("marked text stays local; only one commit reaches the remote app", () => {
  const ime = new ApplicationIme();
  ime.begin();
  assert.equal(ime.input("ying gai", true), null);
  assert.equal(ime.input("应该", false), null);
  assert.equal(ime.end("应该"), "应该");
  assert.equal(ime.input("应该", false), null);
  ime.begin();
  assert.equal(ime.end("应该"), "应该");
  ime.begin();
  assert.equal(ime.end(""), null);
  ime.begin();
  ime.reset();
  assert.equal(ime.end("late"), null);
});

test("ordinary typing and repeated letters are not deduplicated", () => {
  const ime = new ApplicationIme();
  assert.equal(ime.input("a", false), "a");
  assert.equal(ime.input("a", false), "a");
});
