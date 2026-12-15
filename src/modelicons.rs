//! Brand icons for model names in the browser interface: Claude's spark before claude-opus-5-5,
//! OpenAI's mark before gpt-6.1, without a table of models kept here.
//!
//! Parity port of `src/freehand/modelicons.py` (microsoft/FreeHand main a5e3ebe). The index and
//! the icons ship with Freehand in `model-icons.json` (copied next to this file, embedded with
//! `include_str!` and parsed once into a `OnceLock`), which scripts/model-icons.py writes from two
//! public sources, so nothing is fetched while Freehand runs:
//! - the models.dev catalog: gateways list models as "<maker>/<model>" ("anthropic/claude-opus-4.5",
//!   "meta-llama/llama-4") and give each model a family, so the catalog says who made a model and
//!   what its family is called;
//! - the LobeHub icon set (@lobehub/icons-static-svg): a model's family ("claude", "gemini",
//!   "qwen") or its maker ("openai", "xai", "meta"), in colour where there is one. Only the icons
//!   some name leads to are kept.
//!
//! A name neither knows gets no icon.
//!
//! Python's `Counter.most_common(1)` tie-break is preserved: among equal counts the value first
//! voted for wins (CPython's `most_common` sorts stably over insertion order).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{Map, Value};

/// The bundled index file, as in Python's `BUNDLED = Path(__file__).with_name("model-icons.json")`;
/// here its contents are embedded instead of read from disk.
pub const BUNDLED: &str = "model-icons.json";

const BUNDLED_JSON: &str = include_str!("model-icons.json");

/// "Claude-Opus-4.5" and "claude_opus_4_5" are one name: lower case, words joined by "-".
pub fn norm(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// `norm(str(value or ""))` for a catalog field that should be a string but may not be.
fn norm_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => norm(s),
        Some(Value::Bool(true)) => norm("True"),
        Some(Value::Number(n)) => norm(&n.to_string()),
        _ => String::new(),
    }
}

/// Python's `DATED = re.compile(r"-(\d{8}|\d{4}-\d{2}-\d{2}|\d{4}|latest|preview|free|thinking|exp)$")`:
/// the name without that suffix, when it ends with one.
fn strip_dated(name: &str) -> Option<&str> {
    let bytes = name.as_bytes();
    let digit = |i: usize| bytes.get(i).is_some_and(|b| b.is_ascii_digit());
    // (suffix length, positions within the suffix that must be digits); the suffix starts with '-'.
    let dated: [(usize, &[usize]); 3] = [
        (9, &[1, 2, 3, 4, 5, 6, 7, 8]),   // -\d{8}
        (11, &[1, 2, 3, 4, 6, 7, 9, 10]), // -\d{4}-\d{2}-\d{2}
        (5, &[1, 2, 3, 4]),               // -\d{4}
    ];
    for (len, digits) in dated {
        if name.len() > len {
            let at = name.len() - len;
            let dashes_ok = bytes[at] == b'-'
                && (len != 11 || (bytes[at + 5] == b'-' && bytes[at + 8] == b'-'));
            if dashes_ok && digits.iter().all(|d| digit(at + d)) {
                return Some(&name[..at]);
            }
        }
    }
    for word in ["latest", "preview", "free", "thinking", "exp"] {
        if let Some(head) = name.strip_suffix(word).and_then(|h| h.strip_suffix('-')) {
            if !head.is_empty() {
                return Some(head);
            }
        }
    }
    None
}

/// A model's own name, without the date, a "latest" or the ":free" a service adds.
pub fn base(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or_default();
    let untagged = last.split(':').next().unwrap_or_default();
    let mut name = norm(untagged.trim_start_matches('~'));
    while let Some(stripped) = strip_dated(&name) {
        name = stripped.to_string();
    }
    name
}

/// An insertion-ordered counter: Python's `Counter`, whose `most_common` keeps first-seen order
/// among equal counts.
#[derive(Default)]
struct Counter {
    counts: Vec<(String, i64)>,
    at: HashMap<String, usize>,
}

impl Counter {
    fn add(&mut self, key: &str, weight: i64) {
        match self.at.get(key) {
            Some(&i) => self.counts[i].1 += weight,
            None => {
                self.at.insert(key.to_string(), self.counts.len());
                self.counts.push((key.to_string(), weight));
            }
        }
    }

    fn get(&self, key: &str) -> i64 {
        self.at.get(key).map_or(0, |&i| self.counts[i].1)
    }

    /// `most_common(1)[0][0]`: highest count, first voted among ties.
    fn pick(&self) -> Option<&str> {
        self.counts
            .iter()
            .fold(None::<&(String, i64)>, |best, entry| match best {
                Some(best) if best.1 >= entry.1 => Some(best),
                _ => Some(entry),
            })
            .map(|(key, _)| key.as_str())
    }
}

/// An insertion-ordered table of counters: Python's `defaultdict(Counter)`.
#[derive(Default)]
struct Votes {
    table: Vec<(String, Counter)>,
    at: HashMap<String, usize>,
}

impl Votes {
    fn counter(&mut self, key: &str) -> &mut Counter {
        match self.at.get(key) {
            Some(&i) => &mut self.table[i].1,
            None => {
                self.at.insert(key.to_string(), self.table.len());
                self.table.push((key.to_string(), Counter::default()));
                &mut self.table.last_mut().expect("just pushed").1
            }
        }
    }

    fn vote(&mut self, key: &str, maker: &str, weight: i64) {
        if !key.is_empty() && !maker.is_empty() {
            self.counter(key).add(maker, weight);
        }
    }

    /// `{k: v.most_common(1)[0][0] for k, v in table.items() if v}`.
    fn pick(&self) -> Map<String, Value> {
        let mut result = Map::new();
        for (key, counter) in &self.table {
            if let Some(winner) = counter.pick() {
                result.insert(key.clone(), Value::String(winner.to_string()));
            }
        }
        result
    }
}

/// `re.search(r"[a-z]{n}", word)`: a run of at least `n` lower-case ASCII letters.
fn has_letter_run(word: &str, n: usize) -> bool {
    let mut run = 0;
    for c in word.chars() {
        run = if c.is_ascii_lowercase() { run + 1 } else { 0 };
        if run >= n {
            return true;
        }
    }
    false
}

/// The index the names are looked up in: model -> maker, family -> maker, model -> family, and
/// the icons.
pub fn build(catalog: &Map<String, Value>, icons: &[String], version: &str) -> Map<String, Value> {
    let mut models = Votes::default();
    let mut families = Votes::default();
    let mut family_of = Votes::default();
    // {norm(k): v for k, v in catalog.items() if v is a dict with a dict "models"}; a later
    // provider whose name norms to the same key replaces the earlier one in place.
    let mut providers: Vec<(String, &Map<String, Value>)> = Vec::new();
    let mut provider_at: HashMap<String, usize> = HashMap::new();
    for (key, value) in catalog {
        let Some(models_of) = value
            .as_object()
            .and_then(|p| p.get("models"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let pid = norm(key);
        match provider_at.get(&pid) {
            Some(&i) => providers[i].1 = models_of,
            None => {
                provider_at.insert(pid.clone(), providers.len());
                providers.push((pid, models_of));
            }
        }
    }
    // Who makes models: the words gateways put before them.
    let mut makers = Counter::default();
    for (_, models_of) in &providers {
        for key in models_of.keys() {
            if key.contains('/') && !key.starts_with('@') {
                makers.add(
                    &norm(
                        key.trim_start_matches('~')
                            .split('/')
                            .next()
                            .unwrap_or_default(),
                    ),
                    1,
                );
            }
        }
    }
    for (pid, models_of) in &providers {
        for (key, info) in *models_of {
            let info = info.as_object();
            let maker = if key.contains('/') && !key.starts_with('@') {
                norm(
                    key.trim_start_matches('~')
                        .split('/')
                        .next()
                        .unwrap_or_default(),
                )
            } else {
                String::new()
            };
            // A maker's own service names its models without a prefix: "anthropic" lists
            // "claude-opus-4-5".
            let own = if maker.is_empty() && makers.get(pid) >= 2 {
                pid.as_str()
            } else {
                ""
            };
            let name = base(key);
            let family = norm_value(info.and_then(|i| i.get("family")));
            for (who, weight) in [(maker.as_str(), 1), (own, 3)] {
                models.vote(&name, who, weight);
                families.vote(&family, who, weight);
            }
            if !family.is_empty() {
                family_of.counter(&name).add(&family, 1);
            }
        }
    }
    let mut heads: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let family_names = families.table.iter().map(|(f, _)| f.clone());
    let family_of_names = family_of
        .table
        .iter()
        .flat_map(|(_, counter)| counter.counts.iter().map(|(f, _)| f.clone()));
    for family in family_names.chain(family_of_names) {
        let head = family.split('-').next().unwrap_or_default().to_string();
        if seen.insert(head.clone()) {
            heads.push(head);
        }
    }
    heads.retain(|h| has_letter_run(h, 3));
    heads.sort();
    let mut icon_set: Vec<&String> = icons.iter().collect();
    icon_set.sort();
    icon_set.dedup();

    let mut result = Map::new();
    result.insert("version".to_string(), Value::String(version.to_string()));
    result.insert(
        "icons".to_string(),
        Value::Array(
            icon_set
                .into_iter()
                .map(|i| Value::String(i.clone()))
                .collect(),
        ),
    );
    result.insert("models".to_string(), Value::Object(models.pick()));
    result.insert("families".to_string(), Value::Object(families.pick()));
    result.insert("family_of".to_string(), Value::Object(family_of.pick()));
    result.insert(
        "heads".to_string(),
        Value::Array(heads.into_iter().map(Value::String).collect()),
    );
    result
}

/// The bundled index, read once.
pub fn index() -> &'static Map<String, Value> {
    static INDEX: OnceLock<Map<String, Value>> = OnceLock::new();
    INDEX.get_or_init(|| {
        serde_json::from_str::<Value>(BUNDLED_JSON)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    })
}

fn strip_trailing_digits(word: &str) -> &str {
    word.trim_end_matches(|c: char| c.is_ascii_digit())
}

/// The icon of a family or maker word: "qwen3" is qwen, "x-ai" xai, "mistralai" mistral,
/// "meta-llama" meta; *loose*, for a maker, also an icon named after it ("xiaomi" is xiaomimimo).
fn brand(word: &str, icons: &HashSet<&str>, sorted_icons: &[&str], loose: bool) -> String {
    let word = norm(word);
    let mut tries: Vec<String> = vec![
        word.clone(),
        strip_trailing_digits(&word).to_string(),
        word.replace('-', ""),
        word.split('-').next().unwrap_or_default().to_string(),
    ];
    let ai_stripped: Vec<String> = tries
        .iter()
        .filter(|t| t.ends_with("ai") && t.len() > 4)
        .map(|t| t[..t.len() - 2].to_string())
        .collect();
    tries.extend(ai_stripped);
    let mut seen: HashSet<&str> = HashSet::new();
    for t in tries.iter().map(String::as_str).filter(|t| !t.is_empty()) {
        if !seen.insert(t) {
            continue;
        }
        let color = format!("{t}-color");
        if icons.contains(color.as_str()) {
            return color;
        }
        if icons.contains(t) {
            return t.to_string();
        }
    }
    if loose && word.len() >= 4 {
        let prefix = word.replace('-', "");
        if let Some(icon) = sorted_icons
            .iter()
            .find(|i| i.starts_with(&prefix) && i.ends_with("-color"))
        {
            return icon.to_string();
        }
        if let Some(icon) = sorted_icons.iter().find(|i| i.starts_with(&prefix)) {
            return icon.to_string();
        }
    }
    String::new()
}

fn str_map<'a>(data: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    data.get(key).and_then(Value::as_object)
}

fn lookup_str<'a>(table: Option<&'a Map<String, Value>>, key: &str) -> &'a str {
    table
        .and_then(|t| t.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The icon's name for a model's name, or "" when neither source knows it.
///
/// "acme-dev-anthropic-claude-opus-5-5-20260101": the longest end of the name the catalog knows
/// (or a family it knows, for a model newer than the catalog) is the model, and what comes
/// before it a gateway's words.
pub fn icon_for(model: &str, data: Option<&Map<String, Value>>) -> String {
    let data: &Map<String, Value> = match data {
        Some(data) => data,
        None => index(),
    };
    let icons: HashSet<&str> = data
        .get("icons")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if icons.is_empty() || model.is_empty() {
        return String::new();
    }
    let mut sorted_icons: Vec<&str> = icons.iter().copied().collect();
    sorted_icons.sort_unstable();
    let models = str_map(data, "models");
    let families = str_map(data, "families");
    let family_of = str_map(data, "family_of");
    let segments: Vec<&str> = model.split('/').collect();
    let hints: Vec<String> = segments[..segments.len() - 1]
        .iter()
        .map(|p| norm(p))
        .collect();
    // Python's "".split("-") is [""], not [].
    let base_name = base(model);
    let words: Vec<&str> = base_name.split('-').collect();
    let (mut found_at, mut maker, mut family) = (usize::MAX, "", "");
    for i in 0..words.len() {
        let name = words[i..].join("-");
        if models.is_some_and(|m| m.contains_key(&name)) {
            found_at = i;
            maker = lookup_str(models, &name);
            family = lookup_str(family_of, &name);
            break;
        }
        let mut fam = "";
        for j in (i + 1..=usize::min(words.len(), i + 3)).rev() {
            let candidate = words[i..j].join("-");
            if let Some((key, _)) = families.and_then(|f| f.get_key_value(&candidate)) {
                fam = key.as_str();
                break;
            }
        }
        if !fam.is_empty() {
            found_at = i;
            maker = lookup_str(families, fam);
            family = fam;
            break;
        }
    }
    let heads: HashSet<&str> = data
        .get("heads")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let named: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| heads.contains(strip_trailing_digits(w)))
        .collect();
    if found_at == usize::MAX {
        // Neither knows it (or there is no catalog): a word of the name that is a brand, a
        // family's first.
        for w in named.iter().chain(words.iter()) {
            let got = if has_letter_run(w, 3) {
                brand(w, &icons, &sorted_icons, false)
            } else {
                String::new()
            };
            if !got.is_empty() {
                return got;
            }
        }
        for hint in &hints {
            let got = brand(hint, &icons, &sorted_icons, false);
            if !got.is_empty() {
                return got;
            }
        }
        return String::new();
    }
    // A family's own icon (Claude's spark, Gemini's) before its maker's (Anthropic's, Google's);
    // a host that serves a model under its own name (groq's llama-3.3-70b-versatile) is not its
    // maker, the family's maker is.
    let mut tries: Vec<(&str, bool)> = vec![(words[found_at], false)];
    tries.extend(named.iter().map(|w| (*w, false)));
    tries.push((family.split('-').next().unwrap_or_default(), false));
    tries.push((lookup_str(families, family), true));
    tries.push((maker, true));
    tries.extend(hints.iter().map(|h| (h.as_str(), true)));
    for (word, loose) in tries {
        let got = if !word.is_empty() && has_letter_run(word, 2) {
            brand(word, &icons, &sorted_icons, loose)
        } else {
            String::new()
        };
        if !got.is_empty() {
            return got;
        }
    }
    String::new()
}

pub fn icons_for(names: &[String]) -> Map<String, Value> {
    let data = index();
    let mut result = Map::new();
    for name in names {
        result.insert(name.clone(), Value::String(icon_for(name, Some(data))));
    }
    result
}

/// Python's `SLUG = re.compile(r"^[a-z0-9][a-z0-9-]{0,60}$")`.
fn is_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    (1..=61).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// The icon's SVG, as bundled.
pub fn svg(slug: &str) -> Option<Vec<u8>> {
    if !is_slug(slug) {
        return None;
    }
    index()
        .get("svg")
        .and_then(Value::as_object)
        .and_then(|svg| svg.get(slug))
        .and_then(Value::as_str)
        .map(|body| body.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog() -> Map<String, Value> {
        json!({
            "anthropic": {"models": {"claude-opus-4-5": {"family": "claude-opus"},
                                     "claude-sonnet-4-5-20250929": {"family": "claude-sonnet"}}},
            "openai": {"models": {"gpt-5.2": {"family": "gpt"}, "o3-mini": {"family": "o"},
                                  "gpt-oss-120b": {"family": "gpt-oss"}}},
            "openrouter": {"models": {"anthropic/claude-opus-4.5": {"family": "claude-opus"},
                                      "openai/gpt-5.2": {"family": "gpt"}, "openai/o3-mini": {"family": "o"},
                                      "meta-llama/llama-4-maverick": {"family": "llama"},
                                      "x-ai/grok-4": {"family": "grok"}, "qwen/qwen3-coder": {"family": "qwen3"},
                                      "mistralai/mistral-large": {"family": "mistral-large"}}},
            "vercel": {"models": {"anthropic/claude-sonnet-4.5": {"family": "claude-sonnet"},
                                  "meta/llama-3.3-70b": {"family": "llama"}, "xai/grok-4": {"family": "grok"}}},
            // A host serving a model under its own name is not who made it.
            "groq": {"models": {"llama-3.3-70b-versatile": {"family": "llama"}}},
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    fn icons() -> Vec<String> {
        [
            "claude",
            "claude-color",
            "anthropic",
            "openai",
            "meta",
            "meta-color",
            "grok",
            "xai",
            "qwen",
            "qwen-color",
            "mistral",
            "mistral-color",
            "groq",
            "codex",
            "codex-color",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn a_model_name_gets_the_icon_of_its_family_or_maker() {
        let index = build(&catalog(), &icons(), "1.0.0");
        for (name, icon) in [
            ("claude-opus-4-5", "claude-color"), // a family's own mark before its maker's
            ("claude-opus-9-1", "claude-color"), // newer than the catalog: its family is known
            (
                "acme-dev-anthropic-claude-opus-4-5-20260101",
                "claude-color",
            ),
            (
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                "claude-color",
            ),
            ("gpt-5.2", "openai"),
            ("gpt-6.1-codex", "openai"),
            ("acme-gpt-6.1-sol", "openai"),
            ("o3-mini", "openai"),
            ("gpt-oss-120b", "openai"),
            ("llama-3.3-70b-versatile", "meta-color"), // served by groq, made by meta
            ("grok-4", "grok"),
            ("qwen3-coder-plus", "qwen-color"),
            ("mistral-large-latest", "mistral-color"),
            ("openrouter/anthropic/claude-opus-4.5", "claude-color"),
            ("totally-unknown-model", ""),
            ("", ""),
        ] {
            assert_eq!(icon_for(name, Some(&index)), icon, "name={name}");
        }
    }

    #[test]
    fn without_a_catalog_a_brand_named_in_the_model_name_is_used() {
        let empty = build(&Map::new(), &icons(), "1.0.0");
        assert_eq!(icon_for("claude-opus-4-5", Some(&empty)), "claude-color");
        assert_eq!(icon_for("mystery-7b", Some(&empty)), "");
        let no_icons = build(&catalog(), &[], "1.0.0");
        assert_eq!(icon_for("gpt-5", Some(&no_icons)), ""); // no icon set, no icons
    }

    #[test]
    fn norm_and_base_match_python() {
        assert_eq!(norm("Claude-Opus-4.5"), "claude-opus-4-5");
        assert_eq!(norm("claude_opus_4_5"), "claude-opus-4-5");
        assert_eq!(norm("  --GPT__6.1-- "), "gpt-6-1");
        assert_eq!(base("anthropic/claude-opus-4.5"), "claude-opus-4-5");
        assert_eq!(base("~vendor/model-2026-01-01"), "model");
        assert_eq!(base("model-20260101"), "model");
        assert_eq!(base("model-2026"), "model");
        assert_eq!(base("model-latest:free"), "model");
        assert_eq!(base("model-thinking-exp"), "model");
        assert_eq!(base("model-20261"), "model-20261"); // five digits is not a date
        assert_eq!(base("model-2026-01"), "model-2026-01");
        assert_eq!(base("gpt-5.2"), "gpt-5-2");
    }

    #[test]
    fn counter_ties_go_to_the_first_vote() {
        // Two makers claim "shared" once each; the first in catalog order wins the tie, and a
        // maker's own listing (weight 3) outvotes a gateway's single vote.
        let catalog = json!({
            "gw-a": {"models": {"acme/shared": {"family": "shared"}, "acme/other": {"family": "x"}}},
            "gw-b": {"models": {"globex/shared": {"family": "shared"}}},
            "acme": {"models": {"shared": {"family": "shared"}, "solo": {"family": "shared"}}},
        })
        .as_object()
        .cloned()
        .unwrap();
        let index = build(&catalog, &icons(), "1");
        assert_eq!(index["models"]["shared"], json!("acme")); // 1 (gateway) + 3 (own) beats 1
        let tied = json!({
            "gw-a": {"models": {"acme/shared": {"family": "shared"}}},
            "gw-b": {"models": {"globex/shared": {"family": "shared"}}},
        })
        .as_object()
        .cloned()
        .unwrap();
        assert_eq!(
            build(&tied, &icons(), "1")["models"]["shared"],
            json!("acme")
        );
    }

    #[test]
    fn bundled_icons_are_served_without_the_network() {
        let names: Vec<String> = ["claude-opus-4-5", "gpt-5.2", "nobody-1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            Value::Object(icons_for(&names)),
            json!({"claude-opus-4-5": "claude-color", "gpt-5.2": "openai", "nobody-1": ""})
        );
        let body = svg("claude-color").expect("bundled svg");
        assert!(body.starts_with(b"<svg"));
        assert!(svg("not-an-icon").is_none());
        assert!(svg("../auth").is_none());
        assert!(svg("").is_none());
        assert!(svg(&"a".repeat(62)).is_none());
    }

    #[test]
    fn every_service_offered_has_a_bundled_brand() {
        // What the pages ask for besides model names (serviceBrand in web/app.js); the full
        // session.SERVICES list lands with session.rs, these are the ones named in the test.
        for word in [
            "openai", "claude", "moonshot", "ollama", "lmstudio", "vertexai",
        ] {
            let slug = icon_for(word, None);
            assert!(!slug.is_empty(), "word={word}");
            assert!(
                svg(&slug).is_some_and(|b| b.starts_with(b"<svg")),
                "word={word}"
            );
        }
    }

    #[test]
    fn every_icon_the_index_can_name_is_bundled_and_draws_nothing_but_shapes() {
        let data = index();
        let icons: HashSet<&str> = data["icons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let svgs = data["svg"].as_object().unwrap();
        assert!(!icons.is_empty());
        assert_eq!(
            icons,
            svgs.keys().map(String::as_str).collect::<HashSet<_>>()
        );
        for (slug, body) in svgs {
            let body = body.as_str().unwrap();
            assert!(body.starts_with("<svg"), "{slug}");
            let lower = body.to_lowercase();
            assert!(
                !lower.contains("<script")
                    && !lower.contains("javascript:")
                    && !lower.contains("<foreignobject"),
                "{slug}"
            );
            // No on<event>= attributes.
            assert!(
                !lower
                    .split(|c: char| c.is_whitespace())
                    .any(|attr| attr.starts_with("on") && attr.contains('=')),
                "{slug}"
            );
        }
    }
}
