//! Repository, command and path primitives shared by the workbench and its callers.
//!
//! Moved from `workbench.rs` without changing the algorithms: captured command output,
//! Git invocation restrictions, and path/worktree authorization.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

/// workbench.WorkbenchError: a ValueError carrying an HTTP status and a code.
#[derive(Debug, Clone)]
pub struct WorkbenchError {
    pub message: String,
    pub status: i64,
    pub code: String,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::with_status(message, 400)
    }

    pub fn with_status(message: impl Into<String>, status: i64) -> Self {
        WorkbenchError {
            message: message.into(),
            status,
            code: "workbench".to_string(),
        }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkbenchError {}

pub type Result<T> = std::result::Result<T, WorkbenchError>;

/// workbench.require(condition, message, status=400).
pub fn require(condition: bool, message: &str) -> Result<()> {
    require_status(condition, message, 400)
}

pub fn require_status(condition: bool, message: &str, status: i64) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(WorkbenchError::with_status(message, status))
    }
}

/// How an editor is started: an argv, or on Windows a command line for cmd.exe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorCommand {
    Argv(Vec<String>),
    Line(String),
}

/// The process for an [`EditorCommand`]: a command line runs through cmd.exe, whose
/// /S strips the outer quotes we add around the whole line.
pub fn editor_command_process(command: &EditorCommand) -> Command {
    match command {
        EditorCommand::Argv(args) => {
            let mut cmd = Command::new(&args[0]);
            cmd.args(&args[1..]);
            cmd
        }
        EditorCommand::Line(line) => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                let shell = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
                let mut cmd = Command::new(shell);
                cmd.arg("/S").arg("/C").raw_arg(format!("\"{line}\""));
                cmd
            }
            #[cfg(not(windows))]
            {
                let mut cmd = Command::new("cmd.exe");
                cmd.arg("/S").arg("/C").arg(line);
                cmd
            }
        }
    }
}

/// workbench.run(cwd, args, timeout=20): captured output, GIT_* scrubbed from the environment,
/// literal pathspecs, no terminal prompts. A non-zero exit raises with the last 4000 characters
/// of stderr (or stdout); stdout is capped at 1,000,000 characters.
pub fn run(cwd: &Path, args: &[String], timeout_s: u64) -> Result<String> {
    run_editor(cwd, &EditorCommand::Argv(args.to_vec()), timeout_s)
}

pub fn run_editor(cwd: &Path, command: &EditorCommand, timeout_s: u64) -> Result<String> {
    let name = match command {
        EditorCommand::Argv(args) => args.first().cloned().unwrap_or_default(),
        EditorCommand::Line(_) => "the editor".to_string(),
    };
    let mut cmd = editor_command_process(command);
    crate::osutil::no_window(&mut cmd);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(std::env::vars_os().filter(|(k, _)| !k.to_string_lossy().starts_with("GIT_")))
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let mut child = cmd.spawn().map_err(|_| {
        WorkbenchError::with_status(format!("Could not start {name}. Is it installed?"), 409)
    })?;
    // Drain both pipes while waiting, as capture_output does; a full pipe must not stall git.
    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(WorkbenchError::with_status(
                        "The operation timed out. Check the terminal before trying it again.",
                        409,
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                return Err(WorkbenchError::with_status(
                    format!("Could not start {name}. Is it installed?"),
                    409,
                ))
            }
        }
    };
    let stdout = String::from_utf8_lossy(&out_thread.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_thread.join().unwrap_or_default()).into_owned();
    if !status.success() {
        let text = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "The operation failed.".to_string()
        };
        let tail: String = {
            let chars: Vec<char> = text.chars().collect();
            chars[chars.len().saturating_sub(4000)..].iter().collect()
        };
        return Err(WorkbenchError::with_status(tail, 409));
    }
    Ok(stdout.chars().take(1_000_000).collect())
}

/// session.GIT + workbench's credential guard: a repository's own config must not name a command
/// (core.fsmonitor) or a credential helper prompt that opening the folder would run.
pub const GIT: [&str; 5] = [
    "git",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "credential.interactive=false",
];

/// workbench.git(cwd, *args, timeout=20).
pub fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    git_timeout(cwd, args, 20)
}

pub fn git_timeout(cwd: &Path, args: &[&str], timeout_s: u64) -> Result<String> {
    let argv: Vec<String> = GIT
        .iter()
        .chain(args.iter())
        .map(|s| s.to_string())
        .collect();
    run(cwd, &argv, timeout_s)
}

// What reading a repository never needs, and what its own config could otherwise make a
// read start: hooks (a status that refreshes the index runs post-index-change), a
// signature check (log.showSignature runs gpg.program), an external diff. A refresh only
// reads, so it takes no optional lock and writes no index either.
#[cfg(windows)]
const DEVNULL: &str = "NUL";
#[cfg(not(windows))]
const DEVNULL: &str = "/dev/null";

pub fn read_only_args() -> Vec<String> {
    vec![
        "--no-optional-locks".to_string(),
        "-c".to_string(),
        format!("core.hooksPath={DEVNULL}"),
        "-c".to_string(),
        "log.showSignature=false".to_string(),
    ]
}

/// The content filters Git is configured with here (`filter.<name>.clean/smudge/process`),
/// from any config file.
pub fn filters(cwd: &Path) -> Vec<String> {
    let mut argv: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
    argv.extend(
        ["config", "-z", "--includes", "--get-regexp", r"^filter\."]
            .iter()
            .map(|s| s.to_string()),
    );
    let out = run(cwd, &argv, 5).unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for entry in out.split('\0') {
        let key = entry.split('\n').next().unwrap_or_default();
        if key.starts_with("filter.") && key.matches('.').count() >= 2 {
            let name = &key["filter.".len()..key.rfind('.').unwrap()];
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

pub fn no_filters(names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        for (var, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            out.push("-c".to_string());
            out.push(format!("filter.{name}.{var}={value}"));
        }
    }
    out
}

/// Git that only reads, for what the panels show by themselves (opening, switching,
/// refreshing): no command the repository's config names is run. Content filters are
/// turned off, so a file one of them would have to convert may look changed;
/// git_status() marks such files as not checked rather than guess. *names* None reads
/// the configured filters here; Some(&[]) says none of these commands converts contents.
pub fn read_git(cwd: &Path, args: &[&str], names: Option<&[String]>) -> Result<String> {
    let owned;
    let names = match names {
        Some(names) => names,
        None => {
            owned = filters(cwd);
            &owned
        }
    };
    let mut argv: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
    argv.extend(read_only_args());
    argv.extend(no_filters(names));
    argv.extend(args.iter().map(|s| s.to_string()));
    run(cwd, &argv, 20)
}

/// workbench.git_root(cwd): the resolved top level, or the git error.
pub fn git_root(cwd: &Path) -> Result<PathBuf> {
    let top = read_git(cwd, &["rev-parse", "--show-toplevel"], Some(&[]))?;
    Ok(resolve(Path::new(top.trim())))
}

/// Python `Path.resolve()` (strict=False) for a path git just reported (it exists).
pub fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Python `Path.resolve()` (strict=False): the existing prefix resolved, the rest
/// appended as written.
fn resolve_partial(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (
            existing.parent().map(|p| p.to_path_buf()),
            existing.file_name(),
        ) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Git tracks the link at the selected path. Its target may be missing or outside the
/// repository; only a link among the folders above it is refused.
pub fn git_entry(root: &Path, raw: &str) -> Result<PathBuf> {
    require(!raw.chars().any(|c| (c as u32) < 32), "Invalid path.")?;
    let path = root.join(raw);
    require_status(
        path.starts_with(root)
            && !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "That path is outside this working folder.",
        403,
    )?;
    require_status(
        path == root
            || path
                .parent()
                .is_some_and(|parent| resolve_partial(parent) == parent),
        "Git does not traverse symbolic links.",
        403,
    )?;
    Ok(path)
}

/// Allow a resolved reply file only in another live, registered worktree of cwd's
/// repository.
pub fn in_related_worktree(cwd: &Path, path: &Path) -> bool {
    fn identity(folder: &Path) -> Option<(PathBuf, PathBuf)> {
        let out = git_timeout(
            folder,
            &["rev-parse", "--show-toplevel", "--git-common-dir"],
            2,
        )
        .ok()?;
        let lines: Vec<&str> = out.split('\n').collect();
        // splitlines(): a trailing newline makes no extra line.
        let lines: Vec<&str> = lines
            .into_iter()
            .take_while(|line| !line.is_empty() || false)
            .collect();
        if lines.len() != 2 || lines.iter().any(|l| l.is_empty()) {
            return None;
        }
        Some((
            resolve(&folder.join(lines[0])),
            resolve(&folder.join(lines[1])),
        ))
    }
    let listing = match git_timeout(cwd, &["worktree", "list", "--porcelain", "-z"], 2) {
        Ok(listing) => listing,
        Err(_) => return false,
    };
    // NUL framing preserves spaces, quotes and Unicode; truncated output must not grant
    // access.
    if !listing.ends_with("\0\0") {
        return false;
    }
    for block in listing.split("\0\0") {
        let mut fields: HashMap<String, String> = HashMap::new();
        for field in block.split('\0') {
            if field.is_empty() {
                continue;
            }
            match field.split_once(' ') {
                Some((k, v)) => fields.insert(k.to_string(), v.to_string()),
                None => fields.insert(field.to_string(), String::new()),
            };
        }
        let Some(raw) = fields.get("worktree") else {
            continue;
        };
        if raw.is_empty() || fields.contains_key("bare") || fields.contains_key("prunable") {
            continue;
        }
        let root = resolve(Path::new(raw));
        if !path.starts_with(&root) || path == root {
            continue;
        }
        let Some(source) = identity(cwd) else {
            continue;
        };
        if root == source.0 {
            continue;
        }
        // A stale registration or a replaced/symlinked directory is not an authorization.
        return identity(&root) == Some((root, source.1));
    }
    false
}

/// `git status`, read only. Submodules are compared by the commit they are at, not by
/// running a status in each (their own config is not read). A changed file whose
/// attributes name a filter that was turned off is marked `unchecked`: it may not really
/// have changed.
pub fn status_rows(root: &Path, names: &[String]) -> Result<Vec<Map<String, Value>>> {
    let fields = read_git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
        Some(names),
    )?;
    let mut fields: Vec<String> = fields.split('\0').map(str::to_string).collect();
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    while !fields.is_empty() {
        let row = fields.remove(0);
        if row.is_empty() {
            continue;
        }
        let chars: Vec<char> = row.chars().collect();
        let old = if chars.first().is_some_and(|c| *c == 'R' || *c == 'C')
            || chars.get(1).is_some_and(|c| *c == 'R' || *c == 'C')
        {
            if fields.is_empty() {
                None
            } else {
                Some(fields.remove(0))
            }
        } else {
            None
        };
        let mut entry = Map::new();
        entry.insert(
            "index".into(),
            json!(chars.first().map(|c| c.to_string()).unwrap_or_default()),
        );
        entry.insert(
            "worktree".into(),
            json!(chars.get(1).map(|c| c.to_string()).unwrap_or_default()),
        );
        entry.insert(
            "path".into(),
            json!(row.chars().skip(3).collect::<String>()),
        );
        entry.insert("from".into(), json!(old));
        rows.push(entry);
    }
    if !names.is_empty() && !rows.is_empty() {
        let paths: Vec<String> = rows
            .iter()
            .map(|r| r["path"].as_str().unwrap_or_default().to_string())
            .collect();
        let mut filtered: Vec<String> = Vec::new();
        let command: Vec<String> = ["check-attr", "-z", "filter", "--"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut prefix: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
        prefix.extend(read_only_args());
        prefix.extend(no_filters(names));
        prefix.extend(command.iter().cloned());
        let groups = crate::osutil::git_batches(&prefix, &paths)
            .map_err(|exc| WorkbenchError::with_status(exc, 409))?;
        for group in &groups {
            let mut args: Vec<&str> = command.iter().map(String::as_str).collect();
            args.extend(group.iter().map(String::as_str));
            let out = read_git(root, &args, Some(names))?;
            let parts: Vec<&str> = out.split('\0').collect();
            let mut k = 0;
            while k + 2 < parts.len() {
                if names.iter().any(|n| n == parts[k + 2]) {
                    filtered.push(parts[k].to_string());
                }
                k += 3;
            }
        }
        for row in rows.iter_mut() {
            let path = row["path"].as_str().unwrap_or_default().to_string();
            let worktree = row["worktree"].as_str().unwrap_or_default().to_string();
            row.insert(
                "unchecked".into(),
                json!(filtered.contains(&path) && worktree != "?" && worktree != "D"),
            );
        }
    }
    Ok(rows)
}

/// (remote, remote ref) a push of *branch* that has an upstream goes to: the remote Git
/// pushes to (branch.<name>.pushRemote, remote.pushDefault, else its upstream's remote),
/// and there the branch it tracks when that is the upstream's remote, else the same name.
/// Freehand pushes exactly this one refspec, so it is also what the person is shown
/// before confirming. None without an upstream.
pub fn push_target(root: &Path, branch: &str) -> Option<(String, String)> {
    if branch.is_empty() || branch.starts_with('-') {
        return None;
    }
    let config = |key: &str| -> String {
        read_git(root, &["config", "--get", key], Some(&[]))
            .map(|out| out.trim().to_string())
            .unwrap_or_default()
    };
    let upstream_remote = config(&format!("branch.{branch}.remote"));
    if upstream_remote.is_empty() || upstream_remote == "." {
        return None;
    }
    let remote = {
        let push_remote = config(&format!("branch.{branch}.pushRemote"));
        if !push_remote.is_empty() {
            push_remote
        } else {
            let default = config("remote.pushDefault");
            if !default.is_empty() {
                default
            } else {
                upstream_remote.clone()
            }
        }
    };
    let merge = config(&format!("branch.{branch}.merge"));
    let reference = if remote == upstream_remote && merge.starts_with("refs/heads/") {
        merge
    } else {
        format!("refs/heads/{branch}")
    };
    Some((remote, reference))
}

pub fn git_status(cwd: &Path) -> Result<Map<String, Value>> {
    let root = git_root(cwd)?;
    let names = filters(&root);
    let rows = status_rows(&root, &names)?;
    // refs and history only: no file contents are converted
    let read = |args: &[&str]| read_git(&root, args, Some(&[]));
    let branch = read(&["branch", "--show-current"])?.trim().to_string();
    let branches: Vec<String> = read(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])?
        .lines()
        .map(str::to_string)
        .collect();
    let mut worktrees: Vec<Value> = Vec::new();
    for block in read(&["worktree", "list", "--porcelain"])?
        .trim()
        .split("\n\n")
    {
        let mut entry = Map::new();
        for line in block.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            entry.insert(key.to_string(), json!(value));
        }
        if entry.contains_key("worktree") {
            worktrees.push(Value::Object(entry));
        }
    }
    let log = if branches.is_empty() {
        String::new()
    } else {
        read(&["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"])?
    };
    let (mut upstream, mut ahead, mut behind) = (String::new(), 0i64, 0i64);
    if let Ok(found) = read(&["rev-parse", "--abbrev-ref", "@{upstream}"]) {
        upstream = found.trim().to_string();
        if let Ok(counts) = read(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]) {
            let parts: Vec<i64> = counts
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect();
            if parts.len() == 2 {
                ahead = parts[0];
                behind = parts[1];
            }
        }
    }
    let target = if upstream.is_empty() {
        None
    } else {
        push_target(&root, &branch)
    };
    let mut out = Map::new();
    out.insert("root".into(), json!(root.to_string_lossy()));
    out.insert("branch".into(), json!(branch));
    out.insert("branches".into(), json!(branches));
    out.insert(
        "files".into(),
        Value::Array(rows.into_iter().map(Value::Object).collect()),
    );
    out.insert("log".into(), json!(log));
    out.insert("upstream".into(), json!(upstream));
    out.insert("ahead".into(), json!(ahead));
    out.insert("behind".into(), json!(behind));
    out.insert("worktrees".into(), Value::Array(worktrees));
    out.insert(
        "push_to".into(),
        json!(match &target {
            Some((remote, reference)) => {
                format!(
                    "{remote}/{}",
                    reference.strip_prefix("refs/heads/").unwrap_or(reference)
                )
            }
            None => String::new(),
        }),
    );
    out.insert(
        "remotes".into(),
        json!(read(&["remote"])?.lines().collect::<Vec<_>>()),
    );
    out.insert(
        "stashes".into(),
        json!(read(&["stash", "list"])?.lines().collect::<Vec<_>>()),
    );
    Ok(out)
}

#[cfg(test)]
mod git_entry_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn git_entry_keeps_the_link_itself_and_refuses_linked_ancestors() {
        let base = std::env::temp_dir().join(format!("freehand-git-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = resolve(&root);
        std::fs::write(root.join("target.md"), "original\n").unwrap();
        std::os::unix::fs::symlink("missing.md", root.join("link.md")).unwrap();
        // The final name may be a link to a missing target.
        assert_eq!(git_entry(&root, "link.md").unwrap(), root.join("link.md"));
        std::os::unix::fs::symlink(&base, root.join("directory-link")).unwrap();
        let err = git_entry(&root, "directory-link/file").unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.message, "Git does not traverse symbolic links.");
        assert_eq!(git_entry(&root, "../outside").unwrap_err().status, 403);
        assert_eq!(git_entry(&root, "a/../../outside").unwrap_err().status, 403);
        assert!(git_entry(&root, "bad\npath").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod repo_ops_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn run_scrubs_git_environment_and_keeps_stdout() {
        let dir = std::env::temp_dir();
        let out = run(
            &dir,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "printf '%s\\n' \"$GIT_DIR\"; printf visible".to_string(),
            ],
            20,
        )
        .unwrap();
        assert_eq!(out, "\nvisible");
    }

    #[cfg(unix)]
    #[test]
    fn run_reports_stderr_tail_first_and_caps_stdout() {
        let dir = std::env::temp_dir();
        let err = run(
            &dir,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "i=0; while [ $i -lt 5000 ]; do printf x >&2; i=$((i+1)); done; \
                 printf loud; exit 3"
                    .to_string(),
            ],
            20,
        )
        .unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.message.chars().count(), 4000);
        assert!(err.message.chars().all(|c| c == 'x'));

        let big = run(
            &dir,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "dd if=/dev/zero bs=1000 count=1100 2>/dev/null | tr '\\0' 'y'".to_string(),
            ],
            20,
        )
        .unwrap();
        assert_eq!(big.chars().count(), 1_000_000);
    }

    #[test]
    fn run_reports_start_failure_and_timeout() {
        let dir = std::env::temp_dir();
        let missing = run(&dir, &["freehand-no-such-command".to_string()], 20).unwrap_err();
        assert_eq!(missing.status, 409);
        assert!(missing.message.starts_with("Could not start "));

        #[cfg(unix)]
        {
            let slow = run(
                &dir,
                &["sh".to_string(), "-c".to_string(), "sleep 2".to_string()],
                1,
            )
            .unwrap_err();
            assert_eq!(slow.status, 409);
            assert!(slow.message.contains("timed out"));
        }
    }

    #[test]
    fn resolve_partial_keeps_missing_tail_and_git_entry_can_target_links() {
        let base = std::env::temp_dir().join(format!(
            "freehand-repo-ops-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = resolve(&root);
        let missing = root.join("a").join("b");
        assert_eq!(resolve_partial(&missing), missing);
        std::fs::create_dir_all(root.join("новый")).unwrap();
        assert_eq!(
            resolve_partial(&root.join("новый").join("tail")),
            root.join("новый").join("tail")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    fn git_ok(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(cwd)
            .args([
                "-c",
                "user.name=Freehand Test",
                "-c",
                "user.email=freehand@example.invalid",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[cfg(unix)]
    #[test]
    fn in_related_worktree_requires_registered_real_subpath() {
        let base = std::env::temp_dir().join(format!(
            "freehand-related-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let main = base.join("main repo ü");
        let linked = base.join("linked worktree 空间");
        std::fs::create_dir_all(&main).unwrap();
        git_ok(&main, &["init", "-q"]);
        git_ok(&main, &["commit", "--allow-empty", "-q", "-m", "init"]);
        git_ok(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        let main = resolve(&main);
        let linked = resolve(&linked);
        assert!(in_related_worktree(&main, &linked.join("file.txt")));
        assert!(!in_related_worktree(&main, &linked));
        assert!(!in_related_worktree(&main, &main.join("file.txt")));
        assert!(!in_related_worktree(
            &main,
            &base.join("elsewhere").join("x")
        ));

        // Unrelated repository is not an authorization.
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git_ok(&other, &["init", "-q"]);
        git_ok(&other, &["commit", "--allow-empty", "-q", "-m", "init"]);
        let other = resolve(&other);
        assert!(!in_related_worktree(&main, &other.join("file.txt")));

        // A symlinked spelling of a worktree is not the registered path.
        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&linked, &alias).unwrap();
            assert!(!in_related_worktree(&main, &alias.join("file.txt")));
        }

        // A deleted worktree whose registration remains is stale.
        let _ = std::fs::remove_dir_all(&linked);
        assert!(!in_related_worktree(&main, &linked.join("file.txt")));

        // A replacement directory at the registered path is not the same worktree.
        std::fs::create_dir_all(&linked).unwrap();
        assert!(!in_related_worktree(&main, &linked.join("file.txt")));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_only_and_filter_arguments_disable_repository_commands() {
        let args = read_only_args();
        assert_eq!(args[0], "--no-optional-locks");
        assert!(args.iter().any(|a| a == "log.showSignature=false"));
        assert!(args.iter().any(|a| a.starts_with("core.hooksPath=")));
        let off = no_filters(&["lfs".to_string(), "smudge-ü".to_string()]);
        assert!(off.iter().any(|a| a == "filter.lfs.process="));
        assert!(off.iter().any(|a| a == "filter.smudge-ü.required=false"));
        let git_args: Vec<&str> = GIT.to_vec();
        assert_eq!(git_args[0], "git");
        assert!(git_args.contains(&"core.fsmonitor=false"));
        assert!(git_args.contains(&"credential.interactive=false"));
    }
}
