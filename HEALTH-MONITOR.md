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
loopback health service.  `baseline` probes and durably records registration
before an instance becomes eligible.  An unavailable or mismatched baseline
returns `baseline_unknown`; it is never counted as healthy.  `observe` first
persists the timeout as `unknown`, then acknowledges immediately.  The 1s, 10s,
and 60s windows are scheduled in the detached monitor from the caller's actual
trigger timestamp, not from receipt time.  A monitor restart forgets all
in-memory registrations and bindings, so an old ID returns `unknown_instance`;
missing samples on an already recorded timeout remain unknown in the health
report. A timeout that never reaches the monitor has no health receipt. The separate
sender intent log can classify some such attempts; global completeness and
overall coverage remain unknown.

Errors are returned as `{"ok":false,"protocol":1,"error":"..."}` with exit
status 2 from the CLI wrappers.  The monitor never reports an endpoint, probe
body, log path, PID, or instance ID in health receipts.  This protocol is a
local identity assertion, not cryptographic authentication of the health
service; same-user local processes must still be trusted.

## Automatic bash delivery and verification

On Linux, set `FREEHAND_HEALTH_MONITOR_SOCKET` to the private monitor socket
before starting the agent to opt in. The agent creates a random per-bash-call
token that is also the stable event ID; registration and baseline must occur
within that same bash call. Only explicitly registered loopback business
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

This delivery evidence does not establish model use of tool output or complete
candidate/read windows, so `production_reread_rate` remains null. Computing it
still requires confirmed tool-result dispatch, trustworthy coverage of ordinary
bash reads, and complete restart/loss accounting. An opt-in partial read stream
now records candidate identities and window/end markers; see
`GAP-OBSERVATIONS.md` for its limits and descriptive report.

The boundary baseline permits `agent -> gap_health_ipc` and
`gap_health_ipc -> gap_intent/gap_delivery` for intent and receipt coordination;
probe execution and durable health samples remain in the independent monitor.
`scripts/E2E-GAP-REAL.md` documents the real agent/monitor verification;
`python3 scripts/test_monitor_restart.py` checks persisted samples and unknown
missing windows. These checks use built debug binaries.
