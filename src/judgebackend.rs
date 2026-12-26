//! Model-backed judge transport: System One HTTP (TypeSafe Jev and compatible servers) and
//! the prompt/parse helpers for an LLM asked for JSON probabilities. The decision policies
//! live in `judge.rs` / `agent.rs`; everything here is fail-closed: a caller that does not
//! get a usable probability keeps its own default behavior.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::judge::{BackendConfig, BackendKind};

#[derive(Debug, Clone)]
pub enum BackendError {
    Auth(String),
    Payment(String),
    RateLimited(String),
    BadRequest(String),
    Server(String),
    Timeout,
    Unreachable(String),
    InvalidResponse(String),
}

impl BackendError {
    pub fn kind(&self) -> &'static str {
        match self {
            BackendError::Auth(_) => "auth",
            BackendError::Payment(_) => "payment_required",
            BackendError::RateLimited(_) => "rate_limited",
            BackendError::BadRequest(_) => "bad_request",
            BackendError::Server(_) => "server",
            BackendError::Timeout => "timeout",
            BackendError::Unreachable(_) => "unreachable",
            BackendError::InvalidResponse(_) => "invalid_response",
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::Auth(m)
            | BackendError::Payment(m)
            | BackendError::RateLimited(m)
            | BackendError::BadRequest(m)
            | BackendError::Server(m)
            | BackendError::Unreachable(m)
            | BackendError::InvalidResponse(m) => f.write_str(m),
            BackendError::Timeout => f.write_str("the judge request timed out"),
        }
    }
}

fn error_for_status(status: u16, body: &str) -> BackendError {
    let message = json_error_message(body);
    let detail = if message.is_empty() {
        format!("the judge service answered HTTP {status}")
    } else {
        format!("the judge service answered HTTP {status}: {message}")
    };
    match status {
        401 | 403 => BackendError::Auth(detail),
        402 => BackendError::Payment(detail),
        429 => BackendError::RateLimited(detail),
        400..=499 => BackendError::BadRequest(detail),
        _ => BackendError::Server(detail),
    }
}

fn json_error_message(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let msg = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").or_else(|| e.as_str().map(|_| e)))
                .and_then(Value::as_str)
                .or_else(|| v.get("message").and_then(Value::as_str))
        })
        .unwrap_or(body);
    msg.chars().take(300).collect()
}

/// One boolean question: `id` is the key in the answers object, `instructions` the sentence.
#[derive(Debug, Clone, Copy)]
pub struct BoolQuestion<'a> {
    pub id: &'a str,
    pub instructions: &'a str,
}

/// One choice question: `options` pairs an option name with its description.
#[derive(Debug, Clone, Copy)]
pub struct ChoiceQuestion<'a> {
    pub id: &'a str,
    pub instructions: &'a str,
    pub options: &'a [(&'a str, &'a str)],
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChoiceAnswer {
    pub choice: String,
    /// Probability of the chosen option, clamped to 0..=1 (0 when the judge reported none).
    pub probability: f64,
}

/// Ask a System One server (`jev` backend: TypeSafe, CLM, mude server or any compatible
/// endpoint). Boolean questions use System One's `noul` wire type and answer with a probability.
pub async fn jev_ask(
    cfg: &BackendConfig,
    state: &Value,
    questions: &[BoolQuestion<'_>],
) -> Result<HashMap<String, f64>, BackendError> {
    let mut wire_questions = Map::new();
    for q in questions {
        wire_questions.insert(
            q.id.to_string(),
            json!({"type": "noul", "instructions": q.instructions}),
        );
    }
    let body = json!({
        "model": cfg.model,
        "state": state,
        "questions": Value::Object(wire_questions),
    });
    let text = jev_post(cfg, &body).await?;
    parse_jev_answers(&text, questions)
}

/// Ask a System One server choice questions (`type: "choice"`, criteria = option descriptions).
pub async fn jev_ask_choices(
    cfg: &BackendConfig,
    state: &Value,
    questions: &[ChoiceQuestion<'_>],
) -> Result<HashMap<String, ChoiceAnswer>, BackendError> {
    let mut wire_questions = Map::new();
    for q in questions {
        let mut criteria = Map::new();
        for (name, description) in q.options {
            criteria.insert((*name).to_string(), json!(description));
        }
        wire_questions.insert(
            q.id.to_string(),
            json!({
                "type": "choice",
                "instructions": q.instructions,
                "criteria": Value::Object(criteria),
            }),
        );
    }
    let body = json!({
        "model": cfg.model,
        "state": state,
        "questions": Value::Object(wire_questions),
    });
    let text = jev_post(cfg, &body).await?;
    parse_jev_choices(&text, questions)
}

async fn jev_post(cfg: &BackendConfig, body: &Value) -> Result<String, BackendError> {
    let url = if cfg.base_url.is_empty() {
        crate::judge::TYPESAFE_BASE_URL.to_string()
    } else {
        cfg.base_url.clone()
    };
    let headers = jev_auth_headers(cfg)?;
    let client = reqwest::Client::builder()
        .user_agent(crate::auth::USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(cfg.timeout_ms.min(5000) as u64))
        .timeout(Duration::from_millis(cfg.timeout_ms.max(1) as u64))
        .build()
        .map_err(|e| {
            BackendError::Unreachable(format!("could not build the judge HTTP client: {e}"))
        })?;
    let mut req = client.post(&url).json(body);
    for (name, value) in headers {
        req = req.header(name, value);
    }
    let response = req.send().await.map_err(|e| {
        if e.is_timeout() {
            BackendError::Timeout
        } else {
            BackendError::Unreachable(format!("could not reach the judge service: {e}"))
        }
    })?;
    let status = response.status().as_u16();
    let text = response.text().await.map_err(|e| {
        if e.is_timeout() {
            BackendError::Timeout
        } else {
            BackendError::Unreachable(format!("could not read the judge response: {e}"))
        }
    })?;
    if !(200..300).contains(&status) {
        return Err(error_for_status(status, &text));
    }
    Ok(text)
}

fn jev_auth_headers(cfg: &BackendConfig) -> Result<Vec<(&'static str, String)>, BackendError> {
    let mut headers = vec![("Content-Type", "application/json".to_string())];
    // `api_key_env == Some("")` is an explicit JSON null: no key at all (local servers).
    let Some(env) = cfg.api_key_env.as_deref().filter(|e| !e.is_empty()) else {
        return Ok(headers);
    };
    let key = std::env::var(env).unwrap_or_default();
    if key.trim().is_empty() {
        return Err(BackendError::Auth(format!(
            "No API key is configured for the judge ({env})"
        )));
    }
    headers.push(("Authorization", format!("Bearer {}", key.trim())));
    Ok(headers)
}

/// The `answers` object of a System One response, unwrapping the Cloudflare
/// Workers AI envelope (`{success, result: {answers, ...}}`) when present.
fn jev_answers_object(parsed: &Value) -> Result<&serde_json::Map<String, Value>, BackendError> {
    parsed
        .get("answers")
        .or_else(|| parsed.get("result").and_then(|r| r.get("answers")))
        .and_then(Value::as_object)
        .ok_or_else(|| BackendError::InvalidResponse("the judge response has no answers".into()))
}

/// Parse a System One `{answers: {id: {noul: probability}}}` response.
pub fn parse_jev_answers(
    body: &str,
    questions: &[BoolQuestion<'_>],
) -> Result<HashMap<String, f64>, BackendError> {
    let parsed: Value = serde_json::from_str(body).map_err(|e| {
        BackendError::InvalidResponse(format!("the judge response was not JSON: {e}"))
    })?;
    let answers = jev_answers_object(&parsed)?;
    let mut out = HashMap::new();
    for q in questions {
        let Some(raw) = answers.get(q.id) else {
            return Err(BackendError::InvalidResponse(format!(
                "the judge gave no answer for \"{}\"",
                q.id
            )));
        };
        let value = raw
            .get("noul")
            .or_else(|| raw.get("probability"))
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
            .ok_or_else(|| {
                BackendError::InvalidResponse(format!(
                    "the judge gave no usable answer for \"{}\"",
                    q.id
                ))
            })?;
        out.insert(q.id.to_string(), value);
    }
    Ok(out)
}

/// Parse a System One choice response `{answers: {id: {choice, probabilities?, confidence?}}}`.
pub fn parse_jev_choices(
    body: &str,
    questions: &[ChoiceQuestion<'_>],
) -> Result<HashMap<String, ChoiceAnswer>, BackendError> {
    let parsed: Value = serde_json::from_str(body).map_err(|e| {
        BackendError::InvalidResponse(format!("the judge response was not JSON: {e}"))
    })?;
    let answers = jev_answers_object(&parsed)?;
    let mut out = HashMap::new();
    for q in questions {
        let Some(raw) = answers.get(q.id) else {
            return Err(BackendError::InvalidResponse(format!(
                "the judge gave no answer for \"{}\"",
                q.id
            )));
        };
        let Some(choice) = raw
            .get("choice")
            .and_then(Value::as_str)
            .filter(|c| q.options.iter().any(|(name, _)| *name == *c))
        else {
            return Err(BackendError::InvalidResponse(format!(
                "the judge gave no usable answer for \"{}\"",
                q.id
            )));
        };
        let probability = raw
            .get("probabilities")
            .and_then(|p| p.get(choice))
            .and_then(Value::as_f64)
            .or_else(|| raw.get("confidence").and_then(Value::as_f64))
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 1.0))
            .unwrap_or(0.0);
        out.insert(
            q.id.to_string(),
            ChoiceAnswer {
                choice: choice.to_string(),
                probability,
            },
        );
    }
    Ok(out)
}

/// The system prompt from mu's LLM judge: typed questions, JSON only, probability per answer.
pub const LLM_SYSTEM: &str = "You are a judgment function inside a coding agent harness. You read STATE and answer typed QUESTIONS about it. You never explain.\n\nAnswer formats, by question type:\n- boolean: {\"p\": <number>}  probability in [0,1] that the statement is true. Use the whole range; 0.5 means the state does not say.\n- choice:  {\"choice\": \"<one option name>\", \"p\": <number>}  p is the probability that this option is the right one.\n\nJudge only from STATE. Answer every question id. Reply with exactly one JSON object and nothing else:\n{\"answers\": {\"<question id>\": {...}}}";

pub fn llm_user(state: &Value, questions: &[BoolQuestion<'_>]) -> String {
    let state_text = match state {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
    };
    let mut qs = Map::new();
    for q in questions {
        qs.insert(
            q.id.to_string(),
            json!({"type": "boolean", "instructions": q.instructions}),
        );
    }
    format!(
        "STATE:\n{state_text}\n\nQUESTIONS:\n{}",
        serde_json::to_string_pretty(&Value::Object(qs)).unwrap_or_else(|_| "{}".into())
    )
}

pub fn llm_choice_user(state: &Value, questions: &[ChoiceQuestion<'_>]) -> String {
    let state_text = match state {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
    };
    let mut qs = Map::new();
    for q in questions {
        let mut options = Map::new();
        for (name, description) in q.options {
            options.insert((*name).to_string(), json!(description));
        }
        qs.insert(
            q.id.to_string(),
            json!({
                "type": "choice",
                "instructions": q.instructions,
                "options": Value::Object(options),
            }),
        );
    }
    format!(
        "STATE:\n{state_text}\n\nQUESTIONS:\n{}",
        serde_json::to_string_pretty(&Value::Object(qs)).unwrap_or_else(|_| "{}".into())
    )
}

/// The outermost JSON object in a reply that may be wrapped in prose or a code fence.
fn extract_json(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str(&text[start..=end]).ok()
}

/// Parse an LLM judge reply `{"answers": {id: {"p": probability}}}`.
pub fn parse_llm_answers(
    text: &str,
    questions: &[BoolQuestion<'_>],
) -> Result<HashMap<String, f64>, BackendError> {
    let parsed = extract_json(text).ok_or_else(|| {
        BackendError::InvalidResponse("the judge model did not reply with a JSON object".into())
    })?;
    let answers = parsed
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            BackendError::InvalidResponse(
                "the judge model did not reply with an answers object".into(),
            )
        })?;
    let mut out = HashMap::new();
    for q in questions {
        let value = answers
            .get(q.id)
            .and_then(|a| a.get("p"))
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 1.0))
            .ok_or_else(|| {
                BackendError::InvalidResponse(format!(
                    "the judge model gave no usable answer for \"{}\"",
                    q.id
                ))
            })?;
        out.insert(q.id.to_string(), value);
    }
    Ok(out)
}

/// Parse an LLM judge choice reply `{"answers": {id: {"choice": ..., "p": probability}}}`.
pub fn parse_llm_choices(
    text: &str,
    questions: &[ChoiceQuestion<'_>],
) -> Result<HashMap<String, ChoiceAnswer>, BackendError> {
    let parsed = extract_json(text).ok_or_else(|| {
        BackendError::InvalidResponse("the judge model did not reply with a JSON object".into())
    })?;
    let answers = parsed
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            BackendError::InvalidResponse(
                "the judge model did not reply with an answers object".into(),
            )
        })?;
    let mut out = HashMap::new();
    for q in questions {
        let Some(raw) = answers.get(q.id) else {
            return Err(BackendError::InvalidResponse(format!(
                "the judge model gave no answer for \"{}\"",
                q.id
            )));
        };
        let Some(choice) = raw
            .get("choice")
            .and_then(Value::as_str)
            .filter(|c| q.options.iter().any(|(name, _)| *name == *c))
        else {
            return Err(BackendError::InvalidResponse(format!(
                "the judge model gave no usable answer for \"{}\"",
                q.id
            )));
        };
        let probability = raw
            .get("p")
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 1.0))
            .unwrap_or(1.0);
        out.insert(
            q.id.to_string(),
            ChoiceAnswer {
                choice: choice.to_string(),
                probability,
            },
        );
    }
    Ok(out)
}

/// Ask the configured backend. `llm` is supplied by the caller (the agent's own provider),
/// so this function only handles the HTTP System One path.
pub async fn ask(
    cfg: &BackendConfig,
    state: &Value,
    questions: &[BoolQuestion<'_>],
) -> Result<HashMap<String, f64>, BackendError> {
    match cfg.kind {
        BackendKind::Jev => jev_ask(cfg, state, questions).await,
        BackendKind::Rules | BackendKind::Llm => Err(BackendError::Unreachable(
            "no HTTP judge backend configured".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn questions() -> Vec<BoolQuestion<'static>> {
        vec![
            BoolQuestion {
                id: "claims_done",
                instructions: "Does `final_message` say the work is finished?",
            },
            BoolQuestion {
                id: "needs_check",
                instructions: "Should the change be checked?",
            },
        ]
    }

    #[test]
    fn jev_answers_are_parsed_and_validated() {
        let qs = questions();
        let ok = parse_jev_answers(
            r#"{"answers":{"claims_done":{"noul":0.93},"needs_check":{"noul":0.05}}}"#,
            &qs,
        )
        .unwrap();
        assert!((ok["claims_done"] - 0.93).abs() < 1e-9);
        assert!((ok["needs_check"] - 0.05).abs() < 1e-9);

        let missing =
            parse_jev_answers(r#"{"answers":{"claims_done":{"noul":0.9}}}"#, &qs).unwrap_err();
        assert_eq!(missing.kind(), "invalid_response");
        let bad = parse_jev_answers(
            r#"{"answers":{"claims_done":{"noul":1.3},"needs_check":{"noul":0.5}}}"#,
            &qs,
        )
        .unwrap_err();
        assert_eq!(bad.kind(), "invalid_response");
        let no_answers = parse_jev_answers(r#"{"usage":{}}"#, &qs).unwrap_err();
        assert_eq!(no_answers.kind(), "invalid_response");

        // Cloudflare Workers AI wraps the System One payload in a result envelope.
        let envelope = parse_jev_answers(
            r#"{"success":true,"errors":[],"messages":[],"result":{"model":"clef-flash","answers":{"claims_done":{"type":"noul","noul":0.9456},"needs_check":{"type":"noul","noul":0.0511}},"usage":{"input_tokens":336,"output_tokens":0}}}"#,
            &qs,
        )
        .unwrap();
        assert!((envelope["claims_done"] - 0.9456).abs() < 1e-9);
        assert!((envelope["needs_check"] - 0.0511).abs() < 1e-9);
    }

    #[test]
    fn llm_reply_is_parsed_out_of_prose_or_a_fence() {
        let qs = questions();
        let text = "```json\n{\"answers\":{\"claims_done\":{\"p\":0.95},\"needs_check\":{\"p\":1.2}}}\n```";
        let ok = parse_llm_answers(text, &qs).unwrap();
        assert!((ok["claims_done"] - 0.95).abs() < 1e-9);
        assert_eq!(ok["needs_check"], 1.0, "probabilities are clamped to 0..=1");

        assert_eq!(
            parse_llm_answers("not json", &qs).unwrap_err().kind(),
            "invalid_response"
        );
        assert_eq!(
            parse_llm_answers(r#"{"answers":{"claims_done":{"p":0.9}}}"#, &qs)
                .unwrap_err()
                .kind(),
            "invalid_response"
        );
        assert_eq!(
            parse_llm_answers(
                r#"{"answers":{"claims_done":{"p":"high"},"needs_check":{"p":0.5}}}"#,
                &qs
            )
            .unwrap_err()
            .kind(),
            "invalid_response"
        );
    }

    #[test]
    fn llm_prompt_carries_state_and_every_question() {
        let state = json!({"user_message": "Fix it", "final_message": "Fixed it."});
        let prompt = llm_user(&state, &questions());
        assert!(prompt.contains("\"user_message\": \"Fix it\""), "{prompt}");
        assert!(prompt.contains("\"claims_done\""), "{prompt}");
        assert!(prompt.contains("\"needs_check\""), "{prompt}");
    }

    fn choice_questions() -> Vec<ChoiceQuestion<'static>> {
        vec![ChoiceQuestion {
            id: "part_1",
            instructions: "Is candidate `part_1` needed?",
            options: &[
                ("needed", "Contains useful evidence"),
                ("not_needed", "Routine status"),
                ("unclear", "Cannot tell"),
            ],
        }]
    }

    #[test]
    fn jev_choice_answers_use_probabilities_or_confidence() {
        let qs = choice_questions();
        let ok = parse_jev_choices(
            r#"{"answers":{"part_1":{"choice":"not_needed","probabilities":{"not_needed":0.93}}}}"#,
            &qs,
        )
        .unwrap();
        assert_eq!(ok["part_1"].choice, "not_needed");
        assert!((ok["part_1"].probability - 0.93).abs() < 1e-9);

        let confidence = parse_jev_choices(
            r#"{"answers":{"part_1":{"choice":"needed","confidence":0.8}}}"#,
            &qs,
        )
        .unwrap();
        assert_eq!(confidence["part_1"].choice, "needed");
        assert!((confidence["part_1"].probability - 0.8).abs() < 1e-9);

        let none = parse_jev_choices(r#"{"answers":{"part_1":{"choice":"needed"}}}"#, &qs).unwrap();
        assert_eq!(none["part_1"].probability, 0.0);

        assert_eq!(
            parse_jev_choices(r#"{"answers":{"part_1":{"choice":"other"}}}"#, &qs)
                .unwrap_err()
                .kind(),
            "invalid_response"
        );
        assert_eq!(
            parse_jev_choices(r#"{"answers":{}}"#, &qs)
                .unwrap_err()
                .kind(),
            "invalid_response"
        );

        let envelope = parse_jev_choices(
            r#"{"success":true,"result":{"model":"clef-flash","answers":{"part_1":{"type":"choice","choice":"needed","probabilities":{"needed":0.9702,"not_needed":0.0142},"confidence":0.9127}},"usage":{"input_tokens":336,"output_tokens":0}}}"#,
            &qs,
        )
        .unwrap();
        assert_eq!(envelope["part_1"].choice, "needed");
        assert!((envelope["part_1"].probability - 0.9702).abs() < 1e-9);
    }

    #[test]
    fn llm_choice_answers_are_parsed_and_checked() {
        let qs = choice_questions();
        let ok = parse_llm_choices(
            r#"{"answers":{"part_1":{"choice":"not_needed","p":0.95}}}"#,
            &qs,
        )
        .unwrap();
        assert_eq!(ok["part_1"].choice, "not_needed");
        assert!((ok["part_1"].probability - 0.95).abs() < 1e-9);
        let defaulted =
            parse_llm_choices(r#"{"answers":{"part_1":{"choice":"needed"}}}"#, &qs).unwrap();
        assert_eq!(defaulted["part_1"].probability, 1.0);
        assert_eq!(
            parse_llm_choices(r#"{"answers":{"part_1":{"choice":"maybe","p":0.9}}}"#, &qs)
                .unwrap_err()
                .kind(),
            "invalid_response"
        );
        let prompt = llm_choice_user(&json!({"goal": "fix"}), &qs);
        assert!(prompt.contains("\"not_needed\""), "{prompt}");
        assert!(prompt.contains("\"choice\""), "{prompt}");
    }
}
