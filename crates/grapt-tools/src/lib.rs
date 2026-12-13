//! Bounded adapters shared by the runtime and product.
//!
//! Enable the `codemode`, `lsp` or `web` feature to use the corresponding adapter.

#![forbid(unsafe_code)]

#[cfg(feature = "codemode")]
pub mod codemode;
pub mod diagnostics;
#[cfg(feature = "lsp")]
pub mod lsp_scope;
pub mod notebook;
pub mod pdf;
#[cfg(feature = "web")]
pub mod web;
