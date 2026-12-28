#!/usr/bin/env node
"use strict";

// Run with: node tests/web_trace_browser.js
// A static file:// fixture exercises the real app functions and CSS in Chromium.
// No server, npm dependencies, application changes, or persistent profile are needed.
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

const root = path.resolve(__dirname, "..");
const source = fs.readFileSync(path.join(root, "src/web/app.js"), "utf8");
const css = fs.readFileSync(path.join(root, "src/web/app.css"), "utf8");
function extract(name) {
  // These top-level declarations end with a closing brace in column one.
  const match = source.match(new RegExp(`^function ${name}\\([^\\n]*\\) \\{[^\\n]*\\}[ \\t]*$`, "m"))
    || source.match(new RegExp(`^function ${name}\\([^\\n]*\\) \\{[\\s\\S]*?^\\}`, "m"));
  if (!match) throw new Error(`Missing function ${name} in src/web/app.js`);
  return match[0];
}
const names = ["add", "closeBlocks", "group", "traceId", "traceTime", "traceMetadata", "traceThought", "traceEndThought", "traceTool", "traceUpdate",
  "endGroup", "step", "toolDescription", "addTool", "endTool", "activeTool", "rollbackCall", "show", "showEvent", "replay", "olderFragment", "drawOpening", "streamBootChanged", "usageParts", "drawUsage", "drawSessionElapsed"];
const app = names.map(extract).join("\n\n");

// All UI not under test is stubbed; the DOM, events, fragment, selectors, disclosure
// behavior, and layout are Chromium's. Text pacing/Markdown are synchronous stubs.
const harness = String.raw`
const log = document.getElementById("log");
const $ = id => document.getElementById(id);
let view;
const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text !== undefined) n.textContent = text; return n; };
const duration = s => Math.round(s) + "s";
const icon = () => document.createElementNS("http://www.w3.org/2000/svg", "svg");
const nearBottom = () => true, toBottom = () => {}, syncLatest = () => {};
const atWork = state => Boolean(state && (state.busy || state.elsewhere));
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
const removeWaiting = () => {}, setChanges = () => {}, syncOutbox = () => {}, announce = () => {}, ended = () => {};
const settle = f => f(), userNode = ev => el("div", "you", ev.text), clipTitle = text => text;
function drawHistory(history, busy) {
  const fragment = document.createDocumentFragment();
  replay(history, busy, fragment);
  log.replaceChildren(fragment);
}
function reset() {
  log.replaceChildren();
  view = { replaying: false, replayRoot: null, group: null, text: null, tool: null,
    traceThoughtOpen: false, traceWhitespace: "", callNodes: new Set(), paced: new Set(),
    lastSeq: null, userMessages: new Set(), sent: [], waiting: [], state: null, retry: null, clock: 0 };
}
function check(value, message) { if (!value) throw new Error(message); }
function eq(actual, expected, message) { if (actual !== expected) throw new Error(message + ': expected ' + JSON.stringify(expected) + ', got ' + JSON.stringify(actual)); }
function count(root, selector, n) { eq(root.querySelectorAll(selector).length, n, selector + ' count'); }
function summary(card, value) { eq(card.querySelector(':scope > summary').textContent, value, 'card summary'); }
function start(command = 'echo ok', extra = {}) { show({ type: 'tool_start', name: 'bash', args: { command, ...extra } }); }
function end(extra = {}) { show({ type: 'tool_end', ok: true, status: 'done', output: 'tool output', ...extra }); }
const results = [];
function test(name, fn) {
  reset();
  try { fn(); results.push({ name, ok: true }); }
  catch (error) { results.push({ name, ok: false, error: error.stack || String(error) }); }
}
`;
const tests = String.raw`
test('usage reports fresh input, output, truncating cache and optional reasoning', () => {
  const s = {turn_id:'a', usage_complete:true, usage:{fresh_input:55, output:13, cache_read:40, cache_write:20, reasoning:3}};
  eq(usageParts(s).join(' · '), '↑ 55 · ↓ 13 · Cache 34% · Reasoning 3', 'reported fields');
  eq(usageParts({usage:{fresh_input:0,output:0,cache_read:0,cache_write:0},usage_complete:true}).join(' · '), '↑ 0 · ↓ 0', 'reported zero preserved, empty cache hidden');
  eq(usageParts({usage:{output:4},usage_complete:false}).join(' · '), '↓ 4 · partial', 'missing input stays missing');
  eq(usageParts({usage:{fresh_input:1,cache_read:1},usage_complete:true}).join(' · '), '↑ 1', 'missing write omits rate');
  eq(usageParts({usage:{},usage_complete:false}).length, 0, 'no invented usage');
});

test('historical, snapshot and duplicate live usage share one row', () => {
  const s = {turn_id:'same',usage_complete:true,usage:{fresh_input:8,output:4,cache_read:2,cache_write:0,reasoning:1}};
  drawOpening({history:[{type:'assistant',text:'Answer',turn_summary:s}],
    state:{busy:false},session_elapsed:{duration_ms:61000,complete:true}});
  count(log,'.turn-usage',1);
  eq(log.querySelector('.turn-usage').previousElementSibling.textContent,'Answer','usage follows answer');
  show({type:'assistant',text:'duplicate event',turn_summary:s});
  count(log,'.turn-usage',1);
  eq(document.getElementById('session-elapsed').textContent,'61s','snapshot duration');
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
  check(!log.outerHTML.includes('private'), 'private thought text hidden');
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

test('thought snapshots accept metadata but reject explicit empty bodies and never expose content', () => {
  drawOpening({history:[{type:'thought', thought_id:'observed', text:'history secret'}], state:{busy:true},
    thought_traces:[{thought_id:'metadata'}, {thought_id:'body', text:'snapshot secret'},
      {thought_id:'blank', text:'  '}, {thought_id:'empty', delta:''}, {thought_id:'null', content:null},
      {thought_id:'observed', text:'', thought_done:true, ended_at_ms:99}]});
  count(log, '.trace-thought', 3);
  eq(view.traceThoughtIds.get('observed').ended_at_ms, 99, 'empty completion updates observed thought');
  check(!view.traceThoughtIds.has('blank') && !view.traceThoughtIds.has('empty') && !view.traceThoughtIds.has('null'), 'empty body does not create a thought');
  check(!log.outerHTML.includes('secret'), 'thought bodies never appear');
  show({type:'reasoning', thought_id:'blank', delta:'live secret'});
  count(log, '.trace-thought', 4);
  check(!log.outerHTML.includes('secret'), 'live body also hidden');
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

test('snapshot thoughts deduplicate with history and stream, hide content, and roll back on retry', () => {
  drawOpening({history:[{type:'thought', thought_id:'a', text:'history private', started_at_ms:100}],
    state:{busy:true}, thought_traces:[{thought_id:'a', started_at_ms:100},
      {thought_id:'b', started_at_ms:150, ignored:'snapshot private'}, {thought_id:'  '}, null]});
  count(log, '.trace-thought', 2);
  show({type:'reasoning', thought_id:'a', delta:'stream private'});
  show({type:'reasoning', thought_id:'b', thought_done:true, ended_at_ms:250});
  count(log, '.trace-thought', 2);
  check(!log.outerHTML.includes('private'), 'no snapshot, history or stream thought body');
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
test('thought completion, deduplication and retry preserve privacy', () => {
  show({type:'reasoning', thought_id:'x', delta:'private secret', started_at_ms:1000});
  show({type:'reasoning', thought_id:'x', thought_done:true, ended_at_ms:2000});
  show({type:'reasoning', thought_id:'x', delta:'more secret'});
  show({type:'reasoning', thought_id:'y', delta:'another secret'});
  count(log, '.trace-thought', 2);
  check(!log.outerHTML.includes('secret'), 'thought content hidden');
  rollbackCall();
  show({type:'reasoning', thought_id:'x', delta:'retry secret'});
  count(log, '.trace-thought', 1);
});
test('live reasoning and tools group in order; thinking never leaks', () => {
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
  check(!log.outerHTML.includes('PRIVATE_THOUGHT_'), 'reasoning leaked into serialized DOM');
  check(!log.textContent.includes('PRIVATE_THOUGHT_'), 'reasoning leaked into text');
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
  check(!fragment.textContent.includes('PRIVATE_HISTORY_'), 'history reasoning leaked');
  log.append(fragment); eq(fragment.childNodes.length, 0, 'append must consume the fragment');
  count(log, '.trace-card', 2); check(!log.outerHTML.includes('PRIVATE_HISTORY_'), 'history reasoning leaked to DOM');
});

test('olderFragment replays offscreen without disturbing live state', () => {
  show({type:'reasoning',delta:'live secret'}); start('live command');
  const liveGroup = view.group, liveTool = view.tool, liveNodes = view.callNodes;
  const old = olderFragment([{type:'thought',text:'PRIVATE_OLDER'},
    {type:'tool',name:'bash',args:{command:'older command'},ok:true,status:'done',output:'older output'}]);
  check(old instanceof DocumentFragment, 'olderFragment did not return a real fragment');
  count(old, '.trace-card', 1); count(log, '.trace-card', 1);
  check(view.group === liveGroup && view.tool === liveTool && view.callNodes === liveNodes, 'older replay changed live state');
  check(!old.textContent.includes('PRIVATE_OLDER'), 'older reasoning leaked');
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
  check(!log.outerHTML.includes('PRIVATE_ROLLBACK'), 'rolled back reasoning leaked');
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
  check(!log.outerHTML.includes('PRIVATE_LAYOUT'), 'layout reasoning leaked');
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

const encoded = btoa(unescape(encodeURIComponent(JSON.stringify({results, viewport: innerWidth}))));
document.getElementById('results').textContent = encoded;
`;

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "freehand-trace-browser-"));
try {
  const fixture = path.join(dir, "trace.html");
  const html = `<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><style>${css.replace(/<\/style/gi, "<\\/style")}</style></head><body><header id="head"><button id="menu"></button><div class="head-context"><span id="crumb"></span><div class="title-capsule"><h1 id="title" tabindex="0">Conversation</h1><span id="session-elapsed" hidden></span></div></div><div class="head-tools"><button id="more"></button></div></header><main><div id="log"></div></main><pre id="results">NOT_RUN</pre><script>${(harness + "\n" + app + "\n" + tests).replace(/<\/script/gi, "<\\/script")}</script></body></html>`;
  // Headless Chrome enforces a 500px minimum outer window width. A same-origin
  // srcdoc iframe provides an actual 320px layout viewport, without a server.
  const escaped = html.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;");
  const wrapper = `<!doctype html><html><body><pre id="results">NOT_RUN</pre><iframe style="border:0;width:320px;height:800px" srcdoc="${escaped}" onload="document.getElementById('results').textContent=this.contentDocument.getElementById('results').textContent"></iframe></body></html>`;
  fs.writeFileSync(fixture, wrapper);
  // CHROME may point at any Chromium-compatible binary. Keep profiles in the
  // temporary fixture directory and never start an application service.
  const candidates = (process.env.CHROME ? [process.env.CHROME] : ["/usr/bin/chromium",
    "/usr/bin/chromium-browser", "/usr/bin/google-chrome",
    path.resolve(root, "../.tools/chromium/chrome-linux64/chrome"), "/opt/meta-chromium/chrome"])
    .filter((p, i, all) => p && all.indexOf(p) === i && fs.existsSync(p));
  let match, chrome, lastDiagnostic = "No Chromium binary found; set CHROME to its path.";
  for (const [index, candidate] of candidates.entries()) {
    chrome = candidate;
    const run = spawnSync(chrome, ["--headless", "--no-sandbox", "--disable-gpu", "--disable-background-networking",
      "--disable-component-update", "--disable-default-apps", "--disable-extensions", "--disable-sync", "--no-first-run",
      "--no-proxy-server", "--host-resolver-rules=MAP * ~NOTFOUND", "--hide-scrollbars", "--window-size=320,800",
      `--user-data-dir=${path.join(dir, `profile-${index}`)}`, "--dump-dom", `file://${fixture}`],
    { encoding: "utf8", timeout: 30000, maxBuffer: 16 * 1024 * 1024 });
    match = run.stdout?.match(/<pre id="results">([^<]+)<\/pre>/);
    if (!run.error && run.status === 0 && match && match[1] !== "NOT_RUN") break;
    lastDiagnostic = `${chrome}: ${run.error || `exit ${run.status}`}; ${run.stdout ? "fixture did not finish" : "no DOM output"}\n${run.stderr || ""}`;
    match = null;
  }
  if (!match) throw new Error(`Browser fixture did not finish.\n${lastDiagnostic}`);
  console.log(`Browser: ${chrome}`);
  const report = JSON.parse(Buffer.from(match[1], "base64").toString("utf8"));
  for (const result of report.results) {
    console.log(`${result.ok ? "PASS" : "FAIL"} ${result.name}`);
    if (!result.ok) console.log(result.error);
  }
  const failures = report.results.filter(r => !r.ok).length;
  console.log(`\n${report.results.length - failures}/${report.results.length} passed (Chromium viewport ${report.viewport}px)`);
  if (failures) process.exitCode = 1;
} finally {
  fs.rmSync(dir, { recursive: true, force: true });
}
