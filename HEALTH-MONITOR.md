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
missing delivery remains unknown in the existing `gap_delivery` report.

Errors are returned as `{"ok":false,"protocol":1,"error":"..."}` with exit
status 2 from the CLI wrappers.  The monitor never reports an endpoint, probe
body, log path, PID, or instance ID in health receipts.  This protocol is a
local identity assertion, not cryptographic authentication of the health
service; same-user local processes must still be trusted.
