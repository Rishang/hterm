import assert from "node:assert/strict";
import { test } from "node:test";
import { createLocalEcho } from "./localEcho.js";

/** A terminal screen the tests draw on directly. `~x~` draws a reversed cell. */
function screen({ type = "alternate", cols = 30, rows = 6 } = {}) {
  const grid = Array.from({ length: rows }, () => Array(cols).fill({ ch: "", inverse: false }));
  const cell = (c) => ({
    getChars: () => c.ch, getWidth: () => 1, isInverse: () => c.inverse, isFaint: () => 0, isBold: () => 0,
  });
  const active = {
    type, length: rows, cursorX: 0, cursorY: 0,
    getLine: (row) => grid[row] && { isWrapped: false, getCell: (col) => grid[row][col] && cell(grid[row][col]) },
  };
  const term = {
    cols, rows, viewportY: 0, cursorShown: true, buffer: { active },
    getMode: (n) => n === 25 && term.cursorShown,
    draw(row, text, col = 0) {
      let inverse = false;
      for (const ch of text) {
        if (ch === "~") inverse = !inverse;
        else grid[row][col++] = { ch: ch === " " ? "" : ch, inverse };
      }
      if (type === "normal" || term.cursorShown) { active.cursorY = row; active.cursorX = col; }
    },
  };
  return term;
}

function echoOn(term) {
  const echo = createLocalEcho(term);
  echo.mode = "on";
  return echo;
}

/** The guessed characters on show. */
const shown = (echo) => echo.visible().map((p) => p.ch).join("");
const type = (echo, text, now) => { for (const ch of text) echo.onInput(ch, now); };

test("full-screen program: guesses show once the program echoed one", () => {
  const term = screen(), echo = echoOn(term);
  type(echo, "ab", 0);
  assert.equal(shown(echo), "", "nothing is known to echo yet");
  term.draw(0, "a");
  echo.validate(50);
  assert.equal(shown(echo), "b");
  type(echo, "cd", 60);
  assert.equal(shown(echo), "bcd");
  assert.deepEqual(echo.layout().cursor, { row: 0, col: 4, drawn: false });
});

test("full-screen program: keys that don't echo are never shown", () => {
  const term = screen(), echo = echoOn(term);
  term.draw(0, "$ sudo x");
  type(echo, "\r", 0);
  term.draw(1, "Password: ");
  echo.validate(50);
  echo.onAck(1, false);
  for (const [i, ch] of [..."hunter2"].entries()) {
    echo.onInput(ch, 100 + i);
    assert.equal(shown(echo), "");
  }
  echo.onAck(8, false);
  assert.equal(shown(echo), "");
});

test("steady typing recovers after a key that only changes the mode (vim's i)", () => {
  const term = screen(), echo = echoOn(term);
  type(echo, "ihel", 0);
  term.draw(0, "he");
  echo.validate(50); // i, h and e were answered
  echo.onAck(3, false);
  type(echo, "l", 60);
  term.draw(0, "hel");
  echo.validate(70);
  assert.equal(shown(echo), "l");
  type(echo, "o", 80);
  assert.equal(shown(echo), "lo");
  assert.deepEqual(echo.layout().cells.map((c) => [c.ch, c.col]), [["l", 3], ["o", 4]]);
});

test("a half-finished repaint doesn't drop guesses, an answered wrong one does", () => {
  const term = screen(), echo = echoOn(term);
  type(echo, "a", 0);
  term.draw(0, "a");
  echo.validate(50);
  type(echo, "b", 60);
  term.draw(5, "status"); // the cursor is elsewhere for a moment
  echo.validate(100);
  assert.equal(shown(echo), "b");
  echo.onAck(2, false);
  assert.equal(shown(echo), "", "the program answered b by moving away");
});

test("an input box with a drawn cursor: guesses follow it when output pushes it down", () => {
  const term = screen({ type: "normal" }), echo = echoOn(term);
  term.cursorShown = false;
  term.draw(1, "│ > ~ ~                       │");
  type(echo, "a", 0);
  term.draw(1, "│ > a~ ~");
  echo.validate(50);
  type(echo, "bc", 60);
  assert.equal(shown(echo), "bc");
  term.draw(1, "a line of output               ".slice(0, 30));
  echo.validate(70);
  assert.equal(shown(echo), "bc", "no cursor on screen: in the middle of a repaint");
  term.draw(2, "│ > ab~ ~                     │");
  echo.validate(80);
  assert.deepEqual(echo.layout().cells.filter((c) => c.guess).map((c) => [c.ch, c.row, c.col]), [["c", 2, 6]]);
  assert.equal(echo.layout().cursor.drawn, true);
});

test("nothing is guessed over a pane border", () => {
  const term = screen(), echo = echoOn(term);
  term.draw(0, "│", 3);
  term.draw(0, "a");
  type(echo, "bcd", 0);
  assert.equal(echo.predictions.length, 1);
});

test("typing in the middle of a pane pushes its text right, up to the border", () => {
  const term = screen(), echo = echoOn(term);
  term.draw(0, " xyz  │");
  term.draw(0, "");
  type(echo, "a", 0);
  term.draw(0, "axyz  │");
  term.draw(0, "a");
  echo.validate(50);
  type(echo, "b", 60);
  assert.deepEqual(echo.layout().cells.map((c) => c.ch + c.col).sort(), ["b1", "x2", "y3", "z4"]);
});

test("shell: typing ahead of a known prompt shows as soon as the prompt is back", () => {
  const term = screen({ type: "normal" }), echo = echoOn(term);
  term.draw(0, "dev$ ");
  type(echo, "a", 0);
  term.draw(0, "dev$ a");
  echo.validate(50);
  type(echo, "\r", 100);
  type(echo, "ls", 110); // the screen still shows the old line
  assert.equal(shown(echo), "");
  term.draw(1, "dev$ l");
  echo.validate(150);
  echo.onAck(3, false);
  assert.equal(shown(echo), "s");
  assert.deepEqual(echo.layout().cells.map((c) => [c.ch, c.row, c.col]), [["s", 1, 6]]);
});

test("a stalled link doesn't make typed text disappear", () => {
  const term = screen({ type: "normal" }), echo = echoOn(term);
  term.draw(0, "dev$ ");
  type(echo, "a", 0);
  term.draw(0, "dev$ a");
  echo.validate(50);
  type(echo, "b", 100);
  echo.validate(5000);
  assert.equal(shown(echo), "b", "the server hasn't answered yet");
  echo.onAck(2, false);
  echo.validate(5001);
  assert.equal(shown(echo), "", "answered without an echo");
});

test("auto: a latency spike on a fast link shows what is waiting", (t) => {
  const term = screen({ type: "normal" }), echo = createLocalEcho(term);
  echo.mode = "auto";
  echo.rtt = 5;
  let now = 0;
  t.mock.method(performance, "now", () => now);
  term.draw(0, "dev$ ");
  type(echo, "a", 0);
  term.draw(0, "dev$ a");
  echo.validate(5);
  type(echo, "b", 10);
  assert.equal(shown(echo), "");
  now = echo.nextCheck(10);
  echo.validate(now);
  assert.equal(shown(echo), "b");
  now = 20_000; // still stalled, long after the last timer
  type(echo, "c", now);
  assert.equal(shown(echo), "bc");
});

test("shell: a prompt with a clock is recognized again", () => {
  const term = screen({ type: "normal" }), echo = echoOn(term);
  term.draw(0, "10:41:07 dev$ ");
  type(echo, "a", 0);
  term.draw(0, "10:41:07 dev$ a");
  echo.validate(50);
  echo.onAck(1, false);
  type(echo, "\r", 100);
  term.draw(1, "10:41:09 dev$ ");
  echo.validate(150);
  echo.onAck(2, false);
  type(echo, "b", 200);
  assert.equal(shown(echo), "b");
});

test("shell: a typo corrected before its echo keeps the later guesses", () => {
  const term = screen({ type: "normal" }), echo = echoOn(term);
  term.draw(0, "dev$ ");
  type(echo, "a", 0);
  term.draw(0, "dev$ a");
  echo.validate(50);
  type(echo, "x\x7fy", 100);
  term.draw(0, "dev$ ax");
  echo.validate(150);
  assert.equal(shown(echo), " y");
  term.draw(0, "dev$ a ");
  term.draw(0, "dev$ a");
  echo.validate(160);
  assert.equal(shown(echo), "y");
  term.draw(0, "dev$ ay");
  echo.validate(170);
  assert.equal(echo.predictions.length, 0);
});
