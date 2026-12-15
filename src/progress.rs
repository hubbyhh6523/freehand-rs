//! Opt-in progress communication; reminders ride existing model requests, never start their own.
//!
//! Parity port of `src/freehand/runtime/progress.py` (microsoft/FreeHand main a5e3ebe).
//! The prompt and reminder wording is copied verbatim.

use std::time::Instant;

pub const PROMPT: &str = r#"
## Progress updates
Before your first tool call, state in one sentence what you are about to do. While working, give short updates at
key moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence
per update is almost always enough. Use the person's language.
Share useful findings, decisions and next steps, not your internal deliberation. Group related operations into one
update rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.
Before a lengthy operation, briefly say what you are doing and why. If work remains, include your update with the
next tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise
to keep working.
"#;
pub const REMINDER: &str = "[harness] The user hasn't heard from you in a while. As you continue, keep them updated when there's something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't narrate internal deliberation or invent progress. If work remains, include the update with your next tool call in the same response.";
pub const SILENT_RESPONSES: i64 = 5;
pub const SILENT_SECONDS: i64 = 60;
pub const MAX_REMINDERS: i64 = 3;

/// One user turn's silence budget. Tool output and reasoning are not user-facing progress reports.
pub struct Reminder {
    pub sent: i64,
    clock: Box<dyn FnMut() -> f64 + Send>,
    since: f64,
    silent: i64,
}

impl Reminder {
    /// Python `Reminder()` with the default `time.monotonic` clock.
    pub fn new() -> Self {
        let start = Instant::now();
        Self::with_clock(Box::new(move || start.elapsed().as_secs_f64()))
    }

    /// Python `Reminder(clock)`: seconds from any monotonic source.
    pub fn with_clock(mut clock: Box<dyn FnMut() -> f64 + Send>) -> Self {
        let since = clock();
        Reminder {
            sent: 0,
            clock,
            since,
            silent: 0,
        }
    }

    pub fn observe(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.since = (self.clock)();
            self.silent = 0;
            self.sent = 0;
        } else {
            self.silent += 1;
        }
    }

    pub fn note(&mut self) -> Option<&'static str> {
        if self.silent == 0 || self.sent >= MAX_REMINDERS {
            return None;
        }
        if self.silent < SILENT_RESPONSES && (self.clock)() - self.since < SILENT_SECONDS as f64 {
            return None;
        }
        self.sent += 1;
        // Re-arm from this reminder, not from the original update, so time-based reminders
        // cannot pile up.
        self.silent = 0;
        self.since = (self.clock)();
        Some(REMINDER)
    }
}

impl Default for Reminder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn fake_clock() -> (Arc<Mutex<f64>>, Box<dyn FnMut() -> f64 + Send>) {
        let now = Arc::new(Mutex::new(1000.0));
        let reading = Arc::clone(&now);
        (now, Box::new(move || *reading.lock().unwrap()))
    }

    #[test]
    fn prompt_and_reminder_wording() {
        assert!(PROMPT.starts_with("\n## Progress updates\n"));
        assert!(PROMPT.ends_with("to keep working.\n"));
        assert!(REMINDER.starts_with("[harness] The user hasn't heard from you"));
        assert_eq!(
            (SILENT_RESPONSES, SILENT_SECONDS, MAX_REMINDERS),
            (5, 60, 3)
        );
    }

    #[test]
    fn silent_responses_trigger_a_reminder() {
        let (_now, clock) = fake_clock();
        let mut reminder = Reminder::with_clock(clock);
        // No silence yet, however long the turn runs.
        assert_eq!(reminder.note(), None);
        for _ in 0..SILENT_RESPONSES - 1 {
            reminder.observe("");
            assert_eq!(reminder.note(), None);
        }
        reminder.observe("   \n\t");
        assert_eq!(reminder.note(), Some(REMINDER));
        assert_eq!(reminder.sent, 1);
        // The budget re-arms: one more silent response is not enough on its own.
        reminder.observe("");
        assert_eq!(reminder.note(), None);
    }

    #[test]
    fn silent_seconds_trigger_a_reminder_and_rearm() {
        let (now, clock) = fake_clock();
        let mut reminder = Reminder::with_clock(clock);
        reminder.observe("");
        *now.lock().unwrap() += (SILENT_SECONDS - 1) as f64;
        assert_eq!(reminder.note(), None);
        *now.lock().unwrap() += 1.0;
        assert_eq!(reminder.note(), Some(REMINDER));
        // Re-armed from the reminder: another full silent minute is required.
        reminder.observe("");
        *now.lock().unwrap() += (SILENT_SECONDS - 1) as f64;
        assert_eq!(reminder.note(), None);
        *now.lock().unwrap() += 1.0;
        assert_eq!(reminder.note(), Some(REMINDER));
        assert_eq!(reminder.sent, 2);
    }

    #[test]
    fn reminders_are_capped_per_turn() {
        let (_now, clock) = fake_clock();
        let mut reminder = Reminder::with_clock(clock);
        for _ in 0..MAX_REMINDERS {
            for _ in 0..SILENT_RESPONSES {
                reminder.observe("");
            }
            assert_eq!(reminder.note(), Some(REMINDER));
        }
        assert_eq!(reminder.sent, MAX_REMINDERS);
        for _ in 0..SILENT_RESPONSES {
            reminder.observe("");
        }
        assert_eq!(reminder.note(), None);
    }

    #[test]
    fn visible_text_resets_the_budget() {
        let (now, clock) = fake_clock();
        let mut reminder = Reminder::with_clock(clock);
        for _ in 0..SILENT_RESPONSES {
            reminder.observe("");
        }
        assert_eq!(reminder.note(), Some(REMINDER));
        reminder.observe("found it");
        assert_eq!(reminder.sent, 0);
        // The clock restarts at the update, and the reminder cap is fresh again.
        reminder.observe("");
        *now.lock().unwrap() += (SILENT_SECONDS - 1) as f64;
        assert_eq!(reminder.note(), None);
        for _ in 0..MAX_REMINDERS {
            for _ in 0..SILENT_RESPONSES {
                reminder.observe("");
            }
            assert_eq!(reminder.note(), Some(REMINDER));
        }
    }

    #[test]
    fn default_clock_is_monotonic() {
        let mut reminder = Reminder::new();
        reminder.observe("");
        assert_eq!(reminder.note(), None);
        assert_eq!(reminder.sent, 0);
    }
}
