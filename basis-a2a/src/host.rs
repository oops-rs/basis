//! A host's own tasks, served (ADR-0033).
//!
//! By default every task this crate serves is a `basis-tasks` spawn in a
//! workspace. A host that already runs tasks of its own — its own roster,
//! its own persisted runs, its own answer shape — serves them instead by
//! implementing [`TaskHost`] and opening the service with
//! [`ServeConfig::hosted`](crate::ServeConfig::hosted). Everything above
//! this seam is the same for both: the two bindings, the card, principals
//! and their scoping, the live-task quota, stream caps, hops and deadlines,
//! push notifications and the extended card.
//!
//! The seam is the handful of points at which the server touches the task
//! layer: it starts a task, asks where one stands, cancels one, waits for
//! one to settle, follows its progress, and — for a host that asks its
//! caller (ADR-0034) — hands it the caller's reply. Ids cross it in one direction
//! only: the host names its task with an id of its own, the server keeps
//! that id beside the A2A id it mints, and a caller never sees the host's.

use std::collections::{BTreeMap, HashMap};

use a2a::{Artifact, Part};
use futures::{future::BoxFuture, stream::BoxStream};
use serde_json::Value;

/// What a message asks a host to start: everything the server decided
/// about it before the host is called.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HostedStart {
    /// The A2A id the task is served under, minted before the host is
    /// called (ADR-0048), so a host can name its task by it. Callers see
    /// this id; the host's own, which `start` returns, stays private.
    pub task_id: String,
    /// The A2A `messageId` of the message that started this task, as sent by
    /// the caller (validated non-empty before `start` is called, matching
    /// [`HostedReply::message_id`]).
    ///
    /// This is untrusted request data, kept separate from
    /// [`principal`](Self::principal) and [`attributes`](Self::attributes)
    /// (identity) and from [`context_id`](Self::context_id) /
    /// [`continues`](Self::continues) / [`metadata`](Self::metadata)
    /// (routing). A host enforcing idempotency or duplicate rejection should
    /// scope its fence by `(principal, message_id)`.
    pub message_id: String,
    /// The name of the principal whose message this is (ADR-0030 §8).
    pub principal: String,
    /// What the principal's authenticator verified about this request
    /// ([`Principal::with_attribute`](crate::Principal::with_attribute)),
    /// for this message only; empty for the server's own tokens. Unlike
    /// [`metadata`](Self::metadata), the caller cannot write it.
    pub attributes: BTreeMap<String, String>,
    /// The workflows this message may use, in card order, when the server
    /// is configured with [`Workflows`](crate::Workflows): what the
    /// principal's authenticator verified, kept to the ones the card lists.
    /// Never empty — a message allowed none is refused before the host is
    /// called. `None` on a server with no workflows.
    ///
    /// The host must run nothing outside the set: where its dispatch is
    /// fixed it refuses a workflow that is not here, in words the caller
    /// can act on. The server records the set against the task — or the
    /// narrower one [`TaskHost::workflows`] names — and stops the task
    /// once a `GetTask` or a reply shows one of them was withdrawn.
    pub workflows: Option<Vec<String>>,
    /// The A2A `contextId` the task belongs to: the one the message named,
    /// or one the server minted for a new conversation.
    pub context_id: String,
    /// The host's id for the latest task in this context, when the message
    /// continues a conversation; `None` for a new one.
    pub continues: Option<String>,
    /// The message's parts rendered as one prompt: text as written, data as
    /// labelled JSON, inline textual files fenced under their names — what a
    /// `basis-tasks` task would be spawned with.
    pub prompt: String,
    /// The message's parts, exactly as sent.
    pub parts: Vec<Part>,
    /// The message's `metadata`, exactly as sent; empty when it had none
    /// (ADR-0043). The server has read the hops extension's entry for
    /// [`hop`](Self::hop) and [`deadline_ms`](Self::deadline_ms) and leaves
    /// it in place; every other key is the host's to read.
    pub metadata: HashMap<String, Value>,
    /// The `SendMessage` request's own `metadata`, beside the message's;
    /// empty when it had none.
    pub request_metadata: HashMap<String, Value>,
    /// The extension URIs the message says it uses, as sent; empty when it
    /// named none. Which of them the host honors is its own business — the
    /// card declares the ones it speaks
    /// ([`AgentIdentity::with_extension`](crate::AgentIdentity::with_extension)).
    pub extensions: Vec<String>,
    /// The hop the message arrived at (`docs/a2a/hops-v1.md`); 0 from a
    /// top-level caller.
    pub hop: u32,
    /// When the task must have settled by, in milliseconds since the Unix
    /// epoch: the server's default deadline, already clamped to the
    /// caller's. The host must not run the task past it; one still
    /// unsettled then is asked to stop through [`TaskHost::cancel`], once,
    /// and the standing the host reports after is what the caller is told.
    pub deadline_ms: u64,
}

/// Where a host's task stands.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum HostedStanding {
    /// Accepted, and not yet running.
    Submitted,
    Working,
    /// Settled with an answer: these parts become the task's one `result`
    /// artifact, exactly as given. An answer of no parts has no artifact.
    Completed {
        parts: Vec<Part>,
    },
    /// Settled without an answer; `error` is the status message a caller
    /// reads.
    Failed {
        error: String,
    },
    /// Settled because it was canceled.
    Canceled,
    /// Paused on a question to its caller (ADR-0034): the task is
    /// `INPUT_REQUIRED`, and these parts are its status message, from the
    /// agent. It has not settled; the caller's reply reaches the host
    /// through [`TaskHost::reply`], after which the task is working again
    /// under the same A2A id.
    InputRequired {
        parts: Vec<Part>,
    },
}

impl HostedStanding {
    /// Whether the task has settled: completed, failed or canceled.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed { .. } | Self::Failed { .. } | Self::Canceled
        )
    }
}

/// One note on a host's task's progress. Each becomes a `WORKING` status
/// update whose message is the note, as an assistant message or a tool
/// starting does for a `basis-tasks` task.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HostedProgress {
    pub note: String,
}

impl HostedProgress {
    pub fn new(note: impl Into<String>) -> Self {
        Self { note: note.into() }
    }
}

/// A caller's reply to a task paused on [`HostedStanding::InputRequired`]
/// (ADR-0034).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct HostedReply {
    /// The reply's A2A `messageId`, as the caller sent it.
    pub message_id: String,
    /// The reply rendered as one text, exactly as [`HostedStart::prompt`]
    /// is: text parts as written, data as labelled JSON, inline textual
    /// files fenced under their names, each separated by a blank line. For
    /// a reply of only text parts, that is those texts joined by blank
    /// lines.
    pub text: String,
    /// The reply's parts, exactly as sent.
    pub parts: Vec<Part>,
}

/// Why a host refused or failed a request — and so whose fault it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HostError {
    /// The host cannot take this message now and could take the same one
    /// once an earlier task settles: its context is still working, or the
    /// host is at capacity. The caller is told to send again then, in fixed
    /// words, and the refusal is marked `basisReason: AGENT_BUSY` for its
    /// client (ADR-0061). The text here is not shown to it. Use
    /// [`Refused`](Self::Refused) for what waiting does not cure.
    #[error("busy: {0}")]
    Busy(String),
    /// The request is the caller's to fix; the message is told to it as
    /// invalid params.
    #[error("refused: {0}")]
    Refused(String),
    /// The host's own failure. Logged where the operator reads it; the
    /// caller is told only that the server failed.
    #[error("{0}")]
    Internal(String),
}

/// A host that runs the tasks a server serves (ADR-0033 §1).
///
/// Object safe, and used as `Arc<dyn TaskHost>`. Every `id` passed back in
/// is one [`start`](Self::start) returned, in this process or an earlier
/// one: the server's index keeps it across restarts, and on
/// [`A2aService::open`](crate::A2aService::open) awaits
/// [`settled`](Self::settled) again for each task that had not settled. It
/// never calls `start`, [`published`](Self::published), or
/// [`aborted`](Self::aborted) again for a task from an earlier process; a
/// task that did not survive the host's own restart is the host's to report
/// as [`HostedStanding::Failed`], with the reason.
///
/// # Publication lifecycle and side-effect boundary
///
/// Because the host's id must be returned before the server writes its A2A
/// index entry, [`start`](Self::start) runs before durable index
/// publication. For every `start` that returns `Ok(id)` in a surviving
/// process, the server invokes **exactly one** of [`published`](Self::published)
/// or [`aborted`](Self::aborted), at most once:
///
/// - A simple host that starts work eagerly in `start` may leave both hooks
///   at their default no-op implementations.
/// - A two-phase host that must avoid irreversible side effects until the
///   task is durably published in the A2A index should keep `start`
///   idempotent/reversible (persisting prepared state and any
///   `(principal, message_id)` duplicate fence), launch irreversible work in
///   [`published`](Self::published), release pre-publication capacity in
///   [`aborted`](Self::aborted), and keep [`settled`](Self::settled) a pure
///   read-only waiter.
/// - If the process crashes between `start` returning and index publication,
///   no in-process callback can run; the host must reconcile unfinished
///   records on startup without replaying unknown side effects.
pub trait TaskHost: Send + Sync + 'static {
    /// Begins (or prepares) the work `start` asks for and returns the host's
    /// own id for it. The id is never shown to a caller.
    ///
    /// Called before the server writes the task's record to its A2A index.
    /// Hosts that defer irreversible execution until index publication
    /// confirm should prepare here and launch in
    /// [`published`](Self::published). If the request future is canceled
    /// *while `start` is still awaiting* (before returning `Ok(id)`), the
    /// server has no host id to pass to [`aborted`](Self::aborted), so a
    /// host that yields across `.await` points after reserving local state
    /// inside `start` must guard that state itself.
    fn start(&self, start: HostedStart) -> BoxFuture<'_, Result<String, HostError>>;

    /// Called once in this process after [`start`](Self::start) returned
    /// `Ok(id)` and the server has durably published the task's record in
    /// its A2A index.
    ///
    /// Guaranteed to complete before the server's driver or any stream
    /// awaits [`settled`](Self::settled), before `CancelTask` or workflow
    /// withdrawal calls [`cancel`](Self::cancel), and before `SendMessage` /
    /// `SendStreamingMessage` returns to the caller. Mutually exclusive with
    /// [`aborted`](Self::aborted). Never called on restart
    /// ([`A2aService::open`](crate::A2aService::open)) or on
    /// `SubscribeToTask`.
    ///
    /// Note that [`standing`](Self::standing) may be consulted before
    /// `published` when the request carries a push-notification config (so
    /// the webhook monitor records the initial `Submitted` state before work
    /// starts); if storing that push config fails after durable index
    /// publication, `published` and driving still run because the task is
    /// already indexed, while the request returns the push-config error.
    ///
    /// The default is a no-op, for hosts that start work directly in
    /// [`start`](Self::start).
    fn published(&self, id: &str) -> BoxFuture<'_, ()> {
        let _ = id;
        Box::pin(async {})
    }

    /// Called once in this process when [`start`](Self::start) returned
    /// `Ok(id)` but the server did not durably publish the task in its A2A
    /// index — because index persistence failed or the request was canceled
    /// before publication.
    ///
    /// On an index persistence failure, this future is awaited before the
    /// error is returned to the caller and before the context lock and
    /// admission reservation are released, so releasing host capacity here
    /// avoids spurious busy rejections on the next request. On pre-publish
    /// request cancellation, the server invokes it asynchronously when the
    /// request future is dropped.
    ///
    /// The task will never appear in the A2A index and will never be passed
    /// to [`published`](Self::published) or [`settled`](Self::settled).
    /// Cannot run if the process crashes; a host must still reconcile
    /// unpublished records on startup.
    ///
    /// The default is a no-op.
    fn aborted(&self, id: &str) -> BoxFuture<'_, ()> {
        let _ = id;
        Box::pin(async {})
    }

    /// Where the task `id` stands now.
    fn standing(&self, id: &str) -> BoxFuture<'_, Result<HostedStanding, HostError>>;

    /// Asks the task `id` to stop. `CancelTask` then answers with its
    /// standing once it settles, or after a grace of a few seconds.
    fn cancel(&self, id: &str) -> BoxFuture<'_, Result<(), HostError>>;

    /// Resolves once the task `id` has settled — at once, when it already
    /// has. The server's driver and any event stream for the task may await
    /// it concurrently, and restart recovery awaits it again; implementations
    /// should therefore treat it as an idempotent waiter rather than a
    /// launch trigger. A task paused on [`HostedStanding::InputRequired`]
    /// has not settled.
    fn settled(&self, id: &str) -> BoxFuture<'_, Result<(), HostError>>;

    /// The task's progress notes from now on, ending when it settles. A
    /// host with nothing to say returns an empty stream; a stream that ends
    /// early only means fewer notes, never a settled task.
    fn progress(&self, id: &str) -> BoxStream<'static, HostedProgress>;

    /// Hands the task `id`, paused on [`HostedStanding::InputRequired`], its
    /// caller's reply (ADR-0034). The server calls it only for a task whose
    /// standing it has just read as `InputRequired`, from the principal
    /// that owns the task.
    ///
    /// On `Ok` the task must no longer stand `InputRequired` for the
    /// question answered — `Working` again, or settled — because a blocking
    /// `SendMessage` answers as soon as the task is settled or asking. A
    /// [`HostError::Refused`] leaves the task asking and is told to the
    /// caller as invalid params.
    ///
    /// The default refuses every reply, for a host that never asks.
    fn reply(&self, id: &str, reply: HostedReply) -> BoxFuture<'_, Result<(), HostError>> {
        let _ = (id, reply);
        Box::pin(async { Err(HostError::Refused("this agent takes no replies".into())) })
    }

    /// The workflows the task `id` actually runs, when that is fewer than
    /// [`HostedStart::workflows`] allowed it: asked once, right after
    /// [`start`](Self::start), on a server configured with
    /// [`Workflows`](crate::Workflows). A host whose dispatch is fixed names
    /// the one workflow it chose, so the task is stopped only when *that*
    /// one is withdrawn from its caller. Ids outside what the message was
    /// allowed are ignored.
    ///
    /// The default, `None`, binds the task to everything it was allowed —
    /// right for a host that lets a model choose among them.
    fn workflows(&self, id: &str) -> BoxFuture<'_, Option<Vec<String>>> {
        let _ = id;
        Box::pin(async { None })
    }

    /// The artifacts the task `id` has produced so far, in whatever state it
    /// stands (ADR-0048). They are served after a completion's `result`
    /// artifact, exactly as given, wherever the task's artifacts are. None
    /// may use the id `result`, and each needs at least one part; a host
    /// that breaks either has failed, not its caller.
    ///
    /// The default has none, for a host whose answer is its completion.
    fn artifacts(&self, id: &str) -> BoxFuture<'_, Result<Vec<Artifact>, HostError>> {
        let _ = id;
        Box::pin(async { Ok(Vec::new()) })
    }
}
