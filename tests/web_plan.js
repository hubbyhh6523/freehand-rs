"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

class Element {
  constructor(tag) {
    this.tagName = tag.toUpperCase(); this.children = []; this.parentNode = null;
    this.dataset = {}; this.attributes = {}; this.className = ""; this.hidden = false;
    this.style = {}; this._text = "";
    this.classList = { add: (...xs) => { this.className = [...new Set(`${this.className} ${xs.join(" ")}`.trim().split(/\s+/))].join(" "); } };
  }
  get firstElementChild() { return this.children[0] || null; }
  get textContent() { return this._text + this.children.map((x) => x.textContent).join(""); }
  set textContent(value) { this.children = []; this._text = String(value ?? ""); }
  append(...nodes) { nodes.forEach((node) => this.appendChild(node)); }
  appendChild(node) { return this.insertBefore(node, null); }
  prepend(...nodes) { [...nodes].reverse().forEach((node) => this.insertBefore(node, this.children[0] || null)); }
  insertBefore(node, before) {
    node.remove(); const at = before === null ? this.children.length : this.children.indexOf(before);
    this.children.splice(at, 0, node); node.parentNode = this; return node;
  }
  remove() { if (!this.parentNode) return; this.parentNode.children.splice(this.parentNode.children.indexOf(this), 1); this.parentNode = null; }
  replaceChildren(...nodes) { this.children.forEach((x) => { x.parentNode = null; }); this.children = []; this._text = ""; this.append(...nodes); }
  setAttribute(name, value) { this.attributes[name] = String(value); if (name === "id") this.id = String(value); }
  getAttribute(name) { return this.attributes[name] ?? null; }
  matches(selector) {
    if (selector === "#plan-card") return this.id === "plan-card";
    if (selector.startsWith(".")) return this.className.split(/\s+/).includes(selector.slice(1));
    return this.tagName.toLowerCase() === selector.toLowerCase();
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  querySelectorAll(selector) {
    const found = []; const visit = (node) => { for (const child of node.children) { if (child.matches(selector)) found.push(child); visit(child); } };
    visit(this); return found;
  }
}

const source = fs.readFileSync(path.join(__dirname, "../src/web/app.js"), "utf8");
const prefix = source.slice(0, source.indexOf("const ICONS = {"));
const log = new Element("main");
const view = { plan: null, planTouched: false, planRevision: 0, planBoot: null, planAnnouncedRevision: null, planHealAt: 0 };
const diagnostics = [], announcements = [], requests = [];
let generation = 0, response;
const context = vm.createContext({
  document: { documentElement: { lang: "en" }, createElement: (tag) => new Element(tag) },
  log, view, recordDiag: (...args) => diagnostics.push(args), announce: (text) => announcements.push(text),
  streamBootChanged: (expected, received) => Boolean(expected && received && expected !== received),
  lifecycle: { get revision() { return generation; } },
  api: (url) => { requests.push(url); return new Promise((resolve) => { response = resolve; }); },
  guard: (fn) => fn, openSession: () => { throw new Error("Recovery must not discard the accepted plan"); }, cap: (s) => s.charAt(0).toUpperCase() + s.slice(1),
  Object, Set, JSON, Number, String, Date,
});
vm.runInContext(prefix, context, { filename: "app-plan-prefix.js" });
const { normalizePlan, planCounts, planProgress, samePlan, applyPlanSnapshot, renderPlanCard } = context;
const planId = "plan-0123456789abcdef0123456789abcdef";
const makePlan = (steps = [{ id: "inspect", title: "Inspect <unsafe>", status: "completed" }], revision = 1) => ({
  plan_id: planId, turn_id: "boot-t1", revision, updated_at_ms: 10, steps,
});
const snapshot = (plan, revision = plan?.revision || 1) => ({ plan_touched: true, plan_revision: revision, plan });

function reset() {
  log.replaceChildren(); Object.assign(view, { plan: null, planTouched: false, planRevision: 0, planBoot: null,
    planAnnouncedRevision: null, planHealAt: 0 });
}

test("plan counts and progress derive only from step statuses", () => {
  const steps = [
    { id: "a", title: "A", status: "completed" },
    { id: "b", title: "B", status: "in_progress" },
    { id: "c", title: "C", status: "in_progress" },
    { id: "d", title: "D", status: "pending" },
  ];
  assert.deepEqual(JSON.parse(JSON.stringify(planCounts(steps))), { pending: 1, in_progress: 2, completed: 1, total: 4 });
  assert.equal(planProgress(planCounts(steps)), 25);
  assert.equal(planProgress(planCounts([])), null);
});

test("normalization accepts all statuses, Unicode title length, and preserves order", () => {
  const title = "界".repeat(200);
  const result = normalizePlan(makePlan([
    { id: "a.b-1", title: ` ${title} `, status: "pending" },
    { id: "B_2", title: "Working", status: "in_progress" },
    { id: "c", title: "Done", status: "completed" },
  ]), 1);
  assert.ok(result);
  assert.deepEqual(JSON.parse(JSON.stringify(result.plan.steps.map((step) => step.id))), ["a.b-1", "B_2", "c"]);
  assert.equal(result.plan.steps[0].title, title);
  assert.deepEqual(JSON.parse(JSON.stringify(result.counts)), { pending: 1, in_progress: 1, completed: 1, total: 3 });
});

test("malformed snapshots are rejected atomically", () => {
  const invalid = [
    makePlan([{ id: "bad id", title: "x", status: "pending" }]),
    makePlan([{ id: "a", title: "x", status: "failed" }]),
    makePlan([{ id: "a", title: "x", status: "pending" }, { id: "a", title: "y", status: "completed" }]),
    makePlan([{ id: "a", title: "x" }]),
    makePlan([{ id: "a", title: "x".repeat(201), status: "pending" }]),
    { ...makePlan(), extra: true },
    { ...makePlan(), steps: Array.from({ length: 51 }, (_, i) => ({ id: `s${i}`, title: "x", status: "pending" })) },
  ];
  for (const plan of invalid) assert.equal(normalizePlan(plan, 1), null);
  assert.equal(normalizePlan({ ...makePlan(), plan_id: "plan-short" }, 1), null);
  assert.equal(normalizePlan(makePlan(), 0), null);
});

test("revision merge ignores stale data, handles clear, and keeps empty plan distinct", () => {
  reset();
  assert.equal(applyPlanSnapshot(snapshot(makePlan(), 1)), true);
  assert.equal(view.planRevision, 1);
  const card = log.querySelector("#plan-card");
  assert.ok(card && !card.hidden);
  assert.equal(card.querySelectorAll(".plan-step").length, 1);
  assert.equal(applyPlanSnapshot(snapshot(makePlan([{ id: "new", title: "New", status: "pending" }], 0), 0)), false);
  assert.equal(view.plan.steps[0].id, "inspect");
  assert.equal(applyPlanSnapshot({ plan_touched: true, plan_revision: 0, plan: null }), false);
  assert.equal(view.planRevision, 1);
  assert.equal(applyPlanSnapshot({ plan_touched: true, plan_revision: 2, plan: null }), true);
  assert.equal(view.plan, null);
  assert.ok(log.querySelector("#plan-card").className.includes("plan-empty"));
  assert.match(log.textContent, /No current plan/);
  assert.equal(applyPlanSnapshot({ plan_touched: true, plan_revision: 3, plan: null }), true);
  assert.ok(log.querySelector("#plan-card").className.includes("plan-empty"));
  assert.equal(log.querySelectorAll(".plan-card-count").length, 0, "empty plan has no 0/0");
});

test("same revision conflict does not replace first payload", () => {
  reset();
  assert.equal(applyPlanSnapshot(snapshot(makePlan(), 1)), true);
  assert.equal(applyPlanSnapshot(snapshot(makePlan([{ id: "other", title: "Other", status: "pending" }], 1), 1)), false);
  assert.equal(view.plan.steps[0].id, "inspect");
});

test("old session without plan fields stays hidden, and clear remains explicit", () => {
  reset();
  assert.equal(applyPlanSnapshot({ state: "old" }), true);
  assert.equal(log.querySelector("#plan-card"), null);
  assert.equal(applyPlanSnapshot({ plan_touched: false, plan_revision: 0, plan: null }), true);
  assert.equal(log.querySelector("#plan-card").hidden, true);
});

test("render uses text nodes for titles and exposes accessible progress", () => {
  reset();
  const result = normalizePlan(makePlan([{ id: "x", title: "<img src=x onerror=alert(1)>", status: "completed" }]), 1);
  renderPlanCard(result.plan, true);
  const card = log.querySelector("#plan-card");
  assert.equal(card.querySelector(".plan-step-title").textContent, "<img src=x onerror=alert(1)>");
  assert.equal(card.querySelector(".plan-step-title").children.length, 0);
  const progress = card.querySelector(".plan-progress");
  assert.equal(progress.getAttribute("role"), "progressbar");
  assert.equal(progress.getAttribute("aria-valuenow"), "1");
  assert.equal(progress.getAttribute("aria-valuemax"), "1");
  assert.equal(card.firstElementChild.tagName, "HEADER");
});


test("non-null empty plans and incomplete full snapshots are malformed, not clear", () => {
  for (const plan of [makePlan([]), { ...makePlan(), plan_id: null, steps: [] },
    { ...makePlan(), revision: undefined }, { ...makePlan(), updated_at_ms: undefined }]) {
    assert.equal(normalizePlan(plan, 1), null);
  }
});

test("malformed touched markers cannot clear an accepted plan", () => {
  reset(); applyPlanSnapshot(snapshot(makePlan()));
  const card = log.querySelector("#plan-card");
  for (const marker of [null, "true", 1]) {
    assert.equal(applyPlanSnapshot({ plan_touched: marker, plan_revision: 2, plan: null }), false);
    assert.equal(view.planRevision, 1);
    assert.equal(log.querySelector("#plan-card"), card);
  }
});

test("duplicate revisions retain DOM identity and announce only accepted changes", () => {
  reset(); announcements.length = 0;
  applyPlanSnapshot(snapshot(makePlan()), { announceUpdate: true, boot: "b" });
  const title = log.querySelector(".plan-step-title");
  applyPlanSnapshot(snapshot({ ...makePlan(), counts: { total: 999 } }), { announceUpdate: true, boot: "b" });
  assert.equal(log.querySelector(".plan-step-title"), title);
  assert.deepEqual(announcements, ["Plan updated"]);
  applyPlanSnapshot(snapshot(null, 2), { announceUpdate: true, boot: "b" });
  assert.deepEqual(announcements, ["Plan updated", "Plan cleared"]);
});

test("boot identity is retained for an old session without plan fields", () => {
  reset(); applyPlanSnapshot({}, { boot: "original" });
  assert.equal(view.planBoot, "original");
  assert.equal(applyPlanSnapshot(snapshot(makePlan()), { boot: "other" }), false);
  assert.equal(view.planRevision, 0);
});

test("50 ordered steps, Unicode code points and ID limits are accepted exactly", () => {
  const steps = Array.from({ length: 50 }, (_, i) => ({ id: `s${i}`, title: "😀".repeat(200), status: "pending" }));
  assert.equal(normalizePlan(makePlan(steps), 1).counts.total, 50);
  assert.equal(normalizePlan(makePlan([{ ...steps[0], id: "a".repeat(64) }]), 1).counts.total, 1);
  for (const bad of [{ id: "a".repeat(65) }, { id: "_a" }, { title: "😀".repeat(201) }, { title: "  " }, { extra: 1 }]) {
    assert.equal(normalizePlan(makePlan([{ ...steps[0], ...bad }]), 1), null);
  }
  assert.equal(planProgress({ completed: 1, total: 3 }), 33);
});

test("recovery keeps first payload, throttles requests, and applies newer authoritative data", async () => {
  reset(); requests.length = 0; view.session = "session-a";
  applyPlanSnapshot(snapshot(makePlan()), { boot: "b" });
  const card = log.querySelector("#plan-card");
  const conflict = snapshot(makePlan([{ id: "a", title: "Conflict", status: "pending" }]));
  applyPlanSnapshot(conflict, { boot: "b" }); applyPlanSnapshot(conflict, { boot: "b" });
  assert.equal(requests.length, 1);
  assert.equal(view.plan.steps[0].id, "inspect");
  assert.equal(log.querySelector("#plan-card"), card);
  response({ ...snapshot(makePlan(undefined, 2)), boot: "b" });
  await new Promise(setImmediate);
  assert.equal(view.planRevision, 2);
  view.session = null;
});

test("late recovery cannot write into another session generation", async () => {
  reset(); requests.length = 0; view.session = "session-a";
  applyPlanSnapshot(snapshot(makePlan()), { boot: "b" });
  context.requestPlanSnapshot();
  assert.equal(requests.length, 1);
  generation++; reset(); view.session = "session-b";
  response({ ...snapshot(makePlan(undefined, 9)), boot: "b" });
  await new Promise(setImmediate);
  assert.equal(view.planRevision, 0);
  assert.equal(log.querySelector("#plan-card"), null);
  view.session = null;
});


test("full replacements may reorder, remove, revise statuses and recreate after clear", () => {
  reset();
  applyPlanSnapshot(snapshot(makePlan()));
  const steps = [{ id: "b", title: "Second", status: "in_progress" }, { id: "inspect", title: "Again", status: "pending" }];
  applyPlanSnapshot(snapshot(makePlan(steps, 2)));
  assert.deepEqual(Array.from(view.plan.steps, s => s.id), ["b", "inspect"]);
  assert.equal(view.plan.counts.completed, 0);
  applyPlanSnapshot(snapshot(makePlan([steps[1]], 3)));
  assert.equal(view.plan.steps.length, 1);
  applyPlanSnapshot(snapshot(null, 4));
  const recreated = { ...makePlan(undefined, 5), plan_id: "plan-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" };
  applyPlanSnapshot(snapshot(recreated));
  assert.equal(view.plan.plan_id, recreated.plan_id);
  assert.equal(view.planRevision, 5);
});

test("old untouched snapshots cannot roll back a touched revision in the same boot", () => {
  reset(); applyPlanSnapshot(snapshot(makePlan()), { boot: "b" });
  assert.equal(applyPlanSnapshot({ plan_touched: false, plan_revision: 0, plan: null }, { boot: "b" }), false);
  assert.equal(view.planRevision, 1);
  assert.equal(log.querySelector("#plan-card").hidden, false);
});

test("invalid versions, mismatched revision and metadata never partially mutate state", () => {
  reset(); applyPlanSnapshot(snapshot(makePlan()), { boot: "b" });
  const card = log.querySelector("#plan-card");
  for (const data of [
    snapshot(makePlan(), 1.5), snapshot(makePlan(), Number.MAX_SAFE_INTEGER + 1),
    snapshot(makePlan(), 2), { plan_touched: true, plan_revision: 2 },
    snapshot({ ...makePlan(undefined, 2), updated_at_ms: "10" }),
    snapshot({ ...makePlan(undefined, 2), turn_id: {} }),
  ]) {
    assert.equal(applyPlanSnapshot(data, { boot: "b" }), false);
    assert.equal(view.planRevision, 1);
    assert.equal(log.querySelector("#plan-card"), card);
  }
});


test("wrong counts are diagnostic only and never override derived progress", () => {
  reset(); diagnostics.length = 0;
  for (const [i, counts] of [null, 999, [], { total: 100, completed: 100 }].entries()) {
    applyPlanSnapshot(snapshot({ ...makePlan(undefined, i + 1), counts }));
    assert.equal(view.plan.counts.total, 1);
    assert.equal(view.plan.counts.completed, 1);
  }
  assert.equal(diagnostics.filter(d => d[1] === "server counts did not match steps").length, 4);
});

test("canonical equality includes identity and metadata but ignores reported counts", () => {
  const plan = normalizePlan(makePlan(), 1).plan;
  assert.equal(samePlan(plan, { ...plan, counts: { total: 999 } }), true);
  for (const change of [{ turn_id: "new-turn" }, { updated_at_ms: 11 },
    { plan_id: "plan-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }]) {
    assert.equal(samePlan(plan, { ...plan, ...change }), false);
  }
});
