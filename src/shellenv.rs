//! The environment bash commands get (`shell_environment_policy`).
//!
//! Parity port of `src/freehand/runtime/shellenv.py` (microsoft/FreeHand main a5e3ebe).
//! Freehand does not sandbox commands, so this is not a security boundary; it keeps API keys
//! and tokens out of commands for people who ask for that, so the model does not see them in a
//! command's output by accident.
//!
//! The environment is an ordered list of pairs (Python's dict preserves insertion order), and
//! the policy is the raw JSON value from the config. Pattern matching is Python's `fnmatch`
//! (`*`, `?`, `[seq]`, `[!seq]`), applied case-insensitively by uppercasing both the variable
//! name and the pattern first, exactly as the Python code does with `fnmatchcase`.

use serde_json::Value;

pub const CORE_ENV: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "FREEHAND_HOME",
    "FREEHAND_SESSION",
];
/// What programs on Windows need to start at all (find their libraries, the profile, a
/// temporary folder). Names there are not case sensitive: PATH is usually spelled Path.
pub const WINDOWS_CORE_ENV: &[&str] = &[
    "APPDATA",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PATHEXT",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];
pub const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

/// Subprocess environment filtering according to `shell_environment_policy`.
///
/// Defaults to inherit="all" with ignore_default_excludes=True so user workflows keep working
/// out of the box; setting ignore_default_excludes=False drops variables matching *KEY*,
/// *SECRET*, *TOKEN* (case-insensitive).
pub fn filter_env(env: Vec<(String, String)>, policy: Option<&Value>) -> Vec<(String, String)> {
    let Some(policy) = policy
        .and_then(Value::as_object)
        .filter(|policy| !policy.is_empty())
    else {
        return env;
    };
    // Python: str(env_policy.get("inherit") or "all").lower()
    let inherit = match policy.get("inherit") {
        Some(value) if py_truthy(value) => py_str(value).to_lowercase(),
        _ => "all".into(),
    };
    let mut out: Vec<(String, String)> = match inherit.as_str() {
        "none" => Vec::new(),
        "core" => env
            .into_iter()
            .filter(|(key, _)| {
                if crate::osutil::WINDOWS {
                    let upper = key.to_uppercase();
                    CORE_ENV.contains(&upper.as_str())
                        || WINDOWS_CORE_ENV.contains(&upper.as_str())
                } else {
                    CORE_ENV.contains(&key.as_str())
                }
            })
            .collect(),
        _ => env,
    };
    // Python: `ignore_defaults is False` — only the literal false enables the default
    // excludes; 0, "" and null do not.
    let mut excludes: Vec<String> =
        if policy.get("ignore_default_excludes") == Some(&Value::Bool(false)) {
            DEFAULT_ENV_EXCLUDES.iter().map(|p| p.to_string()).collect()
        } else {
            Vec::new()
        };
    excludes.extend(pattern_list(policy.get("exclude")));
    if !excludes.is_empty() {
        let patterns: Vec<String> = excludes.iter().map(|p| p.to_uppercase()).collect();
        out.retain(|(key, _)| {
            let key = key.to_uppercase();
            !patterns.iter().any(|pattern| fnmatch_case(&key, pattern))
        });
    }
    let only: Vec<String> = pattern_list(policy.get("include_only"))
        .iter()
        .map(|p| p.to_uppercase())
        .collect();
    if !only.is_empty() {
        out.retain(|(key, _)| {
            let key = key.to_uppercase();
            only.iter().any(|pattern| fnmatch_case(&key, pattern))
        });
    }
    // Python: for k, v in (env_policy.get("set") or {}).items(): if v is not None: out[k] = str(v)
    // Assigning an existing key keeps its original position, as a Python dict does.
    if let Some(set) = policy.get("set").and_then(Value::as_object) {
        for (key, value) in set {
            if value.is_null() {
                continue;
            }
            match out.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = py_str(value),
                None => out.push((key.clone(), py_str(value))),
            }
        }
    }
    out
}

/// Python `[str(p) for p in (policy.get(key) or []) if isinstance(p, str)]`: only string
/// entries count. A bare string value iterates as its characters and a dict as its keys,
/// which is what Python would do with those (malformed) shapes, so mirror it.
fn pattern_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
        Some(Value::Object(obj)) => obj.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    Star,
    AnyChar,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

/// Tokenize an fnmatch pattern the way Python's `fnmatch.translate` does: `*` and `?` are
/// wildcards, `[...]` is a character class (`[!...]` negated, a `]` right after the opening
/// bracket or `!` is a literal member, `a-z` is a range), an unterminated `[` is a literal,
/// and everything else — backslash included — is a literal character.
fn tokenize(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            '?' => {
                tokens.push(Token::AnyChar);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let negated = j < chars.len() && chars[j] == '!';
                if negated {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    tokens.push(Token::Literal('['));
                    i += 1;
                } else {
                    let start = i + 1 + usize::from(negated);
                    tokens.push(Token::Class {
                        negated,
                        ranges: class_ranges(&chars[start..j]),
                    });
                    i = j + 1;
                }
            }
            c => {
                tokens.push(Token::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

/// The members of a `[...]` class as inclusive ranges. `-` between two characters is a range
/// (Python hands the class body to the regex engine, so `[z-a]` is an error there; here an
/// inverted range simply matches nothing), and `-` at either end is a literal.
fn class_ranges(members: &[char]) -> Vec<(char, char)> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < members.len() {
        if i + 2 < members.len() && members[i + 1] == '-' {
            ranges.push((members[i], members[i + 2]));
            i += 3;
        } else {
            ranges.push((members[i], members[i]));
            i += 1;
        }
    }
    ranges
}

/// Python `fnmatch.fnmatchcase(name, pattern)`: the whole name must match. `*` spans any
/// characters (including newlines — Python translates with DOTALL), `?` is exactly one.
fn fnmatch_case(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let tokens = tokenize(pattern);
    // Classic two-pointer glob match with backtracking to the last `*`.
    let (mut n, mut t) = (0usize, 0usize);
    let (mut star, mut star_name) = (None::<usize>, 0usize);
    while n < name.len() {
        let matched = t < tokens.len()
            && match &tokens[t] {
                Token::AnyChar => true,
                Token::Literal(c) => *c == name[n],
                Token::Class { negated, ranges } => {
                    ranges
                        .iter()
                        .any(|(lo, hi)| *lo <= name[n] && name[n] <= *hi)
                        != *negated
                }
                Token::Star => false,
            };
        if matched {
            n += 1;
            t += 1;
        } else if t < tokens.len() && tokens[t] == Token::Star {
            star = Some(t);
            star_name = n;
            t += 1;
        } else if let Some(star_token) = star {
            t = star_token + 1;
            star_name += 1;
            n = star_name;
        } else {
            return false;
        }
    }
    while t < tokens.len() && tokens[t] == Token::Star {
        t += 1;
    }
    t == tokens.len()
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(obj) => !obj.is_empty(),
    }
}

/// Python `str(value)` for JSON-shaped values.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => {
                if f.is_nan() {
                    "nan".into()
                } else if f.is_infinite() {
                    if f > 0.0 { "inf" } else { "-inf" }.into()
                } else if f == f.trunc() && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
            _ => n.to_string(),
        },
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(obj) => format!(
            "{{{}}}",
            obj.iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => py_repr_str(s),
        _ => py_str(value),
    }
}

fn py_repr_str(s: &str) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env() -> Vec<(String, String)> {
        [
            ("HOME", "/home/u"),
            ("PATH", "/usr/bin"),
            ("OPENAI_API_KEY", "sk-x"),
            ("MY_TOKEN", "t"),
            ("lower_secret", "s"),
            ("EDITOR", "vim"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn keys(out: &[(String, String)]) -> Vec<&str> {
        out.iter().map(|(k, _)| k.as_str()).collect()
    }

    #[cfg(windows)]
    #[test]
    fn core_env_keeps_windows_variables_case_insensitively() {
        let env: Vec<(String, String)> = [
            ("Path", "C:\\Windows"),
            ("AppData", "C:\\Users\\u\\AppData\\Roaming"),
            ("SystemRoot", "C:\\Windows"),
            ("OPENAI_API_KEY", "sk-x"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let out = filter_env(env, Some(&json!({"inherit": "core"})));
        assert_eq!(keys(&out), ["Path", "AppData", "SystemRoot"]);
    }

    #[test]
    fn no_policy_or_empty_policy_keeps_everything_in_order() {
        assert_eq!(filter_env(env(), None), env());
        assert_eq!(filter_env(env(), Some(&json!({}))), env());
        assert_eq!(filter_env(env(), Some(&json!(null))), env());
        assert_eq!(filter_env(env(), Some(&json!("all"))), env());
    }

    #[test]
    fn inherit_modes() {
        let out = filter_env(env(), Some(&json!({"inherit": "none"})));
        assert!(out.is_empty());
        let out = filter_env(env(), Some(&json!({"inherit": "core"})));
        assert_eq!(keys(&out), ["HOME", "PATH"]);
        // Case-insensitive, and anything unrecognized inherits all.
        let out = filter_env(env(), Some(&json!({"inherit": "CORE"})));
        assert_eq!(keys(&out), ["HOME", "PATH"]);
        for inherit in [
            json!("all"),
            json!("bogus"),
            json!(null),
            json!(""),
            json!(3),
        ] {
            let out = filter_env(env(), Some(&json!({"inherit": inherit})));
            assert_eq!(out, env());
        }
        // Core matching is exact-case: a lowercase "home" is not HOME.
        let env = vec![("home".to_string(), "/x".to_string())];
        assert!(filter_env(env, Some(&json!({"inherit": "core"}))).is_empty());
    }

    #[test]
    fn default_excludes_only_when_ignore_is_literal_false() {
        let out = filter_env(env(), Some(&json!({"ignore_default_excludes": false})));
        assert_eq!(keys(&out), ["HOME", "PATH", "EDITOR"]);
        for ignore in [json!(true), json!(0), json!(null), json!("false")] {
            let out = filter_env(env(), Some(&json!({"ignore_default_excludes": ignore})));
            assert_eq!(out, env());
        }
    }

    #[test]
    fn exclude_patterns_are_case_insensitive_globs() {
        let out = filter_env(
            env(),
            Some(&json!({"exclude": ["editor", "home", 42, null]})),
        );
        assert_eq!(
            keys(&out),
            ["PATH", "OPENAI_API_KEY", "MY_TOKEN", "lower_secret"]
        );
        let out = filter_env(env(), Some(&json!({"exclude": ["*_KEY", "MY_*"]})));
        assert_eq!(keys(&out), ["HOME", "PATH", "lower_secret", "EDITOR"]);
        // Excludes apply on top of inherit=core.
        let out = filter_env(
            env(),
            Some(&json!({"inherit": "core", "exclude": ["PATH"]})),
        );
        assert_eq!(keys(&out), ["HOME"]);
    }

    #[test]
    fn include_only_keeps_matches_after_excludes() {
        let out = filter_env(env(), Some(&json!({"include_only": ["PATH", "*_KEY"]})));
        assert_eq!(keys(&out), ["PATH", "OPENAI_API_KEY"]);
        let out = filter_env(
            env(),
            Some(&json!({"exclude": ["*_KEY"], "include_only": ["PATH", "*_KEY"]})),
        );
        assert_eq!(keys(&out), ["PATH"]);
        // An empty include_only list filters nothing.
        assert_eq!(filter_env(env(), Some(&json!({"include_only": []}))), env());
    }

    #[test]
    fn set_overrides_in_place_appends_and_skips_null() {
        let out = filter_env(
            env(),
            Some(&json!({"inherit": "none",
                         "set": {"PATH": "/bin", "NEW": "1", "SKIP": null,
                                 "NUM": 42, "FLAG": true}})),
        );
        assert_eq!(
            out,
            vec![
                ("PATH".to_string(), "/bin".to_string()),
                ("NEW".to_string(), "1".to_string()),
                ("NUM".to_string(), "42".to_string()),
                ("FLAG".to_string(), "True".to_string()),
            ]
        );
        // Overriding keeps the original position; set can re-add an excluded variable.
        let out = filter_env(
            env(),
            Some(&json!({"exclude": ["EDITOR"], "set": {"EDITOR": "emacs", "HOME": "/root"}})),
        );
        assert_eq!(out[0], ("HOME".to_string(), "/root".to_string()));
        assert_eq!(
            out.last().unwrap(),
            &("EDITOR".to_string(), "emacs".to_string())
        );
    }

    #[test]
    fn fnmatch_wildcards_and_classes() {
        assert!(fnmatch_case("PATH", "*"));
        assert!(fnmatch_case("", "*"));
        assert!(fnmatch_case("ABC", "A*C"));
        assert!(!fnmatch_case("ABC", "A*D"));
        assert!(fnmatch_case("ABC", "A?C"));
        assert!(!fnmatch_case("AC", "A?C"));
        assert!(!fnmatch_case("ABBC", "A?C"));
        assert!(fnmatch_case("B", "[ABC]"));
        assert!(!fnmatch_case("D", "[ABC]"));
        assert!(fnmatch_case("D", "[!ABC]"));
        assert!(!fnmatch_case("B", "[!ABC]"));
        assert!(fnmatch_case("M", "[A-Z]"));
        assert!(!fnmatch_case("m", "[A-Z]")); // case handled by the caller's uppercasing
        assert!(fnmatch_case("-", "[-A]"));
        assert!(fnmatch_case("-", "[A-]"));
        assert!(fnmatch_case("]", "[]]"));
        assert!(fnmatch_case("B", "[!]A]"));
        assert!(!fnmatch_case("A", "[!]A]"));
        assert!(!fnmatch_case("]", "[!]A]"));
        // Unterminated class and backslash are literals; * backtracks.
        assert!(fnmatch_case("[A", "[A"));
        assert!(fnmatch_case("A\\B", "A\\B"));
        assert!(fnmatch_case("AAAB", "*AAB"));
        assert!(!fnmatch_case("AAAB", "*ABB"));
        assert!(fnmatch_case("KEY", "*KEY*"));
    }
}
