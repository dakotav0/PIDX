# PIDX TODO

## Bugs

(None currently open — previously tracked bugs #1 and #2 are resolved below.)

## Feature Requests

- Session-based decay (separate from calendar decay) tracking sessions without reinforcement
- Promotion CLI/MCP command (`pidx promote <user> extra.<key> <canonical-path>`)

## Resolved

### 1. Status and mutation layers disagree on observation state (2026-11-16)
- `find_matching_field` now skips dead (`Rejected`/`Archived`) list slots so re-ingested observations land in clean slots at `obs_index: 0`.
- `pidx confirm`/`reject` (`flip_one_observation`) auto-select the first `Proposed` observation when `index` is omitted, and `pidx_status` exposes `proposed_indices`.
- Fixed MCP `pidx_delta_resolve` and Tauri `resolve_delta` to match by provenance rather than `status == Delta` when keeping side `b`.

### 2. Continuous weight updates & agent-scoped queue curation (2026-11-16)
- Unified CLI, MCP, and Tauri ingest around `ingest_and_update` (batch reinforcement scoped to field family + session, idempotent corroboration preserving `weight`, automatic calibration refresh, and `overall_confidence` recomputation).
- Added `orientation` and `session_ref` queue filters to `list_observations` / `pidx_confirm_all` / `pidx_reject_all` / `pidx_mailbox_scan`, plus `pidx_calibrate_set`.

### 3. Extra-bucket review paths and bulk mutations (2026-07-31)
- `confirm_all` / `reject_all` now enumerate `extra.*` fields for both `extra` and `extra.` prefixes.
- Shared path resolution parses extra field slots from the right, so keys containing dots and hyphens resolve correctly.
- CLI, MCP, and both Tauri UIs now use the shared resolver; Tauri ingest results surface `extra_fields`.

### 4. Provenance-aware `adap seal`
- Resolved 2026-08-03 — constraint gate (`constraints.py` added to ada-packets).

### 5. Observation list endpoint (`pidx_list_observations` / `pidx list`)
- Resolved in commit `540f347` — returns `{path, index, obs_index, value, status, source, session_ref, confidence, weight, effective_confidence, proposal_count, updated}`.
