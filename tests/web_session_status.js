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

test("context snapshot keeps unknown windows, zero, stale source and overflow honest", () => {
  assert.equal(Status.contextUsage({ context_tokens: 0, context_window: 100 }), null);
  assert.equal(Status.contextUsage({ context_tokens: 1, context_window: 0 }), null);
  assert.equal(Status.contextUsage({ context_tokens: 1 }), null);
  assert.equal(Status.contextUsage({ context_tokens: -1, context_window: 100 }), null);
  assert.equal(Status.contextUsage({ context_tokens: 1.5, context_window: 100 }), null);
  assert.deepEqual(Status.contextUsage({ context_tokens: 25, context_window: 100 }), {
    tokens: 25, window: 100, percent: 25, over: false,
    source: "legacy_meta", precision: "estimated", stale: true, sampledAt: null,
  });
  assert.deepEqual(Status.contextUsage({ context_tokens: 125, context_window: 100 }), {
    tokens: 125, window: 100, percent: 125, over: true,
    source: "legacy_meta", precision: "estimated", stale: true, sampledAt: null,
  });
  assert.deepEqual(Status.contextUsage({ context_snapshot: {
    tokens: 0, window: 100, sampled_at: 1000, source: "provider_report", precision: "exact", stale: false,
  } }, 1000), { tokens: 0, window: 100, percent: 0, over: false,
    source: "provider_report", precision: "exact", stale: false, sampledAt: 1000 });
  assert.deepEqual(Status.contextUsage({ context_snapshot: {
    tokens: 0, sampled_at: 1000, source: "provider_context", precision: "exact", stale: false,
  } }, 1000), { tokens: 0, window: null, percent: null, over: false,
    source: "provider_context", precision: "exact", stale: false, sampledAt: 1000 });
  for (const tokens of [undefined, null, -1, 1.5, "0"]) {
    assert.equal(Status.contextUsage({ context_snapshot: { tokens, window: 100 } }, 1000), null);
  }
  assert.equal(Status.contextUsage({ context_snapshot: { source: "legacy_meta", window: 100 } }, 1000), null);
  const fresh = Status.contextUsage({ context_snapshot: {
    tokens: 125, window: 100, sampled_at: 1000, source: "provider_report", precision: "exact", stale: false,
  } }, 1000);
  assert.equal(fresh.percent, 125);
  assert.equal(fresh.over, true);
  assert.equal(fresh.stale, false);
  const noWindow = Status.contextUsage({ context_snapshot: {
    tokens: 8, sampled_at: 1000, source: "provider_report", precision: "exact", stale: false,
  } }, 1000);
  assert.equal(noWindow.percent, null);
  assert.equal(noWindow.window, null);
  assert.equal(Status.contextUsage({ context_snapshot: {
    tokens: 8, window: 100, sampled_at: 1, source: "provider_report", precision: "exact", stale: false,
  } }, 1 + Status.CONTEXT_STALE_MS + 1).stale, true);
});

test("event context snapshots advance only when shared ordering fields prove freshness", () => {
  const choose = Status.newerContextSnapshot;
  const current = { tokens: 10, sampled_at: 100, revision: 5 };
  assert.equal(choose(null, current), current);
  for (const incoming of [null, [], "bad", { tokens: 1 },
    { tokens: 1, sampled_at: null, revision: -1 },
    { tokens: 1, sampled_at: 100 }, { tokens: 1, revision: 5 },
    { tokens: 1, sampled_at: 99 }, { tokens: 1, revision: 4 },
    { tokens: 1, sampled_at: 101, revision: 4 },
    { tokens: 1, sampled_at: 99, revision: 6 }]) {
    assert.equal(choose(current, incoming), current);
  }
  for (const incoming of [{ tokens: 11, sampled_at: 101 }, { tokens: 11, revision: 6 },
    { tokens: 11, sampled_at: 100, revision: 6 }, { tokens: 11, sampled_at: 101, revision: 5 }]) {
    assert.equal(choose(current, incoming), incoming);
  }
  const unknown = { tokens: 1, sampled_at: null };
  assert.equal(choose(unknown, { tokens: 2, sampled_at: 101 }), unknown);
  assert.equal(choose(null, null), null);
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
