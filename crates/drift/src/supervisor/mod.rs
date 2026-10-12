//! `drift` as the supervisor of a multi-user deployment (feature `multiuser`).
//!
//! The supervisor terminates browsers - TLS, login, the web UI - exactly as `drift acp --listen`
//! always has, but runs no agent of its own. Each admitted connection is piped to the worker that
//! belongs to the logged-in user, through [`drift_link`].

pub(crate) mod args;
pub(crate) mod audit;
pub(crate) mod cli;
pub(crate) mod filter;
pub(crate) mod link;
pub(crate) mod registry;
pub(crate) mod run;
