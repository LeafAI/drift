//! The link between a drift supervisor and its per-user workers.
//!
//! See `docs/multiuser-communication-model.md`. A worker dials *out* to the supervisor with a
//! secret; the supervisor routes each browser connection of that worker's user to it over a fresh
//! data socket. Everything is TLS, and a worker trusts one private CA only.

pub mod audit;
pub mod filter;
pub mod protocol;
mod pump;
pub mod remote;
pub mod secret;
pub mod supervisor;
pub mod tls;
pub mod worker;
mod ws_io;
pub use audit::{AuditEvent, AuditSink, CollectingAudit, NoAudit, Outcome};
pub use filter::{DownVerdict, FrameFilter, PassThrough, UpVerdict, Violation};
pub use remote::RemoteLink;
pub use supervisor::{ListenerHandle, OpenError, Supervisor, UserId};
pub use worker::{WorkerClient, WorkerConfig, WorkerError};
pub use ws_io::ws_into_lines;
