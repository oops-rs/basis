//! Lifetime guard for one lossless session observer.

use std::sync::{Arc, Mutex, PoisonError};

use mentra::{ContentBlock, Role, Session, agent::AgentEvent, runtime::RunOptions};

use super::{Ended, PreparedRun, RunUsage};
use crate::{OutputStatus, RunSpend};

/// Keeps one [`PreparedRun`](super::PreparedRun) agent-event tap registered.
///
/// Dropping this value waits for any callback already in flight, then prevents
/// every future invocation. Keep it alive for at least as long as the work
/// being observed; do not drop it while holding a resource the callback needs.
///
/// This is a Basis-owned opaque wrapper rather than Mentra's raw guard. That
/// keeps the public run contract stable.
#[must_use = "dropping the guard unregisters the tap and may wait for an in-flight callback"]
pub struct AgentEventTapGuard {
    _tap: mentra::agent::AgentEventTapGuard,
}

impl AgentEventTapGuard {
    pub(super) fn new(tap: mentra::agent::AgentEventTapGuard) -> Self {
        Self { _tap: tap }
    }
}

/// Facts that must survive a lost event or a closed sink. A fresh tap for
/// each turn prevents an old answer from becoming this turn's fallback.
#[derive(Default)]
struct Facts {
    spend: RunSpend,
    finished: bool,
    committed: bool,
    attempted: bool,
    rejected: bool,
}

impl Facts {
    fn observe(&mut self, event: &AgentEvent, terminal: Option<&str>) {
        match event {
            AgentEvent::AssistantMessageCommitted { message } => {
                self.committed = true;
                if let Some(terminal) = terminal {
                    self.attempted |= message.content.iter().any(|block| {
                        matches!(block, ContentBlock::ToolUse { name, .. } if name == terminal)
                    });
                }
            }
            AgentEvent::RunFinished => self.finished = true,
            _ => {}
        }
    }

    fn typed_status(
        &self,
        session: &Session,
        ended: &Ended<'_>,
        options: &RunOptions,
    ) -> OutputStatus {
        match ended {
            Ended::Answered(_) => OutputStatus::Accepted,
            Ended::Mismatched(_) => OutputStatus::Mismatch,
            Ended::Failed(_) if !self.finished => OutputStatus::Failed,
            Ended::Failed(_) if self.rejected => OutputStatus::Rejected,
            Ended::Failed(_) => {
                if self.committed
                    && !self.attempted
                    && options.ended_early().is_none()
                    && let Some(message) = session
                        .replay()
                        .items()
                        .iter()
                        .rev()
                        .find_map(|item| item.message.as_ref())
                    && message.role == Role::Assistant
                    && !message
                        .content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
                {
                    let text = message.text();
                    if !text.trim().is_empty() {
                        return OutputStatus::Prose(text);
                    }
                }
                OutputStatus::Missing
            }
        }
    }
}

pub(super) struct Observation {
    tap: AgentEventTapGuard,
    facts: Arc<Mutex<Facts>>,
    typed: bool,
}

impl Observation {
    pub(super) fn start(run: &PreparedRun, terminal: Option<&str>) -> Self {
        let facts = Arc::new(Mutex::new(Facts::default()));
        let shared = Arc::clone(&facts);
        let typed = terminal.is_some();
        let name = terminal.map(str::to_owned);
        let cumulative = Arc::clone(&run.spend);
        let tap = run.register_agent_event_tap(move |event| {
            if let Some(charge) = RunSpend::charge(event) {
                let mut facts = shared.lock().unwrap_or_else(PoisonError::into_inner);
                facts.spend = facts.spend.plus(charge);
                let mut total = cumulative.lock().unwrap_or_else(PoisonError::into_inner);
                *total = total.plus(charge);
            } else if typed
                && matches!(
                    event,
                    AgentEvent::AssistantMessageCommitted { .. } | AgentEvent::RunFinished
                )
            {
                shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .observe(event, name.as_deref());
            }
        });
        Self { tap, facts, typed }
    }

    pub(super) fn rejection_recorder(&self) -> impl Fn() + Send + Sync + 'static {
        let facts = Arc::clone(&self.facts);
        move || {
            facts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rejected = true
        }
    }

    pub(super) fn finish(
        self,
        session: &Session,
        ended: &Ended<'_>,
        options: &RunOptions,
    ) -> (RunUsage, usize, Option<OutputStatus>) {
        drop(self.tap);
        let facts = self.facts.lock().unwrap_or_else(PoisonError::into_inner);
        let status = self
            .typed
            .then(|| facts.typed_status(session, ended, options));
        (facts.spend.usage, facts.spend.tool_calls, status)
    }
}
