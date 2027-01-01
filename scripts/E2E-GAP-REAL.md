# Real agent / independent monitor end-to-end check

Run on Linux with Python 3 and existing, compatible debug binaries:

```sh
python3 scripts/e2e_gap_real.py
```

Optional `FREEHAND_BIN` and `FREEHAND_REPORT_BIN` select existing binaries. This script never invokes Cargo. It creates an owner-only temporary directory and an isolated Freehand home, serves a deterministic OpenAI Chat Completions mock on loopback, and starts the real detached monitor. The real agent executes a bash call that starts its own detached loopback HTTP service, registers it with the monitor, passes the monitor's random instance ID to the service, confirms a real baseline, and then actually times out. It checks that the timed-out shell is gone and the service survives. The same agent creates a truncated output snapshot, reads two bounded pages, and submits a rejected oversized page request. The detached monitor performs actual health probes at 1, 10 and 60 seconds; the test waits for and validates the real report, as well as the archive report. Nothing sends a synthetic timeout or health observation.

The test terminates only the monitor and service it started, checking their private command-line markers; its emergency shell cleanup checks the private Freehand home in `/proc`. Temporary data is deleted. The service and monitor intentionally remain alive until all samples are recorded. The report's coverage and completeness limitations apply: a 1.0 rate here describes only this recorded test event, not continuous health or production health.

Observed during development: an earlier variant used a separate background `sleep` under the timed-out shell. In one real run that child survived as an orphan even though its parent timed out. It was identified by its test-specific environment and killed; the final check uses the shell's foreground sleep and does not claim to verify cleanup of every background descendant. This remains a potential cleanup issue for separate investigation; the Rust implementation was not changed.

## Delivery fault injection

```sh
python3 scripts/test_delivery_scenarios.py
python3 scripts/test_monitor_restart.py
```

The first script uses the real agent and isolated monitor with a local socket
proxy to test a failed connection (`lost`), an uncertain request (`unknown`),
and a dropped acknowledgement after durable reception (`delivered` by joining
the receiver log). It kills and restarts only its own monitor and verifies an
identical retry receives the same acknowledgement, a changed trigger is
rejected, and only one timeout receipt exists. The main end-to-end script also
asserts a delivered intent. The report's denominator is persisted intents, not
all actual timeouts; pre-intent crashes and missing logs cannot be inferred.


## Truncation and reread scenarios

```sh
python3 scripts/e2e_gap_real.py --reread
```

This runs the real agent with a deterministic local model mock in three isolated
scenarios: a truncated result followed by a nonempty controlled snapshot page
and a rejected page; a real ordinary bash `cat`; and no further read call. It
checks the current v2 segmented stream schema and `--read-observations`
report, including closed-window summaries, privacy sentinels, candidate counts
and unknowns. Each scenario prints its `determinable_reread_rate` numerator,
denominator, unknown count and rate; the denominator is zero and the rate is
null because production eligibility is not established. In the bash scenario
the read itself is verified by the test fixture, but production
observation cannot attribute it. The no-read scenario cannot establish no-read
in production. This is a controlled execution test, not a model behavior or
production population estimate. Optional `--reread --live` uses the configured
OpenAI-compatible model and requires `FREEHAND_E2E_API_BASE`,
`FREEHAND_E2E_MODEL`, and `FREEHAND_E2E_API_KEY_ENV`; requests and results then
leave the local machine for the selected upstream.
