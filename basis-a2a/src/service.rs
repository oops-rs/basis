//! The A2A operations, over one workspace's `basis-tasks` or a host's own
//! tasks.
//!
//! [`A2aService`] is transport-free: every operation takes the spec's request
//! type and returns the spec's response type or an [`A2AError`]. The
//! JSON-RPC binding in [`crate::rpc`] is one way in; a host that wants a
//! different one calls these directly.
//!
//! # Who drives a task
//!
//! This process does. For a hosted task, driving is only waiting: the host
//! runs it, and its driver awaits [`TaskHost::settled`] and records the
//! settling — on acceptance, and again on every [`A2aService::open`] until
//! it has. A hosted task paused on a question to its caller (ADR-0034) has
//! not settled, so its driver goes on waiting through the question. The rest of this section is about `basis-tasks`.
//!
//! [`TaskHost::settled`]: crate::TaskHost::settled
//!
//! For a `basis-tasks` task, `basis-tasks` lets any process attach and drive a task
//! (ADR-0019), and nothing else is going to: an A2A caller cannot attach to a
//! directory on this machine. So every task this service accepts gets a
//! driver — one tokio task holding a `Tasks::wait` that attaches and runs it
//! to its terminal — and [`A2aService::open`] gives one to every task the
//! index says it accepted and that has not settled, so a restart costs a
//! task its in-flight turn, never the task.
//!
//! [`A2aService::shutdown`] tells drivers to stop, leaves unsettled work
//! resumable, and waits for the drivers. Committed inputs and observed
//! charges survive. Open questions are withdrawn, so replies to them cannot
//! resume a later question. Dropping the last handle also signals shutdown.
//!
//! Every `basis-tasks` spawn is `detached`: a served task is an independent root, never a
//! child of whatever task the serving process might itself be running as.

mod ask;
mod backend;
mod drive;
mod hops;
mod parts;
mod push;
mod send;
mod streams;
mod workflows;

pub(crate) use ask::{APPROVAL_EXTENSION, Asked};
pub(crate) use backend::{Backend, TasksBackend, busy, from_host, host_id_of, still_working};
pub use hops::DEFAULT_HOP_CAP;
pub(crate) use hops::HOPS_EXTENSION;
pub(crate) use parts::INPUT_MODES;
pub(crate) use push::Push;
pub use streams::DEFAULT_STREAM_CAP;
pub(crate) use streams::StreamSlot;
use streams::Streams;

use std::{
    collections::HashMap,
    fs, io,
    path::Path,
    sync::{Arc, Mutex, RwLock, atomic::AtomicU64},
    time::Duration,
};

use a2a::{
    A2AError, CancelTaskRequest, GetTaskRequest, ListTasksRequest, ListTasksResponse,
    SendMessageRequest, SendMessageResponse, StreamResponse, SubscribeToTaskRequest, Task,
    TaskStatusUpdateEvent,
};
use basis_tasks::{Stop, Tasks};
use futures::stream::BoxStream;
use tokio::sync::watch;

use crate::{
    authenticator::{Authenticator, Security},
    card::Features,
    config::{
        AgentIdentity, Custom, ExtendedCard, InboundApproval, Principal, PrincipalError,
        Principals, ServeConfig, Source, Workflows,
    },
    index::{Index, Record},
    project::{self, Outcome, Standing, View, internal},
    push::PushStore,
    stream,
};
use ask::NobodyHost;
use drive::DriveState;

/// The name `Tasks::host_dir` files this crate's index under.
const HOST: &str = "a2a";

/// How long `CancelTask` waits for the cancel to land before answering with
/// whatever state the task is in. A cancel cuts the running turn short, so
/// the task normally settles well inside this; a tool that ignores its
/// cancellation can still outlast it, and the caller then sees `WORKING` and
/// a later `GetTask` sees `CANCELED`.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// `ListTasks`' page size when the caller names none, and the most it may name.
const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 100;

/// Why a service could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("open the workspace's tasks: {0}")]
    Tasks(#[from] basis_tasks::Error),
    #[error("read the A2A task index: {0}")]
    Index(#[from] std::io::Error),
    /// The state directory of a server whose tasks a host runs could not be
    /// made.
    #[error("create the server's state directory: {0}")]
    StateDir(std::io::Error),
    /// A setting that configures a `basis-tasks` run, on a server whose
    /// tasks a host runs (ADR-0033 §2): it would do nothing, so it is
    /// refused rather than ignored.
    #[error(
        "{0} configures a basis-tasks run, and this server's tasks are run by its host; \
         remove it"
    )]
    NotForHostedTasks(&'static str),
    #[error("configure the server's principals: {0}")]
    Principals(#[from] PrincipalError),
    /// Tokens and an authenticator of the operator's own: the authenticator
    /// replaces the tokens (ADR-0036), so they would be silently ignored.
    #[error("this server has both tokens and an authenticator, which replaces them; configure one")]
    TokensWithAuthenticator,
    /// The spec requires the extended card to be served only to
    /// authenticated callers, and a server that authenticates nobody has
    /// none.
    #[error("an extended card needs a token to serve it to; configure one")]
    ExtendedCardWithoutToken,
    /// Push notifications or asking the caller, on a server where every
    /// local process is the same anonymous caller.
    #[error(
        "{0} on a server with no token lets any local process — or a web page that reaches it — \
         use it; configure a token, or trust anonymous callers explicitly"
    )]
    NeedsToken(&'static str),
    /// A host extension whose URI basis already declares — hops or
    /// approval — or that the identity declares twice.
    #[error("the card already declares extension {0}; declare each URI once, and none of basis's")]
    ExtensionDeclared(String),
    /// A host extension marked required: nothing refuses a message that
    /// does not use it, so the card would claim what is not served.
    #[error(
        "extension {0} is marked required, which this server does not enforce; declare it optional"
    )]
    ExtensionRequired(String),
    /// Workflows configured with none in them: every caller would be
    /// allowed nothing, and refused.
    #[error("the server's workflows name none; add one, or serve without them")]
    NoWorkflows,
    /// A workflow with no id, or two with the same one: an id is what a
    /// caller is granted, so each names exactly one workflow.
    #[error("workflow id `{0}` is empty or given twice; each workflow needs an id of its own")]
    WorkflowId(String),
    /// Skills added beside the workflows. With workflows the card's skills
    /// are the workflows and nothing else: a skill that is not one could be
    /// granted and would be enforced by nothing.
    #[error("{0} adds skills beside the server's workflows; make each a workflow instead")]
    SkillsBesideWorkflows(&'static str),
}

/// One served agent's A2A operations. Cheap to clone; every clone is the
/// same service.
#[derive(Clone)]
pub struct A2aService {
    inner: Arc<Inner>,
}

struct Inner {
    backend: Backend,
    index: Index,
    identity: RwLock<AgentIdentity>,
    authenticator: Arc<dyn Authenticator>,
    /// What `authenticator` declared when the service opened.
    security: Option<Security>,
    public_url: Option<String>,
    extended_card: Option<ExtendedCard>,
    /// Present when push notifications are on.
    push: Option<Push>,
    hop_cap: u32,
    live_task_quota: usize,
    /// How long a task may run, before its caller's deadline clamps it.
    task_deadline: Duration,
    streams: Arc<Streams>,
    /// Handle to the Tokio runtime `open` was called on, used to spawn
    /// cancel-safe publication/abort callbacks even if a guard drops off a
    /// runtime thread.
    runtime: tokio::runtime::Handle,
    /// Every task this process is driving, plus the shutdown gate that stops
    /// new drivers from starting once [`A2aService::shutdown`] begins.
    drivers: Mutex<DriveState>,
    /// Tasks whose index publication is in progress (`slot.publish` through
    /// `store_push_config`, `TaskHost::published`, and `drive`). Waiters
    /// (`SubscribeToTask`, `CancelTask`, workflow withdrawal, `shutdown`)
    /// wait here so `settled`, `progress`, and `cancel` never race ahead of
    /// `published`.
    publishing: Mutex<HashMap<String, watch::Receiver<bool>>>,
    /// In-flight `TaskHost::aborted` tasks, drained by [`A2aService::shutdown`].
    aborting: Mutex<HashMap<u64, watch::Receiver<bool>>>,
    next_abort_id: AtomicU64,
    /// What every driver drives under; flipped once, at shutdown.
    stop: Stop,
    /// The workflows every request is held to, when configured.
    workflows: Option<Workflows>,
}

impl Drop for Inner {
    /// The last handle on the service is gone without a
    /// [`shutdown`](A2aService::shutdown) — its runtime is being torn down
    /// under it. The drivers' blocking threads outlive their tokio tasks, so
    /// they are told here, or they would go on to record turns nobody hears.
    fn drop(&mut self) {
        self.stop.stop();
        let state = self
            .drivers
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.stopping = true;
        for driver in state.drivers.values() {
            driver.questions.interrupt();
        }
    }
}

impl A2aService {
    /// Opens the workspace's tasks — or, for a hosted config, its state
    /// directory — and this server's index, and resumes driving every task
    /// it accepted that has not settled. Must be called inside a tokio
    /// runtime.
    pub fn open(config: ServeConfig) -> Result<Self, OpenError> {
        let ServeConfig {
            source,
            identity,
            approval,
            shell,
            run,
            gateway_observer,
            tokens,
            authenticator,
            public_url,
            data_dir,
            extended_card,
            push_notifications,
            private_webhooks,
            hop_cap,
            trust_anonymous,
            live_task_quota,
            stream_cap,
            task_deadline,
            workflows,
        } = config;
        crate::card::check_extensions(&identity, workflows.as_ref())?;
        if let Some(workflows) = &workflows {
            check_workflows(
                workflows,
                extended_card.as_ref(),
                matches!(source, Source::Hosted { .. }),
            )?;
        }
        if let Source::Hosted { .. } = source {
            refuse_for_hosted(
                shell,
                run.is_unset(),
                approval,
                data_dir.is_some(),
                gateway_observer.is_some(),
            )?;
        }
        let authenticator: Arc<dyn Authenticator> = match authenticator {
            Some(_) if !tokens.is_empty() => return Err(OpenError::TokensWithAuthenticator),
            Some(Custom(authenticator)) => authenticator,
            None => Arc::new(Principals::new(tokens)?),
        };
        let security = authenticator.security();
        if extended_card.is_some() && security.is_none() {
            return Err(OpenError::ExtendedCardWithoutToken);
        }
        if security.is_none() && !trust_anonymous {
            if push_notifications {
                return Err(OpenError::NeedsToken("push notifications"));
            }
            if matches!(approval, InboundApproval::AskCaller { .. }) {
                return Err(OpenError::NeedsToken("asking the caller"));
            }
        }
        let stop = Stop::new();
        let (backend, state_dir) = match source {
            Source::Workspace(workspace) => {
                let tasks = match data_dir {
                    Some(data_dir) => Tasks::open_at(data_dir, workspace.clone())?,
                    None => Tasks::open(workspace.clone())?,
                };
                let tasks = match gateway_observer {
                    Some(observer) => {
                        tasks.with_gateway_ring_observer(move |event| (observer.0)(event))
                    }
                    None => tasks,
                };
                // `basis-tasks` spawns a task that will ask only from a
                // `Tasks` that can; each is then driven through a host of
                // its own (`drive`).
                let tasks = match approval {
                    InboundApproval::AskCaller { .. } => {
                        tasks.with_prompt_host(Arc::new(NobodyHost))
                    }
                    InboundApproval::Never | InboundApproval::Always => tasks,
                };
                let tasks = tasks.with_stop(stop.clone());
                let host_dir = tasks.host_dir(HOST)?;
                let backend = TasksBackend {
                    tasks,
                    workspace,
                    approval,
                    shell,
                    run,
                };
                (Backend::Tasks(Box::new(backend)), host_dir)
            }
            Source::Hosted { state_dir, host } => {
                create_private_dir(&state_dir).map_err(OpenError::StateDir)?;
                (Backend::Hosted(host), state_dir)
            }
        };
        let index = Index::open(&state_dir)?;
        let push = if push_notifications {
            Some(Push::new(PushStore::open(&state_dir)?, private_webhooks))
        } else {
            None
        };
        let service = Self {
            inner: Arc::new(Inner {
                backend,
                index,
                identity: RwLock::new(identity),
                authenticator,
                security,
                public_url,
                extended_card,
                push,
                hop_cap,
                live_task_quota,
                task_deadline: task_deadline.unwrap_or(basis_tasks::DEFAULT_DEADLINE),
                streams: Streams::new(stream_cap),
                runtime: tokio::runtime::Handle::current(),
                drivers: Mutex::new(DriveState::default()),
                publishing: Mutex::new(HashMap::new()),
                aborting: Mutex::new(HashMap::new()),
                next_abort_id: AtomicU64::new(0),
                stop,
                workflows,
            }),
        };
        service.resume_unsettled();
        service.resume_push();
        Ok(service)
    }

    pub(crate) fn identity(&self) -> AgentIdentity {
        self.inner
            .identity
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Atomically replace the descriptive identity used by subsequent card reads.
    /// Endpoints, authentication and protocol capabilities still come from this
    /// running service. Persistence and authorization of this host operation are
    /// the embedding application's responsibility; no remote operation is added.
    pub fn update_identity(&self, identity: AgentIdentity) -> Result<(), OpenError> {
        crate::card::check_extensions(&identity, self.inner.workflows.as_ref())?;
        *self
            .inner
            .identity
            .write()
            .unwrap_or_else(|error| error.into_inner()) = identity;
        Ok(())
    }

    pub(crate) fn authenticator(&self) -> &dyn Authenticator {
        self.inner.authenticator.as_ref()
    }

    /// What the card declares a caller must present; `None` when this
    /// service authenticates nobody.
    pub(crate) fn security(&self) -> Option<&Security> {
        self.inner.security.as_ref()
    }

    pub(crate) fn extended_card(&self) -> Option<&ExtendedCard> {
        self.inner.extended_card.as_ref()
    }

    /// What the card may claim: exactly what this service serves.
    pub(crate) fn features(&self) -> Features {
        Features {
            security: self.inner.security.clone(),
            extended_card: self.inner.extended_card.is_some(),
            push_notifications: self.inner.push.is_some(),
            ask_caller: self.inner.backend.asks_caller(),
            workflows: self.inner.workflows.clone(),
        }
    }

    pub(crate) fn public_url(&self) -> Option<&str> {
        self.inner.public_url.as_deref()
    }

    pub(crate) fn backend(&self) -> &Backend {
        &self.inner.backend
    }

    /// `SendMessage`: starts a task, and — unless the caller asked to be
    /// answered at once — waits for it to settle.
    pub async fn send_message(
        &self,
        caller: &Principal,
        request: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let accepted = self.accept(caller, request).await?;
        if !accepted.return_immediately {
            self.settled_or_asking(&accepted.record).await;
        }
        let (record, standing) = self.observed(&accepted.record).await?;
        let view = View::full(accepted.history_length);
        let hosted = self.hosted_artifacts(&record, view).await?;
        Ok(SendMessageResponse::Task(project::task(
            &record, &standing, hosted, view,
        )))
    }

    /// `SendStreamingMessage`: starts a task and streams it — the task
    /// first, then its progress, ending at its terminal state.
    pub async fn send_streaming_message(
        &self,
        caller: &Principal,
        request: SendMessageRequest,
    ) -> Result<BoxStream<'static, StreamResponse>, A2AError> {
        // Taken first, so a caller at its cap starts no task it cannot watch.
        let slot = self.inner.streams.take(caller)?;
        let accepted = self.accept(caller, request).await?;
        stream::follow(self.clone(), accepted.record, accepted.history_length, slot).await
    }

    /// `GetTask`.
    pub async fn get_task(
        &self,
        caller: &Principal,
        request: GetTaskRequest,
    ) -> Result<Task, A2AError> {
        let history_length = project::history_length(request.history_length)?;
        // One of the two requests that can show a workflow was withdrawn
        // from a task: the gateway's own look at it carries only what is
        // still allowed.
        let record = self.record(caller, &request.id)?;
        let record = self.held(caller, record)?;
        let (record, standing) = self.observed(&record).await?;
        let view = View::full(history_length);
        let hosted = self.hosted_artifacts(&record, view).await?;
        Ok(project::task(&record, &standing, hosted, view))
    }

    /// `ListTasks`: the caller's tasks, most recently changed first.
    pub async fn list_tasks(
        &self,
        caller: &Principal,
        request: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        let page_size = match request.page_size {
            None => DEFAULT_PAGE_SIZE,
            Some(size) => usize::try_from(size)
                .ok()
                .filter(|size| (1..=MAX_PAGE_SIZE).contains(size))
                .ok_or_else(|| {
                    A2AError::invalid_params(format!("pageSize must be 1 to {MAX_PAGE_SIZE}"))
                })?,
        };
        let offset = match request.page_token.as_deref() {
            None | Some("") => 0,
            Some(token) => token
                .parse::<usize>()
                .map_err(|_| A2AError::invalid_params("pageToken is not one this server issued"))?,
        };
        let history_length = project::history_length(request.history_length)?;
        // Before the caller's tasks are read: one with none is refused as
        // one with some is.
        self.require_workflows(caller)?;
        let view = View {
            history_length,
            include_artifacts: request.include_artifacts.unwrap_or(false),
        };
        let after_ms = request
            .status_timestamp_after
            .map(|after| after.timestamp_millis());

        let mut matching = Vec::new();
        for record in self.inner.index.all_owned(caller) {
            if request
                .context_id
                .as_ref()
                .is_some_and(|context| *context != record.context_id)
            {
                continue;
            }
            let (record, standing) = self.observed(&record).await?;
            if after_ms
                .is_some_and(|after| i64::try_from(record.status_ms()).unwrap_or(i64::MAX) <= after)
            {
                continue;
            }
            if request
                .status
                .as_ref()
                .is_some_and(|status| *status != standing.state())
            {
                continue;
            }
            matching.push((record, standing));
        }
        matching.sort_by(|(left, _), (right, _)| {
            right
                .status_ms()
                .cmp(&left.status_ms())
                .then_with(|| left.id.cmp(&right.id))
        });

        let total = matching.len();
        let mut tasks: Vec<Task> = Vec::new();
        for (record, standing) in matching.iter().skip(offset).take(page_size) {
            let hosted = self.hosted_artifacts(record, view).await?;
            tasks.push(project::task(record, standing, hosted, view));
        }
        let next = offset.saturating_add(page_size);
        Ok(ListTasksResponse {
            page_size: i32::try_from(tasks.len()).unwrap_or(i32::MAX),
            tasks,
            next_page_token: if next < total {
                next.to_string()
            } else {
                String::new()
            },
            total_size: i32::try_from(total).unwrap_or(i32::MAX),
        })
    }

    /// `CancelTask`: asks the task to stop — cutting its running turn short —
    /// and answers with where it stands once that lands, or once a grace of
    /// a few seconds has passed.
    pub async fn cancel_task(
        &self,
        caller: &Principal,
        request: CancelTaskRequest,
    ) -> Result<Task, A2AError> {
        // Never judged against the token's workflows: a cancel can only stop
        // work, and whoever started a task may always stop it.
        let record = self.record(caller, &request.id)?;
        // Wait for any in-flight publication finalization (`TaskHost::published`
        // + `drive`) so `host.cancel` never precedes `published` and `CANCEL_GRACE`
        // observes the registered driver.
        self.await_published(&record.id).await;
        let (record, standing) = self.observed(&record).await?;
        if record.withdrawn.is_some() {
            // Already stopped for a workflow withdrawn from its caller:
            // answered with the task as it stands, which says why, rather
            // than as merely "not cancelable".
            let view = View::full(None);
            let hosted = self.hosted_artifacts(&record, view).await?;
            return Ok(project::task(&record, &standing, hosted, view));
        }
        if standing.is_terminal() {
            return Err(A2AError::task_not_cancelable(&request.id));
        }
        match self.backend() {
            Backend::Tasks(backend) => {
                let tasks = backend.tasks.clone();
                let handle = project::handle_of(&record)?.clone();
                tokio::task::spawn_blocking(move || tasks.cancel(&handle, None))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
                // A turn parked on a question would never reach the boundary
                // the cancel lands at: the question is denied, and so is
                // every later one.
                if let Some(questions) = self.questions(&record.id) {
                    questions.cancel();
                }
            }
            Backend::Hosted(host) => host.cancel(host_id_of(&record)?).await.map_err(from_host)?,
        }
        let _ = tokio::time::timeout(CANCEL_GRACE, self.settled(&record.id)).await;
        let (record, standing) = self.observed(&record).await?;
        let view = View::full(None);
        let hosted = self.hosted_artifacts(&record, view).await?;
        Ok(project::task(&record, &standing, hosted, view))
    }

    /// `SubscribeToTask`: the task now, then its progress to its terminal
    /// state. A settled task has nothing left to stream.
    pub async fn subscribe_to_task(
        &self,
        caller: &Principal,
        request: SubscribeToTaskRequest,
    ) -> Result<BoxStream<'static, StreamResponse>, A2AError> {
        let record = self.record(caller, &request.id)?;
        // Wait for any in-flight publication finalization so `progress` and
        // `settled` never run ahead of `TaskHost::published`.
        self.await_published(&record.id).await;
        if self.standing(&record).await?.is_terminal() {
            return Err(A2AError::unsupported_operation(format!(
                "task {} has settled; GetTask returns its result",
                record.id
            )));
        }
        let slot = self.inner.streams.take(caller)?;
        stream::follow(self.clone(), record, None, slot).await
    }

    /// Where `record`'s task stands now, as the status update that says so,
    /// and the key two observations of it compare equal under exactly when
    /// nothing a caller would be told about has changed.
    pub(crate) async fn status_now(
        &self,
        record: &Record,
    ) -> Result<(String, TaskStatusUpdateEvent), A2AError> {
        let (record, standing) = self.observed(record).await?;
        Ok((standing.key(), project::status_update(&record, &standing)))
    }

    /// Where `record`'s task stands, with the record as it then stands: the
    /// status's time recorded when this is the first look at it. Every answer
    /// that carries a status — `GetTask`, a list, a stream, a push — is
    /// projected from what this returns, so all of them give one status one
    /// time: when it was reached, not when it was read, nor when the task
    /// was accepted.
    pub(crate) async fn observed(&self, record: &Record) -> Result<(Record, Standing), A2AError> {
        let standing = self.standing(record).await?;
        let record = match &standing {
            Standing::Settled(_) => self.as_settled(record),
            // Accepted is when a task stands submitted; a task cannot return
            // to it.
            Standing::Submitted => record.clone(),
            _ => match self
                .inner
                .index
                .reached(&record.id, &standing.key(), basis_tasks::now_ms())
            {
                Ok(Some(fresh)) => fresh,
                Ok(None) => record.clone(),
                Err(error) => {
                    eprintln!(
                        "basis-a2a: record task {} reaching a status: {error}",
                        record.id
                    );
                    record.clone()
                }
            },
        };
        Ok((record, standing))
    }

    /// Where `record`'s task stands: what `basis-tasks` says, with the
    /// question this process holds open for it, if any — or what its host
    /// says.
    pub(crate) async fn standing(&self, record: &Record) -> Result<Standing, A2AError> {
        // Read off the index rather than `record`, which a stream holds from
        // before the task was stopped: a task stopped for a withdrawn
        // workflow has failed for everyone watching it, at once.
        let withdrawn = match &record.withdrawn {
            Some(withdrawn) => Some(withdrawn.clone()),
            None => self
                .inner
                .index
                .get(&record.id)
                .and_then(|record| record.withdrawn),
        };
        if let Some(withdrawn) = withdrawn {
            return Ok(Standing::Settled(Outcome::Failed {
                error: withdrawn.reason,
            }));
        }
        match self.backend() {
            Backend::Tasks(backend) => {
                let asked = self
                    .questions(&record.id)
                    .and_then(|questions| questions.asked());
                Ok(Standing::read(&backend.tasks, record)?.asking(asked))
            }
            Backend::Hosted(host) => Ok(host
                .standing(host_id_of(record)?)
                .await
                .map_err(from_host)?
                .into()),
        }
    }

    /// The artifacts `record`'s host gave of its own (ADR-0048), when `view`
    /// shows artifacts; none for a `basis-tasks` task. A host that breaks
    /// the contract — the reserved `result` id, or an artifact of no parts —
    /// has failed, and its caller is told only that.
    pub(crate) async fn hosted_artifacts(
        &self,
        record: &Record,
        view: View,
    ) -> Result<Vec<a2a::Artifact>, A2AError> {
        let Backend::Hosted(host) = self.backend() else {
            return Ok(Vec::new());
        };
        if !view.include_artifacts {
            return Ok(Vec::new());
        }
        let artifacts = host
            .artifacts(host_id_of(record)?)
            .await
            .map_err(from_host)?;
        if let Some(artifact) = artifacts.iter().find(|artifact| {
            artifact.artifact_id == project::RESULT_ARTIFACT || artifact.parts.is_empty()
        }) {
            return Err(internal(format!(
                "the task host gave task {} artifact `{}`, which is reserved or has no parts",
                record.id, artifact.artifact_id
            )));
        }
        Ok(artifacts)
    }

    /// The task `id` names, when `caller` owns it; another principal's task
    /// is refused with the very error a missing one is. On a server
    /// configured with workflows a request that says nothing of them is
    /// refused first, whatever it names. Whether the task may go on is a
    /// separate question, asked only where a withdrawal can show
    /// ([`held`](Self::held)).
    fn record(&self, caller: &Principal, id: &str) -> Result<Record, A2AError> {
        self.require_workflows(caller)?;
        self.inner
            .index
            .owned(caller, id)
            .ok_or_else(|| A2AError::task_not_found(id))
    }
}

/// Refuses, by name, each setting that configures a `basis-tasks` run on a
/// server whose tasks a host runs (ADR-0033 §2).
fn refuse_for_hosted(
    shell: bool,
    run_unset: bool,
    approval: InboundApproval,
    data_dir: bool,
    gateway_observer: bool,
) -> Result<(), OpenError> {
    let refused = if shell {
        "with_shell"
    } else if !run_unset {
        "with_run_defaults"
    } else if matches!(approval, InboundApproval::AskCaller { .. }) {
        "InboundApproval::AskCaller"
    } else if matches!(approval, InboundApproval::Always) {
        // A host's tasks have no basis-tasks approver for this to open.
        "InboundApproval::Always"
    } else if data_dir {
        "with_data_dir"
    } else if gateway_observer {
        "with_gateway_ring_observer"
    } else {
        return Ok(());
    };
    Err(OpenError::NotForHostedTasks(refused))
}

/// Refuses workflows that could not be enforced as configured: none at all,
/// an id that is empty or repeated, skills an extended card adds beside
/// them, and — for a server whose tasks a host runs — tools and skills,
/// which configure a `basis-tasks` run.
fn check_workflows(
    workflows: &Workflows,
    extended_card: Option<&ExtendedCard>,
    hosted: bool,
) -> Result<(), OpenError> {
    if workflows.workflows.is_empty() {
        return Err(OpenError::NoWorkflows);
    }
    let mut seen = std::collections::HashSet::new();
    for id in workflows.ids() {
        if id.trim().is_empty() || !seen.insert(id) {
            return Err(OpenError::WorkflowId(id.to_string()));
        }
    }
    if extended_card.is_some_and(|extended| !extended.skills.is_empty()) {
        return Err(OpenError::SkillsBesideWorkflows("the extended card"));
    }
    let names_tools = !workflows.shared_tools.is_empty()
        || !workflows.shared_skills.is_empty()
        || workflows
            .workflows
            .iter()
            .any(|workflow| !workflow.tools.is_empty() || !workflow.skills.is_empty());
    if hosted && names_tools {
        return Err(OpenError::NotForHostedTasks(
            "a workflow's tools and skills",
        ));
    }
    Ok(())
}

/// Creates `dir` and any parent it lacks, each readable by its owner alone
/// where the platform says so: it holds push configs' credentials, as a
/// `basis-tasks` host directory does. A directory that already exists is
/// the operator's, and left as it is.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}
