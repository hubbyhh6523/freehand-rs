# Independent health monitor IPC

The monitor is opt-in and has no TCP listener or discovery mechanism.  On Unix,
start it with:

```text
freehand health-monitor start --socket /absolute/private/monitor.sock \
  --log-dir /absolute/private/health-log
```

`--log-dir` must already exist, be owned by the current user, and have no group
or other permission bits.  The socket parent must exist, contain no symlink,
and not be group/other-writable (a sticky directory such as `/tmp` is allowed).
The socket is created with mode `0600`; on Linux the server also checks
`SO_PEERCRED` for the effective user.  The `start` command spawns a new session
with `setsid`, so the monitor is outside the registering bash process group.
TCP and non-loopback endpoints are rejected by design.

Each client call is one newline-delimited JSON request on a new Unix socket
connection.  Responses are one newline-delimited JSON object:

```text
register:
  {"op":"register","endpoint":"http://127.0.0.1:PORT/health"}
  -> {"ok":true,"protocol":1,"status":"registered","instance_id":"<32 lowercase hex>"}

baseline:
  {"op":"baseline","instance_id":"<id>"}
  -> {"ok":true,"protocol":1,"status":"baseline_confirmed"}

observe:
  {"op":"observe","instance_id":"<id>","triggered_at_unix_nanos":<i64>,
   "triggered_at_boot_nanos":<u64>}
  -> {"ok":true,"protocol":1,"status":"scheduled"}
```

The caller must pass the returned `instance_id` to the explicitly registered
loopback health service. `baseline` is a protocol operation for that explicitly
registered instance, not a production baseline or evidence that a service is
healthy. A `baseline_confirmed` response must not be generalized beyond the
actual controlled exchange; an unavailable or mismatched baseline returns
`baseline_unknown` and is never counted as healthy. Do not invent a baseline
from registration, a PID, a snapshot or monitor availability. `observe` first
persists the timeout as `unknown`, then acknowledges immediately. The 1s, 10s,
and 60s windows are scheduled in the detached monitor from the caller's actual
trigger timestamp, not from receipt time. A monitor restart forgets all
in-memory registrations and bindings, so an old ID returns `unknown_instance`;
missing samples on an already recorded timeout remain unknown in the health
report. A timeout that never reaches the monitor has no health receipt. The
separate sender intent log can classify some such attempts; global completeness
and overall coverage remain unknown.

Errors are returned as `{"ok":false,"protocol":1,"error":"..."}` with exit
status 2 from the CLI wrappers.  The monitor never reports an endpoint, probe
body, log path, PID, or instance ID in health receipts.  This protocol is a
local identity assertion, not cryptographic authentication of the health
service; same-user local processes must still be trusted.

## Optional timeout-intent delivery (not tool-result dispatch)

On Linux, set `FREEHAND_HEALTH_MONITOR_SOCKET` to the private monitor socket
before starting the agent to opt in. This path concerns timeout intents only; it
does not implement or prove dispatch of a bash tool result to a model. The agent
creates a random per-bash-call token that is also the stable event ID;
registration and any baseline operation must occur within that same bash call. Only explicitly registered loopback business
services are probed. Automatic timeout delivery fsyncs an intent before it
sends. The intent directory defaults to the socket's private parent directory;
`FREEHAND_HEALTH_MONITOR_INTENT_DIR` can select another existing private absolute
directory. It must be owned by the effective user and not group/world accessible.
The opt-in log is `delivery-intents.jsonl` (1 MiB maximum). An unsafe/full/busy
or unsyncable intent log prevents sending; a crash before intent persistence is
not detectable from this log. Delivery remains asynchronous and does not delay
bash cleanup. If the monitor is unavailable at connect time, no request was sent
and the event is marked `lost`; partial writes, timeout, rejected requests and
missing replies stay `unknown`. A valid scheduled reply is recorded, but the
report independently requires the monitor's durable timeout receipt to count
`delivered`. Retrying the exact token and boot-clock trigger receives the same
acknowledgement even after monitor restart; conflicting timestamps are rejected.
Restart does not resume missing 1s/10s/60s probes or recreate in-memory baselines.

With both logs available, generate a read-only per-event report:

```sh
freehand-gap-report --delivery --health-log /private/health/health-events.jsonl < /private/socket-parent/delivery-intents.jsonl
```

The report lists delivery status per persisted intent and reports
`determinable_intent_coverage = (delivered + lost) / persisted_intents` (null
when there are none). `delivery_loss_rate = lost / (delivered + lost)` is
limited to determinable persisted intents and is null with no determinable
events; unknown events are excluded, so this is not a population rate. Events outside the intent log, pre-intent crashes and missing data mean
`overall_coverage` remains null. An acknowledged event whose receiver log is
missing is conservatively unknown; inconsistent lost/receipt evidence is also
unknown. The report requires complete unmodified logs; corrupted or partial
records fail closed. Event IDs and trigger times are sensitive metadata: keep
these files private and follow the operator's retention policy.

This timeout-intent evidence does not establish tool-result dispatch, model use
of tool output or complete candidate/read windows. The current implementation
therefore has no determinable reread eligibility: the determinable denominator
is 0 and the determinable reread metric is always null.
`production_reread_rate` remains null. Computing it would require confirmed
tool-result dispatch, trustworthy coverage of ordinary bash reads, and complete
restart/loss accounting. An opt-in partial read stream records candidate
identities and window/end markers, but it cannot provide those missing proofs;
see `GAP-OBSERVATIONS.md` for its limits and descriptive report.

The boundary baseline permits `agent -> gap_health_ipc` and
`gap_health_ipc -> gap_intent/gap_delivery` for intent and receipt coordination;
probe execution and durable health samples remain in the independent monitor.
This architecture description is not a claim of a confirmed production
baseline, dispatch coverage or overall health coverage.
`scripts/E2E-GAP-REAL.md` documents the real agent/monitor verification;
`python3 scripts/test_monitor_restart.py` checks persisted samples and unknown
missing windows. These checks use built debug binaries.

## Retention and frozen decisions

The read-observation stream has an 8 MiB limit per observer, but no automatic
30-day or capacity-based rotation. It is not a retention policy; operators must
manage retention and disk limits.

These documents do not change prompt text, tool descriptions, schemas or other
model-visible wording. D1 (tool-description semantics) and D2 (publishing the
actual effective default timeout) remain unapproved; do not present either as
implemented or as a new baseline. No command, output, path or other raw text is
added to observation records.
