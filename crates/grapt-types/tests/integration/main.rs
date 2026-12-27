//! Share one link for this crate's integration tests.
//! Source files stay in place so their relative fixtures and paths survive.

#[path = "../dependency_direction.rs"]
mod dependency_direction;
#[path = "../model_authority_read_channels.rs"]
mod model_authority_read_channels;
#[path = "../no_generator_quirk_reimplementation.rs"]
mod no_generator_quirk_reimplementation;
#[path = "../usage_compat_acceptance_corpus.rs"]
mod usage_compat_acceptance_corpus;
#[path = "../version_precedence_corpus.rs"]
mod version_precedence_corpus;
