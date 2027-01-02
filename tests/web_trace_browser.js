#!/usr/bin/env node
"use strict";

// Run with: node tests/web_trace_browser.js
// A static file:// fixture exercises the real app functions, CSS, and i18n in Chromium.
// No server, npm dependencies, application changes, or persistent profile are needed.
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawn } = require("node:child_process");

const root = path.resolve(__dirname, "..");
const source = fs.readFileSync(path.join(root, "src/web/app.js"), "utf8");
const css = fs.readFileSync(path.join(root, "src/web/app.css"), "utf8");
const i18n = fs.readFileSync(path.join(root, "src/web/i18n.js"), "utf8");
const indexHtml = fs.readFileSync(path.join(root, "src/web/index.html"), "utf8");
const traceView = fs.readFileSync(path.join(root, "src/web/trace-view.js"), "utf8");
const sessionLifecycle = fs.readFileSync(path.join(root, "src/web/session-lifecycle.js"), "utf8");
const sessionEventGate = fs.readFileSync(path.join(root, "src/web/session-event-gate.js"), "utf8");
const backgroundJobs = fs.readFileSync(path.join(root, "src/web/background-jobs.js"), "utf8");
const traceDisclosure = fs.readFileSync(path.join(root, "src/web/trace-disclosure.js"), "utf8");
const sessionStatusView = fs.readFileSync(path.join(root, "src/web/session-status-view.js"), "utf8");
function extract(name) {
  // These top-level declarations end with a closing brace in column one.
  const match = source.match(new RegExp(`^(?:async )?function ${name}\\([^\\n]*\\) \\{[^\\n]*\\}[ \\t]*$`, "m"))
    || source.match(new RegExp(`^(?:async )?function ${name}\\([^\\n]*\\) \\{[\\s\\S]*?^\\}`, "m"));
  if (!match) throw new Error(`Missing function ${name} in src/web/app.js`);
  return match[0];
}
const names = ["planCounts", "normalizePlan", "canonicalPlan", "samePlan", "planProgress", "planCardNode", "renderPlanCard", "requestPlanSnapshot", "resetPlanState", "applyPlanSnapshot", "resetJobs", "applyJobsSnapshot", "applyJobsDelta", "renderJobs", "stopListening", "openSession", "add", "closeBlocks", "group", "traceId", "traceTime", "traceMetadata", "traceThought", "traceJudge", "bindTurnIdentity", "flushPendingJudges", "traceEndThought", "traceTool", "traceUpdate",
  "closeMenus", "sameMenu", "toggleMenuClosed", "leaveMenu", "watchMenu", "growFrom", "popMenu", "sessionMenu", "endGroup", "step", "toolDescription", "addTool", "endTool", "activeTool", "rollbackCall", "show", "showEvent", "replay", "olderFragment", "drawHistory", "drawOpening", "streamBootChanged", "drawUsage", "drawSessionElapsed", "clockTime", "drawStatusSummary", "applyTheme", "showMatch"];
const planConstants = source.match(/^const PLAN_STATUSES = .*;$/m)[0] + "\n" + source.match(/^const PLAN_ID = .*;$/m)[0];
const contextConstants = source.match(/^const KINDS = [\s\S]*?;$/m)?.[0];
const contextDrawer = source.match(/^const showContext = guard\(async \(\) => \{[\s\S]*?^\}\);/m)?.[0];
if (!contextConstants || !contextDrawer) throw new Error("Missing context drawer in src/web/app.js");
const app = planConstants + "\n" + names.map(extract).join("\n\n") + "\n" + contextConstants + "\n" + contextDrawer;
const moreHandler = source.match(/\$\("more"\)\.addEventListener\("click", \(\) => \{[\s\S]*?^\}\);/m)?.[0];
if (!moreHandler) throw new Error("Missing session menu click handler");
const indexFixture = `const actualIndex = ${JSON.stringify(indexHtml)};`;
const densityMarkup = indexHtml.match(/<div id="trace-density"[\s\S]*?<\/div>/)?.[0] || "";

// All UI not under test is stubbed; the DOM, events, fragment, selectors, disclosure
// behavior, and layout are Chromium's. Text pacing/Markdown are synchronous stubs.
const harness = String.raw`
const log = document.getElementById("log");
const $ = id => document.getElementById(id);
globalThis.traceDisclosure = TraceDisclosure.create(log);
let view;
const finder = { ranges: [], at: -1 };
const lifecycle = FreehandSessionLifecycle.create();
let changedTimer, drawerRequest = 0, drawnDrawer;
const openDrawer = (kind, title, buttons, content) => { drawnDrawer = {kind, title, buttons, content}; };
const plural = (n, word) => n + ' ' + word + (n === 1 ? '' : 's');
const toast = () => {}, copy = () => {};
const dialog = document.createElement('dialog');
const notice = () => {}, scheduleAssetTicket = () => {}, closeDrawer = () => {}, keepDraft = () => {}, bringDraft = () => {};
const markSeen = () => {}, keep = () => {}, loadCommands = () => {}, drawSessions = () => {}, refreshChanged = () => {};
const loadOverview = async () => {};
const guard = fn => (...args) => Promise.resolve(fn(...args)).catch(error => recordDiag('error', error.message));
const authURL = url => url;
// srcdoc has an opaque origin; navigation chrome is not under test here.
const history = { pushState() {} };
let apiHandler;
const api = url => apiHandler ? apiHandler(url) : Promise.reject(new Error('Unexpected fixture API request: ' + url));
class EventSource {
  static CLOSED = 2;
  static instances = [];
  constructor(url) { this.url = url; this.closed = 0; this.readyState = 1; EventSource.instances.push(this); }
  close() { this.closed++; this.readyState = EventSource.CLOSED; }
  emit(event) { this.onmessage?.({data: JSON.stringify(event)}); }
}
const announcements = [], diagnostics = [];

const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text !== undefined) n.textContent = text; return n; };
const duration = TraceView.duration;
const tokens = n => Number(n).toLocaleString();
const cap = s => s.charAt(0).toUpperCase() + s.slice(1);
const icon = () => document.createElementNS("http://www.w3.org/2000/svg", "svg");
const nearBottom = () => true, toBottom = () => {}, syncLatest = () => {};
const unreadRow = () => false;
const atWork = state => Boolean(state && (state.busy || state.elsewhere));
const at = path => '/api/sessions/' + view.session + '/' + path;
const CALL_THROUGH = new Set(["reasoning", "text", "tool_start", "assistant", "context_edit", "turn_end", "interrupt", "retry_end", "transport_fallback"]);
const FOLDS_LIVE = new Set(["model_call", "tool_start", "tool_end", "context_edit"]);
const drawRetry = () => {}, ensureLive = () => {}, foldLive = () => {}, foldTurn = () => {}, working = () => {}, refreshChangedSoon = () => {}, freshly = () => {};
const renderMarkdown = (node, text) => { node.textContent = text; };
const fillSay = (node, text) => { node.textContent = text; };
const sayNode = (text, cls = "say") => { const n = el("div", cls, text); n.dataset.raw = text; return n; };
const paced = (node, draw, end) => ({ node, draw, end, raw: "" });
const feed = (p, text) => { p.raw += text; p.node.dataset.raw = p.raw; p.draw(p.raw); };
const closePaced = p => { p.node.dataset.raw = p.raw; p.end(); };
const retryState = ev => { view.retry = ev; };
const setState = state => { view.state = state; };
const removeWaiting = () => {}, setChanges = () => {}, syncOutbox = () => {}, announce = text => announcements.push(text), ended = () => {}, recordDiag = (...args) => diagnostics.push(args);
const settle = f => f(), userNode = ev => el("div", "you", ev.text), clipTitle = text => text;
const backlog = { at: -1 };
const setWorking = () => {}, findAgain = () => {}, welcome = () => el("div", "welcome");
function reset() {
  lifecycle.invalidate(); lifecycle.disconnect();
  resetJobs();
  apiHandler = null; drawnDrawer = null; drawerRequest = 0; announcements.length = diagnostics.length = EventSource.instances.length = 0;
  document.querySelectorAll(".pop").forEach(p => { p._cleanup?.(); p.remove(); });
  log.replaceChildren();
  globalThis.traceDisclosure?.reset();
  view = { replaying: false, replayRoot: null, group: null, text: null, tool: null,
    traceThoughtOpen: false, traceWhitespace: "", callNodes: new Set(), paced: new Set(),
    plan: null, planTouched: false, planRevision: 0, planBoot: null, planHealAt: 0,
    lastSeq: null, userMessages: new Set(), sent: [], waiting: [], state: null, retry: null, clock: 0 };
}
function check(value, message) { if (!value) throw new Error(message); }
function eq(actual, expected, message) { if (actual !== expected) throw new Error(message + ': expected ' + JSON.stringify(expected) + ', got ' + JSON.stringify(actual)); }
function count(root, selector, n) { eq(root.querySelectorAll(selector).length, n, selector + ' count'); }
function summary(card, value) { eq(card.querySelector(':scope > summary').textContent, value, 'card summary'); }
function start(command = 'echo ok', extra = {}) { show({ type: 'tool_start', name: 'bash', args: { command, ...extra } }); }
function end(extra = {}) { show({ type: 'tool_end', ok: true, status: 'done', output: 'tool output', ...extra }); }
const results = [], cases = [];
function test(name, fn) { cases.push({name, fn}); }
// i18n observes mutations and schedules its update on the next animation frame.
const translationSettled = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
async function pressKey(key) {
  parent.document.body.dataset.keyRequest = key;
  const deadline = Date.now() + 3000;
  while (parent.document.body.dataset.keyRequest) {
    if (Date.now() > deadline) throw new Error('Timed out sending '+key);
    await new Promise(resolve => setTimeout(resolve, 10));
  }
  await new Promise(resolve => requestAnimationFrame(resolve));
}
function shown(node) { return getComputedStyle(node).display !== 'none'; }
function contrast(foreground, background) {
  const rgb = value => {
    const values = value.match(/[\d.]+/g).map(Number);
    check(values.length >= 3 && (values.length < 4 || values[3] === 1), 'expected opaque color: '+value);
    return values.slice(0, 3).map(c => { c /= 255; return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4; });
  };
  const luminance = value => { const [r,g,b] = rgb(value); return .2126*r + .7152*g + .0722*b; };
  const a = luminance(foreground), b = luminance(background);
  return (Math.max(a,b) + .05) / (Math.min(a,b) + .05);
}
`;
const tests = String.raw`
test('usage reports fresh input, output, truncating cache and optional reasoning', () => {
  const s = {freshInput:55, output:13, cacheRead:40, cacheWrite:20, reasoning:3, complete:true};
  eq(TraceView.usageParts(s).join(' · '), '↑ 55 · ↓ 13 · Cache 34% · Reasoning 3', 'reported fields');
  eq(TraceView.usageParts({freshInput:0,output:0,cacheRead:0,cacheWrite:0,complete:true}).join(' · '), '↑ 0 · ↓ 0', 'reported zero preserved, empty cache hidden');
  eq(TraceView.usageParts({output:4,complete:false}).join(' · '), '↓ 4 · partial', 'missing input stays missing');
  eq(TraceView.usageParts({freshInput:1,cacheRead:1,complete:true}).join(' · '), '↑ 1', 'missing write omits rate');
  eq(TraceView.usageParts({complete:false}).length, 0, 'no invented usage');
});

test('TraceView global renders public chrome in the browser', () => {
  for (const name of ['duration','usageParts','summaryModel','renderSummary','renderThought','renderUsage','createCard']) {
    eq(typeof window.TraceView[name], 'function', name+' exported');
  }
  const {card, body} = TraceView.createCard(el);
  const model = TraceView.summaryModel({live:true, items:[
    {kind:'thought', identified:false, startedAtMs:0, endedAtMs:1000},
    {kind:'tool', failed:true, stopped:true, startedAtMs:1000, endedAtMs:2000}
  ]});
  check(model.shouldWrapCard && model.hasObservedThought, 'observed thought and card model');
  eq(model.elapsedMs, null, 'live span hidden');
  TraceView.renderSummary(card.querySelector('summary'), model, el);
  check(card.querySelector('.trace-live-label').getAttribute('aria-label') === 'Running', 'running accessible');
  check(card.querySelector('summary').textContent.includes('Thinking 1 observed · Tools 1 · 1 failed · 1 stopped'), 'summary counts');
  const thought = el('div', 'trace-thought');
  TraceView.renderThought(thought, {done:true, startedAtMs:0, endedAtMs:1000}, el, icon);
  body.append(thought);
  eq(thought.textContent, 'Thinking · completed · 1s', 'thought public chrome');
  const usage = TraceView.renderUsage(TraceView.usageParts({output:4}), el);
  eq(usage.getAttribute('aria-label'), 'Reported turn token usage', 'usage accessible');
  eq(usage.querySelector('.usage-partial').textContent, 'partial', 'partial styled');
  eq(TraceView.renderUsage([], el), undefined, 'no empty row');
});

test('real thought text is collapsed by default and toggles visibly, while empty thoughts stay absent', () => {
  show({type:'reasoning', thought_id:'real-thought', delta:'The model considered this.'});
  const row = log.querySelector('.trace-thought');
  check(row, 'thought row rendered');
  const details = row.querySelector('.trace-thought-details');
  check(details, 'thought正文 uses a disclosure');
  eq(details.open, false, 'thought正文 is collapsed by default');
  const content = row.querySelector('.trace-thought-content');
  eq(content.textContent, 'The model considered this.', 'thought正文 is visible in the DOM');
  details.querySelector('summary').click();
  eq(details.open, true, 'thought正文 expands on click');
  check(row.textContent.includes('The model considered this.'), 'expanded thought正文 is visible');
  details.querySelector('summary').click();
  eq(details.open, false, 'thought正文 collapses on click');
  show({type:'reasoning', thought_id:'empty-thought', thought_done:true, delta:''});
  check(!view.traceThoughtIds.has('empty-thought'), 'empty thought does not fabricate a row');
  eq(log.querySelectorAll('.trace-thought').length, 1, 'empty thought leaves observed rows unchanged');
});

test('real SSE user events keep late judge decisions on their original turn', () => {
  showEvent({type:'user', text:'first request', n:0, turn_id:'turn-one'});
  showEvent({type:'model_call', turn_id:'turn-one'});
  showEvent({type:'user', text:'second request', n:1, turn_id:'turn-two'});
  showEvent({type:'model_call', turn_id:'turn-two'});
  showEvent({type:'judge_decision', judge_id:'late-one', turn_id:'turn-one', decision:'completion',
    backend:'judge:first', mode:'shadow', applied:false, verdict:{done:'yes'}});
  showEvent({type:'judge_decision', judge_id:'late-two', turn_id:'turn-two', decision:'continue',
    backend:'judge:second', mode:'active', applied:true, verdict:{done:'no'}});
  const users = log.querySelectorAll('.you');
  eq(users.length, 2, 'both SSE user events rendered');
  const cards = log.querySelectorAll('.trace-card');
  eq(cards.length, 2, 'two user turns have separate trace cards');
  count(cards[0], '.trace-judge', 1);
  count(cards[1], '.trace-judge', 1);
  check(cards[0].textContent.includes('late-one') || cards[0].textContent.includes('judge:first'), 'late first judge is on first turn');
  check(!cards[0].textContent.includes('judge:second'), 'second judge is not on first turn');
  check(cards[1].textContent.includes('judge:second'), 'second judge is on second turn');
  showEvent({type:'judge_decision', judge_id:'late-one-again', turn_id:'turn-one', decision:'late',
    backend:'judge:first', mode:'shadow', applied:false, verdict:{done:'yes'}});
  count(cards[0], '.trace-judge', 2);
  count(cards[1], '.trace-judge', 1);
});

test('judge decisions replay and resume on the correct trace card', () => {
  const one = {type:'judge_decision',judge_id:'j1',turn_id:'t1',decision:'completion',backend:'jev:model',
    mode:'shadow',applied:false,probability:{done:0.91},verdict:{done:'yes'}};
  const two = {type:'judge_decision',judge_id:'j2',turn_id:'t2',decision:'continue',backend:'jev:model',
    mode:'active',applied:true,calls:[{call_id:'c1',probability:0.2,verdict:'no'}]};
  const history = [{type:'user',text:'one',n:0,turn_id:'t1'},one,{type:'assistant',text:'first'},
    {type:'user',text:'two',n:1,turn_id:'t2'},two];
  drawOpening({history,state:{busy:true}});
  count(log,'.trace-card',2); count(log,'.trace-judge',2);
  const cards = log.querySelectorAll('.trace-card');
  check(cards[0].textContent.includes('0.91') && cards[0].textContent.includes('shadow'), 'first turn metadata');
  check(cards[1].textContent.includes('0.2') && cards[1].textContent.includes('active'), 'second turn metadata');
  const detail = cards[0].querySelector('.trace-judge-details');
  eq(detail.open,false,'probability initially collapsed'); detail.open = true;
  show(one); count(log,'.trace-judge',2);
  show({...one,judge_id:'j3',decision:'late'});
  count(cards[0],'.trace-judge',2); count(cards[1],'.trace-judge',1);
  eq(detail.open,true,'dedupe and updates preserve disclosure');
});

test('historical, snapshot and duplicate live usage share one row', () => {
  const s = {turn_id:'same',usage_complete:true,usage:{fresh_input:8,output:4,cache_read:2,cache_write:0,reasoning:1}};
  drawOpening({history:[{type:'assistant',text:'Answer',turn_summary:s}],
    state:{busy:false},session_elapsed:{duration_ms:61000,complete:true}});
  count(log,'.turn-usage',1);
  eq(log.querySelector('.turn-usage').previousElementSibling.textContent,'Answer','usage follows answer');
  show({type:'assistant',text:'duplicate event',turn_summary:s});
  count(log,'.turn-usage',1);
  eq(document.getElementById('session-elapsed').textContent,'1m 1s','snapshot duration');
  drawOpening({history:[{type:'assistant',text:'Old'}],state:{busy:false}});
  count(log,'.turn-usage',0);
  check(document.getElementById('session-elapsed').hidden,'old history does not invent duration');
});

test('a new live turn marks recorded elapsed time partial until its summary', () => {
  drawOpening({history:[],state:{busy:false},session_elapsed:{duration_ms:3000,complete:true}});
  show({type:'user',text:'next',n:1});
  eq(document.getElementById('session-elapsed').textContent,'3s partial','active turn is not yet recorded');
  show({type:'turn_end',status:'replied',session_elapsed:{duration_ms:5000,complete:true}});
  eq(document.getElementById('session-elapsed').textContent,'5s','completion restores full sum');
});

test('title capsule and large usage wrap within a 320px viewport', () => {
  const title = document.getElementById('title');
  title.textContent = 'A very long unbroken title '.repeat(40);
  drawSessionElapsed({duration_ms:12345678,complete:false});
  drawUsage({turn_id:'big',usage_complete:false,usage:{fresh_input:999999999999,output:999999999999,
    cache_read:999999999999,cache_write:1,reasoning:999999999999}});
  const frame=document.documentElement.getBoundingClientRect();
  for (const selector of ['#head','.title-capsule','#title','#session-elapsed','.turn-usage']) {
    const node=document.querySelector(selector), r=node.getBoundingClientRect();
    check(r.left >= frame.left-1 && r.right <= frame.right+1, selector+' fits '+r.left+'..'+r.right);
  }
  check(document.documentElement.scrollWidth <= 321,'no horizontal overflow');
  check(document.getElementById('session-elapsed').textContent.includes('partial'),'partial caption');
  title.contentEditable = 'true';
  title.focus();
  eq(document.activeElement, title, 'editable title receives focus');
  for (const selector of ['#head','.title-capsule','#title','#session-elapsed']) {
    const r = document.querySelector(selector).getBoundingClientRect();
    check(r.left >= frame.left-1 && r.right <= frame.right+1, selector+' fits while editing');
  }
  check(document.documentElement.scrollWidth <= 321, 'editing does not cause horizontal overflow');
  title.contentEditable = 'false';
  title.blur();
});


test('older usage pages merge actual results and deduplicate all page boundaries', () => {
  const event = (id, amount) => ({type:'assistant', text:'answer '+id, turn_summary:{
    turn_id:id, usage_complete:true, usage:{fresh_input:amount, output:amount+1}}});
  drawOpening({history:[event('new',30)], state:{busy:false}});
  const first = olderFragment([event('old',20), event('old',20), event('new',30)]);
  count(first, '.turn-usage', 1);
  eq(first.querySelector('.turn-usage').textContent, '↑ 20↓ 21', 'overlap with current page omitted');
  log.prepend(first);
  const second = olderFragment([event('earliest',10), event('old',20), event('earliest',10)]);
  count(second, '.turn-usage', 1);
  log.prepend(second);
  show(event('earliest',10));
  show(event('old',20));
  show(event('new',30));
  const rows = [...log.querySelectorAll('.turn-usage')];
  eq(rows.length, 3, 'duplicates from both old pages and live stream omitted');
  eq(rows.map(row => row.textContent).join('|'), '↑ 10↓ 11|↑ 20↓ 21|↑ 30↓ 31', 'actual rows preserve all unique usage in page order');
  check(['earliest','old','new'].every(id => view.usageIds.has(id)), 'merged IDs survive offscreen replay');
});

test('older usage works without an initial ID set and does not deduplicate missing IDs', () => {
  check(!view.usageIds, 'fresh view starts without usage IDs');
  const event = (id, amount) => ({type:'assistant',text:'answer',turn_summary:{
    ...(id ? {turn_id:id} : {}), usage_complete:true, usage:{fresh_input:amount}}});
  log.prepend(olderFragment([event('first',1), event(null,2), event(null,3)]));
  log.prepend(olderFragment([event('first',1), event('second',4)]));
  show(event('first',1));
  const rows=[...log.querySelectorAll('.turn-usage')];
  eq(rows.length,4,'ID-less rows are preserved but repeated identified usage is not');
  eq(rows.map(row=>row.textContent).join('|'),'↑ 4|↑ 1|↑ 2|↑ 3','actual merged page content');
  check(view.usageIds.has('first') && view.usageIds.has('second'),'new ID set merged across pages');
});

test('summary exposes live dot and semantic colors in both themes', () => {
  show({type:'reasoning', thought_id:'s', delta:'PRIVATE_COLORS', started_at_ms:0, ended_at_ms:1000, thought_done:true});
  start('false'); end({tool_state:'failed',status:'exit 1',started_at_ms:1000,ended_at_ms:2000});
  start('sleep'); end({tool_state:'timed_out',status:'exit 124',started_at_ms:2000,ended_at_ms:3000});
  const card=log.querySelector('.trace-card'), head=card.querySelector(':scope > summary');
  count(head, '.trace-live-dot', 1); count(head, '.trace-counts', 1);
  eq(head.querySelector('.trace-failed').textContent, ' · 1 failed', 'failed count');
  eq(head.querySelector('.trace-stopped').textContent, ' · 1 stopped', 'stopped count');
  for (const theme of ['light','dark']) {
    applyTheme(theme);
    const probe=document.createElement('span'); head.append(probe);
    probe.style.color='var(--red)'; eq(getComputedStyle(head.querySelector('.trace-failed')).color,getComputedStyle(probe).color, theme+' failure red');
    probe.style.color='var(--amber)'; eq(getComputedStyle(head.querySelector('.trace-stopped')).color,getComputedStyle(probe).color, theme+' stopped amber');
    probe.remove();
  }
  const dot=head.querySelector('.trace-live-dot');
  const reduced=matchMedia('(prefers-reduced-motion: reduce)').matches;
  eq(reduced, parent.location.search === '?motion=reduce', 'requested motion preference is active');
  eq(getComputedStyle(dot).animationName === 'none', reduced, 'live animation respects reduced motion');
  eq(getComputedStyle(head, '::after').transitionDuration === '0s', reduced, 'chevron transition respects reduced motion');
  endGroup();
  count(head, '.trace-live-dot', 0);
  check(head.querySelector('.trace-elapsed').textContent.includes('3s'), 'completed elapsed span');
  check(log.textContent.includes('PRIVATE_COLORS'), 'thought body is present in DOM');
  check([...log.querySelectorAll('.trace-thought-details')].every(details => !details.open), 'thought body starts collapsed');
});

test('empty title capsule, partial badge and rename focus remain usable at 320px', () => {
  const title=$('title'), capsule=document.querySelector('.title-capsule'), elapsed=$('session-elapsed');
  title.textContent=''; drawSessionElapsed(null);
  eq(getComputedStyle(capsule).borderTopColor, 'rgba(0, 0, 0, 0)', 'empty session has no visible capsule border');
  title.textContent='Readable title'; drawSessionElapsed({duration_ms:123456789,complete:false});
  drawUsage({turn_id:'narrow-p1',usage_complete:false,usage:{fresh_input:999999999999,output:999999999999,cache_read:999999999999,cache_write:1,reasoning:999999999999}});
  const usage=log.querySelector('.turn-usage'), badge=usage.querySelector('.usage-partial');
  eq(badge.textContent,'partial','partial remains readable');
  check(usage.getAttribute('aria-label'), 'usage has accessible label');
  check(getComputedStyle(usage).fontVariantNumeric.includes('tabular-nums'), 'usage uses tabular numbers');
  check(getComputedStyle(elapsed).fontVariantNumeric.includes('tabular-nums'), 'elapsed uses tabular numbers');
  check(title.getBoundingClientRect().width >= 45, 'title retains readable width');
  check(getComputedStyle(capsule).borderTopColor !== 'rgba(0, 0, 0, 0)', 'elapsed strengthens capsule border');
  title.contentEditable='true'; title.focus();
  eq(document.activeElement,title,'rename keeps focus');
  check(getComputedStyle(capsule).outlineStyle !== 'none', 'single capsule focus ring');
  eq(getComputedStyle(title).outlineStyle,'none','no second title outline');
  check(document.documentElement.scrollWidth <= 320,'no horizontal overflow when editing');
  title.contentEditable='false'; title.blur();
});

test('dynamic thought and semantic badges translate both ways without translating output', async () => {
  show({type:'reasoning', thought_id:'i18n-p1', delta:'PRIVATE_I18N', started_at_ms:1000});
  const row=log.querySelector('.trace-thought');
  freehandLanguage('zh'); await translationSettled();
  eq(row.querySelector('.trace-thought-label').textContent,'思考','thought label translated');
  eq(row.querySelector('.trace-thought-state').textContent,' · 运行中','running translated');
  start('Thinking'); end({tool_state:'failed',status:'exit 17',output:'Thinking'});
  start('stop'); end({tool_state:'cancelled',status:'exit 130',output:'running'});
  drawUsage({turn_id:'i18n-p1',usage_complete:false,usage:{fresh_input:3,output:1}});
  const header=log.querySelector('.trace-card > summary');
  await translationSettled();
  eq(row.querySelector('.trace-thought-state').textContent,' · 已完成','tool boundary completion translated');
  eq(header.querySelector('.trace-failed').textContent,' · 1 条失败','failure translated');
  eq(header.querySelector('.trace-stopped').textContent,' · 1 条已停止','stopped translated');
  eq(log.querySelector('.usage-partial').textContent,'部分','partial translated');
  show({type:'reasoning',thought_id:'i18n-p1',thought_done:true,ended_at_ms:3000});
  await translationSettled();
  eq(row.querySelector('.trace-thought-state').textContent,' · 已完成','dynamic completion translated');
  check(row.querySelector('.trace-thought-duration').textContent.includes('2s'),'thought duration present');
  eq(row.querySelector('.trace-thought-duration').title,'耗时根据服务器墙钟时间戳估算；时钟变化可能影响结果。','thought duration tooltip translated');
  eq(log.querySelectorAll('.tool-output')[0].textContent,'Thinking','command output not translated');
  eq(log.querySelectorAll('.tool-output')[1].textContent,'running','other command output not translated');
  check(row.querySelector('.trace-thought-content').textContent.includes('PRIVATE_I18N'),'thought content is rendered');
  eq(row.querySelector('.trace-thought-details').open, false, 'thought content starts collapsed');
  freehandLanguage('en');
  eq(row.querySelector('.trace-thought-state').textContent,' · completed','English completion restored');
  eq(header.querySelector('.trace-failed').textContent,' · 1 failed','English failure restored');
  eq(header.querySelector('.trace-stopped').textContent,' · 1 stopped','English stopped restored');
  eq(log.querySelector('.usage-partial').textContent,'partial','English partial restored');
  eq(log.querySelectorAll('.tool-output')[0].textContent,'Thinking','output still unchanged');
});

test('session status, queue, activity and recent context stay honest in the real page', () => {
  view.state = {busy:true, queued_messages:[{id:'q1'},{id:'q2'}], context_snapshot:{tokens:125,window:100,sampled_at:Date.now(),source:'provider_report',precision:'exact',stale:false}};
  view.traceActiveTools = new Set();
  drawStatusSummary();
  const host = $('session-status');
  check(host.textContent.includes('Working'), 'busy label');
  check(host.textContent.includes('2 messages queued'), 'queued count is distinct from session status');
  check(host.textContent.includes('125%') && host.textContent.includes('over window'), 'overflow is not capped');
  const context = host.querySelector('.context-usage');
  check(context && context.getAttribute('aria-label').includes('provider report') && context.getAttribute('aria-label').includes('sampled'), 'context shows source and sample time');
  eq(context.querySelector('.context-meter').getAttribute('aria-valuenow'), '100', 'visual meter caps only its fill');
  check(context.querySelector('.context-meter').getAttribute('aria-valuetext').includes('125%'), 'accessible value keeps overflow');
  context.focus();
  drawStatusSummary();
  eq(document.activeElement, context, 'periodic update preserves focused context control');
  const tool = {name:'bash', callId:'job-1', startedAtMs:Date.now()-3000, finished:false};
  view.traceActiveTools.add(tool);
  drawStatusSummary();
  check(host.textContent.includes('Active command') && host.textContent.includes('3s'), 'identified active command has valid elapsed time');
  view.reconnecting = true;
  drawStatusSummary();
  check(!host.textContent.includes('Active command'), 'disconnect makes active-call status unknown by omission');
  view.reconnecting = false;
  view.state = {busy:false, context_snapshot:{tokens:8,sampled_at:Date.now(),source:'provider_report',precision:'exact',stale:true}};
  view.traceActiveTools.clear();
  drawStatusSummary();
  check(host.textContent.includes('window unknown') && !host.textContent.includes('%'), 'unknown window never shows a percent');
  check(host.textContent.includes('stale'), 'stale snapshot is explicit');
  view.state = {busy:false, context_snapshot:{tokens:0,window:100,sampled_at:1000,source:'provider_report',precision:'exact',stale:false}};
  drawStatusSummary();
  check(host.textContent.includes('Recent context ~0 / 100 (~0%)'), 'reported zero displays zero occupancy');
  eq(host.querySelector('.context-meter').getAttribute('aria-valuenow'), '0', 'zero meter is accessible');
  eq(host.querySelector('.context-meter-fill').style.width, '0%', 'zero meter has zero fill');
  view.state = {busy:false, context_snapshot:{tokens:0,sampled_at:1000,source:'provider_context',precision:'exact',stale:false}};
  drawStatusSummary();
  check(host.textContent.includes('~0 / window unknown') && !host.querySelector('.context-meter'), 'zero with unknown window has no invented percentage');
  view.state = {busy:false, context_snapshot:{window:100,sampled_at:1000,source:'provider_report',precision:'unknown'}};
  drawStatusSummary();
  check(host.textContent.includes('Recent context unknown'), 'missing tokens remain unknown');
  view.state = {busy:false, context_tokens:0, context_window:100};
  drawStatusSummary();
  check(host.textContent.includes('Recent context unknown'), 'legacy zero remains ambiguous');
});

test('context drawer distinguishes provider zero from missing usage', async () => {
  view.session = 'session-a';
  const item = {kind:'user', tokens:23, preview:'fixture'};
  let data = {items:[item], tokens:0, window:100, path:'transcript.json', context_snapshot:{precision:'exact'}};
  apiHandler = url => { eq(url, '/api/sessions/session-a/context', 'drawer requests session context'); return Promise.resolve(data); };
  await showContext();
  eq(drawnDrawer.kind, 'context', 'context drawer opened');
  check(drawnDrawer.content[0].textContent.includes('reported 0 tokens of 100'), 'reported zero is not replaced by item estimates');
  check(drawnDrawer.content[3].textContent.includes('~23'), 'item breakdown remains estimated');
  data = {items:[item], tokens:null, window:null, path:'transcript.json', context_snapshot:{precision:'unknown'}};
  await showContext();
  check(drawnDrawer.content[0].textContent.includes('about 23 tokens; window unknown'), 'missing total uses the labeled item estimate');
});

test('out-of-order terminal snapshots preserve newer state and history never overwrites it', () => {
  const snapshot = (tokens, sampled_at, revision) => ({tokens, window:100, sampled_at, revision, source:'provider_report', precision:'exact', stale:false});
  const newest = snapshot(80, 2000, 2), older = snapshot(10, 1000, 1);
  view.state = {busy:true, context_snapshot:newest};
  view.traceActiveTools = new Set();
  show({type:'turn_end', status:'replied', state:{busy:false, context_snapshot:older},
    turn_summary:{turn_id:'old', usage:{output:1}, context_snapshot:older}});
  eq(view.state.context_snapshot, newest, 'older event state and summary cannot overwrite newer state');
  eq(view.state.busy, false, 'other terminal state fields are still applied');
  drawStatusSummary();
  check($('session-status').textContent.includes('~80 / 100'), 'rendered context retains latest value');
  count(log, '.turn-usage', 1);
  show({type:'assistant',text:'duplicate',context_snapshot:snapshot(11,2000,2),turn_summary:{turn_id:'old',usage:{output:1}}});
  eq(view.state.context_snapshot, newest, 'equal ordering retains first snapshot');
  count(log, '.turn-usage', 1);
  show({type:'assistant',text:'unknown',turn_summary:{context_snapshot:{tokens:2}}});
  eq(view.state.context_snapshot, newest, 'unorderable snapshot cannot overwrite current');
  const newer = snapshot(0, 3000, 3);
  show({type:'assistant',text:'new',turn_summary:{context_snapshot:newer}});
  eq(view.state.context_snapshot, newer, 'newer summary snapshot is applied');
  drawStatusSummary();
  check($('session-status').textContent.includes('~0 / 100 (~0%)'), 'newer zero remains visible');
  replay([{type:'assistant',text:'historical',turn_summary:{context_snapshot:snapshot(90, 4000, 4)}}], false, document.createDocumentFragment());
  eq(view.state.context_snapshot, newer, 'history replay cannot update current state');
  show({type:'turn_end',status:'replied',state:{busy:false},turn_summary:{context_snapshot:older}});
  eq(view.state.context_snapshot, newer, 'missing terminal state snapshot does not discard current sample');
});

test('status chrome and context control fit and remain keyboard reachable at narrow widths', async () => {
  const host = $('session-status');
  view.state = {busy:true, queued_messages:[{id:'x'}], context_snapshot:{tokens:90000,window:100000,sampled_at:Date.now(),source:'provider_report',precision:'exact',stale:false}};
  view.traceActiveTools = new Set();
  drawStatusSummary();
  document.documentElement.style.width = '320px';
  const control = host.querySelector('.context-usage');
  check(control && control.getBoundingClientRect().right <= 320, 'context control stays inside 320px viewport');
  control.focus();
  await pressKey('Tab');
  check(document.activeElement !== document.body, 'keyboard focus remains in page');
});

test('restart detection distinguishes matching cursors from different controller boots', () => {
  check(streamBootChanged('old-boot', 'new-boot'), 'colliding numeric cursors cannot hide a restart');
  check(!streamBootChanged('same', 'same'), 'same controller keeps its replay');
  check(!streamBootChanged(undefined, 'new') && !streamBootChanged('old', undefined), 'older servers remain compatible');
});

test('blank completions never create thought rows, but close observed thoughts', () => {
  show({type:'reasoning', thought_id:'empty', thought_done:true, delta:'   '});
  show({type:'block_end', thought_id:'empty2', thought_done:true});
  show({type:'reasoning', thought_done:true});
  count(log, '.trace-thought', 0);
  show({type:'reasoning', thought_id:'seen', delta:'private'});
  show({type:'block_end', thought_id:'seen', thought_done:true, ended_at_ms:20});
  show({type:'reasoning', thought_id:'seen', thought_done:true});
  count(log, '.trace-thought', 1);
  eq(log.querySelector('.trace-thought').ended_at_ms, 20, 'completion metadata');
  check(log.querySelector('.trace-thought-content').textContent.includes('private'), 'thought text is rendered');
  eq(log.querySelector('.trace-thought-details').open, false, 'thought text starts collapsed');
});

test('terminal tool retains exit detail and user disclosure on duplicate and stale events', () => {
  show({type:'tool_start', call_id:'a', name:'bash', args:{command:'fail'}});
  show({type:'tool_end', call_id:'a', tool_state:'failed', status:'exit 17', duration_ms:2000, output:'bad'});
  const tool = log.querySelector('.step');
  eq(tool.querySelector('.status').textContent, 'failed · exit 17 · 2s', 'exit detail retained');
  check(tool.open && tool.classList.contains('failed'), 'failure initially open');
  tool.open = false;
  show({type:'tool_end', call_id:'a', tool_state:'failed', status:'exit 17'});
  show({type:'tool', call_id:'a', name:'bash', tool_state:'running', done:false});
  show({type:'tool_start', call_id:'a', name:'bash', args:{command:'fail'}});
  check(!tool.open && tool.classList.contains('failed') && !tool.classList.contains('running'), 'terminal disclosure and state retained');
  eq(tool.querySelector('.tool-output').textContent, 'bad', 'output retained');
  eq(tool.querySelector('.status').textContent, 'failed · exit 17 · 2s', 'status retained');
  check(!view.tool, 'stale start is not active');
});


test('real unknown history resumes by call ID and duplicate terminal events cannot change it', () => {
  // Projected tool_call without a result: done=false, ok=false and status=no result.
  drawOpening({history:[{type:'tool', name:'bash', args:{command:'long job'}, call_id:'job',
    tool_state:'unknown', done:false, ok:false, status:'no result', at:null, started_at_ms:1000}], state:{busy:true}});
  const tool = log.querySelector('.step');
  eq(tool.querySelector('.status').textContent, 'unknown · no result', 'unknown history status');
  check(!tool.classList.contains('failed'), 'unknown is not failed');
  show({type:'tool_output', call_id:'job', seq:11, delta:'partial'});
  show({type:'tool_end', name:'bash', call_id:'job', tool_state:'cancelled', ok:false,
    status:'not run', output:'', ended_at_ms:3000, duration_ms:2000});
  count(log, '.step', 1);
  eq(tool.querySelector('.status').textContent, 'cancelled · 2s', 'cancelled without not run');
  eq(tool.querySelector('.tool-output').textContent, 'partial', 'empty cancellation keeps streamed output');
  check(tool.classList.contains('stopped') && !tool.classList.contains('failed'), 'cancelled state');
  tool.open = true;
  show({type:'tool_end', call_id:'job', tool_state:'success', status:'done', output:'incorrect'});
  show({type:'tool_output', call_id:'job', seq:12, delta:'stale'});
  show({type:'tool', name:'bash', args:{command:'long job'}, call_id:'job', tool_state:'running', done:false});
  eq(tool.querySelector('.tool-output').textContent, 'partial', 'duplicate or stale events cannot replace output');
  eq(tool.querySelector('.status').textContent, 'cancelled · 2s', 'duplicate terminal cannot replace state');
  check(tool.open && tool.classList.contains('stopped') && !view.tool, 'disclosure and inactive state preserved');
});

test('completed-looking unknown history can still receive later output and an authoritative failure', () => {
  // Same projection as control.rs history_projects_trace_fields_and_keeps_old_tool_records_compatible.
  drawOpening({history:[{type:'tool', name:'mystery', args:{}, call_id:'call-2', tool_state:'unknown',
    started_at_ms:20, ended_at_ms:22, duration_ms:2, done:true, ok:false, status:'', at:3,
    output:'unknown tool mystery'}], state:{busy:true}});
  const tool = log.querySelector('.step');
  show({type:'tool_output', call_id:'call-2', seq:15, delta:' / later'});
  eq(tool.querySelector('.tool-output').textContent, 'unknown tool mystery / later', 'unknown snapshot plus delta');
  show({type:'tool_end', call_id:'call-2', tool_state:'failed', status:'exit 4', output:'failure detail', duration_ms:1000});
  check(tool.classList.contains('failed') && tool.open, 'later failure is authoritative');
  eq(tool.querySelector('.status').textContent, 'failed · exit 4 · 1s', 'failure replaces unknown');
  eq(tool.querySelector('.tool-output').textContent, 'failure detail', 'authoritative nonempty final output');
  tool.open = false;
  show({type:'tool_end', call_id:'call-2', tool_state:'failed', status:'exit 4', output:''});
  check(!tool.open, 'duplicate terminal preserves disclosure');
  eq(tool.querySelector('.tool-output').textContent, 'failure detail', 'duplicate preserves final output');
});

test('real running history preserves full snapshot output when live deltas arrive', () => {
  const initial = 'prefix-'.repeat(1100);
  drawOpening({history:[{type:'tool', name:'bash', args:{command:'stream'}, call_id:'stream',
    tool_state:'running', done:false, ok:false, status:'no result', at:null, output:initial, started_at_ms:1000}], state:{busy:true}});
  const tool = log.querySelector('.step');
  show({type:'tool_output', call_id:'stream', seq:21, delta:'-next'});
  eq(tool.querySelector('.tool-output').textContent, initial + '-next', 'snapshot plus first delta');
  show({type:'tool_output', call_id:'stream', seq:22, delta:'-last'});
  show({type:'tool_end', name:'bash', call_id:'stream', tool_state:'timed_out', status:'not run', output:'', duration_ms:4000});
  eq(tool.querySelector('.tool-output').textContent, initial + '-next-last', 'empty terminal output preserves all received content');
  eq(tool.querySelector('.status').textContent, 'timed_out · 4s', 'timeout without not run');
  show({type:'tool_end', call_id:'stream', tool_state:'timed_out', output:'wrong'});
  eq(tool.querySelector('.tool-output').textContent, initial + '-next-last', 'duplicate timeout preserves content');
});

test('unknown in a closed history is not active but still accepts an identified completion', () => {
  drawOpening({history:[{type:'tool', name:'bash', args:{command:'unfinished'}, call_id:'orphan',
    tool_state:'unknown', done:false, ok:false, status:'no result'}], state:{busy:false}});
  check(!view.tool && !log.querySelector('.step').classList.contains('running'), 'closed history not active');
  show({type:'tool_end', call_id:'orphan', tool_state:'success', output:'complete'});
  count(log, '.step', 1);
  eq(log.querySelector('.status').textContent, 'success', 'identified completion replaces unknown');
  eq(log.querySelector('.tool-output').textContent, 'complete', 'completion output');
});

test('thought snapshots accept metadata, show real bodies, and reject explicit empty bodies', () => {
  drawOpening({history:[{type:'thought', thought_id:'observed', text:'history secret'}], state:{busy:true},
    thought_traces:[{thought_id:'metadata'}, {thought_id:'body', text:'snapshot secret'},
      {thought_id:'blank', text:'  '}, {thought_id:'empty', delta:''}, {thought_id:'null', content:null},
      {thought_id:'observed', text:'', thought_done:true, ended_at_ms:99}]});
  count(log, '.trace-thought', 3);
  eq(view.traceThoughtIds.get('observed').ended_at_ms, 99, 'empty completion updates observed thought');
  check(!view.traceThoughtIds.has('blank') && !view.traceThoughtIds.has('empty') && !view.traceThoughtIds.has('null'), 'empty body does not create a thought');
  show({type:'reasoning', thought_id:'body', delta:'live snapshot body'});
  show({type:'reasoning', thought_id:'blank', delta:'live secret'});
  count(log, '.trace-thought', 4);
  const body = view.traceThoughtIds.get('body');
  check(body.querySelector('.trace-thought-content').textContent.includes('live snapshot body'), 'live snapshot body appears in the DOM');
  eq(body.querySelector('.trace-thought-details').open, false, 'live snapshot body starts collapsed');
  const live = view.traceThoughtIds.get('blank');
  check(live.querySelector('.trace-thought-content').textContent.includes('live secret'), 'live thought body appears in the DOM');
  eq(live.querySelector('.trace-thought-details').open, false, 'live thought body starts collapsed');
});

test('interleaved thought prefixes survive snapshots and match live and history text', () => {
  const content = id => view.traceThoughtIds.get(id).querySelector('.trace-thought-content').textContent;
  show({type:'reasoning', thought_id:'a', delta:' \n', started_at_ms:10});
  show({type:'reasoning', thought_id:'b', delta:'\t', started_at_ms:20});
  count(log, '.trace-thought', 0);
  show({type:'reasoning', thought_id:'a', delta:'Alpha'});
  show({type:'reasoning', thought_id:'b', delta:'  '});
  count(log, '.trace-thought', 1);
  eq(content('a'), ' \nAlpha', 'live prefix');
  show({type:'reasoning', thought_id:'a', delta:' '});
  show({type:'reasoning', thought_id:'b', delta:'Beta\n'});
  eq(content('a'), ' \nAlpha ', 'live trailing whitespace');
  eq(content('b'), '\t  Beta\n', 'interleaved prefix');
  eq(view.traceThoughtIds.get('b').started_at_ms, 20, 'prefix metadata retained');
  drawOpening({history:[], state:{busy:true}, thought_traces:[
    {thought_id:'a', text:' \n', started_at_ms:10}, {thought_id:'b', text:'\t', started_at_ms:20}]});
  count(log, '.trace-thought', 0);
  show({type:'reasoning', thought_id:'a', delta:'Alpha'});
  show({type:'reasoning', thought_id:'b', delta:'  '});
  count(log, '.trace-thought', 1);
  show({type:'reasoning', thought_id:'a', delta:' '});
  show({type:'reasoning', thought_id:'b', delta:'Beta\n'});
  eq(content('a'), ' \nAlpha ', 'snapshot and replay a');
  eq(content('b'), '\t  Beta\n', 'snapshot and replay b');
  drawOpening({history:[{type:'thought', thought_id:'a', text:' \nAlpha '},
    {type:'thought', thought_id:'b', text:'\t  Beta\n'}], state:{busy:false}});
  eq(content('a'), ' \nAlpha ', 'history a');
  eq(content('b'), '\t  Beta\n', 'history b');
});

test('interleaved prefixes survive work boundaries until the call ends', () => {
  show({type:'reasoning', thought_id:'a', delta:' \n'});
  show({type:'reasoning', thought_id:'b', delta:'body'});
  show({type:'tool_start', call_id:'tool', name:'bash', args:{command:'true'}});
  show({type:'reasoning', thought_id:'a', delta:'Alpha'});
  eq(view.traceThoughtIds.get('a').traceText, ' \nAlpha', 'tool boundary retains other thought prefix');
  show({type:'reasoning', thought_id:'c', delta:'\t'});
  show({type:'turn_end', status:'done'});
  show({type:'reasoning', thought_id:'c', delta:'fresh'});
  eq(view.traceThoughtIds.get('c').traceText, 'fresh', 'turn end discards prefix');
});

test('blank thought prefixes do not create rows or leak across boundaries', () => {
  show({type:'reasoning', thought_id:'visible', delta:'body'});
  show({type:'reasoning', thought_id:'blank', delta:' \n'});
  show({type:'block_end', thought_id:'blank', thought_done:true});
  count(log, '.trace-thought', 1);
  show({type:'reasoning', thought_id:'blank', delta:'later'});
  eq(view.traceThoughtIds.get('blank').traceText, 'later', 'completed blank prefix discarded');
  show({type:'reasoning', thought_id:'retry', delta:'  '});
  show({type:'retry'});
  show({type:'reasoning', thought_id:'retry', delta:'fresh'});
  eq(view.traceThoughtIds.get('retry').traceText, 'fresh', 'retry clears prefix');
  show({type:'reasoning', delta:'\n\t'});
  show({type:'reasoning', delta:'anonymous'});
  eq(view.traceThoughtRow.traceText, '\n\tanonymous', 'anonymous prefix retained');
  show({type:'model_call'});
  show({type:'reasoning', thought_id:'next', delta:'  '});
  show({type:'model_call'});
  show({type:'reasoning', thought_id:'next', delta:'new'});
  eq(view.traceThoughtIds.get('next').traceText, 'new', 'model call clears prefix');
});

test('busy replay restores every unfinished tool and routes ID-less events only if unique', () => {
  const fragment = document.createDocumentFragment();
  replay([
    {type:'tool', call_id:'a', name:'bash', args:{command:'first'}, done:false, tool_state:'running'},
    {type:'tool', call_id:'b', name:'bash', args:{command:'second'}, done:false},
    {type:'thought', text:'hidden'}
  ], true, fragment);
  log.append(fragment);
  const tools = log.querySelectorAll('.step');
  eq(tools.length, 2, 'both tools rendered');
  check(!view.tool && tools[0].classList.contains('running') && tools[1].classList.contains('running'), 'both active');
  show({type:'tool_output', delta:'ambiguous'});
  show({type:'tool_end', call_id:'a', tool_state:'success', output:'first complete'});
  show({type:'tool_output', delta:'unique'});
  eq(tools[1].querySelector('.tool-output').textContent, 'unique', 'unique fallback output');
  show({type:'tool_end', tool_state:'failed', status:'exit 3', output:'second complete'});
  check(tools[1].classList.contains('failed'), 'unique fallback completion');
  eq(tools[0].querySelector('.tool-output').textContent, 'first complete', 'ID completion targets first');
});

test('duplicate output sequence is ignored without suppressing hello and snapshot replacement', () => {
  show({type:'tool_start', call_id:'a', name:'bash', args:{command:'one'}});
  show({type:'tool_output', seq:10, call_id:'a', delta:'one'});
  show({type:'tool_output', seq:10, call_id:'a', delta:'one'});
  eq(log.querySelector('.tool-output').textContent, 'one', 'duplicate output');
  show({type:'hello', seq:10, state:{busy:true, marker:'hello'}});
  eq(view.state.marker, 'hello', 'hello at same seq is processed');
  drawOpening({history:[{type:'tool', call_id:'b', name:'bash', args:{command:'two'}, done:false}],
    state:{busy:true}, thought_traces:[{thought_id:'snapshot', started_at_ms:100}]});
  show({type:'hello', seq:10, state:{busy:true, marker:'snapshot hello'}});
  eq(view.state.marker, 'snapshot hello', 'snapshot hello is processed');
  count(log, '.trace-thought', 1);
  show({type:'tool_output', seq:10, call_id:'b', delta:'new snapshot stream'});
  eq(log.querySelector('.tool-output').textContent, 'new snapshot stream', 'snapshot reset output sequence tracking');
});

test('snapshot thoughts deduplicate with history and stream, keep content collapsed, and roll back on retry', () => {
  drawOpening({history:[{type:'thought', thought_id:'a', text:'history private', started_at_ms:100}],
    state:{busy:true}, thought_traces:[{thought_id:'a', started_at_ms:100},
      {thought_id:'b', started_at_ms:150, ignored:'snapshot private'}, {thought_id:'  '}, null]});
  count(log, '.trace-thought', 2);
  show({type:'reasoning', thought_id:'a', delta:'stream private'});
  show({type:'reasoning', thought_id:'b', thought_done:true, ended_at_ms:250});
  count(log, '.trace-thought', 2);
  check(log.textContent.includes('history private') && log.textContent.includes('stream private'), 'snapshot, history and stream thought bodies are rendered');
  check([...log.querySelectorAll('.trace-thought-details')].every(details => !details.open), 'snapshot thought bodies start collapsed');
  show({type:'retry'});
  count(log, '.trace-thought', 0);
  show({type:'reasoning', thought_id:'b', delta:'retry private'});
  count(log, '.trace-thought', 1);
});

test('elapsed identifies recorded server wall-clock span after snapshot', () => {
  drawOpening({history:[{type:'tool', call_id:'t', name:'bash', args:{command:'done'}, done:true,
    tool_state:'success', started_at_ms:1000, ended_at_ms:2000}], state:{busy:true},
    thought_traces:[{thought_id:'a', started_at_ms:1500, ended_at_ms:4000, thought_done:true}]});
  show({type:'assistant', text:'done'});
  const card = log.querySelector('.trace-card');
  check(card.querySelector('summary').textContent.includes('3s elapsed'), 'span uses endpoints');
  check(card.querySelector('summary').title.includes('server wall-clock'), 'clock source disclosed');
});

test('IDs match concurrent tools, deduplicate events, and survive busy replay', () => {
  show({type:'tool_start', call_id:'a', name:'bash', args:{command:'first'}, started_at_ms:1000});
  show({type:'tool_start', call_id:'b', name:'bash', args:{command:'second'}, started_at_ms:2000});
  show({type:'tool_start', call_id:'a', name:'bash', args:{command:'first'}, started_at_ms:1000});
  show({type:'tool_end', call_id:'b', tool_state:'failed', duration_ms:1000, ended_at_ms:3000});
  show({type:'tool_end', call_id:'a', tool_state:'success', ended_at_ms:4000, output:'kept'});
  show({type:'tool_end', call_id:'a', tool_state:'success', ended_at_ms:4000});
  const tools = log.querySelectorAll('[data-trace-kind=tool]');
  eq(tools.length, 2, 'deduplicated tools');
  check(tools[0].textContent.includes('kept'), 'duplicate completion preserves output');
  check(!tools[0].classList.contains('failed') && tools[1].classList.contains('failed'), 'states matched by ID');
  endGroup();
  summary(log.querySelector('.trace-card'), 'Thinking 0 · Tools 2 · 1 failed · 3s elapsed');
  reset();
  const fragment = document.createDocumentFragment();
  replay([{type:'tool', call_id:'resume', name:'bash', args:{command:'resume'}, done:false, started_at_ms:1000}], true, fragment);
  log.append(fragment);
  show({type:'tool_end', call_id:'resume', tool_state:'success', ended_at_ms:3000});
  count(log, '[data-trace-kind=tool]', 1);
  eq(log.querySelector('.status').textContent, 'success · 2s', 'reconnected completion');
});
test('explicitly completed history is not restored as running', () => {
  const fragment = document.createDocumentFragment();
  replay([{type:'tool', call_id:'done', name:'bash', args:{command:'finished'}, tool_state:'success'}], true, fragment);
  log.append(fragment);
  check(!view.tool, 'completed history should not become active');
  check(!log.querySelector('.step').classList.contains('running'), 'completed tool not running');
});
test('thought completion, deduplication and retry preserve visible thought bodies', () => {
  show({type:'reasoning', thought_id:'x', delta:'private secret', started_at_ms:1000});
  show({type:'reasoning', thought_id:'x', thought_done:true, ended_at_ms:2000});
  show({type:'reasoning', thought_id:'x', delta:'more secret'});
  show({type:'reasoning', thought_id:'y', delta:'another secret'});
  count(log, '.trace-thought', 2);
  check(log.textContent.includes('private secret') && log.textContent.includes('more secret') && log.textContent.includes('another secret'), 'thought content is present');
  check([...log.querySelectorAll('.trace-thought-details')].every(details => !details.open), 'thought content starts collapsed');
  rollbackCall();
  show({type:'reasoning', thought_id:'x', delta:'retry secret'});
  count(log, '.trace-thought', 1);
  check(log.textContent.includes('retry secret'), 'retry thought content remains visible');
});
test('live reasoning and tools group in order; thinking stays in the trace', () => {
  const secret1 = 'PRIVATE_THOUGHT_alpha_39', secret2 = 'PRIVATE_THOUGHT_beta_72';
  show({type: 'model_call'});
  show({type: 'reasoning', delta: secret1});
  show({type: 'reasoning', delta: secret2});
  const thought = log.querySelector('.trace-thought');
  count(log, '.trace-thought', 1); count(log, '.trace-card', 0);
  start('echo first', {description: 'First command'});
  const tool = view.tool.box;
  show({type: 'tool_output', delta: 'streamed output'}); end();
  show({type: 'reasoning', delta: 'PRIVATE_THOUGHT_gamma_12'});
  start('echo second'); end();
  const card = log.querySelector('.trace-card');
  check(card && !card.open, 'card must initially be collapsed');
  summary(card, 'Thinking 2 observed · Tools 2');
  const items = [...card.querySelectorAll('[data-trace-kind]')];
  eq(items.map(n => n.dataset.traceKind).join(','), 'thought,tool,thought,tool', 'trace item order');
  check(items[0] === thought && items[1] === tool, 'grouping must retain node identity');
  card.querySelector(':scope > summary').click(); check(card.open, 'trace disclosure can be opened');
  card.querySelector('.work').open = true;
  for (const n of card.querySelectorAll('.step')) n.open = true;
  check(log.textContent.includes('PRIVATE_THOUGHT_'), 'reasoning is rendered in text');
  check([...log.querySelectorAll('.trace-thought-details')].every(details => !details.open), 'reasoning starts collapsed');
  check(tool.textContent.includes('echo first') && tool.textContent.includes('tool output'), 'tool source/output missing');
});

test('visible text separates traces without changing event order', () => {
  show({type:'reasoning', delta:'private one'}); start('before'); end();
  const first = log.querySelector('.trace-card');
  show({type:'text', delta:'visible answer'});
  show({type:'reasoning', delta:'private two'}); start('after'); end();
  const cards = log.querySelectorAll('.trace-card'); count(log, '.trace-card', 2);
  const children = [...log.children];
  eq(children.indexOf(first), 0, 'first card position');
  eq(children[1].className, 'say', 'answer position'); eq(children[1].textContent, 'visible answer', 'answer text');
  check(children[2] === cards[1], 'second card follows answer');
  check(cards[0].textContent.includes('before') && cards[1].textContent.includes('after'), 'tools crossed segments');
});

test('whitespace does not split a trace and is preserved before streaming text', () => {
  show({type:'reasoning', delta:'secret'}); start('before'); end();
  show({type:'text', delta:' \n'}); show({type:'text', delta:'\t'});
  eq(log.children.length, 1, 'whitespace created a separate node');
  show({type:'text', delta:'content'});
  count(log, '.trace-card', 1); summary(log.querySelector('.trace-card'), 'Thinking 1 observed · Tools 1');
  eq(log.querySelector('.say').dataset.raw, ' \n\tcontent', 'same-block stream whitespace preserved');
});

test('whitespace is preserved before a complete assistant message', () => {
  show({type:'reasoning', delta:'secret'}); start(); end();
  show({type:'assistant', text:' \n'});
  count(log, '.trace-card', 1);
  show({type:'assistant', text:'answer'});
  eq(log.querySelector('.say').dataset.raw, ' \nanswer', 'same-block assistant whitespace preserved');
});

test('whitespace from an earlier model call does not alter the next answer', () => {
  show({type:'reasoning', delta:'private'}); show({type:'text',delta:'    '});
  start('middle'); end(); show({type:'model_call'}); show({type:'text',delta:'# Heading'});
  eq(log.querySelector('.say').dataset.raw, '# Heading', 'old whitespace must not indent the next answer');
});

test('whitespace before another thought does not indent a later reply', () => {
  start('first'); end(); show({type:'text', delta:'    '});
  show({type:'reasoning', delta:'private'}); show({type:'text', delta:'# Heading'});
  eq(log.querySelector('.say').dataset.raw, '# Heading', 'whitespace leaked across thought boundary');
});

test('personal shell stays outside the model trace', () => {
  show({type:'reasoning', delta:'private'}); start('model command'); end();
  const card = log.querySelector('.trace-card');
  show({type:'shell',command:'pwd',rc:0,output:'/work',shared:false});
  const personal = log.querySelector('.work.mine');
  check(personal && !card.contains(personal), 'personal shell is hidden inside model trace');
  check(personal.textContent.includes('/work'), 'personal shell output missing');
  const children = [...log.children];
  check(children.indexOf(personal) > children.indexOf(card), 'personal shell out of order');
});

test('single tool stays unwrapped and preserves command, output and disclosure', () => {
  start('printf single', {description:'Run single'}); const tool = view.tool.box; end({output:'single result'});
  count(log, '.trace-card', 0); count(log, '[data-trace-kind=tool]', 1);
  check(tool instanceof HTMLDetailsElement && !tool.open, 'described tool should be a closed disclosure');
  eq(tool.querySelector('.cmd').textContent, 'Run single', 'human description');
  eq(tool.querySelector('.raw-command').textContent, 'printf single', 'raw command');
  eq(tool.querySelector('.tool-output').textContent, 'single result', 'output');
  tool.querySelector('summary').click(); check(tool.open, 'tool disclosure can be opened');
});

test('failed and stopped tools are marked and counted separately', () => {
  show({type:'reasoning', delta:'secret'}); start('false'); const failed = view.tool.box;
  end({ok:false, status:'exit 1', output:'bad'});
  check(failed.classList.contains('failed') && failed.open, 'failed tool should be marked and opened');
  summary(log.querySelector('.trace-card'), 'Thinking 1 observed · Tools 1 · 1 failed');
  start('sleep'); const stopped = view.tool.box; end({ok:false,status:'stopped'});
  check(stopped.classList.contains('stopped') && !stopped.classList.contains('failed'), 'stopped tool must not count as failed');
  summary(log.querySelector('.trace-card'), 'Thinking 1 observed · Tools 2 · 1 failed · 1 stopped');
});

test('history replay builds grouped cards inside an actual DocumentFragment', () => {
  const fragment = document.createDocumentFragment();
  check(fragment instanceof DocumentFragment, 'not a real DocumentFragment');
  replay([{type:'thought',text:'PRIVATE_HISTORY_x'}, {type:'tool', name:'bash', args:{command:'historic'}, ok:true, status:'done', output:'old output'},
    {type:'assistant',text:'historical answer'}, {type:'thought',text:'PRIVATE_HISTORY_y'},
    {type:'tool',name:'bash',args:{command:'historic2'},ok:false,status:'exit 2',output:'old failure'}], false, fragment);
  count(fragment, '.trace-card', 2); eq(fragment.children[1].textContent, 'historical answer', 'replay answer order');
  summary(fragment.querySelectorAll('.trace-card')[0], 'Thinking 1 observed · Tools 1');
  summary(fragment.querySelectorAll('.trace-card')[1], 'Thinking 1 observed · Tools 1 · 1 failed');
  check(fragment.textContent.includes('PRIVATE_HISTORY_'), 'history reasoning is rendered');
  check([...fragment.querySelectorAll('.trace-thought-details')].every(details => !details.open), 'history reasoning starts collapsed');
  log.append(fragment); eq(fragment.childNodes.length, 0, 'append must consume the fragment');
  count(log, '.trace-card', 2); check(log.textContent.includes('PRIVATE_HISTORY_'), 'history reasoning is rendered to DOM');
});

test('rollback removes stale groups and history fragments remain valid judge targets', () => {
  show({type:'user',text:'live',n:2,turn_id:'live'});
  show({type:'reasoning',thought_id:'retry',delta:'thinking'});
  const removed = view.traceTurnGroup;
  rollbackCall();
  check(!removed.parentNode && view.traceTurnGroup !== removed, 'removed group is not reused');
  show({type:'judge_decision',judge_id:'live-j',turn_id:'live',decision:'test-log',backend:'rules',mode:'shadow',applied:false,outcome:'would-fold'});
  show({type:'judge_decision',judge_id:'live-j',turn_id:'live',decision:'test-log'});
  count(log,'.trace-judge',1);
  check(log.textContent.includes('outcome: would-fold'), 'actual shadow outcome is shown');
  const fragment = olderFragment([{type:'user',text:'old',n:1,turn_id:'old'},
    {type:'judge_decision',judge_id:'old-j',turn_id:'old',decision:'continue',backend:'rules',mode:'active',applied:false,outcome:'end'}]);
  count(fragment,'.trace-judge',1);
  check(!fragment.isConnected && fragment.textContent.includes('outcome: end'), 'offscreen judge is rendered');
  log.prepend(fragment);
  show({type:'judge_decision',judge_id:'old-late',turn_id:'old',decision:'capture',backend:'rules',mode:'shadow',applied:false,outcome:'would-capture'});
  count(log,'.trace-judge',3);
  check(log.textContent.includes('outcome: would-capture'), 'late judge attaches to historic group');
});

test('olderFragment replays offscreen without disturbing live state', () => {
  show({type:'reasoning',delta:'live secret'}); start('live command');
  const liveGroup = view.group, liveTool = view.tool, liveNodes = view.callNodes;
  const old = olderFragment([{type:'thought',text:'PRIVATE_OLDER'},
    {type:'tool',name:'bash',args:{command:'older command'},ok:true,status:'done',output:'older output'}]);
  check(old instanceof DocumentFragment, 'olderFragment did not return a real fragment');
  count(old, '.trace-card', 1); count(log, '.trace-card', 1);
  check(view.group === liveGroup && view.tool === liveTool && view.callNodes === liveNodes, 'older replay changed live state');
  check(old.textContent.includes('PRIVATE_OLDER'), 'older reasoning is rendered');
  log.prepend(old); check(log.firstElementChild.textContent.includes('older command'), 'older fragment order');
  end(); check(!liveTool.box.classList.contains('running'), 'live tool still works after older replay');
});

test('busy replay restores an unfinished tool and accepts live completion', () => {
  const fragment = document.createDocumentFragment();
  replay([{type:'thought', text:'private'}, {type:'tool', name:'bash', args:{command:'in progress'}, done:false}], true, fragment);
  count(fragment, '.trace-card', 1); summary(fragment.querySelector('.trace-card'), 'Thinking 1 observed · Tools 1');
  check(view.tool && view.tool.box.classList.contains('running'), 'running tool was not restored');
  const tool = view.tool.box; log.append(fragment);
  show({type:'tool_output',delta:'live output'}); end({output:'completed output'});
  check(!tool.classList.contains('running'), 'restored tool did not finish');
  eq(tool.querySelector('.tool-output').textContent, 'completed output', 'restored tool output');
});

test('rollback on retry removes only current call and reverts card', () => {
  start('retained'); end(); const retained = log.querySelector('[data-trace-kind=tool]');
  show({type:'model_call'}); show({type:'reasoning',delta:'PRIVATE_ROLLBACK'});
  count(log, '.trace-card', 1); show({type:'text',delta:' \n'});
  show({type:'retry', attempt:1});
  count(log, '.trace-card', 0); count(log, '.trace-thought', 0); count(log, '.work', 1);
  check(log.contains(retained), 'rollback removed a previously completed tool');
  eq(view.traceWhitespace, '', 'rollback clears buffered whitespace');
  check(!log.textContent.includes('PRIVATE_ROLLBACK'), 'rolled back reasoning is removed');
  show({type:'reasoning',delta:'new attempt'}); count(log, '.trace-card', 1);
});

test('rollback removes an otherwise empty work group and streamed answer', () => {
  show({type:'model_call'}); show({type:'reasoning',delta:'secret'}); show({type:'text',delta:'partial answer'});
  show({type:'retry',attempt:1}); count(log, '.say', 0); count(log, '.work', 0); count(log, '.trace-card', 0);
  eq(view.group, null, 'group reference cleared');
});

test('320px layout contains expanded long trace content', () => {
  const long = 'UnbrokenLongText0123456789'.repeat(80);
  show({type:'reasoning',delta:'PRIVATE_LAYOUT'});
  start(long,{description:'Very long description '+long}); end({ok:false,status:'failure '+long,output:long});
  const card = log.querySelector('.trace-card'); card.open = true;
  card.querySelector('.work').open = true;
  for (const step of card.querySelectorAll('.step')) step.open = true;
  eq(Math.round(document.documentElement.clientWidth), 320, 'viewport width');
  const frame = document.documentElement.getBoundingClientRect();
  check(document.documentElement.scrollWidth <= 321, 'document horizontally overflows: '+document.documentElement.scrollWidth);
  check(log.scrollWidth <= log.clientWidth + 1, 'log horizontally overflows: '+log.scrollWidth+' > '+log.clientWidth);
  for (const selector of ['.trace-card', '.trace-card > summary', '.trace-body', '.work', '.step', '.step > summary', '.cmd', '.status', '.raw-command', '.tool-output']) {
    const n = card.querySelector(selector) || (card.matches(selector) ? card : null);
    check(n, 'missing layout node '+selector);
    const r = n.getBoundingClientRect();
    check(r.left >= frame.left - 1 && r.right <= frame.right + 1, selector+' extends beyond viewport: '+r.left+'..'+r.right);
  }
  check(log.textContent.includes('PRIVATE_LAYOUT'), 'layout reasoning is rendered');
  eq(log.querySelector('.trace-thought-details').open, false, 'layout reasoning starts collapsed');
});


test('320px standalone long tool stays within viewport', () => {
  const long = 'UNBREAKABLE_SINGLE_COMMAND_'.repeat(80);
  start(long); end({output:long});
  count(log, '.trace-card', 0);
  const step = log.querySelector('.step'); step.open = true;
  check(document.documentElement.clientWidth === 320, 'not a 320px viewport');
  check(document.documentElement.scrollWidth <= 321, 'document overflows: '+document.documentElement.scrollWidth);
  check(log.scrollWidth <= log.clientWidth + 1, 'log overflows: '+log.scrollWidth+' > '+log.clientWidth);
  for (const n of [step, step.querySelector('summary'), step.querySelector('.cmd'), step.querySelector('.tool-output')]) {
    const r = n.getBoundingClientRect();
    check(r.left >= -1 && r.right <= 321, n.className+' extends beyond viewport: '+r.left+'..'+r.right);
  }
});


test('legacy thoughts and unfinished reasoning close at real event boundaries', () => {
  show({type:'thought', text:'PRIVATE_OLD_THOUGHT'});
  const old = log.querySelector('.trace-thought');
  eq(old.dataset.traceState, 'completed', 'old thought completes immediately');
  check(!old.textContent.includes('running'), 'old thought is not running');
  show({type:'reasoning', thought_id:'one', delta:'PRIVATE_REASONING_ONE'});
  show({type:'reasoning', thought_id:'two', delta:'PRIVATE_REASONING_TWO'});
  const rows = [...log.querySelectorAll('.trace-thought')];
  eq(rows.length, 3, 'all observed thoughts retained');
  eq(rows[1].dataset.traceState, 'running', 'first reasoning initially running');
  eq(rows[2].dataset.traceState, 'running', 'second reasoning initially running');
  show({type:'tool_start', name:'bash', args:{command:'true'}});
  for (const row of rows) {
    eq(row.dataset.traceState, 'completed', 'tool boundary completes reasoning without thought_done');
    check(!row.textContent.includes('running'), 'completed thought is not running');
  }
  check(log.textContent.includes('PRIVATE_'), 'thought bodies are rendered');
  check([...log.querySelectorAll('.trace-thought-details')].every(details => !details.open), 'thought bodies start collapsed');
  reset();
  const fragment = document.createDocumentFragment();
  replay([{type:'thought', text:'PRIVATE_HISTORY'},
    {type:'reasoning', thought_id:'history', delta:'PRIVATE_HISTORY_REASONING'}], false, fragment);
  const historyRows = [...fragment.querySelectorAll('.trace-thought')];
  eq(historyRows.length, 2, 'both historical thoughts rendered');
  for (const row of historyRows) {
    eq(row.dataset.traceState, 'completed', 'closed history thought completed');
    check(!row.textContent.includes('running'), 'closed history is not running');
  }
});

test('legacy tool results only infer success from a bash exit zero', () => {
  const fragment = document.createDocumentFragment();
  replay([
    {type:'tool', name:'read_file', args:{path:'file.txt'}, ok:true, status:'done'},
    {type:'tool', name:'read_file', args:{path:'file.txt'}, ok:true, status:'exit 0'},
    {type:'tool', name:'bash', args:{command:'true'}, ok:true, status:'done'},
    {type:'tool', name:'bash', args:{command:'true'}, ok:true, status:'exit 0'}
  ], false, fragment);
  const rows = [...fragment.querySelectorAll('.step')];
  eq(rows.length, 4, 'all legacy tools rendered');
  for (const row of rows.slice(0, 3)) {
    eq(row.dataset.traceState, 'unknown', 'ambiguous legacy result is unknown');
    check(!row.querySelector('.status').textContent.includes('success'), 'ambiguous result not labelled success');
  }
  eq(rows[3].dataset.traceState, 'success', 'bash exit zero is success');
  check(rows[3].querySelector('.status').textContent.startsWith('success'), 'confirmed success is displayed');
  reset();
  show({type:'tool_start', name:'read_file', args:{path:'live.txt'}});
  show({type:'tool_end', ok:true, status:'done'});
  const live = log.querySelector('.step');
  eq(live.dataset.traceState, 'unknown', 'ambiguous live non-bash result is unknown');
  check(!live.querySelector('.status').textContent.includes('success'), 'live non-bash result not labelled success');
});

test('live summary exposes and removes localized accessible running state', async () => {
  show({type:'reasoning', delta:'PRIVATE_LIVE'});
  show({type:'tool_start', name:'bash', args:{command:'true'}});
  const title = log.querySelector('.trace-card > summary');
  const label = () => title.querySelector('.trace-live-label');
  check(label(), 'live summary has accessible running state');
  eq(label().getAttribute('aria-label'), 'Running', 'English running accessible label');
  const dot = title.querySelector('.trace-live-dot');
  check(dot && dot.getAttribute('aria-hidden') === 'true', 'decorative dot hidden from accessibility tree');
  freehandLanguage('zh');
  eq(label().getAttribute('aria-label'), '运行中', 'Chinese running accessible label');
  freehandLanguage('en');
  eq(label().getAttribute('aria-label'), 'Running', 'English accessible label restored');
  freehandLanguage('zh');
  show({type:'text', delta:'answer'});
  await translationSettled();
  eq(label(), null, 'ended summary removes running accessible label');
  eq(title.querySelector('.trace-live-dot'), null, 'ended summary removes running dot');
  freehandLanguage('en');
  eq(label(), null, 'language switch does not restore ended running state');
});

test('raw English tool status equal to a tooltip is never translated as chrome', async () => {
  const raw = 'Duration supplied by the server.';
  show({type:'tool_start', name:'read_file', args:{path:'file.txt'}});
  show({type:'tool_end', ok:false, status:raw});
  const status = log.querySelector('.step .status');
  eq(status.textContent, raw, 'raw English status');
  // Set the same generated tooltip independently, so the attribute should translate
  // while the identical tool-provided text node must not.
  status.title = raw;
  freehandLanguage('zh');
  await translationSettled();
  eq(status.textContent, raw, 'Chinese mode preserves raw status text');
  eq(status.title, '耗时由服务器提供。', 'generated tooltip translates');
  freehandLanguage('en');
  eq(status.textContent, raw, 'English mode preserves raw status text');
  eq(status.title, raw, 'English tooltip restored');
});

test('real i18n switches live trace chrome and restores protected content', async () => {
  show({type:'reasoning', delta:'secret', started_at_ms:1000});
  show({type:'tool_start', call_id:'i18n', name:'bash', args:{command:'Thinking', description:'Working'}, started_at_ms:2000});
  const card = log.querySelector('.trace-card'), tool = card.querySelector('.step');
  card.open = true;
  const title = card.querySelector(':scope > summary'), status = tool.querySelector('.status');
  const description = tool.querySelector('.cmd'), command = tool.querySelector('.raw-command');
  const output = tool.querySelector('.tool-output'), indicator = tool.querySelector('.trace-view');
  eq(title.textContent, 'Thinking 1 observed · Tools 1', 'English summary');
  eq(status.textContent, 'running', 'English running status');
  freehandLanguage('zh');
  eq(document.documentElement.lang, 'zh-CN', 'Chinese document language');
  eq(title.textContent, '思考 1 已观察 · 工具 1', 'Chinese summary');
  eq(title.title, '思考计数包含已观察到的片段；服务商可能拆分或省略这些片段。', 'Chinese observed tooltip');
  eq(status.textContent, '运行中', 'Chinese running status');
  eq(indicator.querySelector('.trace-view-collapsed').textContent, '详情', 'Chinese disclosure');
  eq(description.textContent, 'Working', 'description is not translated');
  eq(tool.querySelector('summary').title, 'Working', 'description tooltip is not translated');
  eq(command.textContent, 'Thinking', 'command is not translated');
  show({type:'tool_end', call_id:'i18n', tool_state:'failed', status:'exit 17', duration_ms:2000,
    ended_at_ms:4000, output:'Thinking'});
  await translationSettled();
  eq(status.textContent, '失败 · exit 17 · 2s', 'dynamic status translated, detail retained');
  eq(status.title, '耗时由服务器提供。', 'dynamic status tooltip translated');
  eq(title.textContent, '思考 1 已观察 · 工具 1 · 1 条失败', 'updated Chinese summary');
  eq(output.textContent, 'Thinking', 'output is not translated');
  eq(indicator.querySelector('.trace-view-expanded').textContent, '隐藏', 'expanded label translated');
  freehandLanguage('en');
  eq(document.documentElement.lang, 'en', 'English document language');
  eq(title.textContent, 'Thinking 1 observed · Tools 1 · 1 failed', 'English updated summary restored');
  eq(status.textContent, 'failed · exit 17 · 2s', 'English updated status restored');
  eq(status.title, 'Duration supplied by the server.', 'English tooltip restored');
  eq(description.textContent, 'Working', 'description still unchanged');
  eq(command.textContent, 'Thinking', 'command still unchanged');
  eq(output.textContent, 'Thinking', 'output still unchanged');
});

test('real i18n translates dynamic elapsed summary, usage and tooltips in both directions', async () => {
  freehandLanguage('zh');
  drawOpening({history:[
    {type:'reasoning', thought_id:'t', delta:'secret', started_at_ms:1000, ended_at_ms:2000},
    {type:'tool', call_id:'t1', name:'bash', args:{command:'echo 1'}, tool_state:'success', done:true,
      started_at_ms:3000, ended_at_ms:5000, duration_ms:2000, output:'ok'},
  ], state:{busy:false}, session_elapsed:{duration_ms:3000,complete:false}});
  drawUsage({turn_id:'translated',usage_complete:false,usage:{fresh_input:55,output:13,cache_read:40,cache_write:20,reasoning:3}});
  await translationSettled();
  const title=log.querySelector('.trace-card > summary'), usage=log.querySelector('.turn-usage');
  const elapsed=$('session-elapsed');
  eq(title.textContent, '思考 1 · 工具 1 · 耗时 4s', 'translated recorded elapsed summary');
  eq(title.title, '耗时是已记录服务器墙钟时间戳的跨度；时钟变化可能影响结果。', 'translated elapsed tooltip');
  eq([...usage.children].map(n=>n.textContent).join(' · '), '↑ 55 · ↓ 13 · 缓存 34% · 推理 3 · 部分', 'translated usage');
  eq(usage.getAttribute('aria-label'), '报告的本轮 Token 用量', 'translated usage aria label');
  eq(usage.title, '新输入不包含已报告的缓存读写；输出包含推理 Token。部分表示某些请求用量未被报告。', 'translated usage tooltip');
  eq(elapsed.textContent, '3s 部分', 'translated session elapsed');
  eq(elapsed.title, '已记录的已完成用户轮次耗时之和，由服务器单调时钟测量；不包括未记录的轮次和空闲时间。', 'translated session tooltip');
  drawSessionElapsed({duration_ms:5000,complete:false});
  await translationSettled();
  eq(elapsed.textContent, '5s 部分', 'dynamic elapsed replacement translated');
  freehandLanguage('en');
  eq(title.textContent, 'Thinking 1 · Tools 1 · 4s elapsed', 'English elapsed summary restored');
  eq(title.title, 'Elapsed is the span of recorded server wall-clock timestamps; clock changes can affect it.', 'English elapsed tooltip restored');
  eq([...usage.children].map(n=>n.textContent).join(' · '), '↑ 55 · ↓ 13 · Cache 34% · Reasoning 3 · partial', 'English usage restored');
  eq(usage.getAttribute('aria-label'), 'Reported turn token usage', 'English aria label restored');
  eq(usage.title, 'Fresh input excludes reported cache reads and writes; output includes any reasoning tokens. Partial means some request usage was not reported.', 'English usage tooltip restored');
  eq(elapsed.textContent, '5s partial', 'latest English elapsed restored');
  eq(elapsed.title, 'Sum of recorded completed user-turn durations, measured by the server monotonic clock; excludes unrecorded turns and idle time.', 'English session tooltip restored');
});

test('trace chrome and command text retain readable contrast in light and dark themes', () => {
  show({type:'reasoning', delta:'secret'}); start('echo contrast'); end();
  const card=log.querySelector('.trace-card'); card.open=true;
  const summary=card.querySelector(':scope > summary'), command=card.querySelector('.cmd');
  for (const theme of ['light','dark']) {
    applyTheme(theme);
    const bg=getComputedStyle(card).backgroundColor;
    for (const node of [summary, command, card.querySelector('.trace-thought')]) {
      const fg=getComputedStyle(node).color, ratio=contrast(fg,bg);
      check(ratio >= 4.5, theme+' '+node.className+' contrast '+ratio.toFixed(2)+' ('+fg+' on '+bg+')');
    }
  }
});

test('expanded long commands wrap visibly, both grouped and standalone', () => {
  const command='unbroken_command_0123456789'.repeat(45);
  for (const grouped of [false,true]) {
    reset();
    if (grouped) show({type:'reasoning',delta:'secret'});
    start(command); end();
    const card=log.querySelector('.trace-card'); if (card) card.open=true;
    const tool=log.querySelector('.step'); tool.open=true;
    const cmd=tool.querySelector('.cmd'), style=getComputedStyle(cmd);
    eq(cmd.textContent, command, 'complete command retained');
    check(['pre-wrap','normal','break-spaces'].includes(style.whiteSpace), 'expanded command wraps');
    check(['anywhere','break-word'].includes(style.overflowWrap), 'unbroken text can break');
    check(cmd.scrollHeight > parseFloat(style.lineHeight)*2, 'command actually spans multiple lines');
    check(cmd.scrollHeight <= cmd.clientHeight+1 && cmd.scrollWidth <= cmd.clientWidth+1, 'expanded command is not clipped');
    check(document.documentElement.scrollWidth <= 321, 'no horizontal page overflow');
  }
});

for (const grouped of [true, false]) test((grouped ? 'grouped card and tool' : 'standalone tool') + ' disclosure indicators track open state', () => {
  {
    reset();
    if (grouped) show({type:'reasoning',delta:'secret'});
    start('echo indicator', {description:'Inspect indicator'}); end();
    const card=log.querySelector('.trace-card');
    if (card) {
      const summary=card.querySelector(':scope > summary');
      const style=el('style'); style.textContent='.trace-card > summary::after { transition: none !important; }';
      document.head.append(style);
      card.open=false;
      const closed=getComputedStyle(summary,'::after');
      check(closed.content !== 'none' && closed.content !== 'normal', 'card has a collapsed indicator');
      const closedTransform=closed.transform;
      card.open=true;
      const openTransform=getComputedStyle(summary,'::after').transform;
      style.remove();
      check(closedTransform !== openTransform, 'card indicator changes when opened');
    }
    const tool=log.querySelector('.step'), collapsed=tool.querySelector('.trace-view-collapsed'), expanded=tool.querySelector('.trace-view-expanded');
    tool.open=false;
    check(shown(collapsed) && !shown(expanded), (grouped?'grouped':'standalone')+' collapsed shows Details only');
    tool.open=true;
    check(!shown(collapsed) && shown(expanded), (grouped?'grouped':'standalone')+' expanded shows Hide only');
  }
});

test('Enter and Space operate focused card and tool disclosures', async () => {
  show({type:'reasoning',delta:'secret'}); start('echo keyboard',{description:'Keyboard disclosure'}); end();
  const card=log.querySelector('.trace-card'), tool=card.querySelector('.step');
  for (const node of [card, tool]) {
    if (node === tool) card.open=true;
    node.open=false;
    const summary=node.querySelector(':scope > summary');
    summary.focus();
    eq(document.activeElement, summary, 'summary is keyboard-focusable');
    await pressKey('Enter');
    check(node.open, 'Enter opens '+node.className);
    await pressKey('Space');
    check(!node.open, 'Space closes '+node.className);
    await pressKey('Space');
    check(node.open, 'Space opens '+node.className);
    await pressKey('Enter');
    check(!node.open, 'Enter closes '+node.className);
  }
});

test('Enter and Space operate the standalone tool disclosure', async () => {
  start('echo standalone',{description:'Standalone keyboard disclosure'}); end();
  const tool=log.querySelector('.step'), summary=tool.querySelector(':scope > summary');
  check(!log.querySelector('.trace-card'), 'tool is standalone');
  tool.open=false; summary.focus();
  eq(document.activeElement, summary, 'standalone summary is keyboard-focusable');
  await pressKey('Enter'); check(tool.open, 'Enter opens standalone tool');
  await pressKey('Space'); check(!tool.open, 'Space closes standalone tool');
  await pressKey('Space'); check(tool.open, 'Space opens standalone tool');
  await pressKey('Enter'); check(!tool.open, 'Enter closes standalone tool');
});

test('trace density controls preserve live and nested tool disclosure states', async () => {
  view.session = 'a'; view.state = {title: 'A'};
  const completed = document.createElement('details');
  completed.className = 'trace-card'; completed.open = true;
  const completedBody = document.createElement('div'); completedBody.className = 'trace-body';
  const completedStep = document.createElement('details'); completedStep.className = 'step'; completedStep.open = true;
  completedBody.append(completedStep); completed.append(document.createElement('summary'), completedBody);
  const running = document.createElement('details'); running.className = 'trace-card'; running.open = true;
  const runningBody = document.createElement('div'); runningBody.className = 'trace-body';
  const liveWork = document.createElement('div'); liveWork.className = 'work live'; runningBody.append(liveWork);
  running.append(document.createElement('summary'), runningBody); log.append(completed, running);
  await new Promise(requestAnimationFrame);
  $('more').click();
  [...document.querySelectorAll('.pop button')].find(b => b.textContent.trim() === 'Collapse completed traces').click();
  await new Promise(requestAnimationFrame);
  check(!completed.open && running.open, 'collapse keeps live card open');
  check(completedStep.open, 'collapse does not change nested tool disclosure');
  completed.open = true;
  await new Promise(requestAnimationFrame);
  check(completed.open, 'manual card reopen wins over ordinary sync');
  $('more').click();
  [...document.querySelectorAll('.pop button')].find(b => b.textContent.trim() === 'Expand traces').click();
  await new Promise(requestAnimationFrame);
  check(completed.open && running.open, 'expand opens every card');
});

test('density menu actions follow the two-card threshold', async () => {
  view.session = 'a'; view.state = {title: 'A'};
  const card = () => { const node = document.createElement('details'); node.className = 'trace-card'; return node; };
  const a = card(), b = card();
  const checkMenu = expected => {
    $('more').click();
    const labels = [...document.querySelectorAll('.pop button')].map(b => b.textContent.trim());
    for (const label of ['Expand traces', 'Collapse completed traces']) eq(labels.includes(label), expected, label + ' threshold');
    closeMenus();
  };
  checkMenu(false);
  log.append(a); await new Promise(requestAnimationFrame); checkMenu(false);
  log.append(b); await new Promise(requestAnimationFrame); checkMenu(true);
  b.remove(); await new Promise(requestAnimationFrame); checkMenu(false);
});

test('density mode resets when changing session history', async () => {
  const card = () => { const node = document.createElement('details'); node.className = 'trace-card'; node.open = true; return node; };
  const a = card(), b = card(); log.append(a, b);
  traceDisclosure.setMode('collapsed-completed');
  check(!a.open && !b.open, 'old session collapsed');
  drawHistory([], false);
  const next = card(), next2 = card(); log.append(next, next2);
  await new Promise(requestAnimationFrame);
  eq(traceDisclosure.mode, 'auto', 'new session starts in auto mode');
  check(next.open && next2.open, 'old session mode does not affect new cards');
});

test('plan card renders complete snapshots before traces and derives accessible progress', async () => {
  view.session = 'session-a';
  const id = 'plan-0123456789abcdef0123456789abcdef';
  const plan = {plan_id:id, turn_id:'boot-t1', revision:1, updated_at_ms:10,
    steps:[{id:'done',title:'<unsafe>',status:'completed'},{id:'work',title:'Working',status:'in_progress'},
      {id:'later',title:'Later',status:'pending'}], counts:{pending:99,in_progress:99,completed:99,total:99}};
  showEvent({type:'plan_updated',session:'session-a',boot:'boot',plan_touched:true,plan_revision:1,plan});
  const card = log.querySelector('#plan-card');
  check(card && log.firstElementChild === card, 'plan card is first');
  eq(card.querySelectorAll('.plan-step').length, 3, 'all plan steps');
  eq(card.querySelector('.plan-step-title').textContent, '<unsafe>', 'title is text');
  eq(card.querySelectorAll('.plan-card-count')[0].textContent, '1/3', 'derived count');
  eq(card.querySelector('.plan-progress').getAttribute('aria-valuenow'), '1', 'accessible completed count');
  eq(card.querySelector('.plan-progress-fill').style.width, '33%', 'floored progress');
  start('echo trace'); end();
  check(log.firstElementChild === card, 'traces do not displace plan card');
});

test('plan revision ordering, clear, duplicate and malformed snapshots are safe', () => {
  view.session = 'session-a';
  const id = 'plan-0123456789abcdef0123456789abcdef';
  const plan = revision => ({plan_id:id,turn_id:null,revision,updated_at_ms:1,steps:[{id:'a',title:'A',status:'pending'}]});
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:4,plan:plan(4)});
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:3,plan:plan(3)});
  eq(view.planRevision, 4, 'stale revision ignored');
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:4,plan:plan(4)});
  eq(log.querySelectorAll('#plan-card').length, 1, 'duplicate does not duplicate card');
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:5,plan:null});
  check(log.querySelector('#plan-card').classList.contains('plan-empty'), 'clear is empty state');
  showEvent({type:'plan_updated',session:'other',boot:'b',plan_touched:true,plan_revision:6,plan:plan(6)});
  eq(view.planRevision, 5, 'other session ignored');
  showEvent({type:'plan_updated',session:'session-a',boot:'new-boot',plan_touched:true,plan_revision:6,plan:plan(6)});
  eq(view.planRevision, 5, 'boot change ignored by current stream');
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:6,plan:plan(6)});
  eq(view.planRevision, 6, 'same boot accepts newer revision');
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:7,plan:{steps:[{id:'a',title:'A',status:'bad'}]}});
  eq(view.planRevision, 6, 'malformed snapshot ignored');
});

test('plan chrome translates while step titles remain model text', async () => {
  view.session = 'session-a';
  const id = 'plan-0123456789abcdef0123456789abcdef';
  showEvent({type:'plan_updated',session:'session-a',boot:'b',plan_touched:true,plan_revision:1,
    plan:{plan_id:id,turn_id:null,revision:1,updated_at_ms:1,steps:[{id:'a',title:'Completed',status:'completed'}]}});
  freehandLanguage('zh'); await translationSettled();
  const card = log.querySelector('#plan-card');
  eq(card.querySelector('h2').textContent, '计划', 'plan heading translated');
  eq(card.querySelector('.plan-step-status').textContent, '已完成', 'status translated');
  eq(card.querySelector('.plan-step-title').textContent, 'Completed', 'step title not translated');
  eq(card.querySelector('.plan-progress-label').textContent, '已完成 1/1', 'progress text translated');
  eq(card.querySelector('.plan-card-count').getAttribute('aria-label'), '已完成 1/1 个步骤', 'count accessible text translated');
  eq(card.querySelector('.plan-progress').getAttribute('aria-valuetext'), '已完成 1/1 个步骤', 'progress accessible text translated');
  freehandLanguage('en'); await translationSettled();
  eq(card.querySelector('.plan-progress-label').textContent, '1/1 completed', 'progress restored');
  eq(card.querySelector('.plan-progress').getAttribute('aria-valuetext'), '1 of 1 steps completed', 'accessible progress restored');
});


function planFixture(revision = 1, title = 'Current plan', boot = 'boot') {
  return { boot, plan_touched: true, plan_revision: revision,
    plan: { plan_id:'plan-0123456789abcdef0123456789abcdef',turn_id:'boot-t1',revision,updated_at_ms:revision,
      steps:[{id:'a',title,status:'in_progress'},{id:'b',title:'Second',status:'in_progress'},{id:'c',title:'Done',status:'completed'}] } };
}
function openingFixture(revision = 1, title, boot = 'boot') {
  return { ...planFixture(revision, title, boot), history:[], state:{cwd:'project'}, seq:1, asset_ticket:'fixture-ticket' };
}
function jobFixture(id, revision, state = 'running', stopCapability = true, session = 'session-a') {
  return {job_id:id, session_id:session, kind:'subtask', label:'Job '+id, state,
    started_at:Math.floor(Date.now()/1000)-5, stop_capability:stopCapability, revision};
}
function jobsState(session, revision, items) { return {id:session, cwd:'project', jobs:{revision, items}}; }
async function flushFixture() { await new Promise(resolve => setTimeout(resolve, 0)); }

test('background jobs clear on disconnect and session switch', () => {
  view.session = 'session-a';
  applyJobsSnapshot(jobsState('session-a', 1, [jobFixture('a', 1)]));
  eq(jobsRevision, 1, 'job revision loaded');
  count($('background-jobs-list'), '.background-job', 1);
  check(!$('background-jobs').hidden, 'jobs shown before disconnect');
  stopListening();
  eq(jobsRevision, -1, 'disconnect resets jobs revision');
  count($('background-jobs-list'), '.background-job', 0);
  check($('background-jobs').hidden, 'disconnect hides jobs');
  view.session = 'session-a';
  applyJobsSnapshot(jobsState('session-a', 2, [jobFixture('b', 2)]));
  count($('background-jobs-list'), '.background-job', 1);
  stopListening();
  view.session = 'session-b';
  eq(jobsRevision, -1, 'session switch starts without old jobs revision');
  count($('background-jobs-list'), '.background-job', 0);
  check($('background-jobs').hidden, 'session switch does not retain old jobs');
});

test('background jobs revision gap fetches authoritative state snapshot', async () => {
  view.session = 'session-a';
  applyJobsSnapshot(jobsState('session-a', 4, [jobFixture('a', 4)]));
  const requested = [];
  apiHandler = url => {
    requested.push(url);
    return Promise.resolve({state:jobsState('session-a', 8, [jobFixture('fresh', 8)])});
  };
  applyJobsDelta({type:'jobs_updated', session:'session-a', revision:6, upsert:[jobFixture('skipped', 6)], remove:[]});
  await flushFixture();
  eq(requested.length, 1, 'gap requests exactly one state snapshot');
  eq(requested[0], '/api/sessions/session-a/state', 'gap requests current session state');
  eq(jobsRevision, 8, 'authoritative snapshot revision replaces stale projection');
  count($('background-jobs-list'), '.background-job', 1);
  eq($('background-jobs-list').querySelector('.background-job-label').textContent, 'Job fresh', 'snapshot replaces jobs after gap');
  check(!$('background-jobs-list').textContent.includes('skipped'), 'skipped delta never renders');
});

test('old-session jobs events are ignored', () => {
  view.session = 'session-b';
  applyJobsSnapshot(jobsState('session-b', 3, [jobFixture('current', 3, 'running', true, 'session-b')]));
  show({type:'jobs_updated', session:'session-a', revision:4,
    upsert:[jobFixture('old', 4, 'running', true, 'session-a')], remove:[]});
  eq(jobsRevision, 3, 'old session event cannot advance revision');
  count($('background-jobs-list'), '.background-job', 1);
  eq($('background-jobs-list').querySelector('.background-job-label').textContent, 'Job current', 'old session event cannot replace current rows');
});

test('background job stop control follows server snapshot state exactly', () => {
  view.session = 'session-a';
  applyJobsSnapshot(jobsState('session-a', 1, [jobFixture('unknown', 1, 'unknown', true)]));
  let row = $('background-jobs-list').querySelector('.background-job');
  eq(row.querySelector('.background-job-state').textContent, 'Unknown', 'restart unknown state shown');
  count(row, '.background-job-stop', 0);

  applyJobsSnapshot(jobsState('session-a', 2, [jobFixture('running', 2, 'running', true)]));
  row = $('background-jobs-list').querySelector('.background-job');
  const runningStop = row.querySelector('.background-job-stop');
  check(runningStop, 'running job shows stop');
  eq(runningStop.disabled, false, 'running stop enabled');
  eq(runningStop.getAttribute('aria-label'), 'Stop job: Job running', 'running stop has exact accessible label');

  applyJobsSnapshot(jobsState('session-a', 3, [jobFixture('stopping', 3, 'stopping', true)]));
  row = $('background-jobs-list').querySelector('.background-job');
  const stoppingStop = row.querySelector('.background-job-stop');
  check(stoppingStop, 'stopping job keeps stop control visible');
  eq(stoppingStop.disabled, true, 'stopping stop disabled');

  for (const [revision, state] of [[4,'completed'], [5,'failed'], [6,'cancelled']]) {
    applyJobsSnapshot(jobsState('session-a', revision, [jobFixture(state, revision, state, true)]));
    row = $('background-jobs-list').querySelector('.background-job');
    eq(row.querySelector('.background-job-state').textContent, state[0].toUpperCase()+state.slice(1), state+' label');
    count(row, '.background-job-stop', 0);
  }
});

test('opening, hello replay, replacement, old pages and clears keep one current card', () => {
  view.session = 'session-a';
  drawOpening(openingFixture(5));
  const card = log.querySelector('#plan-card'), title = card.querySelector('.plan-step-title');
  show({type:'hello', boot:'boot', state:{...planFixture(4),busy:false}});
  eq(view.planRevision, 5, 'hello cannot roll back');
  show({type:'hello', boot:'boot', state:{plan_touched:false,plan_revision:0,plan:null}});
  eq(view.planRevision, 5, 'untouched hello cannot roll back');
  show({type:'plan_updated',session:'session-a',...planFixture(5)});
  eq(card.querySelector('.plan-step-title'), title, 'duplicate retains node identity');
  eq(announcements.length, 0, 'opening and duplicate replay do not announce');
  drawOpening({...openingFixture(4), history:[{type:'plan',plan_revision:99,plan:null}]});
  eq(view.planRevision, 5, 'replacement opening cannot roll back');
  eq(log.firstElementChild, card, 'replacement keeps card first');
  const fragment = olderFragment([{type:'plan',...planFixture(1,'Old')},{type:'plan_updated',...planFixture(99,'Must not replay')}]);
  log.append(fragment);
  eq(view.planRevision, 5, 'old pages cannot overwrite current plan');
  eq(card.querySelector('.plan-step-title'), title, 'pagination keeps current nodes');
  count(log, '#plan-card', 1);
  show({type:'plan_updated',session:'session-a',...planFixture(6)});
  show({type:'plan_updated',session:'session-a',...planFixture(7),plan:null});
  eq(announcements.join('|'), 'Plan updated|Plan cleared', 'one announcement per accepted update');
  check(card.classList.contains('plan-empty'), 'explicit clear stays visible');
  count(card, '[role="progressbar"]', 0); count(card, '.plan-card-count', 0);
});

test('plan-only events never close edits, advance trace clocks or invent chat progress', () => {
  view.session = 'session-a';
  start('echo active');
  const tool = view.tool, group = view.group;
  const editing = document.createElement('div'); log.append(editing); view.editing = editing; view.clock = 123;
  show({type:'plan_updated',session:'other',...planFixture(1)});
  eq(view.editing, editing, 'wrong session cannot close edit');
  show({type:'plan_updated',session:'session-a',...planFixture(1)});
  eq(view.clock, 123, 'plan event does not advance trace clock');
  eq(view.editing, editing, 'plan event cannot close edit');
  eq(view.tool, tool, 'active tool retained'); eq(view.group, group, 'group retained');
  showEvent({type:'plan',...planFixture(99)});
  eq(view.editing, editing, 'history plan event is independent');
  view.editing = null;
  end({ok:false,status:'failed'});
  eq(view.planRevision, 1, 'tool failure cannot mark or clear plan');
  eq(view.plan.counts.in_progress, 2, 'multiple in progress retained');
  show({type:'retry',attempt:1});
  eq(view.planRevision, 1, 'rollback does not reset plan');
});

test('malformed snapshots heal once without replacing first revision or disturbing traces', async () => {
  view.session = 'session-a'; drawOpening(openingFixture(2));
  let resolve, requests = 0;
  apiHandler = () => { requests++; return new Promise(r => { resolve = r; }); };
  const card = log.querySelector('#plan-card'), title = card.querySelector('.plan-step-title');
  show({type:'plan_updated',session:'session-a',...planFixture(2,'Conflicting')});
  show({type:'plan_updated',session:'session-a',...planFixture(3),plan:{steps:[]}});
  eq(requests, 1, 'recovery request throttled');
  eq(card.querySelector('.plan-step-title'), title, 'malformed update leaves DOM intact');
  eq(view.planRevision, 2, 'conflict keeps first payload');
  resolve(openingFixture(4,'Healed')); await flushFixture();
  eq(view.planRevision, 4, 'new authoritative snapshot accepted');
  eq(log.firstElementChild, card, 'healing keeps card identity');
  eq(card.querySelector('.plan-step-title').textContent, 'Healed', 'healed text');
});

test('real session lifecycle drops late streams and recovery, restores new boot snapshots', async () => {
  let deferred;
  apiHandler = url => {
    if (url.includes('session-b')) return Promise.resolve(openingFixture(1,'B','boot-b'));
    return Promise.resolve(openingFixture(8,'A','boot-a'));
  };
  let openError;
  const first = openSession('session-a').catch(error => { openError = error; }); await flushFixture();
  if (openError) throw openError;
  const streamA = EventSource.instances.at(-1);
  check(streamA, 'A stream created');
  streamA.emit({type:'hello',boot:'boot-a',resumed:true,state:{...planFixture(8,'A','boot-a')}});
  await first;
  eq(view.planRevision, 8, 'A opening restored');
  apiHandler = () => new Promise(resolve => { deferred = resolve; });
  requestPlanSnapshot();
  apiHandler = () => Promise.resolve(openingFixture(1,'B','boot-b'));
  const second = openSession('session-b'); await flushFixture();
  const streamB = EventSource.instances.at(-1);
  streamB.emit({type:'hello',boot:'boot-b',resumed:true,state:{...planFixture(1,'B','boot-b')}});
  await second;
  const card = log.querySelector('#plan-card');
  streamA.emit({type:'plan_updated',session:'session-a',...planFixture(99,'Late A','boot-a')});
  deferred(openingFixture(99,'Late recovery','boot-a')); await flushFixture();
  eq(view.planRevision, 1, 'late old stream and recovery ignored');
  eq(card.querySelector('.plan-step-title').textContent, 'B', 'B isolated');
  streamB.emit({type:'hello',boot:'boot-b',snapshot:openingFixture(2,'B resumed','boot-b'),state:{cwd:'project',...planFixture(2,'B resumed','boot-b')}});
  eq(view.planRevision, 2, 'expired cursor replacement accepted');
  apiHandler = () => Promise.resolve(openingFixture(1,'Restarted','new-boot'));
  streamB.emit({type:'plan_updated',session:'session-b',...planFixture(10,'Wrong boot','new-boot')});
  await flushFixture();
  const restarted = EventSource.instances.at(-1);
  check(restarted !== streamB, 'new boot reopens session');
  restarted.emit({type:'hello',boot:'new-boot',resumed:true,state:{cwd:'project',...planFixture(1,'Restarted','new-boot')}});
  await flushFixture();
  eq(view.planRevision, 1, 'new boot opening establishes authoritative revision');
  eq(log.querySelector('.plan-step-title').textContent, 'Restarted', 'restart snapshot restored');
  stopListening();
  eq(view.planRevision, 0, 'stopping clears local revision'); count(log, '#plan-card', 0);
  drawOpening({history:[],state:{}});
  count(log, '#plan-card', 0); check(!log.textContent.includes('0/0'), 'old session never invents progress');
});

for (const width of [320,375,480,760,1280]) {
  test('plan and expanded trace fit '+width+'px in both languages and themes', async () => {
    parent.document.querySelector('iframe').style.width = width+'px';
    try {
      view.session = 'session-a';
      const snapshot = planFixture(1);
      snapshot.plan.steps = Array.from({length:50}, (_,i) => ({id:'s'+i,title: i === 0 ? '<img src=x onerror=alert(1)>' : 'X'.repeat(200),status:i%3===0?'completed':i%3===1?'in_progress':'pending'}));
      applyPlanSnapshot(snapshot, {boot:'boot'});
      show({type:'reasoning',delta:'Layout thinking'}); start('LONG_COMMAND_'.repeat(80)); end({output:'LONG_OUTPUT_'.repeat(80)});
      log.querySelectorAll('details').forEach(n => { n.open = true; });
      for (const language of ['en','zh']) for (const theme of ['light','dark']) {
        freehandLanguage(language); applyTheme(theme); await translationSettled();
        eq(innerWidth, width, 'actual iframe viewport');
        const card = log.querySelector('#plan-card'), frame = document.documentElement.getBoundingClientRect();
        eq(log.firstElementChild, card, 'plan leads traces');
        eq(card.querySelectorAll('.plan-step').length, 50, '50 steps');
        count(card, 'img', 0); count(card, 'script', 0);
        check(document.documentElement.scrollWidth <= width+1, 'document overflow at '+width);
        check(log.scrollWidth <= log.clientWidth+1, 'log overflow at '+width);
        check(card.getBoundingClientRect().width <= 761, '760px reading width cap');
        for (const node of card.querySelectorAll('.plan-step,.plan-step-title,.plan-step-status,.plan-progress,.plan-progress-label')) {
          const box = node.getBoundingClientRect();
          check(box.left >= frame.left-1 && box.right <= frame.right+1, node.className+' overflow at '+width);
          check(node.scrollWidth <= node.clientWidth+1, node.className+' clipped at '+width);
        }
        const progress = card.querySelector('[role="progressbar"]');
        eq(progress.getAttribute('aria-valuemax'),'50','accessible total');
        eq(progress.getAttribute('aria-valuenow'),'17','accessible completed count');
        check(card.querySelector('h2').id === card.getAttribute('aria-labelledby'), 'heading labels region');
        if (matchMedia('(prefers-reduced-motion: reduce)').matches)
          eq(getComputedStyle(card.querySelector('.plan-progress-fill')).transitionDuration,'0s','reduced motion disables progress transition');
      }
      const before = log.scrollTop = 200;
      show({type:'plan_updated',session:'session-a',...snapshot,plan_revision:2,plan:{...snapshot.plan,revision:2,steps:snapshot.plan.steps.map(step => ({...step,status:'completed'}))}});
      eq(log.scrollTop,before,'plan update does not force scrolling');
    } finally { parent.document.querySelector('iframe').style.width = '320px'; await translationSettled(); }
  });
}

test('density actions are in the top-right session menu, not the main page', async () => {
  const actual = new DOMParser().parseFromString(actualIndex, 'text/html');
  const pageButtons = [...actual.querySelectorAll('main button')];
  check(!actual.querySelector('main [data-trace-density], main #trace-density'), 'no density controls in actual main page');
  check(!pageButtons.some(b => /^(Expand traces|Collapse completed traces)$/.test(b.textContent.trim())), 'no density action buttons in actual main page');
  view.session = 'session-a'; view.state = { title: 'A' };
  const card = () => { const node = document.createElement('details'); node.className = 'trace-card'; node.open = true; return node; };
  const a = card(), b = card(); log.append(a, b);
  await new Promise(requestAnimationFrame);
  $('more').click();
  const menu = document.querySelector('.pop[role="menu"]');
  check(menu && view.menuFrom === $('more'), 'top-right session menu opens');
  const collapse = [...menu.querySelectorAll('button')].find(b => b.textContent.trim() === 'Collapse completed traces');
  check(collapse, 'menu contains collapse action');
  collapse.click(); await new Promise(requestAnimationFrame);
  check(!a.open && !b.open, 'menu collapse affects completed cards');
  $('more').click();
  const expanded = [...document.querySelectorAll('.pop button')].find(b => b.textContent.trim() === 'Expand traces');
  check(expanded, 'menu contains expand action');
  expanded.click(); await new Promise(requestAnimationFrame);
  check(a.open && b.open, 'menu expand opens cards');
});

test('showMatch opens every closed ancestor of a command output match', () => {
  show({type:'reasoning',delta:'secret'}); start('echo match',{description:'Find result'}); end({output:'prefix needle suffix'});
  const card=log.querySelector('.trace-card'), work=card.querySelector('.work'), tool=card.querySelector('.step');
  card.open=false; work.open=false; tool.open=false;
  const text=tool.querySelector('.tool-output').firstChild, range=document.createRange();
  range.setStart(text,7); range.setEnd(text,13);
  finder.ranges=[range]; finder.at=0; $('findtext').value='needle';
  showMatch();
  check(card.open && work.open && tool.open, 'all enclosing disclosures opened');
  eq($('findcount').textContent, '1 of 1', 'match count');
});

(async () => {
  for (const {name, fn} of cases) {
    parent.document.getElementById('results').textContent = 'RUNNING: '+name;
    reset();
    freehandLanguage('en');
    applyTheme('light');
    try { await fn(); results.push({ name, ok: true }); }
    catch (error) { results.push({ name, ok: false, error: error.stack || String(error) }); }
  }
  const encoded = btoa(unescape(encodeURIComponent(JSON.stringify({results, viewport: innerWidth}))));
  document.getElementById('results').textContent = encoded;
  parent.document.getElementById('results').textContent = encoded;
})().catch(error => { parent.document.getElementById('results').textContent = 'HARNESS_ERROR:' + error.stack; });
`;

// Use Chrome's debugging pipe, not a listening port or application service. It
// lets real animation frames and trusted keyboard input run before collecting results.
async function runBrowser(chrome, fixture, profile, reducedMotion) {
  const proc = spawn(chrome, ["--headless", "--no-sandbox", "--disable-gpu", "--disable-background-networking",
    "--disable-component-update", "--disable-default-apps", "--disable-extensions", "--disable-sync", "--no-first-run",
    "--no-proxy-server", "--host-resolver-rules=MAP * ~NOTFOUND", "--hide-scrollbars", "--window-size=320,800",
    `--user-data-dir=${profile}`, "--remote-debugging-pipe", "about:blank"],
    {stdio: ["ignore", "ignore", "pipe", "pipe", "pipe"]});
  let stderr = "", buffer = "", nextId = 0;
  const pending = new Map();
  proc.stderr.on("data", chunk => { stderr = (stderr + chunk).slice(-8000); });
  proc.stdio[4].on("data", chunk => {
    buffer += chunk.toString();
    let end;
    while ((end = buffer.indexOf("\0")) !== -1) {
      const message = JSON.parse(buffer.slice(0, end)); buffer = buffer.slice(end + 1);
      const request = pending.get(message.id);
      if (request) { pending.delete(message.id); message.error ? request.reject(new Error(message.error.message)) : request.resolve(message.result); }
    }
  });
  const fail = error => { for (const request of pending.values()) request.reject(error); pending.clear(); };
  proc.stdio[3].on("error", fail);
  proc.stdio[4].on("error", fail);
  proc.on("error", fail);
  proc.on("exit", code => fail(new Error(`Chromium exited ${code}: ${stderr}`)));
  function send(method, params = {}, sessionId) {
    return new Promise((resolve, reject) => {
      const id = ++nextId;
      const timer = setTimeout(() => { pending.delete(id); reject(new Error(`Chromium timed out on ${method}`)); }, 10000);
      pending.set(id, {
        resolve: value => { clearTimeout(timer); resolve(value); },
        reject: error => { clearTimeout(timer); reject(error); },
      });
      proc.stdio[3].write(JSON.stringify({id, method, params, ...(sessionId ? {sessionId} : {})}) + "\0");
    });
  }
  const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
  try {
    const target = await send("Target.createTarget", {url: "about:blank"});
    const {sessionId} = await send("Target.attachToTarget", {targetId: target.targetId, flatten: true});
    await send("Target.activateTarget", {targetId: target.targetId});
    await send("Emulation.setEmulatedMedia", {features: [{name: "prefers-reduced-motion", value: reducedMotion ? "reduce" : "no-preference"}]}, sessionId);
    await send("Page.navigate", {url: `file://${fixture}?motion=${reducedMotion ? "reduce" : "normal"}`}, sessionId);
    const deadline = Date.now() + 20000;
    let current = "NOT_RUN";
    while (Date.now() < deadline) {
      const result = await send("Runtime.evaluate", {expression: `JSON.stringify({result:document.getElementById('results')?.textContent, key:document.body?.dataset.keyRequest})`, returnByValue: true}, sessionId);
      const state = JSON.parse(result.result.value || "{}");
      current = state.result || current;
      if (state.key) {
        const key = state.key === "Space" ? " " : state.key;
        const code = state.key === "Space" ? "Space" : state.key;
        const windowsVirtualKeyCode = state.key === "Space" ? 32 : 13;
        for (const type of ["keyDown", "keyUp"]) await send("Input.dispatchKeyEvent", {type, key, code, windowsVirtualKeyCode, ...(type === "keyDown" ? {text: state.key === "Space" ? " " : "\r", unmodifiedText: state.key === "Space" ? " " : "\r"} : {})}, sessionId);
        await send("Runtime.evaluate", {expression: "delete document.body.dataset.keyRequest"}, sessionId);
      }
      if (current.startsWith("HARNESS_ERROR:")) throw new Error(current);
      if (current !== "NOT_RUN" && !current.startsWith("RUNNING:")) return JSON.parse(Buffer.from(current, "base64").toString("utf8"));
      await sleep(20);
    }
    throw new Error(`Browser fixture timed out: ${current}`);
  } finally {
    if (proc.exitCode === null && proc.signalCode === null) {
      const exited = new Promise(resolve => proc.once("exit", resolve));
      proc.kill("SIGKILL");
      await exited;
    }
  }
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "freehand-trace-browser-"));
  try {
    const fixture = path.join(dir, "trace.html");
    const html = `<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><style>${css.replace(/<\/style/gi, "<\\/style")}</style></head><body><header id="head"><button id="menu"></button><div class="head-context"><span id="crumb"></span><div class="title-capsule"><h1 id="title" tabindex="0">Conversation</h1><span id="session-elapsed" hidden></span></div></div><div class="head-tools"><button id="more"></button></div></header><main>${densityMarkup}<div id="log"></div></main><div id="session-status" role="group" aria-label="Session status"></div><section id="background-jobs" aria-labelledby="background-jobs-title" hidden><h2 id="background-jobs-title">Background jobs</h2><ul id="background-jobs-list"></ul></section><input id="input"><input id="findtext"><span id="findcount"></span><pre id="results">NOT_RUN</pre><script>${(sessionLifecycle + "\n" + sessionEventGate + "\n" + backgroundJobs + "\n" + traceView + "\n" + traceDisclosure + "\n" + sessionStatusView + "\n" + harness + "\n" + indexFixture + "\n" + app + "\n" + moreHandler + "\n" + i18n + "\n" + tests).replace(/<\/script/gi, "<\\/script")}</script></body></html>`;
    // Chrome has a minimum outer window width, so use a real 320px iframe viewport.
    const escaped = html.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;");
    fs.writeFileSync(fixture, `<!doctype html><html><body><pre id="results">NOT_RUN</pre><iframe style="border:0;width:320px;height:800px" srcdoc="${escaped}"></iframe></body></html>`);
    const candidates = (process.env.CHROME ? [process.env.CHROME] : ["/usr/bin/chromium",
      "/usr/bin/chromium-browser", "/usr/bin/google-chrome",
      path.resolve(root, "../.tools/chromium/chrome-linux64/chrome"), "/opt/meta-chromium/chrome"])
      .filter((p, i, all) => p && all.indexOf(p) === i && fs.existsSync(p));
    let report, reducedReport, chrome, lastDiagnostic = "No Chromium binary found; set CHROME to its path.";
    for (const [index, candidate] of candidates.entries()) {
      try {
        const normal = await runBrowser(candidate, fixture, path.join(dir, `profile-${index}`), false);
        const reduced = await runBrowser(candidate, fixture, path.join(dir, `profile-reduced-${index}`), true);
        chrome = candidate; report = normal; reducedReport = reduced; break;
      }
      catch (error) { lastDiagnostic = `${candidate}: ${error.message}`; }
    }
    if (!report || !reducedReport) throw new Error(`Browser fixture did not finish.\n${lastDiagnostic}`);
    console.log(`Browser: ${chrome}`);
    for (const result of report.results) {
      console.log(`${result.ok ? "PASS" : "FAIL"} ${result.name}`);
      if (!result.ok) console.log(result.error);
    }
    for (const result of reducedReport.results.filter(r => !r.ok)) {
      console.log(`FAIL [reduced motion] ${result.name}`);
      console.log(result.error);
    }
    const failures = report.results.filter(r => !r.ok).length + reducedReport.results.filter(r => !r.ok).length;
    console.log(`Modes: normal ${report.results.filter(r => r.ok).length}/${report.results.length}; reduced ${reducedReport.results.filter(r => r.ok).length}/${reducedReport.results.length}`);
    console.log(`\n${report.results.length + reducedReport.results.length - failures}/${report.results.length + reducedReport.results.length} passed (base viewport ${report.viewport}px; plan widths 320/375/480/760/1280px; normal and reduced motion)`);
    if (failures) process.exitCode = 1;
  } finally { fs.rmSync(dir, {recursive: true, force: true}); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
