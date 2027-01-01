# Local gap observations

The original metrics and archive observation streams are disabled by default. They are local, best-effort
and do not initiate network access. On Unix, an enabled stream requires an
absolute path in a private owner-only directory; the writer rejects symlinks,
hard links and insecure permissions. Other platforms do not currently provide
secure event storage. Set `FREEHAND_GAP_METRICS_FILE` to enable the original
enum-only stream. Unset it to disable collection.

Use `freehand-gap-report < /absolute/path/to/events.jsonl` to produce a JSON
report of the original stream. The report includes per-family and per-source
alias counts, valid comparison denominators, recorded-sample failure rates and
comparison coverage, output truncation counts and delivery unknowns, and bash
timeout trigger counts, and client-observed HTTP response counts. The latter
are not proof that a tool result was included, delivered to, or used by a model;
WebSocket and SDK transports are not covered. A null rate means its denominator is zero or the rate
is unavailable, not 0%. Completeness and missing-event coverage are unknown;
`globally_missing_lines` is only a lower bound within the bounded input read by
the reporting program, not the total missing input. Production reread and
service health rates remain null.

`FREEHAND_GAP_ARCHIVE_FILE` optionally enables a **separate** versioned stream
containing random per-creation generation tokens and output flags. The two
stream paths must use different basenames. These pseudonymous IDs can correlate
records and should be handled as sensitive metadata; they are not derived from
paths, commands, output, PIDs or timestamps. A token denotes a creation
attempt, not stable file contents, a successfully delivered result or a
verified read. External writers, background processes, cancellation, lost
records and restarts make identity or coverage unknown. Use `freehand-gap-report --archive < /absolute/path/to/archive-events.jsonl`
to count observed event lines without exposing tokens. Repeated lines are not
deduplicated and counts are not distinct files. It also counts observed snapshot
captures, successful read calls and rejected read calls, but cannot infer a
read rate or count unobserved reads.

For truncated output up to 4 MB, `read_output_snapshot` accepts `snapshot_id`,
`offset` and `max_bytes` (1–16384); it returns base64 bytes, the next byte
offset and EOF. IDs are valid only in the creating Agent and may be evicted.
The captured copy contains the exact bytes observed at capture, not necessarily
an atomic view of a concurrently changing file. Files above the 4 MB cap,
identity mismatches, unsupported platforms or unavailable randomness do not
produce a snapshot. Existing bash reads remain outside this observation scope.

Both files have a 1 MiB cap and may silently lose events due to contention,
unsafe paths, I/O failure, process termination or the cap. No collector here can
measure all missing events. Retention, deletion, export, session/trash effects,
instance identity, authorized probe protocol and external monitoring are
**pending product confirmation**; the program does not delete these files.
A separate opt-in health-monitor path is documented in
`HEALTH-MONITOR.md`; it does not provide tool-result dispatch evidence or
complete read coverage. Never interpret an unobserved read or probe as an
observed failure.


## Truncated-output reread observations

On Unix set `FREEHAND_READ_OBSERVE=1` and `FREEHAND_READ_OBSERVE_DIR` to an
existing private absolute directory, then run the agent. Each observer writes
private bounded JSONL segments named
`read-observation-<stream-id>-<20-digit-segment>.jsonl`. Records use schema
`freehand-read-observation-v2` and include the stream ID, segment number and
stream-wide sequence. Segment-start/end markers let the report reject missing
or reordered segments. Persisted observations contain anonymous closed-window
summaries with truncation, delivery, read-coverage and controlled-success
facts; random candidate IDs and individual read calls/sources are kept only in
memory and are not written to the stream. The stream does not contain commands,
output, paths or snapshot IDs. Stream IDs and timings are sensitive metadata.
The stream is opt-in, limited to 8 MiB per observer, synchronously written, and
not automatically removed. The 8 MiB limit is only a per-observer write cap:
there is no automatic 30-day rotation or capacity-based rotation. Configure
retention and disk limits before use; do not describe rotation or retention as
implemented. Startup or I/O failure can prevent creation or completion of a
stream; a lost entire stream is not discoverable by listing the directory.

`freehand-gap-report --read-observations /private/directory` summarizes only
discovered streams. It rejects inconsistent sequences and treats missing ends,
drops, corruption and duplicate identities as unknown. Open windows after a
restart remain unknown, not no-read; the report cannot count missing files or
writes before collection. A successful nonempty controlled snapshot page is an
observed read of that captured copy, not proof of full archive reread; empty
pages are unknown. An ordinary bash command is not parsed by this observer.
Even literal `cat` is not proof of which file or bytes were read, so arbitrary
bash coverage remains unknown.

The intended production metric is verified successfully reread candidate
results divided by eligible candidates with confirmed tool-result dispatch, a
complete window and adequate read coverage, each truncated result counted once.
That eligibility is not currently established: tool-result dispatch evidence is
not implemented here, and coverage evidence for ordinary bash and the complete
read population is unavailable. Consequently the current determinable reread
metric has no eligible candidates: its numerator is 0, its denominator is 0,
and `determinable_reread_rate` is always null. `production_reread_rate` also
remains null. Any `determinable_coverage` value is only descriptive coverage
of discovered controlled-observation records, not dispatch coverage, production
eligibility or a reread rate; it cannot supply the missing denominator and is
null when discovery or evidence is incomplete. `overall_coverage` remains null
because complete population and pre-write losses cannot be established.
