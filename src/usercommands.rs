//! usercommands.py port (Phase 2 data layer slice): slash commands that are messages: the
//! person's own (a Markdown file each), the skills by name, and two that come with Freehand
//! (/init, /review). Typed as `/name more words`, they send their text to the model, with the
//! words put in at `$ARGUMENTS` (or after it). They decide nothing for the model: they are what
//! the person would type, kept.
//!
//! Where they are looked for, a later one replacing an earlier one of the same name:
//!   ~/.freehand/commands/NAME.md                     the person's own
//!   <repository>/.freehand/commands/NAME.md          the project's, in a folder the person
//!                                                    trusts (as its skills)
//! A file may open with `---` lines holding `description: ...`, shown in the `/` menu.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use crate::{auth, session};

/// `re.compile(r"[a-z0-9][a-z0-9_-]{0,39}")` as a full match.
fn name_fullmatch(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 40
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// (name, description, body) for the commands that come with Freehand.
pub const BUILTIN: [(&str, &str, &str); 2] = [
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: \
         how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and \
         the conventions and rules that matter here. Keep it short and specific to this repository. If there \
         is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful \
         reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most \
         important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

pub fn command_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![auth::home().join("commands")];
    if project {
        let cwd = resolve(cwd);
        // dict.fromkeys([git_root(cwd) or cwd, cwd]): first occurrence wins, order kept.
        let mut bases: Vec<PathBuf> = Vec::new();
        for base in [session::git_root(&cwd).unwrap_or_else(|| cwd.clone()), cwd] {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
        for base in bases {
            dirs.push(base.join(".freehand").join("commands"));
        }
    }
    dirs
}

/// Each command: name (without the /), description, kind ("builtin", "file" or "skill") and, for
/// a file or a skill, its path. Names in *taken* (Freehand's own commands) are left out: those
/// keep their meaning.
pub fn available(cwd: &Path, project: bool, taken: &[&str]) -> Vec<Map<String, Value>> {
    let mut found: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (name, about, _) in BUILTIN {
        found.insert(name.to_string(), command(name, about, "builtin", ""));
    }
    for skill in session::skills(cwd, project) {
        let name = skill
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        if name_fullmatch(&name) {
            let description: String = skill
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            let path = skill
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            found.insert(
                name.clone(),
                command(
                    &name,
                    if description.is_empty() {
                        "a skill"
                    } else {
                        &description
                    },
                    "skill",
                    path,
                ),
            );
        }
    }
    for root in command_dirs(cwd, project) {
        let mut files: Vec<PathBuf> = Vec::new();
        if root.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    // sorted(root.glob("*.md")): the name ends in .md (pathlib's * also matches
                    // dotfiles); directories named *.md are listed too and fail to read below.
                    if path
                        .file_name()
                        .map(|n| n.to_string_lossy().ends_with(".md"))
                        .unwrap_or(false)
                    {
                        files.push(path);
                    }
                }
            }
        }
        files.sort();
        for f in files {
            let name = f
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !name_fullmatch(&name) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&f) else {
                continue;
            };
            let text: String = String::from_utf8_lossy(&bytes)
                .chars()
                .take(20000)
                .collect();
            let about = session::front_matter(&text)
                .get("description")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| first_line(&text));
            let description: String = about
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect();
            found.insert(
                name.clone(),
                command(&name, &description, "file", &f.to_string_lossy()),
            );
        }
    }
    let gone: HashSet<&str> = taken.iter().map(|t| t.trim_start_matches('/')).collect();
    // BTreeMap iteration is sorted by name, as sorted(..., key=name) is.
    found
        .into_values()
        .filter(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .map(|n| !gone.contains(n))
                .unwrap_or(true)
        })
        .collect()
}

fn command(name: &str, description: &str, kind: &str, path: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), Value::String(name.to_string()));
    m.insert("description".into(), Value::String(description.to_string()));
    m.insert("kind".into(), Value::String(kind.to_string()));
    m.insert("path".into(), Value::String(path.to_string()));
    m
}

/// The message a `/name words` stands for, or None when no such command is here. A message
/// that does not start with `/` stands for itself, with a note for each skill it names in
/// the middle (see [`expand_inline`]).
pub fn expand(cwd: &Path, text: &str, project: bool, taken: &[&str]) -> Option<String> {
    // Python's text.split(maxsplit=1): the first word, split on any whitespace run.
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let head_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let (head, rest) = trimmed.split_at(head_end);
    if !head.starts_with('/') {
        return Some(expand_inline(cwd, text, project, taken));
    }
    let name = head[1..].to_lowercase();
    let args = rest.trim();
    let commands = available(cwd, project, taken);
    let found = commands
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some(name.as_str()))?;
    let kind = found
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let path = found
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if kind == "skill" {
        // The leading skill's note first, then the words, then a note for each other skill
        // named among them; no `$ARGUMENTS` template.
        return Some(with_skills(
            args,
            &inline_names(text.trim()),
            &commands,
            &name,
        ));
    }
    let mut body = if kind == "builtin" {
        BUILTIN
            .iter()
            .find(|(n, _, _)| *n == name)
            .map(|(_, _, body)| body.to_string())?
    } else {
        let bytes = std::fs::read(&path).ok()?;
        without_front_matter(&String::from_utf8_lossy(&bytes))
    };
    if body.contains("$ARGUMENTS") {
        body = body.replace("$ARGUMENTS", args);
    } else if !args.is_empty() {
        body = format!("{}\n\n{args}", body.trim_end());
    }
    Some(body.trim().to_string())
}

/// Hide code from both completion and expansion, including unfinished examples while typing:
/// fenced blocks (backtick or tilde fences, the closing fence only the fence character)
/// become empty lines, and inline code between backtick runs — unclosed, across lines too —
/// is blanked, the backticks themselves kept.
pub fn prose(text: &str) -> String {
    if !text.contains('`') && !text.contains("~~~") {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut fence = String::new();
    let mut ticks = String::new();
    for line in text.split('\n') {
        if !fence.is_empty() {
            let marker = line.trim();
            let fence_char = fence.chars().next().unwrap();
            if marker.starts_with(&fence) && marker.chars().all(|c| c == fence_char) {
                fence.clear();
            }
            lines.push(String::new());
            continue;
        }
        // re.match(r"\s*(`{3,}|~{3,})", line)
        let opener = {
            let rest = line.trim_start();
            let first = rest.chars().next();
            let run = rest
                .chars()
                .take_while(|c| *c == '`' || *c == '~')
                .take_while(|c| Some(*c) == first)
                .count();
            if run >= 3 {
                rest[..run].to_string()
            } else {
                String::new()
            }
        };
        if !opener.is_empty() {
            fence = opener;
            ticks.clear();
            lines.push(String::new());
            continue;
        }
        // re.split(r"(`+)", line): text and backtick runs alternate, runs at odd indices.
        let mut out = String::new();
        let mut rest = line;
        let mut index = 0usize;
        loop {
            let run = rest.chars().take_while(|c| *c == '`').count();
            if index % 2 == 1 {
                // a backtick run: it closes an equal run, opens when none is open, and is
                // part of the code otherwise
                if ticks == rest[..run] {
                    ticks.clear();
                } else if ticks.is_empty() {
                    ticks = rest[..run].to_string();
                }
                out.push_str(&rest[..run]);
                rest = &rest[run..];
            } else {
                let end = rest.find('`').unwrap_or(rest.len());
                if ticks.is_empty() {
                    out.push_str(&rest[..end]);
                }
                rest = &rest[end..];
            }
            if rest.is_empty() {
                break;
            }
            index += 1;
        }
        lines.push(out);
    }
    lines.join("\n")
}

/// Python's `\s` for one character (what `(?<!\S)` looks back for).
fn py_is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

/// The skill names a message mentions: `(?<!\S)/([a-z0-9][a-z0-9_-]{0,39})(?![\w/.-])`,
/// case-insensitive, each once, code examples hidden by [`prose`]. A path (`/usr/bin`), a
/// word glued to a slash (`a/deploy`) and an unknown shape name nothing. Hand-scanned: the
/// lookahead can never be satisfied by backing the name off (every name character is itself
/// forbidden after the name), so the greedy name either stands or the slash names nothing.
pub fn inline_names(text: &str) -> Vec<String> {
    inline_scan(&prose(text))
}

/// [`inline_names`] over text [`prose`] has already hidden the code in.
pub(crate) fn inline_scan(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut names: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '/'
            && (i == 0 || py_is_space(chars[i - 1]))
            && chars.get(i + 1).is_some_and(|c| c.is_ascii_alphanumeric())
        {
            let mut end = i + 1;
            while end < chars.len()
                && end - (i + 1) < 40
                && (chars[end].is_ascii_alphanumeric() || chars[end] == '_' || chars[end] == '-')
            {
                end += 1;
            }
            let after_ok = chars.get(end).is_none_or(|c| {
                !(*c == '_' || *c == '/' || *c == '.' || *c == '-' || c.is_alphanumeric())
            });
            if after_ok {
                let name: String = chars[i + 1..end].iter().collect::<String>().to_lowercase();
                if !names.contains(&name) {
                    names.push(name);
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    names
}

/// *text* with a note for each named skill: the leading skill's note first and the words
/// after it, the others' notes after the whole text. A name that is no skill adds nothing.
fn with_skills(
    text: &str,
    names: &[String],
    commands: &[Map<String, Value>],
    leading: &str,
) -> String {
    let note = |name: &str| -> Option<String> {
        commands
            .iter()
            .find(|c| {
                c.get("kind").and_then(Value::as_str) == Some("skill")
                    && c.get("name").and_then(Value::as_str) == Some(name)
            })
            .map(|c| {
                format!(
                    "Use the `{name}` skill: read {} first and follow it.",
                    c.get("path").and_then(Value::as_str).unwrap_or_default()
                )
            })
    };
    let notes: Vec<String> = names
        .iter()
        .filter(|n| n.as_str() != leading)
        .filter_map(|n| note(n))
        .collect();
    let mut text = text.to_string();
    if !leading.is_empty() {
        if let Some(first) = note(leading) {
            text = format!("{first}\n\n{text}").trim_end().to_string();
        }
    }
    if notes.is_empty() {
        text
    } else {
        format!("{}\n\n{}", text.trim_end(), notes.join("\n"))
    }
}

/// A message with a note appended for each skill it names in the middle, or the message
/// itself when it names none. An ordinary message — no `/`, or every mention inside code or
/// a path — never reads the skill directories.
pub fn expand_inline(cwd: &Path, text: &str, project: bool, taken: &[&str]) -> String {
    expand_inline_from(text, || available(cwd, project, taken))
}

fn expand_inline_from(text: &str, load: impl FnOnce() -> Vec<Map<String, Value>>) -> String {
    let names = if text.contains('/') {
        inline_names(text)
    } else {
        Vec::new()
    };
    if names.is_empty() {
        text.to_string()
    } else {
        with_skills(text, &names, &load(), "")
    }
}

fn without_front_matter(text: &str) -> String {
    let lines = py_splitlines(text);
    if lines.first().map(|l| l.trim()) == Some("---") {
        for (i, line) in lines.iter().enumerate().skip(1) {
            if line.trim() == "---" {
                return lines[i + 1..].join("\n");
            }
        }
    }
    text.to_string()
}

fn first_line(text: &str) -> String {
    for line in py_splitlines(&without_front_matter(text)) {
        if !line.trim().is_empty() {
            return line.trim().trim_start_matches('#').trim().to_string();
        }
    }
    String::new()
}

/// Python `str.splitlines()`: splits on \n, \r, \r\n, \v, \f, \x1c-\x1e, \x85, \u2028, \u2029,
/// without a trailing empty piece for a final boundary.
fn py_splitlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => lines.push(std::mem::take(&mut current)),
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Python `Path.resolve()` (strict=False): absolute, symlinks of the existing part resolved,
/// "." and ".." folded lexically for the rest.
fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    // Resolve the longest existing ancestor, then fold the remaining components.
    let mut ancestor = absolute.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(resolved) = std::fs::canonicalize(ancestor) {
            let mut out = resolved;
            for part in rest.iter().rev() {
                if *part == ".." {
                    out.pop();
                } else if *part != "." {
                    out.push(part);
                }
            }
            return out;
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                ancestor = parent;
            }
            _ => {
                // Nothing exists (not even the root?): fold lexically.
                let mut out = PathBuf::new();
                for component in absolute.components() {
                    match component {
                        Component::ParentDir => {
                            out.pop();
                        }
                        Component::CurDir => {}
                        other => out.push(other.as_os_str()),
                    }
                }
                return out;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("fh-usercommands-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn name_pattern_matches_the_python_regex() {
        assert!(name_fullmatch("a"));
        assert!(name_fullmatch("fix-issue_2"));
        assert!(name_fullmatch(&"a".repeat(40)));
        assert!(!name_fullmatch(""));
        assert!(!name_fullmatch(&"a".repeat(41)));
        assert!(!name_fullmatch("-a"));
        assert!(!name_fullmatch("Fix"));
        assert!(!name_fullmatch("a b"));
        assert!(!name_fullmatch("a.b"));
    }

    #[test]
    fn builtin_commands_expand_without_any_files() {
        let _guard = crate::session::test_env_lock();
        let home = tempdir("builtin-home");
        std::env::set_var("FREEHAND_HOME", &home);
        let cwd = tempdir("builtin-cwd");
        let init = expand(&cwd, "/init", false, &[]).unwrap();
        assert!(init.starts_with("Look through this repository"));
        assert!(!init.contains("$ARGUMENTS"));
        let review = expand(&cwd, "  /review the parser  ", false, &[]).unwrap();
        assert!(review.contains("Do not change any file."));
        assert!(review.ends_with("the parser"));
        assert_eq!(expand(&cwd, "/nothing here", false, &[]), None);
        // No leading slash: the message stands for itself (inline skills aside).
        assert_eq!(expand(&cwd, "init", false, &[]).as_deref(), Some("init"));
        // Taken names keep their meaning: /review is not offered or expanded.
        let names: Vec<String> = available(&cwd, false, &["/review"])
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["init"]);
        assert_eq!(expand(&cwd, "/review", false, &["review"]), None);
        std::env::remove_var("FREEHAND_HOME");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn commands_come_from_files_skills_and_freehand() {
        // test_usercommands.py, minus the headless-runner half (ui.run_headless).
        let _guard = crate::session::test_env_lock();
        let home = tempdir("home");
        std::env::set_var("FREEHAND_HOME", &home);
        let mine = home.join("commands");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(
            mine.join("fix-issue.md"),
            "---\ndescription: fix a GitHub issue\n---\nFix issue $ARGUMENTS, with a test.",
        )
        .unwrap();
        std::fs::write(mine.join("Bad Name.md"), "ignored").unwrap();
        let project = tempdir("proj");
        let project_commands = project.join(".freehand").join("commands");
        std::fs::create_dir_all(&project_commands).unwrap();
        std::fs::write(
            project_commands.join("fix-issue.md"),
            "# The project's own\nFix it the project's way.",
        )
        .unwrap();
        let skill = project.join(".agents").join("skills").join("deploy");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: deploy\ndescription: ship it\n---\nsteps",
        )
        .unwrap();

        let names: BTreeMap<String, Map<String, Value>> = available(&project, true, &["/review"])
            .into_iter()
            .map(|c| (c["name"].as_str().unwrap().to_string(), c))
            .collect();
        let keys: Vec<&str> = names.keys().map(String::as_str).collect();
        assert_eq!(keys, ["deploy", "fix-issue", "init"]); // /review is taken; a bad name is not
        assert_eq!(names["fix-issue"]["description"], "The project's own"); // project's replaces person's
        assert_eq!(names["deploy"]["kind"], "skill");
        assert_eq!(
            expand(&project, "/fix-issue 42", true, &[]).as_deref(),
            Some("# The project's own\nFix it the project's way.\n\n42")
        );
        assert_eq!(
            expand(&project, "/fix-issue 42", false, &[]).as_deref(),
            Some("Fix issue 42, with a test.")
        );
        assert!(expand(&project, "/deploy staging", true, &[])
            .unwrap()
            .contains("deploy/SKILL.md first"));
        assert_eq!(expand(&project, "/deploy", false, &[]), None); // untrusted: skills stay out
        assert!(expand(&project, "/init", false, &[])
            .unwrap()
            .starts_with("Look through this repository"));
        assert!(expand(&project, "/review", false, &[])
            .unwrap()
            .contains("Do not change any file."));
        assert_eq!(expand(&project, "/nothing here", false, &[]), None);
        std::env::remove_var("FREEHAND_HOME");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    fn skill_home(tag: &str, names: &[&str]) -> PathBuf {
        let home = tempdir(tag);
        for name in names {
            let skill = home.join("skills").join(name);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: demo\n---\nSteps\n"),
            )
            .unwrap();
        }
        home
    }

    #[test]
    fn a_skill_named_in_the_middle_of_a_message_is_expanded() {
        let _guard = crate::session::test_env_lock();
        let home = skill_home("inline-home", &["deploy"]);
        std::env::set_var("FREEHAND_HOME", &home);
        let cwd = tempdir("inline-cwd");
        let out = expand(&cwd, "please /deploy staging", false, &[]).unwrap();
        assert!(out.starts_with("please /deploy staging"), "{out}");
        assert_eq!(out.matches("Use the `deploy` skill").count(), 1);
        assert!(out.contains("deploy/SKILL.md first and follow it."));
        // Unknown, glued to a word, and a path name nothing; the text stands as written.
        for text in [
            "see /nothing and a/deploy and /usr/bin",
            "show `run /deploy now`",
            "x\n```\n/deploy\n```",
        ] {
            assert_eq!(
                expand(&cwd, text, false, &[]).as_deref(),
                Some(text),
                "{text:?}"
            );
        }
        assert_eq!(
            inline_names("a /deploy /Deploy\n`b` /x-y"),
            ["deploy", "x-y"]
        );
        std::env::remove_var("FREEHAND_HOME");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn skill_combinations_and_code_examples() {
        let _guard = crate::session::test_env_lock();
        let home = skill_home("combo-home", &["audit", "deploy"]);
        std::env::set_var("FREEHAND_HOME", &home);
        let cwd = tempdir("combo-cwd");
        for text in [
            "/audit then /deploy and /audit",
            "/audit\n/deploy",
            "check /audit\n/deploy",
        ] {
            let out = expand(&cwd, text, false, &[]).unwrap();
            assert_eq!(
                out.matches("Use the `audit` skill").count(),
                1,
                "{text:?}: {out}"
            );
            assert_eq!(
                out.matches("Use the `deploy` skill").count(),
                1,
                "{text:?}: {out}"
            );
        }
        // Leading: its note first, the words after, the other skill's note last.
        let out = expand(&cwd, "/audit then /deploy", false, &[]).unwrap();
        assert!(out.starts_with("Use the `audit` skill"), "{out}");
        assert!(
            out.contains("\n\nthen /deploy\n\nUse the `deploy` skill"),
            "{out}"
        );
        // No $ARGUMENTS template for a skill, with or without words.
        let out = expand(&cwd, "/deploy staging", false, &[]).unwrap();
        assert!(!out.contains("$ARGUMENTS"), "{out}");
        assert!(out.ends_with("\n\nstaging"), "{out}");
        assert_eq!(
            expand(&cwd, "/deploy", false, &[])
                .unwrap()
                .matches('\n')
                .count(),
            0
        );
        // The first word splits on any whitespace, not only a space.
        assert!(expand(&cwd, "/deploy\tstaging", false, &[])
            .unwrap()
            .ends_with("\n\nstaging"));
        assert_eq!(
            inline_names("see /deploy. and /usr/bin"),
            Vec::<String>::new()
        );
        assert_eq!(
            inline_names(&format!("/{}", "a".repeat(40))),
            ["a".repeat(40)]
        );
        assert_eq!(
            inline_names(&format!("/{}", "a".repeat(41))),
            Vec::<String>::new()
        );
        for text in [
            "show `run /deploy now`",
            "``code ` /deploy ` ``",
            "example\n~~~~\n```\n /deploy\n~~~~",
            "unclosed `code\n/deploy still code",
            "example\n```sh\n/deploy",
        ] {
            assert_eq!(inline_names(text), Vec::<String>::new(), "{text:?}");
        }
        std::env::remove_var("FREEHAND_HOME");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn no_command_lookup_for_ordinary_messages() {
        // The loader panics if called: no `/`, only a path, or only code never reads the
        // skill directories.
        for text in ["hello", "see /usr/bin", "`run /deploy now`", "a/deploy"] {
            assert_eq!(
                expand_inline_from(text, || panic!("ordinary messages read no directories")),
                text
            );
        }
    }

    #[test]
    fn front_matter_and_first_line() {
        assert_eq!(
            without_front_matter("---\ndescription: x\n---\nbody"),
            "body"
        );
        assert_eq!(without_front_matter("---\nno close"), "---\nno close");
        assert_eq!(without_front_matter("plain"), "plain");
        assert_eq!(first_line("\n\n## Heading here\nrest"), "Heading here");
        assert_eq!(first_line("---\ndescription: x\n---\n# Title"), "Title");
        assert_eq!(first_line(""), "");
    }
}
