//! Passive reinforcement via bridge-packet diff.
//!
//! When a new bridge packet is ingested, its observations are compared against
//! the profile's existing confirmed observations. Matched observations get a
//! weight bump (hardening) — they've been reinforced by a new session.
//!
//! # Design
//!
//! - **Exact match** on field path + value identity (same logic as `values_match`).
//! - Semantic similarity is deferred to an optional annotation layer.
//! - Reinforcement slows decay: `effective_confidence` divides λ by weight.
//! - Unreinforced observations are not penalized — absence is not contradiction.
//!   They continue decaying at their current rate.
//!
//! # Future phases
//!
//! - Session-based decay (separate from calendar decay) tracks how many sessions
//!   pass without reinforcement for each observation.
//! - Calibration file (`calibration.yml`) makes `hardening_multiplier` and
//!   `max_weight` configurable per domain.

use std::collections::HashSet;

use super::decay::FieldClass;
use super::observation::{Observation, ObservationField, ObservationStatus, ObservationValue};
use super::profile::ProfileDocument;
use super::semantic::SemanticHints;

// ── ReinforcementConfig ──────────────────────────────────────────────────────

/// Passive reinforcement parameters.
///
/// Will move into the calibration seed (Phase 2) — currently hardcoded defaults.
#[derive(Debug, Clone)]
pub struct ReinforcementConfig {
    /// Multiplier applied to weight on each reinforcement match.
    /// e.g., 1.2 = +20% weight per reinforcement session.
    pub hardening_multiplier: f64,
    /// Cap to prevent runaway weight on heavily reinforced observations.
    pub max_weight: f64,
}

impl Default for ReinforcementConfig {
    fn default() -> Self {
        Self {
            hardening_multiplier: 1.2,
            max_weight: 5.0,
        }
    }
}

// ── ReinforcementResult ──────────────────────────────────────────────────────

/// Outcome of a reinforcement pass after bridge packet ingestion.
#[derive(Debug, Clone, Default)]
pub struct ReinforcementResult {
    /// How many confirmed observations were matched and reinforced.
    pub reinforced: u32,
    /// How many new observations were created (no existing match).
    pub new_count: u32,
}

// ── Core: reinforce after ingestion ──────────────────────────────────────────

/// Normalize a field path to its field family for reinforcement matching.
///
/// - `"identity.core[0]"` or `"identity.core.0"` → `"identity.core"`
/// - `"extra.moment[2]"` or `"extra.moment.2"` → `"extra.moment"`
/// - `"working.mode"` → `"working.mode"`
fn field_family(path: &str) -> String {
    if let Some(stripped) = path.strip_suffix(']') {
        if let Some((prefix, _)) = stripped.rsplit_once('[') {
            return prefix.to_string();
        }
    }
    if let Some((prefix, tail)) = path.rsplit_once('.') {
        if tail.parse::<usize>().is_ok() {
            return prefix.to_string();
        }
    }
    path.to_string()
}

/// Map a field family / path to its `FieldClass` for calibration lookup.
pub fn field_class_for_path(path: &str) -> FieldClass {
    let fam = field_family(path);
    if fam.starts_with("identity.") {
        FieldClass::Identity
    } else if fam == "domains" {
        FieldClass::Domain
    } else if fam == "values" {
        FieldClass::Value
    } else if fam.starts_with("signals.") {
        FieldClass::Signal
    } else if fam.starts_with("working.") {
        FieldClass::Working
    } else if fam == "register.evidence" {
        FieldClass::Register
    } else {
        FieldClass::Extra
    }
}

fn value_key(val: &ObservationValue) -> String {
    match val {
        ObservationValue::Text(s) => s.trim().to_lowercase(),
        ObservationValue::Domain(d) => d.label.trim().to_lowercase(),
        ObservationValue::Number(n) => format!("{:.6}", n),
    }
}

/// Match newly ingested observations against existing confirmed ones in the
/// SAME field family and apply hardening (weight bump) to matched pairs.
///
/// When `new_packet_session_ref` is non-empty, only proposed observations from
/// that session are used as reinforcement triggers, and confirmed observations
/// from that same session are skipped (preventing self-reinforcement).
///
/// When `config` is `None`, per-domain `hardening_multiplier` and `max_weight`
/// are resolved from `profile.meta.calibration` (falling back to defaults).
pub fn reinforce_after_ingest(
    profile: &mut ProfileDocument,
    config: Option<&ReinforcementConfig>,
    new_packet_session_ref: &str,
) -> ReinforcementResult {
    let mut result = ReinforcementResult::default();

    // ── Phase 1: Collect confirmed observations: (indexed_path, family, value_key, session_ref, obs_idx) ──
    let mut confirmed_items: Vec<(String, String, String, String, usize)> = Vec::new();

    fn collect_confirmed(
        path: &str,
        field: &ObservationField,
        out: &mut Vec<(String, String, String, String, usize)>,
    ) {
        let fam = field_family(path);
        for (obs_idx, obs) in field.observations.iter().enumerate() {
            if obs.status == ObservationStatus::Confirmed {
                out.push((
                    path.to_string(),
                    fam.clone(),
                    value_key(&obs.value),
                    obs.source.session_ref.clone(),
                    obs_idx,
                ));
            }
        }
    }

    fn collect_slice(
        prefix: &str,
        fields: &[ObservationField],
        out: &mut Vec<(String, String, String, String, usize)>,
    ) {
        for (field_idx, field) in fields.iter().enumerate() {
            for (obs_idx, obs) in field.observations.iter().enumerate() {
                if obs.status == ObservationStatus::Confirmed {
                    out.push((
                        format!("{prefix}[{field_idx}]"),
                        prefix.to_string(),
                        value_key(&obs.value),
                        obs.source.session_ref.clone(),
                        obs_idx,
                    ));
                }
            }
        }
    }

    collect_slice(
        "identity.core",
        &profile.identity.core,
        &mut confirmed_items,
    );
    collect_confirmed(
        "identity.reasoning.style",
        &profile.identity.reasoning.style,
        &mut confirmed_items,
    );
    collect_confirmed(
        "identity.reasoning.pattern",
        &profile.identity.reasoning.pattern,
        &mut confirmed_items,
    );
    collect_confirmed(
        "identity.reasoning.intake",
        &profile.identity.reasoning.intake,
        &mut confirmed_items,
    );
    collect_confirmed(
        "identity.reasoning.stance",
        &profile.identity.reasoning.stance,
        &mut confirmed_items,
    );
    collect_slice("domains", &profile.domains, &mut confirmed_items);
    collect_slice("values", &profile.values, &mut confirmed_items);
    collect_slice(
        "signals.phrases",
        &profile.signals.phrases,
        &mut confirmed_items,
    );
    collect_slice(
        "signals.avoidances",
        &profile.signals.avoidances,
        &mut confirmed_items,
    );
    collect_slice(
        "signals.rhythms",
        &profile.signals.rhythms,
        &mut confirmed_items,
    );
    collect_slice(
        "signals.framings",
        &profile.signals.framings,
        &mut confirmed_items,
    );
    collect_confirmed("working.mode", &profile.working.mode, &mut confirmed_items);
    collect_confirmed("working.pace", &profile.working.pace, &mut confirmed_items);
    collect_confirmed(
        "working.feedback",
        &profile.working.feedback,
        &mut confirmed_items,
    );
    collect_confirmed(
        "working.pattern",
        &profile.working.pattern,
        &mut confirmed_items,
    );
    for (key, fields) in &profile.extra {
        collect_slice(&format!("extra.{key}"), fields, &mut confirmed_items);
    }

    // ── Phase 2: Collect proposed values scoped by field family (+ session_ref when given) ──
    let mut proposed_items: Vec<(String, String)> = Vec::new();
    let scope_session = !new_packet_session_ref.is_empty();

    fn collect_proposed(
        family: &str,
        field: &ObservationField,
        session_filter: Option<&str>,
        out: &mut Vec<(String, String)>,
    ) {
        for obs in &field.observations {
            if obs.status == ObservationStatus::Proposed
                && session_filter.is_none_or(|s| obs.source.session_ref == s)
            {
                out.push((family.to_string(), value_key(&obs.value)));
            }
        }
    }

    let sf = scope_session.then_some(new_packet_session_ref);
    for field in &profile.identity.core {
        collect_proposed("identity.core", field, sf, &mut proposed_items);
    }
    for field in &profile.domains {
        collect_proposed("domains", field, sf, &mut proposed_items);
    }
    for field in &profile.values {
        collect_proposed("values", field, sf, &mut proposed_items);
    }
    for field in &profile.signals.phrases {
        collect_proposed("signals.phrases", field, sf, &mut proposed_items);
    }
    for field in &profile.signals.avoidances {
        collect_proposed("signals.avoidances", field, sf, &mut proposed_items);
    }
    for field in &profile.signals.rhythms {
        collect_proposed("signals.rhythms", field, sf, &mut proposed_items);
    }
    for field in &profile.signals.framings {
        collect_proposed("signals.framings", field, sf, &mut proposed_items);
    }
    collect_proposed(
        "working.mode",
        &profile.working.mode,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "working.pace",
        &profile.working.pace,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "working.feedback",
        &profile.working.feedback,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "working.pattern",
        &profile.working.pattern,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "identity.reasoning.style",
        &profile.identity.reasoning.style,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "identity.reasoning.pattern",
        &profile.identity.reasoning.pattern,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "identity.reasoning.intake",
        &profile.identity.reasoning.intake,
        sf,
        &mut proposed_items,
    );
    collect_proposed(
        "identity.reasoning.stance",
        &profile.identity.reasoning.stance,
        sf,
        &mut proposed_items,
    );
    for (key, fields) in &profile.extra {
        let fam = format!("extra.{key}");
        for field in fields {
            collect_proposed(&fam, field, sf, &mut proposed_items);
        }
    }

    // ── Phase 3: Find same-family matches (excluding same-session confirmed) ──
    let mut reinforced_pairs: Vec<(String, usize)> = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();

    for (c_path, c_fam, c_val_key, c_session, c_obs_idx) in &confirmed_items {
        if scope_session && c_session == new_packet_session_ref {
            continue;
        }
        if proposed_items
            .iter()
            .any(|(p_fam, p_val)| p_fam == c_fam && _keys_match(p_val, c_val_key))
            && seen.insert((c_path.clone(), *c_obs_idx))
        {
            reinforced_pairs.push((c_path.clone(), *c_obs_idx));
        }
    }

    result.new_count = proposed_items
        .iter()
        .filter(|(p_fam, p_val)| {
            !confirmed_items
                .iter()
                .any(|(_, c_fam, c_val, _, _)| c_fam == p_fam && _keys_match(p_val, c_val))
        })
        .count() as u32;

    // ── Phase 4: Apply weight bumps (calibration-aware when config is None) ──
    let cal_opt = profile.meta.calibration.clone();
    for (c_path, c_obs_idx) in &reinforced_pairs {
        let fc = field_class_for_path(c_path);
        let (hardening, max_w) = match config {
            Some(cfg) => (cfg.hardening_multiplier, cfg.max_weight),
            None => match cal_opt.as_ref() {
                Some(cal) => (cal.hardening_for(fc), cal.max_weight_for(fc)),
                None => {
                    let def = ReinforcementConfig::default();
                    (def.hardening_multiplier, def.max_weight)
                }
            },
        };
        if let Some(obs) = _get_obs_mut(profile, c_path, *c_obs_idx) {
            obs.weight = (obs.weight * hardening).min(max_w);
            obs.revision = obs.revision.saturating_add(1);
            result.reinforced += 1;
        }
    }

    result
}

/// Reinforce existing confirmed observations directly from an explicit batch of
/// `(field_path, value, session_ref)` entries from a newly ingested packet.
///
/// Unlike `reinforce_after_ingest`, this works even when incoming items were
/// deduplicated (`DedupField`) or auto-confirmed (`deltas_flagged.confirm`),
/// and supports optional `SemanticHints` equivalence matching.
pub fn reinforce_from_batch(
    profile: &mut ProfileDocument,
    batch: &[(String, ObservationValue, String)],
    config: Option<&ReinforcementConfig>,
    hints: Option<&SemanticHints>,
) -> ReinforcementResult {
    if batch.is_empty() {
        return ReinforcementResult::default();
    }

    let mut result = ReinforcementResult::default();
    let mut confirmed_items: Vec<(String, String, ObservationValue, String, usize)> = Vec::new();

    fn push_field(
        path: &str,
        fam: &str,
        field: &ObservationField,
        out: &mut Vec<(String, String, ObservationValue, String, usize)>,
    ) {
        for (obs_idx, obs) in field.observations.iter().enumerate() {
            if obs.status == ObservationStatus::Confirmed {
                out.push((
                    path.to_string(),
                    fam.to_string(),
                    obs.value.clone(),
                    obs.source.session_ref.clone(),
                    obs_idx,
                ));
            }
        }
    }

    fn push_slice(
        prefix: &str,
        fields: &[ObservationField],
        out: &mut Vec<(String, String, ObservationValue, String, usize)>,
    ) {
        for (idx, f) in fields.iter().enumerate() {
            push_field(&format!("{prefix}[{idx}]"), prefix, f, out);
        }
    }

    push_slice(
        "identity.core",
        &profile.identity.core,
        &mut confirmed_items,
    );
    push_field(
        "identity.reasoning.style",
        "identity.reasoning.style",
        &profile.identity.reasoning.style,
        &mut confirmed_items,
    );
    push_field(
        "identity.reasoning.pattern",
        "identity.reasoning.pattern",
        &profile.identity.reasoning.pattern,
        &mut confirmed_items,
    );
    push_field(
        "identity.reasoning.intake",
        "identity.reasoning.intake",
        &profile.identity.reasoning.intake,
        &mut confirmed_items,
    );
    push_field(
        "identity.reasoning.stance",
        "identity.reasoning.stance",
        &profile.identity.reasoning.stance,
        &mut confirmed_items,
    );
    push_slice("domains", &profile.domains, &mut confirmed_items);
    push_slice("values", &profile.values, &mut confirmed_items);
    push_slice(
        "signals.phrases",
        &profile.signals.phrases,
        &mut confirmed_items,
    );
    push_slice(
        "signals.avoidances",
        &profile.signals.avoidances,
        &mut confirmed_items,
    );
    push_slice(
        "signals.rhythms",
        &profile.signals.rhythms,
        &mut confirmed_items,
    );
    push_slice(
        "signals.framings",
        &profile.signals.framings,
        &mut confirmed_items,
    );
    push_field(
        "working.mode",
        "working.mode",
        &profile.working.mode,
        &mut confirmed_items,
    );
    push_field(
        "working.pace",
        "working.pace",
        &profile.working.pace,
        &mut confirmed_items,
    );
    push_field(
        "working.feedback",
        "working.feedback",
        &profile.working.feedback,
        &mut confirmed_items,
    );
    push_field(
        "working.pattern",
        "working.pattern",
        &profile.working.pattern,
        &mut confirmed_items,
    );
    for (key, fields) in &profile.extra {
        push_slice(&format!("extra.{key}"), fields, &mut confirmed_items);
    }

    // Normalize batch field paths: unknown paths land in extra.<path>
    let normalized_batch: Vec<(String, &ObservationValue, &str)> = batch
        .iter()
        .map(|(f, v, s)| {
            let fam = match f.as_str() {
                "identity.core"
                | "identity.reasoning.style"
                | "identity.reasoning.pattern"
                | "identity.reasoning.intake"
                | "identity.reasoning.stance"
                | "domains"
                | "values"
                | "signals.phrases"
                | "signals.avoidances"
                | "signals.rhythms"
                | "signals.framings"
                | "working.mode"
                | "working.pace"
                | "working.feedback"
                | "working.pattern" => f.clone(),
                other => {
                    if other.starts_with("extra.") {
                        field_family(other)
                    } else {
                        format!("extra.{other}")
                    }
                }
            };
            (fam, v, s.as_str())
        })
        .collect();

    let mut reinforced_pairs: Vec<(String, usize)> = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();

    for (c_path, c_fam, c_val, c_session, c_obs_idx) in &confirmed_items {
        let matched = normalized_batch.iter().any(|(b_fam, b_val, b_session)| {
            if b_fam != c_fam || *b_session == c_session {
                return false;
            }
            if values_identical(c_val, b_val) {
                return true;
            }
            if let (Some(h), ObservationValue::Text(a), ObservationValue::Text(b)) =
                (hints, c_val, *b_val)
            {
                return h.are_equivalent(c_fam, a, b);
            }
            false
        });
        if matched && seen.insert((c_path.clone(), *c_obs_idx)) {
            reinforced_pairs.push((c_path.clone(), *c_obs_idx));
        }
    }

    result.new_count = normalized_batch
        .iter()
        .filter(|(b_fam, b_val, _)| {
            !confirmed_items
                .iter()
                .any(|(_, c_fam, c_val, _, _)| c_fam == b_fam && values_identical(c_val, b_val))
        })
        .count() as u32;

    let cal_opt = profile.meta.calibration.clone();
    for (c_path, c_obs_idx) in &reinforced_pairs {
        let fc = field_class_for_path(c_path);
        let (hardening, max_w) = match config {
            Some(cfg) => (cfg.hardening_multiplier, cfg.max_weight),
            None => match cal_opt.as_ref() {
                Some(cal) => (cal.hardening_for(fc), cal.max_weight_for(fc)),
                None => {
                    let def = ReinforcementConfig::default();
                    (def.hardening_multiplier, def.max_weight)
                }
            },
        };
        if let Some(obs) = _get_obs_mut(profile, c_path, *c_obs_idx) {
            obs.weight = (obs.weight * hardening).min(max_w);
            obs.revision = obs.revision.saturating_add(1);
            result.reinforced += 1;
        }
    }

    result
}

/// Case-insensitive key match for reinforcement.
fn _keys_match(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Get a mutable reference to an observation at the given field path and index.
fn _get_obs_mut<'a>(
    profile: &'a mut ProfileDocument,
    path: &str,
    idx: usize,
) -> Option<&'a mut Observation> {
    // Parse prefix and index: "identity.core[0]" → ("identity.core", Some(0))
    let (prefix, list_idx) = if let Some(stripped) = path.strip_suffix(']') {
        let parts: Vec<&str> = stripped.rsplitn(2, '[').collect();
        if parts.len() == 2 {
            (parts[1], parts[0].parse::<usize>().ok())
        } else {
            (path, None)
        }
    } else {
        (path, None)
    };

    match prefix {
        "identity.core" => {
            let list_idx = list_idx?;
            profile
                .identity
                .core
                .get_mut(list_idx)?
                .observations
                .get_mut(idx)
        }
        "identity.reasoning.style" => profile.identity.reasoning.style.observations.get_mut(idx),
        "identity.reasoning.pattern" => {
            profile.identity.reasoning.pattern.observations.get_mut(idx)
        }
        "identity.reasoning.intake" => profile.identity.reasoning.intake.observations.get_mut(idx),
        "identity.reasoning.stance" => profile.identity.reasoning.stance.observations.get_mut(idx),
        "domains" => {
            let list_idx = list_idx?;
            profile.domains.get_mut(list_idx)?.observations.get_mut(idx)
        }
        "values" => {
            let list_idx = list_idx?;
            profile.values.get_mut(list_idx)?.observations.get_mut(idx)
        }
        "signals.phrases" => {
            let list_idx = list_idx?;
            profile
                .signals
                .phrases
                .get_mut(list_idx)?
                .observations
                .get_mut(idx)
        }
        "signals.avoidances" => {
            let list_idx = list_idx?;
            profile
                .signals
                .avoidances
                .get_mut(list_idx)?
                .observations
                .get_mut(idx)
        }
        "signals.rhythms" => {
            let list_idx = list_idx?;
            profile
                .signals
                .rhythms
                .get_mut(list_idx)?
                .observations
                .get_mut(idx)
        }
        "signals.framings" => {
            let list_idx = list_idx?;
            profile
                .signals
                .framings
                .get_mut(list_idx)?
                .observations
                .get_mut(idx)
        }
        "working.mode" => profile.working.mode.observations.get_mut(idx),
        "working.pace" => profile.working.pace.observations.get_mut(idx),
        "working.feedback" => profile.working.feedback.observations.get_mut(idx),
        "working.pattern" => profile.working.pattern.observations.get_mut(idx),
        other if other.starts_with("extra.") => {
            let key = other.strip_prefix("extra.")?;
            let list_idx = list_idx?;
            profile
                .extra
                .get_mut(key)?
                .get_mut(list_idx)?
                .observations
                .get_mut(idx)
        }
        _ => None,
    }
}

// ── Value identity comparison ────────────────────────────────────────────────

/// True when two observation values are identical (exact match).
///
/// Used for reinforcement matching. Semantic similarity is deferred to the
/// optional annotation layer (Phase 2+).
fn values_identical(a: &ObservationValue, b: &ObservationValue) -> bool {
    match (a, b) {
        (ObservationValue::Text(a), ObservationValue::Text(b)) => {
            a.trim().to_lowercase() == b.trim().to_lowercase()
        }
        (ObservationValue::Domain(a), ObservationValue::Domain(b)) => {
            a.label.trim().to_lowercase() == b.label.trim().to_lowercase()
        }
        (ObservationValue::Number(a), ObservationValue::Number(b)) => {
            (*a - *b).abs() <= f64::EPSILON
        }
        _ => false,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::confidence::Origination;
    use crate::models::observation::{
        Observation, ObservationField, ObservationSource, ObservationStatus, ObservationValue,
    };
    use crate::models::profile::ProfileDocument;
    use serde_json::json;

    fn make_confirmed_obs(value: &str, weight: f64) -> Observation {
        Observation {
            value: ObservationValue::Text(value.to_string()),
            source: ObservationSource {
                origination: Origination::Passive,
                orientation: "test".into(),
                session_ref: "old-session".into(),
                timestamp: "2026-01-01T00:00:00Z".into(),
            },
            confidence: 0.8,
            weight,
            status: ObservationStatus::Confirmed,
            revision: 1,
            decay_exempt: false,
        }
    }

    fn make_proposed_obs(value: &str) -> Observation {
        Observation {
            value: ObservationValue::Text(value.to_string()),
            source: ObservationSource {
                origination: Origination::Passive,
                orientation: "test".into(),
                session_ref: "new-session".into(),
                timestamp: "2026-05-26T00:00:00Z".into(),
            },
            confidence: 0.8,
            weight: 1.0,
            status: ObservationStatus::Proposed,
            revision: 0,
            decay_exempt: false,
        }
    }

    #[test]
    fn values_identical_matches_strings_case_insensitive() {
        let a = ObservationValue::Text("systems-first".into());
        let b = ObservationValue::Text("Systems-First".into());
        assert!(values_identical(&a, &b));
    }

    #[test]
    fn reinforcement_bumps_weight() {
        let mut profile = ProfileDocument::new("test");

        // Pre-populate a confirmed observation
        profile
            .working
            .mode
            .observations
            .push(make_confirmed_obs("sketch-first", 1.0));

        // Add a matching proposed observation (simulating post-ingestion state)
        profile
            .working
            .mode
            .observations
            .push(make_proposed_obs("sketch-first"));

        let cfg = ReinforcementConfig::default();
        let result = reinforce_after_ingest(&mut profile, Some(&cfg), "new-session");

        assert_eq!(result.reinforced, 1);
        let confirmed = &profile.working.mode.observations[0];
        assert!((confirmed.weight - 1.2).abs() < 1e-9);
        assert_eq!(confirmed.status, ObservationStatus::Confirmed);
    }

    #[test]
    fn new_observation_not_reinforced() {
        let mut profile = ProfileDocument::new("test");

        profile
            .working
            .mode
            .observations
            .push(make_confirmed_obs("sketch-first", 1.0));
        profile
            .working
            .mode
            .observations
            .push(make_proposed_obs("spec-first")); // different value

        let cfg = ReinforcementConfig::default();
        let result = reinforce_after_ingest(&mut profile, Some(&cfg), "new-session");

        assert_eq!(result.reinforced, 0);
        assert_eq!(result.new_count, 1);
        // Weight unchanged
        assert!((profile.working.mode.observations[0].weight - 1.0).abs() < 1e-9);
    }

    #[test]
    fn weight_capped_at_max() {
        let mut profile = ProfileDocument::new("test");

        profile
            .working
            .mode
            .observations
            .push(make_confirmed_obs("sketch-first", 4.5));
        profile
            .working
            .mode
            .observations
            .push(make_proposed_obs("sketch-first"));

        let cfg = ReinforcementConfig::default(); // max_weight = 5.0
        reinforce_after_ingest(&mut profile, Some(&cfg), "new-session");

        let confirmed = &profile.working.mode.observations[0];
        // 4.5 * 1.2 = 5.4, capped at 5.0
        assert!((confirmed.weight - 5.0).abs() < 1e-9);
    }
}
