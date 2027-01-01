import assert from "node:assert/strict";
import { test } from "node:test";
import { explorerPath } from "./paths.js";

test("drive paths take the server's form", () => {
  for (const typed of ["C:\\Users\\me", "c:/Users/me/", "/C:/Users/me", " C:\\Users\\\\me\\ "]) {
    assert.equal(explorerPath(typed), "/C:/Users/me");
  }
  assert.equal(explorerPath("C:"), "/C:");
  assert.equal(explorerPath("d:\\"), "/D:");
});

test("other paths stay as typed", () => {
  for (const path of ["/home/me", "/a\\b", "/c:x", "~/x", "/"]) assert.equal(explorerPath(path), path);
  assert.equal(explorerPath("  "), "/");
});
