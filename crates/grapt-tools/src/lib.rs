//! Bounded adapters shared by the runtime and product.
//!
//! Diagnostics have no production dependencies. Enable the `codemode` or
//! `web` feature to use the corresponding adapter.

#![forbid(unsafe_code)]

#[cfg(feature = "codemode")]
pub mod codemode;
pub mod diagnostics;
#[cfg(feature = "web")]
pub mod web;
