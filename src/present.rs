//! Pure presentation text shared by every interface: service/plan/cost wording, context
//! notes, effort labels and the model-list scope identity. Split out of ui.rs so the
//! core (agent/session/control) and the hosts (server/workbench) can speak this wording
//! without depending on the terminal interface. Functions here take plain config/meta
//! maps and return text; they hold no state and start no work.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{auth, providers};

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
const DEFAULT_MODEL: &str = "gpt-6.1-sol";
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

fn plan_py_str(v: Option<&Value>) -> String {
    if !truthy(v) {
        return String::new();
    }
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => plan_py_number(n),
        Some(other) => plan_py_repr(other),
        None => String::new(),
    }
}

fn plan_py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => plan_py_number(n),
        Value::String(s) => plan_py_repr_str(s),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(plan_py_repr)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, item)| format!("{}: {}", plan_py_repr_str(k), plan_py_repr(item)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn plan_py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn plan_py_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    if f == f.trunc() && f.abs() < 1e16 {
        format!("{f:.1}") // Python writes 2.0, not 2
    } else {
        format!("{f}")
    }
}

/// Whether the ChatGPT sign-in signs this config's calls (agent.py `plan_signs`).
pub(crate) fn plan_signs(cfg: &Map<String, Value>) -> bool {
    let provider = cfg
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(providers::RESPONSES);
    if provider != providers::RESPONSES {
        return false;
    }
    let mode = cfg
        .get("auth")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    let api_base = cfg
        .get("api_base")
        .filter(|v| truthy(Some(v)))
        .map(|v| plan_py_str(Some(v)))
        .unwrap_or_else(|| providers::Provider::Responses.api_base().to_string());
    if api_base.trim_end_matches('/')
        != providers::Provider::Responses
            .api_base()
            .trim_end_matches('/')
    {
        return false;
    }
    if let Some(env) = cfg.get("api_key_env").filter(|v| truthy(Some(v))) {
        let env = plan_py_str(Some(env));
        if env != providers::Provider::Responses.api_key_env()
            && providers::api_key(Some(&env)).is_some()
        {
            return false;
        }
    }
    auth::Store::new(None).has_login()
}

pub(crate) fn services() -> Map<String, Value> {
    let spec = |pairs: &[(&str, Value)]| -> Value {
        Value::Object(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    };
    let s = |v: &str| Value::String(v.to_string());
    let entries: Vec<(&str, Value)> = vec![
        (
            "openai",
            spec(&[
                ("label", s("OpenAI")),
                ("provider", s(providers::RESPONSES)),
                ("api_key_env", s("OPENAI_API_KEY")),
            ]),
        ),
        (
            "anthropic",
            spec(&[
                ("label", s("Anthropic")),
                ("provider", s(providers::ANTHROPIC)),
                ("api_key_env", s("ANTHROPIC_API_KEY")),
            ]),
        ),
        (
            "openrouter",
            spec(&[
                ("label", s("OpenRouter")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("OPENROUTER_API_KEY")),
                ("api_base", s("https://openrouter.ai/api/v1")),
                ("model", s("anthropic/claude-opus-5.5")),
            ]),
        ),
        (
            "aimlapi",
            spec(&[
                ("label", s("AI/ML API")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("AIMLAPI_API_KEY")),
                ("api_base", s("https://api.aimlapi.com/v1")),
                ("model", s("anthropic/claude-opus-5.5")),
            ]),
        ),
        (
            "gemini",
            spec(&[
                ("label", s("Google Gemini")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("GEMINI_API_KEY")),
                (
                    "api_base",
                    s("https://generativelanguage.googleapis.com/v1beta/openai"),
                ),
                ("model", s("gemini-4-neon")),
            ]),
        ),
        (
            "deepseek",
            spec(&[
                ("label", s("DeepSeek")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("DEEPSEEK_API_KEY")),
                ("api_base", s("https://api.deepseek.com/v1")),
                ("model", s("deepseek-v4-pro")),
            ]),
        ),
        (
            "kimi",
            spec(&[
                ("label", s("Moonshot Kimi")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("MOONSHOT_API_KEY")),
                ("api_base", s("https://api.moonshot.ai/v1")),
                ("model", s("kimi-k3.1-pro")),
            ]),
        ),
        (
            "kimi-cn",
            spec(&[
                ("label", s("Moonshot Kimi (CN)")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("MOONSHOT_API_KEY")),
                ("api_base", s("https://api.moonshot.cn/v1")),
                ("model", s("kimi-k3.1-pro")),
            ]),
        ),
        (
            "qwen",
            spec(&[
                ("label", s("Alibaba Qwen")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("DASHSCOPE_API_KEY")),
                (
                    "api_base",
                    s("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
                ),
                ("model", s("qwen3.8-max")),
            ]),
        ),
        (
            "qwen-cn",
            spec(&[
                ("label", s("Alibaba Qwen (CN)")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("DASHSCOPE_API_KEY")),
                (
                    "api_base",
                    s("https://dashscope.aliyuncs.com/compatible-mode/v1"),
                ),
                ("model", s("qwen3.8-max")),
            ]),
        ),
        (
            "zai",
            spec(&[
                ("label", s("Z.ai GLM")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("ZAI_API_KEY")),
                ("api_base", s("https://api.z.ai/api/paas/v4")),
                ("model", s("glm-5.3")),
            ]),
        ),
        (
            "zhipu",
            spec(&[
                ("label", s("Zhipu GLM (CN)")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("ZHIPU_API_KEY")),
                ("api_base", s("https://open.bigmodel.cn/api/paas/v4")),
                ("model", s("glm-5.3")),
            ]),
        ),
        (
            "minimax",
            spec(&[
                ("label", s("MiniMax")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("MINIMAX_API_KEY")),
                ("api_base", s("https://api.minimax.io/v1")),
                ("model", s("MiniMax-M3")),
            ]),
        ),
        (
            "minimax-cn",
            spec(&[
                ("label", s("MiniMax (CN)")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("MINIMAX_API_KEY")),
                ("api_base", s("https://api.minimax.cn/v1")),
                ("model", s("MiniMax-M3")),
            ]),
        ),
        (
            "xai",
            spec(&[
                ("label", s("xAI")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("XAI_API_KEY")),
                ("api_base", s("https://api.x.ai/v1")),
                ("model", s("grok-4.7")),
            ]),
        ),
        (
            "groq",
            spec(&[
                ("label", s("Groq")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("GROQ_API_KEY")),
                ("api_base", s("https://api.groq.com/openai/v1")),
                ("model", s("openai/gpt-oss-120b")),
            ]),
        ),
        (
            "mistral",
            spec(&[
                ("label", s("Mistral")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("MISTRAL_API_KEY")),
                ("api_base", s("https://api.mistral.ai/v1")),
                ("model", s("mistral-large-4")),
            ]),
        ),
        // A Bedrock API key is sent as the Anthropic SDK's key or a bearer token; both routes
        // have no GET /models, and which models an account may call depends on the account and
        // its region, so the model is only a starting point.
        (
            "bedrock",
            spec(&[
                ("label", s("Amazon Bedrock")),
                ("provider", s(providers::ANTHROPIC)),
                ("api_key_env", s("AWS_BEARER_TOKEN_BEDROCK")),
                (
                    "api_base",
                    s("https://bedrock-runtime.{region}.amazonaws.com/anthropic"),
                ),
                ("region", s("us-east-1")),
                ("model", s("global.anthropic.claude-opus-5-5")),
            ]),
        ),
        (
            "bedrock-openai",
            spec(&[
                ("label", s("Bedrock (OpenAI API)")),
                ("provider", s(providers::CHAT)),
                ("api_key_env", s("AWS_BEARER_TOKEN_BEDROCK")),
                (
                    "api_base",
                    s("https://bedrock-runtime.{region}.amazonaws.com/openai/v1"),
                ),
                ("region", s("us-east-1")),
                ("model", s("openai.gpt-oss-120b-1:0")),
            ]),
        ),
        // Azure names a model by the deployment the person made of it, so the model is asked for
        // ("deployment") and the preset's is only the name offered first. Each key variable is
        // the one its vendor's own SDK reads.
        (
            "azure",
            spec(&[
                ("label", s("Azure OpenAI")),
                ("provider", s(providers::RESPONSES)),
                ("api_key_env", s("AZURE_OPENAI_API_KEY")),
                (
                    "api_base",
                    s("https://{resource}.openai.azure.com/openai/v1"),
                ),
                ("model", s(DEFAULT_MODEL)),
                ("deployment", json!(true)),
            ]),
        ),
        (
            "azure-claude",
            spec(&[
                ("label", s("Azure Foundry Claude")),
                ("provider", s(providers::ANTHROPIC)),
                ("api_key_env", s("ANTHROPIC_FOUNDRY_API_KEY")),
                (
                    "api_base",
                    s("https://{resource}.services.ai.azure.com/anthropic"),
                ),
                ("model", s("claude-opus-5-5")),
                ("deployment", json!(true)),
            ]),
        ),
        // Vertex AI signs requests with the person's Google Cloud sign-in instead of a key
        // (auth "google"), in their project; the global location, which Google recommends for
        // its newest models, so the project is all that is asked.
        (
            "vertex",
            spec(&[
                ("label", s("Google Vertex AI")),
                ("provider", s(providers::CHAT)),
                ("auth", s("google")),
                (
                    "api_base",
                    s("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi"),
                ),
                ("model", s("google/gemini-4-neon")),
            ]),
        ),
        (
            "vertex-claude",
            spec(&[
                ("label", s("Vertex AI Claude")),
                ("provider", s(providers::ANTHROPIC)),
                ("auth", s("google")),
                (
                    "api_base",
                    s("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global"),
                ),
                ("model", s("claude-opus-5-5")),
            ]),
        ),
    ];
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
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
        for (_, spec) in services() {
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
    if kind == "chatgpt" || (kind.is_empty() && plan_signs(cfg)) {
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
    if kind == "chatgpt" || (kind.is_empty() && plan_signs(cfg)) {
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

#[cfg(test)]
mod plan_value_tests {
    use super::plan_py_str;
    use serde_json::json;

    #[test]
    fn plan_values_keep_session_python_string_semantics() {
        for (value, expected) in [
            (json!(["X"]), "['X']"),
            (json!({"x": true}), "{'x': True}"),
            (json!(2.0), "2.0"),
            (json!([]), ""),
        ] {
            assert_eq!(plan_py_str(Some(&value)), expected);
        }
    }
}
