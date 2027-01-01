//! Read-only report of opted-in local observations, not population estimates.
#[allow(dead_code)]
#[path = "../gap_delivery.rs"]
mod gap_delivery;
#[allow(dead_code)]
#[path = "../gap_intent.rs"]
mod gap_intent;
#[allow(dead_code)]
#[path = "../gap_metrics.rs"]
mod gap_metrics;
#[path = "../gap_read_report.rs"]
mod gap_read_report;
#[allow(dead_code)]
#[path = "../osutil.rs"]
mod osutil;

use std::io::{self, Read};
use std::path::PathBuf;

// Read at most one byte beyond the aggregation limit so the report can mark
// truncation without loading an arbitrarily large input.
const MAX_INPUT: u64 = 1024 * 1024 + 4;

enum Mode {
    Metrics,
    Archive,
    Health,
    Delivery(PathBuf),
    ReadObservations(PathBuf),
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mode = match args.as_slice() {
        [] => Mode::Metrics,
        [mode] if mode == "--archive" => Mode::Archive,
        [mode] if mode == "--health" => Mode::Health,
        [mode, path] if mode == "--read-observations" => Mode::ReadObservations(path.into()),
        [mode, option, path] if mode == "--delivery" && option == "--health-log" => {
            Mode::Delivery(path.into())
        }
        _ => {
            eprintln!("Usage: freehand-gap-report < events.jsonl");
            eprintln!("       freehand-gap-report --archive < archive-events.jsonl");
            eprintln!("       freehand-gap-report --health < health-events.jsonl");
            eprintln!(
                "       freehand-gap-report --delivery --health-log PATH < delivery-intents.jsonl"
            );
            eprintln!("       freehand-gap-report --read-observations DIR");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(mode) {
        eprintln!("Cannot read gap observations: {error}");
        std::process::exit(1);
    }
}

fn run(mode: Mode) -> io::Result<()> {
    if let Mode::ReadObservations(path) = &mode {
        let output = gap_read_report::report_json(path);
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    let mut bytes = Vec::new();
    io::stdin().lock().take(MAX_INPUT).read_to_end(&mut bytes)?;
    if let Mode::Delivery(path) = &mode {
        // Each log has its own bound. Do not include local paths or raw data in errors.
        let mut health = Vec::new();
        std::fs::File::open(path)
            .map_err(|_| io::Error::other("cannot open health log"))?
            .take(MAX_INPUT)
            .read_to_end(&mut health)
            .map_err(|_| io::Error::other("cannot read health log"))?;
        let output = gap_intent::report_json(&bytes, &health).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid delivery or health log")
        })?;
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    // An incomplete UTF-8 sequence at the input limit is truncated, not an
    // excuse to turn a partial JSON line into an observation.
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() && bytes.len() as u64 == MAX_INPUT => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(io::Error::other)?
        }
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    };
    let output = if matches!(mode, Mode::Health) {
        gap_delivery::report_json(text.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid health log"))?
    } else if matches!(mode, Mode::Archive) {
        gap_metrics::archive_report_json(text)
    } else {
        serde_json::json!({
        "schema": "freehand-gap-report-v1",
        "scope": "recorded_local_events_only",
        "production_reread_rate": null,
        "service_health_rate": null,
        "report": gap_metrics::report_json(text),
        })
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
