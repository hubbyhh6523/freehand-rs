//! Pure presentation text shared by every interface: service/plan/cost wording, context
//! notes, effort labels and the model-list scope identity. Split out of ui.rs so the
//! core (agent/session/control) and the hosts (server/workbench) can speak this wording
//! without depending on the terminal interface. Functions here take plain config/meta
//! maps and return text; they hold no state and start no work.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{auth, providers, session};

/// Python `str(value or "")`: a missing or null value is empty, as the original's
/// `str(cfg.get("api_base") or "")` reads it.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Offered for a model whose levels are not known.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Subscriptions: paid by the month, not by the token.
pub const PLAN_SERVICES: [&str; 2] = ["ChatGPT plan", "GitHub Copilot"];
/// Ends what plan_text says of another address that is sent no key.
pub const NAME_A_KEY: &str = "--api-key-env names one";

pub(crate) fn py_float(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub(crate) fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

pub fn compaction_note(data: &Map<String, Value>) -> String {
    if truthy(data.get("error")) {
        return format!("Context compaction skipped: {}", py_str(data.get("error")));
    }
    let head = if truthy(data.get("fallback")) {
        "Context nearly full, compacted as a fallback"
    } else {
        "Context compacted"
    };
    let thousands = |n: f64| {
        let digits = format!("{}", n as i64);
        let mut out = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(c);
        }
        out
    };
    format!(
        "{head}: {} → ~{} tokens; original transcript archived",
        thousands(py_float(data.get("tokens_before"))),
        thousands(py_float(data.get("estimated_tokens_after"))),
    )
}

/// What a context edit did, in tokens: "48.2K → ≈9.6K tokens (-80%)"; in items when no
/// request has reported usage yet.
pub fn edit_note(data: &Map<String, Value>) -> String {
    let t0 = py_float(data.get("tokens_before")) as i64;
    let t1 = data.get("tokens_after_est").filter(|v| !v.is_null());
    let mut note = match t1 {
        Some(t1) if t0 != 0 => {
            let t1 = py_float(Some(t1));
            format!(
                "{} → ≈{} tokens ({:+.0}%)",
                kfmt(t0 as f64),
                kfmt(t1),
                100.0 * (t1 - t0 as f64) / t0 as f64
            )
        }
        _ => format!(
            "{} → {} items",
            py_str(data.get("before")),
            py_str(data.get("after"))
        ),
    };
    let images =
        py_float(data.get("images_after")) as i64 - py_float(data.get("images_before")) as i64;
    if images != 0 {
        note += &format!(
            " · {images:+} image{}",
            if images.abs() != 1 { "s" } else { "" }
        );
    }
    note
}

/// The images a model put into its context to view them: "2 images · 1400×954, 1400×954".
pub fn viewed_note(viewed: &[Value]) -> String {
    let sizes: Vec<String> = viewed
        .iter()
        .map(|v| {
            let v = v.as_object();
            match v.and_then(|v| v.get("w")).filter(|w| truthy(Some(w))) {
                Some(w) => format!("{}×{}", py_str(Some(w)), py_str(v.and_then(|v| v.get("h")))),
                None => format!("{} KB", py_float(v.and_then(|v| v.get("kb"))) as i64),
            }
        })
        .collect();
    let shown = sizes[..sizes.len().min(3)].join(", ")
        + &if sizes.len() > 3 {
            format!(", +{}", sizes.len() - 3)
        } else {
            String::new()
        };
    format!(
        "{} image{} · {shown}",
        viewed.len(),
        if viewed.len() != 1 { "s" } else { "" }
    )
}

pub fn cost_text_meta(meta: &Map<String, Value>, long: bool) -> String {
    if meta.get("cost_known") == Some(&Value::Bool(false))
        || py_float(meta.get("input_tokens")) == 0.0
    {
        return String::new();
    }
    let cost = py_float(meta.get("cost_usd"));
    if meta.get("auth").and_then(Value::as_str) == Some("chatgpt") {
        format!("≈${cost:.2}{}", if long { " at API prices" } else { "" })
    } else {
        format!("${cost:.2}")
    }
}

/// The share of the context window the last request used, or None before the first one.
pub fn context_share(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> Option<f64> {
    let window = py_float(cfg.get("context_window"));
    let used = py_float(meta.get("last_context_tokens"));
    if window != 0.0 && used != 0.0 {
        Some((used / window).min(1.0))
    } else {
        None
    }
}

fn key_text(env: &str) -> String {
    // The key a session signs with, named as /status lists the credentials.
    if !env.is_empty() && std::env::var(env).is_ok_and(|v| !v.is_empty()) {
        format!("{env} in the environment")
    } else if !env.is_empty() && providers::api_key(Some(env)).is_some() {
        format!("{env} saved")
    } else {
        String::new()
    }
}

pub fn urlparse_host(api_base: &str) -> String {
    // urllib.parse.urlparse(...).netloc, or "the server".
    let rest = match api_base.split_once("://") {
        Some((_, rest)) => rest,
        None => api_base,
    };
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if netloc.is_empty() {
        "the server".to_string()
    } else {
        netloc.to_string()
    }
}

/// The service a session's requests go to, in a few words for the sidebar: whose plan or
/// key is being used. *kind* is the credential its last call was signed with, when it has
/// made one.
pub fn service_text(cfg: &Map<String, Value>, kind: &str) -> String {
    let provider = {
        let name = py_str(cfg.get("provider"));
        if name.is_empty() {
            providers::RESPONSES.to_string()
        } else {
            name
        }
    };
    let base = py_str(cfg.get("api_base"))
        .trim_end_matches('/')
        .to_string();
    let own = providers::get_provider(Some(&provider))
        .map(|p| p.api_base().trim_end_matches('/').to_string())
        .unwrap_or_default();
    if provider == providers::COPILOT {
        return "GitHub Copilot".to_string();
    }
    if !base.is_empty() && !own.is_empty() && base != own {
        // A server of the person's own is one service whichever API it is spoken to in.
        return urlparse_host(&base);
    }
    if provider == providers::ANTHROPIC {
        return "Anthropic API".to_string();
    }
    if provider == providers::CHAT {
        for (_, spec) in session::services() {
            let Some(spec) = spec.as_object() else {
                continue;
            };
            if spec.get("provider").and_then(Value::as_str) == Some(provider.as_str())
                && py_str(spec.get("api_base")).trim_end_matches('/') == base
            {
                return format!("{} API", py_str(spec.get("label")));
            }
        }
        return if base.is_empty() {
            "No service set".to_string()
        } else {
            urlparse_host(&base)
        };
    }
    if kind == "chatgpt" || (kind.is_empty() && session::plan_signs(cfg)) {
        return "ChatGPT plan".to_string();
    }
    "OpenAI API".to_string()
}

/// How this session signs its requests: which credential, and the service when it is not
/// the provider's own (a gateway).
pub fn plan_text(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> String {
    let provider = {
        let name = py_str(cfg.get("provider"));
        if name.is_empty() {
            providers::RESPONSES.to_string()
        } else {
            name
        }
    };
    let env = py_str(cfg.get("api_key_env"));
    let base = py_str(cfg.get("api_base"))
        .trim_end_matches('/')
        .to_string();
    let own = providers::get_provider(Some(&provider))
        .map(|p| p.api_base().trim_end_matches('/').to_string())
        .unwrap_or_default();
    let via = if !base.is_empty() && !own.is_empty() && base != own {
        format!(" via {}", urlparse_host(&base))
    } else {
        String::new()
    };
    // The provider's own key is not sent to another address, so "set OPENAI_API_KEY"
    // would not help there.
    let unnamed = if !via.is_empty() && env.is_empty() {
        format!("no API key{via}: {NAME_A_KEY}")
    } else {
        String::new()
    };
    if provider == providers::ANTHROPIC {
        let key = key_text(&env);
        if !key.is_empty() {
            return format!("Anthropic API{via} · {key}");
        }
        if !unnamed.is_empty() {
            return format!("Anthropic API · {unnamed}");
        }
        return "Anthropic API · no key: freehand login anthropic".to_string();
    }
    if provider == providers::COPILOT {
        return "Using GitHub Copilot subscription (official SDK)".to_string();
    }
    if provider == providers::CHAT {
        let base = py_str(cfg.get("api_base"));
        let base = if base.is_empty() {
            "set api_base".to_string()
        } else {
            base
        };
        let key = key_text(&env);
        return format!(
            "{base} · {}",
            if key.is_empty() { "no API key" } else { &key }
        );
    }
    let kind = py_str(meta.get("auth"));
    if kind == "chatgpt" || (kind.is_empty() && session::plan_signs(cfg)) {
        return format!("Using ChatGPT plan · Manage usage: {}", auth::USAGE_URL);
    }
    let key = key_text(&env);
    if !key.is_empty() {
        return format!("Using {key}{via}");
    }
    if kind == "api_key" {
        return format!("Using an API key{via}");
    }
    if !unnamed.is_empty() {
        let mut chars = unnamed.chars();
        let first = chars.next().unwrap_or_default().to_uppercase().to_string();
        return format!("{first}{}", chars.collect::<String>());
    }
    "Not signed in: /login, or set OPENAI_API_KEY".to_string()
}

/// The text of a message the person sent (any provider's format); "" for other items.
pub fn user_item_text(item: &Value) -> String {
    let Some(item) = item.as_object() else {
        return String::new();
    };
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return String::new();
    }
    match item.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.as_object())
            .map(|b| py_str(b.get("text")))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// A bash result as (output, succeeded, status such as "2.0s" or "exit 1 · 2.0s").
pub fn bash_parts(result: &str) -> (String, bool, String) {
    let (body, tail) = match result.rsplit_once('\n') {
        Some((body, tail)) if tail.starts_with('[') => (body.to_string(), tail.to_string()),
        _ => (result.to_string(), String::new()),
    };
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = if tail.is_empty() {
        vec!["not run"]
    } else {
        tail.trim_matches(['[', ']']).split(", ").collect()
    };
    let status = if ok && parts.len() > 1 {
        parts[1..].join(" · ")
    } else {
        parts.join(" · ")
    };
    (body, ok, status)
}

/// What the model had written of a reply when it was stopped, as an item of its transcript
/// in *provider*'s format (None for one this does not know).
pub fn said_item(provider: &str, text: &str) -> Option<Value> {
    match provider {
        providers::RESPONSES => Some(json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        })),
        providers::CHAT => Some(json!({"role": "assistant", "content": text})),
        providers::ANTHROPIC => Some(json!({
            "role": "assistant", "content": [{"type": "text", "text": text}],
        })),
        _ => None,
    }
}

pub fn effort_label(effort: &str, offered: &[String]) -> String {
    // How a level is called: "none" is thinking off, and a model that only turns thinking
    // on or off has on/off.
    if effort == "none" {
        return "off".to_string();
    }
    if offered == ["none", "high"] && effort == "high" {
        "on".to_string()
    } else {
        effort.to_string()
    }
}

pub fn efforts_text(offered: &[String]) -> String {
    let names: Vec<String> = offered.iter().map(|e| effort_label(e, offered)).collect();
    if names.len() == 1 {
        names[0].clone()
    } else {
        format!(
            "{} or {}",
            names[..names.len() - 1].join(", "),
            names[names.len() - 1]
        )
    }
}

pub type ModelsKey = Vec<String>;

pub fn models_key(cfg: &Map<String, Value>) -> ModelsKey {
    if let Some(gw) = cfg.get("gateway").filter(|v| truthy(Some(v))) {
        let gw = gw.as_object().cloned().unwrap_or_default();
        // json.dumps(gw, sort_keys=True): the gateway as a whole, keys sorted.
        let sorted: Map<String, Value> = {
            let mut pairs: Vec<(String, Value)> = gw.clone().into_iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            pairs.into_iter().collect()
        };
        return vec![
            "gateway".to_string(),
            py_str(gw.get("api_base")),
            py_str(gw.get("api_key_env")),
            Value::Object(sorted).to_string(),
        ];
    }
    vec![
        {
            let name = py_str(cfg.get("provider"));
            if name.is_empty() {
                providers::RESPONSES.to_string()
            } else {
                name
            }
        },
        py_str(cfg.get("api_base")),
        py_str(cfg.get("api_key_env")),
        {
            let auth = py_str(cfg.get("auth"));
            if auth.is_empty() {
                "auto".to_string()
            } else {
                auth
            }
        },
    ]
}

/// An opaque picker identity: connection edits invalidate lists without exposing
/// connection details.
pub fn models_scope(cfg: &Map<String, Value>) -> String {
    let connection = cfg
        .get("connection_id")
        .cloned()
        .unwrap_or_else(|| json!("current"));
    let identity = json!([connection, models_key(cfg)]);
    // json.dumps(identity) with default separators, as Python spells it.
    let text = identity.to_string().replace(',', ", ").replace(':', ": ");
    let digest = Sha256::digest(text.as_bytes());
    hex_lower(&digest)
}
