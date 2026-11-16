use std::collections::HashMap;

use uuid::Uuid;

use crate::models::bridge::{
    BridgeObservation, BridgeObservationV2, BridgeOrigination, BridgePacket,
};
use crate::models::calibration::{refresh_calibration, CalibrationSeed};
use crate::models::confidence::{get_base_confidence, Origination, CORROBORATION_BONUS};
use crate::models::decay::FieldClass;
use crate::models::evidence::{Evidence, RegisterMetricName};
use crate::models::observation::{
    Observation, ObservationField, ObservationSource, ObservationStatus, ObservationValue,
};
use crate::models::profile::{BridgeLogEntry, DeltaItem, ProfileDocument, ProfileMeta, ReviewItem};
use crate::models::reinforcement::{
    field_class_for_path, reinforce_from_batch, ReinforcementResult,
};
use crate::models::semantic::SemanticHints;
use crate::traits::IngestSource;

// ── IngestSource for bridge observations ─────────────────────────────────────

/// Pairs origination + source strings for a single observation into an
/// `IngestSource` view. Holds `&str` slices so it works for both v0.1
/// (referencing packet-level fields) and v0.2 (referencing per-observation
/// source fields) without lifetime coupling to the whole packet.
struct BridgeObsSource<'a> {
    origination: BridgeOrigination,
    orientation: &'a str,
    session_ref: &'a str,
    timestamp: &'a str,
}

impl<'a> BridgeObsSource<'a> {
    fn from_v1(obs: &'a BridgeObservation, packet: &'a BridgePacket) -> Self {
        BridgeObsSource {
            origination: obs.origination,
            orientation: packet.effective_orientation(),
            session_ref: packet.effective_session_ref(),
            timestamp: packet.effective_timestamp(),
        }
    }

    fn from_v2(obs: &'a BridgeObservationV2) -> Self {
        BridgeObsSource {
            origination: obs.source.origination,
            orientation: &obs.source.orientation,
            session_ref: &obs.source.session_ref,
            timestamp: &obs.source.timestamp,
        }
    }
}

impl<'a> IngestSource for BridgeObsSource<'a> {
    fn origination(&self) -> Origination {
        Origination::from(self.origination)
    }
    fn orientation(&self) -> &str {
        self.orientation
    }
    fn session_ref(&self) -> &str {
        self.session_ref
    }
}

// ── Field routing ─────────────────────────────────────────────────────────────

/// Result of resolving a dot-path to a field in the profile.
enum FieldRoute<'a> {
    /// New slot created (or singleton field returned). Normal proposed observation.
    Field(&'a mut ObservationField, FieldClass),
    /// Existing proposed slot with the same value — increment `proposal_count` instead
    /// of pushing a new observation.
    DedupField(&'a mut ObservationField),
    /// `"register.evidence"` — additive path, handled separately.
    RegisterEvidence,
}

/// Resolve a dot-path string to a mutable reference into the profile.
///
/// For list fields (`identity.core`, `domains`, `values`, `signals.*`), a new
/// empty `ObservationField` is appended and a reference to it is returned — each
/// bridge observation for these paths represents a distinct value in the list.
///
/// For singleton fields (`identity.reasoning.*`, `working.*`), the existing field
/// is returned by mutable reference so the observation is appended in-place.
///
/// ## Rust lesson: exhaustive match on strings
///
/// Python's `_get_or_create_field` uses `hasattr`/`getattr` reflection. Rust has
/// no runtime reflection, so we use a `match` on `&str`. This is actually safer:
/// add a new profile field path later and the compiler doesn't care — but you
/// won't accidentally silently drop packets for a path you forgot to add here.
/// The `_` arm makes "unknown path → skip" the explicit policy.
fn route_field<'a>(
    profile: &'a mut ProfileDocument,
    path: &str,
    incoming: &serde_json::Value,
) -> FieldRoute<'a> {
    match path {
        "register.evidence" => FieldRoute::RegisterEvidence,

        "identity.core" => {
            let match_res = find_matching_field(&profile.identity.core, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.identity.core.push(ObservationField::default());
                (profile.identity.core.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.identity.core[idx])
            } else {
                FieldRoute::Field(&mut profile.identity.core[idx], FieldClass::Identity)
            }
        }

        "identity.reasoning.style" => {
            FieldRoute::Field(&mut profile.identity.reasoning.style, FieldClass::Identity)
        }
        "identity.reasoning.pattern" => FieldRoute::Field(
            &mut profile.identity.reasoning.pattern,
            FieldClass::Identity,
        ),
        "identity.reasoning.intake" => {
            FieldRoute::Field(&mut profile.identity.reasoning.intake, FieldClass::Identity)
        }
        "identity.reasoning.stance" => {
            FieldRoute::Field(&mut profile.identity.reasoning.stance, FieldClass::Identity)
        }

        "domains" => {
            let match_res = find_matching_field(&profile.domains, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.domains.push(ObservationField::default());
                (profile.domains.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.domains[idx])
            } else {
                FieldRoute::Field(&mut profile.domains[idx], FieldClass::Domain)
            }
        }

        "values" => {
            let match_res = find_matching_field(&profile.values, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.values.push(ObservationField::default());
                (profile.values.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.values[idx])
            } else {
                FieldRoute::Field(&mut profile.values[idx], FieldClass::Value)
            }
        }

        "signals.phrases" => {
            let match_res = find_matching_field(&profile.signals.phrases, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.signals.phrases.push(ObservationField::default());
                (profile.signals.phrases.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.signals.phrases[idx])
            } else {
                FieldRoute::Field(&mut profile.signals.phrases[idx], FieldClass::Signal)
            }
        }
        "signals.avoidances" => {
            let match_res = find_matching_field(&profile.signals.avoidances, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.signals.avoidances.push(ObservationField::default());
                (profile.signals.avoidances.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.signals.avoidances[idx])
            } else {
                FieldRoute::Field(&mut profile.signals.avoidances[idx], FieldClass::Signal)
            }
        }
        "signals.rhythms" => {
            let match_res = find_matching_field(&profile.signals.rhythms, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.signals.rhythms.push(ObservationField::default());
                (profile.signals.rhythms.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.signals.rhythms[idx])
            } else {
                FieldRoute::Field(&mut profile.signals.rhythms[idx], FieldClass::Signal)
            }
        }
        "signals.framings" => {
            let match_res = find_matching_field(&profile.signals.framings, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                profile.signals.framings.push(ObservationField::default());
                (profile.signals.framings.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut profile.signals.framings[idx])
            } else {
                FieldRoute::Field(&mut profile.signals.framings[idx], FieldClass::Signal)
            }
        }

        "working.mode" => FieldRoute::Field(&mut profile.working.mode, FieldClass::Working),
        "working.pace" => FieldRoute::Field(&mut profile.working.pace, FieldClass::Working),
        "working.feedback" => FieldRoute::Field(&mut profile.working.feedback, FieldClass::Working),
        "working.pattern" => FieldRoute::Field(&mut profile.working.pattern, FieldClass::Working),

        // Catch-all: any unrecognized field path lands in the `extra` bucket.
        other => {
            let list = profile.extra.entry(other.to_string()).or_default();
            let match_res = find_matching_field(list, incoming);
            let (idx, has_proposed) = match_res.unwrap_or_else(|| {
                list.push(ObservationField::default());
                (list.len() - 1, false)
            });
            if has_proposed {
                FieldRoute::DedupField(&mut list[idx])
            } else {
                FieldRoute::Field(&mut list[idx], FieldClass::Extra)
            }
        }
    }
}

// ── Value parsing & conflict detection ───────────────────────────────────────

/// Convert a raw `serde_json::Value` from a bridge packet into an `ObservationValue`.
///
/// Returns `None` for JSON types we don't recognize (arrays, booleans, null).
/// The calling code skips those entries rather than panicking.
fn parse_value(v: &serde_json::Value) -> Option<ObservationValue> {
    match v {
        serde_json::Value::String(s) => Some(ObservationValue::Text(s.clone())),
        serde_json::Value::Number(n) => n.as_f64().map(ObservationValue::Number),
        serde_json::Value::Object(_) => {
            // Try to deserialize as DomainEntry. If the object lacks a "label"
            // key this will fail and we return None, skipping the observation.
            serde_json::from_value(v.clone())
                .ok()
                .map(ObservationValue::Domain)
        }
        _ => None,
    }
}

/// Decide whether an incoming JSON value conflicts with an existing observation value.
///
/// Strings: conflict if they differ (case-insensitive, trimmed).
/// Domain objects: conflict if their labels differ.
/// Mismatched types: no conflict — the observation is simply proposed alongside.
fn values_conflict(existing: &ObservationValue, incoming: &serde_json::Value) -> bool {
    match (existing, incoming) {
        (ObservationValue::Text(a), serde_json::Value::String(b)) => {
            a.trim().to_lowercase() != b.trim().to_lowercase()
        }
        (ObservationValue::Domain(d), serde_json::Value::Object(_)) => {
            // Conflict if the incoming object parses as a DomainEntry with a different label.
            if let Some(serde_json::Value::String(incoming_label)) = incoming.get("label") {
                d.label.trim().to_lowercase() != incoming_label.trim().to_lowercase()
            } else {
                false
            }
        }
        (ObservationValue::Number(a), serde_json::Value::Number(b)) => {
            b.as_f64().is_some_and(|b| (*a - b).abs() > f64::EPSILON)
        }
        _ => false,
    }
}

/// Mirror of `values_conflict` — true when existing and incoming are the same value.
/// Used to identify duplicate proposed slots during deduplication.
fn values_match(existing: &ObservationValue, incoming: &serde_json::Value) -> bool {
    match (existing, incoming) {
        (ObservationValue::Text(a), serde_json::Value::String(b)) => {
            a.trim().to_lowercase() == b.trim().to_lowercase()
        }
        (ObservationValue::Domain(d), serde_json::Value::Object(_)) => {
            if let Some(serde_json::Value::String(label)) = incoming.get("label") {
                d.label.trim().to_lowercase() == label.trim().to_lowercase()
            } else {
                false
            }
        }
        (ObservationValue::Number(a), serde_json::Value::Number(b)) => {
            b.as_f64().is_some_and(|b| (*a - b).abs() <= f64::EPSILON)
        }
        _ => false,
    }
}

/// Scan a list-field slice for an existing LIVE slot whose value matches `incoming`.
///
/// Skips dead slots (all observations Rejected/Archived) so re-ingested
/// observations never share a slot with old rejected shells.
/// Returns `Some((index, has_proposed_match))` if found, `None` otherwise.
fn find_matching_field(
    fields: &[ObservationField],
    incoming: &serde_json::Value,
) -> Option<(usize, bool)> {
    for (i, field) in fields.iter().enumerate() {
        if !field.has_live() {
            continue;
        }
        if field.observations.iter().any(|o| {
            !matches!(
                o.status,
                ObservationStatus::Rejected | ObservationStatus::Archived
            ) && values_match(&o.value, incoming)
        }) {
            let has_proposed = field.observations.iter().any(|o| {
                o.status == ObservationStatus::Proposed && values_match(&o.value, incoming)
            });
            return Some((i, has_proposed));
        }
    }
    None
}

// ── Evidence ingestion ────────────────────────────────────────────────────────

/// Append an Evidence item to the correct RegisterMetric in the profile.
///
/// Evidence is always additive — no delta detection runs on it. The register
/// score is recomputed at read-time from the full evidence pool.
fn ingest_evidence_value(profile: &mut ProfileDocument, value: &serde_json::Value) {
    let serde_json::Value::Object(_) = value else {
        return;
    };
    let Ok(ev) = serde_json::from_value::<Evidence>(value.clone()) else {
        return;
    };
    match ev.metric {
        RegisterMetricName::Formality => profile.comm.formality.evidence.push(ev),
        RegisterMetricName::Directness => profile.comm.directness.evidence.push(ev),
        RegisterMetricName::Hedging => profile.comm.hedging.evidence.push(ev),
        RegisterMetricName::Humor => profile.comm.humor.evidence.push(ev),
        RegisterMetricName::Abstraction => profile.comm.abstraction.evidence.push(ev),
        RegisterMetricName::Affect => profile.comm.affect.evidence.push(ev),
    }
}

fn is_conflict(
    field: &str,
    existing: &ObservationValue,
    incoming: &serde_json::Value,
    hints: Option<&SemanticHints>,
) -> bool {
    if !values_conflict(existing, incoming) {
        return false;
    }
    if let (Some(h), ObservationValue::Text(a), serde_json::Value::String(b)) =
        (hints, existing, incoming)
    {
        if h.are_equivalent(field, a, b) {
            return false;
        }
    }
    true
}

/// Routes `field`/`value` to the right `ObservationField`, applies delta detection,
/// and increments `proposed`/`deltas`. Records ingested `(field, value, session_ref)`
/// tuples in `batch` for downstream reinforcement.
#[allow(clippy::too_many_arguments)]
fn ingest_one_observation(
    profile: &mut ProfileDocument,
    field: &str,
    value: &serde_json::Value,
    src: &BridgeObsSource<'_>,
    hints: Option<&SemanticHints>,
    proposed: &mut usize,
    deltas: &mut usize,
    extra_keys: &mut std::collections::HashSet<String>,
    batch: &mut Vec<IngestBatchEntry>,
) {
    if field == "register.evidence" {
        ingest_evidence_value(profile, value);
        return;
    }

    let Some(obs_value) = parse_value(value) else {
        return;
    };

    let base_conf = src.base_confidence();
    let source = ObservationSource {
        origination: Origination::from(src.origination),
        orientation: src.orientation.to_string(),
        session_ref: src.session_ref.to_string(),
        timestamp: src.timestamp.to_string(),
    };

    let mut new_obs = Observation {
        value: obs_value.clone(),
        source,
        confidence: base_conf,
        weight: 1.0,
        status: ObservationStatus::Proposed,
        revision: 1,
        decay_exempt: false,
    };

    let mut pending_delta: Option<DeltaItem> = None;

    // Track extra bucket keys for reporting.
    let is_extra = !field.starts_with("identity.")
        && !field.starts_with("domains")
        && !field.starts_with("values")
        && !field.starts_with("signals.")
        && !field.starts_with("working.")
        && field != "register.evidence";
    if is_extra {
        extra_keys.insert(field.to_string());
    }

    let fc = field_class_for_path(field);
    let (hardening, max_w) = profile
        .meta
        .calibration
        .as_ref()
        .map(|cal| (cal.hardening_for(fc), cal.max_weight_for(fc)))
        .unwrap_or((1.2, 5.0));

    match route_field(profile, field, value) {
        FieldRoute::RegisterEvidence => return,
        FieldRoute::DedupField(f) => {
            f.proposal_count = f.proposal_count.saturating_add(1);
            // Refresh weight & timestamp on matching proposed observation when
            // re-proposed from another session.
            for o in f.observations.iter_mut() {
                if o.status == ObservationStatus::Proposed
                    && values_match(&o.value, value)
                    && o.source.session_ref != src.session_ref
                {
                    o.weight = (o.weight * hardening).min(max_w);
                    o.revision = o.revision.saturating_add(1);
                    if !src.timestamp.is_empty() {
                        o.source.timestamp = src.timestamp.to_string();
                    }
                    o.confidence = o.confidence.max(base_conf);
                }
            }
            batch.push((field.to_string(), obs_value, src.session_ref.to_string()));
            *proposed += 1;
        }
        FieldRoute::Field(f, _fc) => {
            // Same-session re-assertion of an existing value is a duplicate
            // (a packet ingested twice, e.g. adap-cli).
            let dup_idx = f.observations.iter().position(|o| {
                o.source.session_ref == src.session_ref && values_match(&o.value, value)
            });
            if let Some(idx) = dup_idx {
                let existing = &mut f.observations[idx];
                // Never bump weight on rejected/archived tombstones.
                if !matches!(
                    existing.status,
                    ObservationStatus::Rejected | ObservationStatus::Archived
                ) {
                    existing.weight = (existing.weight + 1.0).min(max_w);
                    existing.revision = existing.revision.saturating_add(1);
                }
                return;
            }

            let conflict_idx = f.observations.iter().position(|o| {
                o.status == ObservationStatus::Confirmed
                    && is_conflict(field, &o.value, value, hints)
            });
            if let Some(idx) = conflict_idx {
                // Park the newcomer as a delta. The existing CONFIRMED
                // observation stays confirmed — the delta entry holds the
                // dispute and resolution decides which side survives. (Before
                // 2026-08-07 this downgraded the confirmed side to Delta,
                // which hid it from confirmed counts until resolved.)
                new_obs.status = ObservationStatus::Delta;
                pending_delta = Some(DeltaItem {
                    id: Uuid::new_v4().to_string(),
                    field: field.to_string(),
                    a: f.observations[idx].clone(),
                    b: new_obs.clone(),
                    created_at: crate::models::profile::ProfileMeta::now_utc(),
                    resolved: false,
                });
                f.observations.push(new_obs);
                *deltas += 1;
            } else {
                f.observations.push(new_obs);
                batch.push((field.to_string(), obs_value, src.session_ref.to_string()));
                *proposed += 1;
            }
        }
    }

    if let Some(delta) = pending_delta {
        profile.delta_queue.push(delta);
    }
}

/// Validate that a `BridgePacket` carries a parseable RFC 3339 or RFC 2822 timestamp.
pub fn validate_bridge_timestamp(packet: &BridgePacket) -> Result<(), String> {
    let ts = packet.effective_timestamp();
    if chrono::DateTime::parse_from_rfc3339(ts).is_err()
        && chrono::DateTime::parse_from_rfc2822(ts).is_err()
    {
        return Err(format!("invalid bridge packet: invalid timestamp '{ts}'"));
    }
    Ok(())
}

/// Batch entry recorded for each observation ingested from a bridge packet:
/// `(field_path, value, session_ref)`.
pub type IngestBatchEntry = (String, ObservationValue, String);

/// Return payload from `ingest_bridge_packet_with_batch`.
pub type IngestBatchResult = (usize, usize, Vec<String>, Vec<IngestBatchEntry>);

/// Ingest a `BridgePacket` into the profile, returning `(proposed, deltas, extra_keys, batch)`.
pub fn ingest_bridge_packet_with_batch(
    profile: &mut ProfileDocument,
    packet: &BridgePacket,
    filename: &str,
) -> IngestBatchResult {
    ingest_bridge_packet_with_batch_hints(profile, packet, filename, None)
}

fn ingest_bridge_packet_with_batch_hints(
    profile: &mut ProfileDocument,
    packet: &BridgePacket,
    filename: &str,
    hints: Option<&SemanticHints>,
) -> IngestBatchResult {
    let mut proposed = 0usize;
    let mut deltas = 0usize;
    let mut extra_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut batch: Vec<IngestBatchEntry> = Vec::new();
    let merged_hints = match (packet.semantic_hints.as_ref(), hints) {
        (Some(p), Some(h)) => {
            let mut m = p.clone();
            m.merge(h);
            Some(m)
        }
        (Some(p), None) => Some(p.clone()),
        (None, Some(h)) => Some(h.clone()),
        (None, None) => None,
    };

    // ── v0.1: flat observations array ─────────────────────────────────────────
    for bo in &packet.observations {
        let src = BridgeObsSource::from_v1(bo, packet);
        ingest_one_observation(
            profile,
            &bo.field,
            &bo.value,
            &src,
            merged_hints.as_ref(),
            &mut proposed,
            &mut deltas,
            &mut extra_keys,
            &mut batch,
        );
    }

    // ── v0.2: field-keyed observations_proposed map ───────────────────────────
    // Collect keys first to avoid borrowing `packet.observations_proposed` while
    // the ingestion function mutably borrows `profile`.
    let field_keys: Vec<String> = packet.observations_proposed.keys().cloned().collect();
    for field_key in &field_keys {
        for obs_v2 in &packet.observations_proposed[field_key] {
            let src = BridgeObsSource::from_v2(obs_v2);
            ingest_one_observation(
                profile,
                field_key,
                &obs_v2.value,
                &src,
                merged_hints.as_ref(),
                &mut proposed,
                &mut deltas,
                &mut extra_keys,
                &mut batch,
            );
        }
    }

    // ── Auto-confirm from deltas_flagged.confirm ──────────────────────────────
    if let Some(flags) = &packet.deltas_flagged {
        for prefix in &flags.confirm {
            confirm_all_proposed(profile, prefix);
        }
    }

    // ── Dyadic notes → decay-exempt annotation ────────────────────────────────
    if let Some(dyadic) = &packet.dyadic_notes {
        let note = format!(
            "[dyadic:{pairing}] {finding}{risk}",
            pairing = dyadic.pairing,
            finding = dyadic.complementarity_finding,
            risk = dyadic
                .risk_flag
                .as_deref()
                .map(|r| format!(" | risk: {r}"))
                .unwrap_or_default(),
        );
        profile
            .annotations
            .push(crate::models::profile::Annotation {
                id: Uuid::new_v4().to_string(),
                field: "annotations".to_string(),
                note,
                author: packet.effective_orientation().to_string(),
                created_at: packet.effective_timestamp().to_string(),
                pinned: false,
            });
    }

    // ── Audit log ─────────────────────────────────────────────────────────────
    let (flagged_revisions, flagged_deprecations) = packet
        .deltas_flagged
        .as_ref()
        .map(|f| (f.revise.clone(), f.deprecate.clone()))
        .unwrap_or_default();
    profile.bridge_log.processed.push(BridgeLogEntry {
        filename: filename.to_string(),
        ingested_at: crate::models::profile::ProfileMeta::now_utc(),
        observations_proposed: proposed as u32,
        deltas_flagged: deltas as u32,
        flagged_revisions,
        flagged_deprecations,
    });
    profile
        .bridge_log
        .pending_filenames
        .retain(|f| f != filename);

    let mut extra_vec: Vec<String> = extra_keys.into_iter().collect();
    extra_vec.sort();

    (proposed, deltas, extra_vec, batch)
}

// ── Main ingestion function ───────────────────────────────────────────────────

/// Ingest a `BridgePacket` into the profile.
///
/// Handles both the v0.1 flat `observations` array and the v0.2 field-keyed
/// `observations_proposed` map. After proposing observations, any prefixes
/// listed in `deltas_flagged.confirm` are auto-confirmed (same as calling
/// `confirm_all_proposed` on each). If the packet carries `dyadic_notes`,
/// they are stored as a decay-exempt annotation on the profile.
///
/// Returns `(observations_proposed, deltas_flagged, extra_keys)`.
/// `extra_keys` lists which catch-all bucket keys were touched — these are
/// field paths that have no dedicated slot in the profile (e.g. "moment",
/// "relational", "pattern"). Callers should surface this so producers learn
/// what vocabulary the engine doesn't yet speak natively.
pub fn ingest_bridge_packet(
    profile: &mut ProfileDocument,
    packet: &BridgePacket,
    filename: &str,
) -> (usize, usize, Vec<String>) {
    let (proposed, deltas, extra_vec, _batch) =
        ingest_bridge_packet_with_batch(profile, packet, filename);
    (proposed, deltas, extra_vec)
}

/// Full ingestion + weight/calibration update pipeline.
///
/// 1. Ingests packet observations
/// 2. Runs batch passive reinforcement (bumps weight on matching confirmed observations)
/// 3. Runs idempotent corroboration across independent orientations
/// 4. Refreshes calibration if present and recomputes `overall_confidence`
///
/// Returns `(proposed_count, delta_count, extra_keys, reinforcement_result)`.
pub fn ingest_and_update(
    profile: &mut ProfileDocument,
    packet: &BridgePacket,
    filename: &str,
    hints: Option<&SemanticHints>,
) -> (usize, usize, Vec<String>, ReinforcementResult) {
    let merged_hints = match (packet.semantic_hints.as_ref(), hints) {
        (Some(p), Some(h)) => {
            let mut m = p.clone();
            m.merge(h);
            Some(m)
        }
        (Some(p), None) => Some(p.clone()),
        (None, Some(h)) => Some(h.clone()),
        (None, None) => None,
    };
    let (proposed, deltas, extra_keys, batch) =
        ingest_bridge_packet_with_batch_hints(profile, packet, filename, merged_hints.as_ref());
    let r = reinforce_from_batch(profile, &batch, None, merged_hints.as_ref());
    run_corroboration(profile);
    refresh_calibration(profile);
    profile.recompute_overall_confidence();
    (proposed, deltas, extra_keys, r)
}

/// Legacy wrapper for `ingest_and_update`.
pub fn ingest_and_reinforce(
    profile: &mut ProfileDocument,
    packet: &BridgePacket,
    filename: &str,
) -> (usize, usize, ReinforcementResult) {
    let (proposed, deltas, _extra_keys, r) = ingest_and_update(profile, packet, filename, None);
    (proposed, deltas, r)
}

// ── Corroboration ─────────────────────────────────────────────────────────────

/// Apply the corroboration confidence bonus across all confirmed observations.
///
/// If ≥2 independent orientations have confirmed the same value in the same field,
/// each confirming observation is ensured at least `base_confidence + 0.08`
/// (capped at 1.0). Idempotent across repeated calls and preserves `obs.weight`.
///
/// Returns the number of observations that received the bonus on this pass.
pub fn run_corroboration(profile: &mut ProfileDocument) -> usize {
    let mut boosted = 0;

    corroborate_field(&mut profile.identity.reasoning.style, &mut boosted);
    corroborate_field(&mut profile.identity.reasoning.pattern, &mut boosted);
    corroborate_field(&mut profile.identity.reasoning.intake, &mut boosted);
    corroborate_field(&mut profile.identity.reasoning.stance, &mut boosted);

    for f in &mut profile.identity.core {
        corroborate_field(f, &mut boosted);
    }
    for f in &mut profile.domains {
        corroborate_field(f, &mut boosted);
    }
    for f in &mut profile.values {
        corroborate_field(f, &mut boosted);
    }
    for f in &mut profile.signals.phrases {
        corroborate_field(f, &mut boosted);
    }
    for f in &mut profile.signals.avoidances {
        corroborate_field(f, &mut boosted);
    }
    for f in &mut profile.signals.rhythms {
        corroborate_field(f, &mut boosted);
    }
    for f in &mut profile.signals.framings {
        corroborate_field(f, &mut boosted);
    }
    corroborate_field(&mut profile.working.mode, &mut boosted);
    corroborate_field(&mut profile.working.pace, &mut boosted);
    corroborate_field(&mut profile.working.feedback, &mut boosted);
    corroborate_field(&mut profile.working.pattern, &mut boosted);

    for fields in profile.extra.values_mut() {
        for f in fields {
            corroborate_field(f, &mut boosted);
        }
    }

    boosted
}

/// Apply the corroboration bonus to a single `ObservationField`.
///
/// Groups confirmed observations by a canonical value key. If a group has
/// observations from ≥2 different orientations, each observation's confidence
/// is raised to at least `base_confidence + CORROBORATION_BONUS` (capped at 1.0),
/// without overwriting `weight` or re-applying the bonus on subsequent runs.
fn corroborate_field(field: &mut ObservationField, boosted: &mut usize) {
    let confirmed_indices: Vec<usize> = field
        .observations
        .iter()
        .enumerate()
        .filter(|(_, o)| o.status == ObservationStatus::Confirmed)
        .map(|(i, _)| i)
        .collect();

    if confirmed_indices.len() < 2 {
        return;
    }

    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for &i in &confirmed_indices {
        let key = value_key(&field.observations[i].value);
        groups.entry(key).or_default().push(i);
    }

    for group_indices in groups.values() {
        if group_indices.len() < 2 {
            continue;
        }
        let orientation_count = group_indices
            .iter()
            .map(|&i| field.observations[i].source.orientation.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len();

        if orientation_count >= 2 {
            for &i in group_indices {
                let obs = &mut field.observations[i];
                let base = get_base_confidence(obs.source.origination, &obs.source.orientation);
                let target = (base + CORROBORATION_BONUS).min(1.0);
                if obs.confidence + 1e-9 < target {
                    obs.confidence = target;
                    *boosted += 1;
                }
            }
        }
    }
}

/// Canonical string key used for grouping observations with the same value.
fn value_key(v: &ObservationValue) -> String {
    match v {
        ObservationValue::Text(s) => s.trim().to_lowercase(),
        ObservationValue::Domain(d) => d.label.trim().to_lowercase(),
        ObservationValue::Number(n) => n.to_string(),
    }
}

/// Apply proposal-count hardening when a proposed observation is confirmed.
fn apply_confirmation_weight(
    obs: &mut Observation,
    proposal_count: u32,
    path: &str,
    cal: Option<&CalibrationSeed>,
) {
    let fc = field_class_for_path(path);
    let (hardening, max_w) = cal
        .map(|c| (c.hardening_for(fc), c.max_weight_for(fc)))
        .unwrap_or((1.2, 5.0));
    if proposal_count > 1 {
        let extra = (proposal_count - 1).min(16) as i32;
        let target = (obs.weight * hardening.powi(extra)).min(max_w);
        if target > obs.weight {
            obs.weight = target;
        }
    }
    obs.revision = obs.revision.saturating_add(1);
}

/// Collect all `(path, &ObservationField)` pairs in the profile in canonical order.
fn all_field_paths(profile: &ProfileDocument) -> Vec<String> {
    let mut v = Vec::new();
    for i in 0..profile.identity.core.len() {
        v.push(format!("identity.core.{i}"));
    }
    v.push("identity.reasoning.style".into());
    v.push("identity.reasoning.pattern".into());
    v.push("identity.reasoning.intake".into());
    v.push("identity.reasoning.stance".into());
    for i in 0..profile.domains.len() {
        v.push(format!("domains.{i}"));
    }
    for i in 0..profile.values.len() {
        v.push(format!("values.{i}"));
    }
    for i in 0..profile.signals.phrases.len() {
        v.push(format!("signals.phrases.{i}"));
    }
    for i in 0..profile.signals.avoidances.len() {
        v.push(format!("signals.avoidances.{i}"));
    }
    for i in 0..profile.signals.rhythms.len() {
        v.push(format!("signals.rhythms.{i}"));
    }
    for i in 0..profile.signals.framings.len() {
        v.push(format!("signals.framings.{i}"));
    }
    v.push("working.mode".into());
    v.push("working.pace".into());
    v.push("working.feedback".into());
    v.push("working.pattern".into());
    for (key, fields) in &profile.extra {
        for i in 0..fields.len() {
            v.push(format!("extra.{key}.{i}"));
        }
    }
    v
}

/// Action for `curate_proposed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurateAction {
    Confirm,
    Reject,
}

/// Filter criteria for agent-scoped queue curation (`curate_proposed`).
#[derive(Debug, Default, Clone)]
pub struct CurateFilter<'a> {
    pub path_prefix: &'a str,
    pub orientation: Option<&'a str>,
    pub session_ref: Option<&'a str>,
    pub min_confidence: Option<f64>,
}

/// Result of a batch queue curation pass.
#[derive(Debug, Clone, Default)]
pub struct CurateResult {
    pub observations_updated: usize,
    pub fields: Vec<String>,
}

/// Confirm or reject matching `Proposed` observations under optional provenance
/// and confidence filters. Updates weights, corroboration, calibration, and
/// `overall_confidence` when confirming.
pub fn curate_proposed(
    profile: &mut ProfileDocument,
    filter: &CurateFilter<'_>,
    action: CurateAction,
) -> CurateResult {
    let paths = all_field_paths(profile);
    let cal_opt = profile.meta.calibration.clone();
    let mut result = CurateResult::default();
    let orient_filter = filter.orientation.map(|s| s.trim().to_lowercase());

    for path in paths {
        if !path.starts_with(filter.path_prefix) {
            continue;
        }
        let Some(field) = resolve_field_mut(profile, &path) else {
            continue;
        };
        let proposal_count = field.proposal_count;
        let mut field_touched = false;

        for obs in field.observations.iter_mut() {
            if obs.status != ObservationStatus::Proposed {
                continue;
            }
            if let Some(ref o_filter) = orient_filter {
                if !obs.source.orientation.to_lowercase().contains(o_filter) {
                    continue;
                }
            }
            if let Some(sess) = filter.session_ref {
                if obs.source.session_ref != sess {
                    continue;
                }
            }
            if let Some(min_c) = filter.min_confidence {
                if obs.confidence < min_c {
                    continue;
                }
            }
            match action {
                CurateAction::Confirm => {
                    obs.status = ObservationStatus::Confirmed;
                    apply_confirmation_weight(obs, proposal_count, &path, cal_opt.as_ref());
                }
                CurateAction::Reject => {
                    obs.status = ObservationStatus::Rejected;
                    obs.revision = obs.revision.saturating_add(1);
                }
            }
            result.observations_updated += 1;
            field_touched = true;
        }

        if field_touched {
            result.fields.push(path);
        }
    }

    if result.observations_updated > 0 {
        if action == CurateAction::Confirm {
            run_corroboration(profile);
        }
        refresh_calibration(profile);
        profile.recompute_overall_confidence();
    }

    result
}

/// Flip a single `Proposed` observation to `Confirmed` or `Rejected`.
///
/// When `index` is `None`, automatically selects the first `Proposed` observation
/// in the field (avoiding stale `Rejected` shells at index 0).
/// Returns `(resolved_index, display_value)`.
pub fn flip_one_observation(
    profile: &mut ProfileDocument,
    path: &str,
    index: Option<usize>,
    target_status: ObservationStatus,
) -> Result<(usize, String), String> {
    if !matches!(
        target_status,
        ObservationStatus::Confirmed | ObservationStatus::Rejected
    ) {
        return Err("target_status must be Confirmed or Rejected".to_string());
    }

    let cal_opt = profile.meta.calibration.clone();
    let (resolved_idx, display_val) = {
        let field = resolve_field_mut(profile, path)
            .ok_or_else(|| format!("unknown field path '{path}'"))?;
        let len = field.observations.len();
        let idx = match index {
            Some(i) => i,
            None => field
                .observations
                .iter()
                .position(|o| o.status == ObservationStatus::Proposed)
                .ok_or_else(|| format!("no Proposed observation in '{path}'"))?,
        };
        let proposal_count = field.proposal_count;
        let obs = field
            .observations
            .get_mut(idx)
            .ok_or_else(|| format!("index {idx} out of range (field has {len} observations)"))?;
        if obs.status != ObservationStatus::Proposed {
            return Err(format!("observation is {:?}, not Proposed", obs.status));
        }
        obs.status = target_status;
        if target_status == ObservationStatus::Confirmed {
            apply_confirmation_weight(obs, proposal_count, path, cal_opt.as_ref());
        } else {
            obs.revision = obs.revision.saturating_add(1);
        }
        (idx, format!("{:?}", obs.value))
    };

    if target_status == ObservationStatus::Confirmed {
        run_corroboration(profile);
    }
    refresh_calibration(profile);
    profile.recompute_overall_confidence();

    Ok((resolved_idx, display_val))
}

/// Resolve an open `DeltaItem` by choosing `"a"` or `"b"`.
///
/// Matches observations in the target field by provenance (value + session_ref)
/// rather than `status == Delta`, because the incumbent confirmed side remains
/// `Confirmed` while only the newcomer enters `Delta`.
pub fn resolve_delta_conflict(
    profile: &mut ProfileDocument,
    delta_id: &str,
    keep: &str,
) -> Result<String, String> {
    if keep != "a" && keep != "b" {
        return Err("keep must be \"a\" or \"b\"".to_string());
    }

    let (field_path, keep_obs, reject_obs) = {
        let d = profile
            .delta_queue
            .iter()
            .find(|d| d.id == delta_id && !d.resolved)
            .ok_or_else(|| format!("delta '{delta_id}' not found or already resolved"))?;
        if keep == "a" {
            (d.field.clone(), d.a.clone(), d.b.clone())
        } else {
            (d.field.clone(), d.b.clone(), d.a.clone())
        }
    };

    if let Some(d) = profile.delta_queue.iter_mut().find(|d| d.id == delta_id) {
        d.resolved = true;
    }

    if let Some(field) = resolve_field_mut(profile, &field_path) {
        for obs in field.observations.iter_mut() {
            if obs.value == keep_obs.value && obs.source.session_ref == keep_obs.source.session_ref
            {
                obs.status = ObservationStatus::Confirmed;
                obs.revision = obs.revision.saturating_add(1);
            } else if obs.value == reject_obs.value
                && obs.source.session_ref == reject_obs.source.session_ref
            {
                obs.status = ObservationStatus::Rejected;
                obs.revision = obs.revision.saturating_add(1);
            }
        }
    }

    run_corroboration(profile);
    refresh_calibration(profile);
    profile.recompute_overall_confidence();
    Ok(field_path)
}

/// Process an open `ReviewItem`: `"solidify"` (alias `"keep"`) marks the
/// observation decay-exempt and confirmed; `"discard"` archives it.
pub fn process_review_item(
    profile: &mut ProfileDocument,
    review_id: &str,
    action: &str,
) -> Result<(String, usize, Option<ObservationValue>), String> {
    let normalized = match action {
        "solidify" | "keep" => "solidify",
        "discard" => "discard",
        _ => return Err("action must be \"solidify\" or \"discard\"".to_string()),
    };

    let (field_path, obs_idx) = {
        let r = profile
            .review_queue
            .iter()
            .find(|r| r.id == review_id && !r.resolved)
            .ok_or_else(|| format!("review item '{review_id}' not found or already resolved"))?;
        (r.field.clone(), r.observation_index)
    };

    if let Some(r) = profile.review_queue.iter_mut().find(|r| r.id == review_id) {
        r.resolved = true;
    }

    let mut val = None;
    if let Some(field) = resolve_field_mut(profile, &field_path) {
        if let Some(obs) = field.observations.get_mut(obs_idx) {
            if normalized == "solidify" {
                obs.decay_exempt = true;
                obs.weight = obs.weight.max(1.0);
                obs.status = ObservationStatus::Confirmed;
            } else {
                obs.status = ObservationStatus::Archived;
            }
            obs.revision = obs.revision.saturating_add(1);
            val = Some(obs.value.clone());
        }
    }

    refresh_calibration(profile);
    profile.recompute_overall_confidence();
    Ok((field_path, obs_idx, val))
}

/// Clear queues or unconfirmed observations (`"deltas"`, `"reviews"`, `"proposed"`, `"all"`).
///
/// Clearing `"deltas"` also rejects any orphaned `Delta` observations on fields so
/// fields don't stay blocked. Returns total items cleared.
pub fn clear_queues(profile: &mut ProfileDocument, target: &str) -> Result<usize, String> {
    if !matches!(target, "deltas" | "reviews" | "proposed" | "all") {
        return Err("target must be \"deltas\", \"reviews\", \"proposed\", or \"all\"".to_string());
    }

    let mut cleared_count = 0usize;
    if target == "deltas" || target == "all" {
        cleared_count += profile.delta_queue.len();
        profile.delta_queue.clear();
        for path in all_field_paths(profile) {
            if let Some(field) = resolve_field_mut(profile, &path) {
                for obs in &mut field.observations {
                    if obs.status == ObservationStatus::Delta {
                        obs.status = ObservationStatus::Rejected;
                    }
                }
            }
        }
    }
    if target == "reviews" || target == "all" {
        cleared_count += profile.review_queue.len();
        profile.review_queue.clear();
    }
    if target == "proposed" || target == "all" {
        let res = curate_proposed(profile, &CurateFilter::default(), CurateAction::Reject);
        cleared_count += res.observations_updated;
    }
    if cleared_count > 0 {
        profile.recompute_overall_confidence();
    }
    Ok(cleared_count)
}

/// Flip every `Proposed` observation to `Confirmed` in all fields whose path
/// starts with `prefix`. Returns the paths that were actually modified.
pub fn confirm_all_proposed(profile: &mut ProfileDocument, prefix: &str) -> Vec<String> {
    curate_proposed(
        profile,
        &CurateFilter {
            path_prefix: prefix,
            ..Default::default()
        },
        CurateAction::Confirm,
    )
    .fields
}

/// Flip every `Proposed` observation to `Rejected` in all fields whose path
/// starts with `prefix`. Returns the paths that were actually modified.
pub fn reject_all_proposed(profile: &mut ProfileDocument, prefix: &str) -> Vec<String> {
    curate_proposed(
        profile,
        &CurateFilter {
            path_prefix: prefix,
            ..Default::default()
        },
        CurateAction::Reject,
    )
    .fields
}

/// Resolve a public field path to its mutable observation field.
///
/// Extra-bucket keys are raw producer field paths and may themselves contain
/// dots or hyphens. Their status path is `extra.<key>.<field-slot>`, so parse
/// the numeric slot from the right rather than splitting the key on dots.
pub fn resolve_field_mut<'a>(
    profile: &'a mut ProfileDocument,
    path: &str,
) -> Option<&'a mut ObservationField> {
    if let Some(extra_path) = path.strip_prefix("extra.") {
        let (key, field_slot) = extra_path.rsplit_once('.')?;
        return profile
            .extra
            .get_mut(key)?
            .get_mut(field_slot.parse::<usize>().ok()?);
    }

    let parts: Vec<&str> = path.splitn(3, '.').collect();
    match parts.as_slice() {
        ["identity", "core", rest] => profile.identity.core.get_mut(rest.parse::<usize>().ok()?),
        ["identity", "reasoning", name] => match *name {
            "style" => Some(&mut profile.identity.reasoning.style),
            "pattern" => Some(&mut profile.identity.reasoning.pattern),
            "intake" => Some(&mut profile.identity.reasoning.intake),
            "stance" => Some(&mut profile.identity.reasoning.stance),
            _ => None,
        },
        ["domains", idx] => profile.domains.get_mut(idx.parse::<usize>().ok()?),
        ["values", idx] => profile.values.get_mut(idx.parse::<usize>().ok()?),
        ["signals", cat, idx] => {
            let i: usize = idx.parse().ok()?;
            match *cat {
                "phrases" => profile.signals.phrases.get_mut(i),
                "avoidances" => profile.signals.avoidances.get_mut(i),
                "rhythms" => profile.signals.rhythms.get_mut(i),
                "framings" => profile.signals.framings.get_mut(i),
                _ => None,
            }
        }
        ["working", name] => match *name {
            "mode" => Some(&mut profile.working.mode),
            "pace" => Some(&mut profile.working.pace),
            "feedback" => Some(&mut profile.working.feedback),
            "pattern" => Some(&mut profile.working.pattern),
            _ => None,
        },
        _ => None,
    }
}

// ── Decay pass ────────────────────────────────────────────────────────────────

/// Walk all confirmed observations and flag those whose effective confidence has
/// decayed below `threshold` into the profile's `review_queue`.
///
/// Already-queued unresolved items are not duplicated. Returns the number of
/// newly created `ReviewItem`s.
///
/// Typical threshold: `0.30`. Identity fields decay slowly (λ=0.0005), so they
/// take years to reach 0.30. Signal fields (λ=0.0200) can reach it in weeks.
pub fn run_decay_pass(profile: &mut ProfileDocument, threshold: f64) -> usize {
    use chrono::Utc;
    let now = Utc::now();
    // Extract calibration ref before the immutable borrow block.
    let cal = profile.meta.calibration.as_ref();

    // ── Immutable scan ────────────────────────────────────────────────────────
    // Collect (path, obs_index, effective_conf) for all confirmed observations
    // that have decayed below threshold. All borrows on profile are released when
    // this block exits.
    let candidates: Vec<(String, usize, f64)> = {
        let mut v: Vec<(String, usize, f64)> = Vec::new();

        let scan = |v: &mut Vec<_>, path: &str, field: &ObservationField, fc: FieldClass| {
            // Use per-domain threshold from calibration if available
            let dom_threshold = cal.map(|c| c.review_threshold_for(fc)).unwrap_or(threshold);
            for (idx, obs) in field.observations.iter().enumerate() {
                if obs.status != ObservationStatus::Confirmed || obs.decay_exempt {
                    continue;
                }
                let c = obs.effective_confidence(fc, cal, Some(now));
                if c < dom_threshold {
                    v.push((path.to_string(), idx, c));
                }
            }
        };

        // Identity
        for (i, f) in profile.identity.core.iter().enumerate() {
            scan(
                &mut v,
                &format!("identity.core.{i}"),
                f,
                FieldClass::Identity,
            );
        }
        scan(
            &mut v,
            "identity.reasoning.style",
            &profile.identity.reasoning.style,
            FieldClass::Identity,
        );
        scan(
            &mut v,
            "identity.reasoning.pattern",
            &profile.identity.reasoning.pattern,
            FieldClass::Identity,
        );
        scan(
            &mut v,
            "identity.reasoning.intake",
            &profile.identity.reasoning.intake,
            FieldClass::Identity,
        );
        scan(
            &mut v,
            "identity.reasoning.stance",
            &profile.identity.reasoning.stance,
            FieldClass::Identity,
        );
        // Domains / Values
        for (i, f) in profile.domains.iter().enumerate() {
            scan(&mut v, &format!("domains.{i}"), f, FieldClass::Domain);
        }
        for (i, f) in profile.values.iter().enumerate() {
            scan(&mut v, &format!("values.{i}"), f, FieldClass::Value);
        }
        // Signals
        for (i, f) in profile.signals.phrases.iter().enumerate() {
            scan(
                &mut v,
                &format!("signals.phrases.{i}"),
                f,
                FieldClass::Signal,
            );
        }
        for (i, f) in profile.signals.avoidances.iter().enumerate() {
            scan(
                &mut v,
                &format!("signals.avoidances.{i}"),
                f,
                FieldClass::Signal,
            );
        }
        for (i, f) in profile.signals.rhythms.iter().enumerate() {
            scan(
                &mut v,
                &format!("signals.rhythms.{i}"),
                f,
                FieldClass::Signal,
            );
        }
        for (i, f) in profile.signals.framings.iter().enumerate() {
            scan(
                &mut v,
                &format!("signals.framings.{i}"),
                f,
                FieldClass::Signal,
            );
        }
        // Working
        scan(
            &mut v,
            "working.mode",
            &profile.working.mode,
            FieldClass::Working,
        );
        scan(
            &mut v,
            "working.pace",
            &profile.working.pace,
            FieldClass::Working,
        );
        scan(
            &mut v,
            "working.feedback",
            &profile.working.feedback,
            FieldClass::Working,
        );
        scan(
            &mut v,
            "working.pattern",
            &profile.working.pattern,
            FieldClass::Working,
        );
        // Extra
        for (key, fields) in &profile.extra {
            for (i, f) in fields.iter().enumerate() {
                scan(&mut v, &format!("extra.{key}.{i}"), f, FieldClass::Extra);
            }
        }

        v
    };
    // All &ObservationField borrows released here. ─────────────────────────────

    // Remove candidates already in the review queue as unresolved.
    let to_flag: Vec<_> = candidates
        .into_iter()
        .filter(|(path, idx, _)| {
            !profile
                .review_queue
                .iter()
                .any(|r| !r.resolved && r.field == *path && r.observation_index == *idx)
        })
        .collect();

    // Respect cleanup_policy.mode == "background" for fast-moving classes
    // (Signal / Extra / Working / Domain); Identity/Value always prompt.
    let bg_mode = profile.meta.cleanup_policy.mode == "background";
    let mut count = 0usize;
    for (path, obs_idx, eff_conf) in to_flag {
        let fc = field_class_for_path(&path);
        if bg_mode && !matches!(fc, FieldClass::Identity | FieldClass::Value) {
            if let Some(field) = resolve_field_mut(profile, &path) {
                if let Some(obs) = field.observations.get_mut(obs_idx) {
                    obs.status = ObservationStatus::Archived;
                    obs.revision = obs.revision.saturating_add(1);
                    count += 1;
                }
            }
        } else {
            profile.review_queue.push(ReviewItem {
                id: Uuid::new_v4().to_string(),
                field: path,
                observation_index: obs_idx,
                effective_confidence: eff_conf,
                flagged_at: ProfileMeta::now_utc(),
                resolved: false,
            });
            count += 1;
        }
    }
    profile.recompute_overall_confidence();
    count
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::profile::ProfileDocument;
    use serde_json::json;

    /// Helper: build a minimal v0.1 bridge packet with a single text observation.
    fn single_obs_packet(field: &str, value: serde_json::Value) -> BridgePacket {
        BridgePacket {
            bridge_format_version: "0.1".to_string(),
            orientation: "local:gemma3:4b".to_string(),
            session_ref: "test-session-abc".to_string(),
            timestamp: "2026-04-07T06:00:00+00:00".to_string(),
            observations: vec![BridgeObservation {
                field: field.to_string(),
                value,
                origination: BridgeOrigination::Passive,
                raw: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn ingest_text_to_identity_core() {
        let mut profile = ProfileDocument::new("test");
        let packet = single_obs_packet("identity.core", json!("curious"));

        let (proposed, deltas, _extra) =
            ingest_bridge_packet(&mut profile, &packet, "test.bridge.json");

        assert_eq!(proposed, 1);
        assert_eq!(deltas, 0);
        assert_eq!(profile.identity.core.len(), 1);

        let obs = &profile.identity.core[0].observations[0];
        assert_eq!(obs.status, ObservationStatus::Proposed);
        // Local passive × "local:..." prefix → 0.61
        assert!((obs.confidence - 0.61).abs() < f64::EPSILON);
    }

    #[test]
    fn ingest_to_working_field() {
        let mut profile = ProfileDocument::new("test");
        let packet = single_obs_packet("working.mode", json!("sketch-first"));

        let (proposed, _deltas, _extra) = ingest_bridge_packet(&mut profile, &packet, "");
        assert_eq!(proposed, 1);

        let obs = &profile.working.mode.observations[0];
        assert_eq!(obs.status, ObservationStatus::Proposed);
    }

    #[test]
    fn delta_detected_on_conflict() {
        let mut profile = ProfileDocument::new("test");

        let p1 = single_obs_packet("working.mode", json!("sketch-first"));
        ingest_bridge_packet(&mut profile, &p1, "p1.bridge.json");
        profile.working.mode.observations[0].status = ObservationStatus::Confirmed;

        let p2 = single_obs_packet("working.mode", json!("spec-first"));
        let (proposed, deltas, _extra) = ingest_bridge_packet(&mut profile, &p2, "p2.bridge.json");

        assert_eq!(proposed, 0);
        assert_eq!(deltas, 1);
        assert_eq!(profile.delta_queue.len(), 1);

        // The confirmed side stays confirmed; only the newcomer is parked as delta.
        let obs = &profile.working.mode.observations;
        assert_eq!(obs.len(), 2);
        assert_eq!(obs[0].status, ObservationStatus::Confirmed);
        assert_eq!(obs[1].status, ObservationStatus::Delta);
    }

    #[test]
    fn same_session_reassertion_is_merged_not_appended() {
        let mut profile = ProfileDocument::new("test");
        let p1 = single_obs_packet("working.mode", json!("sketch-first"));

        let (proposed, _deltas, _extra) = ingest_bridge_packet(&mut profile, &p1, "p1.bridge.json");
        assert_eq!(proposed, 1);

        // Same packet (same session, same value) re-asserted — no twin appended.
        let (proposed2, _deltas2, _extra2) =
            ingest_bridge_packet(&mut profile, &p1, "p1.bridge.json");
        assert_eq!(proposed2, 0);
        assert_eq!(profile.working.mode.observations.len(), 1);

        // Hardening: the re-assertion bumped weight.
        assert_eq!(profile.working.mode.observations[0].weight, 2.0);
    }

    #[test]
    fn reassert_confirmed_twin_does_not_form_duplicate_pair() {
        let mut profile = ProfileDocument::new("test");
        let p1 = single_obs_packet("working.mode", json!("sketch-first"));
        ingest_bridge_packet(&mut profile, &p1, "p1.bridge.json");
        profile.working.mode.observations[0].status = ObservationStatus::Confirmed;

        // Re-assert the same value from the same session — must not add a
        // proposed twin next to the confirmed observation.
        let (proposed, _deltas, _extra) = ingest_bridge_packet(&mut profile, &p1, "p1.bridge.json");
        assert_eq!(proposed, 0);
        let obs = &profile.working.mode.observations;
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].status, ObservationStatus::Confirmed);
    }

    #[test]
    fn unknown_path_lands_in_extra() {
        let mut profile = ProfileDocument::new("test");
        let packet = single_obs_packet("moment", json!("quiet surprise at being understood"));

        let (proposed, deltas, extra_keys) = ingest_bridge_packet(&mut profile, &packet, "");

        assert_eq!(proposed, 1);
        assert_eq!(deltas, 0);
        assert_eq!(extra_keys, vec!["moment"]);
        assert!(profile.extra.contains_key("moment"));
        assert_eq!(profile.extra["moment"].len(), 1);

        let obs = &profile.extra["moment"][0].observations[0];
        assert_eq!(obs.status, ObservationStatus::Proposed);
    }

    #[test]
    fn extra_bucket_dedup() {
        let mut profile = ProfileDocument::new("test");

        // Send the same observation twice from different sessions.
        let p1 = single_obs_packet("pattern", json!("thinks in systems"));
        let (proposed, _, extra1) = ingest_bridge_packet(&mut profile, &p1, "p1.bridge.json");
        assert_eq!(proposed, 1);
        assert_eq!(extra1, vec!["pattern"]);

        let mut p2 = single_obs_packet("pattern", json!("thinks in systems"));
        p2.session_ref = "test-session-def".to_string();
        let (proposed2, _, extra2) = ingest_bridge_packet(&mut profile, &p2, "p2.bridge.json");
        assert_eq!(proposed2, 1);
        assert_eq!(extra2, vec!["pattern"]);

        // Still one slot, proposal_count incremented (starts at 1, +1 per dedup).
        assert_eq!(profile.extra["pattern"].len(), 1);
        assert_eq!(profile.extra["pattern"][0].proposal_count, 2);
        // Weight also hardened on cross-session re-proposal.
        assert!((profile.extra["pattern"][0].observations[0].weight - 1.2).abs() < 1e-9);
    }

    #[test]
    fn extra_paths_with_dots_and_hyphens_resolve_from_status_path() {
        let mut profile = ProfileDocument::new("test");
        let packet = single_obs_packet("pattern.bench-frame", json!("a stable pattern"));
        ingest_bridge_packet(&mut profile, &packet, "test.bridge.json");

        let field = resolve_field_mut(&mut profile, "extra.pattern.bench-frame.0")
            .expect("extra key with dots and hyphens should resolve");
        field.observations[0].status = ObservationStatus::Confirmed;

        assert_eq!(
            profile.extra["pattern.bench-frame"][0].observations[0].status,
            ObservationStatus::Confirmed
        );
    }

    #[test]
    fn bulk_mutations_include_extra_fields_for_both_prefix_forms() {
        let mut profile = ProfileDocument::new("test");
        ingest_bridge_packet(
            &mut profile,
            &single_obs_packet("moment", json!("noticed a shift")),
            "moment.bridge.json",
        );
        ingest_bridge_packet(
            &mut profile,
            &single_obs_packet("pattern.bench-frame", json!("keeps a durable frame")),
            "pattern.bridge.json",
        );

        let confirmed = confirm_all_proposed(&mut profile, "extra");
        assert_eq!(confirmed.len(), 2);
        assert!(profile
            .extra
            .values()
            .flatten()
            .flat_map(|field| &field.observations)
            .all(|obs| obs.status == ObservationStatus::Confirmed));

        ingest_bridge_packet(
            &mut profile,
            &single_obs_packet("signals.openings", json!("starts from the edge")),
            "openings.bridge.json",
        );

        let rejected = reject_all_proposed(&mut profile, "extra.");
        assert_eq!(rejected, vec!["extra.signals.openings.0"]);
        assert_eq!(
            profile.extra["signals.openings"][0].observations[0].status,
            ObservationStatus::Rejected
        );
    }

    #[test]
    fn old_profile_without_extra_loads() {
        // Simulate an old profile JSON that lacks the "extra" key.
        let json = serde_json::json!({
            "meta": {
                "id": "old_user",
                "version": "0.1.0",
                "schema_version": "0.1.0"
            }
        });
        let profile: ProfileDocument = serde_json::from_value(json).unwrap();
        assert_eq!(profile.meta.id, "old_user");
        assert!(profile.extra.is_empty());
    }

    #[test]
    fn bridge_log_entry_appended() {
        let mut profile = ProfileDocument::new("test");
        let packet = single_obs_packet("values", json!("open source"));

        ingest_bridge_packet(&mut profile, &packet, "session1.bridge.json");

        assert_eq!(profile.bridge_log.processed.len(), 1);
        assert_eq!(
            profile.bridge_log.processed[0].filename,
            "session1.bridge.json"
        );
        assert_eq!(profile.bridge_log.processed[0].observations_proposed, 1);
    }

    #[test]
    fn corroboration_bonus_applied() {
        let mut profile = ProfileDocument::new("test");

        let make_packet = |orientation: &str, session: &str| BridgePacket {
            bridge_format_version: "0.1".to_string(),
            orientation: orientation.to_string(),
            session_ref: session.to_string(),
            timestamp: "2026-04-07T06:00:00+00:00".to_string(),
            observations: vec![BridgeObservation {
                field: "identity.reasoning.style".to_string(),
                value: json!("systems-first"),
                origination: BridgeOrigination::Passive,
                raw: None,
            }],
            ..Default::default()
        };

        ingest_bridge_packet(
            &mut profile,
            &make_packet("local:gemma3:4b", "s1"),
            "s1.bridge.json",
        );
        ingest_bridge_packet(
            &mut profile,
            &make_packet("local:llama3:8b", "s2"),
            "s2.bridge.json",
        );

        for obs in &mut profile.identity.reasoning.style.observations {
            obs.status = ObservationStatus::Confirmed;
        }

        let boosted = run_corroboration(&mut profile);
        assert_eq!(boosted, 2);

        for obs in &profile.identity.reasoning.style.observations {
            assert!((obs.confidence - (0.61 + CORROBORATION_BONUS)).abs() < 1e-9);
        }

        // Idempotent: a second corroboration pass must not stack +0.08 again.
        let boosted_again = run_corroboration(&mut profile);
        assert_eq!(boosted_again, 0);
        for obs in &profile.identity.reasoning.style.observations {
            assert!((obs.confidence - (0.61 + CORROBORATION_BONUS)).abs() < 1e-9);
        }
    }

    #[test]
    fn corroboration_preserves_hardened_weight() {
        let mut profile = ProfileDocument::new("test");
        let make_packet = |orientation: &str, session: &str| BridgePacket {
            bridge_format_version: "0.1".to_string(),
            orientation: orientation.to_string(),
            session_ref: session.to_string(),
            timestamp: "2026-04-07T06:00:00+00:00".to_string(),
            observations: vec![BridgeObservation {
                field: "working.mode".to_string(),
                value: json!("sketch-first"),
                origination: BridgeOrigination::Passive,
                raw: None,
            }],
            ..Default::default()
        };

        ingest_bridge_packet(&mut profile, &make_packet("local:gemma3:4b", "s1"), "s1");
        ingest_bridge_packet(&mut profile, &make_packet("local:llama3:8b", "s2"), "s2");
        for obs in &mut profile.working.mode.observations {
            obs.status = ObservationStatus::Confirmed;
            obs.weight = 2.5;
        }

        run_corroboration(&mut profile);
        for obs in &profile.working.mode.observations {
            assert!((obs.weight - 2.5).abs() < 1e-9);
        }
    }

    #[test]
    fn rejected_shell_does_not_shadow_reingested_observation() {
        let mut profile = ProfileDocument::new("test");
        let mut p1 = single_obs_packet("moment", json!("noticed a shift"));
        p1.session_ref = "s1".into();
        ingest_bridge_packet(&mut profile, &p1, "s1.bridge.json");
        flip_one_observation(
            &mut profile,
            "extra.moment.0",
            None,
            ObservationStatus::Rejected,
        )
        .unwrap();

        let mut p2 = single_obs_packet("moment", json!("noticed a shift"));
        p2.session_ref = "s2".into();
        let (proposed, _, _) = ingest_bridge_packet(&mut profile, &p2, "s2.bridge.json");
        assert_eq!(proposed, 1);
        assert_eq!(profile.extra["moment"].len(), 2);

        // Confirming slot 1 works at default index (None -> first Proposed).
        let (idx, _) = flip_one_observation(
            &mut profile,
            "extra.moment.1",
            None,
            ObservationStatus::Confirmed,
        )
        .unwrap();
        assert_eq!(idx, 0);
        assert_eq!(
            profile.extra["moment"][1].observations[0].status,
            ObservationStatus::Confirmed
        );
    }

    #[test]
    fn ingest_and_update_reinforces_only_same_field_and_updates_weights() {
        let mut profile = ProfileDocument::new("test");
        let mut p1 = single_obs_packet("working.mode", json!("sketch-first"));
        p1.session_ref = "s1".into();
        ingest_and_update(&mut profile, &p1, "s1.bridge.json", None);
        flip_one_observation(
            &mut profile,
            "working.mode",
            None,
            ObservationStatus::Confirmed,
        )
        .unwrap();

        // A different field with the same value must NOT reinforce working.mode.
        let mut p2 = single_obs_packet("signals.phrases", json!("sketch-first"));
        p2.session_ref = "s2".into();
        let (_, _, _, r2) = ingest_and_update(&mut profile, &p2, "s2.bridge.json", None);
        assert_eq!(r2.reinforced, 0);
        assert!((profile.working.mode.observations[0].weight - 1.0).abs() < 1e-9);

        // Same field in a new session DOES reinforce working.mode.
        let mut p3 = single_obs_packet("working.mode", json!("sketch-first"));
        p3.session_ref = "s3".into();
        let (_, _, _, r3) = ingest_and_update(&mut profile, &p3, "s3.bridge.json", None);
        assert_eq!(r3.reinforced, 1);
        assert!((profile.working.mode.observations[0].weight - 1.2).abs() < 1e-9);
        assert!(profile.meta.overall_confidence > 0.0);
    }

    #[test]
    fn resolve_delta_keep_b_rejects_confirmed_a() {
        let mut profile = ProfileDocument::new("test");
        let mut p1 = single_obs_packet("working.mode", json!("sketch-first"));
        p1.session_ref = "s1".into();
        ingest_bridge_packet(&mut profile, &p1, "s1.bridge.json");
        flip_one_observation(
            &mut profile,
            "working.mode",
            None,
            ObservationStatus::Confirmed,
        )
        .unwrap();

        let mut p2 = single_obs_packet("working.mode", json!("spec-first"));
        p2.session_ref = "s2".into();
        ingest_bridge_packet(&mut profile, &p2, "s2.bridge.json");
        let delta_id = profile.delta_queue[0].id.clone();

        resolve_delta_conflict(&mut profile, &delta_id, "b").unwrap();
        assert_eq!(
            profile.working.mode.observations[0].status,
            ObservationStatus::Rejected
        );
        assert_eq!(
            profile.working.mode.observations[1].status,
            ObservationStatus::Confirmed
        );
    }

    #[test]
    fn agent_scoped_curate_proposed_filters_by_orientation() {
        let mut profile = ProfileDocument::new("test");
        let mut p1 = single_obs_packet("signals.phrases", json!("from gemma"));
        p1.orientation = "local:gemma3:4b".into();
        p1.session_ref = "s1".into();
        let mut p2 = single_obs_packet("signals.phrases", json!("from claude"));
        p2.orientation = "claude.sonnet-4-6".into();
        p2.session_ref = "s2".into();

        ingest_bridge_packet(&mut profile, &p1, "s1");
        ingest_bridge_packet(&mut profile, &p2, "s2");

        let res = curate_proposed(
            &mut profile,
            &CurateFilter {
                path_prefix: "signals",
                orientation: Some("claude"),
                ..Default::default()
            },
            CurateAction::Confirm,
        );
        assert_eq!(res.observations_updated, 1);
        assert_eq!(
            profile.signals.phrases[0].observations[0].status,
            ObservationStatus::Proposed
        );
        assert_eq!(
            profile.signals.phrases[1].observations[0].status,
            ObservationStatus::Confirmed
        );
    }

    #[test]
    fn semantic_hints_and_delta_flags_audit_recorded() {
        use crate::models::bridge::BridgeDeltaFlags;
        use crate::models::semantic::{SemanticHints, SemanticPair};

        let mut profile = ProfileDocument::new("test");
        let mut p1 = single_obs_packet("working.mode", json!("sketch-first"));
        p1.session_ref = "s1".into();
        ingest_and_update(&mut profile, &p1, "s1.bridge.json", None);
        flip_one_observation(
            &mut profile,
            "working.mode",
            None,
            ObservationStatus::Confirmed,
        )
        .unwrap();

        // Auto-calibration should be initialized on first confirmed observation.
        assert!(profile.meta.calibration.is_some());

        let mut hints = SemanticHints::default();
        hints.equivalences.insert(
            "working.mode".into(),
            vec![SemanticPair {
                canonical: "sketch-first".into(),
                variant: "prototype-driven".into(),
            }],
        );
        let mut p2 = single_obs_packet("working.mode", json!("prototype-driven"));
        p2.session_ref = "s2".into();
        p2.semantic_hints = Some(hints);
        p2.deltas_flagged = Some(BridgeDeltaFlags {
            confirm: vec![],
            revise: vec!["working.pace".into()],
            deprecate: vec!["signals.phrases.0".into()],
        });

        let (_, _, _, r2) = ingest_and_update(&mut profile, &p2, "s2.bridge.json", None);
        assert_eq!(r2.reinforced, 1);
        assert!((profile.working.mode.observations[0].weight - 1.2).abs() < 1e-9);
        assert_eq!(
            profile.bridge_log.processed[1].flagged_revisions,
            vec!["working.pace"]
        );
        assert_eq!(
            profile.bridge_log.processed[1].flagged_deprecations,
            vec!["signals.phrases.0"]
        );
    }
}
