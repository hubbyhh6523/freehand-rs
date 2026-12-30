"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

// A deliberately small DOM: moving a node must preserve its identity, just as in a browser.
class Element {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.parentNode = null;
    this.children = [];
    this.dataset = {};
    this.attributes = {};
    this.className = "";
    this.open = false;
    this._text = "";
    this.classList = {
      contains: (name) => this.className.split(/\s+/).includes(name),
      add: (...names) => { this.className = [...new Set([...this.className.split(/\s+/).filter(Boolean), ...names])].join(" "); },
      remove: (...names) => { this.className = this.className.split(/\s+/).filter((x) => x && !names.includes(x)).join(" "); },
      toggle: (name, force) => {
        const add = force === undefined ? !this.classList.contains(name) : !!force;
        this.classList[add ? "add" : "remove"](name);
        return add;
      },
    };
  }
  get parentElement() { return this.parentNode; }
  get firstChild() { return this.children[0] || null; }
  get firstElementChild() { return this.firstChild; }
  get lastChild() { return this.children.at(-1) || null; }
  get lastElementChild() { return this.lastChild; }
  get nextSibling() {
    if (!this.parentNode) return null;
    return this.parentNode.children[this.parentNode.children.indexOf(this) + 1] || null;
  }
  get nextElementSibling() { return this.nextSibling; }
  get textContent() { return this._text + this.children.map((child) => child.textContent).join(""); }
  set textContent(value) {
    for (const child of this.children) child.parentNode = null;
    this.children = [];
    this._text = String(value ?? "");
  }
  append(...nodes) { for (const node of nodes) this.appendChild(node); }
  appendChild(node) { return this.insertBefore(node, null); }
  prepend(...nodes) { for (const node of nodes.reverse()) this.insertBefore(node, this.firstChild); }
  insertBefore(node, before) {
    if (!(node instanceof Element)) { const text = new Element("#text"); text.textContent = node; node = text; }
    if (node === before) return node;
    node.remove();
    const index = before === null ? this.children.length : this.children.indexOf(before);
    if (index < 0) throw new Error("Reference node is not a child");
    this.children.splice(index, 0, node);
    node.parentNode = this;
    return node;
  }
  removeChild(node) { if (node.parentNode !== this) throw new Error("Not a child"); node.remove(); return node; }
  remove() {
    if (!this.parentNode) return;
    const siblings = this.parentNode.children;
    siblings.splice(siblings.indexOf(this), 1);
    this.parentNode = null;
  }
  replaceWith(...nodes) {
    if (!this.parentNode) return;
    const parent = this.parentNode;
    for (const node of nodes) parent.insertBefore(node, this);
    this.remove();
  }
  before(...nodes) { if (this.parentNode) for (const node of nodes) this.parentNode.insertBefore(node, this); }
  after(...nodes) { if (this.parentNode) for (const node of nodes) this.parentNode.insertBefore(node, this.nextSibling); }
  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name.startsWith("data-")) this.dataset[name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())] = String(value);
    if (name === "class") this.className = String(value);
  }
  getAttribute(name) {
    if (name.startsWith("data-")) return this.dataset[name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())] ?? null;
    if (name === "class") return this.className;
    return this.attributes[name] ?? null;
  }
  matches(selector) {
    return selector.split(",").some((part) => {
      part = part.trim();
      const tag = part.match(/^[\w-]+/);
      if (tag && this.tagName.toLowerCase() !== tag[0].toLowerCase()) return false;
      for (const [, cls] of part.matchAll(/\.([\w-]+)/g)) if (!this.classList.contains(cls)) return false;
      for (const [, name, , , value] of part.matchAll(/\[([\w-]+)(=(["']?)([^\]"']+)\3)?\]/g)) {
        const got = this.getAttribute(name);
        if (got === null || (value !== undefined && got !== value)) return false;
      }
      return true;
    });
  }
  querySelectorAll(selector) {
    const out = [];
    const visit = (node) => { for (const child of node.children) { if (child.matches(selector)) out.push(child); visit(child); } };
    visit(this);
    return out;
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  closest(selector) { for (let node = this; node; node = node.parentNode) if (node.matches(selector)) return node; return null; }
  contains(node) { for (; node; node = node.parentNode) if (node === this) return true; return false; }
}

const source = fs.readFileSync(path.join(__dirname, "../src/web/app.js"), "utf8");
const traceViewSource = fs.readFileSync(path.join(__dirname, "../src/web/trace-view.js"), "utf8");
function extract(name) {
  // The browser functions are top-level declarations with a closing brace in column one.
  const match = source.match(new RegExp(`^function ${name}\\([^\\n]*\\) \\{[^\\n]*\\}[ \\t]*$`, "m"))
    || source.match(new RegExp(`^function ${name}\\([^\\n]*\\) \\{[\\s\\S]*?^\\}`, "m"));
  assert.ok(match, `missing function ${name} in app.js`);
  return match[0];
}
function setup() {
  const log = new Element("main");
  const view = { group: null, text: null, callNodes: new Set(), replaying: false };
  const el = (tag, cls = "", text) => {
    const node = new Element(tag);
    node.className = cls;
    if (text !== undefined) node.textContent = text;
    return node;
  };
  const add = (node, where) => (where || log).appendChild(node);
  const context = vm.createContext({ view, log, el, add, clearTimeout, document: { createElement: (tag) => new Element(tag) }, icon: () => el("svg") });
  // Load as a browser script, so app.js sees the same global as production.
  vm.runInContext(traceViewSource, context, { filename: "trace-view.js" });
  const thoughtModels = [], summaryThoughtModels = [];
  const summaryModel = context.TraceView.summaryModel;
  context.TraceView.summaryModel = (model) => {
    for (const item of model.items.filter(item => item.kind === "thought")) {
      summaryThoughtModels.push(item);
      assert.deepEqual(Object.keys(item).filter(key => !["kind", "identified", "startedAtMs", "endedAtMs", "done", "failed", "stopped"].includes(key)), [],
        "summary thought model must contain public metadata only");
    }
    return summaryModel(model);
  };
  const renderThought = context.TraceView.renderThought;
  context.TraceView.renderThought = (row, model, ...args) => {
    thoughtModels.push(model);
    assert.deepEqual(Object.keys(model).filter(key => !["done", "startedAtMs", "endedAtMs", "text"].includes(key)), [],
      "thought render model contains supported fields");
    return renderThought(row, model, ...args);
  };
  // The extracted app functions share the production formatter.
  context.duration = context.TraceView.duration;
  const names = ["group", "traceId", "traceTime", "traceMetadata", "traceThought", "bindTurnIdentity", "traceJudge", "flushPendingJudges", "traceEndThought", "traceTool", "traceUpdate", "endGroup", "step", "toolDescription", "addTool", "endTool", "rollbackCall"];
  vm.runInContext(names.map(extract).join("\n\n"), context, { filename: "app.js" });
  return { ...context, view, log, thoughtModels, summaryThoughtModels, rawTraceView: { summaryModel, renderThought } };
}

const thoughts = (node) => node.querySelectorAll(".trace-thought");
const tools = (node) => node.querySelectorAll("[data-trace-kind=tool]");
const cards = (node) => node.querySelectorAll("details.trace-card");
function snapshot(node) {
  return JSON.stringify({ text: node.textContent, dataset: node.dataset, attributes: node.attributes,
    children: node.children.map(snapshot) });
}
function summary(card) {
  const node = card.children.find((child) => child.tagName === "SUMMARY");
  assert.ok(node, "trace card has a summary");
  return node.textContent;
}
function addTracedTool(app, command = "printf hello") {
  const tool = app.addTool("bash", { command, description: "Run a command" });
  app.traceTool(tool);
  return tool;
}

test("TraceView summary models cover empty, live, statuses and recorded spans", () => {
  const { rawTraceView } = setup();
  const model = (live, items) => JSON.parse(JSON.stringify(rawTraceView.summaryModel({ live, items })));
  const empty = { shouldWrapCard: false, live: false, thoughtCount: 0,
    hasObservedThought: false, toolCount: 0, judgeCount: 0, failedCount: 0, stoppedCount: 0, elapsedMs: null };
  assert.deepEqual(model(false, []), empty);
  assert.deepEqual(model(true, []), { ...empty, live: true });
  const items = [
    { kind: "thought", identified: true, startedAtMs: 1000, endedAtMs: 2000 },
    { kind: "thought", identified: false, startedAtMs: 0, endedAtMs: 500 },
    { kind: "tool", failed: true, startedAtMs: 3000, endedAtMs: 4000 },
    { kind: "tool", stopped: true, startedAtMs: 2000, endedAtMs: 3000 },
  ];
  const expected = { shouldWrapCard: true, live: false, thoughtCount: 2, hasObservedThought: true,
    toolCount: 2, judgeCount: 0, failedCount: 1, stoppedCount: 1, elapsedMs: 4000 };
  assert.deepEqual(model(false, items), expected);
  assert.deepEqual(model(true, items), { ...expected, live: true, elapsedMs: null });
  assert.equal(model(false, [items[0]]).shouldWrapCard, false);
  assert.equal(model(false, [items[0]]).hasObservedThought, false);
  assert.doesNotMatch(JSON.stringify(model(false, [{ ...items[0], text: "SECRET_SUMMARY_BODY" }])), /SECRET_SUMMARY_BODY/);
  assert.equal(model(false, [{ kind: "tool", startedAtMs: 0, endedAtMs: 0 }]).elapsedMs, 0);
  for (const [start, end] of [[undefined, 1], [0, undefined], [null, 1], [-1, 1],
    [NaN, 1], [0, Infinity], ["0", 1], [2, 1]]) {
    assert.equal(model(false, [...items, { kind: "tool", startedAtMs: start, endedAtMs: end }]).elapsedMs, null,
      `invalid or missing span ${String(start)}..${String(end)}`);
  }
});

test("TraceView usage only reports valid fields and marks incomplete usage partial", () => {
  const { TraceView } = setup();
  const parts = usage => Array.from(TraceView.usageParts(usage));
  assert.deepEqual(parts(null), []);
  assert.deepEqual(parts({ complete: false }), []);
  assert.deepEqual(parts({ freshInput: 55, output: 13, cacheRead: 40, cacheWrite: 20,
    reasoning: 3, complete: true }), ["↑ 55", "↓ 13", "Cache 34%", "Reasoning 3"]);
  assert.deepEqual(parts({ freshInput: 0, output: 0, cacheRead: 0, cacheWrite: 0, complete: true }), ["↑ 0", "↓ 0"]);
  assert.deepEqual(parts({ output: 4 }), ["↓ 4", "partial"]);
  assert.deepEqual(parts({ freshInput: 1, cacheRead: 1, complete: true }), ["↑ 1"]);
  assert.deepEqual(parts({ freshInput: 1, cacheWrite: 1, complete: false }), ["↑ 1", "partial"]);
  assert.deepEqual(parts({ freshInput: -1, output: 1.5, cacheRead: 0, cacheWrite: 0, reasoning: NaN }), []);
  assert.deepEqual(parts({ freshInput: Number.MAX_SAFE_INTEGER, cacheRead: 1, cacheWrite: 0, complete: true }),
    [`↑ ${Number.MAX_SAFE_INTEGER.toLocaleString()}`]);
});

test("thought body is disclosed as text and metadata-only rows remain status-only", () => {
  const app = setup();
  app.traceThought({ thought_id: "a", delta: "<img src=x>", started_at_ms: 1 });
  const row = thoughts(app.log)[0];
  assert.equal(row.querySelector(".trace-thought-content").textContent, "<img src=x>");
  assert.equal(row.querySelector("details").open, false);
  row.querySelector("details").open = true;
  app.traceThought({ thought_id: "a", delta: " next" });
  assert.equal(row.querySelector(".trace-thought-content").textContent, "<img src=x> next");
  assert.equal(row.querySelector("details").open, true);
  app.traceThought({ thought_id: "a", text: "restored", snapshot: true });
  assert.equal(row.querySelector(".trace-thought-content").textContent, "restored");
  app.traceThought({ thought_id: "b", snapshot: true });
  assert.equal(thoughts(app.log)[1].querySelector("details"), null);
});

test("consecutive thought chunks share one block, never expose text, and end starts a new block", () => {
  const app = setup();
  const secret = "private thought text should never appear";
  app.traceThought(secret);
  app.traceThought("another private chunk");
  const work = app.view.group;
  assert.ok(work?.matches("details.work"));
  assert.equal(thoughts(work).length, 1);
  assert.equal(cards(app.log).length, 0, "one thought stays unwrapped");
  assert.ok(!snapshot(app.log).includes(secret));
  assert.ok(!snapshot(app.log).includes("another private chunk"));
  app.traceEndThought();
  app.traceThought("new private chunk");
  assert.equal(thoughts(work).length, 2);
  assert.ok(!snapshot(app.log).includes("new private chunk"));
  assert.equal(cards(app.log).length, 1);
  assert.match(summary(cards(app.log)[0]), /Thinking\s+2/);
  app.endGroup();
  assert.equal(app.view.group, null);
});

test("a single tool stays unwrapped and retains its command, output and disclosure", () => {
  const app = setup();
  const tool = addTracedTool(app, "printf preserved-command");
  app.endTool(tool, { ok: true, status: "done", output: "preserved output" });
  const work = app.view.group;
  app.traceUpdate(work);
  assert.equal(cards(app.log).length, 0);
  assert.equal(tools(work).length, 1);
  assert.equal(tools(work)[0], tool.box);
  assert.equal(tool.box.tagName, "DETAILS");
  assert.match(tool.box.textContent, /Run a command/);
  assert.match(tool.box.textContent, /printf preserved-command/);
  assert.match(tool.box.textContent, /preserved output/);
  app.endGroup();
  assert.ok(app.log.contains(tool.box));
  assert.equal(cards(app.log).length, 0);
});

test("thought and tool form one counted card and retain their nodes", () => {
  const app = setup();
  app.traceThought();
  app.traceEndThought();
  const work = app.view.group;
  const thought = thoughts(work)[0];
  const tool = addTracedTool(app);
  app.traceUpdate(work);
  const card = cards(app.log)[0];
  assert.equal(cards(app.log).length, 1);
  assert.ok(card.contains(work));
  assert.equal(thoughts(work)[0], thought);
  assert.equal(tools(work)[0], tool.box);
  assert.match(summary(card), /Thinking\s+1/);
  assert.match(summary(card), /Tools\s+1/);
  app.endGroup();
  assert.ok(app.log.contains(thought));
  assert.ok(app.log.contains(tool.box));
});

test("rollback removes only this call's thought and downgrades the card", () => {
  const app = setup();
  const tool = addTracedTool(app);
  const work = app.view.group;
  app.view.callNodes = new Set(); // a new model call starts after the earlier tool
  app.traceThought("rollback private text");
  const thought = thoughts(work)[0];
  assert.ok(thought);
  assert.ok(app.view.callNodes.has(thought), "thought belongs to the current call");
  assert.equal(cards(app.log).length, 1);
  app.rollbackCall();
  assert.equal(thought.parentNode, null);
  assert.equal(thoughts(work).length, 0);
  assert.equal(cards(app.log).length, 0);
  assert.ok(app.log.contains(work));
  assert.equal(tools(work)[0], tool.box);
  assert.equal(app.view.callNodes.size, 0);
  assert.ok(!snapshot(app.log).includes("rollback private text"));
  app.endGroup();
});

test("multiple tools are counted separately", () => {
  const app = setup();
  const first = addTracedTool(app, "printf first");
  const second = addTracedTool(app, "printf second");
  const work = app.view.group;
  app.traceUpdate(work);
  assert.equal(tools(work).length, 2);
  assert.equal(tools(work)[0], first.box);
  assert.equal(tools(work)[1], second.box);
  assert.equal(cards(app.log).length, 1);
  assert.match(summary(cards(app.log)[0]), /Tools\s+2/);
});

test("rollback also updates a group that has already ended", () => {
  const app = setup();
  const tool = addTracedTool(app);
  const work = app.view.group;
  app.view.callNodes = new Set();
  app.traceThought("discard me");
  const thought = thoughts(work)[0];
  assert.ok(app.view.callNodes.has(thought));
  assert.equal(cards(app.log).length, 1);
  app.endGroup();
  assert.equal(app.view.group, null);
  app.rollbackCall();
  assert.equal(cards(app.log).length, 0);
  assert.equal(thought.parentNode, null);
  assert.ok(app.log.contains(tool.box));
  assert.ok(app.log.contains(work));
});


test("identified thoughts deduplicate and complete without exposing content", () => {
  const app = setup();
  app.traceThought({ thought_id: "a", started_at_ms: 1000 });
  app.traceEndThought();
  app.traceThought({ thought_id: "a", ended_at_ms: 3000, thought_done: true, delta: "secret" });
  app.traceThought({ thought_id: "b", started_at_ms: 2500, ended_at_ms: 5000, thought_done: true, delta: "hidden" });
  assert.equal(thoughts(app.view.group).length, 2);
  assert.doesNotMatch(summary(cards(app.log)[0]), /observed/);
  app.endGroup();
  assert.match(summary(cards(app.log)[0]), /4s/);
  assert.match(snapshot(app.log), /secret/);
});

test("elapsed is hidden for incomplete timestamps and uses span rather than summed durations", () => {
  const app = setup();
  app.traceThought({ started_at_ms: 1000, ended_at_ms: 3000 });
  const tool = addTracedTool(app);
  app.endTool(tool, { tool_state: "success", duration_ms: 2000, started_at_ms: 2000, ended_at_ms: 4000 });
  assert.doesNotMatch(summary(cards(app.log)[0]), /3s/);
  app.endGroup();
  assert.match(summary(cards(app.log)[0]), /observed.*3s/);
  const other = setup();
  other.traceThought({ thought_id: "missing", started_at_ms: 1000 });
  const t = addTracedTool(other);
  other.endTool(t, { tool_state: "success", started_at_ms: 1000, ended_at_ms: 5000 });
  other.endGroup();
  assert.doesNotMatch(summary(cards(other.log)[0]), /4s/);
});

test("explicit tool state wins over ambiguous legacy result and unknown duration stays hidden", () => {
  const app = setup();
  const tool = addTracedTool(app);
  app.endTool(tool, { tool_state: "unknown", ok: false, status: "error" });
  assert.equal(tool.box.classList.contains("failed"), false);
  assert.equal(tool.status.textContent, "unknown · error");
  app.endTool(tool, { tool_state: "failed", duration_ms: 2000 });
  assert.equal(tool.box.classList.contains("failed"), true);
  assert.equal(tool.status.textContent, "failed · 2s");
});


test("explicit running state stays active without inventing output", () => {
  const app = setup();
  const tool = addTracedTool(app);
  app.endTool(tool, { tool_state: "running", duration_ms: 1000 });
  assert.equal(tool.box.classList.contains("running"), true);
  assert.equal(tool.output.textContent, "");
  assert.equal(tool.status.textContent, "running · 1s");
});

test("blank identified completion cannot create a thought row", () => {
  const app = setup();
  app.traceThought({ thought_id: "empty", thought_done: true, delta: " \n" });
  assert.equal(thoughts(app.log).length, 0);
  app.traceThought({ thought_id: "seen", delta: "private" });
  app.traceThought({ thought_id: "seen", thought_done: true, ended_at_ms: 10 });
  assert.equal(thoughts(app.log).length, 1);
  assert.equal(thoughts(app.log)[0].ended_at_ms, 10);
  assert.match(snapshot(app.log), /private/);
});

test("tool status keeps exit detail and identifies the duration clock", () => {
  const app = setup();
  const tool = addTracedTool(app);
  app.endTool(tool, { tool_state: "failed", status: "exit 42", started_at_ms: 1000, ended_at_ms: 3000 });
  assert.equal(tool.status.textContent, "failed · exit 42 · 2s");
  assert.match(tool.status.title, /server wall-clock/);
  app.endTool(tool, { tool_state: "failed", status: "exit 42", duration_ms: 900 });
  assert.match(tool.status.title, /supplied by the server/);
});

test("snapshot metadata deduplicates a thought and remains eligible for rollback", () => {
  const app = setup();
  app.traceThought({ thought_id: "snapshot", started_at_ms: 1, snapshot: true });
  app.traceThought({ thought_id: "snapshot", delta: "private", ended_at_ms: 10, thought_done: true });
  assert.equal(thoughts(app.log).length, 1);
  assert.match(snapshot(app.log), /private/);
  app.rollbackCall();
  assert.equal(thoughts(app.log).length, 0);
});


test("empty cancellation preserves output and suppresses misleading not-run detail", () => {
  const app = setup();
  const tool = addTracedTool(app);
  tool.output.textContent = "already received";
  app.endTool(tool, { tool_state: "cancelled", status: "not run", output: "" });
  assert.equal(tool.output.textContent, "already received");
  assert.equal(tool.status.textContent, "cancelled");
  assert.equal(tool.box.classList.contains("stopped"), true);
  const empty = addTracedTool(app);
  app.endTool(empty, { tool_state: "timed_out", status: "not run", output: "" });
  assert.equal(empty.output.textContent, "(no output)");
  assert.equal(empty.status.textContent, "timed_out");
  const running = addTracedTool(app);
  app.endTool(running, { tool_state: "running", status: "not run", output: "" });
  assert.equal(running.status.textContent, "running · not run");
  assert.equal(running.output.textContent, "");
});

test("structured summary tracks live, semantic counts, elapsed and repeated updates", () => {
  const app = setup();
  app.traceThought({ thought_id: "one", delta: "PRIVATE_SUMMARY", started_at_ms: 1000, ended_at_ms: 2000, thought_done: true });
  const failed = addTracedTool(app, "exit 17");
  app.endTool(failed, { tool_state: "failed", status: "exit 17", started_at_ms: 2000, ended_at_ms: 3000 });
  const stopped = addTracedTool(app, "sleep 1");
  app.endTool(stopped, { tool_state: "timed_out", status: "exit 124", started_at_ms: 3000, ended_at_ms: 5000 });
  const work = app.view.group, card = cards(app.log)[0], header = card.firstChild;
  assert.equal(header.querySelectorAll(".trace-live-dot").length, 1);
  const liveLabel = header.querySelector(".trace-live-label");
  assert.ok(liveLabel, "live summary has an accessible running state");
  assert.equal(liveLabel.getAttribute("aria-label"), "Running");
  assert.match(header.querySelector(".trace-counts").textContent, /Thinking 1.*Tools 2/);
  assert.match(header.querySelector(".trace-failed").textContent, /1 failed/);
  assert.match(header.querySelector(".trace-stopped").textContent, /1 stopped/);
  assert.equal(header.querySelector(".trace-elapsed"), null);
  for (let i = 0; i < 3; i++) app.traceUpdate(work);
  assert.equal(cards(app.log)[0], card);
  assert.equal(header.querySelectorAll(".trace-counts").length, 1);
  assert.equal(header.querySelectorAll(".trace-failed").length, 1);
  assert.equal(header.querySelectorAll(".trace-stopped").length, 1);
  app.endGroup();
  assert.equal(header.querySelector(".trace-live-dot"), null);
  assert.equal(header.querySelector(".trace-live-label"), null, "ended summary has no running state");
  assert.match(header.querySelector(".trace-elapsed").textContent, /4s/);
  assert.match(snapshot(app.log), /PRIVATE_SUMMARY/);
});

test("thought chrome handles dynamic completion, zero and invalid durations without leaking bodies", () => {
  const app = setup();
  app.traceThought({ thought_id: "dynamic", delta: "SECRET_FIRST", started_at_ms: 1000 });
  const row = thoughts(app.log)[0];
  assert.ok(row.querySelector(".trace-thought-icon"));
  assert.equal(row.querySelector(".trace-thought-label").textContent, "Thinking");
  assert.match(row.querySelector(".trace-thought-state").textContent, /running/);
  assert.equal(row.querySelector(".trace-thought-duration"), null);
  app.traceThought({ thought_id: "dynamic", delta: "SECRET_SECOND", ended_at_ms: 3500, thought_done: true });
  assert.equal(thoughts(app.log)[0], row);
  assert.match(row.querySelector(".trace-thought-state").textContent, /completed/);
  assert.match(row.querySelector(".trace-thought-duration").textContent, /3s/);
  assert.match(row.querySelector(".trace-thought-duration").title, /wall-clock/);
  app.traceThought({ thought_id: "dynamic", delta: "SECRET_THIRD", ended_at_ms: 4000, thought_done: true });
  assert.equal(row.querySelectorAll(".trace-thought-duration").length, 1);
  assert.match(row.querySelector(".trace-thought-duration").textContent, /3s/);
  app.traceThought({ thought_id: "zero", delta: "SECRET_ZERO", started_at_ms: 0, ended_at_ms: 0, thought_done: true });
  assert.match(thoughts(app.log)[1].querySelector(".trace-thought-duration").textContent, /0s/);
  for (const [id, start, end] of [["reverse", 20, 10], ["negative", -1, 10], ["nan", NaN, 10], ["string", "0", 10], ["missing", 0, undefined]]) {
    app.traceThought({ thought_id: id, delta: "SECRET_INVALID", started_at_ms: start, ended_at_ms: end, thought_done: true });
    assert.equal(thoughts(app.log).at(-1).querySelector(".trace-thought-duration"), null, id);
  }
  assert.match(snapshot(app.log), /SECRET_/);
});

test("tool trace states expose status and retain meaningful exit detail", () => {
  const app = setup();
  for (const [state, status, expected] of [
    ["running", "", /running/], ["success", "exit 0", /^success · 1s$/],
    ["success", "exit 2", /success · exit 2/], ["failed", "exit 17", /failed · exit 17/],
    ["cancelled", "exit 130", /cancelled · exit 130/], ["timed_out", "exit 124", /timed_out · exit 124/],
    ["unknown", "no result", /unknown · no result/],
  ]) {
    const tool = addTracedTool(app);
    assert.equal(tool.box.dataset.traceState, "running");
    app.endTool(tool, { tool_state: state, status, duration_ms: 1000 });
    assert.equal(tool.box.dataset.traceState, state);
    assert.match(tool.status.textContent, expected, state);
  }
});

test("closing a reasoning segment completes every unfinished identified and legacy thought", () => {
  const app = setup();
  app.traceThought({ delta: "private legacy" });
  app.traceThought({ thought_id: "first", delta: "private first" });
  app.traceThought({ thought_id: "second", delta: "private second" });
  const rows = thoughts(app.log);
  assert.equal(rows.length, 3);
  for (const row of rows) assert.equal(row.dataset.traceState, "running");
  app.traceEndThought();
  for (const row of rows) {
    assert.equal(row.dataset.traceState, "completed");
    assert.match(row.querySelector(".trace-thought-state").textContent, /completed/);
    assert.doesNotMatch(row.querySelector(".trace-thought-state").textContent, /running/);
  }
  app.traceThought({ thought_id: "last", delta: "private last" });
  const last = thoughts(app.log).at(-1);
  assert.equal(last.dataset.traceState, "running");
  app.endGroup();
  assert.equal(last.dataset.traceState, "completed");
  assert.doesNotMatch(last.querySelector(".trace-thought-state").textContent, /running/);
});

test("legacy success is inferred only for a confirmed bash exit zero", () => {
  const app = setup();
  for (const [name, status, expected] of [
    ["read_file", "done", "unknown"],
    ["read_file", "exit 0", "unknown"],
    ["bash", "done", "unknown"],
    ["bash", "exit 0", "success"],
  ]) {
    const tool = app.addTool(name, name === "bash" ? { command: "true" } : { path: "file.txt" });
    app.traceTool(tool);
    app.endTool(tool, { ok: true, status });
    assert.equal(tool.box.dataset.traceState, expected, `${name}: ${status}`);
    assert.equal(tool.box.classList.contains("failed"), false);
    if (expected === "unknown") assert.doesNotMatch(tool.status.textContent, /success/);
    else assert.match(tool.status.textContent, /^success/);
  }
});

test("unfinished legacy history reports running without a misleading no-result status", () => {
  const app = setup();
  for (const status of ["no result", "not run", "fetching"]) {
    const tool = app.addTool("read_file", { path: "file.txt" });
    app.endTool(tool, { done: false, status });
    assert.equal(tool.box.dataset.traceState, "running");
    assert.equal(tool.status.textContent, status === "fetching" ? "running · fetching" : "running");
    assert.equal(tool.status.dataset.traceStateLabel, "true");
  }
});

const TraceDisclosure = require(path.join(__dirname, "../src/web/trace-disclosure.js"));
test("TraceDisclosure resolves density without changing trace data", () => {
  assert.deepEqual([...TraceDisclosure.MODES].sort(), ["auto", "collapsed-completed", "expanded"]);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "auto", live: false, defaultOpen: true }), true);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "auto", live: false, defaultOpen: false }), false);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "expanded", live: true, defaultOpen: false }), true);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "collapsed-completed", live: false, defaultOpen: true }), false);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "collapsed-completed", live: true, defaultOpen: false }), false);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "collapsed-completed", live: false, manualOpen: true, defaultOpen: false }), true);
  assert.equal(TraceDisclosure.resolveDisclosure({ mode: "expanded", live: false, manualOpen: false, defaultOpen: true }), false);
});


test("judge rows stay with their turn, deduplicate, and disclose probability", () => {
  const app = setup();
  app.view.traceTurnId = "t1";
  app.traceJudge({judge_id:"j1", turn_id:"t1", decision:"completion", backend:"jev:model",
    mode:"shadow", applied:false, probability:{done:0.91}, verdict:{done:"yes"}});
  app.traceJudge({judge_id:"j1", turn_id:"t1", decision:"completion"});
  assert.equal(cards(app.log).length, 1);
  const first = app.log.querySelector(".trace-judge");
  assert.equal(app.log.querySelectorAll(".trace-judge").length, 1);
  assert.match(first.querySelector("summary").textContent, /completion.*jev:model.*yes.*shadow.*false/);
  assert.match(first.querySelector(".trace-judge-content").textContent, /0\.91.*yes/);
  assert.equal(first.querySelector("details").open, false);
  first.querySelector("details").open = true;
  app.endGroup();
  app.view.traceTurnId = "t2";
  app.view.traceTurnGroup = null;
  app.traceJudge({judge_id:"j2", turn_id:"t2", decision:"continue", backend:"jev:model", mode:"active", applied:true,
    calls:[{call_id:"c",probability:0.2,verdict:"no"}]});
  app.traceJudge({judge_id:"j3", turn_id:"t1", decision:"late", backend:"jev:model", mode:"shadow", applied:false});
  assert.equal(cards(app.log).length, 2);
  assert.equal(cards(app.log)[0].querySelectorAll(".trace-judge").length, 2);
  assert.equal(cards(app.log)[1].querySelectorAll(".trace-judge").length, 1);
  assert.equal(first.querySelector("details").open, true);
  assert.match(cards(app.log)[1].textContent, /0\.2.*no/);
});


test("rollback keeps judge decisions even if the current thought is removed", () => {
  const app = setup();
  app.view.traceTurnId = "t1";
  app.traceThought({thought_id:"th", delta:"thinking"});
  app.traceJudge({judge_id:"j1",turn_id:"t1",decision:"completion",backend:"jev:model",mode:"shadow",applied:false});
  app.rollbackCall();
  assert.equal(app.log.querySelectorAll(".trace-judge").length, 1);
  assert.equal(cards(app.log).length, 1);
});


test("rollback clears every removed group reference before retry and late decisions", () => {
  const app = setup();
  app.view.traceTurnId = "t1";
  app.traceThought({thought_id:"th", delta:"thinking"});
  const removed = app.view.traceTurnGroup;
  app.view.judgeTurnGroups = new Map([["t1", removed], ["alias", removed]]);
  app.rollbackCall();
  assert.equal(app.view.traceTurnGroup, null);
  assert.equal(app.view.judgeTurnGroups.size, 0);
  app.traceJudge({judge_id:"j1", turn_id:"t1", decision:"test-log", backend:"rules", mode:"shadow", applied:false, outcome:"would-fold"});
  app.traceJudge({judge_id:"j1", turn_id:"t1", outcome:"would-fold"});
  assert.equal(app.log.querySelectorAll(".trace-judge").length, 1);
  assert.match(app.log.textContent, /outcome: would-fold/);
  assert.notEqual(app.view.traceTurnGroup, removed);
});

test("unknown late judge waits for its turn instead of joining the current turn", () => {
  const app = setup();
  app.view.traceTurnId = null;
  app.traceJudge({judge_id:"late", turn_id:"old", decision:"completion", backend:"jev:model", mode:"shadow", applied:false, probability:0.9, verdict:"yes"});
  assert.equal(cards(app.log).length, 0);
  assert.equal(app.view.pendingJudges.get("old").length, 1);
  app.view.traceTurnId = "current";
  app.traceJudge({judge_id:"now", turn_id:"current", decision:"continue"});
  assert.equal(cards(app.log).length, 1);
  assert.doesNotMatch(cards(app.log)[0].textContent, /completion/);
  app.endGroup();
  app.view.traceTurnId = "old";
  app.view.traceTurnGroup = null;
  app.flushPendingJudges("old");
  assert.equal(cards(app.log).length, 2);
  assert.match(cards(app.log)[1].textContent, /completion.*jev:model.*yes.*shadow.*false/);
  app.traceJudge({judge_id:"late", turn_id:"old", decision:"completion"});
  assert.equal(app.log.querySelectorAll(".trace-judge").length, 2);
});


test("turn identity binds a live echo without adopting an unknown late judge", () => {
  const app = setup();
  const first = app.add(app.el("div", "you"));
  app.view.turnNumbers = new Map([[0, first]]);
  app.view.traceTurnNumber = 0;
  app.view.traceTurnId = null;
  app.traceJudge({judge_id:"old", turn_id:"old-turn", decision:"old"});
  app.bindTurnIdentity(0, "actual-turn");
  app.traceJudge({judge_id:"now", turn_id:"actual-turn", decision:"current"});
  assert.equal(app.view.traceTurnId, "actual-turn");
  assert.equal(app.view.pendingJudges.get("old-turn").length, 1);
  assert.match(cards(app.log)[0].textContent, /current/);
  assert.doesNotMatch(cards(app.log)[0].textContent, /old/);
  app.endGroup();
  const older = app.add(app.el("div", "you"));
  app.view.turnNumbers.set(1, older);
  app.bindTurnIdentity(1, "old-turn");
  assert.match(app.view.judgeTurnGroups.get("old-turn").textContent, /old/);
  assert.equal(app.view.traceTurnId, "actual-turn");
});


test("judge without a turn is shown separately rather than guessed", () => {
  const app = setup();
  app.view.traceTurnId = "current";
  app.traceJudge({judge_id:"current-judge", turn_id:"current", decision:"current"});
  app.traceJudge({judge_id:"unknown", decision:"legacy", backend:"rules", mode:"shadow", applied:false});
  assert.equal(cards(app.log).length, 2);
  assert.doesNotMatch(cards(app.log)[0].textContent, /legacy/);
  assert.match(cards(app.log)[1].textContent, /legacy.*rules.*shadow.*false/);
  assert.match(app.log.textContent, /unknown turn/);
});
