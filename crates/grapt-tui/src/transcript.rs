//! The conversation's rendering, below the TUI's event loop: the transcript
//! rows and their bounds, markdown and syntax highlighting, the palette, the
//! turn footer, the prompt rule and the render profiler.

mod highlight;
pub(crate) use highlight::HighlightError;
pub(crate) mod markdown;
pub(crate) mod palette;
pub(crate) mod profile;
pub(crate) mod prompt;
pub(crate) mod turn_footer;
pub(crate) mod view;
