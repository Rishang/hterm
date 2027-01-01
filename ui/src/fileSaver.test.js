import test from "node:test";
import assert from "node:assert/strict";
import { createFileSaver, detectEol, fromLf, isModified, toLf } from "./fileSaver.js";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function setup(files, { enabled = true, delay = 5 } = {}) {
  const writes = [];
  const disk = new Map(Object.entries(files));
  const io = {
    read: async (path) => disk.get(path) ?? null,
    write: async (path, text) => { writes.push(path); disk.set(path, text); },
  };
  const saver = createFileSaver({
    read: (path) => io.read(path),
    write: (path, text) => io.write(path, text),
    autosave: () => ({ enabled, delay }),
  });
  const open = (path) => {
    const raw = disk.get(path);
    const text = toLf(raw);
    return { path, content: text, editContent: text, disk: raw, eol: detectEol(raw), saveStatus: "" };
  };
  return { disk, writes, io, saver, open };
}

test("line endings survive a round trip", () => {
  for (const text of ["", "a", "a\nb\n", "a\r\nb\r\n", "a\rb\r"]) {
    assert.equal(fromLf(toLf(text), detectEol(text)), text);
  }
  assert.equal(detectEol("a\r\nb\r\nc\n"), "\r\n");
  assert.equal(detectEol("a\nb\nc\r\n"), "\n");
});

test("an edit keeps the file's CRLF line endings", async () => {
  const { disk, saver, open } = setup({ a: "one\r\ntwo\r\n" });
  const tab = open("a");
  assert.equal(isModified(tab), false);
  tab.editContent = "one\ntwo\nthree\n";
  assert.equal(await saver.save(tab), true);
  assert.equal(disk.get("a"), "one\r\ntwo\r\nthree\r\n");
});

test("pending autosaves of two tabs both reach their own file", async () => {
  const { disk, saver, open } = setup({ a: "a", b: "b" });
  const [a, b] = [open("a"), open("b")];
  a.editContent = "a1"; saver.schedule(a);
  b.editContent = "b1"; saver.schedule(b);
  await sleep(40);
  assert.deepEqual([disk.get("a"), disk.get("b")], ["a1", "b1"]);
});

test("a file changed or deleted on disk is not overwritten until asked", async () => {
  for (const external of ["newer", undefined]) {
    const { disk, writes, saver, open } = setup({ a: "old" });
    const tab = open("a");
    if (external === undefined) disk.delete("a"); else disk.set("a", external);
    tab.editContent = "mine";
    assert.equal(await saver.save(tab), false);
    assert.equal(tab.saveStatus, "conflict");
    saver.schedule(tab);
    await sleep(30);
    assert.deepEqual(writes, []);
    assert.equal(disk.get("a"), external);
    assert.equal(await saver.save(tab, { overwrite: true }), true);
    assert.equal(disk.get("a"), "mine");
  }
});

test("text typed during a save is written by the next one", async () => {
  const { disk, io, saver, open } = setup({ a: "0" });
  const tab = open("a");
  const write = io.write;
  io.write = async (path, text) => { await sleep(10); await write(path, text); };
  tab.editContent = "1";
  const first = saver.save(tab);
  await sleep(2);
  tab.editContent = "2";
  const second = saver.save(tab);
  await first;
  assert.equal(disk.get("a"), "1");
  assert.equal(isModified(tab), true);
  await second;
  assert.equal(disk.get("a"), "2");
  assert.equal(isModified(tab), false);
});

test("a failed save is reported, keeps the edit and is not retried by itself", async () => {
  const { io, saver, open } = setup({ a: "a" });
  let attempts = 0;
  io.write = async () => { attempts++; throw new Error("read-only"); };
  const tab = open("a");
  tab.editContent = "b";
  saver.schedule(tab);
  await sleep(60);
  assert.equal(attempts, 1);
  assert.deepEqual([tab.saveStatus, tab.saveError, isModified(tab)], ["error", "read-only", true]);
});

test("autosave off never writes by itself", async () => {
  const { writes, saver, open } = setup({ a: "a" }, { enabled: false });
  const tab = open("a");
  tab.editContent = "b";
  saver.schedule(tab);
  await sleep(30);
  assert.deepEqual(writes, []);
});
