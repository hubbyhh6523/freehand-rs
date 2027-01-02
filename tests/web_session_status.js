"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const Status = require("../src/web/session-status-view.js");

test("session status preserves busy, elsewhere, stopping, retry and unknown meanings", () => {
  assert.deepEqual(Status.sessionStatus(null), { kind: "unknown", queued: 0 });
  assert.equal(Status.sessionStatus({ busy: true }).kind, "busy");
  assert.equal(Status.sessionStatus({ busy: true, stopping: true }).kind, "stopping");
  assert.equal(Status.sessionStatus({ busy: true }, { attempt: 2 }).kind, "retry");
  assert.equal(Status.sessionStatus({ busy: true, elsewhere: true }).kind, "elsewhere");
  assert.equal(Status.sessionStatus({ busy: false }).kind, "idle");
  assert.equal(Status.sessionStatus({ elsewhere: false }).kind, "unknown");
});

test("queued message counts support current and legacy fields without claiming session queue state", () => {
  assert.equal(Status.sessionStatus({ busy: true, queued_messages: [{ id: "a" }, { id: "b" }] }).queued, 2);
  assert.equal(Status.sessionStatus({ queued: ["a"] }).queued, 1);
  assert.equal(Status.sessionStatus({ queued_messages: [], queued: ["legacy"] }).queued, 0);
});

test("context usage requires known positive values and preserves overflow", () => {
  for (const state of [{}, { context_tokens: 0, context_window: 100 },
    { context_tokens: 1, context_window: 0 }, { context_tokens: 1 },
    { context_tokens: -1, context_window: 100 }, { context_tokens: 1.5, context_window: 100 }]) {
    assert.equal(Status.contextUsage(state), null);
  }
  assert.deepEqual(Status.contextUsage({ context_tokens: 25, context_window: 100 }),
    { tokens: 25, window: 100, percent: 25, over: false });
  assert.deepEqual(Status.contextUsage({ context_tokens: 125, context_window: 100 }),
    { tokens: 125, window: 100, percent: 125, over: true });
});

test("activity rows require a stable call ID and only include bash or parent subagent calls", () => {
  const tools = [
    { name: "bash", callId: "call-1" }, { name: "spawn_subagent", callId: "call-2" },
    { name: "bash" }, { name: "bash", callId: "  " }, { name: "apply_patch", callId: "call-3" },
    { name: "bash", callId: "done", finished: true },
  ];
  assert.deepEqual(Status.activeTools(tools).map(tool => tool.callId), ["call-1", "call-2"]);
});

test("tool duration rejects absent, invalid and future start times", () => {
  assert.equal(Status.elapsed(undefined, 5000), null);
  assert.equal(Status.elapsed(-1, 5000), null);
  assert.equal(Status.elapsed(5000, 4999), null);
  assert.equal(Status.elapsed(1000, 5000), 4000);
});

test("index loads the pure status view before app and places its summary in the composer", () => {
  const fs = require("node:fs");
  const path = require("node:path");
  const html = fs.readFileSync(path.join(__dirname, "../src/web/index.html"), "utf8");
  assert.ok(html.indexOf('/session-status-view.js') < html.indexOf('/app.js'));
  assert.ok(html.indexOf('/session-event-gate.js') < html.indexOf('/app.js'));
  assert.match(html, /<form id="composer"[\s\S]*?<div id="session-status"[\s\S]*?<\/form>/);
  assert.match(html, /id="session-status" role="group" aria-label="Session status"/);
});

test("quiet warning uses the 60-second boundary, resets on progress and excludes quiet active tools", () => {
  const activity = { phase: "thinking", last_progress_at: 100, active_tools: [], retry: null };
  assert.equal(Status.quietSeconds(activity, 159), 59);
  assert.equal(Status.quietWarning(activity, 159), null);
  assert.equal(Status.quietWarning(activity, 160), 60);
  assert.equal(Status.quietWarning(activity, 161), 61);
  const progressed = { ...activity, last_progress_at: 150 };
  assert.equal(Status.quietWarning(progressed, 209), null);
  assert.equal(Status.quietWarning(progressed, 210), 60);
  assert.equal(Status.quietWarning({ ...activity, active_tools: [{ call_id: "quiet-bash" }] }, 10000), null);
  assert.equal(Status.quietWarning({ ...activity, retry: { attempt: 2 } }, 10000), null);
  assert.equal(Status.quietWarning({ ...activity, phase: "idle" }, 10000), null);
});
