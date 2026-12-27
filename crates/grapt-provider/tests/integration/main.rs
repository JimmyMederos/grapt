//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../d2_transcripts.rs"]
mod d2_transcripts;
#[path = "../prompt_cache_compatibility.rs"]
mod prompt_cache_compatibility;
#[path = "../tool_eligibility.rs"]
mod tool_eligibility;
