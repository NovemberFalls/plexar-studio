//! Native Codex rollout readers (`web/codex_usage.py`, `web/codex_transcript.py`).
//!
//! No router lives here: the integrator calls these from the places the Python
//! server did.
//!
//! * `/api/terminals/{id}/usage` (Codex harness) -> [`usage::discover_rollout`]
//!   to bind a pane, then [`usage::CodexUsageReader::read`] on the bound path.
//!   Both are blocking file IO: call them from `spawn_blocking`.
//! * `/api/terminals/{id}/transcript` and Remote v1 messages ->
//!   [`transcript::transcript_page`] (also blocking).
//!
//! Discovery is a bounded directory listing and NEVER enumerates process
//! handles (R-194). `tests` in this module scan the sources to keep it so.

pub mod transcript;
pub mod usage;

#[cfg(test)]
mod tests;
