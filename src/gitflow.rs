//! gitflow.py port (Phase 2 data layer slice): Git actions the person starts from the page's
//! header and composer: the one-click action (commit, push, open a pull request), the branch,
//! and a worktree of its own for a new conversation. Nothing here runs for the model.
//!
//! The pieces gitflow.py takes from workbench.py (WorkbenchError, require, run, git,
//! git_root) live in `repo_ops` and are re-exported here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::auth;

pub use crate::repo_ops::{
    filters, git, git_root, git_timeout, push_target, read_git, require, require_status, resolve,
    run, status_rows, Result, WorkbenchError, GIT,
};

type PrCache = HashMap<(String, String), (Instant, Option<Map<String, Value>>)>;
static PRS: Mutex<Option<PrCache>> = Mutex::new(None);
pub const PR_TTL: f64 = 60.0;

/// The web page of a GitHub (or GitHub-like) remote, for its compare and pull request pages.
pub fn web_url(remote: &str) -> Option<String> {
    let remote = remote.trim();
    // re.fullmatch(r"[\w.-]+@([\w.-]+):([\w./-]+?)(?:\.git)?/?", remote)
    if let Some((host, path)) = scp_like(remote) {
        return Some(format!("https://{host}/{path}"));
    }
    // re.fullmatch(r"(?:https|ssh)://(?:[^@/]+@)?([\w.-]+)(?::\d+)?/([\w./-]+?)(?:\.git)?/?", remote)
    let rest = remote
        .strip_prefix("https://")
        .or_else(|| remote.strip_prefix("ssh://"))?;
    let (authority, path) = rest.split_once('/')?;
    let hostport = match authority.split_once('@') {
        Some((user, hostport)) if !user.is_empty() => hostport,
        Some(_) => return None,
        None => authority,
    };
    let host = match hostport.split_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        Some(_) => return None,
        None => hostport,
    };
    if !is_host(host) {
        return None;
    }
    let path = repo_path(path)?;
    Some(format!("https://{host}/{path}"))
}

fn scp_like(remote: &str) -> Option<(&str, String)> {
    let (user, rest) = remote.split_once('@')?;
    if !is_host(user) {
        return None;
    }
    let (host, path) = rest.split_once(':')?;
    if !is_host(host) {
        return None;
    }
    Some((host, repo_path(path)?))
}

/// `[\w.-]+` (Python \w is Unicode word characters).
fn is_host(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-')
}

/// `([\w./-]+?)(?:\.git)?/?` as a full match: the lazy group takes as little as it can, so a
/// trailing ".git", "/" or ".git/" is left to the optional parts when what remains is a valid
/// group.
fn repo_path(path: &str) -> Option<String> {
    let valid = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '/' || c == '-')
    };
    for suffix in [".git/", ".git", "/"] {
        if let Some(group) = path.strip_suffix(suffix) {
            if valid(group) {
                return Some(group.to_string());
            }
        }
    }
    if valid(path) {
        Some(path.to_string())
    } else {
        None
    }
}

/// A read the header makes by itself: nothing the repository's config names is run
/// (workbench.read_git). names=[]: none of the commands the header reads with converts
/// file contents, so no filter applies.
fn try_git(root: &Path, args: &[&str]) -> String {
    read_git(root, args, Some(&[]))
        .map(|out| out.trim().to_string())
        .unwrap_or_default()
}

pub fn default_branch(root: &Path, remote: &str) -> String {
    let head = if remote.is_empty() {
        String::new()
    } else {
        try_git(
            root,
            &[
                "symbolic-ref",
                "--quiet",
                "--short",
                &format!("refs/remotes/{remote}/HEAD"),
            ],
        )
    };
    if !head.is_empty() {
        return head
            .split_once('/')
            .map_or(head.clone(), |(_, rest)| rest.to_string());
    }
    let branches: Vec<String> = try_git(
        root,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    for candidate in ["main", "master", "trunk"] {
        if branches.iter().any(|b| b == candidate) {
            return candidate.to_string();
        }
    }
    String::new()
}

/// The open or last pull request of *branch*, through the GitHub CLI when it is installed and
/// signed in. A minute's cache: the header asks after every turn, and `gh` asks the network.
pub fn pull_request(root: &Path, branch: &str) -> Option<Map<String, Value>> {
    if branch.is_empty() || branch.starts_with('-') || which("gh").is_none() {
        return None;
    }
    let key = (root.to_string_lossy().into_owned(), branch.to_string());
    {
        let cache = PRS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, cached)) = cache.as_ref().and_then(|c| c.get(&key)) {
            if at.elapsed().as_secs_f64() < PR_TTL {
                return cached.clone();
            }
        }
    }
    let mut found = None;
    if let Ok(out) = run(
        root,
        &[
            gh_program(),
            "pr".to_string(),
            "view".to_string(),
            branch.to_string(),
            "--json".to_string(),
            "number,url,state,title".to_string(),
        ],
        8,
    ) {
        if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&out) {
            if truthy(data.get("url")) {
                let mut pr = Map::new();
                for k in ["number", "url", "state", "title"] {
                    pr.insert(k.into(), data.get(k).cloned().unwrap_or(Value::Null));
                }
                found = Some(pr);
            }
        }
    }
    let mut cache = PRS.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(HashMap::new)
        .insert(key, (Instant::now(), found.clone()));
    found
}

pub fn forget_pull_request(root: &Path, branch: &str) {
    let key = (root.to_string_lossy().into_owned(), branch.to_string());
    let mut cache = PRS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cache) = cache.as_mut() {
        cache.remove(&key);
    }
}

/// The gh program to run ("gh" from PATH; tests point it at a fake or at nothing).
fn gh_program() -> String {
    #[cfg(test)]
    {
        let over = GH_WHICH.with(|cell| cell.borrow().clone());
        if let Some(path) = over {
            return path
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "gh".to_string());
        }
    }
    "gh".to_string()
}

#[cfg(test)]
thread_local! {
    /// Some(None): no gh; Some(Some(path)): that gh. The Python tests monkeypatch
    /// shutil.which; a thread-local keeps parallel tests out of each other's PATH.
    static GH_WHICH: std::cell::RefCell<Option<Option<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// `shutil.which(name)`: search PATH (with PATHEXT extensions on Windows).
fn which(name: &str) -> Option<PathBuf> {
    #[cfg(test)]
    if name == "gh" {
        let over = GH_WHICH.with(|cell| cell.borrow().clone());
        if let Some(path) = over {
            return path;
        }
    }
    let path_var = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .map(|e| e.to_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path_var) {
        for ext in &extensions {
            let candidate = dir.join(format!("{name}{ext}"));
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

pub fn main_worktree(root: &Path) -> PathBuf {
    let listing = try_git(root, &["worktree", "list", "--porcelain"]);
    let first = listing.split('\n').next().unwrap_or_default();
    match first.strip_prefix("worktree ") {
        Some(path) => resolve(Path::new(path)),
        None => root.to_path_buf(),
    }
}

/// What the header and the composer show about the repository *cwd* is in, and the one action
/// offered.
pub fn summary(cwd: &Path, pr: bool) -> Result<Map<String, Value>> {
    let root = match git_root(cwd) {
        Ok(root) => root,
        Err(_) => {
            let mut out = Map::new();
            out.insert("repo".into(), Value::Bool(false));
            return Ok(out);
        }
    };
    let branch = try_git(&root, &["branch", "--show-current"]);
    let files: Vec<String> = status_rows(&root, &filters(&root))?
        .iter()
        .map(|row| row["path"].as_str().unwrap_or_default().to_string())
        .collect();
    let remotes: Vec<String> = try_git(&root, &["remote"])
        .lines()
        .map(str::to_string)
        .collect();
    let upstream = try_git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let (mut ahead, mut behind) = (0i64, 0i64);
    if !upstream.is_empty() {
        let counts = try_git(
            &root,
            &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
        );
        let counts: Vec<&str> = counts.split_whitespace().collect();
        if counts.len() == 2 {
            ahead = counts[0].parse().unwrap_or(0);
            behind = counts[1].parse().unwrap_or(0);
        }
    } else if !branch.is_empty() {
        ahead = try_git(&root, &["rev-list", "--count", "HEAD"])
            .parse()
            .unwrap_or(0);
    }
    let remote = if !upstream.is_empty() {
        upstream
            .split_once('/')
            .map_or(upstream.clone(), |(r, _)| r.to_string())
    } else if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes.first().cloned().unwrap_or_default()
    };
    let base = default_branch(&root, &remote);
    let main = main_worktree(&root);
    let changed: Vec<Value> = files
        .iter()
        .take(20)
        .map(|path| Value::String(path.clone()))
        .collect();
    let web = if remote.is_empty() {
        None
    } else {
        web_url(&try_git(&root, &["remote", "get-url", &remote]))
    };
    let branches: Vec<Value> = try_git(
        &root,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)",
            "refs/heads",
        ],
    )
    .lines()
    .map(|b| Value::String(b.to_string()))
    .collect();
    let pr_value = if pr && !remote.is_empty() && !branch.is_empty() && branch != base {
        pull_request(&root, &branch).map_or(Value::Null, Value::Object)
    } else {
        Value::Null
    };
    let target = if upstream.is_empty() {
        None
    } else {
        push_target(&root, &branch)
    };
    let push_to = match &target {
        Some((remote, reference)) => format!(
            "{remote}/{}",
            reference.strip_prefix("refs/heads/").unwrap_or(reference)
        ),
        None if !remote.is_empty() && !branch.is_empty() && upstream.is_empty() => {
            format!("{remote}/{branch}")
        }
        None => String::new(),
    };
    let mut out = Map::new();
    out.insert("repo".into(), Value::Bool(true));
    out.insert(
        "root".into(),
        Value::String(root.to_string_lossy().into_owned()),
    );
    out.insert("branch".into(), Value::String(branch));
    out.insert("changes".into(), Value::from(files.len()));
    out.insert("upstream".into(), Value::String(upstream));
    out.insert("changed".into(), Value::Array(changed));
    out.insert("ahead".into(), Value::from(ahead));
    out.insert("behind".into(), Value::from(behind));
    out.insert("remote".into(), Value::String(remote));
    out.insert("default".into(), Value::String(base));
    out.insert("web".into(), web.map_or(Value::Null, Value::String));
    out.insert("worktree".into(), Value::Bool(main != root));
    out.insert(
        "main".into(),
        Value::String(main.to_string_lossy().into_owned()),
    );
    out.insert("gh".into(), Value::Bool(which("gh").is_some()));
    out.insert("branches".into(), Value::Array(branches));
    out.insert("pr".into(), pr_value);
    out.insert("push_to".into(), Value::String(push_to));
    let quick = quick_action(&out);
    out.insert("quick".into(), Value::Object(quick));
    Ok(out)
}

/// The header's one button, after the state of the branch: what most people do next with it. The
/// person still confirms what it does (a commit asks for its message, a push or a pull request
/// says where it goes).
pub fn quick_action(s: &Map<String, Value>) -> Map<String, Value> {
    fn hint(label: &str, why: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("label".into(), Value::String(label.to_string()));
        m.insert("action".into(), Value::Null);
        m.insert("hint".into(), Value::String(why.to_string()));
        m
    }
    fn act(label: &str, action: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("label".into(), Value::String(label.to_string()));
        m.insert("action".into(), Value::String(action.to_string()));
        m
    }
    if !truthy(s.get("repo")) {
        return hint("Commit", "This folder is not a Git repository.");
    }
    let branch = s.get("branch").and_then(Value::as_str).unwrap_or_default();
    if branch.is_empty() {
        return hint(
            "Commit",
            "Switch to a branch first (the repository is on a detached HEAD).",
        );
    }
    let open_pr = s
        .get("pr")
        .and_then(Value::as_object)
        .and_then(|pr| pr.get("state"))
        .map(|state| py_str(state).to_uppercase() == "OPEN")
        .unwrap_or(false);
    let on_default = Some(branch) == s.get("default").and_then(Value::as_str);
    let changes = py_int(s.get("changes"));
    let behind = py_int(s.get("behind"));
    let ahead = py_int(s.get("ahead"));
    let remote = truthy(s.get("remote"));
    if changes != 0 {
        if !remote || behind != 0 {
            return act("Commit", "commit");
        }
        if open_pr || on_default {
            return act("Commit & push", "commit-push");
        }
        return act("Commit, push & PR", "commit-push-pr");
    }
    if !remote {
        return hint("Commit", "Nothing to commit, and no remote to push to.");
    }
    if behind != 0 && ahead != 0 {
        return hint(
            "Sync",
            "The branch and its upstream have diverged: pull or rebase in the terminal.",
        );
    }
    if behind != 0 {
        return act("Pull", "pull");
    }
    if ahead != 0 {
        if open_pr || on_default {
            return act("Push", "push");
        }
        return act("Push & create PR", "push-pr");
    }
    if open_pr {
        return act("View PR", "view-pr");
    }
    if !on_default && truthy(s.get("upstream")) {
        return act("Create PR", "pr");
    }
    hint("Up to date", "Nothing to commit or push.")
}

pub fn commit_all(root: &Path, message: &Value) -> Result<String> {
    let message = match message {
        Value::String(m) if !m.trim().is_empty() => m.clone(),
        _ => return Err(WorkbenchError::new("Write a commit message.")),
    };
    git(root, &["add", "--all"])?;
    let message: String = message.chars().take(10000).collect();
    git_timeout(root, &["commit", "-m", &message], 120)
}

/// A remote the repository has configured, by its exact name: never an option, an empty
/// or an unknown name. (`[A-Za-z0-9_][A-Za-z0-9_./-]{0,199}`, no `..`.)
pub fn remote_name(raw: Option<&Value>, remotes: &[String]) -> Result<String> {
    let name = raw.and_then(Value::as_str).unwrap_or_default();
    let mut chars = name.chars();
    let valid = match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {
            name.chars().count() <= 200
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
                && !name.contains("..")
        }
        _ => false,
    };
    require(valid, "Invalid remote name.")?;
    require(
        remotes.iter().any(|r| r == name),
        "Choose a configured remote.",
    )?;
    Ok(name.to_string())
}

fn valid_branch(root: &Path, name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && try_git(root, &["check-ref-format", "--branch", name]) == name
}

/// Where a push of the current branch goes: (branch, remote, remote branch, set
/// upstream). Read from the repository's state alone, so it can be shown before the
/// person confirms and checked again right before.
pub fn push_plan(root: &Path, upstream: Option<&Value>) -> Result<(String, String, String, bool)> {
    let branch = try_git(root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "Switch to a branch before pushing.")?;
    require(valid_branch(root, &branch), "Invalid branch name.")?;
    let remotes: Vec<String> = try_git(root, &["remote"])
        .lines()
        .map(str::to_string)
        .collect();
    require(
        !remotes.is_empty(),
        "Add a remote in the Git panel before pushing.",
    )?;
    if upstream.is_some() {
        let remote = remote_name(upstream, &remotes)?;
        return Ok((branch.clone(), remote, branch, true));
    }
    if !try_git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        let target = push_target(root, &branch);
        require_status(
            target.is_some(),
            "Git's configuration does not name one branch this push would update. Push from a terminal.",
            409,
        )?;
        let (remote, reference) = target.expect("checked above");
        let into = reference
            .strip_prefix("refs/heads/")
            .unwrap_or(&reference)
            .to_string();
        let remote = remote_name(Some(&Value::String(remote)), &remotes)?;
        return Ok((branch, remote, into, false));
    }
    let chosen = if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes[0].clone()
    };
    let remote = remote_name(Some(&Value::String(chosen)), &remotes)?;
    Ok((branch.clone(), remote, branch, true))
}

/// Push the current branch to the one remote branch push_plan() names, as one explicit
/// refspec after `--`: a remote or branch name can never be read as an option, and
/// push.default or a remote's push refspecs cannot widen it. *expect* ("remote/branch",
/// as the confirmation showed it) must still be the target, or nothing is pushed and
/// the person confirms again.
pub fn push(root: &Path, upstream: Option<&Value>, expect: Option<&Value>) -> Result<String> {
    let (branch, remote, into, track) = push_plan(root, upstream)?;
    if let Some(expect) = expect {
        require_status(
            expect.as_str() == Some(format!("{remote}/{into}").as_str()),
            &format!(
                "The push target changed to {remote}/{into} after you confirmed. Nothing was pushed; check the branch and remote, then push again."
            ),
            409,
        )?;
    }
    require(valid_branch(root, &into), "Invalid remote branch name.")?;
    // The repository's config does not choose the program run on the other side of a
    // local or SSH remote (a command-line --receive-pack wins over
    // remote.<name>.receivepack; a -c one would not), nor an ext:: transport.
    let mut argv: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
    argv.extend(
        [
            "-c",
            "protocol.ext.allow=never",
            "push",
            "--receive-pack=git-receive-pack",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    if track {
        argv.push("--set-upstream".to_string());
    }
    argv.push("--".to_string());
    argv.push(remote);
    argv.push(format!("refs/heads/{branch}:refs/heads/{into}"));
    run(root, &argv, 120)
}

/// A pull request of the current branch into the default one: with the GitHub CLI when there is
/// one, else the compare page in the browser, where the person writes it.
pub fn create_pr(
    root: &Path,
    title: &str,
    body: &str,
    expect: Option<&Value>,
) -> Result<Map<String, Value>> {
    let s = summary(root, false)?;
    let branch = s
        .get("branch")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let default = s
        .get("default")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    require(
        !branch.is_empty() && branch != default,
        &format!(
            "Create a branch for this work first: pull requests go into {}.",
            if default.is_empty() {
                "the default branch"
            } else {
                &default
            }
        ),
    )?;
    if !truthy(s.get("upstream")) || py_int(s.get("ahead")) != 0 {
        push(root, None, expect)?;
    }
    forget_pull_request(root, &branch);
    if truthy(s.get("gh")) {
        let mut args: Vec<String> = vec![
            gh_program(),
            "pr".into(),
            "create".into(),
            "--head".into(),
            branch.clone(),
        ];
        if !default.is_empty() {
            args.push("--base".into());
            args.push(default.clone());
        }
        if !title.trim().is_empty() {
            args.push("--title".into());
            args.push(title.chars().take(300).collect());
            args.push("--body".into());
            args.push(body.chars().take(20000).collect());
        } else {
            args.push("--fill".into());
        }
        let out = run(root, &args, 120)?;
        let url = out
            .split_whitespace()
            .rev()
            .find(|w| w.starts_with("https://"))
            .unwrap_or_default()
            .to_string();
        let mut result = Map::new();
        result.insert("url".into(), Value::String(url));
        result.insert("output".into(), Value::String(out));
        result.insert("created".into(), Value::Bool(true));
        return Ok(result);
    }
    let web = s.get("web").and_then(Value::as_str).unwrap_or_default();
    require(
        !web.is_empty(),
        "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.",
    )?;
    let base = quote(if default.is_empty() { "main" } else { &default });
    let head = quote(&branch);
    let mut result = Map::new();
    result.insert(
        "url".into(),
        Value::String(format!("{web}/compare/{base}...{head}?expand=1")),
    );
    result.insert("created".into(), Value::Bool(false));
    Ok(result)
}

/// `urllib.parse.quote(text, safe="")`: letters, digits and `_.-~` are never quoted.
fn quote(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn branch_name(raw: &Value) -> Result<String> {
    let name = match raw {
        Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return Err(WorkbenchError::new("Name the branch.")),
    };
    require(
        !name.starts_with('-') && name.chars().count() <= 200,
        "Invalid branch name.",
    )?;
    Ok(name)
}

/// A worktree of *project*'s repository on a new *branch* (from *base*, else from what is
/// checked out), in ~/.freehand/worktrees/<repository>/: its own files and index, the same
/// history.
pub fn new_worktree(project: &Path, branch: &Value, base: &str) -> Result<PathBuf> {
    let root = git_root(project)?;
    let branch = branch_name(branch)?;
    git(&root, &["check-ref-format", "--branch", &branch])?;
    let existing: Vec<String> = try_git(
        &root,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    require_status(
        !existing.contains(&branch),
        &format!("A branch named {branch} already exists. Choose another name."),
        409,
    )?;
    if !base.is_empty() {
        require(!base.starts_with('-'), "Invalid base branch.")?;
        git(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{base}^{{commit}}"),
            ],
        )?;
    }
    let repo_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let folder = sanitize(&repo_name);
    let parent = auth::home().join("worktrees").join(if folder.is_empty() {
        "repository"
    } else {
        &folder
    });
    std::fs::create_dir_all(&parent).map_err(|e| WorkbenchError::new(e.to_string()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let target = parent.join(format!(
        "{}-{:06x}",
        sanitize(&branch).chars().take(60).collect::<String>(),
        stamp % 16u128.pow(6)
    ));
    let target_text = target.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "add", "-b", &branch, &target_text];
    if !base.is_empty() {
        args.push(base);
    }
    git_timeout(&root, &args, 120)?;
    Ok(resolve(&target))
}

/// `re.sub(r"[^A-Za-z0-9_.-]", "-", text)`.
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Merge the branch of a linked worktree into the branch checked out in the repository's main
/// folder. Refused, not half done, when the main folder has changes of its own; a merge that
/// conflicts is aborted.
pub fn merge_back(worktree: &Path) -> Result<Map<String, Value>> {
    let root = git_root(worktree)?;
    let main = main_worktree(&root);
    require(
        main != root,
        "This conversation is not in a linked worktree.",
    )?;
    let branch = try_git(&root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "The worktree is not on a branch.")?;
    require(!branch.starts_with('-'), "Invalid branch name.")?;
    require_status(
        git(&root, &["status", "--porcelain=v1", "--untracked-files=no"])?
            .trim()
            .is_empty(),
        "Commit the worktree's changes first: only commits are merged.",
        409,
    )?;
    let target = try_git(&main, &["branch", "--show-current"]);
    require_status(
        !target.is_empty(),
        "The main folder is not on a branch.",
        409,
    )?;
    require_status(
        target != branch,
        "The main folder has this branch checked out already.",
        409,
    )?;
    require_status(
        git(&main, &["status", "--porcelain=v1", "--untracked-files=no"])?
            .trim()
            .is_empty(),
        &format!(
            "The main folder ({}) has uncommitted changes. Commit or stash them, then merge again.",
            main.display()
        ),
        409,
    )?;
    let out = match git_timeout(&main, &["merge", "--no-ff", "--no-edit", &branch], 120) {
        Ok(out) => out,
        Err(exc) => {
            let _ = try_git(&main, &["merge", "--abort"]);
            return Err(WorkbenchError::with_status(
                format!(
                    "The merge into {target} conflicts, so it was undone; nothing changed in {}. \
                     Merge in a terminal to resolve it.\n\n{exc}",
                    main.display()
                ),
                409,
            ));
        }
    };
    let mut result = Map::new();
    result.insert("output".into(), Value::String(out));
    result.insert("into".into(), Value::String(target));
    result.insert(
        "main".into(),
        Value::String(main.to_string_lossy().into_owned()),
    );
    result.insert("branch".into(), Value::String(branch));
    Ok(result)
}

/// Python truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `int(value or 0)` for the counts summary/quick_action carry.
fn py_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// `str(value)` for a JSON value (f-string interpolation).
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::{Command, Stdio};

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fh-gitflow-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sh(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn repo(cwd: &Path, remote: Option<&Path>) {
        sh(cwd, &["init", "-b", "main"]);
        sh(cwd, &["config", "user.name", "Test"]);
        sh(cwd, &["config", "user.email", "test@example.invalid"]);
        sh(cwd, &["config", "commit.gpgsign", "false"]);
        std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
        sh(cwd, &["add", "."]);
        sh(cwd, &["commit", "-m", "initial"]);
        if let Some(remote) = remote {
            std::fs::create_dir_all(remote).unwrap();
            sh(remote, &["init", "--bare", "-b", "main"]);
            sh(cwd, &["remote", "add", "origin", &remote.to_string_lossy()]);
            sh(cwd, &["push", "-u", "origin", "main"]);
        }
    }

    #[test]
    fn web_addresses_of_remotes() {
        // test_gitflow.py::test_web_addresses_of_remotes
        assert_eq!(
            web_url("git@github.com:me/proj.git").as_deref(),
            Some("https://github.com/me/proj")
        );
        assert_eq!(
            web_url("https://github.com/me/proj.git").as_deref(),
            Some("https://github.com/me/proj")
        );
        assert_eq!(
            web_url("ssh://git@gitlab.example.com:22/team/proj.git").as_deref(),
            Some("https://gitlab.example.com/team/proj")
        );
        assert_eq!(web_url("/some/local/path"), None);
        assert_eq!(
            web_url("git@github.com:me/proj/").as_deref(),
            Some("https://github.com/me/proj")
        );
        assert_eq!(
            web_url("https://github.com/me/proj.git/").as_deref(),
            Some("https://github.com/me/proj")
        );
        assert_eq!(web_url("ftp://github.com/me/proj"), None);
        assert_eq!(web_url("git@github.com:"), None);
    }

    #[test]
    fn the_quick_action_follows_the_branch() {
        // test_gitflow.py::test_the_quick_action_follows_the_branch
        let cases: Vec<(Value, Option<&str>)> = vec![
            (json!({"repo": false}), None),
            (json!({"branch": "", "changes": 1}), None),
            (json!({"changes": 2, "remote": ""}), Some("commit")),
            (json!({"changes": 2, "behind": 1}), Some("commit")),
            (json!({"changes": 2, "branch": "main"}), Some("commit-push")),
            (
                json!({"changes": 2, "branch": "feature"}),
                Some("commit-push-pr"),
            ),
            (
                json!({"changes": 2, "branch": "feature", "pr": {"state": "OPEN"}}),
                Some("commit-push"),
            ),
            (json!({"behind": 3}), Some("pull")),
            (json!({"behind": 3, "ahead": 1}), None),
            (json!({"ahead": 1, "branch": "main"}), Some("push")),
            (json!({"ahead": 1, "branch": "feature"}), Some("push-pr")),
            (
                json!({"branch": "feature", "pr": {"state": "OPEN"}}),
                Some("view-pr"),
            ),
            (json!({"branch": "feature"}), Some("pr")),
            (json!({"branch": "main"}), None),
        ];
        for (state, expected) in cases {
            let mut base = match json!({"repo": true, "branch": "feature", "changes": 0,
                "remote": "origin", "upstream": "origin/x", "ahead": 0, "behind": 0,
                "default": "main", "pr": null})
            {
                Value::Object(m) => m,
                _ => unreachable!(),
            };
            if let Value::Object(over) = state {
                for (k, v) in over {
                    base.insert(k, v);
                }
            }
            let found = quick_action(&base);
            assert_eq!(
                found["action"].as_str(),
                expected,
                "state {base:?} -> {found:?}"
            );
            assert!(found["label"].as_str().is_some_and(|l| !l.is_empty()));
            assert!(expected.is_some() || found["hint"].as_str().is_some());
        }
    }

    #[test]
    fn browser_pr_links_encode_both_refs() {
        // test_git_compare_urls.py, through quote() (create_pr's summary is not monkeypatched
        // here; the encoding is the same code path).
        for branch in [
            "fix/#123",
            "feature/100%done",
            "feature/a&b",
            "feature/中文",
        ] {
            let base = "release/#stable";
            let url = format!(
                "https://github.com/example/project/compare/{}...{}?expand=1",
                quote(base),
                quote(branch)
            );
            assert!(!url.contains('#'), "{url}");
            assert!(url.ends_with("?expand=1"));
            assert_eq!(
                percent_decode(
                    url.split("/compare/")
                        .nth(1)
                        .unwrap()
                        .split('?')
                        .next()
                        .unwrap()
                ),
                format!("{base}...{branch}")
            );
        }
    }

    fn percent_decode(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn summary_commit_push_and_pr_page_without_gh() {
        GH_WHICH.with(|cell| *cell.borrow_mut() = Some(None));
        let dir = tempdir("summary");
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let remote = dir.join("remote.git");
        repo(&cwd, Some(&remote));
        std::fs::write(cwd.join("b.txt"), "two\n").unwrap();
        let s = summary(&cwd, false).unwrap();
        assert_eq!(s["repo"], json!(true));
        assert_eq!(s["branch"], json!("main"));
        assert_eq!(s["changes"], json!(1));
        assert_eq!(s["changed"], json!(["b.txt"]));
        assert_eq!(s["quick"]["action"], json!("commit-push"));
        assert_eq!(s["default"], json!("main"));
        assert_eq!(s["worktree"], json!(false));

        let root = git_root(&cwd).unwrap();
        commit_all(&root, &json!("add b")).unwrap();
        push(&root, None, None).unwrap();
        assert!(sh(&remote, &["log", "--format=%s", "-1"]).contains("add b"));

        sh(&cwd, &["switch", "-c", "feature"]);
        std::fs::write(cwd.join("c.txt"), "three\n").unwrap();
        let s = summary(&cwd, false).unwrap();
        assert_eq!(s["quick"]["action"], json!("commit-push-pr"));
        commit_all(&root, &json!("add c")).unwrap();
        // The compare-page path needs a GitHub-looking remote; pushes still go to the bare repo.
        sh(
            &cwd,
            &["remote", "set-url", "origin", "git@github.com:me/proj.git"],
        );
        sh(
            &cwd,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                &remote.to_string_lossy(),
            ],
        );
        {
            assert!(which("gh").is_none());
            let pr = create_pr(&root, "", "", None).unwrap();
            assert_eq!(
                pr["url"],
                json!("https://github.com/me/proj/compare/main...feature?expand=1")
            );
            assert_eq!(pr["created"], json!(false));
            assert!(sh(&remote, &["branch"]).contains("feature"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn pull_request_comes_from_gh_and_is_cached() {
        let dir = tempdir("pr");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let calls = dir.join("gh-calls");
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\necho call >> {}\n\
                 echo '{{\"number\": 7, \"url\": \"https://github.com/me/proj/pull/7\", \
                 \"state\": \"OPEN\", \"title\": \"Add c\"}}'\n",
                calls.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        GH_WHICH.with(|cell| *cell.borrow_mut() = Some(Some(gh.clone())));
        let root = dir.join("project");
        std::fs::create_dir_all(&root).unwrap();
        forget_pull_request(&root, "feature");
        let pr = pull_request(&root, "feature").expect("pr from gh");
        assert_eq!(pr["number"], json!(7));
        assert_eq!(pr["state"], json!("OPEN"));
        let _ = pull_request(&root, "feature");
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap().lines().count(),
            1,
            "the second ask is cached"
        );
        forget_pull_request(&root, "feature");
        let _ = pull_request(&root, "feature");
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
        assert!(pull_request(&root, "-evil").is_none());
        GH_WHICH.with(|cell| *cell.borrow_mut() = None);
        forget_pull_request(&root, "feature");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_of_a_plain_folder_is_not_a_repo() {
        let dir = tempdir("plain");
        let s = summary(&dir, false).unwrap();
        assert_eq!(s, {
            let mut m = Map::new();
            m.insert("repo".into(), json!(false));
            m
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_lists_every_local_branch_even_beyond_two_hundred() {
        let dir = tempdir("branches");
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        repo(&cwd, None);
        let head = sh(&cwd, &["rev-parse", "HEAD"]).trim().to_string();
        let branches: Vec<String> = (0..205).map(|i| format!("feature/{i:03}")).collect();
        let mut child = Command::new("git")
            .args(["update-ref", "--stdin"])
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let stdin = child.stdin.as_mut().unwrap();
            for branch in &branches {
                writeln!(stdin, "create refs/heads/{branch} {head}").unwrap();
            }
        }
        assert!(child.wait().unwrap().success());
        sh(&cwd, &["switch", &branches[0]]);
        let s = summary(&cwd, false).unwrap();
        assert_eq!(s["branch"], json!("feature/000"));
        let listed: Vec<&str> = s["branches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b.as_str().unwrap())
            .collect();
        let mut expected: Vec<&str> = branches.iter().map(String::as_str).collect();
        expected.push("main");
        assert_eq!(listed, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_worktree_merges_back() {
        let _guard = crate::session::test_env_lock();
        let dir = tempdir("worktree");
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("FREEHAND_HOME", &home);
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        repo(&cwd, None);
        let work = new_worktree(&cwd, &json!("fh/task"), "").unwrap();
        assert!(work.starts_with(home.join("worktrees")));
        assert_ne!(work, resolve(&cwd));
        // The same branch again: 409, "already exists".
        let err = new_worktree(&cwd, &json!("fh/task"), "").unwrap_err();
        assert_eq!(err.status, 409);
        assert!(err.message.contains("already exists"), "{}", err.message);

        let s = summary(&work, false).unwrap();
        assert_eq!(s["worktree"], json!(true));
        assert_eq!(s["main"], json!(resolve(&cwd).to_string_lossy()));
        std::fs::write(work.join("a.txt"), "from the worktree\n").unwrap();
        let err = merge_back(&work).unwrap_err();
        assert_eq!(err.status, 409);
        assert!(
            err.message.contains("Commit the worktree"),
            "{}",
            err.message
        );
        sh(&work, &["commit", "-am", "work"]);
        let merged = merge_back(&work).unwrap();
        assert_eq!(merged["into"], json!("main"));
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "from the worktree\n"
        );
        std::env::remove_var("FREEHAND_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_rejects_a_leading_dash_branch_name() {
        // test_gitflow.py::test_push_rejects_leading_dash_branch_name
        let dir = tempdir("evil");
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        repo(&cwd, None);
        let evil = cwd.join("evil.sh");
        std::fs::write(&evil, "#!/bin/sh\ntouch PWNED_BY_GITFLOW_PUSH\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        sh(
            &cwd,
            &["update-ref", "refs/heads/--receive-pack=./evil.sh", "HEAD"],
        );
        sh(
            &cwd,
            &[
                "symbolic-ref",
                "HEAD",
                "refs/heads/--receive-pack=./evil.sh",
            ],
        );
        sh(&cwd, &["remote", "add", "origin", "."]);
        let err = push(&cwd, None, None).unwrap_err();
        assert!(
            err.message.contains("Invalid branch name"),
            "{}",
            err.message
        );
        assert!(!cwd.join("PWNED_BY_GITFLOW_PUSH").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn branch_names_are_checked() {
        assert_eq!(branch_name(&json!("  feature/x ")).unwrap(), "feature/x");
        assert_eq!(
            branch_name(&json!("")).unwrap_err().message,
            "Name the branch."
        );
        assert_eq!(
            branch_name(&Value::Null).unwrap_err().message,
            "Name the branch."
        );
        assert_eq!(
            branch_name(&json!("-x")).unwrap_err().message,
            "Invalid branch name."
        );
        assert!(branch_name(&json!("a".repeat(201))).is_err());
    }
}
