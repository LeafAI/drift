//! A hook for judging the lines that pass through a [`crate::RemoteLink`].
//!
//! The link itself pipes lines without looking at them. A deployment that wants to enforce
//! something at the supervisor - which requests a browser may make, what a worker may announce -
//! supplies a [`FrameFilter`]. The link knows nothing about what is being judged; it only carries
//! out the verdict:
//!
//! * a line may be **forwarded** (possibly rewritten),
//! * **answered** on the spot, so the other side never sees it,
//! * **dropped**, or
//! * declared a **violation**, which ends the connection and may also ask the worker to stop.
//!
//! The filter sees whole lines, one per call, in order, per direction.

/// A reason to end a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Why, for the audit log. Shown to nobody else.
    pub reason: String,
    /// Also ask the user's worker to shut down. For a worker that has shown it does not honour
    /// the rules it was given, as opposed to a browser that merely broke them.
    pub stop_worker: bool,
}

/// What to do with a line from the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpVerdict {
    /// Send this to the worker. Usually the line itself; a filter may send what it judged instead.
    Forward(String),
    /// Send these lines to the browser instead; the worker never sees the original.
    Reply(Vec<String>),
    /// As [`UpVerdict::Reply`], and also record that a request was refused. `method` and `reason`
    /// go to the audit trail; what the request said never does.
    Refused {
        reply: Vec<String>,
        method: String,
        reason: String,
    },
    /// Say nothing to anyone.
    Drop,
    Violation(Violation),
}

/// What to do with a line from the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownVerdict {
    Forward(String),
    Drop,
    Violation(Violation),
}

/// Judges the lines of every connection of a [`crate::RemoteLink`].
///
/// Must be cheap and must not block: it runs on the task that moves the lines. `user` is the owner
/// the connection was admitted for.
pub trait FrameFilter: Send + Sync {
    fn judge_up(&self, user: &str, line: String) -> UpVerdict;
    fn judge_down(&self, user: &str, line: String) -> DownVerdict;
}

/// Lets everything through untouched. What a link without a filter does.
pub struct PassThrough;

impl FrameFilter for PassThrough {
    fn judge_up(&self, _user: &str, line: String) -> UpVerdict {
        UpVerdict::Forward(line)
    }
    fn judge_down(&self, _user: &str, line: String) -> DownVerdict {
        DownVerdict::Forward(line)
    }
}
