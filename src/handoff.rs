//! Model-context handoff (P0): authoritative source history + per-target projection.
//!
//! Spec: MODEL-CONTEXT-HANDOFF-TASK (user upload, baseline f490325; line anchors
//! re-based on 2fbec8d). P0 closes the interface only: types, a pure projector
//! with field-level diagnostics, history operations, source/turn anchors and an
//! explicit request purpose. Nothing here is wired into the real switch entry
//! points yet (switch_api / control / ui are untouched); commit/recover are
//! explicit stubs that report `NotWiredP0` instead of pretending to transact.
//! P1 adds the persisted `.state/handoff/` commit protocol, P2 wires Web/TUI.
//!
//! Invariants carried by these types:
//! - `spans` are immutable native material; `active_order` alone decides the
//!   active context of a revision. Projection never rewrites a span, and a
//!   target view is never converted back into source history.
//! - Unknown content fails closed (`Severity::Blocking`); private reasoning /
//!   continuation / cache identifiers are `ProtocolOnly` and replay verbatim
//!   only for a route the caller has proven compatible (exact route match).
//! - Tool calls and results project as a group with stable, collision-free ID
//!   remapping; an unpaired call/result is blocking, never repaired by
//!   inventing input or output.

// P0: interface + fixtures only, wiring lands in P1/P2 (dead_code allowed in main.rs).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::providers;

/// The four registered transcript formats. Copilot shares the Chat shape but
/// is a distinct format: shape equality is not route-capability equality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeFormat {
    OpenaiResponses,
    OpenaiChat,
    Anthropic,
    Copilot,
    /// Imported legacy history whose origin cannot be established. Never
    /// inferred from the current model setting; nothing in it is assumed
    /// portable (private fields are not replayed, unknown items block).
    Unknown,
}

impl NativeFormat {
    pub fn from_provider_name(name: &str) -> Self {
        match name {
            providers::RESPONSES => Self::OpenaiResponses,
            providers::CHAT => Self::OpenaiChat,
            providers::ANTHROPIC => Self::Anthropic,
            providers::COPILOT => Self::Copilot,
            _ => Self::Unknown,
        }
    }

    pub fn provider_name(self) -> Option<&'static str> {
        match self {
            Self::OpenaiResponses => Some(providers::RESPONSES),
            Self::OpenaiChat => Some(providers::CHAT),
            Self::Anthropic => Some(providers::ANTHROPIC),
            Self::Copilot => Some(providers::COPILOT),
            Self::Unknown => None,
        }
    }
}

/// Identity of one concrete route: gateway API, model, endpoint and bridge.
/// Only non-secret identifiers belong here — never a token, an Authorization
/// value, or a URL carrying credentials (see `validate`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteKey {
    pub provider: String,
    pub model: String,
    /// Non-secret endpoint identity (host / gateway route name), not a URL
    /// with credentials or query secrets.
    pub endpoint_identity: String,
    /// e.g. `copilot-sdk` when a bridge subprocess fronts the API.
    pub bridge_kind: Option<String>,
}

impl RouteKey {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_identity: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            endpoint_identity: endpoint_identity.into(),
            bridge_kind: None,
        }
    }

    pub fn format(&self) -> NativeFormat {
        NativeFormat::from_provider_name(&self.provider)
    }

    /// Reject anything that looks like a secret so a RouteKey can be persisted
    /// and logged. This is a guard rail, not a secret scanner.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("provider", &self.provider),
            ("model", &self.model),
            ("endpoint_identity", &self.endpoint_identity),
        ] {
            if value.trim().is_empty() {
                return Err(format!("route {field} is empty"));
            }
            let lower = value.to_ascii_lowercase();
            if value.contains('@')
                || value.contains('?')
                || lower.contains("authorization")
                || lower.contains("bearer ")
                || lower.contains("api_key")
                || lower.contains("apikey")
                || lower.contains("token=")
                || lower.contains("sk-")
            {
                return Err(format!("route {field} looks like it carries a secret"));
            }
        }
        Ok(())
    }
}

/// Where a span's items were natively produced. `route: None` means the
/// producing route is unknown (legacy import); private protocol fields from
/// such a span are never replayed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub native_format: NativeFormat,
    pub route: Option<RouteKey>,
}

impl Origin {
    pub fn unknown() -> Self {
        Self {
            native_format: NativeFormat::Unknown,
            route: None,
        }
    }
}

pub type SpanId = u64;

/// One raw native item. `serde_json` is built with `preserve_order`, so field
/// order and unknown fields survive; numbers keep serde_json's representation
/// (no arbitrary-precision feature — enabling it would change serialization
/// app-wide and is out of P0 scope).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RawJson(pub Value);

impl RawJson {
    pub fn new(value: Value) -> Self {
        Self(value)
    }
    pub fn as_value(&self) -> &Value {
        &self.0
    }
    pub fn into_value(self) -> Value {
        self.0
    }
}

impl From<Value> for RawJson {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

/// A run of adjacent native items from one origin. Immutable once recorded:
/// edits, deletions and compaction change `active_order`/`overlays`, never a
/// span's items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeSpan {
    pub id: SpanId,
    pub origin: Origin,
    pub items: Vec<RawJson>,
}

/// Stable reference to one native item inside a span.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceRef {
    pub span_id: SpanId,
    pub item_index: usize,
}

impl SourceRef {
    pub fn new(span_id: SpanId, item_index: usize) -> Self {
        Self {
            span_id,
            item_index,
        }
    }
}

/// Typed overlay on top of immutable spans (explicit edits and route-scoped
/// suppression). Send-view transforms (forget/CCR placeholders) are *not*
/// overlays; they never touch authoritative history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Overlay {
    /// One explicitly edited block (or whole item when `block_index` is
    /// None). Unmodified source fields stay in the span; only the amended
    /// block is replaced at projection time. Ambiguous block ownership must
    /// stop the import/commit rather than guess (P1 boundary).
    AmendedBlock {
        source: SourceRef,
        block_index: Option<usize>,
        replacement: RawJson,
    },
    /// Removed from the active context without deleting source material.
    Deactivated { source: SourceRef },
    /// API-rejection stripping (image/reasoning) remembered per route: the
    /// same route keeps suppressing across restarts/reprojection, a
    /// different route re-runs compatibility checks on the source material.
    SuppressedForRoute {
        route: RouteKey,
        source: SourceRef,
        block_index: Option<usize>,
    },
}

/// Binds a native tool result to an existing forget/CCR decision by stable
/// source identity, so a remapped target tool ID cannot resurrect a
/// placeholder result or misattribute a new result to an old decision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyBinding {
    pub source: SourceRef,
    pub policy: PolicyKind,
    /// Opaque identifier of the existing decision (archive key / ledger id).
    pub decision_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    Forget,
    Ccr,
}

/// Versioned authoritative active history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryV1 {
    pub version: u32,
    pub revision: u64,
    pub parent: Option<u64>,
    pub spans: Vec<NativeSpan>,
    /// The active context of this revision, in order. Projection traverses
    /// only these references — never all spans.
    pub active_order: Vec<SourceRef>,
    pub overlays: Vec<Overlay>,
    pub policy_bindings: Vec<PolicyBinding>,
}

impl HistoryV1 {
    pub fn new() -> Self {
        Self {
            version: 1,
            revision: 0,
            parent: None,
            spans: Vec::new(),
            active_order: Vec::new(),
            overlays: Vec::new(),
            policy_bindings: Vec::new(),
        }
    }

    pub fn span(&self, id: SpanId) -> Option<&NativeSpan> {
        self.spans.iter().find(|s| s.id == id)
    }

    pub fn item(&self, source: SourceRef) -> Option<&RawJson> {
        self.span(source.span_id)?.items.get(source.item_index)
    }

    pub fn origin_of(&self, source: SourceRef) -> Option<&Origin> {
        self.span(source.span_id).map(|s| &s.origin)
    }

    fn next_span_id(&self) -> SpanId {
        self.spans.iter().map(|s| s.id).max().map_or(1, |m| m + 1)
    }

    /// Structural invariants. A history that fails these must not be
    /// projected, committed or migrated over.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("unsupported history version {}", self.version));
        }
        let mut ids = HashSet::new();
        for span in &self.spans {
            if !ids.insert(span.id) {
                return Err(format!("duplicate span id {}", span.id));
            }
            if let Some(route) = &span.origin.route {
                route.validate()?;
            }
        }
        let mut active = HashSet::new();
        for source in &self.active_order {
            if self.item(*source).is_none() {
                return Err(format!("active_order references missing item {source:?}"));
            }
            if !active.insert(*source) {
                return Err(format!("active_order repeats item {source:?}"));
            }
        }
        for overlay in &self.overlays {
            let source = match overlay {
                Overlay::AmendedBlock { source, .. }
                | Overlay::Deactivated { source }
                | Overlay::SuppressedForRoute { source, .. } => *source,
            };
            if self.item(source).is_none() {
                return Err(format!("overlay references missing item {source:?}"));
            }
        }
        for binding in &self.policy_bindings {
            if self.item(binding.source).is_none() {
                return Err(format!(
                    "policy binding references missing item {:?}",
                    binding.source
                ));
            }
        }
        Ok(())
    }
}

impl Default for HistoryV1 {
    fn default() -> Self {
        Self::new()
    }
}

/// How one source field/block was classified for a target route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldClass {
    /// Fully expressed in the target projection.
    Translated,
    /// Provider-private protocol state: kept in the source, not sent.
    ProtocolOnly,
    /// Substantive or unknown content the target cannot express: the switch
    /// must be refused and the old model kept.
    Blocking,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    ProtocolOnly,
    Blocking,
}

impl From<Severity> for FieldClass {
    fn from(severity: Severity) -> Self {
        match severity {
            Severity::ProtocolOnly => FieldClass::ProtocolOnly,
            Severity::Blocking => FieldClass::Blocking,
        }
    }
}

/// One non-translated field/block. Diagnostics carry kind and counts only —
/// never reasoning text, attachment content or credentials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Omission {
    pub span_id: SpanId,
    pub item_index: usize,
    pub block_index: Option<usize>,
    pub field_kind: String,
    pub severity: Severity,
    pub reason_code: String,
}

impl Omission {
    fn new(
        source: SourceRef,
        block_index: Option<usize>,
        field_kind: impl Into<String>,
        severity: Severity,
        reason_code: impl Into<String>,
    ) -> Self {
        Self {
            span_id: source.span_id,
            item_index: source.item_index,
            block_index,
            field_kind: field_kind.into(),
            severity,
            reason_code: reason_code.into(),
        }
    }

    pub fn source(&self) -> SourceRef {
        SourceRef::new(self.span_id, self.item_index)
    }
}

/// Which user turn a source item belongs to (spec 7.2): items before the
/// first user turn are session preamble; items before a user-turn start
/// belong to the previous turn; from a start up to the next start (including
/// omitted reasoning) belongs to that turn. Zero-projection items still get
/// a boundary entry, so rewind/fork keep a whole source segment together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnAnchor {
    Preamble,
    Turn {
        turn_index: usize,
        first_source: SourceRef,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryEntry {
    pub source: SourceRef,
    pub turn: TurnAnchor,
}

/// A target-format view generated from authoritative history. `source_map[i]`
/// lists the source items projection item `i` came from (split: one source
/// in several entries; merge: several sources in one entry).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Projection {
    pub items: Vec<Value>,
    pub source_map: Vec<Vec<SourceRef>>,
    pub boundary_map: Vec<BoundaryEntry>,
    pub omissions: Vec<Omission>,
    /// Conservative local estimate for the projected items only. Not a
    /// server guarantee and not a budget decision (system/tools/reserve are
    /// added by the P2 preflight against the real next request).
    pub usage_estimate: u64,
}

impl Projection {
    pub fn blocking(&self) -> impl Iterator<Item = &Omission> {
        self.omissions
            .iter()
            .filter(|o| o.severity == Severity::Blocking)
    }

    pub fn has_blocking(&self) -> bool {
        self.blocking().next().is_some()
    }

    pub fn protocol_only_count(&self) -> usize {
        self.omissions
            .iter()
            .filter(|o| o.severity == Severity::ProtocolOnly)
            .count()
    }
}

/// Runtime state a committed switch must reset or route-scope (spec 9.2).
/// P0 records the plan; P2 applies it. Cumulative session statistics and
/// journal events are deliberately not reset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResetPlan {
    pub clear_last_wire: bool,
    pub clear_cache_association: bool,
    pub clear_keepalive: bool,
    pub rebind_bridge: bool,
    pub clear_usage_baseline: bool,
    pub clear_request_ends: bool,
    /// Capability-failure memory (ws_off / no_stream_options) is scoped to
    /// the route that earned it, not cleared globally.
    pub scope_capability_memory_to_route: bool,
    /// Index-based caches (fold/compact-suggest/memory cursors) re-anchor to
    /// source/turn identity or invalidate; user-turn identity is preserved.
    pub reanchor_index_caches: bool,
}

impl Default for ResetPlan {
    fn default() -> Self {
        Self {
            clear_last_wire: true,
            clear_cache_association: true,
            clear_keepalive: true,
            rebind_bridge: true,
            clear_usage_baseline: true,
            clear_request_ends: true,
            scope_capability_memory_to_route: true,
            reanchor_index_caches: true,
        }
    }
}

/// A pure switch plan: everything decided before any I/O. `next_config` is
/// the already-resolved target configuration with secrets stripped by the
/// caller; `plan_switch` refuses config that still carries secret-looking
/// keys so a plan can be logged/persisted safely.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwitchPlan {
    pub from: Option<RouteKey>,
    pub to: RouteKey,
    pub base_revision: u64,
    pub next_config: Value,
    pub projection: Projection,
    pub reset_plan: ResetPlan,
}

/// Why a request is being made. Auxiliary requests (one-shot, compaction,
/// judge) use only their given input: they must not expand authoritative
/// history, advance revision, create spans or pollute mappings/last-good.
/// P0 is type-level only; the call-site wiring lands in P1/P2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    Conversation,
    OneShot,
    Compaction,
    Judge,
}

impl RequestPurpose {
    /// Only a conversation turn may append native history / advance revision.
    pub fn may_advance_history(self) -> bool {
        matches!(self, Self::Conversation)
    }
}

// ---- history operations (spec 7.1) --------------------------------------------------------------- //

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertPosition {
    AtStart,
    AtEnd,
    Before(SourceRef),
    After(SourceRef),
}

/// Explicit history mutations. Each applied operation produces a new revision;
/// spans are only ever appended to, never rewritten. Temporary send-view
/// transforms (forget/CCR) do not generate operations.
#[derive(Clone, Debug, PartialEq)]
pub enum HistoryOp {
    /// New native content (target model's output, explicit edit, harness
    /// repair) appended as a fresh span at the end of the active context.
    AppendNative { origin: Origin, items: Vec<RawJson> },
    /// Native content inserted mid-history (e.g. missing-tool repair).
    InsertNative {
        position: InsertPosition,
        origin: Origin,
        items: Vec<RawJson>,
    },
    /// Amend explicitly edited blocks only (e.g. a note appended inside the
    /// last Anthropic item — length unchanged, still a history change).
    AmendMappedBlocks {
        source: SourceRef,
        block_index: Option<usize>,
        replacement: RawJson,
    },
    /// Remove a contiguous active range (rewind cutoff, compaction prefix).
    /// Source material stays in spans; it just leaves the active context.
    DeactivateRange { start: usize, end: usize },
    /// Replace the whole active selection (compaction commit keeps the kept
    /// suffix's sources; the summary itself arrives via AppendNative /
    /// InsertNative as its own span).
    ReplaceActive { active_order: Vec<SourceRef> },
    /// Remember API-rejection stripping for one route only.
    SuppressForRoute {
        route: RouteKey,
        source: SourceRef,
        block_index: Option<usize>,
    },
}

/// Apply one operation, returning the next revision. Pure: the input history
/// is untouched, so a failed commit can simply drop the result.
pub fn apply_op(history: &HistoryV1, op: HistoryOp) -> Result<HistoryV1, String> {
    history.validate()?;
    let mut next = history.clone();
    next.parent = Some(history.revision);
    next.revision = history.revision + 1;
    match op {
        HistoryOp::AppendNative { origin, items } => {
            let refs = push_span(&mut next, origin, items);
            next.active_order.extend(refs);
        }
        HistoryOp::InsertNative {
            position,
            origin,
            items,
        } => {
            let at = match position {
                InsertPosition::AtStart => 0,
                InsertPosition::AtEnd => next.active_order.len(),
                InsertPosition::Before(source) => next
                    .active_order
                    .iter()
                    .position(|s| *s == source)
                    .ok_or_else(|| format!("insert anchor {source:?} is not active"))?,
                InsertPosition::After(source) => {
                    next.active_order
                        .iter()
                        .position(|s| *s == source)
                        .ok_or_else(|| format!("insert anchor {source:?} is not active"))?
                        + 1
                }
            };
            let refs = push_span(&mut next, origin, items);
            for (offset, source) in refs.into_iter().enumerate() {
                next.active_order.insert(at + offset, source);
            }
        }
        HistoryOp::AmendMappedBlocks {
            source,
            block_index,
            replacement,
        } => {
            if next.item(source).is_none() {
                return Err(format!("amend target {source:?} does not exist"));
            }
            next.overlays.push(Overlay::AmendedBlock {
                source,
                block_index,
                replacement,
            });
        }
        HistoryOp::DeactivateRange { start, end } => {
            if start > end || end > next.active_order.len() {
                return Err(format!(
                    "deactivate range {start}..{end} outside active history of {}",
                    next.active_order.len()
                ));
            }
            let removed: Vec<SourceRef> = next.active_order.drain(start..end).collect();
            for source in removed {
                next.overlays.push(Overlay::Deactivated { source });
            }
        }
        HistoryOp::ReplaceActive { active_order } => {
            next.active_order = active_order;
        }
        HistoryOp::SuppressForRoute {
            route,
            source,
            block_index,
        } => {
            route.validate()?;
            if next.item(source).is_none() {
                return Err(format!("suppress target {source:?} does not exist"));
            }
            next.overlays.push(Overlay::SuppressedForRoute {
                route,
                source,
                block_index,
            });
        }
    }
    next.validate()?;
    Ok(next)
}

fn push_span(history: &mut HistoryV1, origin: Origin, items: Vec<RawJson>) -> Vec<SourceRef> {
    let id = history.next_span_id();
    let refs = (0..items.len()).map(|i| SourceRef::new(id, i)).collect();
    history.spans.push(NativeSpan { id, origin, items });
    refs
}

// ---- source / turn anchors and boundary map (spec 7.2) ------------------------------------------- //

/// Is this native item the start of a user turn? Tool results carried in a
/// user-role message are not a new turn.
fn is_user_turn_start(format: NativeFormat, item: &Value) -> bool {
    let role = item.get("role").and_then(Value::as_str);
    let ty = item.get("type").and_then(Value::as_str);
    match format {
        NativeFormat::OpenaiResponses => ty == Some("message") && role == Some("user"),
        NativeFormat::Anthropic => {
            if role != Some("user") {
                return false;
            }
            match item.get("content") {
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) != Some("tool_result")),
                Some(Value::String(s)) => !s.is_empty(),
                _ => false,
            }
        }
        NativeFormat::OpenaiChat | NativeFormat::Copilot => role == Some("user"),
        NativeFormat::Unknown => role == Some("user"),
    }
}

/// Boundary ownership for every active source item, including items that
/// project to nothing (private reasoning, suppressed blocks).
pub fn boundary_map(history: &HistoryV1) -> Vec<BoundaryEntry> {
    let mut out = Vec::with_capacity(history.active_order.len());
    let mut current: Option<TurnAnchor> = None;
    let mut turn_index = 0usize;
    for source in &history.active_order {
        let format = history
            .origin_of(*source)
            .map(|o| o.native_format)
            .unwrap_or(NativeFormat::Unknown);
        let item = history.item(*source).map(|r| r.as_value());
        if item.is_some_and(|v| is_user_turn_start(format, v)) {
            current = Some(TurnAnchor::Turn {
                turn_index,
                first_source: *source,
            });
            turn_index += 1;
        }
        out.push(BoundaryEntry {
            source: *source,
            turn: current.unwrap_or(TurnAnchor::Preamble),
        });
    }
    out
}

/// The user-turn anchors in order (stable replacement for `items.len()`
/// message points; old records keep their legacy fields until P1 wiring).
pub fn turn_anchors(history: &HistoryV1) -> Vec<TurnAnchor> {
    let mut seen = Vec::new();
    for entry in boundary_map(history) {
        if let TurnAnchor::Turn { .. } = entry.turn {
            if !seen.contains(&entry.turn) {
                seen.push(entry.turn);
            }
        }
    }
    seen
}

// ---- pure plan vs I/O commit/recover (P0: commit/recover are stubs) ------------------------------ //

#[derive(Clone, Debug, Default)]
pub struct ProjectionOptions {
    /// Routes the caller has *proven* compatible for private-state replay
    /// (same API, route and request conditions). Private fields replay
    /// verbatim only when the span's origin route equals the target route
    /// and that route is listed here. Same format alone never suffices.
    pub proven_private_replay: Vec<RouteKey>,
    /// Whether the target is known to accept image parts. Unknown capability
    /// is not assumed: with this false, an image is blocking.
    pub target_supports_images: bool,
}

#[derive(Debug)]
pub enum PlanError {
    InvalidHistory(String),
    InvalidRoute(String),
    SecretInConfig(String),
    /// Substantive/unknown content the target cannot express. The caller
    /// keeps the old model and reports reasons (kind/count, no content).
    Blocking(Vec<Omission>),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHistory(e) => write!(f, "invalid history: {e}"),
            Self::InvalidRoute(e) => write!(f, "invalid route: {e}"),
            Self::SecretInConfig(k) => {
                write!(f, "next_config still carries a secret-looking key: {k}")
            }
            Self::Blocking(omissions) => write!(
                f,
                "target cannot express {} item(s)/field(s); first: {} ({})",
                omissions.len(),
                omissions
                    .first()
                    .map(|o| o.field_kind.as_str())
                    .unwrap_or(""),
                omissions
                    .first()
                    .map(|o| o.reason_code.as_str())
                    .unwrap_or("")
            ),
        }
    }
}

impl std::error::Error for PlanError {}

fn secret_key_in(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let lower = key.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "api_key" | "apikey" | "token" | "authorization" | "password" | "secret"
                ) || lower.ends_with("_api_key")
                    || lower.ends_with("_token")
                {
                    return Some(key.clone());
                }
                if let Some(found) = secret_key_in(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(secret_key_in),
        _ => None,
    }
}

/// Pure planning: project authoritative history onto the target route and
/// refuse (without touching anything) when substantive content cannot be
/// expressed. Budget/window checks against the real next request are P2;
/// this plan carries the projection's usage estimate for that preflight.
pub fn plan_switch(
    history: &HistoryV1,
    from: Option<RouteKey>,
    to: RouteKey,
    next_config: Value,
    options: &ProjectionOptions,
) -> Result<SwitchPlan, PlanError> {
    history.validate().map_err(PlanError::InvalidHistory)?;
    to.validate().map_err(PlanError::InvalidRoute)?;
    if let Some(from) = &from {
        from.validate().map_err(PlanError::InvalidRoute)?;
    }
    if to.format() == NativeFormat::Unknown {
        return Err(PlanError::InvalidRoute(format!(
            "unknown provider format: {}",
            to.provider
        )));
    }
    if let Some(key) = secret_key_in(&next_config) {
        return Err(PlanError::SecretInConfig(key));
    }
    let projection = project(history, &to, options);
    if projection.has_blocking() {
        return Err(PlanError::Blocking(
            projection.blocking().cloned().collect(),
        ));
    }
    Ok(SwitchPlan {
        from,
        to,
        base_revision: history.revision,
        next_config,
        projection,
        reset_plan: ResetPlan::default(),
    })
}

/// I/O side of a switch. P0 defines the interface only: the staging /
/// manifest / HEAD commit protocol and mirror recovery land in P1, and the
/// stub below says so instead of simulating a transaction.
pub trait HandoffStore {
    fn commit(&self, session_dir: &Path, plan: &SwitchPlan) -> Result<u64, HandoffIoError>;
    fn recover(&self, session_dir: &Path) -> Result<RecoverOutcome, HandoffIoError>;
}

#[derive(Clone, Debug, PartialEq)]
pub enum RecoverOutcome {
    /// No committed handoff record; the session stays on its current route.
    NoRecord,
    /// A committed revision whose mirrors are consistent.
    Consistent { revision: u64 },
    /// Committed but mirrors incomplete: block the next turn until recovery
    /// finishes; never report this as "switched back".
    CommittedPendingRecovery { revision: u64 },
}

#[derive(Debug)]
pub enum HandoffIoError {
    /// P0 placeholder: persistence is not wired yet.
    NotWiredP0,
    Io(String),
    RevisionConflict {
        expected: u64,
        found: u64,
    },
}

impl std::fmt::Display for HandoffIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWiredP0 => {
                write!(
                    f,
                    "handoff persistence is not wired yet (P0 interface only)"
                )
            }
            Self::Io(e) => write!(f, "handoff io error: {e}"),
            Self::RevisionConflict { expected, found } => {
                write!(f, "revision conflict: expected {expected}, found {found}")
            }
        }
    }
}

impl std::error::Error for HandoffIoError {}

/// The P0 store: every operation reports `NotWiredP0`.
pub struct UnwiredStore;

impl HandoffStore for UnwiredStore {
    fn commit(&self, _session_dir: &Path, _plan: &SwitchPlan) -> Result<u64, HandoffIoError> {
        Err(HandoffIoError::NotWiredP0)
    }
    fn recover(&self, _session_dir: &Path) -> Result<RecoverOutcome, HandoffIoError> {
        Err(HandoffIoError::NotWiredP0)
    }
}

// ---- pure projector ------------------------------------------------------------------------------ //

/// Provider-private protocol fields: kept in the source span, replayed only
/// on a proven-compatible route, otherwise omitted as protocol-only.
const PRIVATE_FIELDS: &[&str] = &[
    "cache_control",
    "cache_id",
    "continuation_id",
    "encrypted_content",
    "extra_content",
    "previous_response_id",
    "reasoning",
    "reasoning_content",
    "reasoning_details",
    "signature",
    "thought_signature",
];

/// Classify one field name in isolation. `Translated` here means "known to
/// the projector schema"; the projector still validates shape per item.
pub fn classify_field(field: &str) -> FieldClass {
    if PRIVATE_FIELDS.contains(&field) {
        FieldClass::ProtocolOnly
    } else {
        // Known-schema membership is decided per item kind in the extractor;
        // anything reaching this helper unrecognized fails closed.
        FieldClass::Blocking
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    Refusal(String),
    Image { url: String, detail: Option<String> },
}

#[derive(Clone, Debug, PartialEq)]
enum Unit {
    System {
        parts: Vec<Part>,
    },
    User {
        parts: Vec<Part>,
    },
    Assistant {
        parts: Vec<Part>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        id: String,
        parts: Vec<Part>,
        is_error: bool,
    },
}

fn s<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn check_fields(source: SourceRef, item: &Value, allowed: &[&str], omissions: &mut Vec<Omission>) {
    let Some(obj) = item.as_object() else {
        omissions.push(Omission::new(
            source,
            None,
            "item",
            Severity::Blocking,
            "malformed_item_not_object",
        ));
        return;
    };
    for key in obj.keys() {
        if allowed.contains(&key.as_str()) {
            continue;
        }
        if PRIVATE_FIELDS.contains(&key.as_str()) {
            omissions.push(Omission::new(
                source,
                None,
                key.clone(),
                Severity::ProtocolOnly,
                "private_protocol_field_not_replayed",
            ));
        } else {
            omissions.push(Omission::new(
                source,
                None,
                key.clone(),
                Severity::Blocking,
                "unknown_field",
            ));
        }
    }
}

fn blocking(
    omissions: &mut Vec<Omission>,
    source: SourceRef,
    block: Option<usize>,
    kind: &str,
    reason: &str,
) {
    omissions.push(Omission::new(
        source,
        block,
        kind,
        Severity::Blocking,
        reason,
    ));
}

fn protocol(
    omissions: &mut Vec<Omission>,
    source: SourceRef,
    block: Option<usize>,
    kind: &str,
    reason: &str,
) {
    omissions.push(Omission::new(
        source,
        block,
        kind,
        Severity::ProtocolOnly,
        reason,
    ));
}

/// Extract content parts from a string-or-array content value. Unknown or
/// malformed blocks are blocking; private reasoning blocks are protocol-only.
fn extract_parts(
    source: SourceRef,
    content: Option<&Value>,
    omissions: &mut Vec<Omission>,
) -> Vec<Part> {
    match content {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(text)) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![Part::Text(text.clone())]
            }
        }
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for (index, block) in blocks.iter().enumerate() {
                let Some(ty) = s(block, "type") else {
                    blocking(omissions, source, Some(index), "block", "malformed_block");
                    continue;
                };
                match ty {
                    "text" | "input_text" | "output_text" => {
                        check_fields(source, block, &["type", "text"], omissions);
                        match s(block, "text") {
                            Some(text) if !text.is_empty() => {
                                parts.push(Part::Text(text.to_string()))
                            }
                            Some(_) => {}
                            None => blocking(
                                omissions,
                                source,
                                Some(index),
                                "text",
                                "malformed_text_block",
                            ),
                        }
                    }
                    "refusal" => {
                        check_fields(source, block, &["type", "refusal"], omissions);
                        match s(block, "refusal") {
                            Some(text) if !text.is_empty() => {
                                parts.push(Part::Refusal(text.to_string()))
                            }
                            Some(_) => {}
                            None => blocking(
                                omissions,
                                source,
                                Some(index),
                                "refusal",
                                "malformed_refusal_block",
                            ),
                        }
                    }
                    "input_image" => {
                        check_fields(source, block, &["type", "image_url", "detail"], omissions);
                        match s(block, "image_url") {
                            Some(url) if !url.is_empty() => parts.push(Part::Image {
                                url: url.to_string(),
                                detail: s(block, "detail").map(str::to_string),
                            }),
                            _ => blocking(
                                omissions,
                                source,
                                Some(index),
                                "image",
                                "malformed_image_block",
                            ),
                        }
                    }
                    "image_url" => {
                        check_fields(source, block, &["type", "image_url"], omissions);
                        let raw = block.get("image_url");
                        let (url, detail) = match raw {
                            Some(Value::Object(obj)) => {
                                for key in obj.keys() {
                                    if !matches!(key.as_str(), "url" | "detail") {
                                        blocking(
                                            omissions,
                                            source,
                                            Some(index),
                                            key,
                                            "unknown_field",
                                        );
                                    }
                                }
                                (
                                    raw.and_then(|u| s(u, "url")).map(str::to_string),
                                    raw.and_then(|u| s(u, "detail")).map(str::to_string),
                                )
                            }
                            Some(Value::String(url)) => (Some(url.clone()), None),
                            _ => (None, None),
                        };
                        match url {
                            Some(url) if !url.is_empty() => parts.push(Part::Image { url, detail }),
                            _ => blocking(
                                omissions,
                                source,
                                Some(index),
                                "image",
                                "malformed_image_block",
                            ),
                        }
                    }
                    "image" => {
                        check_fields(source, block, &["type", "source"], omissions);
                        let src = block.get("source").cloned().unwrap_or(Value::Null);
                        match s(&src, "type") {
                            Some("base64") => {
                                check_fields(
                                    source,
                                    &src,
                                    &["type", "media_type", "data"],
                                    omissions,
                                );
                                match (s(&src, "media_type"), s(&src, "data")) {
                                    (Some(media), Some(data))
                                        if !media.is_empty() && !data.is_empty() =>
                                    {
                                        parts.push(Part::Image {
                                            url: format!("data:{media};base64,{data}"),
                                            detail: None,
                                        })
                                    }
                                    _ => blocking(
                                        omissions,
                                        source,
                                        Some(index),
                                        "image",
                                        "malformed_image_block",
                                    ),
                                }
                            }
                            Some("url") => {
                                check_fields(source, &src, &["type", "url"], omissions);
                                match s(&src, "url") {
                                    Some(url) if !url.is_empty() => parts.push(Part::Image {
                                        url: url.to_string(),
                                        detail: None,
                                    }),
                                    _ => blocking(
                                        omissions,
                                        source,
                                        Some(index),
                                        "image",
                                        "malformed_image_block",
                                    ),
                                }
                            }
                            // file_id and friends reference provider-side
                            // assets that are not frozen locally: refuse
                            // instead of substituting a filename or text.
                            _ => blocking(
                                omissions,
                                source,
                                Some(index),
                                "image",
                                "unfrozen_attachment_reference",
                            ),
                        }
                    }
                    "thinking" | "redacted_thinking" => {
                        protocol(
                            omissions,
                            source,
                            Some(index),
                            ty,
                            "private_reasoning_not_replayed",
                        );
                    }
                    other => {
                        blocking(omissions, source, Some(index), other, "unknown_block");
                    }
                }
            }
            parts
        }
        Some(_) => {
            blocking(omissions, source, None, "content", "malformed_content");
            Vec::new()
        }
    }
}

fn tool_call_unit(
    source: SourceRef,
    id: Option<&str>,
    name: Option<&str>,
    arguments: Option<&Value>,
    omissions: &mut Vec<Omission>,
) -> Option<Unit> {
    let (Some(id), Some(name)) = (id.filter(|v| !v.is_empty()), name.filter(|v| !v.is_empty()))
    else {
        blocking(
            omissions,
            source,
            None,
            "tool_call",
            "missing_tool_id_or_name",
        );
        return None;
    };
    let arguments = match arguments {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(_)) => {
            serde_json::to_string(arguments.unwrap()).unwrap_or_else(|_| "{}".to_string())
        }
        None | Some(Value::Null) => "{}".to_string(),
        Some(_) => {
            blocking(omissions, source, None, "tool_call", "malformed_arguments");
            return None;
        }
    };
    Some(Unit::ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments,
    })
}

/// Extract semantic units from one native item. Every field/block is
/// classified: translated into a unit, protocol-only omission, or blocking.
fn extract_units(
    source: SourceRef,
    format: NativeFormat,
    item: &Value,
    omissions: &mut Vec<Omission>,
) -> Vec<Unit> {
    if !item.is_object() {
        blocking(omissions, source, None, "item", "malformed_item_not_object");
        return Vec::new();
    }
    match format {
        NativeFormat::OpenaiResponses => extract_responses(source, item, omissions),
        NativeFormat::Anthropic => extract_anthropic(source, item, omissions),
        NativeFormat::OpenaiChat | NativeFormat::Copilot => extract_chat(source, item, omissions),
        NativeFormat::Unknown => extract_unknown(source, item, omissions),
    }
}

fn message_unit(
    source: SourceRef,
    role: &str,
    parts: Vec<Part>,
    omissions: &mut Vec<Omission>,
) -> Option<Unit> {
    match role {
        "system" | "developer" => {
            if parts.iter().any(|p| !matches!(p, Part::Text(_))) {
                blocking(
                    omissions,
                    source,
                    None,
                    "system_content",
                    "non_text_system_content",
                );
            }
            Some(Unit::System { parts })
        }
        "user" => {
            if parts.iter().any(|p| matches!(p, Part::Refusal(_))) {
                blocking(omissions, source, None, "refusal", "misplaced_refusal");
            }
            Some(Unit::User { parts })
        }
        "assistant" => Some(Unit::Assistant { parts }),
        other => {
            blocking(omissions, source, None, other, "unknown_role");
            None
        }
    }
}

fn extract_responses(source: SourceRef, item: &Value, omissions: &mut Vec<Omission>) -> Vec<Unit> {
    match s(item, "type") {
        Some("reasoning") => {
            check_fields(
                source,
                item,
                &["type", "id", "summary", "content", "status"],
                omissions,
            );
            protocol(
                omissions,
                source,
                None,
                "reasoning",
                "private_reasoning_not_replayed",
            );
            Vec::new()
        }
        Some("function_call") => {
            check_fields(
                source,
                item,
                &["type", "call_id", "name", "arguments", "id", "status"],
                omissions,
            );
            tool_call_unit(
                source,
                s(item, "call_id"),
                s(item, "name"),
                item.get("arguments"),
                omissions,
            )
            .into_iter()
            .collect()
        }
        Some("function_call_output") => {
            check_fields(
                source,
                item,
                &["type", "call_id", "output", "id", "status"],
                omissions,
            );
            let Some(id) = s(item, "call_id").filter(|v| !v.is_empty()) else {
                blocking(omissions, source, None, "tool_result", "missing_tool_id");
                return Vec::new();
            };
            let parts = match item.get("output") {
                Some(Value::String(text)) => vec![Part::Text(text.clone())],
                Some(Value::Array(_)) => extract_parts(source, item.get("output"), omissions),
                _ => {
                    blocking(omissions, source, None, "tool_result", "malformed_output");
                    Vec::new()
                }
            };
            vec![Unit::ToolResult {
                id: id.to_string(),
                parts,
                is_error: false,
            }]
        }
        Some("message") | None => {
            check_fields(
                source,
                item,
                &["type", "role", "content", "id", "status"],
                omissions,
            );
            let Some(role) = s(item, "role") else {
                blocking(omissions, source, None, "message", "missing_role");
                return Vec::new();
            };
            let parts = extract_parts(source, item.get("content"), omissions);
            message_unit(source, role, parts, omissions)
                .into_iter()
                .collect()
        }
        Some(other) => {
            blocking(omissions, source, None, other, "unknown_item_type");
            Vec::new()
        }
    }
}

fn extract_anthropic(source: SourceRef, item: &Value, omissions: &mut Vec<Omission>) -> Vec<Unit> {
    check_fields(source, item, &["role", "content"], omissions);
    let Some(role) = s(item, "role") else {
        blocking(omissions, source, None, "message", "missing_role");
        return Vec::new();
    };
    if role == "system" {
        let parts = extract_parts(source, item.get("content"), omissions);
        return message_unit(source, role, parts, omissions)
            .into_iter()
            .collect();
    }
    if !matches!(role, "user" | "assistant") {
        blocking(omissions, source, None, role, "unknown_role");
        return Vec::new();
    }
    // Split a mixed message into ordered units: text/image runs, tool_use
    // and tool_result blocks keep their relative order.
    let mut units = Vec::new();
    let mut pending: Vec<Part> = Vec::new();
    macro_rules! flush {
        () => {
            if !pending.is_empty() {
                let parts = std::mem::take(&mut pending);
                if let Some(unit) = message_unit(source, role, parts, omissions) {
                    units.push(unit);
                }
            }
        };
    }
    match item.get("content") {
        Some(Value::String(_)) | None => {
            pending = extract_parts(source, item.get("content"), omissions);
            flush!();
        }
        Some(Value::Array(blocks)) => {
            for (index, block) in blocks.iter().enumerate() {
                match s(block, "type") {
                    Some("tool_use") => {
                        if role != "assistant" {
                            blocking(
                                omissions,
                                source,
                                Some(index),
                                "tool_use",
                                "misplaced_tool_use",
                            );
                            continue;
                        }
                        check_fields(source, block, &["type", "id", "name", "input"], omissions);
                        flush!();
                        let input = block.get("input");
                        if !matches!(input, Some(Value::Object(_)) | None) {
                            blocking(
                                omissions,
                                source,
                                Some(index),
                                "tool_use",
                                "malformed_tool_input",
                            );
                            continue;
                        }
                        if let Some(unit) = tool_call_unit(
                            source,
                            s(block, "id"),
                            s(block, "name"),
                            input,
                            omissions,
                        ) {
                            units.push(unit);
                        }
                    }
                    Some("tool_result") => {
                        if role != "user" {
                            blocking(
                                omissions,
                                source,
                                Some(index),
                                "tool_result",
                                "misplaced_tool_result",
                            );
                            continue;
                        }
                        check_fields(
                            source,
                            block,
                            &["type", "tool_use_id", "content", "is_error"],
                            omissions,
                        );
                        flush!();
                        let Some(id) = s(block, "tool_use_id").filter(|v| !v.is_empty()) else {
                            blocking(
                                omissions,
                                source,
                                Some(index),
                                "tool_result",
                                "missing_tool_id",
                            );
                            continue;
                        };
                        let parts = extract_parts(source, block.get("content"), omissions);
                        units.push(Unit::ToolResult {
                            id: id.to_string(),
                            parts,
                            is_error: block
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        });
                    }
                    _ => {
                        let one = Value::Array(vec![block.clone()]);
                        pending.extend(extract_parts(source, Some(&one), omissions));
                    }
                }
            }
            flush!();
        }
        Some(_) => blocking(omissions, source, None, "content", "malformed_content"),
    }
    units
}

fn extract_chat(source: SourceRef, item: &Value, omissions: &mut Vec<Omission>) -> Vec<Unit> {
    let Some(role) = s(item, "role") else {
        blocking(omissions, source, None, "message", "missing_role");
        return Vec::new();
    };
    match role {
        "system" | "developer" | "user" => {
            check_fields(source, item, &["role", "content", "name"], omissions);
            let parts = extract_parts(source, item.get("content"), omissions);
            message_unit(source, role, parts, omissions)
                .into_iter()
                .collect()
        }
        "assistant" => {
            check_fields(
                source,
                item,
                &["role", "content", "tool_calls", "refusal", "name"],
                omissions,
            );
            let mut parts = extract_parts(source, item.get("content"), omissions);
            if let Some(refusal) = s(item, "refusal").filter(|v| !v.is_empty()) {
                parts.push(Part::Refusal(refusal.to_string()));
            }
            let mut units = Vec::new();
            if !parts.is_empty() {
                units.push(Unit::Assistant { parts });
            }
            if let Some(calls) = item.get("tool_calls") {
                let Some(calls) = calls.as_array() else {
                    blocking(
                        omissions,
                        source,
                        None,
                        "tool_calls",
                        "malformed_tool_calls",
                    );
                    return units;
                };
                for call in calls {
                    check_fields(source, call, &["id", "type", "function"], omissions);
                    if s(call, "type") != Some("function") {
                        blocking(
                            omissions,
                            source,
                            None,
                            "tool_call",
                            "unknown_tool_call_type",
                        );
                        continue;
                    }
                    let function = call.get("function").cloned().unwrap_or(Value::Null);
                    check_fields(source, &function, &["name", "arguments"], omissions);
                    if let Some(unit) = tool_call_unit(
                        source,
                        s(call, "id"),
                        s(&function, "name"),
                        function.get("arguments"),
                        omissions,
                    ) {
                        units.push(unit);
                    }
                }
            }
            units
        }
        "tool" => {
            check_fields(
                source,
                item,
                &["role", "tool_call_id", "content", "name"],
                omissions,
            );
            let Some(id) = s(item, "tool_call_id").filter(|v| !v.is_empty()) else {
                blocking(omissions, source, None, "tool_result", "missing_tool_id");
                return Vec::new();
            };
            let parts = extract_parts(source, item.get("content"), omissions);
            vec![Unit::ToolResult {
                id: id.to_string(),
                parts,
                is_error: false,
            }]
        }
        other => {
            blocking(omissions, source, None, other, "unknown_role");
            Vec::new()
        }
    }
}

/// Legacy history of unknown origin: only an unambiguous role message with
/// visible text/image parts is portable. Anything else fails closed.
fn extract_unknown(source: SourceRef, item: &Value, omissions: &mut Vec<Omission>) -> Vec<Unit> {
    if s(item, "type").is_some_and(|t| t != "message") {
        blocking(
            omissions,
            source,
            None,
            s(item, "type").unwrap_or("item"),
            "unknown_origin_item",
        );
        return Vec::new();
    }
    check_fields(source, item, &["type", "role", "content"], omissions);
    let Some(role) = s(item, "role") else {
        blocking(omissions, source, None, "message", "missing_role");
        return Vec::new();
    };
    let parts = extract_parts(source, item.get("content"), omissions);
    message_unit(source, role, parts, omissions)
        .into_iter()
        .collect()
}

/// Effective item after overlays, plus whether it was suppressed for the
/// target route. Amendments replace blocks; the span itself never changes.
fn effective_item(
    history: &HistoryV1,
    source: SourceRef,
    target: &RouteKey,
    omissions: &mut Vec<Omission>,
) -> Option<Value> {
    let mut item = history.item(source)?.as_value().clone();
    for overlay in &history.overlays {
        match overlay {
            Overlay::Deactivated { source: s } if *s == source => return None,
            Overlay::SuppressedForRoute {
                route,
                source: s,
                block_index,
            } if *s == source && route == target => {
                protocol(
                    omissions,
                    source,
                    *block_index,
                    "suppressed_block",
                    "route_scoped_suppression",
                );
                let Some(index) = block_index else {
                    return None;
                };
                if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
                    if *index < blocks.len() {
                        blocks.remove(*index);
                    }
                }
            }
            Overlay::AmendedBlock {
                source: s,
                block_index,
                replacement,
            } if *s == source => match block_index {
                None => item = replacement.as_value().clone(),
                Some(index) => {
                    if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
                        if *index < blocks.len() {
                            blocks[*index] = replacement.as_value().clone();
                        } else if *index == blocks.len() {
                            // Note appended inside the last item: length of
                            // the item list is unchanged, history is not.
                            blocks.push(replacement.as_value().clone());
                        } else {
                            blocking(
                                omissions,
                                source,
                                Some(*index),
                                "amended_block",
                                "amendment_block_out_of_range",
                            );
                        }
                    } else {
                        blocking(
                            omissions,
                            source,
                            Some(*index),
                            "amended_block",
                            "amendment_target_not_block_list",
                        );
                    }
                }
            },
            _ => {}
        }
    }
    Some(item)
}

struct ExtractedItem {
    source: SourceRef,
    format: NativeFormat,
    effective: Value,
    units: Vec<Unit>,
    verbatim_eligible: bool,
}

/// Project authoritative active history onto `target`. Pure: no I/O, no
/// mutation of history, no network. Blocking omissions mean the caller must
/// refuse the switch; the projection is still returned for diagnostics.
pub fn project(history: &HistoryV1, target: &RouteKey, options: &ProjectionOptions) -> Projection {
    let target_format = target.format();
    let mut omissions: Vec<Omission> = Vec::new();
    if let Err(e) = history.validate() {
        omissions.push(Omission::new(
            SourceRef::new(0, 0),
            None,
            "history",
            Severity::Blocking,
            format!("invalid_history:{e}"),
        ));
        return Projection {
            items: Vec::new(),
            source_map: Vec::new(),
            boundary_map: boundary_map(history),
            omissions,
            usage_estimate: 0,
        };
    }

    // Pass 1: extract every active item.
    let mut extracted: Vec<ExtractedItem> = Vec::new();
    for source in &history.active_order {
        let origin = history
            .origin_of(*source)
            .cloned()
            .unwrap_or_else(Origin::unknown);
        let mut item_omissions = Vec::new();
        let Some(effective) = effective_item(history, *source, target, &mut item_omissions) else {
            omissions.extend(item_omissions);
            continue;
        };
        let units = extract_units(
            *source,
            origin.native_format,
            &effective,
            &mut item_omissions,
        );
        let proven = origin.route.as_ref() == Some(target)
            && options.proven_private_replay.iter().any(|r| r == target);
        // On the proven route, native unknown/private content replays
        // verbatim; malformed or unpaired content still blocks.
        const REPLAYABLE: &[&str] = &["unknown_field", "unknown_block", "unknown_item_type"];
        let verbatim_eligible = proven
            && item_omissions.iter().all(|o| {
                o.severity != Severity::Blocking || REPLAYABLE.contains(&o.reason_code.as_str())
            });
        if verbatim_eligible {
            item_omissions.retain(|o| {
                o.severity == Severity::Blocking && !REPLAYABLE.contains(&o.reason_code.as_str())
            });
        }
        omissions.extend(item_omissions);
        extracted.push(ExtractedItem {
            source: *source,
            format: origin.native_format,
            effective,
            units,
            verbatim_eligible,
        });
    }

    // Pass 2: pair tool calls/results and assign stable target IDs.
    // `assigned[(item_pos, unit_pos)] = target_id`.
    let mut assigned: HashMap<(usize, usize), String> = HashMap::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut anthropic_map: HashMap<String, String> = HashMap::new();
    let mut unpaired: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut call_occurrences: HashMap<String, usize> = HashMap::new();
    for (item_pos, item) in extracted.iter().enumerate() {
        for (unit_pos, unit) in item.units.iter().enumerate() {
            match unit {
                Unit::ToolCall { id, .. } => {
                    let occurrence = {
                        let n = call_occurrences.entry(id.clone()).or_insert(0);
                        let current = *n;
                        *n += 1;
                        current
                    };
                    let mut candidate = if item.verbatim_eligible && occurrence == 0 {
                        id.clone()
                    } else if target_format == NativeFormat::Anthropic {
                        let key = if occurrence == 0 {
                            id.clone()
                        } else {
                            format!("{id}#{occurrence}")
                        };
                        providers::anthropic_id(Some(&json!(key)), &mut anthropic_map)
                    } else if occurrence == 0 {
                        id.clone()
                    } else {
                        format!("{id}__{occurrence}")
                    };
                    // Collision-free within the request, deterministically.
                    let mut suffix = 2;
                    while used_ids.contains(&candidate) {
                        candidate = if target_format == NativeFormat::Anthropic {
                            let stem: String = candidate.chars().take(58).collect();
                            format!("{stem}_{suffix}")
                        } else {
                            format!("{candidate}__{suffix}")
                        };
                        suffix += 1;
                    }
                    used_ids.insert(candidate.clone());
                    unpaired
                        .entry(id.clone())
                        .or_default()
                        .push_back(candidate.clone());
                    assigned.insert((item_pos, unit_pos), candidate);
                }
                Unit::ToolResult { id, .. } => {
                    match unpaired.get_mut(id).and_then(VecDeque::pop_front) {
                        Some(target_id) => {
                            assigned.insert((item_pos, unit_pos), target_id);
                        }
                        None => blocking(
                            &mut omissions,
                            item.source,
                            None,
                            "tool_result",
                            "orphan_tool_result",
                        ),
                    }
                }
                _ => {}
            }
        }
    }
    // Flag each unpaired call occurrence exactly once: a half tool
    // exchange must not be handed over.
    {
        let mut remaining: HashMap<String, usize> = unpaired
            .iter()
            .map(|(id, q)| (id.clone(), q.len()))
            .collect();
        for item in extracted.iter().rev() {
            for unit in item.units.iter().rev() {
                if let Unit::ToolCall { id, .. } = unit {
                    if let Some(n) = remaining.get_mut(id) {
                        if *n > 0 {
                            *n -= 1;
                            blocking(
                                &mut omissions,
                                item.source,
                                None,
                                "tool_call",
                                "unpaired_tool_call",
                            );
                        }
                    }
                }
            }
        }
    }

    // Pass 3: render.
    let mut renderer = Renderer {
        target_format,
        supports_images: options.target_supports_images,
        items: Vec::new(),
        source_map: Vec::new(),
        omissions: Vec::new(),
    };
    for (item_pos, item) in extracted.iter().enumerate() {
        // A verbatim item is only safe if every tool ID it carries is the
        // assigned target ID (a remapped result must render semantically).
        let ids_match = item.units.iter().enumerate().all(|(unit_pos, unit)| {
            let source_id = match unit {
                Unit::ToolCall { id, .. } | Unit::ToolResult { id, .. } => Some(id),
                _ => None,
            };
            match source_id {
                None => true,
                Some(id) => assigned
                    .get(&(item_pos, unit_pos))
                    .is_some_and(|target_id| target_id == id),
            }
        });
        if item.verbatim_eligible && ids_match {
            renderer.push(item.effective.clone(), item.source);
            continue;
        }
        for (unit_pos, unit) in item.units.iter().enumerate() {
            let target_id = assigned.get(&(item_pos, unit_pos)).cloned();
            renderer.render(unit, item.source, target_id.as_deref());
        }
    }
    omissions.extend(renderer.omissions);

    let usage_estimate = renderer
        .items
        .iter()
        .map(|item| (serde_json::to_string(item).map_or(0, |s| s.len()) as u64) / 4 + 4)
        .sum();
    Projection {
        items: renderer.items,
        source_map: renderer.source_map,
        boundary_map: boundary_map(history),
        omissions,
        usage_estimate,
    }
}

struct Renderer {
    target_format: NativeFormat,
    supports_images: bool,
    items: Vec<Value>,
    source_map: Vec<Vec<SourceRef>>,
    omissions: Vec<Omission>,
}

impl Renderer {
    fn push(&mut self, item: Value, source: SourceRef) {
        self.items.push(item);
        self.source_map.push(vec![source]);
    }

    fn note_source(&mut self, index: usize, source: SourceRef) {
        if !self.source_map[index].contains(&source) {
            self.source_map[index].push(source);
        }
    }

    fn image_block(&mut self, source: SourceRef, url: &str, detail: Option<&str>) -> Option<Value> {
        if !self.supports_images {
            blocking(
                &mut self.omissions,
                source,
                None,
                "image",
                "target_image_capability_unconfirmed",
            );
            return None;
        }
        let frozen = url.starts_with(crate::imagefiles::PREFIX);
        if !frozen
            && !url.starts_with("data:")
            && !url.starts_with("https://")
            && !url.starts_with("http://")
        {
            blocking(
                &mut self.omissions,
                source,
                None,
                "image",
                "unfrozen_attachment_reference",
            );
            return None;
        }
        if detail.is_some_and(|d| d != "auto")
            && !matches!(
                self.target_format,
                NativeFormat::OpenaiChat | NativeFormat::Copilot | NativeFormat::OpenaiResponses
            )
        {
            blocking(
                &mut self.omissions,
                source,
                None,
                "image_detail",
                "image_detail_not_expressible",
            );
        }
        Some(match self.target_format {
            NativeFormat::Anthropic => {
                if frozen || !url.starts_with("data:") {
                    json!({"type": "image", "source": {"type": "url", "url": url}})
                } else {
                    match providers::data_url(url) {
                        Some((media, data)) => json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": media, "data": data},
                        }),
                        None => {
                            blocking(
                                &mut self.omissions,
                                source,
                                None,
                                "image",
                                "malformed_data_url",
                            );
                            return None;
                        }
                    }
                }
            }
            NativeFormat::OpenaiResponses => {
                let mut block = json!({"type": "input_image", "image_url": url});
                if let Some(detail) = detail {
                    block["detail"] = json!(detail);
                }
                block
            }
            NativeFormat::OpenaiChat | NativeFormat::Copilot => {
                let mut image_url = json!({"url": url});
                if let Some(detail) = detail {
                    image_url["detail"] = json!(detail);
                }
                json!({"type": "image_url", "image_url": image_url})
            }
            NativeFormat::Unknown => return None,
        })
    }

    /// Render message parts in the target's block shape.
    fn part_blocks(&mut self, source: SourceRef, parts: &[Part], assistant: bool) -> Vec<Value> {
        let mut blocks = Vec::new();
        for part in parts {
            match part {
                Part::Text(text) => blocks.push(match self.target_format {
                    NativeFormat::OpenaiResponses => json!({
                        "type": if assistant { "output_text" } else { "input_text" },
                        "text": text,
                    }),
                    _ => json!({"type": "text", "text": text}),
                }),
                Part::Refusal(text) => blocks.push(match self.target_format {
                    NativeFormat::OpenaiResponses => {
                        json!({"type": "refusal", "refusal": text})
                    }
                    // Visible content: Anthropic/Chat carry it as text or
                    // the refusal field (handled by the Chat renderer).
                    _ => json!({"type": "text", "text": text}),
                }),
                Part::Image { url, detail } => {
                    if let Some(block) = self.image_block(source, url, detail.as_deref()) {
                        blocks.push(block);
                    }
                }
            }
        }
        blocks
    }

    fn render(&mut self, unit: &Unit, source: SourceRef, target_id: Option<&str>) {
        match self.target_format {
            NativeFormat::Anthropic => self.render_anthropic(unit, source, target_id),
            NativeFormat::OpenaiResponses => self.render_responses(unit, source, target_id),
            NativeFormat::OpenaiChat | NativeFormat::Copilot => {
                self.render_chat(unit, source, target_id)
            }
            NativeFormat::Unknown => blocking(
                &mut self.omissions,
                source,
                None,
                "target",
                "unknown_target_format",
            ),
        }
    }

    fn render_anthropic(&mut self, unit: &Unit, source: SourceRef, target_id: Option<&str>) {
        let (role, blocks) = match unit {
            Unit::System { parts } => {
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect();
                self.push(json!({"role": "system", "content": text}), source);
                return;
            }
            Unit::User { parts } => ("user", self.part_blocks(source, parts, false)),
            Unit::Assistant { parts } => ("assistant", self.part_blocks(source, parts, true)),
            Unit::ToolCall {
                name, arguments, ..
            } => {
                let input: Value = match serde_json::from_str(arguments) {
                    Ok(Value::Object(map)) => Value::Object(map),
                    _ => {
                        blocking(
                            &mut self.omissions,
                            source,
                            None,
                            "tool_call",
                            "arguments_not_json_object",
                        );
                        return;
                    }
                };
                (
                    "assistant",
                    vec![json!({
                        "type": "tool_use",
                        "id": target_id.unwrap_or_default(),
                        "name": name,
                        "input": input,
                    })],
                )
            }
            Unit::ToolResult {
                parts, is_error, ..
            } => {
                let content = if parts.len() == 1 {
                    match &parts[0] {
                        Part::Text(text) => json!(text),
                        _ => Value::Array(self.part_blocks(source, parts, false)),
                    }
                } else {
                    Value::Array(self.part_blocks(source, parts, false))
                };
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": target_id.unwrap_or_default(),
                    "content": content,
                });
                if *is_error {
                    block["is_error"] = json!(true);
                }
                ("user", vec![block])
            }
        };
        if blocks.is_empty() {
            return;
        }
        // Merge consecutive same-role messages (split source items rejoin;
        // merged source_map records every contributing source).
        if self
            .items
            .last()
            .is_some_and(|m| s(m, "role") == Some(role) && m["content"].is_array())
        {
            let index = self.items.len() - 1;
            if let Some(content) = self.items[index]["content"].as_array_mut() {
                content.extend(blocks);
            }
            self.note_source(index, source);
        } else {
            self.push(json!({"role": role, "content": blocks}), source);
        }
    }

    fn render_responses(&mut self, unit: &Unit, source: SourceRef, target_id: Option<&str>) {
        match unit {
            Unit::System { parts } => {
                let blocks = self.part_blocks(source, parts, false);
                if !blocks.is_empty() {
                    self.push(
                        json!({"type": "message", "role": "developer", "content": blocks}),
                        source,
                    );
                }
            }
            Unit::User { parts } => {
                let blocks = self.part_blocks(source, parts, false);
                if !blocks.is_empty() {
                    self.push(
                        json!({"type": "message", "role": "user", "content": blocks}),
                        source,
                    );
                }
            }
            Unit::Assistant { parts } => {
                let blocks = self.part_blocks(source, parts, true);
                if !blocks.is_empty() {
                    self.push(
                        json!({"type": "message", "role": "assistant", "content": blocks}),
                        source,
                    );
                }
            }
            Unit::ToolCall {
                name, arguments, ..
            } => self.push(
                json!({
                    "type": "function_call",
                    "call_id": target_id.unwrap_or_default(),
                    "name": name,
                    "arguments": arguments,
                }),
                source,
            ),
            Unit::ToolResult { parts, .. } => {
                let output = if parts.len() == 1 {
                    match &parts[0] {
                        Part::Text(text) => json!(text),
                        _ => Value::Array(self.part_blocks(source, parts, false)),
                    }
                } else if parts.is_empty() {
                    json!("")
                } else {
                    Value::Array(self.part_blocks(source, parts, false))
                };
                self.push(
                    json!({
                        "type": "function_call_output",
                        "call_id": target_id.unwrap_or_default(),
                        "output": output,
                    }),
                    source,
                );
            }
        }
    }

    fn render_chat(&mut self, unit: &Unit, source: SourceRef, target_id: Option<&str>) {
        match unit {
            Unit::System { parts } => {
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect();
                // Existing Chat note shape (providers::Chat::note).
                self.push(json!({"role": "user", "content": text}), source);
            }
            Unit::User { parts } => {
                if parts.iter().all(|p| matches!(p, Part::Text(_))) {
                    let text: String = parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text(t) => Some(t.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !text.is_empty() {
                        self.push(json!({"role": "user", "content": text}), source);
                    }
                } else {
                    let blocks = self.part_blocks(source, parts, false);
                    if !blocks.is_empty() {
                        self.push(json!({"role": "user", "content": blocks}), source);
                    }
                }
            }
            Unit::Assistant { parts } => {
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect();
                let refusal: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Refusal(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect();
                if parts.iter().any(|p| matches!(p, Part::Image { .. })) {
                    blocking(
                        &mut self.omissions,
                        source,
                        None,
                        "image",
                        "assistant_image_not_expressible",
                    );
                }
                if text.is_empty() && refusal.is_empty() {
                    return;
                }
                // Merge into a trailing assistant message without tool calls.
                let merge = refusal.is_empty()
                    && self.items.last().is_some_and(|m| {
                        s(m, "role") == Some("assistant")
                            && m.get("tool_calls").is_none()
                            && m["content"].is_string()
                    });
                if merge {
                    let index = self.items.len() - 1;
                    let joined = format!(
                        "{}{}",
                        self.items[index]["content"].as_str().unwrap_or(""),
                        text
                    );
                    self.items[index]["content"] = json!(joined);
                    self.note_source(index, source);
                } else {
                    let mut message = json!({"role": "assistant", "content": text});
                    if !refusal.is_empty() {
                        message["refusal"] = json!(refusal);
                    }
                    self.push(message, source);
                }
            }
            Unit::ToolCall {
                name, arguments, ..
            } => {
                let call = json!({
                    "id": target_id.unwrap_or_default(),
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                });
                if self
                    .items
                    .last()
                    .is_some_and(|m| s(m, "role") == Some("assistant"))
                {
                    let index = self.items.len() - 1;
                    match self.items[index].get_mut("tool_calls") {
                        Some(Value::Array(calls)) => calls.push(call),
                        _ => {
                            self.items[index]["tool_calls"] = Value::Array(vec![call]);
                        }
                    }
                    self.note_source(index, source);
                } else {
                    self.push(
                        json!({"role": "assistant", "content": "", "tool_calls": [call]}),
                        source,
                    );
                }
            }
            Unit::ToolResult { parts, .. } => {
                if parts.iter().any(|p| matches!(p, Part::Image { .. })) {
                    blocking(
                        &mut self.omissions,
                        source,
                        None,
                        "image",
                        "image_in_tool_result_not_expressible",
                    );
                }
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect();
                self.push(
                    json!({
                        "role": "tool",
                        "tool_call_id": target_id.unwrap_or_default(),
                        "content": text,
                    }),
                    source,
                );
            }
        }
    }
}

/// Field-level classification summary for diagnostics UIs: counts only.
pub fn omission_counts(omissions: &[Omission]) -> Map<String, Value> {
    let mut counts = Map::new();
    for omission in omissions {
        let key = format!(
            "{:?}:{}:{}",
            omission.severity, omission.field_kind, omission.reason_code
        );
        let entry = counts.entry(key).or_insert_with(|| json!(0));
        *entry = json!(entry.as_u64().unwrap_or(0) + 1);
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(provider: &str, model: &str) -> RouteKey {
        RouteKey::new(provider, model, "endpoint-a")
    }

    fn origin(provider: &str, model: &str) -> Origin {
        Origin {
            native_format: NativeFormat::from_provider_name(provider),
            route: Some(route(provider, model)),
        }
    }

    fn make_history(provider: &str, model: &str, items: Vec<Value>) -> HistoryV1 {
        apply_op(
            &HistoryV1::new(),
            HistoryOp::AppendNative {
                origin: origin(provider, model),
                items: items.into_iter().map(RawJson::new).collect(),
            },
        )
        .unwrap()
    }

    fn opts() -> ProjectionOptions {
        ProjectionOptions {
            proven_private_replay: Vec::new(),
            target_supports_images: true,
        }
    }

    const IMG: &str = "data:image/png;base64,QUJD";

    fn fixture(provider: &str) -> Vec<Value> {
        match provider {
            providers::RESPONSES => vec![
                json!({"type": "message", "role": "developer",
                       "content": [{"type": "input_text", "text": "note"}]}),
                json!({"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": IMG}]}),
                json!({"type": "reasoning", "id": "rs_1",
                       "encrypted_content": "enc", "summary": []}),
                json!({"type": "message", "role": "assistant", "id": "msg_1",
                       "content": [{"type": "output_text", "text": "Checking."}]}),
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
                       "name": "bash", "arguments": "{\"command\": \"ls\"}"}),
                json!({"type": "function_call_output", "call_id": "call_1",
                       "output": "a.txt"}),
            ],
            providers::ANTHROPIC => vec![
                json!({"role": "system", "content": "note"}),
                json!({"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image", "source": {"type": "base64",
                        "media_type": "image/png", "data": "QUJD"}}]}),
                json!({"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "call_1", "name": "bash",
                     "input": {"command": "ls"}}]}),
                json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1",
                     "content": "a.txt"}]}),
            ],
            _ => vec![
                json!({"role": "system", "content": "note"}),
                json!({"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url", "image_url": {"url": IMG}}]}),
                json!({"role": "assistant", "content": "Checking.",
                       "reasoning_content": "private",
                       "tool_calls": [{"id": "call_1", "type": "function",
                           "function": {"name": "bash",
                                        "arguments": "{\"command\": \"ls\"}"}}]}),
                json!({"role": "tool", "tool_call_id": "call_1", "content": "a.txt"}),
            ],
        }
    }

    fn collect_ids(value: &Value, keys: &[&str], out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if keys.contains(&key.as_str()) {
                        if let Some(id) = child.as_str() {
                            out.push(id.to_string());
                        }
                    }
                    collect_ids(child, keys, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_ids(item, keys, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn four_format_directed_projection() {
        let providers = [
            providers::RESPONSES,
            providers::ANTHROPIC,
            providers::CHAT,
            providers::COPILOT,
        ];
        for src in providers {
            let history = make_history(src, "model-a", fixture(src));
            for dst in providers {
                // Different route even when the format is the same.
                let target = route(dst, "model-b");
                let projection = project(&history, &target, &opts());
                assert!(
                    !projection.has_blocking(),
                    "{src} -> {dst} blocked: {:?}",
                    projection.blocking().collect::<Vec<_>>()
                );
                assert_eq!(projection.source_map.len(), projection.items.len());
                assert_eq!(projection.boundary_map.len(), history.active_order.len());
                let text = serde_json::to_string(&projection.items).unwrap();
                for needle in ["look", "Checking.", "a.txt", "bash"] {
                    assert!(
                        text.contains(needle),
                        "{src} -> {dst} lost {needle}: {text}"
                    );
                }
                // Private reasoning never becomes chat text on another route.
                for secret in ["enc", "hmm", "private", "sig"] {
                    assert!(
                        !text.contains(&format!("\"{secret}\"")),
                        "{src} -> {dst} leaked {secret}: {text}"
                    );
                }
                assert!(
                    projection.protocol_only_count() >= 1,
                    "{src} -> {dst} should diagnose private omission"
                );
                // Call and result IDs pair up in the target shape.
                let mut calls = Vec::new();
                let mut results = Vec::new();
                for item in &projection.items {
                    collect_ids(item, &["call_id"], &mut calls);
                    collect_ids(item, &["tool_use_id", "tool_call_id"], &mut results);
                    if dst == providers::ANTHROPIC {
                        collect_ids(item, &["id"], &mut calls);
                    }
                    if matches!(dst, providers::CHAT | providers::COPILOT) {
                        if let Some(tool_calls) = item.get("tool_calls").and_then(Value::as_array) {
                            for call in tool_calls {
                                collect_ids(call, &["id"], &mut calls);
                            }
                        }
                    }
                }
                // Responses carries call_id on both call and output.
                if dst == providers::RESPONSES {
                    assert_eq!(calls.len(), 2, "{src} -> {dst}: {calls:?}");
                    assert_eq!(calls[0], calls[1]);
                } else {
                    assert_eq!(calls, results, "{src} -> {dst} tool pairing");
                    assert_eq!(calls.len(), 1);
                }
            }
        }
    }

    #[test]
    fn a_b_a_source_spans_unchanged_and_b_content_survives() {
        let a_items = fixture(providers::ANTHROPIC);
        let history_a = make_history(providers::ANTHROPIC, "claude-a", a_items.clone());
        let route_a = route(providers::ANTHROPIC, "claude-a");
        let route_b = route(providers::CHAT, "gpt-b");

        let to_b = project(&history_a, &route_b, &opts());
        assert!(!to_b.has_blocking(), "{:?}", to_b.omissions);
        assert!(to_b.protocol_only_count() >= 1);

        // B appends native user/assistant/tool content in its own span.
        let history_b = apply_op(
            &history_a,
            HistoryOp::AppendNative {
                origin: origin(providers::CHAT, "gpt-b"),
                items: vec![
                    json!({"role": "user", "content": "and then?"}),
                    json!({"role": "assistant", "content": "",
                           "tool_calls": [{"id": "call_2", "type": "function",
                               "function": {"name": "bash",
                                            "arguments": "{\"command\": \"pwd\"}"}}]}),
                    json!({"role": "tool", "tool_call_id": "call_2", "content": "/tmp"}),
                    json!({"role": "assistant", "content": "done"}),
                ]
                .into_iter()
                .map(RawJson::new)
                .collect(),
            },
        )
        .unwrap();

        // Source spans are item-for-item identical: A's span untouched, thinking/signature kept.
        assert_eq!(
            history_b.spans[0].items,
            a_items
                .iter()
                .cloned()
                .map(RawJson::new)
                .collect::<Vec<_>>()
        );
        assert_eq!(history_b.spans.len(), 2);

        // Back to A with proven replay for A's exact route: native thinking
        // returns verbatim; B's content is translated, not lost.
        let proven = ProjectionOptions {
            proven_private_replay: vec![route_a.clone()],
            target_supports_images: true,
        };
        let back = project(&history_b, &route_a, &proven);
        assert!(!back.has_blocking(), "{:?}", back.omissions);
        let text = serde_json::to_string(&back.items).unwrap();
        for needle in ["hmm", "sig", "and then?", "/tmp", "done", "a.txt"] {
            assert!(
                text.contains(needle),
                "back-projection lost {needle}: {text}"
            );
        }
        // Without proven replay the same switch omits thinking with a
        // protocol-only diagnostic instead of sending it.
        let unproven = project(&history_b, &route_a, &opts());
        let text = serde_json::to_string(&unproven.items).unwrap();
        assert!(!text.contains("\"hmm\""));
        assert!(unproven.protocol_only_count() >= 1);
    }

    #[test]
    fn blocking_classification_fails_closed() {
        let target = route(providers::CHAT, "gpt-b");
        let cases: Vec<(Vec<Value>, &str)> = vec![
            // Unknown block type.
            (
                vec![json!({"type": "message", "role": "user", "content": [
                    {"type": "vendor_widget", "data": 1}]})],
                "unknown_block",
            ),
            // Unknown field on a known item.
            (
                vec![
                    json!({"type": "message", "role": "user", "vendor_flag": true,
                            "content": [{"type": "input_text", "text": "hi"}]}),
                ],
                "unknown_field",
            ),
            // Unknown item type.
            (
                vec![json!({"type": "web_search_call", "id": "ws_1"})],
                "unknown_item_type",
            ),
            // Orphan tool result: never invent the missing call.
            (
                vec![json!({"type": "function_call_output", "call_id": "nope",
                            "output": "x"})],
                "orphan_tool_result",
            ),
            // Half tool exchange.
            (
                vec![
                    json!({"type": "function_call", "call_id": "c1", "name": "bash",
                            "arguments": "{}"}),
                ],
                "unpaired_tool_call",
            ),
        ];
        for (items, reason) in cases {
            let history = make_history(providers::RESPONSES, "model-a", items);
            let projection = project(&history, &target, &opts());
            assert!(
                projection.blocking().any(|o| o.reason_code == reason),
                "expected {reason}, got {:?}",
                projection.omissions
            );
            // plan_switch refuses and keeps the old model (no plan produced).
            assert!(matches!(
                plan_switch(&history, None, target.clone(), json!({}), &opts()),
                Err(PlanError::Blocking(_))
            ));
        }

        // Image to a target whose capability is unconfirmed: blocking.
        let history = make_history(
            providers::RESPONSES,
            "model-a",
            fixture(providers::RESPONSES),
        );
        let no_images = ProjectionOptions {
            proven_private_replay: Vec::new(),
            target_supports_images: false,
        };
        let projection = project(&history, &target, &no_images);
        assert!(projection
            .blocking()
            .any(|o| o.reason_code == "target_image_capability_unconfirmed"));

        // Unfrozen provider-side attachment reference: blocking, no
        // filename/text substitution.
        let history = make_history(
            providers::ANTHROPIC,
            "claude-a",
            vec![json!({"role": "user", "content": [
                {"type": "image", "source": {"type": "file", "file_id": "file_1"}}]})],
        );
        let projection = project(&history, &target, &opts());
        assert!(projection
            .blocking()
            .any(|o| o.reason_code == "unfrozen_attachment_reference"));

        // Arguments that are not a JSON object cannot become Anthropic input.
        let history = make_history(
            providers::RESPONSES,
            "model-a",
            vec![
                json!({"type": "function_call", "call_id": "c1", "name": "bash",
                       "arguments": "not json"}),
                json!({"type": "function_call_output", "call_id": "c1", "output": "x"}),
            ],
        );
        let projection = project(&history, &route(providers::ANTHROPIC, "claude-b"), &opts());
        assert!(projection
            .blocking()
            .any(|o| o.reason_code == "arguments_not_json_object"));
    }

    #[test]
    fn tool_id_remap_is_stable_paired_and_collision_free() {
        let bad = format!("call_abc|item_xyz_{}", "0".repeat(80));
        let items = vec![
            json!({"type": "function_call", "call_id": bad, "name": "bash",
                   "arguments": "{\"command\": \"pwd\"}"}),
            json!({"type": "function_call_output", "call_id": bad, "output": "/tmp"}),
            // Same source ID reused for a second exchange.
            json!({"type": "function_call", "call_id": bad, "name": "bash",
                   "arguments": "{\"command\": \"ls\"}"}),
            json!({"type": "function_call_output", "call_id": bad, "output": "a.txt"}),
        ];
        let history = make_history(providers::RESPONSES, "model-a", items);
        let target = route(providers::ANTHROPIC, "claude-b");
        let first = project(&history, &target, &opts());
        let second = project(&history, &target, &opts());
        assert_eq!(first.items, second.items, "remap must be deterministic");
        assert!(!first.has_blocking(), "{:?}", first.omissions);
        let mut ids = Vec::new();
        for item in &first.items {
            collect_ids(item, &["id", "tool_use_id"], &mut ids);
        }
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], ids[1], "first pair");
        assert_eq!(ids[2], ids[3], "second pair");
        assert_ne!(ids[0], ids[2], "reused source ID must not collide");
        for id in &ids {
            assert!(
                id.len() <= 64 && !id.contains('|'),
                "invalid anthropic id {id}"
            );
        }
    }

    #[test]
    fn split_merge_source_map_and_boundary_ownership() {
        // Anthropic assistant (thinking+text+tool_use) splits for Responses;
        // the zero-projection thinking still owns a boundary entry.
        let history = make_history(
            providers::ANTHROPIC,
            "claude-a",
            vec![
                json!({"role": "system", "content": "note"}),
                json!({"role": "user", "content": "go"}),
                json!({"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "call_1", "name": "bash",
                     "input": {"command": "ls"}}]}),
                json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1",
                     "content": "a.txt"}]}),
            ],
        );
        let projection = project(&history, &route(providers::RESPONSES, "gpt-b"), &opts());
        assert!(!projection.has_blocking(), "{:?}", projection.omissions);
        let assistant_source = history.active_order[2];
        let split_entries = projection
            .source_map
            .iter()
            .filter(|sources| sources.contains(&assistant_source))
            .count();
        assert_eq!(
            split_entries, 2,
            "text + function_call split: {:?}",
            projection.items
        );
        // Boundary: system is preamble, the rest belongs to turn 0
        // (tool_result user message is not a new turn).
        assert_eq!(projection.boundary_map[0].turn, TurnAnchor::Preamble);
        for entry in &projection.boundary_map[1..] {
            assert!(matches!(entry.turn, TurnAnchor::Turn { turn_index: 0, .. }));
        }
        assert_eq!(turn_anchors(&history).len(), 1);

        // Responses assistant text + function_call merge for Anthropic.
        let history = make_history(
            providers::RESPONSES,
            "model-a",
            vec![
                json!({"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "go"}]}),
                json!({"type": "message", "role": "assistant",
                       "content": [{"type": "output_text", "text": "Checking."}]}),
                json!({"type": "function_call", "call_id": "call_1", "name": "bash",
                       "arguments": "{\"command\": \"ls\"}"}),
                json!({"type": "function_call_output", "call_id": "call_1",
                       "output": "a.txt"}),
            ],
        );
        let projection = project(&history, &route(providers::ANTHROPIC, "claude-b"), &opts());
        assert!(!projection.has_blocking(), "{:?}", projection.omissions);
        let merged = projection
            .source_map
            .iter()
            .find(|sources| sources.len() == 2)
            .expect("assistant text and tool_use merge into one message");
        assert_eq!(
            *merged,
            vec![history.active_order[1], history.active_order[2]]
        );
    }

    #[test]
    fn history_operations_advance_revision_without_rewriting_spans() {
        let base = make_history(
            providers::ANTHROPIC,
            "claude-a",
            vec![
                json!({"role": "user", "content": "go"}),
                json!({"role": "assistant", "content": [
                    {"type": "text", "text": "ok"}]}),
            ],
        );
        let original_span = base.spans[0].clone();

        // Note appended inside the last item: item count unchanged.
        let amended = apply_op(
            &base,
            HistoryOp::AmendMappedBlocks {
                source: base.active_order[1],
                block_index: Some(1),
                replacement: RawJson::new(json!({"type": "text", "text": "[note]"})),
            },
        )
        .unwrap();
        assert_eq!(amended.revision, base.revision + 1);
        assert_eq!(amended.parent, Some(base.revision));
        assert_eq!(amended.spans[0], original_span);
        let projection = project(&amended, &route(providers::ANTHROPIC, "claude-b"), &opts());
        assert!(serde_json::to_string(&projection.items)
            .unwrap()
            .contains("[note]"));

        // Insert a missing-tool repair mid-history, then deactivate a range
        // (rewind): source material remains, active context shrinks.
        let inserted = apply_op(
            &amended,
            HistoryOp::InsertNative {
                position: InsertPosition::After(amended.active_order[0]),
                origin: origin(providers::ANTHROPIC, "claude-a"),
                items: vec![RawJson::new(json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "repair",
                     "content": "repaired"}]}))],
            },
        )
        .unwrap();
        assert_eq!(inserted.active_order.len(), 3);
        let rewound = apply_op(&inserted, HistoryOp::DeactivateRange { start: 1, end: 3 }).unwrap();
        assert_eq!(rewound.active_order.len(), 1);
        assert_eq!(rewound.spans[0], original_span);

        // ReplaceActive (compaction-style) keeps selected sources only.
        let replaced = apply_op(
            &inserted,
            HistoryOp::ReplaceActive {
                active_order: vec![inserted.active_order[0]],
            },
        )
        .unwrap();
        assert_eq!(replaced.active_order, vec![inserted.active_order[0]]);

        // Route-scoped suppression: same route suppresses, another route
        // re-checks the source material instead of inheriting the strip.
        let with_image = make_history(
            providers::ANTHROPIC,
            "claude-a",
            vec![json!({"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image", "source": {"type": "base64",
                    "media_type": "image/png", "data": "QUJD"}}]})],
        );
        let route_b = route(providers::CHAT, "gpt-b");
        let suppressed = apply_op(
            &with_image,
            HistoryOp::SuppressForRoute {
                route: route_b.clone(),
                source: with_image.active_order[0],
                block_index: Some(1),
            },
        )
        .unwrap();
        let to_b = project(&suppressed, &route_b, &opts());
        assert!(!serde_json::to_string(&to_b.items).unwrap().contains("QUJD"));
        assert!(to_b
            .omissions
            .iter()
            .any(|o| o.reason_code == "route_scoped_suppression"));
        let to_c = project(&suppressed, &route(providers::RESPONSES, "gpt-c"), &opts());
        assert!(serde_json::to_string(&to_c.items).unwrap().contains("QUJD"));
    }

    #[test]
    fn plan_and_stub_interfaces_are_honest() {
        let history = make_history(
            providers::RESPONSES,
            "model-a",
            fixture(providers::RESPONSES),
        );
        let target = route(providers::ANTHROPIC, "claude-b");
        let plan = plan_switch(
            &history,
            Some(route(providers::RESPONSES, "model-a")),
            target.clone(),
            json!({"model": "claude-b", "effort": "high"}),
            &opts(),
        )
        .unwrap();
        assert_eq!(plan.base_revision, history.revision);
        assert!(plan.projection.protocol_only_count() >= 1);
        assert!(plan.reset_plan.clear_last_wire);

        // Secrets never ride along in a plan.
        assert!(matches!(
            plan_switch(
                &history,
                None,
                target.clone(),
                json!({"api_key": "sk-nope"}),
                &opts()
            ),
            Err(PlanError::SecretInConfig(_))
        ));
        // Unknown target format and secret-looking route are refused.
        assert!(plan_switch(&history, None, route("vendor-x", "m"), json!({}), &opts()).is_err());
        assert!(
            RouteKey::new("openai-chat", "m", "https://u:p@host/?token=x")
                .validate()
                .is_err()
        );

        // Commit/recover are explicit P0 stubs, not fake transactions.
        let store = UnwiredStore;
        assert!(matches!(
            store.commit(Path::new("/tmp"), &plan),
            Err(HandoffIoError::NotWiredP0)
        ));
        assert!(matches!(
            store.recover(Path::new("/tmp")),
            Err(HandoffIoError::NotWiredP0)
        ));

        // Only conversation turns may advance history.
        assert!(RequestPurpose::Conversation.may_advance_history());
        for purpose in [
            RequestPurpose::OneShot,
            RequestPurpose::Compaction,
            RequestPurpose::Judge,
        ] {
            assert!(!purpose.may_advance_history());
        }
    }

    #[test]
    fn proven_route_replays_verbatim_others_do_not() {
        // Unknown vendor field + private reasoning on the exact origin route.
        let items = vec![
            json!({"type": "message", "role": "user", "vendor_flag": {"x": 1},
                   "content": [{"type": "input_text", "text": "hi"}]}),
            json!({"type": "reasoning", "id": "rs_1",
                   "encrypted_content": "enc", "summary": []}),
        ];
        let history = make_history(providers::RESPONSES, "model-a", items.clone());
        let same = route(providers::RESPONSES, "model-a");
        let proven = ProjectionOptions {
            proven_private_replay: vec![same.clone()],
            target_supports_images: true,
        };
        let projection = project(&history, &same, &proven);
        assert_eq!(projection.items, items, "proven route replays verbatim");
        assert!(projection.omissions.is_empty());

        // Same format, different model: unknown field blocks, reasoning is
        // protocol-only. Same format is not compatibility.
        let other = project(&history, &route(providers::RESPONSES, "model-b"), &opts());
        assert!(other.blocking().any(|o| o.reason_code == "unknown_field"));
        assert!(other
            .omissions
            .iter()
            .any(|o| o.severity == Severity::ProtocolOnly));
    }
}
