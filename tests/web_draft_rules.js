"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const rules = require("../src/web/draft-rules.js");
const { draftKey, mergeTextDrafts, trimTextDrafts, copyAttachments, attachmentPatch, applyAttachmentPatch } = rules;
const web = path.join(__dirname, "../src/web");
const frozen = (value) => {
  if (value && typeof value === "object") {
    for (const item of Object.values(value)) frozen(item);
    Object.freeze(value);
  }
  return value;
};

test("ordinary browser script exposes the same rules without DOM or storage", () => {
  const context = vm.createContext({});
  vm.runInContext(fs.readFileSync(path.join(web, "draft-rules.js"), "utf8"), context);
  assert.deepEqual(Object.keys(context.FreehandDraftRules), Object.keys(rules));
  assert.equal(context.FreehandDraftRules.draftKey("session", "/project"), "session");
  assert.equal(context.FreehandDraftRules.draftKey(null, "/project"), "new:/project");
});

test("HTML loads draft rules before app without changing state script order", () => {
  const html = fs.readFileSync(path.join(web, "index.html"), "utf8");
  const scripts = [...html.matchAll(/<script src="([^"]+)"/g)].map((match) => match[1]);
  assert.equal(scripts.filter((src) => src === "/draft-rules.js").length, 1);
  assert.ok(scripts.indexOf("/state.js") < scripts.indexOf("/draft-rules.js"));
  assert.ok(scripts.indexOf("/draft-rules.js") < scripts.indexOf("/app.js"));
});

test("draft keys retain session precedence and project spelling", () => {
  assert.equal(draftKey("session-id", "/project"), "session-id");
  assert.equal(draftKey("session-id", null), "session-id");
  assert.equal(draftKey(null, "/project/"), "new:/project/");
  assert.equal(draftKey(undefined, "a/../b"), "new:a/../b");
  for (const session of [null, undefined, "", false, 0]) {
    for (const cwd of [null, undefined, "", false, 0]) assert.equal(draftKey(session, cwd), "new:");
  }
});

test("text merge writes only touched keys and keeps other tabs' values", () => {
  const stored = frozen({ first: "remote first", other: "remote other", untouched: "remote" });
  const drafts = frozen({ first: "local first", added: "new", untouched: "stale" });
  const touched = new Set(["first", "added"]);
  assert.deepEqual(mergeTextDrafts(stored, drafts, touched), {
    first: "local first", other: "remote other", untouched: "remote", added: "new",
  });
  assert.deepEqual([...touched], ["first", "added"]); // The caller owns clearing it.
  assert.deepEqual(stored, { first: "remote first", other: "remote other", untouched: "remote" });
});

test("text deletion only removes touched absent keys; empty and whitespace text are not normalized", () => {
  const stored = frozen({ removed: "old", keep: "remote", empty: "old", spaces: "old" });
  const drafts = frozen({ empty: "", spaces: " \n " });
  assert.deepEqual(mergeTextDrafts(stored, drafts, new Set(["removed", "missing", "empty", "spaces"])), {
    keep: "remote", empty: "", spaces: " \n ",
  });
  assert.deepEqual(mergeTextDrafts(stored, {}, new Set()), stored);
});

test("text merge keeps existing key order and appends new keys in touched order", () => {
  const stored = frozen({ first: "a", second: "b", third: "c" });
  const drafts = frozen({ first: "changed", addedLast: "last", addedFirst: "first" });
  const merged = mergeTextDrafts(stored, drafts, new Set(["first", "second", "addedFirst", "addedLast"]));
  assert.deepEqual(Object.keys(merged), ["first", "third", "addedFirst", "addedLast"]);
});

test("text presence still uses the in operator rather than truthiness or own keys", () => {
  const drafts = Object.create({ inherited: "inherited text" });
  drafts.explicit = undefined;
  const merged = mergeTextDrafts({}, drafts, new Set(["inherited", "explicit"]));
  assert.equal(merged.inherited, "inherited text");
  assert.ok(Object.hasOwn(merged, "explicit"));
  assert.equal(merged.explicit, undefined);
});

test("text bounds leave zero through forty entries unchanged and do not modify inputs", () => {
  for (const length of [0, 1, 39, 40]) {
    const stored = frozen(Object.fromEntries(Array.from({ length }, (_, i) => [`s${i}`, `text ${i}`])));
    const trimmed = trimTextDrafts(stored);
    assert.deepEqual(trimmed, stored);
    assert.notEqual(trimmed, stored);
  }
});

test("forty-entry bound removes the earliest keys, not the least recently edited ones", () => {
  const stored = frozen(Object.fromEntries(Array.from({ length: 40 }, (_, i) => [`s${i}`, `text ${i}`])));
  const merged = mergeTextDrafts(stored, { s0: "just edited", new: "new" }, new Set(["s0", "new"]));
  const bounded = trimTextDrafts(merged);
  assert.deepEqual(Object.keys(bounded), [...Object.keys(stored).slice(1), "new"]);
  assert.equal(bounded.s0, undefined);
  assert.equal(Object.keys(merged).length, 41);
  assert.equal(Object.keys(stored).length, 40);
});

test("large text dictionaries trim after deletion and merge", () => {
  const stored = frozen(Object.fromEntries(Array.from({ length: 46 }, (_, i) => [`s${i}`, `text ${i}`])));
  const merged = mergeTextDrafts(stored, { added: "new" }, new Set(["s0", "s45", "added"]));
  assert.deepEqual(Object.keys(trimTextDrafts(merged)), [
    ...Array.from({ length: 39 }, (_, i) => `s${i + 6}`), "added",
  ]);
});

test("trimming uses JavaScript key enumeration, including numeric keys", () => {
  const stored = frozen({ ...Object.fromEntries(Array.from({ length: 40 }, (_, i) => [`s${i}`, "text"])), 10: "ten", 2: "two" });
  const bounded = trimTextDrafts(stored);
  assert.deepEqual(Object.keys(bounded), Array.from({ length: 40 }, (_, i) => `s${i}`));
});

test("parsed array storage keeps its array shape and deleted trailing slots", () => {
  const stored = frozen(["first", "last"]);
  const merged = mergeTextDrafts(stored, {}, new Set(["1"]));
  assert.ok(Array.isArray(merged));
  assert.equal(merged.length, 2);
  assert.equal(JSON.stringify(trimTextDrafts(merged)), '["first",null]');
  assert.deepEqual(stored, ["first", "last"]);
});

test("attachment snapshots copy both lists and records but remain intentionally shallow", () => {
  const nested = { width: 10 };
  const all = { session: [{ name: "file", nested }] };
  const snapshot = copyAttachments(all);
  assert.deepEqual(snapshot, all);
  assert.notEqual(snapshot, all);
  assert.notEqual(snapshot.session, all.session);
  assert.notEqual(snapshot.session[0], all.session[0]);
  assert.equal(snapshot.session[0].nested, nested);
  all.session[0].preview = "later preview";
  all.session.push({ name: "another file" });
  assert.deepEqual(snapshot, { session: [{ name: "file", nested }] });
});

test("unchanged attachments produce no patch, even when records have new identities", () => {
  const before = frozen({ session: [{ name: "a", size: 1 }], empty: [] });
  const now = frozen({ session: [{ size: 1, name: "a" }] });
  assert.deepEqual(attachmentPatch(before, now), {});
  assert.deepEqual(attachmentPatch({}, { empty: [] }), {});
  assert.deepEqual(attachmentPatch({ empty: [] }, {}), {});
});

test("attachment patch adds, replaces and deletes while preserving untouched stored sessions", () => {
  const before = frozen({ changed: [{ name: "old" }], deleted: [{ name: "delete" }], emptied: [{ name: "empty" }] });
  const now = frozen({ changed: [{ name: "new" }], added: [{ name: "added" }], emptied: [] });
  const patch = frozen(attachmentPatch(before, now));
  assert.deepEqual(patch, { changed: [{ name: "new" }], deleted: null, emptied: null, added: [{ name: "added" }] });
  const stored = frozen({ first: [{ name: "other tab" }], changed: [{ name: "remote" }], deleted: [{ name: "old" }], emptied: [{ name: "old" }] });
  const merged = applyAttachmentPatch(stored, patch);
  assert.deepEqual(merged, { first: [{ name: "other tab" }], changed: [{ name: "new" }], added: [{ name: "added" }] });
  assert.deepEqual(Object.keys(merged), ["first", "changed", "added"]);
});

test("in-place attachment additions, removals and reordering are detected", () => {
  const all = { session: [{ name: "a" }, { name: "b" }] };
  let before = copyAttachments(all);
  all.session.push({ name: "c" });
  assert.deepEqual(attachmentPatch(before, copyAttachments(all)), { session: all.session });
  before = copyAttachments(all);
  all.session.reverse();
  assert.deepEqual(attachmentPatch(before, copyAttachments(all)), { session: all.session });
  before = copyAttachments(all);
  all.session.splice(1, 1);
  assert.deepEqual(attachmentPatch(before, copyAttachments(all)), { session: all.session });
  before = copyAttachments(all);
  all.session.length = 0;
  assert.deepEqual(attachmentPatch(before, copyAttachments(all)), { session: null });
});

test("in-place preview additions, updates and property deletion are detected", () => {
  const all = { session: [{ name: "file" }] };
  for (const change of [
    (item) => { item.preview = "first"; },
    (item) => { item.preview = "second"; },
    (item) => { delete item.preview; },
  ]) {
    const before = copyAttachments(all);
    change(all.session[0]);
    assert.deepEqual(attachmentPatch(before, copyAttachments(all)), { session: all.session });
  }
});

test("attachment comparison preserves shallow strict equality and missing/undefined equivalence", () => {
  const nested = { width: 10 };
  const all = { session: [{ nested }] };
  const before = copyAttachments(all);
  nested.width = 20;
  assert.deepEqual(attachmentPatch(before, copyAttachments(all)), {});
  all.session[0].nested = { width: 20 };
  assert.deepEqual(attachmentPatch(before, copyAttachments(all)), { session: all.session });
  assert.deepEqual(attachmentPatch({ session: [{ name: "a" }] }, { session: [{ name: "a", preview: undefined }] }), {});
  assert.deepEqual(attachmentPatch({ session: [{ value: NaN }] }, { session: [{ value: NaN }] }), { session: [{ value: NaN }] });
});

test("attachment helpers accept frozen inputs without modifying any dictionary, list or record", () => {
  const before = frozen({ old: [{ name: "old", preview: "old" }] });
  const now = frozen({ old: [{ name: "old", preview: "new" }], added: [{ name: "new" }] });
  const stored = frozen({ other: [{ name: "other" }], old: [{ name: "old" }] });
  const original = JSON.stringify({ before, now, stored });
  copyAttachments(before);
  copyAttachments(now);
  applyAttachmentPatch(stored, frozen(attachmentPatch(before, now)));
  assert.equal(JSON.stringify({ before, now, stored }), original);
});

// Execute the actual app draft section with only its I/O stubbed, to check the extraction's wiring and ordering.
function draftApp(initial = {}) {
  const values = new Map(Object.entries(initial).map(([key, value]) => [key, JSON.stringify(value)]));
  const writes = [], events = {};
  const context = vm.createContext({
    FreehandDraftRules: rules,
    localStorage: {
      getItem: (key) => values.get(key) ?? null,
      setItem: (key, value) => { writes.push(key); values.set(key, value); },
    },
    view: { session: "session", cwd: "/project", images: [], files: [] },
    input: { value: "" },
    window: {},
    clearTimeout() {}, setTimeout() { return 1; },
    addEventListener: (name, handler) => { events[name] = handler; },
    pendingAttachments: () => [],
    hasDraft: () => false,
  });
  vm.runInContext(`
    const recall = (key, fallback) => {
      try { return JSON.parse(localStorage.getItem(key)) ?? fallback; } catch { return fallback; }
    };
    const keep = (key, value) => {
      try { localStorage.setItem(key, JSON.stringify(value)); } catch {}
    };
  `, context);
  const app = fs.readFileSync(path.join(web, "app.js"), "utf8");
  vm.runInContext(app.slice(app.indexOf('const drafts = (() =>'), app.indexOf('function bringDraft()')), context);
  return { context, values, writes, events, run: (code) => vm.runInContext(code, context) };
}

test("app persists text, image and file dictionaries in the original order", () => {
  const app = draftApp({ "freehand.drafts": { remote: "remote text" } });
  app.run(`
    input.value = "local text";
    view.images.push({ name: "image.png", data: "data" });
    view.files.push({ name: "file.txt" });
    keepDraft(); saveDrafts();
  `);
  assert.deepEqual(app.writes, ["freehand.drafts", "freehand.draftImages", "freehand.draftFiles"]);
  assert.deepEqual(JSON.parse(app.values.get("freehand.drafts")), { remote: "remote text", session: "local text" });
  assert.deepEqual(JSON.parse(app.values.get("freehand.draftFiles")), { session: [{ name: "file.txt" }] });
  assert.equal(app.run("draftsTouched.size"), 0);
  app.writes.length = 0;
  app.run("saveDrafts()");
  assert.deepEqual(app.writes, ["freehand.drafts"]); // No attachment writes without a delta.
});

test("app re-reads remote attachment storage and patches only locally changed keys", () => {
  const app = draftApp({ "freehand.draftFiles": { session: [{ name: "file.txt" }] } });
  app.values.set("freehand.draftFiles", JSON.stringify({ session: [{ name: "file.txt" }], remote: [{ name: "remote.txt" }] }));
  app.run('draftFiles.session[0].preview = "later"; saveDrafts();');
  assert.deepEqual(JSON.parse(app.values.get("freehand.draftFiles")), {
    session: [{ name: "file.txt", preview: "later" }], remote: [{ name: "remote.txt" }],
  });
  app.run('delete draftFiles.session; saveDrafts();');
  assert.deepEqual(JSON.parse(app.values.get("freehand.draftFiles")), { remote: [{ name: "remote.txt" }] });
});

test("app clears text touched before a write failure but does not save attachments", () => {
  const app = draftApp();
  app.run(`
    input.value = "text"; view.files.push({ name: "file" }); keepDraft();
    localStorage.setItem = () => { throw Error("full"); };
    saveDrafts();
  `);
  assert.equal(app.run("draftsTouched.size"), 0);
  assert.deepEqual(app.writes, []);
  assert.deepEqual(JSON.parse(app.run('JSON.stringify(attachmentsSaved["freehand.draftFiles"])')), {});
});

test("app does not clear touched when text storage cannot be parsed", () => {
  const app = draftApp();
  app.values.set("freehand.drafts", "invalid JSON");
  app.run('input.value = "text"; keepDraft(); saveDrafts();');
  assert.equal(app.run("draftsTouched.size"), 1);
  assert.deepEqual(app.writes, []);
});

test("app updates the attachment baseline before a swallowed storage write failure", () => {
  const app = draftApp();
  app.run(`
    draftFiles.session = [{ name: "file" }];
    localStorage.setItem = () => { throw Error("full"); };
    saveAttachments("freehand.draftFiles", draftFiles);
  `);
  assert.deepEqual(JSON.parse(app.run('JSON.stringify(attachmentsSaved["freehand.draftFiles"])')), { session: [{ name: "file" }] });
  assert.deepEqual(app.writes, []);
});

test("app storage event still protects touched and active text and deletes absent untouched text", () => {
  const app = draftApp({ "freehand.drafts": { session: "active", dirty: "before", removed: "old", remote: "old" } });
  app.run('drafts.dirty = "local"; draftsTouched.add("dirty");');
  app.events.storage({ key: "freehand.drafts", newValue: JSON.stringify({ session: "remote active", dirty: "remote dirty", remote: "new", added: "new" }) });
  assert.deepEqual(JSON.parse(app.run("JSON.stringify(drafts)")), { session: "active", dirty: "local", remote: "new", added: "new" });
  app.events.storage({ key: "freehand.drafts", newValue: null });
  assert.deepEqual(JSON.parse(app.run("JSON.stringify(drafts)")), { dirty: "local" });
});

// Keep the pure layer independent even if a future code path is not exercised yet.
test("draft rules have a fixed surface and no browser or I/O dependencies", () => {
  assert.deepEqual(Object.keys(rules).sort(), [
    "applyAttachmentPatch", "attachmentPatch", "copyAttachments", "draftKey",
    "mergeTextDrafts", "trimTextDrafts",
  ].sort());
  const source = fs.readFileSync(path.join(web, "draft-rules.js"), "utf8");
  assert.doesNotMatch(source, /\b(document|window|localStorage|sessionStorage|fetch|XMLHttpRequest|indexedDB|require|setTimeout|setInterval)\b/);
});
