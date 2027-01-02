"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const Gate = require("../src/web/session-event-gate.js");

test("snapshot hello does not consume cursor before replay; replay duplicates and out-of-order deltas are rejected", () => {
  const gate = Gate.create({ session: "s1", boot: "b1", after: 4 });
  assert.equal(gate.accept({ type: "hello", session: "s1", boot: "b1", seq: 9, resumed: true }), true);
  assert.equal(gate.cursor, 4);
  assert.equal(gate.accept({ type: "text", session: "s1", boot: "b1", seq: 5 }), true);
  assert.equal(gate.accept({ type: "text", session: "s1", boot: "b1", seq: 5 }), false);
  assert.equal(gate.accept({ type: "text", session: "s1", boot: "b1", seq: 7 }), true);
  assert.equal(gate.accept({ type: "text", session: "s1", boot: "b1", seq: 6 }), false);
  assert.equal(gate.cursor, 7);
});

test("foreign session and changed boot are rejected without changing cursor", () => {
  const gate = Gate.create({ session: "s1", boot: "b1", after: 2 });
  assert.equal(gate.accept({ type: "text", session: "s2", boot: "b1", seq: 3 }), false);
  assert.equal(gate.accept({ type: "text", session: "s1", boot: "b2", seq: 3 }), false);
  assert.equal(gate.cursor, 2);
  assert.equal(gate.boot, "b1");
});

test("missing legacy envelope remains readable and first boot is pinned", () => {
  const gate = Gate.create({ session: "s1", boot: null, after: null });
  assert.equal(gate.accept({ type: "assistant" }), true);
  assert.equal(gate.accept({ type: "text", boot: "b1", seq: 1 }), true);
  assert.equal(gate.boot, "b1");
  assert.equal(gate.accept({ type: "text", boot: "b2", seq: 2 }), false);
});

test("changed boot hello is rejected before it can replace the active stream snapshot", () => {
  const gate = Gate.create({ session: "s1", boot: "b1", after: 8 });
  assert.equal(gate.accept({ type: "hello", session: "s1", boot: "b2", seq: 1, snapshot: {} }), false);
  assert.equal(gate.boot, "b1");
  assert.equal(gate.cursor, 8);
});
