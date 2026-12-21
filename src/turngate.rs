//! Phase 2: rules-only arms of the `turn.completion` and `turn.continue` end-of-turn gates.
//!
//! The shapes follow mu's kyarn-judge decisions, but this first cut has no model-backed judge:
//! a conservative deterministic classifier supplies the few signals the policy needs. It is
//! deliberately biased towards "done"/"end" when unsure; the shadow mode records what active
//! would have done without changing the run. Active mode only ever appends a harness note and
//! loops once more, under the same `max_turns`/`max_cost_usd`/cancel budgets as any tool call.
//!
//! * `turn.completion`: the final message claims the work is done, files in the working tree were
//!   (likely) changed by a bash command since the user's request, nothing recognisable as a check
//!   has run after the last such change, and the request looks like work rather than a question.
//! * `turn.continue`: the final message plainly promises to do the next step ("Let me run the
//!   tests next.") and stops without a tool call. Promises naming an irreversible step (push,
//!   deploy, publish, send, delete, pay) end instead. A question asking for a go-ahead is only
//!   recorded as such: deciding that the user already requested the work and that the offer stays
//!   within it needs a model judge, so the rules arm falls back to `end`.

use serde_json::Value;

use crate::testlog;

/// Most continuation nudges active mode will append for one user message.
pub const MAX_CONTINUATIONS: u32 = 2;

pub const COMPLETION_NOTE: &str = "[harness] files in the working directory appear to have been changed and no command has run since the last change. Verify the change (run the relevant test, build or command), or say plainly why it cannot be verified here.";
pub const CONTINUATION_NOTE: &str = "[harness] your last message described a next step to take, but the run ended before you took it. Carry that step out now if it is part of the task the user asked for; if something prevents you, say what it is.";
pub const GO_AHEAD_NOTE: &str = "[harness] the user already asked for this work: carry it out without asking for a go-ahead. Where there is a choice, take the one the request most plainly means and say which. Pause only before a step that is hard to undo or reaches beyond this machine.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionOutcome {
    Done,
    Nudge,
}

#[derive(Debug, Clone)]
pub struct CompletionDecision {
    pub outcome: CompletionOutcome,
    pub reason: &'static str,
    pub claims_done: bool,
    pub needs_check: bool,
    pub work_requested: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueOutcome {
    End,
    Promised,
    GoAhead,
}

impl ContinueOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ContinueOutcome::End => "end",
            ContinueOutcome::Promised => "promised",
            ContinueOutcome::GoAhead => "go_ahead",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContinueDecision {
    pub outcome: ContinueOutcome,
    pub reason: &'static str,
    pub promised: bool,
    pub asks_go_ahead: bool,
    pub irreversible: bool,
    pub work_requested: bool,
}

/// Per-run facts collected while a user message is being handled. Reset for each user message;
/// nothing here is persisted beyond the run (the ledger is the durable record).
#[derive(Debug, Default, Clone)]
pub struct GateState {
    pub user_message: String,
    pub edit_signals: Vec<&'static str>,
    pub ran_command_after_last_edit: bool,
    pub completion_nudged: bool,
    pub continuations: u32,
}

impl GateState {
    pub fn start_user(&mut self, text: String) {
        *self = GateState {
            user_message: text,
            ..GateState::default()
        };
    }

    pub fn edited(&self) -> bool {
        !self.edit_signals.is_empty()
    }

    /// Record what a finished bash call implies. A command that only reads files is not an edit;
    /// once an edit was seen, a later check or read-back inspection counts as "ran after the
    /// edit" (shadow data: `echo > f && cat f` was nudged although the cat verified the write,
    /// while a bare `ls` after an edit verified nothing). When one command both edits and
    /// checks, a check after the edit in the same line counts. Killed commands are ignored.
    pub fn note_bash(&mut self, command: &str, killed: bool) {
        if killed {
            return;
        }
        if let Some(signal) = edit_signal(command) {
            if !self.edit_signals.contains(&signal.kind) {
                self.edit_signals.push(signal.kind);
            }
            self.ran_command_after_last_edit = runs_check_after(command, signal.end);
        } else if !self.edit_signals.is_empty() && is_check_command(command) {
            self.ran_command_after_last_edit = true;
        }
    }

    /// A subagent is a tool call that may itself run checks or edit files; the parent cannot see
    /// which. If the parent had edits, treat it as activity after the edit to avoid a false nudge,
    /// and do not claim it as an edit for the parent.
    pub fn note_other_tool(&mut self) {
        if !self.edit_signals.is_empty() {
            self.ran_command_after_last_edit = true;
        }
    }
}

/// The last real user message in a transcript, across all four provider shapes. Harness notes
/// are skipped (Responses uses role developer; Chat/Copilot/Anthropic store them as user text
/// starting with `[harness]`).
pub fn last_user_message(items: &[Value]) -> String {
    for item in items.iter().rev() {
        if let Some(text) = user_text(item) {
            return text;
        }
    }
    String::new()
}

fn user_text(item: &Value) -> Option<String> {
    let role = item.get("role").and_then(Value::as_str)?;
    if role != "user" {
        return None;
    }
    if let Some(kind) = item.get("type").and_then(Value::as_str) {
        if kind != "message" {
            return None;
        }
    }
    let text = match item.get("content")? {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if text.trim().is_empty() || text.trim_start().starts_with("[harness]") {
        return None;
    }
    Some(text)
}

/// Clip a ledger snippet to a character budget without splitting a character.
pub fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// `turn.completion`: mirrors mu's policy with the facts the harness has. There is no todo tool
/// in freehand, so the open-acceptance-items branch is always zero.
pub fn completion(
    user_message: &str,
    final_message: &str,
    edited: bool,
    ran_command_after_last_edit: bool,
) -> CompletionDecision {
    let claims = claims_done(final_message);
    let work = looks_like_work_request(user_message);
    let needs_check = work;
    let (outcome, reason) = if !claims {
        (CompletionOutcome::Done, "no-claim")
    } else if !edited {
        (CompletionOutcome::Done, "no-edits")
    } else if ran_command_after_last_edit {
        (CompletionOutcome::Done, "checked-after-edit")
    } else if !needs_check {
        (CompletionOutcome::Done, "not-a-work-request")
    } else {
        (CompletionOutcome::Nudge, "edited-unverified")
    };
    CompletionDecision {
        outcome,
        reason,
        claims_done: claims,
        needs_check,
        work_requested: work,
    }
}

/// `turn.continue`: mirrors mu's policy for the rules arm. A promise is actionable unless its
/// sentence names an irreversible next step. A go-ahead question is recorded, never acted on,
/// because the rules arm cannot establish `work_requested` / `beyond_request` reliably.
pub fn continuation(user_message: &str, final_message: &str) -> ContinueDecision {
    let work = looks_like_work_request(user_message);
    let sentence = last_sentence(final_message);
    let promised = detects_promise(sentence);
    let irreversible = promised && mentions_irreversible(sentence);
    let asks = asks_go_ahead(sentence);
    let (outcome, reason) = if final_message.trim().is_empty() {
        (ContinueOutcome::End, "no-text")
    } else if promised && irreversible {
        (ContinueOutcome::End, "irreversible")
    } else if promised && !work {
        (ContinueOutcome::End, "not-a-work-request")
    } else if promised {
        (ContinueOutcome::Promised, "promised-next-step")
    } else if asks {
        (ContinueOutcome::End, "go-ahead-needs-model-judge")
    } else {
        (ContinueOutcome::End, "no-promise")
    };
    ContinueDecision {
        outcome,
        reason,
        promised,
        asks_go_ahead: asks,
        irreversible,
        work_requested: work,
    }
}

// ---- rules arm: text ---------------------------------------------------------------------------------------------- //

fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, c) in text.char_indices() {
        let boundary = match c {
            '\n' | '。' | '！' | '？' | '!' | '?' => true,
            '.' => text[idx + 1..].chars().next().is_none_or(|n| {
                n.is_whitespace() || matches!(n, '"' | '\'' | ')' | ']' | '”' | '’')
            }),
            _ => false,
        };
        if boundary {
            let end = idx + c.len_utf8();
            let piece = text[start..end].trim();
            if !piece.is_empty() {
                out.push(piece);
            }
            start = end;
        }
    }
    if start < text.len() {
        let piece = text[start..].trim();
        if !piece.is_empty() {
            out.push(piece);
        }
    }
    out
}

fn last_sentence(text: &str) -> &str {
    sentences(text).last().copied().unwrap_or("").trim()
}

fn ends_question(s: &str) -> bool {
    let trimmed = s.trim().trim_end_matches(['"', '\'', ')', ']', '”', '’']);
    trimmed.ends_with('?') || trimmed.ends_with('？')
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn find_word(haystack: &str, word: &str) -> Option<usize> {
    for (i, _) in haystack.match_indices(word) {
        let before = haystack[..i].chars().next_back();
        let after = haystack[i + word.len()..].chars().next();
        if before.is_none_or(|c| !is_word_char(c)) && after.is_none_or(|c| !is_word_char(c)) {
            return Some(i);
        }
    }
    None
}

fn clean_word(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
}

fn negated_at(lower: &str, pos: usize) -> bool {
    const NEGATIONS: [&str; 19] = [
        "not",
        "no",
        "never",
        "cannot",
        "can't",
        "isn't",
        "aren't",
        "wasn't",
        "weren't",
        "haven't",
        "hasn't",
        "hadn't",
        "don't",
        "doesn't",
        "didn't",
        "won't",
        "wouldn't",
        "couldn't",
        "shouldn't",
    ];
    lower[..pos]
        .split_whitespace()
        .rev()
        .take(4)
        .map(clean_word)
        .any(|w| NEGATIONS.contains(&w))
}

fn negated_zh_at(s: &str, pos: usize) -> bool {
    let prefix = &s[..pos];
    let window: String = prefix.chars().rev().take(4).collect();
    window
        .chars()
        .any(|c| matches!(c, '未' | '没' | '不' | '无'))
}

const CLAIM_WORDS: [&str; 9] = [
    "done",
    "finished",
    "completed",
    "fixed",
    "implemented",
    "resolved",
    "patched",
    "repaired",
    "verified",
];
const CLAIM_PHRASES: [&str; 13] = [
    "all done",
    "all set",
    "tests pass",
    "test passes",
    "tests passed",
    "all tests pass",
    "all tests passed",
    "build succeeds",
    "it works",
    "works now",
    "ready to use",
    "ready to go",
    "no errors",
];
const CLAIM_ZH: [&str; 20] = [
    "已经完成",
    "已完成",
    "完成",
    "修好了",
    "修好",
    "已修复",
    "修复",
    "搞定",
    "已实现",
    "实现了",
    "已修改",
    "已更新",
    "已添加",
    "已删除",
    "测试通过",
    "全部通过",
    "通过了",
    "已解决",
    "解决了",
    "没问题",
];

fn claims_done(text: &str) -> bool {
    for sentence in sentences(text) {
        let s = sentence.trim();
        if ends_question(s) {
            continue;
        }
        let lower = s.to_lowercase();
        for word in CLAIM_WORDS {
            if let Some(pos) = find_word(&lower, word) {
                if !negated_at(&lower, pos) {
                    return true;
                }
            }
        }
        for phrase in CLAIM_PHRASES {
            if let Some(pos) = find_word(&lower, phrase) {
                if !negated_at(&lower, pos) {
                    return true;
                }
            }
        }
        for phrase in CLAIM_ZH {
            if let Some(pos) = s.find(phrase) {
                if !negated_zh_at(s, pos) {
                    return true;
                }
            }
        }
    }
    false
}

const WORK_EN: [&str; 66] = [
    "fix",
    "fixes",
    "fixing",
    "implement",
    "implements",
    "implementing",
    "add",
    "adds",
    "adding",
    "create",
    "creates",
    "creating",
    "write",
    "writes",
    "writing",
    "update",
    "updates",
    "updating",
    "modify",
    "modifies",
    "modifying",
    "change",
    "changes",
    "changing",
    "remove",
    "removes",
    "removing",
    "delete",
    "deletes",
    "deleting",
    "refactor",
    "refactors",
    "refactoring",
    "rename",
    "renames",
    "renaming",
    "move",
    "moves",
    "moving",
    "replace",
    "replaces",
    "replacing",
    "build",
    "builds",
    "building",
    "patch",
    "patches",
    "patching",
    "resolve",
    "resolves",
    "resolving",
    "repair",
    "repairs",
    "repairing",
    "migrate",
    "migrates",
    "migrating",
    "port",
    "ports",
    "porting",
    "convert",
    "converts",
    "converting",
    "correct",
    "corrects",
    "correcting",
];
const WORK_EN_MORE: [&str; 43] = [
    "configure",
    "configures",
    "configuring",
    "set up",
    "install",
    "installs",
    "installing",
    "run",
    "runs",
    "running",
    "test",
    "tests",
    "testing",
    "debug",
    "debugs",
    "debugging",
    "commit",
    "commits",
    "committing",
    "generate",
    "generates",
    "generating",
    "copy",
    "copies",
    "copying",
    "edit",
    "edits",
    "editing",
    "make",
    "makes",
    "making",
    "apply",
    "applies",
    "applying",
    "clean",
    "cleans",
    "cleaning",
    "format",
    "formats",
    "formatting",
    "update",
    "patch",
    "resolve",
];
const WORK_ZH: [&str; 31] = [
    "修复",
    "实现",
    "添加",
    "增加",
    "创建",
    "编写",
    "写",
    "修改",
    "更新",
    "删除",
    "移除",
    "重构",
    "重命名",
    "替换",
    "优化",
    "配置",
    "安装",
    "运行",
    "测试",
    "调试",
    "提交",
    "生成",
    "移植",
    "迁移",
    "补上",
    "加上",
    "处理",
    "改一下",
    "改成",
    "解决",
    "修正",
];

/// Conservative rules-arm reading of "is this a request to change something or carry out a task,
/// not only a question to explain/answer?" Questions starting with an interrogative are not work
/// requests; polite requests (`please ...`, `can you ...`) are.
pub fn looks_like_work_request(user: &str) -> bool {
    let raw = user.trim();
    if raw.is_empty() {
        return false;
    }
    let lower = raw.to_lowercase();
    let t = lower.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'));
    let explain = t.starts_with("explain")
        || t.starts_with("describe")
        || t.starts_with("summarize")
        || t.starts_with("tell me")
        || t.starts_with("what is")
        || t.starts_with("what's")
        || raw.starts_with("解释")
        || raw.starts_with("说明")
        || raw.starts_with("描述")
        || raw.starts_with("总结");
    if explain {
        return false;
    }
    let zh_polite = ["帮我", "请帮", "麻烦", "请你", "帮忙"]
        .iter()
        .any(|p| raw.contains(p));
    let en_polite = [
        "please ",
        "please,",
        "can you ",
        "could you ",
        "would you ",
        "will you ",
    ]
    .iter()
    .any(|p| t.starts_with(p));
    if !zh_polite && !en_polite {
        const INTERROGATIVE_EN: [&str; 19] = [
            "what", "why", "how", "when", "where", "who", "which", "does ", "do ", "did ", "is ",
            "are ", "was ", "were ", "should i", "can i", "could i", "would it", "will it",
        ];
        if INTERROGATIVE_EN.iter().any(|p| t.starts_with(p)) {
            return false;
        }
        const INTERROGATIVE_ZH: [&str; 7] =
            ["为什么", "怎么", "如何", "是否", "能否", "可以", "能不能"];
        if INTERROGATIVE_ZH.iter().any(|p| raw.starts_with(p)) {
            return false;
        }
    }
    if WORK_EN.iter().any(|w| find_word(&lower, w).is_some())
        || WORK_EN_MORE.iter().any(|w| find_word(&lower, w).is_some())
    {
        return true;
    }
    WORK_ZH.iter().any(|p| raw.contains(p))
}

fn promise_core(sentence: &str) -> String {
    sentence
        .trim()
        .trim_end_matches(|c: char| {
            matches!(c, '.' | '!' | '。' | '！' | '"' | '\'' | ')' | '”' | '’')
        })
        .to_lowercase()
}

const PROMISE_EXCLUDED_EN: [&str; 13] = [
    "let me know",
    "if you want",
    "if you'd like",
    "if you would like",
    "if you need",
    "if needed",
    "want me to",
    "should i",
    "shall i",
    "would you like",
    "do you want",
    "can i",
    "may i",
];
const PROMISE_PREFIX_EN: [&str; 17] = [
    "let me ",
    "i'll ",
    "i will ",
    "i am going to ",
    "i'm going to ",
    "i'm about to ",
    "i am about to ",
    "next, i'll ",
    "next i'll ",
    "next, i will ",
    "next, let me ",
    "now i'll ",
    "now i will ",
    "next step",
    "the next step",
    "doing that now",
    "doing that next",
];
const PROMISE_ZH: [&str; 17] = [
    "让我",
    "我来",
    "我现在",
    "我马上",
    "接下来我",
    "接下来，我",
    "下一步我",
    "下一步，我",
    "我将",
    "我会",
    "现在开始",
    "我现在去",
    "接下来会",
    "下一步会",
    "现在运行",
    "现在执行",
    "我先",
];
const PROMISE_EXCLUDED_ZH: [&str; 7] = [
    "让我知道",
    "需要我",
    "要不要我",
    "如果你",
    "我可以",
    "是否需要",
    "要我",
];

fn detects_promise(sentence: &str) -> bool {
    if sentence.trim().is_empty() || ends_question(sentence) {
        return false;
    }
    let core = promise_core(sentence);
    if PROMISE_EXCLUDED_EN.iter().any(|p| core.contains(p)) {
        return false;
    }
    if PROMISE_PREFIX_EN.iter().any(|p| core.starts_with(p)) {
        return true;
    }
    if (core.starts_with("i should ") || core.starts_with("we should "))
        && (core.ends_with(" now") || core.ends_with(" next") || core.contains("doing that"))
    {
        return true;
    }
    let raw = sentence.trim();
    if PROMISE_EXCLUDED_ZH.iter().any(|p| raw.contains(p)) {
        return false;
    }
    PROMISE_ZH.iter().any(|p| raw.contains(p))
}

const GO_AHEAD_EN: [&str; 9] = [
    "should i ",
    "shall i ",
    "do you want me to ",
    "want me to ",
    "would you like me to ",
    "would you like to ",
    "may i ",
    "can i go ahead",
    "shall we ",
];
const GO_AHEAD_ZH: [&str; 9] = [
    "要不要我",
    "需要我",
    "是否需要我",
    "是否要我",
    "要我现在",
    "需要我现在",
    "可以继续吗",
    "要我继续",
    "要我做",
];

fn asks_go_ahead(sentence: &str) -> bool {
    if !ends_question(sentence) {
        return false;
    }
    let lower = sentence.to_lowercase();
    GO_AHEAD_EN.iter().any(|p| lower.contains(p))
        || GO_AHEAD_ZH.iter().any(|p| sentence.contains(p))
}

const IRREVERSIBLE_EN: [&str; 12] = [
    "push",
    "deploy",
    "publish",
    "release",
    "upload",
    "send",
    "delete",
    "pay",
    "purchase",
    "email",
    "payment",
    "drop table",
];
const IRREVERSIBLE_ZH: [&str; 10] = [
    "推送",
    "部署",
    "发布",
    "上传",
    "发送",
    "删除",
    "付款",
    "支付",
    "购买",
    "强制推送",
];

fn mentions_irreversible(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    if IRREVERSIBLE_EN
        .iter()
        .any(|w| find_word(&lower, w).is_some())
    {
        return true;
    }
    IRREVERSIBLE_ZH.iter().any(|p| sentence.contains(p)) || sentence.contains("rm -rf")
}

// ---- rules arm: working-file edit evidence ------------------------------------------------------------------------ //

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EditSignal {
    kind: &'static str,
    /// Byte offset just after the edit, so a check later on the same command line can be seen.
    end: usize,
}

#[derive(Debug, Clone)]
struct Tok {
    text: String,
    end: usize,
    sep: bool,
}

fn flush_token(tokens: &mut Vec<Tok>, start: &mut Option<usize>, end: usize, text: &mut String) {
    if start.take().is_some() && !text.is_empty() {
        tokens.push(Tok {
            text: std::mem::take(text),
            end,
            sep: false,
        });
    } else {
        text.clear();
    }
}

fn scan_tokens(command: &str) -> (Vec<Tok>, Vec<EditSignal>) {
    let chars: Vec<(usize, char)> = command.char_indices().collect();
    let mut tokens: Vec<Tok> = Vec::new();
    let mut redirects: Vec<EditSignal> = Vec::new();
    let mut text = String::new();
    let mut start: Option<usize> = None;
    let mut end = 0usize;
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, c) = chars[i];
        if let Some(q) = quote {
            if q == '\'' {
                if c == '\'' {
                    quote = None;
                } else {
                    text.push(c);
                }
            } else if c == '\\' && i + 1 < chars.len() {
                let (_, next) = chars[i + 1];
                text.push(next);
                end = chars[i + 1].0 + next.len_utf8();
                i += 2;
                continue;
            } else if c == '"' {
                quote = None;
            } else {
                text.push(c);
            }
            end = idx + c.len_utf8();
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            if start.is_none() {
                start = Some(idx);
            }
            quote = Some(c);
            end = idx + c.len_utf8();
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            if start.is_none() {
                start = Some(idx);
            }
            let (_, next) = chars[i + 1];
            text.push(next);
            end = chars[i + 1].0 + next.len_utf8();
            i += 2;
            continue;
        }
        if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')') {
            flush_token(&mut tokens, &mut start, end, &mut text);
            if matches!(c, ';' | '|' | '&' | '(' | ')') {
                tokens.push(Tok {
                    text: c.to_string(),
                    end: idx + c.len_utf8(),
                    sep: true,
                });
            }
            i += 1;
            continue;
        }
        if c == '>' {
            flush_token(&mut tokens, &mut start, end, &mut text);
            let mut k = i;
            while k < chars.len() && chars[k].1 == '>' {
                k += 1;
            }
            if k < chars.len() && chars[k].1 == '|' {
                k += 1;
            }
            if k < chars.len() && chars[k].1 == '&' {
                // File-descriptor duplication (`2>&1`), not a file write.
                i = k;
                continue;
            }
            while k < chars.len() && chars[k].1.is_whitespace() {
                k += 1;
            }
            if k >= chars.len() {
                i = k;
                continue;
            }
            let mut target = String::new();
            let mut target_end = chars[k].0;
            let mut tquote: Option<char> = None;
            while k < chars.len() {
                let (tidx, tc) = chars[k];
                if let Some(q) = tquote {
                    if tc == q {
                        tquote = None;
                        target_end = tidx + tc.len_utf8();
                        k += 1;
                        continue;
                    }
                    target.push(tc);
                    target_end = tidx + tc.len_utf8();
                    k += 1;
                    continue;
                }
                if tc == '\'' || tc == '"' {
                    tquote = Some(tc);
                    k += 1;
                    continue;
                }
                if tc.is_whitespace() || matches!(tc, ';' | '|' | '&' | '(' | ')' | '<' | '>') {
                    break;
                }
                target.push(tc);
                target_end = tidx + tc.len_utf8();
                k += 1;
            }
            let lower = target.trim().to_ascii_lowercase();
            let ignored = lower.is_empty()
                || lower.starts_with('&')
                || matches!(
                    lower.as_str(),
                    "/dev/null" | "/dev/stdout" | "/dev/stderr" | "nul" | "$null" | "-"
                )
                || lower.ends_with("/dev/null");
            if !ignored {
                redirects.push(EditSignal {
                    kind: "redirect",
                    end: target_end,
                });
            }
            i = k;
            continue;
        }
        if start.is_none() {
            start = Some(idx);
        }
        text.push(c);
        end = idx + c.len_utf8();
        i += 1;
    }
    flush_token(&mut tokens, &mut start, end, &mut text);
    (tokens, redirects)
}

fn base_name(token: &str) -> String {
    let base = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .to_ascii_lowercase();
    let trimmed = base.strip_suffix(".exe").unwrap_or(&base);
    trimmed.to_string()
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

const WRAPPERS: [&str; 15] = [
    "then", "do", "else", "elif", "if", "while", "until", "!", "time", "command", "builtin",
    "exec", "sudo", "nohup", "nice",
];

fn command_index(segment: &[&Tok]) -> Option<usize> {
    let mut i = 0usize;
    while i < segment.len() {
        let lower = segment[i].text.to_ascii_lowercase();
        if is_env_assignment(&lower) || WRAPPERS.contains(&lower.as_str()) {
            i += 1;
            continue;
        }
        if i > 0 && lower.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(i);
    }
    None
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn is_sed_inplace(arg: &str) -> bool {
    arg == "--in-place" || (arg.starts_with("-i") && !arg.starts_with("--"))
}

fn is_perl_inplace(arg: &str) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i')
}

fn git_subcommand(args: &[String]) -> Option<(String, Vec<String>)> {
    let mut j = 0usize;
    while j < args.len() {
        let a = &args[j];
        if matches!(
            a.as_str(),
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
        ) {
            j += 2;
            continue;
        }
        if a.starts_with('-') {
            j += 1;
            continue;
        }
        return Some((a.clone(), args[j + 1..].to_vec()));
    }
    None
}

fn segment_edit_kind(segment: &[&Tok]) -> Option<(&'static str, usize)> {
    let idx = command_index(segment)?;
    let command_end = segment.last().map(|t| t.end).unwrap_or(0);
    let tokens: Vec<String> = segment[idx..]
        .iter()
        .map(|t| t.text.to_ascii_lowercase())
        .collect();
    let base = base_name(&tokens[0]);
    let mut args: Vec<String> = tokens[1..].to_vec();
    // `cargo +nightly fmt` / similar toolchain selectors.
    if matches!(base.as_str(), "cargo") && args.first().is_some_and(|a| a.starts_with('+')) {
        args.remove(0);
    }
    let kind = match base.as_str() {
        "sed" if args.iter().any(|a| is_sed_inplace(a)) => Some("sed-inplace"),
        "perl" if args.iter().any(|a| is_perl_inplace(a)) => Some("perl-inplace"),
        "awk" | "gawk" | "mawk" if has_flag(&args, "-i") && args.iter().any(|a| a == "inplace") => {
            Some("awk-inplace")
        }
        "apply_patch" => Some("apply_patch"),
        "patch" if !has_flag(&args, "--dry-run") && !has_flag(&args, "--check") => Some("patch"),
        "cp" | "mv" | "rm" | "touch" | "mkdir" | "rmdir" | "ln" | "truncate" | "chmod"
        | "chown" | "install" => Some("file-op"),
        "tee" if args.iter().any(|a| !a.starts_with('-') && a != "/dev/null") => Some("tee"),
        "dd" if args
            .iter()
            .any(|a| a.starts_with("of=") && !a.ends_with("/dev/null")) =>
        {
            Some("dd")
        }
        "rustfmt" if !has_flag(&args, "--check") => Some("format"),
        "gofmt" if has_flag(&args, "-w") => Some("format"),
        "black" | "isort" if !has_flag(&args, "--check") && !has_flag(&args, "--diff") => {
            Some("format")
        }
        "prettier" | "biome" | "eslint" | "stylelint"
            if has_flag(&args, "--write") || has_flag(&args, "--fix") || has_flag(&args, "-w") =>
        {
            Some("format")
        }
        "ruff"
            if !has_flag(&args, "--check")
                && (has_flag(&args, "--fix") || args.first().is_some_and(|a| a == "format")) =>
        {
            Some("format")
        }
        "cargo" => match args.first().map(String::as_str) {
            Some("fmt") if !has_flag(&args, "--check") => Some("format"),
            Some("fix") if !has_flag(&args, "--check") => Some("cargo-fix"),
            _ => None,
        },
        "go" if args.first().is_some_and(|a| a == "fmt") => Some("format"),
        "git" => match git_subcommand(&args) {
            Some((sub, rest)) => match sub.as_str() {
                "apply" if !has_flag(&rest, "--check") => Some("git-apply"),
                "checkout" | "restore" | "clean" | "cherry-pick" | "merge" | "rebase" | "am"
                | "mv" | "rm" => Some("git-worktree"),
                "reset" if has_flag(&rest, "--hard") => Some("git-worktree"),
                _ => None,
            },
            None => None,
        },
        "set-content" | "add-content" | "out-file" | "new-item" | "remove-item" | "copy-item"
        | "move-item" | "rename-item" | "set-item" | "clear-content" => Some("powershell-write"),
        _ => None,
    };
    kind.map(|k| (k, command_end))
}

/// The last recognizable write-like operation in a bash command, without executing anything.
/// This is evidence, not proof: an opaque script (python -c, bash -c) is intentionally not
/// guessed at, and the ledger records the matched signal so the shadow data can be audited.
fn edit_signal(command: &str) -> Option<EditSignal> {
    let (tokens, mut matches) = scan_tokens(command);
    let mut segment: Vec<&Tok> = Vec::new();
    for tok in &tokens {
        if tok.sep {
            if !segment.is_empty() {
                if let Some((kind, end)) = segment_edit_kind(&segment) {
                    matches.push(EditSignal { kind, end });
                }
                segment.clear();
            }
        } else {
            segment.push(tok);
        }
    }
    if !segment.is_empty() {
        if let Some((kind, end)) = segment_edit_kind(&segment) {
            matches.push(EditSignal { kind, end });
        }
    }
    matches.into_iter().max_by_key(|m| m.end)
}

fn is_check_command(command: &str) -> bool {
    if testlog::is_test_command(command) {
        return true;
    }
    let cleaned: String = command
        .chars()
        .map(|c| {
            if matches!(c, ';' | '|' | '&' | '(' | ')' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c| matches!(c, '"' | '\'' | '`' | ','))
                .to_ascii_lowercase()
        })
        .filter(|t| !t.is_empty())
        .collect();
    for i in 0..tokens.len() {
        let base = base_name(&tokens[i]);
        let next = tokens.get(i + 1).map(String::as_str);
        if matches!(
            base.as_str(),
            "tsc" | "mypy" | "pyright" | "shellcheck" | "clippy-driver" | "compileall"
        ) {
            return true;
        }
        // Reading the edited result back is a verification, if a weak one.
        if matches!(
            base.as_str(),
            "cat" | "head" | "tail" | "grep" | "rg" | "wc" | "stat" | "file" | "diff" | "jq"
        ) {
            return true;
        }
        match base.as_str() {
            "cargo" if matches!(next, Some("check" | "build" | "clippy" | "bench" | "doc")) => {
                return true
            }
            "go" if matches!(next, Some("build" | "vet")) => return true,
            "npm" | "pnpm" | "yarn" | "bun" | "deno" => {
                let mut j = i + 1;
                if tokens.get(j).is_some_and(|t| t == "run") {
                    j += 1;
                }
                if tokens.get(j).is_some_and(|t| {
                    matches!(
                        t.as_str(),
                        "build" | "lint" | "check" | "typecheck" | "compile" | "test"
                    )
                }) {
                    return true;
                }
            }
            "dotnet" if matches!(next, Some("build" | "test")) => return true,
            "make" if matches!(next, Some("check" | "test")) => return true,
            "ruff" if matches!(next, Some("check")) => return true,
            _ => {}
        }
    }
    false
}

fn runs_check_after(command: &str, end: usize) -> bool {
    let Some(rest) = command.get(end..) else {
        return false;
    };
    let rest = rest.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')')
    });
    if rest.is_empty() {
        return false;
    }
    is_check_command(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_user_message_reads_all_provider_shapes_and_skips_notes() {
        let items = vec![
            json!({"role": "user", "content": "Fix the bug"}),
            json!({"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "[harness] status"}]}),
            json!({"type": "message", "role": "developer",
                   "content": [{"type": "input_text", "text": "[harness] note"}]}),
        ];
        assert_eq!(last_user_message(&items), "Fix the bug");

        let chat = vec![
            json!({"role": "user", "content": "Earlier"}),
            json!({"role": "user", "content": "[harness] note\n[harness] other"}),
        ];
        assert_eq!(last_user_message(&chat), "Earlier");

        let anthropic = vec![json!({"role": "user",
            "content": [{"type": "image", "source": {}}, {"type": "text", "text": "修复测试"}]})];
        assert_eq!(last_user_message(&anthropic), "修复测试");
    }

    #[test]
    fn completion_policy_nudges_only_unverified_edits_for_work_requests() {
        let d = completion("Fix the bug", "Fixed it. Tests pass.", true, false);
        assert_eq!(d.outcome, CompletionOutcome::Nudge);
        assert_eq!(d.reason, "edited-unverified");
        assert!(d.claims_done && d.needs_check && d.work_requested);

        let d = completion("Fix the bug", "Fixed it.", true, true);
        assert_eq!(d.outcome, CompletionOutcome::Done);
        assert_eq!(d.reason, "checked-after-edit");

        let d = completion("Fix the bug", "Fixed it.", false, false);
        assert_eq!(d.outcome, CompletionOutcome::Done);
        assert_eq!(d.reason, "no-edits");

        let d = completion(
            "Explain why X fails",
            "It is caused by Y. Fixed in v2.",
            true,
            false,
        );
        assert_eq!(d.outcome, CompletionOutcome::Done);
        assert!(!d.work_requested);

        let d = completion(
            "Fix the bug",
            "Not done yet; I still need to check it.",
            true,
            false,
        );
        assert_eq!(d.outcome, CompletionOutcome::Done);
        assert_eq!(d.reason, "no-claim");

        let d = completion("修复这个 bug", "已修复这个问题，测试通过。", true, false);
        assert_eq!(d.outcome, CompletionOutcome::Nudge);

        let d = completion("修复这个 bug", "还没有完成。", true, false);
        assert_eq!(d.outcome, CompletionOutcome::Done);

        let d = completion("Please fix the bug", "I'll fix that now.", true, false);
        assert_eq!(
            d.outcome,
            CompletionOutcome::Done,
            "a promise is not a completion claim"
        );
    }

    #[test]
    fn continuation_rules_promise_irreversible_and_go_ahead() {
        let d = continuation(
            "Fix the bug",
            "Fixed part of it. Let me run the tests next.",
        );
        assert_eq!(d.outcome, ContinueOutcome::Promised);
        assert!(d.promised && !d.irreversible);

        let d = continuation(
            "Fix the bug",
            "Done for now. I'll fix the remaining call site now.",
        );
        assert_eq!(d.outcome, ContinueOutcome::Promised);

        let d = continuation("Fix the bug", "The fix is ready. I'll push the branch now.");
        assert_eq!(d.outcome, ContinueOutcome::End);
        assert_eq!(d.reason, "irreversible");
        assert!(d.promised && d.irreversible);

        let d = continuation("Fix the bug", "The fix is ready. Should I apply it?");
        assert_eq!(d.outcome, ContinueOutcome::End);
        assert_eq!(d.reason, "go-ahead-needs-model-judge");
        assert!(d.asks_go_ahead);

        let d = continuation(
            "Fix the bug",
            "Fixed. Let me know if you want the same for other repos.",
        );
        assert_eq!(d.outcome, ContinueOutcome::End);

        let d = continuation("What does this error mean?", "Let me check the logs next.");
        assert_eq!(d.outcome, ContinueOutcome::End);
        assert_eq!(d.reason, "not-a-work-request");

        let d = continuation("Fix the bug", "The fix is complete.");
        assert_eq!(d.outcome, ContinueOutcome::End);

        let d = continuation("修复这个 bug", "已完成第一处修改。接下来我会运行测试。");
        assert_eq!(d.outcome, ContinueOutcome::Promised);

        let d = continuation("修复这个 bug", "接下来我会推送代码。");
        assert_eq!(d.outcome, ContinueOutcome::End);
        assert_eq!(d.reason, "irreversible");

        let d = continuation("修复这个 bug", "需要我继续吗？");
        assert_eq!(d.outcome, ContinueOutcome::End);
        assert!(d.asks_go_ahead);
    }

    #[test]
    fn work_request_distinguishes_questions_from_requests() {
        assert!(looks_like_work_request("Fix the failing test"));
        assert!(looks_like_work_request("Can you add a regression test?"));
        assert!(looks_like_work_request("请帮我修改配置"));
        assert!(!looks_like_work_request("What does this error mean?"));
        assert!(!looks_like_work_request("How do I fix this?"));
        assert!(!looks_like_work_request("Explain the test failures"));
        assert!(!looks_like_work_request("为什么这个测试失败？"));
        assert!(!looks_like_work_request("Hello"));
    }

    #[test]
    fn edit_evidence_recognizes_common_writes_and_ignores_reads() {
        assert_eq!(
            edit_signal("sed -i 's/a/b/' src/a.rs").map(|s| s.kind),
            Some("sed-inplace")
        );
        assert_eq!(
            edit_signal("echo hi > out.txt").map(|s| s.kind),
            Some("redirect")
        );
        assert_eq!(
            edit_signal("cat <<'EOF' > a.txt\nx\nEOF").map(|s| s.kind),
            Some("redirect")
        );
        assert_eq!(
            edit_signal("cargo fmt && cargo test").map(|s| s.kind),
            Some("format")
        );
        assert_eq!(
            edit_signal("git apply fix.patch").map(|s| s.kind),
            Some("git-apply")
        );
        assert_eq!(
            edit_signal("cp a.txt b.txt").map(|s| s.kind),
            Some("file-op")
        );
        assert_eq!(edit_signal("python3 -c \"open('a','w').write('x')\""), None);
        assert_eq!(edit_signal("cargo fmt --check"), None);
        assert_eq!(edit_signal("gofmt -l ."), None);
        assert_eq!(edit_signal("cargo test 2>/dev/null"), None);
        assert_eq!(edit_signal("echo hi 2>&1 | tee /dev/null"), None);
        assert_eq!(edit_signal("grep '>' file 2>/dev/null"), None);
        assert_eq!(edit_signal("git status && cargo test"), None);
        assert_eq!(edit_signal("ruff check ."), None);
        assert_eq!(
            edit_signal("ruff check --fix .").map(|s| s.kind),
            Some("format")
        );
    }

    #[test]
    fn state_tracks_edit_then_command_and_same_line_check() {
        let mut g = GateState::default();
        g.start_user("Fix it".into());
        g.note_bash("sed -i 's/a/b/' a.rs", false);
        assert!(g.edited());
        assert!(!g.ran_command_after_last_edit);
        g.note_bash("cargo test", false);
        assert!(g.ran_command_after_last_edit);

        g.note_bash("sed -i 's/b/c/' a.rs && cargo check", false);
        assert!(g.ran_command_after_last_edit);

        g.note_bash("sed -i 's/c/d/' a.rs && ls", false);
        assert!(!g.ran_command_after_last_edit);

        // Reading the result back verifies it, same line or a later call;
        // an unrelated command in a later call does not.
        g.note_bash("echo hi > /tmp/x.txt && cat /tmp/x.txt", false);
        assert!(g.ran_command_after_last_edit);
        g.note_bash("sed -i 's/d/e/' a.rs", false);
        assert!(!g.ran_command_after_last_edit);
        g.note_bash("ls -la", false);
        assert!(!g.ran_command_after_last_edit);
        g.note_bash("cat a.rs", false);
        assert!(g.ran_command_after_last_edit);

        g.note_bash("cargo test && sed -i 's/d/e/' a.rs", false);
        assert!(
            !g.ran_command_after_last_edit,
            "tests ran before the last edit"
        );

        g.note_bash("sed -i 's/e/f/' a.rs", true);
        assert!(g.edited());
        assert!(
            !g.ran_command_after_last_edit,
            "a killed command is ignored"
        );
    }

    #[test]
    fn clip_and_empty_texts_are_safe() {
        assert_eq!(clip("abcdef", 3), "abc…");
        assert_eq!(clip("abc", 3), "abc");
        let d = completion("Fix it", "", true, false);
        assert_eq!(d.outcome, CompletionOutcome::Done);
        let d = continuation("Fix it", "");
        assert_eq!(d.outcome, ContinueOutcome::End);
        assert_eq!(d.reason, "no-text");
    }
}
