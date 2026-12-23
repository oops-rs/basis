//! Accepting a message: validating it, deciding which conversation it
//! continues, and starting the task that answers it — a `basis-tasks` spawn
//! ([`spawn`]) or a host's own ([`hosted`]).

mod hosted;
mod spawn;

use std::sync::Arc;

use a2a::{A2AError, Message, SendMessageRequest};
use basis_tasks::now_ms;

use super::{
    A2aService, Backend,
    ask::{self, Unanswered},
    busy, from_host, hops, host_id_of, parts,
};
use crate::{
    card::TEXT,
    config::Principal,
    host::{HostedReply, HostedStart, TaskHost},
    index::{Key, Record},
    project::{Standing, internal},
};

/// The output modes a caller may accept for this server to be able to answer.
const TEXT_MODES: [&str; 4] = [TEXT, "text/*", "*/*", "text"];

/// What a reply to a task that is not asking is told.
fn not_waiting(task_id: &str) -> A2AError {
    A2AError::unsupported_operation(format!(
        "task {task_id} is not waiting for input; send a message with its contextId and no \
         taskId to continue the conversation"
    ))
}

/// What [`A2aService::accept`] settled on.
pub(crate) struct Accepted {
    pub(crate) record: Record,
    pub(crate) history_length: Option<usize>,
    pub(crate) return_immediately: bool,
}

/// A task a backend has started: the A2A id it is served under, the key
/// the backend knows it by, and the instant it gives up at.
struct Started {
    id: String,
    key: Key,
    deadline_ms: u64,
}

/// Ensures that a hosted task returned by [`TaskHost::start`] receives
/// [`TaskHost::aborted`] if acceptance fails or is canceled before
/// [`Reservation::publish`] succeeds.
struct UnpublishedGuard {
    service: A2aService,
    host: Arc<dyn TaskHost>,
    host_id: Option<String>,
}

impl UnpublishedGuard {
    fn new(service: A2aService, host: Arc<dyn TaskHost>, host_id: String) -> Self {
        Self {
            service,
            host,
            host_id: Some(host_id),
        }
    }

    /// Disarms the guard once durable index publication has succeeded,
    /// returning the host and id to notify via [`TaskHost::published`].
    fn disarm(mut self) -> Option<(Arc<dyn TaskHost>, String)> {
        self.host_id
            .take()
            .map(|host_id| (Arc::clone(&self.host), host_id))
    }

    /// Spawns `TaskHost::aborted` onto the service's runtime, tracked for
    /// [`A2aService::shutdown`], and returns its handle so callers can await
    /// completion while remaining cancel-safe if the request future drops.
    fn spawn_abort(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let host_id = self.host_id.take()?;
        let host = Arc::clone(&self.host);
        let gate = self.service.begin_abort();
        Some(self.service.inner.runtime.spawn(async move {
            let _gate = gate;
            host.aborted(&host_id).await;
        }))
    }

    /// Disarms the guard and awaits [`TaskHost::aborted`] on a detached-safe
    /// task before returning an index-publication failure to the caller.
    async fn abort(mut self) {
        if let Some(handle) = self.spawn_abort() {
            let _ = handle.await;
        }
    }
}

impl Drop for UnpublishedGuard {
    fn drop(&mut self) {
        let _ = self.spawn_abort();
    }
}

impl A2aService {
    /// Validates `request`, starts the task that answers it, records it, and
    /// starts driving it.
    pub(super) async fn accept(
        &self,
        caller: &Principal,
        request: SendMessageRequest,
    ) -> Result<Accepted, A2AError> {
        let SendMessageRequest {
            message,
            configuration,
            metadata: request_metadata,
            ..
        } = request;
        let configuration = configuration.unwrap_or(a2a::SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: None,
        });
        if let Some(modes) = &configuration.accepted_output_modes
            && !modes.is_empty()
            && !modes
                .iter()
                .any(|mode| TEXT_MODES.contains(&mode.trim().to_ascii_lowercase().as_str()))
        {
            return Err(A2AError::content_type_not_supported());
        }
        let history_length = crate::project::history_length(configuration.history_length)?;
        let return_immediately = configuration.return_immediately.unwrap_or(false);
        if let Some(task_id) = message.task_id.clone() {
            // A message naming a task is a reply to it: here, only ever the
            // answer to a question it has open (ADR-0030 §7, ADR-0034).
            if configuration.task_push_notification_config.is_some() {
                return Err(A2AError::invalid_params(
                    "an answer to a question carries no push config; create one on the task",
                ));
            }
            let record = match self.backend() {
                Backend::Tasks(_) => self.answer(caller, &task_id, &message)?,
                Backend::Hosted(host) => {
                    let host = std::sync::Arc::clone(host);
                    self.reply(host.as_ref(), caller, &task_id, message).await?
                }
            };
            return Ok(Accepted {
                record,
                history_length,
                return_immediately,
            });
        }
        // Decided before anything is read or saved for the message: a caller
        // allowed none of this agent's workflows starts nothing here.
        let allowed = self.allowed(caller)?;
        // A served workspace saves what is not text under a folder of this
        // message's own; a host is handed the parts (ADR-0041 §6).
        let inbox = match self.backend() {
            Backend::Tasks(_) => Some(format!("{}/{}", parts::INBOX, uuid::Uuid::new_v4())),
            Backend::Hosted(_) => None,
        };
        let rendered = parts::render(&message, inbox.as_deref())?;
        let inbound = hops::inbound(&message)?;
        hops::check_cap(inbound, self.inner.hop_cap)?;
        // Checked before anything is spawned, so a refused webhook leaves no
        // task behind it.
        let webhook = configuration.task_push_notification_config;
        if let Some(webhook) = &webhook {
            self.check_webhook(webhook).await?;
        }

        // A context has its own queue. Read its predecessor after taking
        // our place in that queue and keep it until durable publication.
        let previous = match message.context_id.as_deref() {
            None => None,
            Some(context) => Some(
                self.inner
                    .index
                    .predecessor(caller, context)
                    .await
                    .ok_or_else(|| {
                        A2AError::invalid_params(format!(
                            "contextId {context} is not one this server issued"
                        ))
                    })?,
            ),
        };
        let context_id = message.context_id.unwrap_or_else(a2a::new_context_id);
        let sequence = previous
            .as_ref()
            .map_or(0, |p| p.sequence)
            .checked_add(1)
            .ok_or_else(|| internal("context order exhausted"))?;
        let latest = previous.as_ref().map(|p| &p.key);

        let mut slot = self.inner.index.reserve(caller);
        let available = self.inner.live_task_quota.saturating_sub(slot.earlier);
        if available == 0
            || (slot.unsettled.len() >= available
                && self.live_tasks(&slot.unsettled).await >= available)
        {
            let message = format!(
                "principal {} has {} tasks still running or starting. Wait for one to settle, or cancel one",
                caller.name(),
                self.inner.live_task_quota
            );
            // A quota of none is never freed by waiting.
            return Err(if self.inner.live_task_quota == 0 {
                A2AError::unsupported_operation(message)
            } else {
                busy(message)
            });
        }
        let accepted_ms = now_ms();
        // What the task is bound to: everything the message was allowed,
        // unless its host names fewer.
        let mut bound = allowed.clone();
        let mut unpublished: Option<UnpublishedGuard> = None;
        let started = match self.backend() {
            Backend::Tasks(backend) => {
                // Saved last, once nothing is left to refuse the message, so
                // a refused one leaves no files behind it.
                save(&backend.workspace, &rendered.files).await?;
                // The run is built with the allowed workflows' tools and
                // skills and no others, and told which are closed so that it
                // says so. The note is the host's, so it goes to the model
                // and not into the history a caller reads.
                let roster = self.workflows().zip(allowed.as_deref());
                let prompt = match roster.and_then(|(workflows, allowed)| workflows.note(allowed)) {
                    // Never at the cost of the message: a prompt the note
                    // would push past what a task takes goes without it.
                    Some(note)
                        if note.len() + rendered.prompt.len() + 2 <= basis_tasks::MAX_PROMPT =>
                    {
                        format!("{note}\n\n{}", rendered.prompt)
                    }
                    _ => rendered.prompt.clone(),
                };
                spawn::spawn(
                    backend,
                    &prompt,
                    latest,
                    inbound,
                    accepted_ms,
                    self.inner.task_deadline,
                    roster.map(|(workflows, allowed)| workflows.roster(allowed)),
                )
                .await?
            }
            Backend::Hosted(host) => {
                let continues = match latest {
                    Some(Key::Hosted(id)) => Some(id.clone()),
                    Some(Key::Tasks(_)) => return Err(internal("expected a hosted context")),
                    None => None,
                };
                let start = HostedStart {
                    task_id: uuid::Uuid::new_v4().simple().to_string(),
                    message_id: message.message_id.clone(),
                    principal: caller.name().to_string(),
                    attributes: caller.attributes().clone(),
                    workflows: allowed.clone(),
                    context_id: context_id.clone(),
                    continues,
                    prompt: rendered.prompt.clone(),
                    parts: message.parts.clone(),
                    metadata: message.metadata.clone().unwrap_or_default(),
                    request_metadata: request_metadata.unwrap_or_default(),
                    extensions: message.extensions.clone().unwrap_or_default(),
                    hop: inbound.hop,
                    deadline_ms: hosted::deadline_ms(
                        self.inner.task_deadline,
                        inbound,
                        accepted_ms,
                    )?,
                };
                let started = hosted::start(host.as_ref(), start).await?;
                if let Key::Hosted(host_id) = &started.key {
                    unpublished = Some(UnpublishedGuard::new(
                        self.clone(),
                        Arc::clone(host),
                        host_id.clone(),
                    ));
                }
                if let (Some(allowed), Key::Hosted(host_id)) = (&allowed, &started.key)
                    && let Some(runs) = host.workflows(host_id).await
                {
                    let runs: Vec<String> = allowed
                        .iter()
                        .filter(|id| runs.contains(id))
                        .cloned()
                        .collect();
                    // A host that names nothing it was allowed has named
                    // nothing: the task stays bound to all of it.
                    if !runs.is_empty() {
                        bound = Some(runs);
                    }
                }
                started
            }
        };
        let mut record = Record::keyed(
            started.id,
            started.key,
            caller,
            context_id,
            message.message_id,
            rendered.prompt,
            accepted_ms,
        )
        .with_parts((!rendered.only_text).then_some(message.parts))
        .with_hops(inbound.hop, started.deadline_ms)
        .with_workflows(bound);
        record.sequence = sequence;
        let publish_gate = self.begin_publishing(record.id.clone());
        if let Err(error) = slot.publish(&record) {
            if let Some(guard) = unpublished.take() {
                guard.abort().await;
            }
            // Release the publish gate, predecessor lock, and admission
            // reservation only after `TaskHost::aborted` completes, so
            // `shutdown()` drains without a handoff gap and the next request
            // sees host capacity already released.
            drop(publish_gate);
            drop(previous);
            drop(slot);
            return Err(internal(error));
        }
        let published_host = unpublished.take().and_then(UnpublishedGuard::disarm);
        drop(previous);
        // Once durably published, finish push-config registration, notify the
        // host, and attach the driver on a task that survives request
        // cancellation: dropping the caller's connection must never strand a
        // published task un-notified or undriven. Holding `publish_gate` until
        // after `published` and `drive` ensures `SubscribeToTask`, `CancelTask`,
        // workflow withdrawal, and `shutdown` observe the finalized task. Push
        // config is stored before `published` and `drive`, so the webhook
        // observes the first status transition; a push store failure still
        // leaves the task published and driven because `ListTasks` already
        // sees it.
        let service = self.clone();
        let published_record = record.clone();
        let finalized = self.inner.runtime.spawn(async move {
            let _gate = publish_gate;
            let stored = match webhook {
                Some(webhook) => Some(service.store_push_config(&published_record, webhook).await),
                None => None,
            };
            if let Some((host, host_id)) = published_host {
                host.published(&host_id).await;
            }
            service.drive(&published_record);
            stored
        });
        let stored = finalized.await.map_err(internal)?;
        if let Some(Err(error)) = stored {
            return Err(error);
        }
        Ok(Accepted {
            record,
            history_length,
            return_immediately,
        })
    }

    /// Answers the question `task_id` has open with `message`. A task with
    /// none open is refused as it always was: the reply belongs in a new
    /// message on its context. An answer naming another call, or giving no
    /// decision, is refused and the question stays open.
    fn answer(
        &self,
        caller: &Principal,
        task_id: &str,
        message: &Message,
    ) -> Result<Record, A2AError> {
        let record = self.replied_to(caller, task_id, message)?;
        if record.withdrawn.is_some() {
            // Stopped for a workflow withdrawn from its caller: the answer
            // is not taken, and the task it comes back with says why.
            return Ok(record);
        }
        let not_waiting = || not_waiting(task_id);
        let questions = self
            .questions(&record.id)
            .filter(|questions| questions.asked().is_some())
            .ok_or_else(not_waiting)?;
        let (call_id, approve) = ask::answer_of(message)?;
        questions
            .answer(&call_id, approve)
            .map_err(|unanswered| match unanswered {
                Unanswered::NotAsking => not_waiting(),
                Unanswered::Mismatch { open } => A2AError::invalid_params(format!(
                    "{call_id} is not the open question; it is {open}"
                )),
                Unanswered::Closed => A2AError::invalid_params(format!(
                    "the question {call_id} closed before this answer arrived, so the answer \
                     was not taken; the task carries on without it"
                )),
            })?;
        Ok(record)
    }

    /// Hands a hosted task paused on a question its caller's reply
    /// (ADR-0034). A task that is not asking is refused as it always was;
    /// a reply the host refuses leaves it asking.
    async fn reply(
        &self,
        host: &dyn TaskHost,
        caller: &Principal,
        task_id: &str,
        message: Message,
    ) -> Result<Record, A2AError> {
        let record = self.replied_to(caller, task_id, &message)?;
        if record.withdrawn.is_some() {
            return Ok(record);
        }
        if !matches!(self.standing(&record).await?, Standing::HostAsking(_)) {
            return Err(not_waiting(task_id));
        }
        let rendered = parts::render(&message, None)?;
        let reply = HostedReply {
            message_id: message.message_id,
            text: rendered.prompt,
            parts: message.parts,
        };
        host.reply(host_id_of(&record)?, reply)
            .await
            .map_err(from_host)?;
        // Heard at once, so a webhook hears the task resume even when its
        // host asks again before the next poll would have seen it working.
        self.observe_now(&record).await;
        Ok(record)
    }

    /// The task a reply names, once the reply is shaped as one and `caller`
    /// owns the task — another principal's is not found.
    fn replied_to(
        &self,
        caller: &Principal,
        task_id: &str,
        message: &Message,
    ) -> Result<Record, A2AError> {
        if message.role != a2a::Role::User || message.message_id.trim().is_empty() {
            return Err(A2AError::invalid_params(
                "a message to an agent has role ROLE_USER and a messageId",
            ));
        }
        // A reply continues the task's work, so it is the other request that
        // can show a workflow was withdrawn from it.
        let record = self.record(caller, task_id)?;
        let record = self.held(caller, record)?;
        if message
            .context_id
            .as_ref()
            .is_some_and(|context| *context != record.context_id)
        {
            return Err(A2AError::invalid_params(
                "contextId does not match the task's context",
            ));
        }
        Ok(record)
    }

    /// Check backend state only when the index alone cannot prove capacity.
    /// Failed lookups conservatively count as live.
    async fn live_tasks(&self, unsettled: &[Key]) -> usize {
        let mut live = 0;
        for key in unsettled {
            let settled = match (self.backend(), key) {
                (Backend::Tasks(backend), Key::Tasks(handle)) => {
                    matches!(backend.tasks.terminal(handle), Ok(Some(_)))
                }
                (Backend::Hosted(host), Key::Hosted(id)) => {
                    matches!(host.standing(id).await, Ok(status) if status.is_terminal())
                }
                _ => false,
            };
            if !settled {
                live += 1;
            }
        }
        live
    }
}

/// Writes the files a message carries under `workspace`, each at the path its
/// prompt names.
async fn save(workspace: &std::path::Path, files: &[parts::Received]) -> Result<(), A2AError> {
    for file in files {
        let path = workspace.join(&file.path);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(internal)?;
        }
        tokio::fs::write(&path, &file.data)
            .await
            .map_err(internal)?;
    }
    Ok(())
}
