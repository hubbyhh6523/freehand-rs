//! What the person types: slash-command and @file completion, image paths in a message, and `!command`.
//!
//! Parity port of `src/freehand/inputs.py` (microsoft/FreeHand main a5e3ebe). prompt_toolkit has
//! no Rust counterpart here, so its two base classes become plain structs with the same logic:
//! [`ProjectHistory`] keeps FileHistory's on-disk format (the comment line naming the folder an
//! entry was sent from), and [`InputCompleter::get_completions`] takes the text before the cursor
//! and returns [`Completion`]s with prompt_toolkit's `start_position`/`display` meaning. The
//! Phase 4 TUI adapts both to whatever it renders with. The `IMAGE_RE` and `GENERATED` regexes
//! are hand-written scanners with the same matching rules; no regex crate is in the dependency
//! set. Wording and error text are unchanged.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::agent::truncate_middle;
use crate::attachments;
use crate::session::GIT;

pub const SKIP_DIRS: [&str; 12] = [
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    "build",
    ".tox",
    ".next",
    "target",
];
pub const MAX_FILES: usize = 20000;

// Written by tools, never by a person: left out of @ suggestions even where nothing ignores them
// (no .gitignore). Python: re.compile(r"(^|/)(__pycache__|\.pytest_cache|\.mypy_cache|
// \.ruff_cache|node_modules)/|\.py[co]$|\.DS_Store$")
fn is_generated(path: &str) -> bool {
    if path.ends_with(".pyc") || path.ends_with(".pyo") || path.ends_with(".DS_Store") {
        return true;
    }
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        // The regex needs a slash after the name, so only a directory component counts.
        if components.peek().is_some()
            && matches!(
                component,
                "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | "node_modules"
            )
        {
            return true;
        }
    }
    false
}

/// Python `str.isspace` / regex `\s`: Unicode whitespace plus the \x1c-\x1f separators that
/// Rust's `char::is_whitespace` (Pattern_White_Space) leaves out.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `Path(raw).expanduser()` for the common `~` / `~/...` forms (`~user` is left as-is and will
/// not be a file), as in providers.rs.
fn expand_user(raw: &str) -> PathBuf {
    let rest = if raw == "~" {
        Some("")
    } else if let Some(rest) = raw.strip_prefix("~/") {
        Some(rest)
    } else if cfg!(windows) {
        raw.strip_prefix("~\\")
    } else {
        None
    };
    if let Some(rest) = rest {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let mut path = PathBuf::from(home);
            if !rest.is_empty() {
                path.push(rest);
            }
            return path;
        }
    }
    PathBuf::from(raw)
}

/// The file *raw* names, relative to *cwd* unless absolute; a typed or copied screenshot name
/// with a plain space before AM/PM also finds the file macOS wrote with a narrow no-break space
/// there, and the other way round.
pub fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = expand_user(raw);
    let path = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    if path.is_file() {
        return Some(path);
    }
    // re.sub(a + r"(?=[AP]M\.\w+$)", b, str(path)) for (a, b) in ((" ", "\u202f"), ("\u202f", " "))
    let text = path.to_string_lossy();
    for (a, b) in [(' ', '\u{202f}'), ('\u{202f}', ' ')] {
        if let Some(other) = am_pm_swap(&text, a, b) {
            let other = PathBuf::from(other);
            if other != path && other.is_file() {
                return Some(other);
            }
        }
    }
    None
}

fn am_pm_swap(text: &str, from: char, to: char) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len() {
        if chars[i] != from || i + 4 >= chars.len() {
            continue;
        }
        let tail = &chars[i + 1..];
        if (tail[0] == 'A' || tail[0] == 'P')
            && tail[1] == 'M'
            && tail[2] == '.'
            && tail[3..].iter().all(|c| c.is_alphanumeric() || *c == '_')
        {
            let mut swapped = chars.clone();
            swapped[i] = to;
            return Some(swapped.into_iter().collect());
        }
    }
    None
}

/// `PureWindowsPath(raw).is_absolute()`: a drive with a root (`C:\...`, `C:/...`) or a UNC path
/// with server and share (`\\server\share\...`, `//server/share/...`). A rooted `\...` or a
/// drive-relative `C:...` is not absolute, and neither is a POSIX `/...`.
fn is_windows_absolute(raw: &str) -> bool {
    let chars: Vec<char> = raw.chars().collect();
    let sep = |c: char| c == '\\' || c == '/';
    if chars.len() >= 3 && chars[0].is_ascii_alphabetic() && chars[1] == ':' && sep(chars[2]) {
        return true;
    }
    if chars.len() >= 2 && sep(chars[0]) && sep(chars[1]) {
        // Server and share are the first two components; extra separators collapse.
        let components: Vec<&str> = raw.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
        return components.len() >= 2;
    }
    false
}

/// Try the literal filename first: backslashes may be part of a POSIX name or a Windows path
/// separator.
fn image_file(raw: &str, cwd: &Path, shell_escaped: bool) -> Option<PathBuf> {
    if let Some(path) = existing(raw, cwd) {
        return Some(path);
    }
    if is_windows_absolute(raw) {
        // Terminal can paste Windows paths into WSL unchanged; wslpath knows the actual drive
        // and UNC mounts.
        #[cfg(target_os = "linux")]
        {
            let mut command = Command::new("wslpath");
            command.args(["-a", "-u", raw]);
            let (code, out) = run_capture(&mut command, Duration::from_secs(2))?;
            let translated = String::from_utf8_lossy(&out);
            let translated = translated.trim_end_matches(['\r', '\n']);
            if code == 0 && Path::new(translated).is_absolute() {
                return existing(translated, cwd);
            }
            return None;
        }
        #[cfg(not(target_os = "linux"))]
        return None;
    }
    if shell_escaped {
        // re.sub(r"\\(.)", r"\1", raw): a backslash before any character but a newline.
        let mut unescaped = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.peek() {
                    Some(next) if *next != '\n' => {
                        unescaped.push(*next);
                        chars.next();
                    }
                    _ => unescaped.push(c),
                }
            } else {
                unescaped.push(c);
            }
        }
        if unescaped != raw {
            return existing(&unescaped, cwd);
        }
    }
    None
}

/// Run a command capturing stdout, killing it after *timeout*. `None` when it could not be
/// started or timed out (Python's `OSError`/`subprocess.TimeoutExpired`); a nonzero exit still
/// returns its output, as `subprocess.run` without `check` does. Stderr goes to null instead of
/// a pipe nobody reads, so a chatty child cannot block on it.
fn run_capture(command: &mut Command, timeout: Duration) -> Option<(i32, Vec<u8>)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break exit_code(&status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = reader.join();
                return None;
            }
        }
    };
    Some((code, reader.join().unwrap_or_default()))
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        // Python's returncode is the negative signal number.
        status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(0))
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if candidate
                    .metadata()
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    return Some(candidate);
                }
            }
            #[cfg(not(unix))]
            return Some(candidate);
        }
    }
    None
}

/// The project's files for @ completion: `git ls-files` (tracked and untracked, not ignored) in
/// a repository, otherwise a walk that skips hidden and dependency directories. Refreshed at
/// most every 15 seconds.
pub struct FileIndex {
    pub root: PathBuf,
    pub files: Vec<String>,
    pub dirs: Vec<String>,
    /// When the last scan ran; `None` (Python's `loaded = 0.0`) forces the first scan.
    pub loaded: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: PathBuf) -> Self {
        FileIndex {
            root,
            files: Vec::new(),
            dirs: Vec::new(),
            loaded: None,
        }
    }

    pub fn list(&mut self) -> &[String] {
        let stale = self
            .loaded
            .map(|loaded| loaded.elapsed() > Duration::from_secs(15))
            .unwrap_or(true);
        if stale {
            self.files = self.scan();
            self.loaded = Some(Instant::now());
            // the folders the files are in, as "src/" ("look at @src/" is asked as often as
            // about one file)
            let mut dirs: Vec<String> = Vec::new();
            for file in &self.files {
                let parts: Vec<&str> = file.split('/').collect();
                for i in 1..parts.len() {
                    dirs.push(format!("{}/", parts[..i].join("/")));
                }
            }
            dirs.sort();
            dirs.dedup();
            self.dirs = dirs;
        }
        &self.files
    }

    fn scan(&self) -> Vec<String> {
        // NUL delimiters preserve names that Git otherwise quotes, including tabs, quotes and
        // backslashes.
        let mut command = Command::new(GIT[0]);
        command
            .args(&GIT[1..])
            .args(["ls-files", "-z", "-co", "--exclude-standard"])
            .current_dir(&self.root);
        if let Some((0, out)) = run_capture(&mut command, Duration::from_secs(5)) {
            return String::from_utf8_lossy(&out)
                .split('\0')
                .filter(|f| !f.is_empty() && !is_generated(f))
                .take(MAX_FILES)
                .map(str::to_string)
                .collect();
        }
        let mut found = Vec::new();
        self.walk("", &mut found);
        found.truncate(MAX_FILES);
        found
    }

    /// The `os.walk` fallback: a directory's files first, then its subdirectories, skipping
    /// hidden and dependency directories. Symlinked directories are not descended into, as
    /// `os.walk` does not follow them.
    fn walk(&self, rel: &str, found: &mut Vec<String>) {
        let dir = if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let is_symlink = crate::osutil::is_link(&entry.path());
            if entry.path().is_dir() {
                if !is_symlink && !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    subdirs.push(path);
                }
            } else if !is_generated(&path) {
                found.push(path);
            }
        }
        if found.len() >= MAX_FILES {
            return;
        }
        for subdir in subdirs {
            self.walk(&subdir, found);
            if found.len() >= MAX_FILES {
                return;
            }
        }
    }

    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        let q = query.to_lowercase();
        fn rank(q: &str, path: &str) -> Option<usize> {
            let p = path.to_lowercase();
            let base = p.rsplit('/').next().unwrap_or(&p);
            if p.starts_with(q) {
                Some(0)
            } else if base.starts_with(q) {
                Some(1)
            } else if base.contains(q) {
                Some(2)
            } else if p.contains(q) {
                Some(3)
            } else {
                // the letters in order: a loose fuzzy match
                let mut rest = p.chars();
                if q.chars().all(|ch| rest.any(|c| c == ch)) {
                    Some(4)
                } else {
                    None
                }
            }
        }
        self.list();
        let mut scored: Vec<(usize, usize, String)> = self
            .files
            .iter()
            .chain(self.dirs.iter())
            .filter_map(|p| {
                rank(&q, p.trim_end_matches('/')).map(|r| (r, p.chars().count(), p.clone()))
            })
            .collect();
        scored.sort();
        scored.truncate(limit);
        scored.into_iter().map(|(_, _, p)| p).collect()
    }
}

/// What was sent, from every folder, in one file (FileHistory's format, each entry's comment
/// line naming the folder it was sent from): ↑ and Ctrl-R go through this folder's messages
/// first, newest first, then the rest.
pub struct ProjectHistory {
    pub filename: PathBuf,
    pub cwd: String,
}

impl ProjectHistory {
    pub fn new(filename: PathBuf, cwd: &Path) -> Self {
        ProjectHistory {
            filename,
            cwd: cwd.to_string_lossy().into_owned(),
        }
    }

    /// Newest first: this folder's entries (themselves newest first), then the rest.
    pub fn load_history_strings(&self) -> Vec<String> {
        let mut here: Vec<String> = Vec::new();
        let mut elsewhere: Vec<String> = Vec::new();
        let mut lines: Vec<String> = Vec::new();
        let mut where_ = String::new();
        // Python reads the file as binary lines decoded with errors="replace"; a file that
        // cannot be read yields no history here rather than raising into the prompt.
        if let Ok(raw) = std::fs::read(&self.filename) {
            let text = String::from_utf8_lossy(&raw);
            for line in text.split_inclusive('\n') {
                if let Some(rest) = line.strip_prefix('+') {
                    lines.push(rest.to_string());
                    continue;
                }
                add_entry(&mut lines, &where_, &self.cwd, &mut here, &mut elsewhere);
                if let Some(comment) = line.strip_prefix("# ") {
                    where_ = comment
                        .split_once(" · ")
                        .map(|(_, folder)| folder.trim().to_string())
                        .unwrap_or_default();
                }
            }
            add_entry(&mut lines, &where_, &self.cwd, &mut here, &mut elsewhere);
        }
        here.reverse();
        elsewhere.reverse();
        here.extend(elsewhere);
        here
    }

    pub fn store_string(&self, string: &str) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.filename)?;
        // f"\n# {datetime.datetime.now()} · {self.cwd}\n"
        write!(file, "\n# {} · {}\n", local_now_string(), self.cwd)?;
        for line in string.split('\n') {
            writeln!(file, "+{line}")?;
        }
        Ok(())
    }
}

fn add_entry(
    lines: &mut Vec<String>,
    where_: &str,
    cwd: &str,
    here: &mut Vec<String>,
    elsewhere: &mut Vec<String>,
) {
    if lines.is_empty() {
        return;
    }
    // "".join(lines)[:-1]: the trailing newline goes, or the last character of a final line
    // that has none.
    let mut entry = lines.concat();
    entry.pop();
    if where_ == cwd {
        here.push(entry);
    } else {
        elsewhere.push(entry);
    }
    lines.clear();
}

/// `str(datetime.datetime.now())`: local time, microseconds only when nonzero.
fn local_now_string() -> String {
    let now = std::time::SystemTime::now();
    let (secs, micros) = match now.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_micros()),
        Err(e) => {
            let d = e.duration();
            (-(d.as_secs() as i64), d.subsec_micros())
        }
    };
    let (year, month, day, hour, minute, second) = local_civil(secs);
    let mut out = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
    if micros != 0 {
        out.push_str(&format!(".{micros:06}"));
    }
    out
}

#[cfg(unix)]
fn local_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    // SAFETY: localtime_r writes into the caller-provided tm; tzset is implicit.
    unsafe {
        let t: i64 = secs;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t as *const i64 as *const _, &mut tm).is_null() {
            return (
                i64::from(tm.tm_year) + 1900,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
                tm.tm_sec as u32,
            );
        }
    }
    utc_civil(secs)
}

#[cfg(not(unix))]
fn local_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    utc_civil(secs)
}

fn utc_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if month <= 2 { y + 1 } else { y },
        month,
        day,
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    )
}

/// One completion candidate, with prompt_toolkit's `Completion` meaning: inserting `text`
/// replaces the `start_position` characters before the cursor (a negative count), and
/// `display` is what the menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub text: String,
    pub start_position: isize,
    pub display: String,
}

pub struct InputCompleter {
    pub commands: Vec<String>,
    pub files: FileIndex,
}

impl InputCompleter {
    pub fn new(commands: Vec<String>, files: FileIndex) -> Self {
        let mut commands = commands;
        commands.sort();
        InputCompleter { commands, files }
    }

    pub fn get_completions(&mut self, text_before_cursor: &str) -> Vec<Completion> {
        let text = text_before_cursor;
        if text.starts_with('/') && !text.contains(' ') {
            return self
                .commands
                .iter()
                .filter(|cmd| cmd.starts_with(text))
                .map(|cmd| Completion {
                    text: cmd.clone(),
                    start_position: -(text.chars().count() as isize),
                    display: cmd.clone(),
                })
                .collect();
        }
        let word = if !text.is_empty() && !text.chars().last().is_some_and(is_py_space) {
            text.rsplit(is_py_space).next().unwrap_or("")
        } else {
            ""
        };
        if let Some(query) = word.strip_prefix('@') {
            return self
                .files
                .matches(query, 30)
                .into_iter()
                .map(|path| Completion {
                    text: format!("@{path}"),
                    start_position: -(word.chars().count() as isize),
                    display: path,
                })
                .collect();
        }
        Vec::new()
    }
}

// IMAGE_RE, hand-written. Unquoted, a path runs to the first space a shell would split it at.
// No-break spaces are not such a space: macOS names screenshots "Screenshot 2026-11-03 at
// 11.27.37\u202fAM.png", and a terminal escapes the plain spaces of a dragged-in file but not
// that one.
//   '([^']+?\.(?:png|jpe?g|gif|webp))'|"([^"]+?\.(?:png|jpe?g|gif|webp))"|
//   ((?:[^\s'"\\]|[\u00a0\u202f]|\\.)+\.(?:png|jpe?g|gif|webp))(?=$|[\s,.;:)!?])   (case-insensitive)
struct ImageMatch {
    raw: String,
    quoted: bool,
}

/// The extension at `chars[pos..]`, as its length, when it is png/jpg/jpeg/gif/webp in any case.
fn image_ext_len(chars: &[char], pos: usize) -> Option<usize> {
    let lower: String = chars[pos..]
        .iter()
        .take(4)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    for ext in ["jpeg", "webp", "png", "jpg", "gif"] {
        if lower.starts_with(ext) {
            return Some(ext.len());
        }
    }
    None
}

fn scan_images(text: &str) -> Vec<ImageMatch> {
    // Most messages name no image: skip the Vec<char> copy unless an extension appears.
    let bytes = text.as_bytes();
    let has_ext = bytes.windows(4).any(|w| {
        w[0] == b'.'
            && [b"png", b"jpg", b"gif"]
                .iter()
                .any(|ext| w[1..].eq_ignore_ascii_case(ext.as_slice()))
    }) || bytes.windows(5).any(|w| {
        w[0] == b'.'
            && [b"jpeg", b"webp"]
                .iter()
                .any(|ext| w[1..].eq_ignore_ascii_case(ext.as_slice()))
    });
    if !has_ext {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut matches = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match image_match_at(&chars, i) {
            Some((end, raw, quoted)) => {
                matches.push(ImageMatch { raw, quoted });
                i = end;
            }
            None => i += 1,
        }
    }
    matches
}

/// One regex match attempt anchored at `start`, alternatives in the pattern's order.
fn image_match_at(chars: &[char], start: usize) -> Option<(usize, String, bool)> {
    let first = chars[start];
    if first == '\'' || first == '"' {
        // [^']+? cannot cross the closing quote, so the first one is the only candidate; the
        // content must end in .ext with at least one character before that dot.
        let close = (start + 1..chars.len()).find(|&j| chars[j] == first)?;
        let content = &chars[start + 1..close];
        for ext_len in [4usize, 3] {
            if content.len() > ext_len + 1
                && content[content.len() - ext_len - 1] == '.'
                && image_ext_len(content, content.len() - ext_len) == Some(ext_len)
            {
                return Some((close + 1, content.iter().collect(), true));
            }
        }
        return None;
    }
    // The unquoted token: units of one ordinary character (not whitespace, a quote, or a
    // backslash, but no-break spaces count as ordinary) or a backslash escape pair. The regex
    // is greedy, so the longest token that still leaves .ext and a lookahead boundary wins.
    let mut boundaries = Vec::new();
    let mut pos = start;
    while pos < chars.len() {
        let c = chars[pos];
        if c == '\\' {
            if pos + 1 < chars.len() && chars[pos + 1] != '\n' {
                pos += 2;
                boundaries.push(pos);
            } else {
                break;
            }
        } else if c == '\u{a0}' || c == '\u{202f}' || (!is_py_space(c) && c != '\'' && c != '"') {
            pos += 1;
            boundaries.push(pos);
        } else {
            break;
        }
    }
    for &end in boundaries.iter().rev() {
        if end >= chars.len() || chars[end] != '.' {
            continue;
        }
        if let Some(ext_len) = image_ext_len(chars, end + 1) {
            let after = end + 1 + ext_len;
            if after == chars.len() || is_py_space(chars[after]) || ",.;:)!?".contains(chars[after])
            {
                return Some((after, chars[start..after].iter().collect(), false));
            }
        }
    }
    None
}

/// Return the prepared bytes, so sending never reopens the unoptimized file.
///
/// Python defaults: `max_bytes = attachments.OUTPUT_MAX`, `remaining = attachments.IMAGES_MAX`.
pub fn find_images(
    text: &str,
    cwd: &Path,
    max_bytes: usize,
    remaining: usize,
) -> (Vec<(PathBuf, Vec<u8>)>, Vec<String>) {
    let mut images: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for found in scan_images(text) {
        let Some(path) = image_file(&found.raw, cwd, !found.quoted) else {
            continue;
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        if images.len() >= remaining {
            problems.push(format!(
                "Only {} images can be attached per message.",
                attachments::IMAGES_MAX
            ));
            break;
        }
        let prepared = attachments::read(&path)
            .map_err(|exc| exc.to_string())
            .and_then(|data| attachments::prepare(&data, max_bytes));
        match prepared {
            Ok(data) => images.push((path, data)),
            Err(exc) => problems.push(format!("{} was not attached ({exc})", path.display())),
        }
    }
    (images, problems)
}

/// The image on the clipboard as PNG bytes, or None. macOS reads it with osascript (PNG, or TIFF
/// converted with sips); Linux with wl-paste on Wayland or xclip on X11; Windows with PowerShell.
#[cfg(target_os = "macos")]
pub fn clipboard_image() -> Option<Vec<u8>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let tmp = std::env::temp_dir().join(format!(
        "freehand-clipboard-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&tmp).ok()?;
    let result = clipboard_image_macos(&tmp);
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

#[cfg(target_os = "macos")]
fn clipboard_image_macos(tmp: &Path) -> Option<Vec<u8>> {
    for (class, name) in [("PNGf", "clip.png"), ("TIFF", "clip.tiff")] {
        let mut path = tmp.join(name);
        let script = format!(
            "set f to (open for access POSIX file \"{}\" with write permission)\n\
             try\nwrite (the clipboard as «class {class}») to f\nend try\nclose access f",
            path.display()
        );
        let mut command = Command::new("osascript");
        command.args(["-e", &script]);
        run_capture(&mut command, Duration::from_secs(5))?;
        if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 0 {
            if class == "TIFF" {
                let png = tmp.join("clip.png");
                let mut command = Command::new("sips");
                command
                    .args(["-s", "format", "png"])
                    .arg(&path)
                    .arg("--out")
                    .arg(&png);
                run_capture(&mut command, Duration::from_secs(10))?;
                path = png;
            }
            let data = std::fs::read(&path).ok()?;
            return if data.is_empty() { None } else { Some(data) };
        }
    }
    None
}

#[cfg(windows)]
pub fn clipboard_image() -> Option<Vec<u8>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let tmp = std::env::temp_dir().join(format!(
        "freehand-clipboard-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&tmp).ok()?;
    let path = tmp.join("clip.png");
    // The path goes in by the environment: no quoting of a profile folder's name inside the script.
    let script = "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
                  $image = [System.Windows.Forms.Clipboard]::GetImage(); \
                  if ($image) { $image.Save($env:FREEHAND_CLIP_PNG, \
                  [System.Drawing.Imaging.ImageFormat]::Png) }";
    let mut command = Command::new("powershell");
    command
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .env("FREEHAND_CLIP_PNG", &path);
    crate::osutil::no_window(&mut command);
    let result = run_capture(&mut command, Duration::from_secs(15))
        .and_then(|_| std::fs::read(&path).ok())
        .filter(|data| !data.is_empty());
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn clipboard_image() -> Option<Vec<u8>> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        && which("wl-paste").is_some()
    {
        let mut command = Command::new("wl-paste");
        command.arg("--list-types");
        let (_, types) = run_capture(&mut command, Duration::from_secs(5))?;
        if String::from_utf8_lossy(&types)
            .split_whitespace()
            .any(|t| t == "image/png")
        {
            let mut command = Command::new("wl-paste");
            command.args(["--type", "image/png"]);
            let (_, data) = run_capture(&mut command, Duration::from_secs(5))?;
            return if data.is_empty() { None } else { Some(data) };
        }
    }
    if which("xclip").is_some() {
        let mut command = Command::new("xclip");
        command.args(["-selection", "clipboard", "-t", "TARGETS", "-o"]);
        let (_, targets) = run_capture(&mut command, Duration::from_secs(5))?;
        if String::from_utf8_lossy(&targets)
            .split_whitespace()
            .any(|t| t == "image/png")
        {
            let mut command = Command::new("xclip");
            command.args(["-selection", "clipboard", "-t", "image/png", "-o"]);
            let (_, data) = run_capture(&mut command, Duration::from_secs(5))?;
            return if data.is_empty() { None } else { Some(data) };
        }
    }
    None
}

/// The image file that *text* names, when the whole text is one path (a file dragged into the
/// terminal).
pub fn image_path(text: &str, cwd: &Path) -> Option<PathBuf> {
    let mut raw = text.trim_matches(is_py_space);
    let quoted = raw.chars().count() > 1
        && raw.chars().next() == raw.chars().last()
        && matches!(raw.chars().next(), Some('\'' | '"'));
    if quoted {
        raw = &raw[1..raw.len() - 1];
    }
    if raw.contains('\n') {
        return None;
    }
    // re.search(r"\.(png|jpe?g|gif|webp)$", raw, re.I)
    let chars: Vec<char> = raw.chars().collect();
    let has_ext = [4usize, 3].iter().any(|&ext_len| {
        chars.len() > ext_len
            && chars[chars.len() - ext_len - 1] == '.'
            && image_ext_len(&chars, chars.len() - ext_len) == Some(ext_len)
    });
    if !has_ext {
        return None;
    }
    image_file(raw, cwd, !quoted)
}

/// The output chunks of a running `!command`, shared so the screen can show them live while
/// [`run_shell`] appends. Python passes a plain `list[bytes]` shared between threads.
pub type ShellOutput = Arc<Mutex<Vec<Vec<u8>>>>;

/// A handle to a running `!command`, given to [`run_shell`]'s `started` callback so that it can
/// be stopped with [`stop_shell`] (the page's Esc). It runs in a group of its own, so stopping
/// it stops what it started too. Python passes the `subprocess.Popen` itself; the child lives
/// behind the handle because [`run_shell`] and [`stop_shell`] may wait on it from two threads.
#[derive(Clone)]
pub struct ShellProcess {
    pid: u32,
    child: Arc<Mutex<Option<Child>>>,
    code: Arc<Mutex<Option<i32>>>,
    stopped_by_person: Arc<std::sync::atomic::AtomicBool>,
}

impl ShellProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn try_code(&self) -> Option<i32> {
        if let Some(code) = *self.code.lock().unwrap() {
            return Some(code);
        }
        let mut child = self.child.lock().unwrap();
        match child.as_mut().map(|c| c.try_wait()) {
            Some(Ok(Some(status))) => {
                let code = exit_code(&status);
                *child = None;
                *self.code.lock().unwrap() = Some(code);
                Some(code)
            }
            _ => None,
        }
    }

    fn wait_code(&self) -> i32 {
        if let Some(code) = *self.code.lock().unwrap() {
            return code;
        }
        let mut child = self.child.lock().unwrap();
        if let Some(mut child) = child.take() {
            let code = child.wait().map(|s| exit_code(&s)).unwrap_or(-1);
            *self.code.lock().unwrap() = Some(code);
            code
        } else {
            // stop_shell already reaped it.
            self.code.lock().unwrap().unwrap_or(-1)
        }
    }
}

/// Run the person's own `!command` in their shell environment. Returns (exit code, output,
/// middle-truncated). *started* is given the process, so that it can be stopped (the page's
/// Esc); it runs in a group of its own, so stopping it stops what it started too. *output* gets
/// the output as it comes, for the screen to show it live.
///
/// Python's default `max_chars` is 40000. A spawn failure is the `OSError` Python raises.
pub fn run_shell(
    command: &str,
    cwd: &Path,
    max_chars: usize,
    started: Option<&dyn Fn(ShellProcess)>,
    output: Option<ShellOutput>,
) -> io::Result<(i32, String)> {
    let chunks: ShellOutput = output.unwrap_or_default();
    let mut cmd = Command::new("bash");
    cmd.args(["-lc", command])
        .current_dir(cwd)
        .stdin(Stdio::null());
    crate::osutil::no_window(&mut cmd);

    #[cfg(unix)]
    let (child, mut reader, stderr_thread) = {
        use std::os::unix::io::FromRawFd;
        use std::os::unix::process::CommandExt;
        // One pipe for both streams, as stderr=subprocess.STDOUT: the merged order is the
        // order the command wrote in.
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: both fds came from pipe() and are owned by these Files from here on.
        let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        cmd.stdout(write_end.try_clone()?).stderr(write_end);
        // start_new_session: the command gets its own process group, killed as a group.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(cmd); // closes the parent's copy of the write end, so EOF means the command is done
        (child, read_end, None::<std::thread::JoinHandle<()>>)
    };
    #[cfg(not(unix))]
    let (child, mut reader, stderr_thread) = {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        drop(cmd);
        let reader = child.stdout.take().expect("stdout was piped");
        let mut stderr = child.stderr.take().expect("stderr was piped");
        let chunks = Arc::clone(&chunks);
        let thread = std::thread::spawn(move || {
            let mut buffer = [0u8; 65536];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => chunks.lock().unwrap().push(buffer[..n].to_vec()),
                }
            }
        });
        (child, reader, Some(thread))
    };

    let proc = ShellProcess {
        pid: child.id(),
        child: Arc::new(Mutex::new(Some(child))),
        code: Arc::new(Mutex::new(None)),
        stopped_by_person: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    if let Some(started) = started {
        started(proc.clone());
    }
    let mut buffer = [0u8; 65536];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => chunks.lock().unwrap().push(buffer[..n].to_vec()),
            Err(exc) => {
                // Ctrl-C in the terminal: the command goes with it (Python re-raises).
                stop_shell(&proc);
                if let Some(thread) = stderr_thread {
                    let _ = thread.join();
                }
                return Err(exc);
            }
        }
    }
    if let Some(thread) = stderr_thread {
        let _ = thread.join();
    }
    let code = proc.wait_code();
    let text = String::from_utf8_lossy(&chunks.lock().unwrap().concat()).into_owned();
    Ok((code, truncate_middle(&text, max_chars as i64, None)))
}

/// The end of what a running command has written, as text, for its live tail: a line a progress
/// bar redraws with carriage returns as it now stands.
///
/// Python's default `limit` is 200_000 (bytes). A limit of 0 keeps everything, as Python's
/// `[-0:]` slice does.
pub fn shown_so_far(chunks: &[Vec<u8>], limit: usize) -> String {
    let tail = &chunks[chunks.len().saturating_sub(200)..];
    let joined = tail.concat();
    let bytes = if limit == 0 || joined.len() <= limit {
        &joined[..]
    } else {
        &joined[joined.len() - limit..]
    };
    let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    text.split('\n')
        .map(|line| {
            let line = line.trim_end_matches('\r');
            line.rsplit('\r').next().unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn stop_shell(proc: &ShellProcess) {
    if proc.try_code().is_some() {
        return;
    }
    // Windows ends it with exit code 1, which says nothing: see stopped().
    proc.stopped_by_person
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // SIGTERM the group (taskkill /T /F on Windows); proc.wait(2)
    crate::osutil::kill_tree_pid(proc.pid, true);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if proc.try_code().is_some() {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // TimeoutExpired: SIGKILL the group, then wait either way.
    crate::osutil::kill_tree_pid(proc.pid, false);
    if let Ok(mut child) = proc.child.try_lock() {
        if let Some(child) = child.as_mut() {
            let _ = child.kill();
        }
    }
    proc.wait_code();
}

/// Whether the person's command ended because it was stopped: a signal on POSIX,
/// stop_shell() on Windows (where the exit code is 1 either way).
pub fn stopped(proc: &ShellProcess) -> bool {
    proc.stopped_by_person
        .load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "freehand-inputs-test-{}-{tag}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
            path
        }
        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .args(args)
                .current_dir(&self.0)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn completion_texts(completer: &mut InputCompleter, text: &str) -> Vec<String> {
        completer
            .get_completions(text)
            .into_iter()
            .map(|c| c.text)
            .collect()
    }

    #[test]
    fn file_index_in_a_repository_lists_tracked_and_untracked_but_not_ignored() {
        let tmp = TempDir::new("repo");
        tmp.git(&["init", "-q"]);
        tmp.write(".gitignore", b"out/\n");
        tmp.write("src/main.py", b"");
        tmp.write("src/domain.py", b"");
        tmp.write("out/main.bin", b"");
        let mut idx = FileIndex::new(tmp.path().to_path_buf());
        assert!(idx.list().contains(&"src/main.py".to_string()));
        assert!(!idx.list().contains(&"out/main.bin".to_string()));
        assert_eq!(idx.matches("main", 30)[0], "src/main.py"); // basename prefix beats domain.py
        assert_eq!(idx.matches("srcmn", 30)[0], "src/main.py"); // letters in order, shorter first
        let mut completer = InputCompleter::new(vec!["/model".into(), "/new".into()], idx);
        assert_eq!(completion_texts(&mut completer, "/mo"), ["/model"]);
        assert_eq!(
            completion_texts(&mut completer, "look at @mai")[0],
            "@src/main.py"
        );
        assert!(completion_texts(&mut completer, "plain words").is_empty());
    }

    #[test]
    fn file_index_outside_git_skips_hidden_and_dependency_dirs() {
        let tmp = TempDir::new("walk");
        tmp.write("node_modules/x/index.js", b"");
        tmp.write(".cache/c.txt", b"");
        tmp.write("notes.md", b"");
        let mut idx = FileIndex::new(tmp.path().to_path_buf());
        assert_eq!(idx.list(), ["notes.md"]);
    }

    #[test]
    fn git_file_completion_preserves_the_actual_filename() {
        // test_file_index_paths.py: Git's path quoting must not become part of a suggestion.
        for name in [
            "quoted\"name.py",
            "back\\slash.py",
            "tab\tname.py",
            "line\nname.py",
            "中文.py",
        ] {
            for tracked in [false, true] {
                let tmp = TempDir::new("names");
                tmp.git(&["init", "-q"]);
                tmp.write(name, b"content");
                if tracked {
                    tmp.git(&["add", "--", name]);
                }
                let mut idx = FileIndex::new(tmp.path().to_path_buf());
                assert_eq!(idx.list(), [name], "{name:?} tracked={tracked}");
                assert_eq!(idx.matches(".py", 30), [name]);
            }
        }
    }

    #[test]
    fn generated_files_are_left_out_of_git_suggestions() {
        let tmp = TempDir::new("generated");
        tmp.git(&["init", "-q"]);
        tmp.write("node_modules/a.js", b"");
        tmp.write("__pycache__/a.pyc", b"");
        tmp.write("x.pyc", b"");
        tmp.write(".DS_Store", b"");
        tmp.write("keep.py", b"");
        let mut idx = FileIndex::new(tmp.path().to_path_buf());
        assert_eq!(idx.list(), ["keep.py"]);
    }

    #[test]
    fn matches_rank_prefix_then_basename_then_substring_then_fuzzy() {
        let mut idx = FileIndex::new(PathBuf::from("/nonexistent"));
        idx.files = vec![
            "src/main.py".into(),
            "src/domain.py".into(),
            "main.rs".into(),
            "a/main.py".into(),
        ];
        idx.dirs = vec!["a/".into(), "src/".into()];
        idx.loaded = Some(Instant::now());
        assert_eq!(
            idx.matches("main", 30),
            ["main.rs", "a/main.py", "src/main.py", "src/domain.py"]
        );
        assert_eq!(idx.matches("src", 30)[0], "src/");
        assert_eq!(idx.matches("", 2), ["a/", "src/"]); // shortest first
        assert_eq!(idx.matches("zzz", 30), Vec::<String>::new());
    }

    #[test]
    fn completer_slash_commands_and_at_files() {
        let mut idx = FileIndex::new(PathBuf::from("/nonexistent"));
        idx.files = vec!["src/main.py".into()];
        idx.dirs = vec!["src/".into()];
        idx.loaded = Some(Instant::now());
        let mut completer = InputCompleter::new(vec!["/new".into(), "/model".into()], idx);
        assert_eq!(completion_texts(&mut completer, "/"), ["/model", "/new"]);
        assert!(completion_texts(&mut completer, "/model x").is_empty());
        let at = completer.get_completions("look at @mai");
        assert_eq!(at.len(), 1);
        assert_eq!(at[0].text, "@src/main.py");
        assert_eq!(at[0].display, "src/main.py");
        assert_eq!(at[0].start_position, -4);
        assert!(completion_texts(&mut completer, "look at @mai ").is_empty());
        assert!(!completion_texts(&mut completer, "@").is_empty());
    }

    #[test]
    fn images_named_in_a_message_are_found_however_they_are_written() {
        let tmp = TempDir::new("images");
        tmp.write("Screen Shot.png", PNG);
        tmp.write(
            "pics/a.jpg",
            b"\xff\xd8\xff\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        );
        tmp.write("fake.png", b"<html>not an image</html>");
        let text = format!(
            "compare {}/Screen\\ Shot.png with 'pics/a.jpg', and \"{}/Screen Shot.png\" again; \
             also fake.png and missing.png.",
            tmp.path().display(),
            tmp.path().display()
        );
        let (images, problems) = find_images(
            &text,
            tmp.path(),
            attachments::OUTPUT_MAX,
            attachments::IMAGES_MAX,
        );
        let names: Vec<String> = images
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["Screen Shot.png", "a.jpg"]);
        assert_eq!(images[0].1, PNG);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("fake.png was not attached (not a valid image)"));
    }

    #[test]
    fn a_macos_screenshot_name_with_its_narrow_no_break_space_is_found() {
        let tmp = TempDir::new("macos");
        tmp.write("Screenshot 2026-11-03 at 11.27.37\u{202f}AM.png", PNG);
        tmp.write("Screenshot 2026-11-03 at 11.27.50\u{202f}AM.png", PNG);
        let text = format!(
            "{}/Screenshot\\ 2026-11-03\\ at\\ 11.27.37\u{202f}AM.png \
             {}/Screenshot\\ 2026-11-03\\ at\\ 11.27.50\\ AM.png \n对齐一下",
            tmp.path().display(),
            tmp.path().display()
        );
        let (images, problems) = find_images(
            &text,
            tmp.path(),
            attachments::OUTPUT_MAX,
            attachments::IMAGES_MAX,
        );
        let tails: Vec<String> = images
            .iter()
            .map(|(p, _)| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                name[name.len() - "37\u{202f}AM.png".len()..].to_string()
            })
            .collect();
        assert_eq!(tails, ["37\u{202f}AM.png", "50\u{202f}AM.png"]);
        assert!(problems.is_empty());
        assert!(image_path(
            &format!(
                "{}/Screenshot\\ 2026-11-03\\ at\\ 11.27.37\u{202f}AM.png",
                tmp.path().display()
            ),
            tmp.path()
        )
        .is_some());
    }

    #[test]
    fn image_scanner_matches_the_python_regex() {
        // Checked against IMAGE_RE itself: the greedy unquoted token swallows punctuation, the
        // lookahead rejects a closing bracket, and a quoted name may span lines.
        let scan = |text: &str| {
            scan_images(text)
                .iter()
                .map(|m| (m.raw.clone(), m.quoted))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            scan("what about a.png,b.png"),
            [("a.png,b.png".into(), false)]
        );
        assert_eq!(scan("(a.png) [b.png]"), [("(a.png".into(), false)]);
        assert_eq!(scan("a.jpg.pngx"), [("a.jpg".into(), false)]);
        assert_eq!(scan("don't a.png"), [("a.png".into(), false)]);
        assert_eq!(
            scan("'multi\nline.png' c.png"),
            [("multi\nline.png".into(), true), ("c.png".into(), false)]
        );
        assert_eq!(scan("a.pngx b.jpg"), [("b.jpg".into(), false)]);
        assert!(scan("no images here").is_empty());
    }

    #[test]
    fn windows_absolute_paths_are_recognised_like_pure_windows_path() {
        for raw in [
            r"C:\Users\me\Pictures\shot.png",
            "C:/Users/me/Pictures/shot.png",
            r"d:\Pictures\shot.PNG",
            r"\\wsl$\Ubuntu\home\me\shot.png",
            r"\\server\share\shot.png",
            "//server/share/shot.png",
            r"\\?\C:\shot.png",
        ] {
            assert!(is_windows_absolute(raw), "{raw}");
        }
        for raw in [
            "missing.png",
            "/missing/shot.png",
            "~/missing.png",
            "C:shot.png",
            r"relative\shot.png",
            r"\shot.png",
            "//server",
        ] {
            assert!(!is_windows_absolute(raw), "{raw}");
        }
    }

    #[test]
    fn unavailable_windows_images_do_not_crash_or_use_a_corrupted_path() {
        // Without a wslpath that maps it (or off Linux), a Windows path simply finds nothing;
        // the unescaped lookalike file must not be attached instead.
        let tmp = TempDir::new("windows");
        tmp.write("C:Picturesshot.png", PNG);
        let (images, problems) = find_images(
            r"look at C:\Pictures\shot.png?",
            tmp.path(),
            attachments::OUTPUT_MAX,
            attachments::IMAGES_MAX,
        );
        assert!(images.is_empty() && problems.is_empty());
        assert!(image_path(r"C:\Pictures\shot.png", tmp.path()).is_none());
        for raw in [
            "missing.png",
            "/missing/shot.png",
            "C:shot.png",
            r"relative\shot.png",
        ] {
            let (images, problems) = find_images(
                raw,
                tmp.path(),
                attachments::OUTPUT_MAX,
                attachments::IMAGES_MAX,
            );
            assert!(images.is_empty() && problems.is_empty(), "{raw}");
            assert!(image_path(raw, tmp.path()).is_none(), "{raw}");
        }
    }

    #[test]
    fn literal_image_paths_take_priority_over_shell_unescaping() {
        let tmp = TempDir::new("literal");
        let literal = tmp.write(r"literal\name.png", PNG);
        tmp.write("literalname.png", PNG);
        let (images, problems) = find_images(
            r"look at literal\name.png?",
            tmp.path(),
            attachments::OUTPUT_MAX,
            attachments::IMAGES_MAX,
        );
        assert_eq!(
            images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
            [literal]
        );
        assert!(problems.is_empty());

        let tmp = TempDir::new("literal2");
        let literal = tmp.write(r"Screen\ Shot.png", PNG);
        tmp.write("Screen Shot.png", PNG);
        assert_eq!(image_path(r"Screen\ Shot.png", tmp.path()), Some(literal));
    }

    #[test]
    fn posix_image_paths_resolve_in_both_entry_points() {
        let tmp = TempDir::new("posix");
        let path = tmp.write("Screen Shot.png", PNG);
        for spelling in [
            r"Screen\ Shot.png",
            "'Screen Shot.png'",
            "\"Screen Shot.png\"",
            r"./Screen\ Shot.png",
        ] {
            let (images, problems) = find_images(
                &format!("look at {spelling}?"),
                tmp.path(),
                attachments::OUTPUT_MAX,
                attachments::IMAGES_MAX,
            );
            assert_eq!(
                images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
                vec![path.clone()],
                "{spelling}"
            );
            assert!(problems.is_empty(), "{spelling}");
            assert_eq!(image_path(spelling, tmp.path()), Some(path.clone()));
        }
        assert!(image_path("Screen Shot.png\nmore", tmp.path()).is_none());
        assert!(image_path("notes.txt", tmp.path()).is_none());
    }

    #[test]
    fn multiple_named_images_respect_the_space_left_by_pastes() {
        let tmp = TempDir::new("remaining");
        for number in 0..3 {
            tmp.write(&format!("{number}.png"), PNG);
        }
        let (found, notes) =
            find_images("0.png 1.png 2.png", tmp.path(), attachments::OUTPUT_MAX, 2);
        assert_eq!(found.len(), 2);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("8 images"));
    }

    #[test]
    fn attachment_validation_problems_are_reported() {
        let tmp = TempDir::new("validation");
        tmp.write("shot.png", PNG);
        let (images, problems) = find_images("shot.png", tmp.path(), 1, attachments::IMAGES_MAX);
        assert!(images.is_empty());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].ends_with("shot.png was not attached (too large)"));
    }

    #[test]
    fn large_corrupt_and_oversize_terminal_images_are_not_attached() {
        let tmp = TempDir::new("large");
        let path = tmp.path().join("bad.png");
        {
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(20_000_001).unwrap();
        }
        // The sparse file reads as zeros after the (absent) header; give it PNG magic so the
        // size check, not the mime check, is what fires, as in the Python test.
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(20_000_001)
            .unwrap();
        let (found, notes) = find_images(
            "bad.png",
            tmp.path(),
            attachments::OUTPUT_MAX,
            attachments::IMAGES_MAX,
        );
        assert!(found.is_empty() && notes[0].contains("20 MB"), "{notes:?}");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(20_000_000)
            .unwrap();
        let (found, notes) = find_images(
            "bad.png",
            tmp.path(),
            attachments::OUTPUT_MAX,
            attachments::IMAGES_MAX,
        );
        assert!(
            found.is_empty() && notes[0].contains("could not read"),
            "{notes:?}"
        );
    }

    #[test]
    fn project_history_orders_this_folder_first_newest_first() {
        let tmp = TempDir::new("history");
        let here = tmp.path().join("here");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let filename = tmp.path().join("history");
        ProjectHistory::new(filename.clone(), &elsewhere)
            .store_string("elsewhere old")
            .unwrap();
        ProjectHistory::new(filename.clone(), &here)
            .store_string("here old\nsecond line")
            .unwrap();
        ProjectHistory::new(filename.clone(), &elsewhere)
            .store_string("elsewhere new")
            .unwrap();
        ProjectHistory::new(filename.clone(), &here)
            .store_string("here new")
            .unwrap();
        let history = ProjectHistory::new(filename, &here);
        assert_eq!(
            history.load_history_strings(),
            [
                "here new",
                "here old\nsecond line",
                "elsewhere new",
                "elsewhere old"
            ]
        );
    }

    #[test]
    fn project_history_reads_the_file_history_format() {
        let tmp = TempDir::new("history-format");
        let here = tmp.path().join("here");
        std::fs::create_dir_all(&here).unwrap();
        let filename = tmp.path().join("history");
        std::fs::write(
            &filename,
            format!(
                "+no comment\n\n# 2026-01-01 00:00:00 · /somewhere/else\n+elsewhere\n\n\
                 # 2026-01-02 00:00:00 · {}\n+here\n+lines\n",
                here.display()
            ),
        )
        .unwrap();
        let history = ProjectHistory::new(filename, &here);
        assert_eq!(
            history.load_history_strings(),
            ["here\nlines", "elsewhere", "no comment"]
        );
        let missing = ProjectHistory::new(tmp.path().join("absent"), &here);
        assert!(missing.load_history_strings().is_empty());
    }

    #[test]
    fn run_shell_returns_code_and_merged_output() {
        let tmp = TempDir::new("shell");
        let (code, output) = run_shell(
            "echo visible; echo oops >&2; exit 3",
            tmp.path(),
            40000,
            None,
            None,
        )
        .unwrap();
        assert_eq!(code, 3);
        assert_eq!(output, "visible\noops\n");
        let chunks: ShellOutput = Arc::new(Mutex::new(Vec::new()));
        let (code, output) = run_shell(
            "printf 'a%.0s' $(seq 1 500)",
            tmp.path(),
            100,
            None,
            Some(Arc::clone(&chunks)),
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(output.contains("chars truncated"), "{output}");
        assert_eq!(chunks.lock().unwrap().concat().len(), 500);
    }

    #[cfg(unix)]
    #[test]
    fn stop_shell_stops_the_whole_group() {
        let tmp = TempDir::new("stop");
        let started: Arc<Mutex<Option<ShellProcess>>> = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&started);
        let cwd = tmp.path().to_path_buf();
        let chunks: ShellOutput = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&chunks);
        let runner = std::thread::spawn(move || {
            run_shell(
                "echo started; sleep 30",
                &cwd,
                40000,
                Some(&move |proc| *sink.lock().unwrap() = Some(proc)),
                Some(shared),
            )
        });
        let proc = loop {
            if let Some(proc) = started.lock().unwrap().clone() {
                break proc;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // Wait until the echo has landed so the live tail can be checked too.
        while !shown_so_far(&chunks.lock().unwrap(), 200_000).contains("started") {
            std::thread::sleep(Duration::from_millis(10));
        }
        let began = Instant::now();
        stop_shell(&proc);
        let (code, output) = runner.join().unwrap().unwrap();
        assert!(began.elapsed() < Duration::from_secs(10));
        assert_ne!(code, 0);
        assert!(output.contains("started"));
    }

    #[test]
    fn shown_so_far_shows_the_live_tail() {
        let chunks = vec![b"line1\rline2\nnext\r\nlast\r".to_vec()];
        assert_eq!(shown_so_far(&chunks, 200_000), "line2\nnext\nlast");
        let chunks = vec![b"0123456789".to_vec()];
        assert_eq!(shown_so_far(&chunks, 4), "6789");
        assert_eq!(shown_so_far(&chunks, 0), "0123456789");
        // Only the last 200 chunks count.
        let mut chunks: Vec<Vec<u8>> = (0..205).map(|_| b"x".to_vec()).collect();
        chunks.push(b"tail".to_vec());
        assert_eq!(shown_so_far(&chunks, 200_000).len(), 199 + 4);
    }
}
