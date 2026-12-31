//! Read-only report of opted-in local observations, not population estimates.
#[allow(dead_code)]
#[path = "../gap_metrics.rs"]
mod gap_metrics;

use std::io::{self, Read};

// Read at most one byte beyond the aggregation limit so the report can mark
// truncation without loading an arbitrarily large input.
const MAX_INPUT: u64 = 1024 * 1024 + 4;

fn main() {
    if std::env::args_os().len() != 1 {
        eprintln!("Usage: freehand-gap-report < events.jsonl");
        std::process::exit(2);
    }
    if let Err(error) = run() {
        eprintln!("Cannot read gap observations: {error}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    let mut bytes = Vec::new();
    io::stdin().lock().take(MAX_INPUT).read_to_end(&mut bytes)?;
    // An incomplete UTF-8 sequence at the input limit is truncated, not an
    // excuse to turn a partial JSON line into an observation.
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() && bytes.len() as u64 == MAX_INPUT => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(io::Error::other)?
        }
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    };
    let output = serde_json::json!({
        "schema": "freehand-gap-report-v1",
        "scope": "recorded_local_events_only",
        "production_reread_rate": null,
        "service_health_rate": null,
        "report": gap_metrics::report_json(text),
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
