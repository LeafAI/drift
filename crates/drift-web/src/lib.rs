//! drift's bundled browser UI.
//!
//! - [`site`]: [`StaticSite`], the pure rules for serving a bundle -- which
//!   path maps to which file, which headers every response carries (a strict
//!   CSP above all), caching, and gzip. No I/O, so every rule is unit-tested
//!   with fake assets.
//! - [`embedded`] (feature `embed`): the real bundle, built by `build.rs` with
//!   bun and compiled into the binary.
//!
//! The transport sees only [`drift_core::web_app::WebApp`].

pub mod site;
pub mod store;

#[cfg(feature = "embed")]
pub mod embedded;

pub use site::{Asset, StaticSite};
