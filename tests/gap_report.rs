use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, ExitStatus, Stdio};

struct Run {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run(input: &[u8], args: &[&str]) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_freehand-gap-report"))
        .args(args)
        // The report is a pure stdin-to-stdout tool.  Clearing the inherited
        // environment makes that property part of the integration test.
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn freehand-gap-report");
    let result = child.stdin.take().expect("child stdin").write_all(input);
    if let Err(error) = result {
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe,
            "write report input: {error}"
        );
    }
    let output = child.wait_with_output().expect("wait for report");
    Run {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

fn report(input: &[u8]) -> (Run, Value) {
    let run = run(input, &[]);
    assert!(
        run.status.success(),
        "report failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let value = serde_json::from_slice(&run.stdout).expect("valid report JSON");
    (run, value)
}

fn assert_does_not_leak(run: &Run, secret: &str) {
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stdout.contains(secret),
        "secret leaked to stdout: {stdout}"
    );
    assert!(
        !stderr.contains(secret),
        "secret leaked to stderr: {stderr}"
    );
}

#[test]
fn normal_jsonl_has_exact_counts() {
    let input = concat!(
        r#"{"kind":"alias","event":{"family":"command","source":"cmd","outcome":"equal"}}"#,
        "\n",
        r#"{"kind":"alias","event":{"family":"command","source":"script","outcome":"unequal_dispatched"}}"#,
        "\n",
        r#"{"kind":"alias","event":{"family":"command","source":"cmd","outcome":"unknown"}}"#,
        "\n",
        r#"{"kind":"alias","event":{"family":"timeout","source":"timeout_seconds","outcome":"rejected"}}"#,
        "\n",
        r#"{"kind":"alias","event":{"family":"timeout","source":"timeout_underscore_seconds","outcome":"invalid"}}"#,
        "\n",
        r#"{"kind":"output","event":{"byte_cap":"yes","char_truncated":"unknown","judge_omitted":"no","delivery":"sent"}}"#,
        "\n",
        r#"{"kind":"output","event":{"byte_cap":"no","char_truncated":"no","judge_omitted":"unknown","delivery":"not_sent"}}"#,
        "\n",
        r#"{"kind":"timeout","event":{"platform":"linux","cleanup_status":"unknown"}}"#,
        "\n",
        r#"{"kind":"timeout","event":{"platform":"windows","cleanup_status":"unknown"}}"#,
        "\n",
    );
    let (run, value) = report(input.as_bytes());
    assert!(run.stderr.is_empty());
    assert_eq!(value["schema"], "freehand-gap-report-v1");
    assert_eq!(value["scope"], "recorded_local_events_only");
    assert_eq!(value["report"]["corrupt_lines"], 0);
    assert_eq!(value["report"]["input_truncated"], false);

    assert_eq!(
        value["report"]["alias_by_family"]["command"]["counts"],
        json!({
            "equal": 1, "unequal_dispatched": 1, "rejected": 0,
            "unknown": 1, "conflict": 0, "invalid": 0,
            "canonical_override": 0, "canonical_present": 0
        })
    );
    let command = &value["report"]["alias_by_family"]["command"];
    assert_eq!(command["recorded"], 3);
    assert_eq!(command["unknown"], 1);
    assert_eq!(command["observation_sample_denominator"], 3);
    assert_eq!(command["observation_denominator"], 3);
    assert_eq!(command["valid_denominator"], 2);
    assert_eq!(command["failure_rate"], json!(0.5));
    assert_eq!(command["comparison_coverage"], json!(2.0 / 3.0));

    let timeout = &value["report"]["alias_by_family"]["timeout"];
    assert_eq!(timeout["counts"]["rejected"], 1);
    assert_eq!(timeout["counts"]["invalid"], 1);
    assert_eq!(timeout["recorded"], 2);
    assert_eq!(timeout["observation_sample_denominator"], 2);
    assert_eq!(timeout["valid_denominator"], 0);
    assert!(timeout["failure_rate"].is_null());
    assert_eq!(timeout["comparison_coverage"], json!(0.0));

    let output = &value["report"]["output"];
    assert_eq!(output["total"], 2);
    assert_eq!(output["sent"], 1);
    assert_eq!(output["not_sent"], 1);
    assert_eq!(output["truncated_total"], 1);
    assert_eq!(output["candidates"], 1);
    assert_eq!(output["reread_unknown"], 1);
    assert_eq!(output["candidate_unknown"], 0);
    assert_eq!(output["unknown_observations"], 2);
    assert_eq!(output["unknown"], 2);
    assert_eq!(output["byte_cap"]["yes"], 1);
    assert_eq!(output["byte_cap"]["no"], 1);
    assert_eq!(output["char_truncated"]["unknown"], 1);
    assert_eq!(output["judge_omitted"]["unknown"], 1);

    assert_eq!(value["report"]["timeouts"]["triggered"], 2);
    assert_eq!(value["report"]["timeouts"]["by_platform"]["linux"], 1);
    assert_eq!(value["report"]["timeouts"]["by_platform"]["windows"], 1);
    assert_eq!(value["report"]["timeouts"]["cleanup_status"]["unknown"], 2);
}

#[test]
fn unknown_values_are_counted_and_na_is_json_null() {
    let input = concat!(
        r#"{"kind":"alias","event":{"family":"command","source":"cmd","outcome":"unknown"}}"#,
        "\n",
        r#"{"kind":"output","event":{"byte_cap":"unknown","char_truncated":"unknown","judge_omitted":"unknown","delivery":"unknown"}}"#,
        "\n",
    );
    let (_run, value) = report(input.as_bytes());
    let command = &value["report"]["alias_by_family"]["command"];
    assert_eq!(command["counts"]["unknown"], 1);
    assert_eq!(command["unknown"], 1);
    assert_eq!(command["valid_denominator"], 0);
    assert!(command["failure_rate"].is_null());
    assert_eq!(value["report"]["output"]["unknown"], 4);
    assert_eq!(value["report"]["output"]["delivery_unknown"], 1);
    assert!(value["report"]["alias_by_source"]["timeout"]["comparison_coverage"].is_null());
    assert!(value["production_reread_rate"].is_null());
    assert!(value["service_health_rate"].is_null());
}

#[test]
fn corrupt_and_unterminated_lines_are_counted_without_echoing_input() {
    let secret = "CORRUPT_LINE_SECRET_SHOULD_NOT_APPEAR";
    let input = format!(
        concat!(
            "{{\"kind\":\"alias\",\"event\":{{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"equal\"}}}}\n",
            "{{broken:{}}}\n",
            "{{\"kind\":\"alias\",\"event\":{{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"equal\"}}}}"
        ), secret
    );
    let (run, value) = report(input.as_bytes());
    assert_eq!(value["report"]["corrupt_lines"], 2);
    assert_eq!(
        value["report"]["alias_by_family"]["command"]["counts"]["equal"],
        1
    );
    assert_does_not_leak(&run, secret);
}

#[test]
fn unknown_fields_are_rejected_and_never_echoed() {
    let secret = "UNKNOWN_FIELD_SECRET_SHOULD_NOT_APPEAR";
    let input = format!(
        "{{\"kind\":\"alias\",\"event\":{{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"equal\",\"unknown_field\":\"{secret}\"}}}}\n"
    );
    let (run, value) = report(input.as_bytes());
    assert_eq!(value["report"]["corrupt_lines"], 1);
    assert_eq!(value["report"]["alias_by_family"]["command"]["recorded"], 0);
    assert_does_not_leak(&run, secret);
}

#[test]
fn oversized_input_is_truncated_and_only_the_bounded_prefix_is_reported() {
    let secret = "OVERSIZED_INPUT_SECRET_SHOULD_NOT_APPEAR";
    let first = br#"{"kind":"alias","event":{"family":"command","source":"cmd","outcome":"equal"}}
"#;
    let mut input = first.to_vec();
    input.extend_from_slice(secret.as_bytes());
    input.extend(std::iter::repeat_n(b'x', 1024 * 1024 + 100));

    let (run, value) = report(&input);
    assert_eq!(value["report"]["input_truncated"], true);
    assert_eq!(
        value["report"]["alias_by_family"]["command"]["counts"]["equal"],
        1
    );
    assert!(value["report"]["globally_missing_lines"].as_u64().unwrap() >= 1);
    assert_does_not_leak(&run, secret);
}

#[test]
fn non_utf8_stdin_fails_without_echoing_bytes() {
    let mut input = b"not-json UTF8_SECRET_SHOULD_NOT_APPEAR ".to_vec();
    input.push(0xff);
    input.push(b'\n');
    let run = run(&input, &[]);
    assert_eq!(run.status.code(), Some(1));
    assert!(run.stdout.is_empty());
    assert!(String::from_utf8_lossy(&run.stderr).contains("Cannot read gap observations"));
    assert_does_not_leak(&run, "UTF8_SECRET_SHOULD_NOT_APPEAR");
}

#[test]
fn extra_arguments_are_rejected() {
    let run = run(b"", &["unexpected"]);
    assert_eq!(run.status.code(), Some(2));
    assert!(run.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("Usage: freehand-gap-report < events.jsonl")
    );
}

#[test]
fn archive_report_counts_only_valid_events_without_leaking_tokens() {
    let token = "[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]";
    let valid = format!(
        r#"{{"version":1,"kind":"archive_generation","generation":{token},"output":{{"byte_cap":"yes","char_truncated":"yes","judge_omitted":"no","delivery":"unknown"}},"immutable":"unknown"}}"#
    );
    let bad = valid.replace("archive_generation", "health");
    let invalid_delivery = valid.replace("\"delivery\":\"unknown\"", "\"delivery\":\"sent\"");
    let input = format!("{valid}\n{valid}\n{bad}\n{invalid_delivery}\n{{broken");
    let run = run(input.as_bytes(), &["--archive"]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let value: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(value["observed_events"], 2);
    assert_eq!(value["byte_cap_yes"], 2);
    assert_eq!(value["char_truncated_yes"], 2);
    assert_eq!(value["delivery_unknown"], 2);
    assert_eq!(value["corrupt_lines"], 3);
    assert_eq!(value["global_completeness_unknown"], true);
    assert!(value["production_reread_rate"].is_null());
    assert!(value["service_health_rate"].is_null());
    assert_does_not_leak(&run, token);
}

#[test]
fn archive_report_counts_snapshot_events_without_exposing_ids() {
    let event_id = serde_json::to_string(&[42u8; 16]).unwrap();
    let snapshot_id = "a123456789012345678901234567890b";
    let capture = format!(
        r#"{{"version":1,"kind":"snapshot_capture","event_id":{event_id},"snapshot_id":"{snapshot_id}","output":{{"byte_cap":"no","char_truncated":"yes","judge_omitted":"no","delivery":"unknown"}},"source_stability":"unknown"}}"#
    );
    let read = format!(
        r#"{{"version":1,"kind":"snapshot_read","event_id":{event_id},"snapshot_id":"{snapshot_id}","outcome":"success"}}"#
    );
    let rejected = format!(
        r#"{{"version":1,"kind":"snapshot_read","event_id":{event_id},"snapshot_id":null,"outcome":"rejected"}}"#
    );
    let malformed = read.replace("success", "incorrect");
    let run = run(
        format!("{capture}\n{read}\n{read}\n{rejected}\n{malformed}\n").as_bytes(),
        &["--archive"],
    );
    assert!(run.status.success());
    let result: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(result["snapshot_captures_observed"], 1);
    assert_eq!(result["snapshot_read_successes_observed"], 2);
    assert_eq!(result["snapshot_read_rejections_observed"], 1);
    assert_eq!(result["corrupt_lines"], 1);
    assert!(result["production_reread_rate"].is_null());
    assert_does_not_leak(&run, snapshot_id);
    assert_does_not_leak(&run, &event_id);
}

#[test]
fn health_report_requires_registration_baseline_and_all_joint_points() {
    fn row(event: u8, instance: u8, slot: &str, state: &str) -> String {
        json!({"version":1,"event":vec![event;16],"instance":vec![instance;16],"slot":slot,"state":state}).to_string() + "\n"
    }
    let mut data = String::new();
    for event in [1, 2, 3] {
        data += &row(event, event, "registration", "registered");
        data += &row(
            event,
            event,
            "baseline",
            if event == 3 {
                "unknown"
            } else {
                "confirmed_healthy"
            },
        );
        data += &row(event, event, "timeout", "unknown");
    }
    data += &row(1, 1, "at_one_second", "confirmed_healthy");
    data += &row(1, 1, "at_ten_seconds", "confirmed_healthy");
    data += &row(1, 1, "at_sixty_seconds", "confirmed_healthy");
    data += &row(2, 2, "at_one_second", "confirmed_healthy");
    data += &row(2, 2, "at_ten_seconds", "unknown");
    data += &row(2, 2, "at_sixty_seconds", "censored");
    data += &row(1, 1, "at_one_second", "confirmed_healthy"); // exact duplicate
    let run = run(data.as_bytes(), &["--health"]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let out: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(out["recorded_timeouts"], 3);
    assert_eq!(out["excluded_missing_registration_or_baseline"], 1);
    assert_eq!(out["eligible_instances"], 2);
    assert_eq!(out["at_1s"]["healthy"], 2);
    assert_eq!(out["at_1s"]["valid_denominator"], 2);
    assert_eq!(out["at_10s"]["unknown"], 1);
    assert_eq!(out["at_60s"]["censored"], 1);
    assert_eq!(out["joint"]["valid_denominator"], 1);
    assert_eq!(out["joint"]["health_rate"], 1.0);
    assert_eq!(out["joint"]["unknown"], 1);
    assert!(out["overall_coverage"].is_null());
    assert!(!String::from_utf8_lossy(&run.stdout).contains("[1,1,1,1"));
}

#[test]
fn health_report_empty_or_conflicting_records_never_produce_success() {
    let empty = run(b"", &["--health"]);
    let out: Value = serde_json::from_slice(&empty.stdout).unwrap();
    assert!(out["at_1s"]["health_rate"].is_null());
    assert!(out["joint"]["health_rate"].is_null());
    let a = json!({"version":1,"event":vec![1;16],"instance":vec![2;16],"slot":"timeout","state":"unknown"}).to_string();
    let b = json!({"version":1,"event":vec![1;16],"instance":vec![3;16],"slot":"timeout","state":"unknown"}).to_string();
    let run = run(format!("{a}\n{b}\n").as_bytes(), &["--health"]);
    assert_eq!(run.status.code(), Some(1));
    assert!(run.stdout.is_empty());
}

#[test]
fn health_report_rejects_cross_instance_event_instead_of_inflating_sample() {
    let row =
        |slot: &str, instance: u8, state: &str| {
            json!({
        "version":1,"event":vec![7;16],"instance":vec![instance;16],"slot":slot,"state":state
    }).to_string() + "\n"
        };
    let input = row("registration", 1, "registered")
        + &row("baseline", 1, "confirmed_healthy")
        + &row("timeout", 1, "unknown")
        + &row("at_one_second", 2, "confirmed_healthy");
    let result = run(input.as_bytes(), &["--health"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
}

// Production read-observation streams: identities are opaque byte arrays and
// all reports must remain independent of paths and raw input text.
mod read_observations {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "freehand-read-private-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn write(&self, id: u8, data: &[u8]) {
            fs::write(
                self.0.join(format!("read-observation-{:032x}.jsonl", id)),
                data,
            )
            .unwrap();
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn id(n: u8) -> Value {
        json!([n, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    }
    fn candidate(n: u8, time: u64) -> Value {
        json!({"kind":"observation","event":{"kind":"candidate","id":id(n),"at_ms":time,
            "byte_cap":"yes","char_truncated":"no","judge_omitted":"unknown","delivery":"unknown"}})
    }
    fn read(n: Option<u8>, time: u64, source: &str, outcome: &str) -> Value {
        json!({"kind":"observation","event":{"kind":"read","candidate":n.map(id),"at_ms":time,"source":source,"outcome":outcome}})
    }
    fn end_window(n: u8, time: u64, reason: &str) -> Value {
        json!({"kind":"observation","event":{"kind":"window_end","candidate":id(n),"at_ms":time,"reason":reason}})
    }
    fn stream(payloads: Vec<Value>) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (seq, payload) in payloads.into_iter().enumerate() {
            serde_json::to_writer(
                &mut bytes,
                &json!({"schema":"freehand-read-observation-v1","seq":seq,"payload":payload}),
            )
            .unwrap();
            bytes.push(b'\n');
        }
        bytes
    }
    fn start() -> Value {
        json!({"kind":"stream_start"})
    }
    fn end(dropped: u64, open: u64) -> Value {
        json!({"kind":"stream_end","dropped":dropped,"open_windows":open})
    }
    fn call(path: &Path) -> (Run, Value) {
        let r = run(b"", &["--read-observations", path.to_str().unwrap()]);
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let out: Value = serde_json::from_slice(&r.stdout).unwrap();
        assert!(out["production_reread_rate"].is_null());
        assert!(out["determinable_reread_rate"].is_null());
        assert_eq!(out["determinable_reread_numerator"], 0);
        assert_eq!(out["determinable_reread_denominator"], 0);
        if out["determinable_coverage"].is_null() {
            assert!(out["determinable_reread_coverage"].is_null());
        } else {
            assert_eq!(out["determinable_reread_coverage"], 0.0);
        }
        assert_eq!(
            out["determinable_reread_unknown_candidates"],
            out["candidates_discovered"]
        );
        assert!(out["overall_coverage"].is_null());
        assert_does_not_leak(&r, path.to_str().unwrap());
        (r, out)
    }
    fn ok_stream(n: u8) -> Vec<u8> {
        stream(vec![
            start(),
            candidate(n, 10),
            read(Some(n), 11, "ControlledSnapshot", "Success"),
            end_window(n, 12, "NextUser"),
            end(0, 0),
        ])
    }
    #[test]
    fn complete_overlapping_windows_and_bash_are_descriptive_only() {
        let d = Dir::new();
        let mut c = candidate(2, 11);
        c["event"]["byte_cap"] = json!("unknown");
        d.write(
            1,
            &stream(vec![
                start(),
                candidate(1, 10),
                c,
                read(Some(1), 12, "ControlledSnapshot", "Success"),
                read(Some(2), 13, "ControlledSnapshot", "Failure"),
                read(None, 14, "LiteralCat", "Unknown"),
                read(None, 15, "BashUnobserved", "Unknown"),
                end_window(1, 16, "NextUser"),
                end_window(2, 16, "NextUser"),
                end(0, 0),
            ]),
        );
        let (_, out) = call(&d.0);
        assert_eq!(out["streams_discovered"], 1);
        assert_eq!(out["streams_incomplete_or_unknown"], 0);
        assert_eq!(out["candidates_discovered"], 2);
        assert_eq!(out["candidates_definitely_truncated"], 1);
        assert_eq!(out["candidates_truncation_unknown"], 1);
        assert_eq!(out["delivery_eligibility_unknown_candidates"], 2);
        assert_eq!(out["controlled_success_candidates"], 0);
        assert_eq!(out["unknown_candidates"], 2);
        assert_eq!(out["determinable_coverage"], 0.0);
    }
    #[test]
    fn failures_empty_reads_and_uncorrelated_success_never_imply_no_reread() {
        let d = Dir::new();
        d.write(
            1,
            &stream(vec![
                start(),
                candidate(1, 1),
                candidate(2, 1),
                candidate(3, 1),
                read(Some(1), 2, "ControlledSnapshot", "Failure"),
                read(Some(2), 2, "ControlledSnapshot", "Unknown"),
                read(None, 2, "ControlledSnapshot", "Success"),
                end_window(1, 3, "NextUser"),
                end_window(2, 3, "NextUser"),
                end_window(3, 3, "NextUser"),
                end(0, 0),
            ]),
        );
        let (_, out) = call(&d.0);
        assert_eq!(out["controlled_success_candidates"], 0);
        assert_eq!(out["unknown_candidates"], 3);
        assert_eq!(out["determinable_coverage"], 0.0);
    }
    #[test]
    fn incomplete_missing_and_corrupt_evidence_is_unknown() {
        let mut cases = Vec::new();
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
            end(0, 1),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
            end_window(1, 12, "NextUser"),
            json!({"kind":"observation_dropped","total":1}),
            end(1, 0),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
            end_window(1, 12, "NextUser"),
            end(1, 0),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
            end_window(1, 12, "NextUser"),
            end(0, 0),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(2), 11, "ControlledSnapshot", "Success"),
            end_window(1, 12, "NextUser"),
            end(0, 0),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
            end_window(1, 12, "NextUser"),
            end_window(1, 12, "NextUser"),
            end(0, 0),
        ]));
        cases.push(stream(vec![
            start(),
            candidate(1, 10),
            read(Some(1), 11, "ControlledSnapshot", "Success"),
            end_window(1, 12, "NextUser"),
            end(0, 0),
            end(0, 0),
        ]));
        let mut gap = ok_stream(1);
        let text = String::from_utf8(gap)
            .unwrap()
            .replace("\"seq\":2", "\"seq\":9");
        gap = text.into_bytes();
        cases.push(gap);
        let mut no_newline = ok_stream(1);
        no_newline.pop();
        cases.push(no_newline);
        for data in cases {
            let d = Dir::new();
            d.write(1, &data);
            let (_, out) = call(&d.0);
            assert_eq!(out["streams_incomplete_or_unknown"], 1, "{out}");
            assert_eq!(out["candidates_discovered"], 1, "{out}");
            assert_eq!(out["controlled_success_candidates"], 0, "{out}");
            assert_eq!(out["unknown_candidates"], 1, "{out}");
            assert!(out["determinable_coverage"].is_null(), "{out}");
        }
    }
    #[test]
    fn duplicate_ids_across_streams_and_bad_window_times_are_unknown() {
        let d = Dir::new();
        d.write(1, &ok_stream(1));
        d.write(2, &ok_stream(1));
        let (_, out) = call(&d.0);
        assert_eq!(out["streams_incomplete_or_unknown"], 2);
        assert_eq!(out["unknown_candidates"], 2);
        assert_eq!(out["controlled_success_candidates"], 0);
        let d = Dir::new();
        d.write(
            1,
            &stream(vec![
                start(),
                candidate(1, 10),
                read(Some(1), 600010, "ControlledSnapshot", "Success"),
                end_window(1, 600010, "Deadline"),
                end(0, 0),
            ]),
        );
        let (_, out) = call(&d.0);
        assert_eq!(out["unknown_candidates"], 1);
        assert_eq!(out["streams_incomplete_or_unknown"], 1);
    }
    #[test]
    fn invalid_candidate_still_taints_duplicate_identity_in_another_stream() {
        let d = Dir::new();
        let mut invalid = candidate(1, 10);
        invalid["event"]["delivery"] = json!("sent");
        d.write(
            1,
            &stream(vec![
                start(),
                invalid,
                end_window(1, 12, "NextUser"),
                end(0, 0),
            ]),
        );
        d.write(2, &ok_stream(1));
        let (_, out) = call(&d.0);
        assert_eq!(out["streams_incomplete_or_unknown"], 2);
        assert_eq!(out["controlled_success_candidates"], 0);
        assert_eq!(out["unknown_candidates"], 2);
        assert_eq!(out["candidates_definitely_truncated"], 0);
        assert_eq!(out["candidates_truncation_unknown"], 2);
    }
    #[test]
    fn deadline_and_interleaved_streams_work() {
        let d = Dir::new();
        d.write(
            1,
            &stream(vec![
                start(),
                candidate(1, 10),
                candidate(2, 20),
                read(Some(1), 21, "ControlledSnapshot", "Success"),
                end_window(1, 600010, "Deadline"),
                end_window(2, 600020, "Deadline"),
                end(0, 0),
            ]),
        );
        d.write(2, &ok_stream(3));
        let (_, out) = call(&d.0);
        assert_eq!(out["streams_incomplete_or_unknown"], 0);
        assert_eq!(out["candidates_discovered"], 3);
        assert_eq!(out["controlled_success_candidates"], 0);
        assert_eq!(out["unknown_candidates"], 3);
    }
    #[test]
    fn bad_content_names_or_unavailable_directory_never_leak() {
        let d = Dir::new();
        let secret = "PRIVATE_RAW_COMMAND_AND_PATH";
        let mut bytes = ok_stream(1);
        bytes.extend_from_slice(format!("{secret}\n").as_bytes());
        d.write(1, &bytes);
        fs::write(d.0.join(format!("read-observation-{secret}.jsonl")), secret).unwrap();
        fs::write(d.0.join("unrelated.txt"), secret).unwrap();
        let (run, out) = call(&d.0);
        assert_does_not_leak(&run, secret);
        assert_eq!(out["streams_discovered"], 2);
        assert_eq!(out["streams_incomplete_or_unknown"], 2);
        assert_eq!(out["unknown_candidates"], 1);
        let (_, missing) = call(&d.0.join(secret));
        assert_eq!(missing["directory_listing_complete"], false);
        assert!(missing["determinable_coverage"].is_null());
    }
    #[cfg(unix)]
    #[test]
    fn stream_symlink_is_never_followed() {
        use std::os::unix::fs::symlink;
        let d = Dir::new();
        let target = d.0.join("other.txt");
        fs::write(&target, ok_stream(1)).unwrap();
        symlink(
            &target,
            d.0.join(format!("read-observation-{:032x}.jsonl", 1)),
        )
        .unwrap();
        let (_, out) = call(&d.0);
        assert_eq!(out["streams_discovered"], 1);
        assert_eq!(out["streams_incomplete_or_unknown"], 1);
        assert_eq!(out["candidates_discovered"], 0);
    }
}
