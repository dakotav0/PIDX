#![allow(clippy::enum_variant_names)]
//! Tool definitions and handler for the PIDX MCP server.
//!
//! Each tool struct is annotated with `#[mcp_tool]` (name + description shown to
//! the AI client) and derives `JsonSchema` + `Deserialize` (generates the JSON Schema
//! the client validates arguments against).
//!
//! `PidxHandler` implements `ServerHandler`:
//!   - `handle_list_tools_request` — returns all tool descriptors via `tool_box!`
//!   - `handle_call_tool_request`  — matches by tool name, calls the pidx lib
//!
//! ## Error handling convention
//!
//! `CallToolError` wraps a `std::error::Error`. We use plain `String` errors
//! (via `.map_err(|e| e.to_string())`) rather than `anyhow::Error` to stay
//! compatible with the SDK's trait bounds.

use async_trait::async_trait;
use rust_mcp_sdk::{
    macros::{self, JsonSchema},
    mcp_server::ServerHandler,
    schema::{
        CallToolError, CallToolRequestParams, CallToolResult, ListToolsResult,
        PaginatedRequestParams, RpcError,
    },
    tool_box, McpServer,
};
use serde::Deserialize;
use tracing::{info, warn};
use uuid::Uuid;

use pidx::{
    clear_queues, curate_proposed, flip_one_observation, ingest_and_update, process_review_item,
    render_tier_output, resolve_delta_conflict, resolve_field_mut, run_decay_pass,
    validate_bridge_timestamp, CurateAction, CurateFilter, ProfileStore,
};

// ── Tool input structs ────────────────────────────────────────────────────────

/// List all profiles known to PIDX.
#[macros::mcp_tool(
    name = "pidx_list",
    description = "List all PIDX personality profiles. Returns user IDs, version, confidence score, and last-updated timestamp."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxListTool {}

/// Retrieve a tier-scaled context block for a user.
#[macros::mcp_tool(
    name = "pidx_show",
    description = "Return a formatted context block for a user scaled to the requested tier. nano (~180t): identity core only. micro (~550t): + register + working basics. standard (~1400t): + domains/values/reasoning/full working. rich (~3200t): + signals/annotations/conflicts."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxShowTool {
    /// User ID (e.g. `dakota` or `kotaraine`)
    pub user_id: String,
    /// Output tier: `nano`, `micro`, `standard`, or `rich`
    pub tier: String,
}

/// Get the observation status summary for a user.
#[macros::mcp_tool(
    name = "pidx_status",
    description = "Return a per-field observation summary: how many are confirmed, proposed, and flagged as deltas. Also reports open delta and review queue counts."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxStatusTool {
    /// User ID
    pub user_id: String,
}

/// Compact the profile: move dead fields (all observations archived or
/// rejected) into the archive, keeping live lists dense. Audit trail survives.
#[macros::mcp_tool(
    name = "pidx_compact",
    description = "Compact a PIDX profile: move dead fields (observations all archived or rejected) into the profile archive so live lists stay dense. Returns counts of archived fields and observations. The audit trail is preserved — archived observations are permanent record."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxCompactTool {
    /// User ID
    pub user_id: String,
}

/// List observations with filters — the read surface for the review loop.
#[macros::mcp_tool(
    name = "pidx_list_observations",
    description = "List observations with full dot-paths, obs_index, weight, and effective_confidence, filterable by status (defaults to proposed), path prefix, value term, orientation, and session_ref. The read surface for the propose→validate→review→act loop."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxListObservationsTool {
    /// User ID
    pub user_id: String,
    /// Only rows with this status (proposed|confirmed|rejected|delta|archived|all).
    /// Defaults to proposed when omitted.
    #[serde(default)]
    pub status: Option<String>,
    /// Only rows whose path starts with this prefix (e.g. "signals.phrases").
    #[serde(default)]
    pub path: Option<String>,
    /// Only rows whose value contains this substring (case-insensitive).
    #[serde(default)]
    pub term: Option<String>,
    /// Only rows whose source orientation contains this substring (case-insensitive).
    #[serde(default)]
    pub orientation: Option<String>,
    /// Only rows with this exact session_ref.
    #[serde(default)]
    pub session_ref: Option<String>,
    /// Cap on returned rows. 0 (default) = no cap.
    #[serde(default)]
    pub limit: u64,
}

/// Get one field's observations by exact full path, e.g. signals.phrases.2
#[macros::mcp_tool(
    name = "pidx_get_observation",
    description = "Get one field's observations by exact full path (signals.phrases.2, working.mode, extra.moment.0). Returns rows with value, status, source, confidence, and updated timestamp."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxGetObservationTool {
    /// User ID
    pub user_id: String,
    /// Full dot-path: signals.phrases.2, working.mode, extra.moment.0
    pub path: String,
}

/// Ingest a bridge packet JSON file into a profile.
#[macros::mcp_tool(
    name = "pidx_ingest",
    description = "Ingest a bridge packet JSON file into a PIDX profile. The packet contains raw observations produced by an AI orientation layer. Returns counts of proposed observations and delta flags raised. user_id may be omitted when the packet contains a target_profile field."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxIngestTool {
    /// User ID. Optional when the bridge packet contains a `target_profile` field.
    pub user_id: Option<String>,
    /// Absolute path to the `.bridge.json` packet file
    pub packet_path: String,
}

/// Confirm a proposed observation.
#[macros::mcp_tool(
    name = "pidx_confirm",
    description = "Flip a proposed observation to confirmed status. When index is omitted, automatically confirms the first Proposed observation in that field. Use pidx_list_observations or pidx_status to find field paths and obs_index."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxConfirmTool {
    /// User ID
    pub user_id: String,
    /// Dot-path to the field (e.g. `working.mode`, `identity.reasoning.style`)
    pub field: String,
    /// Zero-based observation index within that field (defaults to first Proposed if omitted)
    #[serde(default)]
    pub index: Option<u64>,
}

/// Reject a proposed observation.
#[macros::mcp_tool(
    name = "pidx_reject",
    description = "Reject a proposed observation, removing it from active consideration. When index is omitted, automatically rejects the first Proposed observation in that field. The observation is marked rejected but not deleted, preserving audit history."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxRejectTool {
    /// User ID
    pub user_id: String,
    /// Dot-path to the field
    pub field: String,
    /// Zero-based observation index (defaults to first Proposed if omitted)
    #[serde(default)]
    pub index: Option<u64>,
}

/// Bulk-confirm all proposed observations under a field prefix.
#[macros::mcp_tool(
    name = "pidx_confirm_all",
    description = "Confirm all proposed observations under a dot-path prefix (e.g. `identity.core`, `signals`, `working`, or empty string for all), optionally filtered by source orientation, session_ref, or min_confidence. Updates weights and overall confidence."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxConfirmAllTool {
    /// User ID
    pub user_id: String,
    /// Dot-path prefix to confirm under (e.g. `identity.core`, `working`)
    pub field_prefix: String,
    /// Optional source orientation substring filter (e.g. `claude`, `ada`)
    #[serde(default)]
    pub orientation: Option<String>,
    /// Optional exact session_ref filter
    #[serde(default)]
    pub session_ref: Option<String>,
    /// Optional minimum base confidence filter
    #[serde(default)]
    pub min_confidence: Option<f64>,
}

/// Bulk-reject all proposed observations under a field prefix.
#[macros::mcp_tool(
    name = "pidx_reject_all",
    description = "Reject all proposed observations under a dot-path prefix, optionally filtered by source orientation or session_ref. Returns the count and list of fields updated."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxRejectAllTool {
    /// User ID
    pub user_id: String,
    /// Dot-path prefix to reject under
    pub field_prefix: String,
    /// Optional source orientation substring filter
    #[serde(default)]
    pub orientation: Option<String>,
    /// Optional exact session_ref filter
    #[serde(default)]
    pub session_ref: Option<String>,
}

/// Clear specific pending queues or unconfirmed observations.
#[macros::mcp_tool(
    name = "pidx_clear",
    description = "Clear specific pending queues or unconfirmed observations from the profile. Target must be \"deltas\", \"reviews\", \"proposed\", or \"all\"."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxClearTool {
    /// User ID
    pub user_id: String,
    /// Which data to clear: "deltas", "reviews", "proposed", or "all"
    pub target: String,
}

/// List open delta conflicts for a user.
#[macros::mcp_tool(
    name = "pidx_delta_list",
    description = "List all open (unresolved) delta conflicts for a user. Each delta has an ID, the conflicting field path, and both candidate observations (a and b)."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxDeltaListTool {
    /// User ID
    pub user_id: String,
}

/// Resolve a delta conflict by choosing a or b.
#[macros::mcp_tool(
    name = "pidx_delta_resolve",
    description = "Resolve an open delta conflict. Pass the delta ID from pidx_delta_list and `keep` = \"a\" or \"b\" to choose which observation becomes confirmed (the other is rejected)."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxDeltaResolveTool {
    /// User ID
    pub user_id: String,
    /// Delta ID from pidx_delta_list
    pub delta_id: String,
    /// Which side to keep: `"a"` or `"b"`
    pub keep: String,
}

/// List observations flagged for review by the decay pass.
#[macros::mcp_tool(
    name = "pidx_review_list",
    description = "List all observations pending review (flagged by the decay pass as low-confidence). Each item has an ID, field path, index, and effective confidence."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxReviewListTool {
    /// User ID
    pub user_id: String,
}

/// Process a review item: solidify or discard the observation.
#[macros::mcp_tool(
    name = "pidx_review_process",
    description = "Process a review item. action = \"solidify\" marks the observation decay-exempt and confirms it; action = \"discard\" archives it."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxReviewProcessTool {
    /// User ID
    pub user_id: String,
    /// Review item ID from pidx_review_list
    pub review_id: String,
    /// `"solidify"` to keep and exempt from decay, `"discard"` to archive
    pub action: String,
}

/// Attach a note to a profile field.
#[macros::mcp_tool(
    name = "pidx_annotate",
    description = "Attach a text note to a profile field. Pinned annotations appear in Rich-tier output. Author is set to \"mcp\"."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxAnnotateTool {
    /// User ID
    pub user_id: String,
    /// Dot-path to the field to annotate (e.g. `working.mode`)
    pub field: String,
    /// The annotation text
    pub note: String,
    /// Whether to pin this annotation to Rich-tier output
    pub pinned: bool,
}

/// Compare two PIDX profiles and return a structured diff.
#[macros::mcp_tool(
    name = "pidx_diff",
    description = "Compare two PIDX profiles and return a structured diff of their register metrics, working style, and core identity observations."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxDiffTool {
    /// First user ID
    pub user_a: String,
    /// Second user ID
    pub user_b: String,
}

/// Run a decay pass to flag low-confidence observations for review.
#[macros::mcp_tool(
    name = "pidx_decay",
    description = "Run a decay pass over all confirmed observations. Any observation whose effective confidence has fallen below the threshold is moved to the review queue. Returns the count of newly flagged observations."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxDecayTool {
    /// User ID
    pub user_id: String,
    /// Confidence threshold below which observations are flagged (default 0.30)
    pub threshold: Option<f64>,
}

/// Scan a mailbox directory for new bridge packets and auto-ingest them.
#[macros::mcp_tool(
    name = "pidx_mailbox_scan",
    description = "Scan a directory for new .bridge.json observation packets and auto-ingest matching ones. Optionally filter by user_id (target_profile) and/or source orientation so agents only ingest their own queue. Processed files move to processed/ subdir."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxMailboxScanTool {
    /// Directory to scan. Defaults to ~/Library/Application Support/pidx/mailbox/incoming (or mailbox/).
    #[serde(default)]
    pub directory: Option<String>,
    /// Optional profile ID filter: only ingest packets whose target_profile matches (or use as fallback when absent).
    #[serde(default)]
    pub user_id: Option<String>,
    /// Optional orientation substring filter: only ingest packets whose effective orientation matches.
    #[serde(default)]
    pub orientation: Option<String>,
}

/// Get the PIDX-type derived from a user's calibration seed.
#[macros::mcp_tool(
    name = "pidx_type",
    description = "Get the PIDX-type derived from a user's calibration seed. Returns decay lambdas, hardening multiplier, review threshold, and MBTI axes. Run pidx_calibrate_derive first if the user has no calibration seed."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxTypeTool {
    /// User ID (e.g. `dakota`)
    pub user_id: String,
}

/// Derive a calibration seed from a user's profile observations and store it in the profile.
#[macros::mcp_tool(
    name = "pidx_calibrate_derive",
    description = "Analyze a user's confirmed observations to derive optimal decay rates, hardening multiplier, and review threshold. Stores the calibration seed in the profile and returns the derived PIDX-type."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxCalibrateDeriveTool {
    /// User ID (e.g. `dakota`)
    pub user_id: String,
}

/// Set or reset a domain-level calibration override on a user's profile.
#[macros::mcp_tool(
    name = "pidx_calibrate_set",
    description = "Set or reset per-domain calibration weights/decay parameters (decay, hardening_multiplier, max_weight, review_threshold) on a user's profile."
)]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PidxCalibrateSetTool {
    /// User ID (e.g. `dakota`)
    pub user_id: String,
    /// Domain/field class key (`identity`, `value`, `register`, `domain`, `working`, `signal`, `extra`)
    pub domain: String,
    /// Override decay rate (lambda)
    #[serde(default)]
    pub decay: Option<f64>,
    /// Override hardening multiplier
    #[serde(default)]
    pub hardening_multiplier: Option<f64>,
    /// Override max weight cap
    #[serde(default)]
    pub max_weight: Option<f64>,
    /// Override review threshold
    #[serde(default)]
    pub review_threshold: Option<f64>,
    /// When true, reset this domain override back to inheritance
    #[serde(default)]
    pub reset: Option<bool>,
}

// Register all tools — generates `PidxTools` enum + `PidxTools::tools()` vec
tool_box!(
    PidxTools,
    [
        PidxListTool,
        PidxShowTool,
        PidxStatusTool,
        PidxCompactTool,
        PidxListObservationsTool,
        PidxGetObservationTool,
        PidxIngestTool,
        PidxMailboxScanTool,
        PidxConfirmTool,
        PidxRejectTool,
        PidxConfirmAllTool,
        PidxRejectAllTool,
        PidxClearTool,
        PidxDeltaListTool,
        PidxDeltaResolveTool,
        PidxReviewListTool,
        PidxReviewProcessTool,
        PidxAnnotateTool,
        PidxDiffTool,
        PidxDecayTool,
        PidxTypeTool,
        PidxCalibrateDeriveTool,
        PidxCalibrateSetTool,
    ]
);

// ── Handler ───────────────────────────────────────────────────────────────────

pub struct PidxHandler {
    store: ProfileStore,
}

impl PidxHandler {
    pub fn new() -> Self {
        let dir = ProfileStore::default_dir();
        tracing::info!(profiles_dir = %dir.display(), "PidxHandler initialised");
        Self {
            store: ProfileStore::new(dir),
        }
    }
}

// ── ServerHandler impl ────────────────────────────────────────────────────────

#[async_trait]
impl ServerHandler for PidxHandler {
    async fn handle_list_tools_request(
        &self,
        _request: Option<PaginatedRequestParams>,
        _runtime: std::sync::Arc<dyn McpServer>,
    ) -> std::result::Result<ListToolsResult, RpcError> {
        Ok(ListToolsResult {
            tools: PidxTools::tools(),
            meta: None,
            next_cursor: None,
        })
    }

    async fn handle_call_tool_request(
        &self,
        params: CallToolRequestParams,
        _runtime: std::sync::Arc<dyn McpServer>,
    ) -> std::result::Result<CallToolResult, CallToolError> {
        let tool = PidxTools::try_from(params.clone())
            .map_err(|_| CallToolError::unknown_tool(params.name.clone()))?;

        match tool {
            PidxTools::PidxListTool(_) => self.handle_list().await,
            PidxTools::PidxShowTool(t) => self.handle_show(t).await,
            PidxTools::PidxStatusTool(t) => self.handle_status(t).await,
            PidxTools::PidxCompactTool(t) => self.handle_compact(t).await,
            PidxTools::PidxListObservationsTool(t) => self.handle_list_observations(t).await,
            PidxTools::PidxGetObservationTool(t) => self.handle_get_observation(t).await,
            PidxTools::PidxIngestTool(t) => self.handle_ingest(t).await,
            PidxTools::PidxMailboxScanTool(t) => self.handle_mailbox_scan(t).await,
            PidxTools::PidxConfirmTool(t) => self.handle_confirm(t).await,
            PidxTools::PidxRejectTool(t) => self.handle_reject(t).await,
            PidxTools::PidxConfirmAllTool(t) => self.handle_confirm_all(t).await,
            PidxTools::PidxRejectAllTool(t) => self.handle_reject_all(t).await,
            PidxTools::PidxClearTool(t) => self.handle_clear(t).await,
            PidxTools::PidxDeltaListTool(t) => self.handle_delta_list(t).await,
            PidxTools::PidxDeltaResolveTool(t) => self.handle_delta_resolve(t).await,
            PidxTools::PidxReviewListTool(t) => self.handle_review_list(t).await,
            PidxTools::PidxReviewProcessTool(t) => self.handle_review_process(t).await,
            PidxTools::PidxAnnotateTool(t) => self.handle_annotate(t).await,
            PidxTools::PidxDiffTool(t) => self.handle_diff(t).await,
            PidxTools::PidxDecayTool(t) => self.handle_decay(t).await,
            PidxTools::PidxTypeTool(t) => self.handle_type(t).await,
            PidxTools::PidxCalibrateDeriveTool(t) => self.handle_calibrate_derive(t).await,
            PidxTools::PidxCalibrateSetTool(t) => self.handle_calibrate_set(t).await,
        }
    }
}

// ── Tool implementations ──────────────────────────────────────────────────────

type ToolResult = std::result::Result<CallToolResult, CallToolError>;

/// Convert any Display-able error into a CallToolError.
fn tool_err(msg: impl std::fmt::Display) -> CallToolError {
    CallToolError::new(std::io::Error::other(msg.to_string()))
}

/// Serialize a value to pretty JSON and wrap in a text content result.
fn json_text(val: &serde_json::Value) -> ToolResult {
    Ok(CallToolResult::text_content(vec![
        serde_json::to_string_pretty(val).unwrap_or_default().into(),
    ]))
}

impl PidxHandler {
    async fn handle_list(&self) -> ToolResult {
        let dir = self.store.dir();
        let mut users: Vec<serde_json::Value> = Vec::new();

        if dir.exists() {
            let entries = std::fs::read_dir(dir).map_err(tool_err)?;
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(user_id) = name.strip_suffix(".pidx.json") else {
                    continue;
                };
                if let Ok(mut profile) = self.store.load_or_create(user_id) {
                    profile.recompute_overall_confidence();
                    users.push(serde_json::json!({
                        "user_id": user_id,
                        "version": profile.meta.version,
                        "updated": profile.meta.updated,
                        "overall_confidence": profile.meta.overall_confidence,
                    }));
                }
            }
        }
        users.sort_by(|a, b| {
            a["user_id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["user_id"].as_str().unwrap_or(""))
        });

        info!(count = users.len(), "pidx_list");
        json_text(&serde_json::json!({ "count": users.len(), "users": users }))
    }

    async fn handle_show(&self, t: PidxShowTool) -> ToolResult {
        use pidx::output::Tier;
        let tier: Tier = t.tier.parse().map_err(tool_err)?;
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let output = render_tier_output(&mut profile, tier);
        info!(user_id = %t.user_id, tier = %t.tier, "pidx_show");
        Ok(CallToolResult::text_content(vec![output.into()]))
    }

    async fn handle_status(&self, t: PidxStatusTool) -> ToolResult {
        use pidx::models::observation::ObservationStatus;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        profile.recompute_overall_confidence();

        let mut summaries: Vec<serde_json::Value> = Vec::new();

        let scalar_fields: &[(&str, &pidx::models::observation::ObservationField)] = &[
            ("working.mode", &profile.working.mode),
            ("working.pace", &profile.working.pace),
            ("working.feedback", &profile.working.feedback),
            ("working.pattern", &profile.working.pattern),
            (
                "identity.reasoning.style",
                &profile.identity.reasoning.style,
            ),
            (
                "identity.reasoning.pattern",
                &profile.identity.reasoning.pattern,
            ),
            (
                "identity.reasoning.intake",
                &profile.identity.reasoning.intake,
            ),
            (
                "identity.reasoning.stance",
                &profile.identity.reasoning.stance,
            ),
        ];

        for (path, field) in scalar_fields {
            if !field.has_live() {
                continue;
            }
            let c = field
                .observations
                .iter()
                .filter(|o| o.status == ObservationStatus::Confirmed)
                .count();
            let p = field
                .observations
                .iter()
                .filter(|o| o.status == ObservationStatus::Proposed)
                .count();
            let d = field
                .observations
                .iter()
                .filter(|o| o.status == ObservationStatus::Delta)
                .count();
            summaries.push(
                serde_json::json!({ "path": path, "confirmed": c, "proposed": p, "delta": d }),
            );
        }

        // List fields
        let list_fields: &[(&str, &[pidx::models::observation::ObservationField])] = &[
            ("identity.core", &profile.identity.core),
            ("domains", &profile.domains),
            ("values", &profile.values),
            ("signals.phrases", &profile.signals.phrases),
            ("signals.avoidances", &profile.signals.avoidances),
            ("signals.rhythms", &profile.signals.rhythms),
            ("signals.framings", &profile.signals.framings),
        ];

        for (base, slice) in list_fields {
            for (i, f) in slice.iter().enumerate() {
                if !f.has_live() {
                    continue;
                }
                let c = f
                    .observations
                    .iter()
                    .filter(|o| o.status == ObservationStatus::Confirmed)
                    .count();
                let p = f
                    .observations
                    .iter()
                    .filter(|o| o.status == ObservationStatus::Proposed)
                    .count();
                let d = f
                    .observations
                    .iter()
                    .filter(|o| o.status == ObservationStatus::Delta)
                    .count();
                let proposed_indices: Vec<usize> = f
                    .observations
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| o.status == ObservationStatus::Proposed)
                    .map(|(idx, _)| idx)
                    .collect();
                let mut entry = serde_json::json!({
                    "path": format!("{base}.{i}"),
                    "confirmed": c, "proposed": p, "delta": d
                });
                if f.proposal_count > 1 {
                    entry["proposal_count"] = serde_json::json!(f.proposal_count);
                }
                if !proposed_indices.is_empty() {
                    entry["proposed_indices"] = serde_json::json!(proposed_indices);
                }
                summaries.push(entry);
            }
        }

        // Extra bucket
        for (key, fields) in &profile.extra {
            for (i, f) in fields.iter().enumerate() {
                if !f.has_live() {
                    continue;
                }
                let c = f
                    .observations
                    .iter()
                    .filter(|o| o.status == ObservationStatus::Confirmed)
                    .count();
                let p = f
                    .observations
                    .iter()
                    .filter(|o| o.status == ObservationStatus::Proposed)
                    .count();
                let d = f
                    .observations
                    .iter()
                    .filter(|o| o.status == ObservationStatus::Delta)
                    .count();
                let proposed_indices: Vec<usize> = f
                    .observations
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| o.status == ObservationStatus::Proposed)
                    .map(|(idx, _)| idx)
                    .collect();
                let mut entry = serde_json::json!({
                    "path": format!("extra.{key}.{i}"),
                    "confirmed": c, "proposed": p, "delta": d
                });
                if f.proposal_count > 1 {
                    entry["proposal_count"] = serde_json::json!(f.proposal_count);
                }
                if !proposed_indices.is_empty() {
                    entry["proposed_indices"] = serde_json::json!(proposed_indices);
                }
                summaries.push(entry);
            }
        }

        info!(user_id = %t.user_id, "pidx_status");
        json_text(&serde_json::json!({
            "user_id": t.user_id,
            "version": profile.meta.version,
            "overall_confidence": profile.meta.overall_confidence,
            "updated": profile.meta.updated,
            "fields": summaries,
            "delta_queue_open": profile.delta_queue.iter().filter(|d| !d.resolved).count(),
            "review_queue_pending": profile.review_queue.iter().filter(|r| !r.resolved).count(),
        }))
    }

    async fn handle_compact(&self, t: PidxCompactTool) -> ToolResult {
        use pidx::models::compaction::compact_profile;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let report = compact_profile(&mut profile);
        profile.meta.bump_version();
        self.store.save(&mut profile).map_err(tool_err)?;

        info!(user_id = %t.user_id, fields_archived = report.fields_archived, "pidx_compact");
        json_text(&serde_json::json!({
            "user_id": t.user_id,
            "lists_compacted": report.lists_compacted,
            "fields_archived": report.fields_archived,
            "observations_archived": report.observations_archived,
            "archive_total": report.archive_total,
        }))
    }

    async fn handle_list_observations(&self, t: PidxListObservationsTool) -> ToolResult {
        use pidx::models::observation::ObservationStatus;
        use pidx::reads::{list_observations, ObservationQuery};

        let profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;

        // Default: proposed — the review loop's missing read side. Explicit
        // statuses opt into other states.
        let status = match t.status.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("") => Some(ObservationStatus::Proposed),
            Some("all") => None,
            Some("proposed") => Some(ObservationStatus::Proposed),
            Some("confirmed") => Some(ObservationStatus::Confirmed),
            Some("rejected") => Some(ObservationStatus::Rejected),
            Some("delta") => Some(ObservationStatus::Delta),
            Some("archived") => Some(ObservationStatus::Archived),
            Some(other) => {
                return Err(tool_err(format!(
                    "unknown status `{other}` (proposed|confirmed|rejected|delta|archived|all)"
                )))
            }
        };

        let q = ObservationQuery {
            status,
            path_prefix: t.path.clone(),
            term: t.term.clone(),
            orientation: t.orientation.clone(),
            session_ref: t.session_ref.clone(),
            limit: (t.limit > 0).then_some(t.limit as usize),
        };
        let rows = list_observations(&profile, &q);

        info!(user_id = %t.user_id, rows = rows.len(), "pidx_list_observations");
        json_text(&serde_json::json!({ "user_id": t.user_id, "observations": rows }))
    }

    async fn handle_get_observation(&self, t: PidxGetObservationTool) -> ToolResult {
        use pidx::reads::get_field_rows;

        let profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let rows = get_field_rows(&profile, &t.path)
            .ok_or_else(|| tool_err(format!("no field at path `{}`", t.path)))?;

        info!(user_id = %t.user_id, path = %t.path, "pidx_get_observation");
        json_text(
            &serde_json::json!({ "user_id": t.user_id, "path": t.path, "observations": rows }),
        )
    }

    async fn handle_ingest(&self, t: PidxIngestTool) -> ToolResult {
        use pidx::models::bridge::BridgePacket;

        let raw = std::fs::read_to_string(&t.packet_path)
            .map_err(|e| tool_err(format!("cannot read {}: {}", t.packet_path, e)))?;
        let packet: BridgePacket = serde_json::from_str(&raw)
            .map_err(|e| tool_err(format!("invalid bridge packet: {}", e)))?;

        validate_bridge_timestamp(&packet).map_err(tool_err)?;

        // Resolve user_id: explicit arg takes precedence, then packet's target_profile.
        let user_id = t
            .user_id
            .as_deref()
            .or(packet.target_profile.as_deref())
            .ok_or_else(|| tool_err("user_id is required when packet has no target_profile"))?
            .to_string();

        let filename = std::path::Path::new(&t.packet_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown.bridge.json");

        let mut profile = self.store.load_or_create(&user_id).map_err(tool_err)?;
        let (proposed, deltas, extra_keys, reinforcement) =
            ingest_and_update(&mut profile, &packet, filename, None);
        self.store.save(&mut profile).map_err(tool_err)?;

        info!(
            user_id = %user_id,
            proposed,
            deltas,
            reinforced = reinforcement.reinforced,
            ?extra_keys,
            "pidx_ingest"
        );
        json_text(&serde_json::json!({
            "ok": true,
            "user_id": user_id,
            "observations_proposed": proposed,
            "deltas_flagged": deltas,
            "reinforced": reinforcement.reinforced,
            "overall_confidence": profile.meta.overall_confidence,
            "extra_fields": extra_keys,
        }))
    }

    async fn handle_confirm(&self, t: PidxConfirmTool) -> ToolResult {
        use pidx::models::observation::ObservationStatus;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let (idx, val) = flip_one_observation(
            &mut profile,
            &t.field,
            t.index.map(|i| i as usize),
            ObservationStatus::Confirmed,
        )
        .map_err(tool_err)?;

        self.store.save(&mut profile).map_err(tool_err)?;
        info!(user_id = %t.user_id, field = %t.field, index = idx, "pidx_confirm");
        json_text(&serde_json::json!({
            "ok": true,
            "field": t.field,
            "index": idx,
            "value": val,
            "overall_confidence": profile.meta.overall_confidence,
        }))
    }

    async fn handle_reject(&self, t: PidxRejectTool) -> ToolResult {
        use pidx::models::observation::ObservationStatus;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let (idx, _) = flip_one_observation(
            &mut profile,
            &t.field,
            t.index.map(|i| i as usize),
            ObservationStatus::Rejected,
        )
        .map_err(tool_err)?;

        self.store.save(&mut profile).map_err(tool_err)?;
        warn!(user_id = %t.user_id, field = %t.field, index = idx, "pidx_reject");
        json_text(&serde_json::json!({
            "ok": true,
            "field": t.field,
            "index": idx,
        }))
    }

    async fn handle_confirm_all(&self, t: PidxConfirmAllTool) -> ToolResult {
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let res = curate_proposed(
            &mut profile,
            &CurateFilter {
                path_prefix: &t.field_prefix,
                orientation: t.orientation.as_deref(),
                session_ref: t.session_ref.as_deref(),
                min_confidence: t.min_confidence,
            },
            CurateAction::Confirm,
        );
        let count = res.observations_updated;
        if count > 0 {
            self.store.save(&mut profile).map_err(tool_err)?;
        }
        info!(user_id = %t.user_id, prefix = %t.field_prefix, count, "pidx_confirm_all");
        json_text(&serde_json::json!({
            "ok": true,
            "confirmed_count": count,
            "fields": res.fields,
            "overall_confidence": profile.meta.overall_confidence,
        }))
    }

    async fn handle_reject_all(&self, t: PidxRejectAllTool) -> ToolResult {
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let res = curate_proposed(
            &mut profile,
            &CurateFilter {
                path_prefix: &t.field_prefix,
                orientation: t.orientation.as_deref(),
                session_ref: t.session_ref.as_deref(),
                min_confidence: None,
            },
            CurateAction::Reject,
        );
        let count = res.observations_updated;
        if count > 0 {
            self.store.save(&mut profile).map_err(tool_err)?;
        }
        info!(user_id = %t.user_id, prefix = %t.field_prefix, count, "pidx_reject_all");
        json_text(&serde_json::json!({
            "ok": true,
            "rejected_count": count,
            "fields": res.fields,
        }))
    }

    async fn handle_clear(&self, t: PidxClearTool) -> ToolResult {
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let cleared_count = clear_queues(&mut profile, &t.target).map_err(tool_err)?;
        if cleared_count > 0 {
            self.store.save(&mut profile).map_err(tool_err)?;
        }
        info!(user_id = %t.user_id, target = %t.target, cleared_count, "pidx_clear");
        json_text(&serde_json::json!({
            "ok": true,
            "target": t.target,
            "cleared_count": cleared_count,
        }))
    }

    async fn handle_delta_list(&self, t: PidxDeltaListTool) -> ToolResult {
        let profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let items: Vec<serde_json::Value> = profile
            .delta_queue
            .iter()
            .filter(|d| !d.resolved)
            .map(|d| {
                serde_json::json!({
                    "id": d.id,
                    "field": d.field,
                    "created_at": d.created_at,
                    "a": {
                        "session_ref": d.a.source.session_ref,
                        "value": format!("{:?}", d.a.value),
                        "confidence": d.a.confidence,
                    },
                    "b": {
                        "session_ref": d.b.source.session_ref,
                        "value": format!("{:?}", d.b.value),
                        "confidence": d.b.confidence,
                    },
                })
            })
            .collect();
        info!(user_id = %t.user_id, count = items.len(), "pidx_delta_list");
        json_text(&serde_json::json!({ "user_id": t.user_id, "deltas": items }))
    }

    async fn handle_delta_resolve(&self, t: PidxDeltaResolveTool) -> ToolResult {
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let field_path =
            resolve_delta_conflict(&mut profile, &t.delta_id, &t.keep).map_err(tool_err)?;

        self.store.save(&mut profile).map_err(tool_err)?;
        info!(user_id = %t.user_id, delta_id = %t.delta_id, keep = %t.keep, "pidx_delta_resolve");
        json_text(&serde_json::json!({
            "ok": true,
            "delta_id": t.delta_id,
            "kept": t.keep,
            "field": field_path,
            "overall_confidence": profile.meta.overall_confidence,
        }))
    }

    async fn handle_review_list(&self, t: PidxReviewListTool) -> ToolResult {
        let profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let items: Vec<serde_json::Value> = profile
            .review_queue
            .iter()
            .filter(|r| !r.resolved)
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "field": r.field,
                    "index": r.observation_index,
                    "effective_confidence": r.effective_confidence,
                    "flagged_at": r.flagged_at,
                })
            })
            .collect();
        info!(user_id = %t.user_id, count = items.len(), "pidx_review_list");
        json_text(&serde_json::json!({ "user_id": t.user_id, "review_items": items }))
    }

    async fn handle_review_process(&self, t: PidxReviewProcessTool) -> ToolResult {
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let (field_path, obs_idx, _) =
            process_review_item(&mut profile, &t.review_id, &t.action).map_err(tool_err)?;

        self.store.save(&mut profile).map_err(tool_err)?;
        info!(user_id = %t.user_id, review_id = %t.review_id, action = %t.action, "pidx_review_process");
        json_text(&serde_json::json!({
            "ok": true,
            "review_id": t.review_id,
            "action": t.action,
            "field": field_path,
            "index": obs_idx,
            "overall_confidence": profile.meta.overall_confidence,
        }))
    }

    async fn handle_annotate(&self, t: PidxAnnotateTool) -> ToolResult {
        use pidx::models::profile::Annotation;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;

        // Validate the field path exists.
        if resolve_field_mut(&mut profile, &t.field).is_none() {
            return Err(tool_err(format!("unknown field path '{}'", t.field)));
        }

        let id = Uuid::new_v4().to_string();
        profile.annotations.push(Annotation {
            id: id.clone(),
            field: t.field.clone(),
            note: t.note.clone(),
            author: "mcp".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            pinned: t.pinned,
        });

        self.store.save(&mut profile).map_err(tool_err)?;
        info!(user_id = %t.user_id, field = %t.field, pinned = t.pinned, "pidx_annotate");
        json_text(&serde_json::json!({
            "ok": true,
            "id": id,
            "field": t.field,
            "pinned": t.pinned,
        }))
    }

    async fn handle_diff(&self, t: PidxDiffTool) -> ToolResult {
        use pidx::models::observation::ObservationStatus;

        let mut profile_a = self.store.load_or_create(&t.user_a).map_err(tool_err)?;
        let mut profile_b = self.store.load_or_create(&t.user_b).map_err(tool_err)?;
        profile_a.recompute_overall_confidence();
        profile_b.recompute_overall_confidence();

        let cal_a = profile_a.meta.calibration.as_ref();
        let cal_b = profile_b.meta.calibration.as_ref();

        // Register diff
        let reg_a = &profile_a.comm;
        let reg_b = &profile_b.comm;
        let register_diff = serde_json::json!([
            { "metric": "formality",   "a": reg_a.formality.score_with_calibration(None, cal_a),   "b": reg_b.formality.score_with_calibration(None, cal_b) },
            { "metric": "directness",  "a": reg_a.directness.score_with_calibration(None, cal_a),  "b": reg_b.directness.score_with_calibration(None, cal_b) },
            { "metric": "hedging",     "a": reg_a.hedging.score_with_calibration(None, cal_a),     "b": reg_b.hedging.score_with_calibration(None, cal_b) },
            { "metric": "humor",       "a": reg_a.humor.score_with_calibration(None, cal_a),       "b": reg_b.humor.score_with_calibration(None, cal_b) },
            { "metric": "abstraction", "a": reg_a.abstraction.score_with_calibration(None, cal_a), "b": reg_b.abstraction.score_with_calibration(None, cal_b) },
            { "metric": "affect",      "a": reg_a.affect.score_with_calibration(None, cal_a),      "b": reg_b.affect.score_with_calibration(None, cal_b) },
        ]);

        // Working diff
        let working_diff = serde_json::json!({
            "mode_a":     active_text(&profile_a.working.mode, cal_a),
            "mode_b":     active_text(&profile_b.working.mode, cal_b),
            "pace_a":     active_text(&profile_a.working.pace, cal_a),
            "pace_b":     active_text(&profile_b.working.pace, cal_b),
            "feedback_a": active_text(&profile_a.working.feedback, cal_a),
            "feedback_b": active_text(&profile_b.working.feedback, cal_b),
        });

        // Core identity — surface confirmed text observations
        let core_a: Vec<serde_json::Value> = profile_a
            .identity
            .core
            .iter()
            .filter_map(|f| {
                f.observations
                    .iter()
                    .find(|o| o.status == ObservationStatus::Confirmed)
                    .map(|o| serde_json::json!(format!("{:?}", o.value)))
            })
            .collect();
        let core_b: Vec<serde_json::Value> = profile_b
            .identity
            .core
            .iter()
            .filter_map(|f| {
                f.observations
                    .iter()
                    .find(|o| o.status == ObservationStatus::Confirmed)
                    .map(|o| serde_json::json!(format!("{:?}", o.value)))
            })
            .collect();

        info!(user_a = %t.user_a, user_b = %t.user_b, "pidx_diff");
        json_text(&serde_json::json!({
            "user_a": t.user_a,
            "user_b": t.user_b,
            "overall_confidence_a": profile_a.meta.overall_confidence,
            "overall_confidence_b": profile_b.meta.overall_confidence,
            "core_a": core_a,
            "core_b": core_b,
            "register_diff": register_diff,
            "working_diff": working_diff,
        }))
    }

    async fn handle_decay(&self, t: PidxDecayTool) -> ToolResult {
        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let prev_conf = profile.meta.overall_confidence;
        let threshold = t.threshold.unwrap_or(profile.meta.cleanup_policy.threshold);
        let newly_flagged = run_decay_pass(&mut profile, threshold);
        let pending = profile.review_queue.iter().filter(|r| !r.resolved).count();
        if newly_flagged > 0 || (profile.meta.overall_confidence - prev_conf).abs() > 1e-9 {
            self.store.save(&mut profile).map_err(tool_err)?;
        }
        info!(user_id = %t.user_id, threshold, newly_flagged, "pidx_decay");
        json_text(&serde_json::json!({
            "ok": true,
            "newly_flagged": newly_flagged,
            "review_queue_pending": pending,
            "threshold": threshold,
            "overall_confidence": profile.meta.overall_confidence,
        }))
    }

    async fn handle_type(&self, t: PidxTypeTool) -> ToolResult {
        use pidx::models::calibration::get_or_create_calibration;
        use pidx::models::pidx_type::PidxType;

        let profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let seed = profile
            .meta
            .calibration
            .as_ref()
            .cloned()
            .unwrap_or_else(get_or_create_calibration);
        let pt = PidxType::from_calibration(&seed);

        info!(user_id = %t.user_id, "pidx_type");
        json_text(&serde_json::json!({
            "user_id": t.user_id,
            "summary": pt.summary(),
            "calibration_version": pt.calibration_version,
            "identity_decay": pt.identity_decay,
            "signal_decay": pt.signal_decay,
            "working_decay": pt.working_decay,
            "value_decay": pt.value_decay,
            "domain_decay": pt.domain_decay,
            "hardening_multiplier": pt.hardening_multiplier,
            "review_threshold": pt.review_threshold,
            "domain_overrides": pt.domain_overrides,
            "mbti_hint": pt.mbti_hint,
            "mbti_code": pt.mbti_code(Some(&profile.comm)),
        }))
    }

    async fn handle_calibrate_derive(&self, t: PidxCalibrateDeriveTool) -> ToolResult {
        use pidx::models::calibration::derive_and_store_calibration;
        use pidx::models::pidx_type::PidxType;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        derive_and_store_calibration(&mut profile);
        self.store.save(&mut profile).map_err(tool_err)?;

        let seed = profile.meta.calibration.as_ref().unwrap();
        let pt = PidxType::from_calibration(seed);

        info!(user_id = %t.user_id, "pidx_calibrate_derive");
        json_text(&serde_json::json!({
            "ok": true,
            "user_id": t.user_id,
            "version": profile.meta.version,
            "summary": pt.summary(),
            "identity_decay": pt.identity_decay,
            "signal_decay": pt.signal_decay,
            "working_decay": pt.working_decay,
            "value_decay": pt.value_decay,
            "domain_decay": pt.domain_decay,
            "hardening_multiplier": pt.hardening_multiplier,
            "review_threshold": pt.review_threshold,
            "domain_overrides": pt.domain_overrides,
            "mbti_code": pt.mbti_code(Some(&profile.comm)),
        }))
    }

    async fn handle_calibrate_set(&self, t: PidxCalibrateSetTool) -> ToolResult {
        use pidx::models::calibration::{
            calibrate_domain, get_or_create_calibration, reset_domain,
        };
        use pidx::models::pidx_type::PidxType;

        let mut profile = self.store.load_or_create(&t.user_id).map_err(tool_err)?;
        let mut seed = profile
            .meta
            .calibration
            .clone()
            .unwrap_or_else(get_or_create_calibration);

        if t.reset.unwrap_or(false) {
            reset_domain(&mut seed, &t.domain);
        } else {
            calibrate_domain(
                &mut seed,
                &t.domain,
                t.decay,
                t.hardening_multiplier,
                t.max_weight,
                t.review_threshold,
            );
        }

        let pt = PidxType::from_calibration(&seed);
        profile.meta.calibration = Some(seed);
        profile.meta.bump_version();
        profile.recompute_overall_confidence();
        self.store.save(&mut profile).map_err(tool_err)?;

        info!(user_id = %t.user_id, domain = %t.domain, "pidx_calibrate_set");
        json_text(&serde_json::json!({
            "ok": true,
            "user_id": t.user_id,
            "domain": t.domain,
            "calibration_version": pt.calibration_version,
            "overall_confidence": profile.meta.overall_confidence,
            "summary": pt.summary(),
        }))
    }

    async fn handle_mailbox_scan(&self, t: PidxMailboxScanTool) -> ToolResult {
        use pidx::models::bridge::BridgePacket;
        use std::path::PathBuf;

        let mailbox_dir: PathBuf = match t.directory {
            Some(ref d) if d.starts_with('~') => {
                let home = std::env::var("HOME").unwrap_or_default();
                PathBuf::from(d.replacen('~', &home, 1))
            }
            Some(ref d) => PathBuf::from(d),
            None => {
                let default_base = ProfileStore::default_mailbox_dir();
                let incoming = default_base.join("incoming");
                if incoming.exists() {
                    incoming
                } else {
                    default_base
                }
            }
        };

        if !mailbox_dir.exists() {
            return Err(tool_err(format!(
                "directory not found: {}",
                mailbox_dir.display()
            )));
        }

        let processed_dir = mailbox_dir.join("processed");
        std::fs::create_dir_all(&processed_dir).map_err(tool_err)?;

        let mut bridge_files: Vec<PathBuf> = std::fs::read_dir(&mailbox_dir)
            .map_err(tool_err)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(".bridge.json"))
                    .unwrap_or(false)
            })
            .collect();
        bridge_files.sort();

        if bridge_files.is_empty() {
            return json_text(&serde_json::json!({
                "scanned": mailbox_dir.to_string_lossy(),
                "files_found": 0,
                "results": [],
            }));
        }

        let orient_filter = t.orientation.as_ref().map(|s| s.trim().to_lowercase());
        let mut results: Vec<serde_json::Value> = Vec::new();

        for bfile in &bridge_files {
            let filename = bfile
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();

            let raw = match std::fs::read_to_string(bfile) {
                Ok(s) => s,
                Err(e) => {
                    results.push(serde_json::json!({ "file": filename, "ok": false, "error": format!("read error: {e}") }));
                    continue;
                }
            };

            let packet: BridgePacket = match serde_json::from_str(&raw) {
                Ok(p) => p,
                Err(e) => {
                    results.push(serde_json::json!({ "file": filename, "ok": false, "error": format!("invalid packet: {e}") }));
                    continue;
                }
            };

            let user_id = match packet.target_profile.as_deref().or(t.user_id.as_deref()) {
                Some(uid) => uid.to_string(),
                None => {
                    results.push(serde_json::json!({ "file": filename, "ok": false, "error": "no target_profile in packet" }));
                    continue;
                }
            };

            // Agent-scoped queue filtering: skip packets not matching requested user_id/orientation.
            if let Some(ref req_uid) = t.user_id {
                if user_id != *req_uid {
                    continue;
                }
            }
            if let Some(ref req_orient) = orient_filter {
                if !packet
                    .effective_orientation()
                    .to_lowercase()
                    .contains(req_orient)
                {
                    continue;
                }
            }

            if let Err(e) = validate_bridge_timestamp(&packet) {
                results.push(serde_json::json!({ "file": filename, "ok": false, "error": e }));
                continue;
            }

            let mut profile = match self.store.load_or_create(&user_id) {
                Ok(p) => p,
                Err(e) => {
                    results.push(serde_json::json!({ "file": filename, "ok": false, "error": format!("profile load: {e}") }));
                    continue;
                }
            };

            let (proposed, deltas, extra_keys, reinforcement) =
                ingest_and_update(&mut profile, &packet, &filename, None);

            if let Err(e) = self.store.save(&mut profile) {
                results.push(serde_json::json!({ "file": filename, "ok": false, "error": format!("save error: {e}") }));
                continue;
            }

            let dest = processed_dir.join(&filename);
            let move_warn = std::fs::rename(bfile, &dest).err().map(|e| e.to_string());

            info!(
                user_id = %user_id,
                file = %filename,
                proposed,
                deltas,
                reinforced = reinforcement.reinforced,
                ?extra_keys,
                "pidx_mailbox_scan"
            );
            let mut entry = serde_json::json!({
                "file": filename,
                "ok": true,
                "user_id": user_id,
                "proposed": proposed,
                "deltas": deltas,
                "reinforced": reinforcement.reinforced,
                "overall_confidence": profile.meta.overall_confidence,
                "extra_fields": extra_keys,
            });
            if let Some(w) = move_warn {
                entry["warning"] = serde_json::json!(format!("ingested but move failed: {w}"));
            }
            results.push(entry);
        }

        json_text(&serde_json::json!({
            "scanned": mailbox_dir.to_string_lossy(),
            "files_found": bridge_files.len(),
            "results": results,
        }))
    }
}

// ── Diff helpers ──────────────────────────────────────────────────────────────

fn active_text(
    field: &pidx::models::observation::ObservationField,
    cal: Option<&pidx::CalibrationSeed>,
) -> Option<String> {
    use pidx::models::decay::FieldClass;
    use pidx::models::observation::ObservationValue;
    field.active(FieldClass::Working, cal).map(|v| match v {
        ObservationValue::Text(s) => s.clone(),
        ObservationValue::Domain(d) => d.label.clone(),
        ObservationValue::Number(n) => n.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pidx::models::observation::ObservationStatus;

    fn temp_handler(name: &str) -> (PidxHandler, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pidx_mcp_test_{name}_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let handler = PidxHandler {
            store: ProfileStore::new(&dir),
        };
        (handler, dir)
    }

    #[tokio::test]
    async fn mcp_delta_resolve_keep_b_rejects_incumbent_a() {
        let (h, dir) = temp_handler("delta_keep_b");
        let p1 = dir.join("p1.bridge.json");
        let p2 = dir.join("p2.bridge.json");
        std::fs::write(
            &p1,
            serde_json::json!({
                "bridge_version": "0.1",
                "orientation": "claude.sonnet-4-6",
                "session_ref": "s1",
                "timestamp": "2026-04-07T06:00:00+00:00",
                "observations": [{ "field": "working.mode", "value": "sketch-first", "origination": "passive" }]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &p2,
            serde_json::json!({
                "bridge_version": "0.1",
                "orientation": "claude.sonnet-4-6",
                "session_ref": "s2",
                "timestamp": "2026-04-08T06:00:00+00:00",
                "observations": [{ "field": "working.mode", "value": "spec-first", "origination": "passive" }]
            })
            .to_string(),
        )
        .unwrap();

        h.handle_ingest(PidxIngestTool {
            user_id: Some("ada".into()),
            packet_path: p1.to_string_lossy().into(),
        })
        .await
        .unwrap();
        h.handle_confirm(PidxConfirmTool {
            user_id: "ada".into(),
            field: "working.mode".into(),
            index: None,
        })
        .await
        .unwrap();
        h.handle_ingest(PidxIngestTool {
            user_id: Some("ada".into()),
            packet_path: p2.to_string_lossy().into(),
        })
        .await
        .unwrap();

        let profile = h.store.load("ada").unwrap().unwrap();
        let delta_id = profile.delta_queue[0].id.clone();

        h.handle_delta_resolve(PidxDeltaResolveTool {
            user_id: "ada".into(),
            delta_id,
            keep: "b".into(),
        })
        .await
        .unwrap();

        let after = h.store.load("ada").unwrap().unwrap();
        assert_eq!(
            after.working.mode.observations[0].status,
            ObservationStatus::Rejected
        );
        assert_eq!(
            after.working.mode.observations[1].status,
            ObservationStatus::Confirmed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_mailbox_scan_filters_by_user_id_and_orientation() {
        let (h, dir) = temp_handler("mailbox_filter");
        let mailbox = dir.join("mailbox");
        std::fs::create_dir_all(&mailbox).unwrap();

        std::fs::write(
            mailbox.join("ada.bridge.json"),
            serde_json::json!({
                "bridge_version": "0.1",
                "target_profile": "ada",
                "orientation": "claude.sonnet-4-6",
                "session_ref": "s1",
                "timestamp": "2026-04-07T06:00:00+00:00",
                "observations": [{ "field": "working.mode", "value": "sketch-first", "origination": "passive" }]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            mailbox.join("naomi.bridge.json"),
            serde_json::json!({
                "bridge_version": "0.1",
                "target_profile": "naomi",
                "orientation": "local:gemma3:4b",
                "session_ref": "s2",
                "timestamp": "2026-04-07T06:00:00+00:00",
                "observations": [{ "field": "working.mode", "value": "spec-first", "origination": "passive" }]
            })
            .to_string(),
        )
        .unwrap();

        h.handle_mailbox_scan(PidxMailboxScanTool {
            directory: Some(mailbox.to_string_lossy().into()),
            user_id: Some("ada".into()),
            orientation: Some("claude".into()),
        })
        .await
        .unwrap();

        assert!(h.store.load("ada").unwrap().is_some());
        assert!(h.store.load("naomi").unwrap().is_none());
        assert!(mailbox.join("naomi.bridge.json").exists());
        assert!(mailbox.join("processed/ada.bridge.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
