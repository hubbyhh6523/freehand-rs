"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const Jobs = require("../src/web/background-jobs.js");
const job = (id, revision = 1) => ({ job_id:id, session_id:"session-a", kind:"subtask", label:"Subtask", state:"running",
  started_at:10, stop_capability:true, revision });

test("snapshot validates identity and rejects duplicate or private-shaped records", () => {
  const accepted = Jobs.snapshot({ revision:2, items:[job("a",2), job("b",2)] });
  assert.equal(accepted.items.size, 2);
  assert.equal(Jobs.snapshot({ revision:2, items:[job("a",2), job("a",2)] }), null);
  assert.equal(Jobs.snapshot({ revision:2, items:[{ ...job("x",2), output:"private" }] }), null);
});

test("delta applies parallel upserts and removals atomically", () => {
  const base = Jobs.snapshot({ revision:1, items:[job("a"), job("b")] });
  const next = Jobs.delta(base, { revision:2, upsert:[{ ...job("a",2), state:"completed", stop_capability:false }, job("c",2)], remove:["b"] });
  assert.deepEqual([...next.items.keys()], ["a", "c"]);
  assert.equal(next.items.get("a").state, "completed");
  assert.equal(Jobs.delta(base, { revision:2, upsert:[job("a",2)], remove:["a"] }), null);
});

test("old, skipped, repeated and malformed revisions do not mutate a projection", () => {
  const base = Jobs.snapshot({ revision:4, items:[job("a",4)] });
  for (const event of [
    { revision:4, upsert:[], remove:[] }, { revision:6, upsert:[], remove:[] },
    { revision:5, upsert:[job("b",5)], remove:["b"] },
    { revision:5, upsert:[{ ...job("bad",5), started_at:"10" }], remove:[] },
  ]) assert.equal(Jobs.delta(base, event), null);
  assert.deepEqual([...base.items.keys()], ["a"]);
});
