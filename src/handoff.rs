//! Model-context handoff (P0): authoritative source history + per-target projection.
//!
//! Spec: MODEL-CONTEXT-HANDOFF-TASK (user upload, baseline f490325; line anchors
//! re-based on 2fbec8d). P0 closed the interface: types, a pure projector with
//! field-level diagnostics, history operations, source/turn anchors and an
//! explicit request purpose. P1 (this revision) adds the persisted
//! `.state/handoff/` commit protocol — versioned authoritative records,
//! staging + manifest, a single atomic HEAD replace as the commit point,
//! mirror refresh after commit, and recovery that distinguishes an
//! unfinished transaction from an external edit. Nothing is wired into the
//! real switch entry points yet (switch_api / control / ui are untouched);
//! P2 wires Web/TUI. `UnwiredStore` remains for callers that must report
//! `NotWiredP0` instead of transacting.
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

// P1: storage layer implemented, entry-point wiring lands in P2 (dead_code allowed in main.rs).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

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

/// Apply a batch of operations as ONE revision: the ops run in order
/// against intermediate states, but the result's revision is
/// `base + 1` and its parent is `base`, however many ops the batch
/// holds. An empty batch returns the history unchanged (no revision
/// is minted for a no-op checkpoint).
pub fn apply_ops(history: &HistoryV1, ops: Vec<HistoryOp>) -> Result<HistoryV1, String> {
    if ops.is_empty() {
        history.validate()?;
        return Ok(history.clone());
    }
    let base = history.revision;
    let mut next = history.clone();
    for op in ops {
        next = apply_op(&next, op)?;
    }
    next.revision = base + 1;
    next.parent = Some(base);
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
                // A secret-looking key only matters when it carries a
                // string value; pricing_per_token-style numbers/objects
                // are configuration, not credentials.
                if (matches!(
                    lower.as_str(),
                    "api_key" | "apikey" | "token" | "authorization" | "password" | "secret"
                ) || lower.ends_with("_api_key")
                    || lower.ends_with("_token"))
                    && lower != "pricing_per_token"
                    && child.as_str().is_some_and(|v| !v.is_empty())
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

/// Build a fork child's authoritative history from a committed parent
/// record, keeping the first `keep_items` items of the parent's working
/// view (projection). Only active sources up to that boundary are copied
/// — including zero-projection sources (e.g. omitted reasoning) that sit
/// before it — renumbered into fresh spans holding exactly the kept
/// items, so no future or deactivated material travels to the child and
/// no parent span file is shared. Overlays and policy bindings on kept
/// sources are remapped; the rest are dropped. A cut that splits one
/// source item across kept/dropped projection items is ambiguous and
/// refused rather than guessed. The child starts at revision 1 with no
/// parent revision: it is an independent session, not a continuation of
/// the parent's commit chain.
pub fn fork_history(
    record: &CommittedRecord,
    keep_items: usize,
) -> Result<(HistoryV1, Vec<Vec<SourceRef>>), String> {
    let history = &record.history;
    if keep_items > record.source_map.len() {
        return Err(format!(
            "fork keeps {keep_items} items but the committed view has {}",
            record.source_map.len()
        ));
    }
    // Active boundary: everything before the first dropped projection
    // item's first source. A source appearing on both sides of the cut
    // was split by projection; keeping half of it cannot be expressed.
    let kept_active: &[SourceRef] = if keep_items == record.source_map.len() {
        &history.active_order
    } else if keep_items == 0 {
        &[]
    } else {
        let boundary = record.source_map[keep_items]
            .first()
            .copied()
            .ok_or_else(|| "fork boundary item has no source; refusing to guess".to_string())?;
        if record.source_map[..keep_items]
            .iter()
            .flatten()
            .any(|source| *source == boundary)
        {
            return Err(
                "fork cut splits one source item across the boundary; refusing to guess"
                    .to_string(),
            );
        }
        let at = history
            .active_order
            .iter()
            .position(|source| *source == boundary)
            .ok_or_else(|| "fork boundary source is not in the active history".to_string())?;
        &history.active_order[..at]
    };
    // Renumber kept items into fresh spans, grouping consecutive items
    // from one original span so origins stay exact.
    let mut spans: Vec<NativeSpan> = Vec::new();
    let mut remap: std::collections::HashMap<SourceRef, SourceRef> =
        std::collections::HashMap::new();
    let mut previous: Option<SourceRef> = None;
    for source in kept_active {
        let span = history
            .spans
            .iter()
            .find(|span| span.id == source.span_id)
            .ok_or_else(|| format!("active source {source:?} has no span"))?;
        let item = span
            .items
            .get(source.item_index)
            .ok_or_else(|| format!("active source {source:?} is outside its span"))?;
        let continues = previous.is_some_and(|prev| {
            prev.span_id == source.span_id && prev.item_index + 1 == source.item_index
        });
        if !continues {
            spans.push(NativeSpan {
                id: spans.len() as SpanId + 1,
                origin: span.origin.clone(),
                items: Vec::new(),
            });
        }
        let child_span = spans.last_mut().unwrap();
        let child_ref = SourceRef::new(child_span.id, child_span.items.len());
        child_span.items.push(item.clone());
        remap.insert(*source, child_ref);
        previous = Some(*source);
    }
    let active_order: Vec<SourceRef> = kept_active.iter().map(|source| remap[source]).collect();
    let overlays = history
        .overlays
        .iter()
        .filter_map(|overlay| match overlay {
            Overlay::AmendedBlock {
                source,
                block_index,
                replacement,
            } => remap.get(source).map(|mapped| Overlay::AmendedBlock {
                source: *mapped,
                block_index: *block_index,
                replacement: replacement.clone(),
            }),
            Overlay::Deactivated { .. } => None,
            Overlay::SuppressedForRoute {
                route,
                source,
                block_index,
            } => remap.get(source).map(|mapped| Overlay::SuppressedForRoute {
                route: route.clone(),
                source: *mapped,
                block_index: *block_index,
            }),
        })
        .collect();
    let policy_bindings = history
        .policy_bindings
        .iter()
        .filter_map(|binding| {
            remap.get(&binding.source).map(|mapped| PolicyBinding {
                source: *mapped,
                policy: binding.policy,
                decision_id: binding.decision_id.clone(),
            })
        })
        .collect();
    let source_map = record.source_map[..keep_items]
        .iter()
        .map(|entry| {
            entry
                .iter()
                .map(|source| {
                    remap.get(source).copied().ok_or_else(|| {
                        format!("kept projection item source {source:?} is not active")
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let child = HistoryV1 {
        version: 1,
        revision: 1,
        parent: None,
        spans,
        active_order,
        overlays,
        policy_bindings,
    };
    child.validate()?;
    Ok((child, source_map))
}

// ---- persisted commit protocol (P1) ----------------------------------------------------------------- //
//
// Layout under `<session>/.state/handoff/`:
//   HEAD                      {"revision": n, "manifest_sha256": hex} — the
//                             single atomic replace that is the commit point
//   lock                      exclusive advisory lock (read+write open)
//   spans/span-<id>.json      immutable NativeSpan payloads, written once
//   rev-<n>/manifest.json     Manifest (digests of everything below + mirrors)
//   rev-<n>/history.json      HistoryV1 with `spans` emptied (ids in manifest)
//   rev-<n>/plan.json         optional SwitchPlan (P2 switch commits)
//   rev-<n>/transcript.json   optional mirror payload, omitted when the
//                             transcript regenerates from the projection
//   rev-<n>/config.json       optional mirror payload, present when the
//                             commit refreshed config.json (recovery needs
//                             the exact bytes; a digest alone cannot
//                             rebuild the mirror after a post-HEAD crash)
//   staging-<unique>/         a rev-<n> under construction, renamed into place
//
// Mirrors live outside: `<session>/transcript.json`, `<session>/config.json`
// and the identity fields patched into `<session>/.state/meta.json`.
// Commit order: validate -> check base against HEAD -> record old mirror
// digests -> write new spans -> write staging -> rename to rev-<n> ->
// atomic HEAD replace (commit point) -> refresh mirrors -> clean staging.
// A crash before HEAD leaves A authoritative (orphan staging/rev/span files
// are cleaned or reused by recovery/retry); a crash after HEAD is completed
// idempotently by `recover`. Mirror bytes matching neither the new nor the
// old digest are an external edit and are never overwritten.

/// Manifest schema this build writes and accepts. Anything else is
/// `UnsupportedVersion` and the disk is left untouched.
pub const MANIFEST_SCHEMA: u32 = 1;

const TRANSCRIPT_MIRROR: &str = "transcript.json";
const CONFIG_MIRROR: &str = "config.json";

/// Content identity of one file. The absent file is `sha256 == ""`,
/// `len == 0` — distinguishable from an empty file, whose sha256 is the
/// well-known empty-input digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDigest {
    pub sha256: String,
    pub len: u64,
}

impl FileDigest {
    pub fn of(bytes: &[u8]) -> Self {
        use sha2::{Digest as _, Sha256};
        Self {
            sha256: crate::osutil::hex_lower(&Sha256::digest(bytes)),
            len: bytes.len() as u64,
        }
    }

    pub fn absent() -> Self {
        Self {
            sha256: String::new(),
            len: 0,
        }
    }

    pub fn is_absent(&self) -> bool {
        self.sha256.is_empty()
    }
}

/// The compatibility mirrors a commit publishes after the HEAD commit point.
#[derive(Clone, Debug, PartialEq)]
pub struct MirrorSet {
    /// Exact `{"items": [...]}` bytes for `<session>/transcript.json`. When
    /// the parsed items equal the projection of the committed history on
    /// the committed route, no payload is stored and the mirror is the
    /// regenerated bytes (so a merely reformatted caller copy is normalized
    /// to the regenerated form and the digest records that form).
    pub transcript: Vec<u8>,
    /// `Some(bytes)` refreshes `<session>/config.json` to exactly these
    /// bytes; `None` leaves the file alone and records its current digest
    /// as the expected mirror, so a later change reads as an external edit.
    pub config: Option<Vec<u8>>,
    /// Identity fields merged into `.state/meta.json` (e.g. transcript_sha,
    /// edit_pending, accepted_revision). Must be a JSON object; other meta
    /// fields (counters) are preserved.
    pub meta_identity: Value,
}

/// One revision commit. `base_revision: None` is the first import and
/// requires that no HEAD exists; `Some(n)` requires HEAD at `n` and a
/// history with `revision > n`, `parent == Some(n)` (merging several
/// history ops into one revision is the caller's job). `plan` is stored
/// beside the manifest for the P2 switch path; it does not drive P1.
#[derive(Clone, Debug, PartialEq)]
pub struct CommitRequest {
    pub history: HistoryV1,
    pub base_revision: Option<u64>,
    pub route: RouteKey,
    pub accepted_revision: Option<u64>,
    pub mirrors: MirrorSet,
    pub plan: Option<SwitchPlan>,
    /// Source map of the working view the transcript mirror carries:
    /// `source_map[i]` lists the source items transcript item `i` came
    /// from. Stored in the manifest and handed back on load, so a
    /// restart reconciles against the exact mapping the last save
    /// committed instead of re-deriving it from item equality.
    pub source_map: Vec<Vec<SourceRef>>,
}

/// Per-revision manifest: the recovery contract. `mirrors` are the digests
/// the mirror files must have once the transaction completes,
/// `old_mirrors` the digests observed just before commit (a mirror still at
/// its old digest means the post-HEAD refresh did not finish; anything else
/// is an external edit). `files` digests every payload in the rev directory
/// and every referenced span (`spans/span-<id>.json` keys).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub revision: u64,
    pub parent: Option<u64>,
    pub base_revision: Option<u64>,
    pub route: RouteKey,
    pub accepted_revision: Option<u64>,
    pub span_ids: Vec<SpanId>,
    pub mirrors: BTreeMap<String, FileDigest>,
    pub old_mirrors: BTreeMap<String, FileDigest>,
    pub files: BTreeMap<String, FileDigest>,
    pub meta_identity: Value,
    pub transcript_regenerable: bool,
    pub created_unix: u64,
    /// Working-view source map committed with this revision (see
    /// `CommitRequest::source_map`). Defaulted so manifests written
    /// before the field existed still parse.
    #[serde(default)]
    pub source_map: Vec<Vec<SourceRef>>,
}

/// A committed revision reassembled from disk (spans joined back into the
/// history, transcript payload or regenerated bytes resolved).
#[derive(Clone, Debug, PartialEq)]
pub struct CommittedRecord {
    pub revision: u64,
    pub history: HistoryV1,
    pub route: RouteKey,
    pub accepted_revision: Option<u64>,
    /// Final mirror bytes for transcript.json (payload, or regenerated from
    /// the projection when `manifest.transcript_regenerable`).
    pub transcript: Vec<u8>,
    /// Config mirror payload when the commit refreshed config.json; `None`
    /// when the commit left config alone (only its digest is recorded).
    pub config_payload: Option<Vec<u8>>,
    pub plan: Option<SwitchPlan>,
    /// The manifest's working-view source map, lifted out for callers.
    pub source_map: Vec<Vec<SourceRef>>,
    pub manifest: Manifest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoverOutcome {
    /// No committed handoff record; the session is unmigrated and recovery
    /// created nothing (orphan staging from a crashed first import may have
    /// been cleaned).
    NoRecord,
    /// HEAD revision whose mirrors already match the manifest.
    Consistent {
        revision: u64,
        /// config.json matches neither committed nor predecessor digest
        /// (a non-route config edit after the last history commit). It
        /// was left exactly as found; the digest refreshes on the next
        /// history commit. This never blocks transcript repair.
        config_external: bool,
    },
    /// HEAD revision whose unfinished mirror refresh recovery completed.
    /// Until this returns, the session must not run a turn on either route:
    /// it is committed to the new revision, never "switched back".
    Repaired {
        revision: u64,
        config_external: bool,
    },
}

#[derive(Debug)]
pub enum HandoffIoError {
    Io(String),
    RevisionConflict {
        expected: u64,
        found: u64,
    },
    /// Committed data failed parsing or digest verification. The disk is
    /// left exactly as found for diagnosis.
    Corrupt(String),
    UnsupportedVersion(u32),
    /// A mirror file matches neither the committed nor the pre-commit
    /// digest: someone else edited it. It is not overwritten.
    ExternalEdit(String),
    Locked,
    /// Persistence deliberately not wired (UnwiredStore).
    NotWiredP0,
}

impl std::fmt::Display for HandoffIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "handoff io error: {e}"),
            Self::RevisionConflict { expected, found } => {
                write!(f, "revision conflict: expected {expected}, found {found}")
            }
            Self::Corrupt(e) => write!(f, "handoff record corrupt: {e}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported handoff schema version {v}"),
            Self::ExternalEdit(e) => write!(f, "external edit detected: {e}"),
            Self::Locked => write!(f, "handoff store is locked by another process"),
            Self::NotWiredP0 => {
                write!(
                    f,
                    "handoff persistence is not wired yet (P0 interface only)"
                )
            }
        }
    }
}

impl std::error::Error for HandoffIoError {}

impl From<std::io::Error> for HandoffIoError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::WouldBlock {
            Self::Locked
        } else {
            Self::Io(err.to_string())
        }
    }
}

type HResult<T> = Result<T, HandoffIoError>;

fn io_ctx<T>(result: std::io::Result<T>, context: &str) -> HResult<T> {
    result.map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            HandoffIoError::Locked
        } else {
            HandoffIoError::Io(format!("{context}: {e}"))
        }
    })
}

fn corrupt<T>(message: impl Into<String>) -> HResult<T> {
    Err(HandoffIoError::Corrupt(message.into()))
}

/// The storage interface P2 wires into the switch/save paths.
pub trait HandoffStore {
    fn is_migrated(&self, session_dir: &Path) -> bool;
    /// Read-only assembly of the committed record (digests verified).
    /// Mirrors are not refreshed and nothing is cleaned; mirror divergence
    /// still returns the record — the caller decides to `recover`.
    fn load(&self, session_dir: &Path) -> HResult<Option<CommittedRecord>>;
    /// Commit one revision; returns its revision. An error whose message
    /// starts with `committed:` means HEAD already moved and only the
    /// mirror refresh failed — run `recover`, do not retry as if uncommitted.
    fn commit(&self, session_dir: &Path, request: &CommitRequest) -> HResult<u64>;
    fn recover(&self, session_dir: &Path) -> HResult<RecoverOutcome>;
}

/// The P0 store: every operation reports `NotWiredP0` (is_migrated still
/// answers the read-only HEAD-existence fact).
pub struct UnwiredStore;

impl HandoffStore for UnwiredStore {
    fn is_migrated(&self, session_dir: &Path) -> bool {
        FsHandoffStore::is_migrated(session_dir)
    }
    fn load(&self, _session_dir: &Path) -> HResult<Option<CommittedRecord>> {
        Err(HandoffIoError::NotWiredP0)
    }
    fn commit(&self, _session_dir: &Path, _request: &CommitRequest) -> HResult<u64> {
        Err(HandoffIoError::NotWiredP0)
    }
    fn recover(&self, _session_dir: &Path) -> HResult<RecoverOutcome> {
        Err(HandoffIoError::NotWiredP0)
    }
}

/// Crash-injection points for tests: hitting one returns an `Io` error
/// simulating process death at that exact step, leaving disk state behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // variant names are the spec's crash points
pub(crate) enum FailPoint {
    AfterStaging,
    AfterRevRename,
    AfterHead,
    AfterTranscriptMirror,
    AfterConfigMirror,
}

/// Filesystem-backed store implementing the layout above. Stateless; every
/// operation takes the session directory and serializes on the handoff lock
/// (except the unmigrated no-op paths, which create nothing).
pub struct FsHandoffStore;

struct Paths {
    session: PathBuf,
    state: PathBuf,
    handoff: PathBuf,
    spans: PathBuf,
    head: PathBuf,
    lock: PathBuf,
    transcript: PathBuf,
    config: PathBuf,
    meta: PathBuf,
}

fn paths(session_dir: &Path) -> Paths {
    let state = session_dir.join(".state");
    let handoff = state.join("handoff");
    Paths {
        session: session_dir.to_path_buf(),
        spans: handoff.join("spans"),
        head: handoff.join("HEAD"),
        lock: handoff.join("lock"),
        transcript: session_dir.join(TRANSCRIPT_MIRROR),
        config: session_dir.join(CONFIG_MIRROR),
        meta: state.join("meta.json"),
        state,
        handoff,
    }
}

impl Paths {
    fn rev_dir(&self, revision: u64) -> PathBuf {
        self.handoff.join(format!("rev-{revision}"))
    }
    fn span_path(&self, id: SpanId) -> PathBuf {
        self.spans.join(format!("span-{id}.json"))
    }
}

fn span_file_key(id: SpanId) -> String {
    format!("spans/span-{id}.json")
}

struct LockGuard(std::fs::File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        crate::osutil::unlock_file(&self.0);
    }
}

/// Open (creating if needed) and exclusively lock the handoff lock file.
/// Read+write open: Windows LockFileEx requires it. Callers must not call
/// this for an unmigrated session they mean to leave untouched.
fn acquire_lock(paths: &Paths) -> HResult<LockGuard> {
    let file = io_ctx(
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&paths.lock),
        "open handoff lock",
    )?;
    io_ctx(
        crate::osutil::lock_file(&file, true, true),
        "lock handoff store",
    )?;
    Ok(LockGuard(file))
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

#[derive(Clone, Debug)]
struct Head {
    revision: u64,
    manifest_sha256: String,
}

/// Read HEAD without creating anything. `Ok(None)` = unmigrated.
fn read_head(paths: &Paths) -> HResult<Option<Head>> {
    let bytes = match crate::osutil::read_bytes(&paths.head) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(HandoffIoError::Io(format!("read HEAD: {e}"))),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => return corrupt(format!("HEAD is not valid JSON: {e}")),
    };
    let revision = value.get("revision").and_then(Value::as_u64);
    let manifest_sha256 = value
        .get("manifest_sha256")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match (revision, manifest_sha256) {
        (Some(revision), Some(sha)) => Ok(Some(Head {
            revision,
            manifest_sha256: sha.to_string(),
        })),
        _ => corrupt("HEAD lacks revision/manifest_sha256"),
    }
}

/// Read a mirror file: `Ok(None)` when absent, error otherwise.
fn read_optional(path: &Path) -> HResult<Option<Vec<u8>>> {
    match crate::osutil::read_bytes(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(HandoffIoError::Io(format!("read {}: {e}", path.display()))),
    }
}

fn digest_of_optional(bytes: &Option<Vec<u8>>) -> FileDigest {
    bytes
        .as_deref()
        .map(FileDigest::of)
        .unwrap_or_else(FileDigest::absent)
}

/// Read a file a committed manifest references and verify its digest.
/// A missing or mismatching payload is corruption, not an IO hiccup.
fn read_committed_file(path: &Path, expected: &FileDigest, label: &str) -> HResult<Vec<u8>> {
    let bytes = match crate::osutil::read_bytes(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return corrupt(format!("committed file {label} is missing"));
        }
        Err(e) => return Err(HandoffIoError::Io(format!("read {label}: {e}"))),
    };
    if FileDigest::of(&bytes) != *expected {
        return corrupt(format!("committed file {label} digest mismatch"));
    }
    Ok(bytes)
}

/// Parse and verify the manifest HEAD points at. Schema is checked before
/// the digest so a newer-format record reports UnsupportedVersion (and is
/// retained) instead of generic corruption.
fn read_manifest(paths: &Paths, head: &Head) -> HResult<Manifest> {
    read_manifest_at(paths, head.revision, Some(&head.manifest_sha256))
}

/// `expected_sha` is HEAD's manifest digest for the head revision; a
/// historical revision (`load_revision`) has no HEAD digest to check
/// against, so its manifest is verified structurally and through the
/// payload digests it records instead.
fn read_manifest_at(paths: &Paths, revision: u64, expected_sha: Option<&str>) -> HResult<Manifest> {
    let path = paths.rev_dir(revision).join("manifest.json");
    let bytes = match crate::osutil::read_bytes(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return corrupt(format!("manifest for revision {} is missing", revision));
        }
        Err(e) => return Err(HandoffIoError::Io(format!("read manifest: {e}"))),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => return corrupt(format!("manifest is not valid JSON: {e}")),
    };
    let schema = value.get("schema").and_then(Value::as_u64);
    match schema {
        Some(s) if s == MANIFEST_SCHEMA as u64 => {}
        Some(s) => {
            return Err(HandoffIoError::UnsupportedVersion(
                s.min(u32::MAX as u64) as u32
            ));
        }
        None => return corrupt("manifest schema missing"),
    }
    if let Some(expected) = expected_sha {
        if FileDigest::of(&bytes).sha256 != expected {
            return corrupt("manifest digest does not match HEAD");
        }
    }
    let manifest: Manifest = match serde_json::from_value(value) {
        Ok(manifest) => manifest,
        Err(e) => return corrupt(format!("manifest does not parse: {e}")),
    };
    if manifest.revision != revision {
        return corrupt(format!(
            "manifest revision {} != requested revision {}",
            manifest.revision, revision
        ));
    }
    Ok(manifest)
}

/// Structural checks on a manifest beyond its digest (which only proves
/// HEAD and manifest agree, not that the manifest is self-consistent).
fn validate_manifest(manifest: &Manifest) -> HResult<()> {
    if let Err(e) = manifest.route.validate() {
        return corrupt(format!("manifest route invalid: {e}"));
    }
    if !manifest.meta_identity.is_object() {
        return corrupt("manifest meta_identity is not an object");
    }
    if let Some(base) = manifest.base_revision {
        if manifest.parent != Some(base) || manifest.revision <= base {
            return corrupt("manifest base_revision/parent/revision inconsistent");
        }
    }
    if let Some(accepted) = manifest.accepted_revision {
        if accepted > manifest.revision {
            return corrupt("manifest accepted_revision beyond revision");
        }
    }
    let mut ids = HashSet::new();
    for id in &manifest.span_ids {
        if !ids.insert(*id) {
            return corrupt(format!("manifest repeats span id {id}"));
        }
    }
    for map_name in ["mirrors", "old_mirrors"] {
        let map = if map_name == "mirrors" {
            &manifest.mirrors
        } else {
            &manifest.old_mirrors
        };
        if map.len() != 2
            || !map.contains_key(TRANSCRIPT_MIRROR)
            || !map.contains_key(CONFIG_MIRROR)
        {
            return corrupt(format!("manifest {map_name} must hold transcript+config"));
        }
    }
    if manifest.mirrors[TRANSCRIPT_MIRROR].is_absent() {
        return corrupt("manifest transcript mirror is absent");
    }
    // files: exactly history + referenced spans + the payloads the flags imply.
    let mut allowed: HashSet<String> = manifest
        .span_ids
        .iter()
        .map(|id| span_file_key(*id))
        .collect();
    allowed.insert("history.json".to_string());
    allowed.insert("plan.json".to_string());
    allowed.insert(TRANSCRIPT_MIRROR.to_string());
    allowed.insert(CONFIG_MIRROR.to_string());
    for key in manifest.files.keys() {
        if !allowed.contains(key) {
            return corrupt(format!("manifest files holds unknown entry {key}"));
        }
    }
    if !manifest.files.contains_key("history.json") {
        return corrupt("manifest files lacks history.json");
    }
    for id in &manifest.span_ids {
        if !manifest.files.contains_key(&span_file_key(*id)) {
            return corrupt(format!("manifest files lacks span {id} digest"));
        }
    }
    let has_transcript_payload = manifest.files.contains_key(TRANSCRIPT_MIRROR);
    if manifest.transcript_regenerable == has_transcript_payload {
        return corrupt("transcript payload presence contradicts transcript_regenerable");
    }
    // A config mirror that changed must carry its payload, or recovery
    // could never rebuild it.
    if manifest.mirrors[CONFIG_MIRROR] != manifest.old_mirrors[CONFIG_MIRROR]
        && !manifest.files.contains_key(CONFIG_MIRROR)
    {
        return corrupt("config mirror changed without a stored payload");
    }
    Ok(())
}

/// Assemble the committed record HEAD points at, verifying every digest.
/// Caller holds the lock.
fn read_committed(paths: &Paths, head: &Head) -> HResult<CommittedRecord> {
    let manifest = read_manifest(paths, head)?;
    read_committed_manifest(paths, manifest)
}

/// Assemble one historical revision's record from its manifest,
/// verifying every payload digest the manifest records. Caller holds
/// the lock.
fn read_committed_manifest(paths: &Paths, manifest: Manifest) -> HResult<CommittedRecord> {
    validate_manifest(&manifest)?;
    let rev_dir = paths.rev_dir(manifest.revision);

    let history_bytes = read_committed_file(
        &rev_dir.join("history.json"),
        &manifest.files["history.json"],
        "history.json",
    )?;
    let mut history: HistoryV1 = match serde_json::from_slice(&history_bytes) {
        Ok(history) => history,
        Err(e) => return corrupt(format!("history.json does not parse: {e}")),
    };
    if history.version != 1 {
        return Err(HandoffIoError::UnsupportedVersion(history.version));
    }
    if !history.spans.is_empty() {
        return corrupt("history.json must store spans separately (spans not empty)");
    }
    if history.revision != manifest.revision || history.parent != manifest.parent {
        return corrupt("history.json revision/parent disagree with manifest");
    }
    let mut spans = Vec::with_capacity(manifest.span_ids.len());
    for id in &manifest.span_ids {
        let key = span_file_key(*id);
        let bytes = read_committed_file(&paths.span_path(*id), &manifest.files[&key], &key)?;
        let span: NativeSpan = match serde_json::from_slice(&bytes) {
            Ok(span) => span,
            Err(e) => return corrupt(format!("{key} does not parse: {e}")),
        };
        if span.id != *id {
            return corrupt(format!("{key} holds span id {}", span.id));
        }
        spans.push(span);
    }
    history.spans = spans;
    if let Err(e) = history.validate() {
        return corrupt(format!("committed history invalid: {e}"));
    }

    let plan = match manifest.files.get("plan.json") {
        Some(digest) => {
            let bytes = read_committed_file(&rev_dir.join("plan.json"), digest, "plan.json")?;
            match serde_json::from_slice::<SwitchPlan>(&bytes) {
                Ok(plan) => Some(plan),
                Err(e) => return corrupt(format!("plan.json does not parse: {e}")),
            }
        }
        None => None,
    };

    let transcript = if manifest.transcript_regenerable {
        let projection = project(
            &history,
            &manifest.route,
            &ProjectionOptions {
                proven_private_replay: vec![manifest.route.clone()],
                target_supports_images: true,
            },
        );
        let bytes = crate::agent::transcript_json_bytes(&projection.items);
        if FileDigest::of(&bytes) != manifest.mirrors[TRANSCRIPT_MIRROR] {
            return corrupt("regenerated transcript digest mismatch");
        }
        bytes
    } else {
        let bytes = read_committed_file(
            &rev_dir.join(TRANSCRIPT_MIRROR),
            &manifest.files[TRANSCRIPT_MIRROR],
            TRANSCRIPT_MIRROR,
        )?;
        if FileDigest::of(&bytes) != manifest.mirrors[TRANSCRIPT_MIRROR] {
            return corrupt("transcript payload digest != mirror digest");
        }
        bytes
    };

    let config_payload = match manifest.files.get(CONFIG_MIRROR) {
        Some(digest) => {
            let bytes = read_committed_file(&rev_dir.join(CONFIG_MIRROR), digest, CONFIG_MIRROR)?;
            if FileDigest::of(&bytes) != manifest.mirrors[CONFIG_MIRROR] {
                return corrupt("config payload digest != mirror digest");
            }
            Some(bytes)
        }
        None => None,
    };

    Ok(CommittedRecord {
        revision: manifest.revision,
        route: manifest.route.clone(),
        accepted_revision: manifest.accepted_revision,
        history,
        transcript,
        config_payload,
        plan,
        source_map: manifest.source_map.clone(),
        manifest,
    })
}

/// Merge identity fields into `.state/meta.json`, preserving other fields.
/// A missing/corrupt/non-object meta is rebuilt from the identity alone
/// (meta counters are best-effort state; the identity is authoritative).
/// Returns whether the file was rewritten. Serialization is serde pretty
/// JSON — semantically identical to the existing writer, formatting may
/// differ on the patch that changes identity fields.
fn patch_meta(paths: &Paths, identity: &Value) -> HResult<bool> {
    let existing = read_optional(&paths.meta)?;
    // Only a valid existing object can be left as-is; a missing, corrupt or
    // non-object meta is rebuilt from the identity fields.
    let (mut object, existing_valid) = match &existing {
        Some(bytes) => match serde_json::from_slice::<Value>(bytes) {
            Ok(Value::Object(map)) => (map, true),
            _ => (Map::new(), false),
        },
        None => (Map::new(), false),
    };
    let before = Value::Object(object.clone());
    if let Value::Object(fields) = identity {
        for (key, value) in fields {
            object.insert(key.clone(), value.clone());
        }
    }
    let after = Value::Object(object);
    if existing_valid && before == after {
        return Ok(false);
    }
    let mut bytes = serde_json::to_vec_pretty(&after)
        .map_err(|e| HandoffIoError::Io(format!("serialize meta: {e}")))?;
    bytes.push(b'\n');
    io_ctx(
        crate::osutil::write_atomic_durable(&paths.meta, &bytes),
        "write meta.json",
    )?;
    Ok(true)
}

/// Remove crash residue from the handoff directory: staging directories,
/// rev directories beyond `keep_revision` (all of them when None — no HEAD
/// references any), and durable-write temp files. Caller holds the lock.
fn cleanup_orphans(paths: &Paths, keep_revision: Option<u64>) -> HResult<()> {
    let entries = match std::fs::read_dir(&paths.handoff) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HandoffIoError::Io(format!("list handoff dir: {e}"))),
    };
    let mut removed = false;
    for entry in entries {
        let entry = io_ctx(entry, "list handoff dir")?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let drop_it = if is_dir && name.starts_with("staging-") {
            true
        } else if is_dir {
            match name
                .strip_prefix("rev-")
                .and_then(|n| n.parse::<u64>().ok())
            {
                Some(revision) => keep_revision.is_none_or(|keep| revision > keep),
                None => false,
            }
        } else {
            name.starts_with('.') && name.contains(".tmp-")
        };
        if drop_it {
            if is_dir {
                io_ctx(std::fs::remove_dir_all(&path), "remove orphan handoff dir")?;
            } else {
                io_ctx(std::fs::remove_file(&path), "remove orphan temp file")?;
            }
            removed = true;
        }
    }
    if removed {
        io_ctx(crate::osutil::sync_dir(&paths.handoff), "sync handoff dir")?;
    }
    Ok(())
}

/// Decide the final transcript mirror bytes: regenerated (no payload) when
/// the caller's items equal the projection, else the caller's exact bytes
/// (stored as payload).
fn final_transcript(request: &CommitRequest) -> (Vec<u8>, bool) {
    let parsed_items = serde_json::from_slice::<Value>(&request.mirrors.transcript)
        .ok()
        .and_then(|value| match value {
            Value::Object(mut map) => match map.remove("items") {
                Some(Value::Array(items)) => Some(items),
                _ => None,
            },
            Value::Array(items) => Some(items),
            _ => None,
        });
    if let Some(items) = parsed_items {
        let projection = project(
            &request.history,
            &request.route,
            &ProjectionOptions {
                proven_private_replay: vec![request.route.clone()],
                target_supports_images: true,
            },
        );
        if projection.items == items {
            return (crate::agent::transcript_json_bytes(&projection.items), true);
        }
    }
    (request.mirrors.transcript.clone(), false)
}

fn validate_request(request: &CommitRequest) -> HResult<()> {
    let invalid =
        |message: String| HandoffIoError::Io(format!("invalid commit request: {message}"));
    request.history.validate().map_err(invalid)?;
    request.route.validate().map_err(invalid)?;
    if !request.mirrors.meta_identity.is_object() {
        return Err(invalid("meta_identity must be a JSON object".to_string()));
    }
    if let Some(base) = request.base_revision {
        if request.history.revision <= base || request.history.parent != Some(base) {
            return Err(invalid(format!(
                "history revision {} parent {:?} does not extend base {base}",
                request.history.revision, request.history.parent
            )));
        }
    }
    if let Some(accepted) = request.accepted_revision {
        if accepted > request.history.revision {
            return Err(invalid(format!(
                "accepted_revision {accepted} beyond history revision {}",
                request.history.revision
            )));
        }
    }
    for sources in &request.source_map {
        for source in sources {
            if request.history.item(*source).is_none() {
                return Err(invalid(format!(
                    "source_map references missing item {source:?}"
                )));
            }
        }
    }
    if let Some(plan) = &request.plan {
        if plan.to != request.route {
            return Err(invalid("plan target route != commit route".to_string()));
        }
        if let Some(base) = request.base_revision {
            if plan.base_revision != base {
                return Err(invalid(format!(
                    "plan base_revision {} != commit base {base}",
                    plan.base_revision
                )));
            }
        }
        if let Some(key) = secret_key_in(&plan.next_config) {
            return Err(invalid(format!(
                "plan next_config carries secret-looking key {key}"
            )));
        }
    }
    Ok(())
}

/// Check the request's base against the observed HEAD. Both-present
/// mismatch is RevisionConflict; absent/present mismatch is an Io error
/// naming the remedy (there is no found revision to report).
fn check_base(request: &CommitRequest, head: &Option<Head>) -> HResult<()> {
    match (request.base_revision, head) {
        (None, None) => Ok(()),
        (None, Some(head)) => Err(HandoffIoError::Io(format!(
            "first import (base_revision None) but HEAD already exists at revision {}; \
             pass base_revision Some({}) to extend it",
            head.revision, head.revision
        ))),
        (Some(base), None) => Err(HandoffIoError::Io(format!(
            "base_revision Some({base}) but no committed handoff record exists; \
             first import must pass base_revision None"
        ))),
        (Some(base), Some(head)) if head.revision == base => Ok(()),
        (Some(base), Some(head)) => Err(HandoffIoError::RevisionConflict {
            expected: base,
            found: head.revision,
        }),
    }
}

/// Refresh one mirror file after the commit point. Skips the write when the
/// bytes already match (pure same-format switches must not rewrite the
/// transcript). A file that changed under us to a third value is reported
/// as a committed-state external edit for `recover` to adjudicate, never
/// clobbered.
fn refresh_mirror(path: &Path, final_bytes: &[u8], old_digest: &FileDigest) -> HResult<()> {
    // Every failure here is post-commit-point, hence the `committed:` prefix.
    let current = read_optional(path).map_err(|e| match e {
        HandoffIoError::Io(message) => HandoffIoError::Io(format!("committed: {message}")),
        other => other,
    })?;
    if current.as_deref() == Some(final_bytes) {
        return Ok(());
    }
    let current_digest = digest_of_optional(&current);
    if current_digest != *old_digest {
        return Err(HandoffIoError::Io(format!(
            "committed: {} changed during commit (external edit?); run recover",
            path.display()
        )));
    }
    io_ctx(
        crate::osutil::write_atomic_durable(path, final_bytes),
        "refresh mirror",
    )
    .map_err(|e| match e {
        HandoffIoError::Io(message) => HandoffIoError::Io(format!("committed: {message}")),
        other => other,
    })
}

fn fail_at(fail: Option<FailPoint>, point: FailPoint, committed: bool) -> HResult<()> {
    if fail == Some(point) {
        let prefix = if committed { "committed: " } else { "" };
        return Err(HandoffIoError::Io(format!(
            "{prefix}simulated crash at {point:?}"
        )));
    }
    Ok(())
}

impl FsHandoffStore {
    pub fn is_migrated(session_dir: &Path) -> bool {
        paths(session_dir).head.exists()
    }

    /// The revision HEAD names, read without creating or locking
    /// anything. `None` covers both an unmigrated session (no HEAD)
    /// and a HEAD that does not parse: callers that must tell those
    /// apart go through `recover`/`load`, which report the corruption
    /// instead of guessing a revision.
    pub fn head_revision(session_dir: &Path) -> Option<u64> {
        read_head(&paths(session_dir))
            .ok()
            .flatten()
            .map(|h| h.revision)
    }

    /// Load one historical committed revision (e.g. the accepted
    /// revision for a last-good rollback), verifying its payload
    /// digests. `Ok(None)` when no such revision directory exists;
    /// a present-but-corrupt record is an error, never `None`.
    pub fn load_revision(session_dir: &Path, revision: u64) -> HResult<Option<CommittedRecord>> {
        let paths = paths(session_dir);
        if !paths.rev_dir(revision).join("manifest.json").exists() {
            return Ok(None);
        }
        let _lock = acquire_lock(&paths)?;
        let manifest = read_manifest_at(&paths, revision, None)?;
        Ok(Some(read_committed_manifest(&paths, manifest)?))
    }

    pub fn load(session_dir: &Path) -> HResult<Option<CommittedRecord>> {
        let paths = paths(session_dir);
        if read_head(&paths)?.is_none() {
            return Ok(None);
        }
        let _lock = acquire_lock(&paths)?;
        match read_head(&paths)? {
            None => Ok(None),
            Some(head) => Ok(Some(read_committed(&paths, &head)?)),
        }
    }

    pub fn commit(session_dir: &Path, request: &CommitRequest) -> HResult<u64> {
        Self::commit_impl(session_dir, request, None)
    }

    pub(crate) fn commit_with_failpoint(
        session_dir: &Path,
        request: &CommitRequest,
        fail: FailPoint,
    ) -> HResult<u64> {
        Self::commit_impl(session_dir, request, Some(fail))
    }

    fn commit_impl(
        session_dir: &Path,
        request: &CommitRequest,
        fail: Option<FailPoint>,
    ) -> HResult<u64> {
        validate_request(request)?;
        let (final_transcript, transcript_regenerable) = final_transcript(request);
        let paths = paths(session_dir);

        // Pre-check before creating anything: a conflicting or mis-based
        // commit writes no files at all.
        let head_before = read_head(&paths)?;
        check_base(request, &head_before)?;
        if head_before.is_none() {
            // First import creates the store. Directory creation is synced
            // so the store itself survives the crash it exists to recover.
            io_ctx(
                std::fs::create_dir_all(&paths.spans),
                "create handoff store",
            )?;
            io_ctx(crate::osutil::sync_dir(&paths.handoff), "sync handoff dir")?;
            io_ctx(crate::osutil::sync_dir(&paths.state), "sync state dir")?;
            io_ctx(crate::osutil::sync_dir(&paths.session), "sync session dir")?;
        }
        let _lock = acquire_lock(&paths)?;
        // Re-check under the lock; another committer may have won the race.
        let head = read_head(&paths)?;
        check_base(request, &head)?;
        if let Some(head) = &head {
            // Refuse to build on a record we cannot verify (unknown schema
            // / tampered manifest): retain the disk, report, write nothing.
            let _ = read_manifest(&paths, head)?;
        }
        io_ctx(std::fs::create_dir_all(&paths.spans), "create spans dir")?;

        let old_transcript = read_optional(&paths.transcript)?;
        let old_config = read_optional(&paths.config)?;
        let mut old_mirrors = BTreeMap::new();
        old_mirrors.insert(
            TRANSCRIPT_MIRROR.to_string(),
            digest_of_optional(&old_transcript),
        );
        old_mirrors.insert(CONFIG_MIRROR.to_string(), digest_of_optional(&old_config));
        let mut mirrors = BTreeMap::new();
        mirrors.insert(
            TRANSCRIPT_MIRROR.to_string(),
            FileDigest::of(&final_transcript),
        );
        mirrors.insert(
            CONFIG_MIRROR.to_string(),
            match &request.mirrors.config {
                Some(bytes) => FileDigest::of(bytes),
                None => old_mirrors[CONFIG_MIRROR].clone(),
            },
        );

        // Immutable spans first (incremental: existing identical spans are
        // not rewritten, a same-id different-content span is corruption).
        let mut files: BTreeMap<String, FileDigest> = BTreeMap::new();
        for span in &request.history.spans {
            let bytes = serde_json::to_vec(span)
                .map_err(|e| HandoffIoError::Io(format!("serialize span {}: {e}", span.id)))?;
            let digest = FileDigest::of(&bytes);
            files.insert(span_file_key(span.id), digest.clone());
            let path = paths.span_path(span.id);
            match read_optional(&path)? {
                Some(existing) => {
                    if FileDigest::of(&existing) != digest {
                        return corrupt(format!(
                            "span {} already exists with different content",
                            span.id
                        ));
                    }
                }
                None => {
                    io_ctx(
                        crate::osutil::write_atomic_durable(&path, &bytes),
                        "write span",
                    )?;
                }
            }
        }

        // Staging: history (spans emptied), payloads, manifest last.
        let mut stored_history = request.history.clone();
        stored_history.spans = Vec::new();
        let history_bytes = serde_json::to_vec(&stored_history)
            .map_err(|e| HandoffIoError::Io(format!("serialize history: {e}")))?;
        files.insert("history.json".to_string(), FileDigest::of(&history_bytes));
        let plan_bytes = match &request.plan {
            Some(plan) => {
                let bytes = serde_json::to_vec(plan)
                    .map_err(|e| HandoffIoError::Io(format!("serialize plan: {e}")))?;
                files.insert("plan.json".to_string(), FileDigest::of(&bytes));
                Some(bytes)
            }
            None => None,
        };
        if !transcript_regenerable {
            files.insert(
                TRANSCRIPT_MIRROR.to_string(),
                FileDigest::of(&final_transcript),
            );
        }
        if let Some(config) = &request.mirrors.config {
            files.insert(CONFIG_MIRROR.to_string(), FileDigest::of(config));
        }
        let manifest = Manifest {
            schema: MANIFEST_SCHEMA,
            revision: request.history.revision,
            parent: request.history.parent,
            base_revision: request.base_revision,
            route: request.route.clone(),
            accepted_revision: request.accepted_revision,
            span_ids: request.history.spans.iter().map(|s| s.id).collect(),
            mirrors: mirrors.clone(),
            old_mirrors: old_mirrors.clone(),
            files,
            meta_identity: request.mirrors.meta_identity.clone(),
            transcript_regenerable,
            source_map: request.source_map.clone(),
            created_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        let mut manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| HandoffIoError::Io(format!("serialize manifest: {e}")))?;
        manifest_bytes.push(b'\n');
        let manifest_sha256 = FileDigest::of(&manifest_bytes).sha256;

        let staging = paths.handoff.join(format!("staging-{}", unique_suffix()));
        io_ctx(std::fs::create_dir(&staging), "create staging dir")?;
        let stage = |name: &str, bytes: &[u8]| -> HResult<()> {
            io_ctx(
                crate::osutil::write_atomic_durable(&staging.join(name), bytes),
                "write staging file",
            )
        };
        stage("history.json", &history_bytes)?;
        if let Some(bytes) = &plan_bytes {
            stage("plan.json", bytes)?;
        }
        if !transcript_regenerable {
            stage(TRANSCRIPT_MIRROR, &final_transcript)?;
        }
        if let Some(config) = &request.mirrors.config {
            stage(CONFIG_MIRROR, config)?;
        }
        stage("manifest.json", &manifest_bytes)?;
        io_ctx(crate::osutil::sync_dir(&staging), "sync staging dir")?;
        fail_at(fail, FailPoint::AfterStaging, false)?;

        let rev_dir = paths.rev_dir(manifest.revision);
        if rev_dir.exists() {
            // A crashed earlier attempt at this revision: reuse only a
            // byte-identical manifest, anything else is corruption (the
            // caller recovers first, which cleans unreferenced rev dirs).
            let existing = read_optional(&rev_dir.join("manifest.json"))?;
            let identical = existing
                .as_deref()
                .is_some_and(|bytes| FileDigest::of(bytes).sha256 == manifest_sha256);
            let _ = std::fs::remove_dir_all(&staging);
            if !identical {
                return corrupt(format!(
                    "rev-{} already exists with a different manifest",
                    manifest.revision
                ));
            }
            // Identical manifest: still verify the payloads it references
            // before HEAD is pointed at this directory (spans were already
            // digest-checked above).
            for (name, digest) in &manifest.files {
                if !name.starts_with("spans/") {
                    let _ = read_committed_file(&rev_dir.join(name), digest, name)?;
                }
            }
        } else {
            io_ctx(std::fs::rename(&staging, &rev_dir), "publish rev dir")?;
            io_ctx(crate::osutil::sync_dir(&paths.handoff), "sync handoff dir")?;
        }
        fail_at(fail, FailPoint::AfterRevRename, false)?;

        // Commit point: the single atomic HEAD replace.
        let head_value = json!({
            "revision": manifest.revision,
            "manifest_sha256": manifest_sha256,
        });
        let mut head_bytes = serde_json::to_vec_pretty(&head_value)
            .map_err(|e| HandoffIoError::Io(format!("serialize HEAD: {e}")))?;
        head_bytes.push(b'\n');
        io_ctx(
            crate::osutil::write_atomic_durable(&paths.head, &head_bytes),
            "write HEAD",
        )?;
        fail_at(fail, FailPoint::AfterHead, true)?;

        // Mirror refresh. Failures from here are committed-state errors.
        refresh_mirror(
            &paths.transcript,
            &final_transcript,
            &old_mirrors[TRANSCRIPT_MIRROR],
        )?;
        fail_at(fail, FailPoint::AfterTranscriptMirror, true)?;
        if let Some(config) = &request.mirrors.config {
            refresh_mirror(&paths.config, config, &old_mirrors[CONFIG_MIRROR])?;
        }
        fail_at(fail, FailPoint::AfterConfigMirror, true)?;
        patch_meta(&paths, &request.mirrors.meta_identity).map_err(|e| match e {
            HandoffIoError::Io(message) => HandoffIoError::Io(format!("committed: {message}")),
            other => other,
        })?;

        // Best-effort residue cleanup; recovery repeats it if this fails.
        let _ = cleanup_orphans(&paths, Some(manifest.revision));
        Ok(manifest.revision)
    }

    pub fn recover(session_dir: &Path) -> HResult<RecoverOutcome> {
        let paths = paths(session_dir);
        if read_head(&paths)?.is_none() {
            // Unmigrated: create nothing. Only clean crash residue from a
            // first import that died before HEAD, and only under the lock
            // that import left behind — without a lock file there is no
            // safe way to tell residue from a live committer's staging.
            if !paths.handoff.is_dir() || !paths.lock.exists() {
                return Ok(RecoverOutcome::NoRecord);
            }
            let _lock = acquire_lock(&paths)?;
            if read_head(&paths)?.is_none() {
                cleanup_orphans(&paths, None)?;
                return Ok(RecoverOutcome::NoRecord);
            }
            // A committer finished while we waited for the lock: fall
            // through with the lock held.
            return Self::recover_locked(&paths);
        }
        let _lock = acquire_lock(&paths)?;
        Self::recover_locked(&paths)
    }

    /// Recovery with the lock held and HEAD (re)checked inside.
    fn recover_locked(paths: &Paths) -> HResult<RecoverOutcome> {
        let Some(head) = read_head(paths)? else {
            return Ok(RecoverOutcome::NoRecord);
        };
        let record = read_committed(paths, &head)?;
        let manifest = &record.manifest;

        // Classify both mirrors before writing anything. A transcript
        // external edit means no file is touched at all. A config
        // external edit (the common case: a non-route config key written
        // after the last history commit, leaving the recorded digest
        // stale) is decoupled: config is left exactly as found and
        // transcript/meta repair still proceeds, so a harmless config
        // edit cannot block recovery of the committed history.
        enum MirrorState {
            Consistent,
            NeedsRefresh,
            External,
        }
        let classify = |path: &Path, name: &str| -> HResult<MirrorState> {
            let current = digest_of_optional(&read_optional(path)?);
            if current == manifest.mirrors[name] {
                Ok(MirrorState::Consistent)
            } else if current == manifest.old_mirrors[name] {
                Ok(MirrorState::NeedsRefresh)
            } else {
                Ok(MirrorState::External)
            }
        };
        let transcript_state = classify(&paths.transcript, TRANSCRIPT_MIRROR)?;
        if matches!(transcript_state, MirrorState::External) {
            return Err(HandoffIoError::ExternalEdit(format!(
                "{} matches neither committed revision {} nor its predecessor",
                paths.transcript.display(),
                manifest.revision
            )));
        }
        let config_state = classify(&paths.config, CONFIG_MIRROR)?;
        let config_external = matches!(config_state, MirrorState::External);

        cleanup_orphans(paths, Some(manifest.revision))?;

        let mut repaired = false;
        if matches!(transcript_state, MirrorState::NeedsRefresh) {
            io_ctx(
                crate::osutil::write_atomic_durable(&paths.transcript, &record.transcript),
                "restore transcript mirror",
            )?;
            repaired = true;
        }
        if matches!(config_state, MirrorState::NeedsRefresh) {
            match &record.config_payload {
                Some(bytes) => {
                    io_ctx(
                        crate::osutil::write_atomic_durable(&paths.config, bytes),
                        "restore config mirror",
                    )?;
                }
                None if manifest.mirrors[CONFIG_MIRROR].is_absent() => {
                    // Committed state is "no config file": remove the old one.
                    match std::fs::remove_file(&paths.config) {
                        Ok(()) => {
                            io_ctx(crate::osutil::sync_dir(&paths.session), "sync session dir")?
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(HandoffIoError::Io(format!("remove config mirror: {e}")));
                        }
                    }
                }
                None => {
                    return corrupt("config mirror needs refresh but no payload stored");
                }
            }
            repaired = true;
        }
        if patch_meta(paths, &manifest.meta_identity)? {
            repaired = true;
        }
        if repaired {
            Ok(RecoverOutcome::Repaired {
                revision: manifest.revision,
                config_external,
            })
        } else {
            Ok(RecoverOutcome::Consistent {
                revision: manifest.revision,
                config_external,
            })
        }
    }
}

impl HandoffStore for FsHandoffStore {
    fn is_migrated(&self, session_dir: &Path) -> bool {
        FsHandoffStore::is_migrated(session_dir)
    }
    fn load(&self, session_dir: &Path) -> HResult<Option<CommittedRecord>> {
        FsHandoffStore::load(session_dir)
    }
    fn commit(&self, session_dir: &Path, request: &CommitRequest) -> HResult<u64> {
        FsHandoffStore::commit(session_dir, request)
    }
    fn recover(&self, session_dir: &Path) -> HResult<RecoverOutcome> {
        FsHandoffStore::recover(session_dir)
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
            // The image itself is preserved; only the resolution hint
            // cannot be expressed, so this is a protocol limitation
            // with a notice, not a refusal (capture defaults detail).
            protocol(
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

        // The unwired store still reports NotWiredP0, not a fake transaction.
        let store = UnwiredStore;
        let request = CommitRequest {
            history: history.clone(),
            base_revision: None,
            route: target.clone(),
            accepted_revision: None,
            mirrors: MirrorSet {
                transcript: b"{\"items\": []}\n".to_vec(),
                config: None,
                meta_identity: json!({}),
            },
            plan: Some(plan.clone()),
            source_map: Vec::new(),
        };
        assert!(matches!(
            store.commit(Path::new("/tmp"), &request),
            Err(HandoffIoError::NotWiredP0)
        ));
        assert!(matches!(
            store.load(Path::new("/tmp")),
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

    // ---- P1 storage protocol ------------------------------------------------------------ //

    struct TempSession(PathBuf);

    impl TempSession {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "freehand-handoff-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn read(&self, rel: &str) -> Vec<u8> {
            std::fs::read(self.0.join(rel)).unwrap()
        }
        fn write(&self, rel: &str, bytes: &[u8]) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        fn meta(&self) -> Value {
            serde_json::from_slice(&self.read(".state/meta.json")).unwrap()
        }
        fn handoff_entries(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.0.join(".state/handoff"))
                .map(|entries| {
                    entries
                        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }
    }

    impl Drop for TempSession {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn snapshot_tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if path.is_dir() {
                    out.insert(format!("{rel}/"), Vec::new());
                    walk(base, &path, out);
                } else {
                    out.insert(rel, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    fn projected_transcript(history: &HistoryV1, route: &RouteKey) -> Vec<u8> {
        let projection = project(
            history,
            route,
            &ProjectionOptions {
                proven_private_replay: vec![route.clone()],
                target_supports_images: true,
            },
        );
        assert!(!projection.has_blocking(), "{:?}", projection.omissions);
        crate::agent::transcript_json_bytes(&projection.items)
    }

    struct Scenario {
        history_a: HistoryV1,
        history_b: HistoryV1,
        route_a: RouteKey,
        route_b: RouteKey,
        transcript_a: Vec<u8>,
        transcript_b: Vec<u8>,
        config_a: Vec<u8>,
        config_b: Vec<u8>,
        req_a: CommitRequest,
        req_b: CommitRequest,
    }

    fn scenario() -> Scenario {
        let route_a = route(providers::CHAT, "model-a");
        let route_b = route(providers::CHAT, "model-b");
        let history_a = make_history(
            providers::CHAT,
            "model-a",
            vec![
                json!({"role": "user", "content": "hello a"}),
                json!({"role": "assistant", "content": "hi a"}),
            ],
        );
        let history_b = apply_op(
            &history_a,
            HistoryOp::AppendNative {
                origin: origin(providers::CHAT, "model-b"),
                items: vec![
                    RawJson::new(json!({"role": "user", "content": "hello b"})),
                    RawJson::new(json!({"role": "assistant", "content": "hi b"})),
                ],
            },
        )
        .unwrap();
        let transcript_a = projected_transcript(&history_a, &route_a);
        let transcript_b = projected_transcript(&history_b, &route_b);
        let config_a = b"{\"model\": \"model-a\"}\n".to_vec();
        let config_b = b"{\"model\": \"model-b\"}\n".to_vec();
        let req_a = CommitRequest {
            history: history_a.clone(),
            base_revision: None,
            route: route_a.clone(),
            accepted_revision: Some(1),
            mirrors: MirrorSet {
                transcript: transcript_a.clone(),
                config: Some(config_a.clone()),
                meta_identity: json!({
                    "transcript_sha": "sha-a", "edit_pending": false,
                    "accepted_revision": 1
                }),
            },
            plan: None,
            source_map: vec![vec![SourceRef::new(1, 0)], vec![SourceRef::new(1, 1)]],
        };
        let req_b = CommitRequest {
            history: history_b.clone(),
            base_revision: Some(1),
            route: route_b.clone(),
            accepted_revision: Some(2),
            mirrors: MirrorSet {
                transcript: transcript_b.clone(),
                config: Some(config_b.clone()),
                meta_identity: json!({
                    "transcript_sha": "sha-b", "edit_pending": false,
                    "accepted_revision": 2
                }),
            },
            plan: None,
            source_map: vec![
                vec![SourceRef::new(1, 0)],
                vec![SourceRef::new(1, 1)],
                vec![SourceRef::new(2, 0)],
                vec![SourceRef::new(2, 1)],
            ],
        };
        Scenario {
            history_a,
            history_b,
            route_a,
            route_b,
            transcript_a,
            transcript_b,
            config_a,
            config_b,
            req_a,
            req_b,
        }
    }

    /// A session with pre-migration mirrors, committed at revision A.
    fn seeded_a(tag: &str) -> (TempSession, Scenario) {
        let session = TempSession::new(tag);
        session.write("transcript.json", b"old transcript\n");
        session.write("config.json", b"old config\n");
        session.write(
            ".state/meta.json",
            br#"{"turns": 7, "transcript_sha": "old"}"#,
        );
        let sc = scenario();
        assert_eq!(
            FsHandoffStore::commit(session.path(), &sc.req_a).unwrap(),
            1
        );
        (session, sc)
    }

    #[test]
    fn store_first_import_commit_load_round_trip() {
        let session = TempSession::new("round-trip");
        session.write("transcript.json", b"old transcript\n");
        session.write("config.json", b"old config\n");
        session.write(
            ".state/meta.json",
            br#"{"turns": 7, "transcript_sha": "old"}"#,
        );
        let sc = scenario();
        let mut req = sc.req_a.clone();
        req.plan = Some(SwitchPlan {
            from: None,
            to: sc.route_a.clone(),
            base_revision: 0,
            next_config: json!({"model": "model-a"}),
            projection: project(&sc.history_a, &sc.route_a, &opts()),
            reset_plan: ResetPlan::default(),
        });
        assert!(!FsHandoffStore::is_migrated(session.path()));
        assert_eq!(FsHandoffStore::commit(session.path(), &req).unwrap(), 1);
        assert!(FsHandoffStore::is_migrated(session.path()));

        // Mirrors refreshed, meta identity merged over preserved counters.
        assert_eq!(session.read("transcript.json"), sc.transcript_a);
        assert_eq!(session.read("config.json"), sc.config_a);
        let meta = session.meta();
        assert_eq!(meta["turns"], json!(7));
        assert_eq!(meta["transcript_sha"], json!("sha-a"));
        assert_eq!(meta["accepted_revision"], json!(1));

        // Regenerable transcript: no payload; config payload stored; plan kept.
        let entries = session.handoff_entries();
        assert!(entries.contains(&"HEAD".to_string()), "{entries:?}");
        assert!(entries.contains(&"rev-1".to_string()), "{entries:?}");
        assert!(!session
            .path()
            .join(".state/handoff/rev-1/transcript.json")
            .exists());
        assert_eq!(
            session.read(".state/handoff/rev-1/config.json"),
            sc.config_a
        );
        assert!(session
            .path()
            .join(".state/handoff/rev-1/plan.json")
            .exists());
        assert!(session
            .path()
            .join(".state/handoff/spans/span-1.json")
            .exists());

        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert_eq!(record.revision, 1);
        assert_eq!(record.history, sc.history_a);
        assert_eq!(record.route, sc.route_a);
        assert_eq!(record.accepted_revision, Some(1));
        assert_eq!(record.transcript, sc.transcript_a);
        assert_eq!(record.config_payload, Some(sc.config_a.clone()));
        assert_eq!(record.plan, req.plan);
        assert_eq!(record.manifest.schema, MANIFEST_SCHEMA);
        assert_eq!(record.manifest.span_ids, vec![1]);
        assert!(record.manifest.transcript_regenerable);
        assert_eq!(
            record.manifest.old_mirrors[TRANSCRIPT_MIRROR],
            FileDigest::of(b"old transcript\n")
        );
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Consistent {
                revision: 1,
                config_external: false
            }
        );
        // Trait surface agrees with the inherent one.
        assert!(FsHandoffStore.is_migrated(session.path()));
        assert_eq!(
            FsHandoffStore.recover(session.path()).unwrap(),
            RecoverOutcome::Consistent {
                revision: 1,
                config_external: false
            }
        );
    }

    #[test]
    fn store_second_commit_and_revision_conflict_writes_nothing() {
        let (session, sc) = seeded_a("conflict");
        assert_eq!(
            FsHandoffStore::commit(session.path(), &sc.req_b).unwrap(),
            2
        );
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert_eq!(record.history, sc.history_b);
        assert_eq!(record.route, sc.route_b);
        assert_eq!(session.read("transcript.json"), sc.transcript_b);
        assert_eq!(session.read("config.json"), sc.config_b);
        assert_eq!(session.meta()["transcript_sha"], json!("sha-b"));
        assert_eq!(session.meta()["turns"], json!(7));

        let before = snapshot_tree(session.path());
        // Stale base: conflict, zero writes.
        assert!(matches!(
            FsHandoffStore::commit(session.path(), &sc.req_b),
            Err(HandoffIoError::RevisionConflict {
                expected: 1,
                found: 2
            })
        ));
        assert_eq!(snapshot_tree(session.path()), before);
        // First-import base on a migrated session: refused, zero writes.
        assert!(matches!(
            FsHandoffStore::commit(session.path(), &sc.req_a),
            Err(HandoffIoError::Io(_))
        ));
        assert_eq!(snapshot_tree(session.path()), before);
        // Base matches HEAD but history does not extend it: refused.
        let mut wrong_parent = sc.req_b.clone();
        wrong_parent.base_revision = Some(2);
        assert!(matches!(
            FsHandoffStore::commit(session.path(), &wrong_parent),
            Err(HandoffIoError::Io(_))
        ));
        assert_eq!(snapshot_tree(session.path()), before);
    }

    #[test]
    fn store_fault_injection_recovers_to_a_or_b() {
        let points = [
            FailPoint::AfterStaging,
            FailPoint::AfterRevRename,
            FailPoint::AfterHead,
            FailPoint::AfterTranscriptMirror,
            FailPoint::AfterConfigMirror,
        ];
        for point in points {
            let (session, sc) = seeded_a("fault");
            let err = FsHandoffStore::commit_with_failpoint(session.path(), &sc.req_b, point)
                .unwrap_err();
            let message = err.to_string();
            assert!(message.contains("simulated crash"), "{point:?}: {message}");
            let committed = matches!(
                point,
                FailPoint::AfterHead
                    | FailPoint::AfterTranscriptMirror
                    | FailPoint::AfterConfigMirror
            );
            assert_eq!(
                message.contains("committed:"),
                committed,
                "{point:?}: {message}"
            );

            // Intermediate state is exactly A, exactly B, or the documented
            // prefix of the mirror refresh — never a mix beyond that.
            let entries = session.handoff_entries();
            match point {
                FailPoint::AfterStaging => {
                    assert!(
                        entries.iter().any(|n| n.starts_with("staging-")),
                        "{entries:?}"
                    );
                    assert_eq!(session.read("transcript.json"), sc.transcript_a);
                }
                FailPoint::AfterRevRename => {
                    assert!(entries.contains(&"rev-2".to_string()), "{entries:?}");
                    assert_eq!(session.read("transcript.json"), sc.transcript_a);
                    assert_eq!(session.read("config.json"), sc.config_a);
                }
                FailPoint::AfterHead => {
                    assert_eq!(session.read("transcript.json"), sc.transcript_a);
                    assert_eq!(session.read("config.json"), sc.config_a);
                    assert_eq!(session.meta()["transcript_sha"], json!("sha-a"));
                }
                FailPoint::AfterTranscriptMirror => {
                    assert_eq!(session.read("transcript.json"), sc.transcript_b);
                    assert_eq!(session.read("config.json"), sc.config_a);
                    assert_eq!(session.meta()["transcript_sha"], json!("sha-a"));
                }
                FailPoint::AfterConfigMirror => {
                    assert_eq!(session.read("transcript.json"), sc.transcript_b);
                    assert_eq!(session.read("config.json"), sc.config_b);
                    assert_eq!(session.meta()["transcript_sha"], json!("sha-a"));
                }
            }
            // load reports the HEAD revision regardless of mirror state.
            let loaded = FsHandoffStore::load(session.path()).unwrap().unwrap();
            assert_eq!(loaded.revision, if committed { 2 } else { 1 }, "{point:?}");

            let outcome = FsHandoffStore::recover(session.path()).unwrap();
            let entries = session.handoff_entries();
            assert!(
                !entries.iter().any(|n| n.starts_with("staging-")),
                "{point:?}: residue {entries:?}"
            );
            if committed {
                assert_eq!(
                    outcome,
                    RecoverOutcome::Repaired {
                        revision: 2,
                        config_external: false
                    },
                    "{point:?}"
                );
                assert_eq!(session.read("transcript.json"), sc.transcript_b);
                assert_eq!(session.read("config.json"), sc.config_b);
                assert_eq!(session.meta()["transcript_sha"], json!("sha-b"));
                assert_eq!(session.meta()["turns"], json!(7));
                // Recovery is idempotent.
                assert_eq!(
                    FsHandoffStore::recover(session.path()).unwrap(),
                    RecoverOutcome::Consistent {
                        revision: 2,
                        config_external: false
                    },
                    "{point:?}"
                );
            } else {
                assert_eq!(
                    outcome,
                    RecoverOutcome::Consistent {
                        revision: 1,
                        config_external: false
                    },
                    "{point:?}"
                );
                assert!(
                    !entries.contains(&"rev-2".to_string()),
                    "{point:?}: orphan rev kept {entries:?}"
                );
                assert_eq!(session.read("transcript.json"), sc.transcript_a);
                assert_eq!(session.read("config.json"), sc.config_a);
                assert_eq!(session.meta()["transcript_sha"], json!("sha-a"));
                // The same commit retries cleanly after recovery (orphan
                // span files are reused, not rewritten or rejected).
                assert_eq!(
                    FsHandoffStore::commit(session.path(), &sc.req_b).unwrap(),
                    2,
                    "{point:?}"
                );
                assert_eq!(
                    FsHandoffStore::recover(session.path()).unwrap(),
                    RecoverOutcome::Consistent {
                        revision: 2,
                        config_external: false
                    },
                    "{point:?}"
                );
            }
        }
    }

    #[test]
    fn store_external_edit_transcript_not_overwritten() {
        let (session, _sc) = seeded_a("external");
        session.write("transcript.json", b"hand edited\n");
        assert!(matches!(
            FsHandoffStore::recover(session.path()),
            Err(HandoffIoError::ExternalEdit(_))
        ));
        assert_eq!(session.read("transcript.json"), b"hand edited\n");
        // load still returns the committed record for the caller to decide.
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert_eq!(record.revision, 1);
    }

    #[test]
    fn store_unknown_schema_and_tampered_manifest() {
        let (session, _sc) = seeded_a("tamper");
        let manifest_rel = ".state/handoff/rev-1/manifest.json";
        let original = String::from_utf8(session.read(manifest_rel)).unwrap();

        let future = original.replace("\"schema\": 1", "\"schema\": 999");
        assert_ne!(future, original);
        session.write(manifest_rel, future.as_bytes());
        assert!(matches!(
            FsHandoffStore::recover(session.path()),
            Err(HandoffIoError::UnsupportedVersion(999))
        ));
        assert!(matches!(
            FsHandoffStore::load(session.path()),
            Err(HandoffIoError::UnsupportedVersion(999))
        ));
        // Disk retained exactly as found.
        assert_eq!(session.read(manifest_rel), future.as_bytes());

        session.write(manifest_rel, original.as_bytes());
        let tampered = original.replace("model-a", "model-z");
        assert_ne!(tampered, original);
        session.write(manifest_rel, tampered.as_bytes());
        assert!(matches!(
            FsHandoffStore::recover(session.path()),
            Err(HandoffIoError::Corrupt(_))
        ));
        assert_eq!(session.read(manifest_rel), tampered.as_bytes());
    }

    #[test]
    fn store_unmigrated_recover_load_create_nothing() {
        let session = TempSession::new("unmigrated");
        session.write("transcript.json", b"{\"items\": []}\n");
        session.write("config.json", b"{}\n");
        let before = snapshot_tree(session.path());
        assert!(!FsHandoffStore::is_migrated(session.path()));
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::NoRecord
        );
        assert!(FsHandoffStore::load(session.path()).unwrap().is_none());
        assert_eq!(snapshot_tree(session.path()), before);
        assert!(!session.path().join(".state").exists());

        // Mis-based / invalid first imports also create nothing.
        let sc = scenario();
        assert!(matches!(
            FsHandoffStore::commit(session.path(), &sc.req_b),
            Err(HandoffIoError::Io(_))
        ));
        let mut bad_identity = sc.req_a.clone();
        bad_identity.mirrors.meta_identity = json!(["not", "an", "object"]);
        assert!(matches!(
            FsHandoffStore::commit(session.path(), &bad_identity),
            Err(HandoffIoError::Io(_))
        ));
        assert_eq!(snapshot_tree(session.path()), before);
    }

    #[test]
    fn store_first_import_crash_before_head_cleans_residue() {
        let session = TempSession::new("first-crash");
        session.write("transcript.json", b"old transcript\n");
        session.write("config.json", b"old config\n");
        let sc = scenario();
        let err = FsHandoffStore::commit_with_failpoint(
            session.path(),
            &sc.req_a,
            FailPoint::AfterStaging,
        )
        .unwrap_err();
        assert!(!err.to_string().contains("committed:"), "{err}");
        assert!(!FsHandoffStore::is_migrated(session.path()));
        assert!(session
            .handoff_entries()
            .iter()
            .any(|n| n.starts_with("staging-")));

        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::NoRecord
        );
        let entries = session.handoff_entries();
        assert!(
            !entries
                .iter()
                .any(|n| n.starts_with("staging-") || n.starts_with("rev-")),
            "{entries:?}"
        );
        // Mirrors untouched: still the pre-migration session.
        assert_eq!(session.read("transcript.json"), b"old transcript\n");
        assert_eq!(session.read("config.json"), b"old config\n");
        // And the import can be retried.
        assert_eq!(
            FsHandoffStore::commit(session.path(), &sc.req_a).unwrap(),
            1
        );
        assert_eq!(session.read("transcript.json"), sc.transcript_a);
    }

    #[test]
    fn store_transcript_payload_when_not_regenerable() {
        let (session, sc) = seeded_a("payload");
        // Caller transcript carries an explicit edit the projection does not
        // reproduce: exact bytes are stored as payload and mirrored.
        let edited_items = vec![
            json!({"role": "user", "content": "hello b (edited)"}),
            json!({"role": "assistant", "content": "hi b"}),
        ];
        let edited = crate::agent::transcript_json_bytes(&edited_items);
        let mut req_b = sc.req_b.clone();
        req_b.mirrors.transcript = edited.clone();
        let err =
            FsHandoffStore::commit_with_failpoint(session.path(), &req_b, FailPoint::AfterHead)
                .unwrap_err();
        assert!(err.to_string().contains("committed:"), "{err}");
        assert_eq!(session.read(".state/handoff/rev-2/transcript.json"), edited);
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert!(!record.manifest.transcript_regenerable);
        assert_eq!(record.transcript, edited);
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Repaired {
                revision: 2,
                config_external: false
            }
        );
        assert_eq!(session.read("transcript.json"), edited);
        assert_eq!(session.read("config.json"), sc.config_b);
    }

    #[test]
    fn store_regenerable_transcript_normalizes_and_regenerates() {
        let session = TempSession::new("regenerable");
        let sc = scenario();
        // Same items, compact formatting: regenerable, mirror normalized to
        // the regenerated bytes and the digest records those bytes.
        let items = vec![
            json!({"role": "user", "content": "hello a"}),
            json!({"role": "assistant", "content": "hi a"}),
        ];
        let compact = serde_json::to_vec(&json!({"items": items})).unwrap();
        assert_ne!(compact, sc.transcript_a);
        let mut req = sc.req_a.clone();
        req.mirrors.transcript = compact;
        req.mirrors.config = None;
        assert_eq!(FsHandoffStore::commit(session.path(), &req).unwrap(), 1);
        assert_eq!(session.read("transcript.json"), sc.transcript_a);
        assert!(!session
            .path()
            .join(".state/handoff/rev-1/transcript.json")
            .exists());
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert!(record.manifest.transcript_regenerable);
        assert_eq!(record.transcript, sc.transcript_a);
        assert_eq!(
            record.manifest.mirrors[TRANSCRIPT_MIRROR],
            FileDigest::of(&sc.transcript_a)
        );
        // Config was absent and left alone: absent mirror, no payload.
        assert!(record.manifest.mirrors[CONFIG_MIRROR].is_absent());
        assert_eq!(record.config_payload, None);

        // Mirror lost while old state was also absent: indistinguishable
        // from an unfinished refresh, so recovery regenerates it.
        std::fs::remove_file(session.path().join("transcript.json")).unwrap();
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Repaired {
                revision: 1,
                config_external: false
            }
        );
        assert_eq!(session.read("transcript.json"), sc.transcript_a);
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Consistent {
                revision: 1,
                config_external: false
            }
        );
    }

    #[test]
    fn store_span_incremental_second_revision() {
        let (session, sc) = seeded_a("spans");
        let span1 = session.path().join(".state/handoff/spans/span-1.json");
        let bytes_before = std::fs::read(&span1).unwrap();
        let mtime_before = std::fs::metadata(&span1).unwrap().modified().unwrap();
        assert_eq!(
            FsHandoffStore::commit(session.path(), &sc.req_b).unwrap(),
            2
        );
        // Old span untouched (content and mtime), only the new span added.
        assert_eq!(std::fs::read(&span1).unwrap(), bytes_before);
        assert_eq!(
            std::fs::metadata(&span1).unwrap().modified().unwrap(),
            mtime_before
        );
        assert!(session
            .path()
            .join(".state/handoff/spans/span-2.json")
            .exists());
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert_eq!(record.manifest.span_ids, vec![1, 2]);
        assert_eq!(record.history.spans.len(), 2);
        // history.json itself stores no spans.
        let stored: Value =
            serde_json::from_slice(&session.read(".state/handoff/rev-2/history.json")).unwrap();
        assert_eq!(stored["spans"], json!([]));
        assert_eq!(stored["revision"], json!(2));
    }

    #[test]
    fn store_config_none_external_edit_and_config_some_refresh() {
        // config None: file left alone, digest recorded, later change is an
        // external edit that recovery refuses to overwrite.
        let session = TempSession::new("config-none");
        session.write("transcript.json", b"old transcript\n");
        session.write("config.json", b"{\"model\": \"keep-me\"}\n");
        let sc = scenario();
        let mut req = sc.req_a.clone();
        req.mirrors.config = None;
        assert_eq!(FsHandoffStore::commit(session.path(), &req).unwrap(), 1);
        assert_eq!(session.read("config.json"), b"{\"model\": \"keep-me\"}\n");
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert_eq!(record.config_payload, None);
        assert_eq!(
            record.manifest.mirrors[CONFIG_MIRROR],
            FileDigest::of(b"{\"model\": \"keep-me\"}\n")
        );
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Consistent {
                revision: 1,
                config_external: false
            }
        );
        // A later non-route config edit leaves the recorded digest
        // stale: recovery reports it but does not fail or overwrite.
        session.write("config.json", b"{\"model\": \"someone-else\"}\n");
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Consistent {
                revision: 1,
                config_external: true
            }
        );
        assert_eq!(
            session.read("config.json"),
            b"{\"model\": \"someone-else\"}\n"
        );

        // config Some: refreshed at commit, and after a post-HEAD crash.
        let (session2, sc2) = seeded_a("config-some");
        assert_eq!(session2.read("config.json"), sc2.config_a);
        let _ = FsHandoffStore::commit_with_failpoint(
            session2.path(),
            &sc2.req_b,
            FailPoint::AfterHead,
        )
        .unwrap_err();
        assert_eq!(session2.read("config.json"), sc2.config_a);
        assert_eq!(
            FsHandoffStore::recover(session2.path()).unwrap(),
            RecoverOutcome::Repaired {
                revision: 2,
                config_external: false
            }
        );
        assert_eq!(session2.read("config.json"), sc2.config_b);

        // Stale config digest must not block transcript mirror repair:
        // post-HEAD crash leaves the transcript at the old mirror, then
        // a non-route config edit lands before recovery.
        let (session3, sc3) = seeded_a("config-stale-repair");
        let _ = FsHandoffStore::commit_with_failpoint(
            session3.path(),
            &sc3.req_b,
            FailPoint::AfterHead,
        )
        .unwrap_err();
        session3.write("config.json", b"{\"effort\": \"low\"}\n");
        assert_eq!(
            FsHandoffStore::recover(session3.path()).unwrap(),
            RecoverOutcome::Repaired {
                revision: 2,
                config_external: true
            }
        );
        assert_eq!(
            session3.read("transcript.json"),
            sc3.req_b.mirrors.transcript,
            "transcript mirror repaired despite stale config digest"
        );
        assert_eq!(
            session3.read("config.json"),
            b"{\"effort\": \"low\"}\n",
            "external config left exactly as found"
        );
    }

    #[test]
    fn store_meta_identity_patch_preserves_counters_on_recover() {
        let (session, sc) = seeded_a("meta-patch");
        session.write(
            ".state/meta.json",
            br#"{"turns": 9, "tokens": 1234, "transcript_sha": "sha-a", "edit_pending": false, "accepted_revision": 1}"#,
        );
        let _ = FsHandoffStore::commit_with_failpoint(
            session.path(),
            &sc.req_b,
            FailPoint::AfterConfigMirror,
        )
        .unwrap_err();
        // Identity not yet patched; counters intact.
        assert_eq!(session.meta()["transcript_sha"], json!("sha-a"));
        assert_eq!(session.meta()["tokens"], json!(1234));
        assert_eq!(
            FsHandoffStore::recover(session.path()).unwrap(),
            RecoverOutcome::Repaired {
                revision: 2,
                config_external: false
            }
        );
        let meta = session.meta();
        assert_eq!(meta["transcript_sha"], json!("sha-b"));
        assert_eq!(meta["accepted_revision"], json!(2));
        assert_eq!(meta["turns"], json!(9));
        assert_eq!(meta["tokens"], json!(1234));
    }
    #[test]
    fn apply_ops_batch_is_one_revision_and_source_map_round_trips() {
        let history = make_history(
            providers::CHAT,
            "model-a",
            vec![json!({"role": "user", "content": "hi"})],
        );
        // Empty batch: unchanged, no revision minted.
        assert_eq!(apply_ops(&history, Vec::new()).unwrap(), history);
        // Several ops: exactly one revision step, parent is the base.
        let next = apply_ops(
            &history,
            vec![
                HistoryOp::AppendNative {
                    origin: origin(providers::CHAT, "model-a"),
                    items: vec![RawJson::new(
                        json!({"role": "assistant", "content": "hello"}),
                    )],
                },
                HistoryOp::AmendMappedBlocks {
                    source: SourceRef::new(1, 0),
                    block_index: None,
                    replacement: RawJson::new(json!({"role": "user", "content": "hi there"})),
                },
            ],
        )
        .unwrap();
        assert_eq!(next.revision, history.revision + 1);
        assert_eq!(next.parent, Some(history.revision));

        // source_map persists in the manifest and load_revision reads
        // historical records back.
        let (session, sc) = seeded_a("source-map");
        assert_eq!(FsHandoffStore::head_revision(session.path()), Some(1));
        let record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        assert_eq!(record.source_map, sc.req_a.source_map);
        assert_eq!(
            FsHandoffStore::commit(session.path(), &sc.req_b).unwrap(),
            2
        );
        assert_eq!(FsHandoffStore::head_revision(session.path()), Some(2));
        let first = FsHandoffStore::load_revision(session.path(), 1)
            .unwrap()
            .unwrap();
        assert_eq!(first.revision, 1);
        assert_eq!(first.source_map, sc.req_a.source_map);
        assert!(FsHandoffStore::load_revision(session.path(), 99)
            .unwrap()
            .is_none());
        // Unmigrated: no HEAD revision, nothing created.
        let fresh = TempSession::new("source-map-fresh");
        assert_eq!(FsHandoffStore::head_revision(fresh.path()), None);
    }

    #[test]
    fn fork_history_keeps_boundary_sources_and_refuses_split_cut() {
        let (session, sc) = seeded_a("fork-history");
        FsHandoffStore::commit(session.path(), &sc.req_b).unwrap();
        let mut record = FsHandoffStore::load(session.path()).unwrap().unwrap();
        // Keep the first turn only: future span material must not travel.
        let (child, map) = fork_history(&record, 2).unwrap();
        assert_eq!(child.revision, 1);
        assert_eq!(child.parent, None);
        assert_eq!(child.active_order.len(), 2);
        let kept: Vec<String> = child
            .spans
            .iter()
            .flat_map(|span| span.items.iter())
            .map(|item| item.as_value().to_string())
            .collect();
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|item| !item.contains("hello b")));
        assert_eq!(map.len(), 2);
        // Full keep carries everything, renumbered.
        let (full, _) = fork_history(&record, 4).unwrap();
        assert_eq!(full.active_order.len(), 4);
        // A cut splitting one source across projection items is refused.
        record.source_map = vec![
            vec![SourceRef::new(1, 0)],
            vec![SourceRef::new(1, 0)],
            vec![SourceRef::new(1, 1)],
        ];
        assert!(fork_history(&record, 1).is_err());
        assert!(fork_history(&record, 99).is_err());
    }
}
