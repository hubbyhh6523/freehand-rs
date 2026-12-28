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
  const names = ["duration", "group", "traceId", "traceTime", "traceMetadata", "traceThought", "traceEndThought", "traceTool", "traceUpdate", "endGroup", "step", "toolDescription", "addTool", "endTool", "rollbackCall"];
  vm.runInContext(names.map(extract).join("\n\n"), context, { filename: "app.js" });
  return { ...context, view, log };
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
  assert.doesNotMatch(snapshot(app.log), /secret/);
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
  assert.doesNotMatch(snapshot(app.log), /private/);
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
  assert.doesNotMatch(snapshot(app.log), /private/);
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
