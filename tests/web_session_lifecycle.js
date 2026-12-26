"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const web = path.join(__dirname, "../src/web");
const lifecyclePath = path.join(web, "session-lifecycle.js");
const lifecycleModule = require(lifecyclePath);

function fakeStream() {
  const stream = {
    closed: 0,
    close() { this.closed += 1; },
  };
  return stream;
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

test("ordinary browser script exposes create() without DOM, storage, network or EventSource", () => {
  assert.deepEqual(Object.keys(lifecycleModule), ["create"]);
  const context = vm.createContext({});
  vm.runInContext(fs.readFileSync(lifecyclePath, "utf8"), context);
  assert.deepEqual(Object.keys(context.FreehandSessionLifecycle), ["create"]);
  const created = context.FreehandSessionLifecycle.create();
  assert.equal(created.revision, 0);
  assert.equal(created.stream, null);
  const source = fs.readFileSync(lifecyclePath, "utf8");
  for (const forbidden of ["EventSource", "fetch(", "localStorage", "sessionStorage", "setTimeout", "document.", "window."]) {
    assert.equal(source.includes(forbidden), false, `must not reference ${forbidden}`);
  }
});

test("invalidate bumps only the revision and reports current generations", () => {
  const lifecycle = lifecycleModule.create();
  assert.equal(lifecycle.revision, 0);
  assert.equal(lifecycle.isCurrent(0), true);
  assert.equal(lifecycle.isCurrent(1), false);
  assert.equal(lifecycle.invalidate(), 1);
  assert.equal(lifecycle.invalidate(), 2);
  assert.equal(lifecycle.revision, 2);
  assert.equal(lifecycle.isCurrent(1), false);
  assert.equal(lifecycle.isCurrent(2), true);
  assert.equal(lifecycle.stream, null);
});

test("attach returns a lease for the current generation and owns it", async () => {
  const lifecycle = lifecycleModule.create();
  const stream = fakeStream();
  const lease = lifecycle.attach(0, stream);
  assert.ok(lease);
  assert.equal(lease.revision, 0);
  assert.equal(lease.stream, stream);
  assert.equal(lifecycle.stream, stream);
  assert.equal(lifecycle.owns(0, stream), true);
  assert.equal(lifecycle.owns(1, stream), false);
  assert.equal(lifecycle.owns(0, fakeStream()), false);
  let settled = 0;
  lease.ready.then(() => { settled += 1; });
  await flush();
  assert.equal(settled, 0);
  lease.settle();
  await flush();
  assert.equal(settled, 1);
});

test("expired attach closes only the incoming stream and leaves the active lease alone", () => {
  const lifecycle = lifecycleModule.create();
  const current = fakeStream();
  const lease = lifecycle.attach(0, current);
  lifecycle.invalidate();
  const stale = fakeStream();
  assert.equal(lifecycle.attach(0, stale), null);
  assert.equal(stale.closed, 1);
  assert.equal(current.closed, 0);
  assert.equal(lifecycle.stream, current);
  assert.equal(lifecycle.owns(0, current), true);
  assert.equal(lifecycle.owns(1, current), false);
  assert.equal(lease.settled, false);
});

test("a valid stream cannot be replaced by an unrelated callback", () => {
  const lifecycle = lifecycleModule.create();
  const stream = fakeStream();
  const lease = lifecycle.attach(0, stream);
  assert.equal(lifecycle.attach(0, stream), lease);
  const unrelated = fakeStream();
  assert.equal(lifecycle.attach(0, unrelated), null);
  assert.equal(unrelated.closed, 1);
  assert.equal(stream.closed, 0);
  assert.equal(lifecycle.stream, stream);
  assert.equal(lifecycle.owns(0, stream), true);
});

test("disconnect closes the stream, clears the handle and releases ready once", async () => {
  const lifecycle = lifecycleModule.create();
  const stream = fakeStream();
  const lease = lifecycle.attach(0, stream);
  let settled = 0;
  lease.ready.then(() => { settled += 1; });
  await flush();
  lifecycle.disconnect();
  await flush();
  assert.equal(stream.closed, 1);
  assert.equal(lifecycle.stream, null);
  assert.equal(lifecycle.owns(0, stream), false);
  assert.equal(settled, 1);
  assert.equal(lease.settled, true);
  lifecycle.disconnect();
  lifecycle.disconnect();
  assert.equal(stream.closed, 1);
  await flush();
  assert.equal(settled, 1);
});

test("settle is idempotent and an old lease cannot clear its successor", async () => {
  const lifecycle = lifecycleModule.create();
  const first = fakeStream();
  const firstLease = lifecycle.attach(0, first);
  let firstSettled = 0;
  firstLease.ready.then(() => { firstSettled += 1; });

  lifecycle.invalidate();
  lifecycle.disconnect();
  const second = fakeStream();
  const secondLease = lifecycle.attach(1, second);
  assert.ok(secondLease);
  assert.notEqual(secondLease, firstLease);

  firstLease.settle();
  firstLease.settle();
  await flush();
  assert.equal(firstSettled, 1);
  assert.equal(first.closed, 1);
  assert.equal(lifecycle.revision, 1);
  assert.equal(lifecycle.stream, second);
  assert.equal(lifecycle.owns(1, second), true);
  assert.equal(secondLease.settled, false);
});

test("HTML loads lifecycle after state/draft rules and before app", () => {
  const html = fs.readFileSync(path.join(web, "index.html"), "utf8");
  const scripts = [...html.matchAll(/<script src="([^"]+)"/g)].map((match) => match[1]);
  assert.equal(scripts.filter((src) => src === "/session-lifecycle.js").length, 1);
  const at = (src) => scripts.indexOf(src);
  assert.ok(at("/state.js") < at("/draft-rules.js"));
  assert.ok(at("/draft-rules.js") < at("/session-lifecycle.js"));
  assert.ok(at("/session-lifecycle.js") < at("/app.js"));
});

test("app.js keeps lifecycle and stream ownership in the single controller", () => {
  const app = fs.readFileSync(path.join(web, "app.js"), "utf8");
  assert.ok(app.includes("const lifecycle = FreehandSessionLifecycle.create();"));
  assert.equal(/sessionLoad\s*[+\-]?=/.test(app), false);
  assert.equal(app.includes("let sessionLoad"), false);
  assert.equal(app.includes("sessionReady"), false);
  assert.equal(/view\.stream\s*=(?!=)/.test(app), false);
  assert.ok(app.includes('Object.defineProperty(view, "stream", { get: () => lifecycle.stream });'));
  const stop = app.slice(app.indexOf("function stopListening()"), app.indexOf("// What is typed"));
  assert.ok(stop.indexOf("lifecycle.invalidate()") < stop.indexOf("view.lastSeq = null"));
  assert.ok(stop.indexOf("view.reconnecting = false") < stop.indexOf("lifecycle.disconnect()"));
  assert.equal((app.match(/lifecycle\.attach\(/g) || []).length, 1);
  assert.ok((app.match(/lifecycle\.owns\(/g) || []).length >= 5);
});

test("100 open/close generations release every ready and close every stream once", async () => {
  const lifecycle = lifecycleModule.create();
  const streams = [];
  let settled = 0;
  for (let i = 0; i < 100; i += 1) {
    lifecycle.disconnect();
    lifecycle.invalidate();
    const stream = fakeStream();
    streams.push(stream);
    const lease = lifecycle.attach(lifecycle.revision, stream);
    assert.ok(lease);
    lease.ready.then(() => { settled += 1; });
    if (i % 3 === 0) lease.settle();
  }
  lifecycle.disconnect();
  await flush();
  assert.equal(lifecycle.stream, null);
  assert.equal(streams.length, 100);
  assert.equal(streams.every((stream) => stream.closed === 1), true);
  assert.equal(settled, 100);
  lifecycle.disconnect();
  await flush();
  assert.equal(streams.every((stream) => stream.closed === 1), true);
  assert.equal(settled, 100);
});
